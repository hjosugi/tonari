//! Mutually pinned TLS 1.3 control and per-connection UDP keys.
//! Only the TLS record layer and authenticated datagrams reach the sockets.

use std::collections::VecDeque;
use std::fs::{self, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};

use anyhow::{Context, Result, ensure};
use openssl::asn1::Asn1Time;
use openssl::bn::{BigNum, MsbOption};
use openssl::hash::{MessageDigest, hash};
use openssl::pkey::{PKey, Private};
use openssl::ssl::{ErrorCode, Ssl, SslContext, SslMethod, SslStream, SslVerifyMode, SslVersion};
use openssl::symm::{Cipher, decrypt_aead, encrypt_aead};
use openssl::x509::{X509, X509Name, X509Ref};

use crate::config::Config;
use crate::net::Outbox;

fn fingerprint(cert: &X509Ref) -> Result<String> {
    let der = cert.public_key()?.public_key_to_der()?;
    Ok(hash(MessageDigest::sha256(), &der)?
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect())
}

struct Identity {
    key: PKey<Private>,
    cert: X509,
}

impl Identity {
    fn generate() -> Result<Self> {
        let key = PKey::ec_gen("P-256")?;
        let mut name = X509Name::builder()?;
        name.append_entry_by_text("CN", "tonari")?;
        let name = name.build();
        let mut cert = X509::builder()?;
        cert.set_version(2)?;
        let mut serial = BigNum::new()?;
        serial.rand(128, MsbOption::ONE, false)?;
        cert.set_serial_number(&*serial.to_asn1_integer()?)?;
        cert.set_subject_name(&name)?;
        cert.set_issuer_name(&name)?;
        cert.set_pubkey(&key)?;
        cert.set_not_before(&*Asn1Time::days_from_now(0)?)?;
        cert.set_not_after(&*Asn1Time::days_from_now(3650)?)?;
        cert.sign(&key, MessageDigest::sha256())?;
        Ok(Self {
            key,
            cert: cert.build(),
        })
    }

    fn load() -> Result<Self> {
        let path = Config::path().with_file_name("identity.pem");
        match fs::File::open(&path) {
            Ok(mut file) => {
                let meta = file.metadata()?;
                ensure!(
                    meta.is_file() && meta.permissions().mode() & 0o077 == 0,
                    "expected a private file (chmod 600 {})",
                    path.display()
                );
                let mut pem = Vec::new();
                file.read_to_end(&mut pem)?;
                let key = PKey::private_key_from_pem(&pem)?;
                let cert = X509::from_pem(&pem)?;
                ensure!(
                    cert.public_key()?.public_eq(&key),
                    "mismatched identity key"
                );
                Ok(Self { key, cert })
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                let id = Self::generate()?;
                fs::create_dir_all(path.parent().unwrap())?;
                let mut file = OpenOptions::new()
                    .create_new(true)
                    .write(true)
                    .mode(0o600)
                    .open(path)?;
                file.write_all(&id.cert.to_pem()?)?;
                file.write_all(&id.key.private_key_to_pem_pkcs8()?)?;
                Ok(id)
            }
            Err(e) => Err(e.into()),
        }
    }

    fn context(&self, pins: Vec<String>) -> Result<SslContext> {
        for pin in &pins {
            ensure!(
                pin.len() == 64 && pin.bytes().all(|c| c.is_ascii_hexdigit()),
                "invalid pin: use the SHA-256 fingerprint printed by tonari identity"
            );
        }
        let mut ctx = SslContext::builder(SslMethod::tls())?;
        ctx.set_min_proto_version(Some(SslVersion::TLS1_3))?;
        ctx.set_max_proto_version(Some(SslVersion::TLS1_3))?;
        ctx.set_ciphersuites("TLS_AES_256_GCM_SHA384")?;
        ctx.set_groups_list("P-256")?;
        ctx.set_sigalgs_list("ecdsa_secp256r1_sha256")?;
        ctx.set_num_tickets(0)?;
        ctx.set_certificate(&self.cert)?;
        ctx.set_private_key(&self.key)?;
        ctx.check_private_key()?;
        // Trust the exact peer SPKI, never an issuer, hostname or first contact.
        // TLS CertificateVerify proves possession of its private key.
        ctx.set_verify_callback(
            SslVerifyMode::PEER | SslVerifyMode::FAIL_IF_NO_PEER_CERT,
            move |_, chain| {
                chain.error_depth() == 0
                    && chain
                        .current_cert()
                        .and_then(|cert| fingerprint(cert).ok())
                        .is_some_and(|fp| pins.iter().any(|pin| fp.eq_ignore_ascii_case(pin)))
            },
        );
        Ok(ctx.build())
    }
}

pub fn identity() -> Result<String> {
    fingerprint(&Identity::load()?.cert)
}

pub fn server_context(cfg: &Config) -> Result<SslContext> {
    let pins = cfg.get_list("server", "clients");
    if pins.is_empty() {
        log::warn!("no paired clients: configure [server] clients and restart tonari");
    }
    Identity::load()?.context(pins)
}

pub fn client_context(cfg: &Config, host: &str) -> Result<SslContext> {
    let pin = cfg.get("peers", host).with_context(|| format!(
        "unpaired host: set [peers] {host} = <server fingerprint> in {} (tonari identity on the server)",
        Config::path().display()))?;
    Identity::load()?.context(vec![pin.into()])
}

// Drive OpenSSL from the existing GLib read watch. Outbox already queues
// partial TCP writes, so SSL never has to retry with a moved plaintext buffer.
struct Transport {
    input: VecDeque<u8>,
    out: Outbox,
}

impl Read for Transport {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.input.is_empty() {
            return Err(io::ErrorKind::WouldBlock.into());
        }
        self.input.read(buf)
    }
}
impl Write for Transport {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.out.send(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

pub struct Control(SslStream<Transport>);

impl Control {
    pub fn new(ctx: &SslContext, server: bool, out: Outbox) -> Result<Self> {
        let mut ssl = Ssl::new(ctx)?;
        if server {
            ssl.set_accept_state();
        } else {
            ssl.set_connect_state();
        }
        Ok(Self(SslStream::new(
            ssl,
            Transport {
                input: VecDeque::new(),
                out,
            },
        )?))
    }

    pub fn established(&self) -> bool {
        self.0.ssl().is_init_finished()
    }

    pub fn receive(&mut self, bytes: &[u8]) -> Result<Vec<u8>> {
        self.0.get_mut().input.extend(bytes);
        if !self.established() {
            match self.0.do_handshake() {
                Ok(()) => {}
                Err(e) if e.code() == ErrorCode::WANT_READ => return Ok(Vec::new()),
                Err(e) => return Err(e).context("TLS handshake failed (verify both fingerprints)"),
            }
        }
        let mut data = Vec::new();
        let mut buf = [0; 16384];
        loop {
            match self.0.ssl_read(&mut buf) {
                Ok(0) => anyhow::bail!("TLS closed"),
                Ok(n) => data.extend_from_slice(&buf[..n]),
                Err(e) if e.code() == ErrorCode::WANT_READ => return Ok(data),
                Err(e) => return Err(e.into()),
            }
        }
    }

    pub fn send(&mut self, data: &[u8]) {
        if self.established() && self.0.write_all(data).is_err() {
            self.0.get_ref().out.abort();
        }
    }

    pub fn close(&self) {
        self.0.get_ref().out.close();
    }

    pub fn peer(&self) -> Result<String> {
        fingerprint(&*self.0.ssl().peer_certificate().context("missing peer")?)
    }

    pub fn keys(&self, client_id: &str) -> Result<(Sealer, Opener)> {
        keys(self.0.ssl(), client_id)
    }
}

fn keys(ssl: &openssl::ssl::SslRef, id: &str) -> Result<(Sealer, Opener)> {
    ensure!(ssl.is_init_finished(), "TLS not established");
    let key = |label: &str| -> Result<[u8; 32]> {
        let mut key = [0u8; 32];
        ssl.export_keying_material(&mut key, label, Some(id.as_bytes()))?;
        Ok(key)
    };
    let video = key("EXPORTER-tonari-v2-video")?;
    let punch = key("EXPORTER-tonari-v2-punch")?;
    let (tx, rx) = if ssl.is_server() {
        (video, punch)
    } else {
        (punch, video)
    };
    Ok((
        Sealer {
            key: tx,
            counter: 0,
        },
        Opener {
            key: rx,
            highest: 0,
            seen: 0,
        },
    ))
}

// Wire: 64-bit big-endian counter | ciphertext | 128-bit tag. Distinct
// exporter keys in each direction. Never clone or reset a live counter.
pub struct Sealer {
    key: [u8; 32],
    counter: u64,
}

pub struct Opener {
    key: [u8; 32],
    highest: u64,
    seen: u128,
}

fn iv(counter: u64) -> [u8; 12] {
    let mut iv = [0; 12];
    iv[4..].copy_from_slice(&counter.to_be_bytes());
    iv
}

impl Sealer {
    pub fn seal(&mut self, packet: &[u8]) -> Result<Vec<u8>> {
        ensure!(
            self.counter < u32::MAX as u64,
            "packet limit reached: reconnect"
        );
        self.counter += 1;
        let mut tag = [0; 16];
        let mut out = self.counter.to_be_bytes().to_vec();
        out.extend(encrypt_aead(
            Cipher::aes_256_gcm(),
            &self.key,
            Some(&iv(self.counter)),
            &[],
            packet,
            &mut tag,
        )?);
        out.extend(tag);
        Ok(out)
    }
}

impl Opener {
    pub fn open(&mut self, wire: &[u8]) -> Option<Vec<u8>> {
        if wire.len() < 24 {
            return None;
        }
        let counter = u64::from_be_bytes(wire[..8].try_into().ok()?);
        let age = self.highest.saturating_sub(counter);
        if counter == 0
            || counter > u32::MAX as u64
            || age >= 128
            || (counter <= self.highest && self.seen & (1 << age) != 0)
        {
            return None;
        }
        let (data, tag) = wire[8..].split_at(wire.len() - 24);
        let packet = decrypt_aead(
            Cipher::aes_256_gcm(),
            &self.key,
            Some(&iv(counter)),
            &[],
            data,
            tag,
        )
        .ok()?;
        // Move the replay window only after verifying the authentication tag.
        if counter > self.highest {
            self.seen = self
                .seen
                .checked_shl((counter - self.highest) as u32)
                .unwrap_or(0);
            self.highest = counter;
        }
        self.seen |= 1 << age;
        Some(packet)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::net::UnixStream;
    use std::thread;

    fn handshake(
        server: &SslContext,
        client: &SslContext,
    ) -> (Result<SslStream<UnixStream>>, Result<SslStream<UnixStream>>) {
        let (a, b) = UnixStream::pair().unwrap();
        let ssl = Ssl::new(server).unwrap();
        let worker = thread::spawn(move || ssl.accept(a).map_err(|e| anyhow::anyhow!("{e}")));
        let stream = Ssl::new(client)
            .unwrap()
            .connect(b)
            .map_err(|e| anyhow::anyhow!("{e}"));
        (worker.join().unwrap(), stream)
    }

    #[test]
    fn mutual_pins_and_session_keys() -> Result<()> {
        let a = Identity::generate()?;
        let b = Identity::generate()?;
        let server = a.context(vec![fingerprint(&b.cert)?])?;
        let client = b.context(vec![fingerprint(&a.cert)?])?;
        let (s, c) = handshake(&server, &client);
        let (s, c) = (s?, c?);
        assert_eq!(s.ssl().version_str(), "TLSv1.3");
        assert_eq!(
            s.ssl().current_cipher().unwrap().name(),
            "TLS_AES_256_GCM_SHA384"
        );
        let (mut video, mut punches) = keys(s.ssl(), "client")?;
        let (mut punch, mut frames) = keys(c.ssl(), "client")?;
        let packet = video.seal(b"sample video")?;
        assert!(!packet.windows(6).any(|w| w == b"sample"));
        assert!(punches.open(&packet).is_none());
        assert_eq!(punches.open(&punch.seal(b"punch")?).unwrap(), b"punch");
        assert_eq!(frames.open(&packet).unwrap(), b"sample video");
        assert!(keys(c.ssl(), "other")?.1.open(&packet).is_none());
        let (_, c2) = handshake(&server, &client);
        assert!(keys(c2?.ssl(), "client")?.1.open(&packet).is_none());

        let stranger = Identity::generate()?;
        let unknown_client = stranger.context(vec![fingerprint(&a.cert)?])?;
        assert!(handshake(&server, &unknown_client).0.is_err());
        let wrong_server = b.context(vec![fingerprint(&stranger.cert)?])?;
        assert!(handshake(&server, &wrong_server).1.is_err());
        assert!(handshake(&a.context(vec![])?, &client).0.is_err());
        Ok(())
    }

    #[test]
    fn reject_corruption_replay_and_counter_wrap() -> Result<()> {
        let mut tx = Sealer {
            key: [7; 32],
            counter: 0,
        };
        let mut rx = Opener {
            key: tx.key,
            highest: 0,
            seen: 0,
        };
        let a = tx.seal(b"a")?;
        let b = tx.seal(b"b")?;
        for i in 0..a.len() {
            let mut bad = a.clone();
            bad[i] ^= 1;
            assert!(rx.open(&bad).is_none());
            assert!(rx.open(&a[..i]).is_none());
        }
        assert_eq!(rx.open(&b).unwrap(), b"b");
        assert_eq!(rx.open(&a).unwrap(), b"a");
        assert!(rx.open(&b).is_none());
        let late = tx.seal(b"late")?;
        tx.counter += 128;
        assert!(rx.open(&tx.seal(b"next")?).is_some());
        assert!(rx.open(&late).is_none());
        tx.counter = u32::MAX as u64;
        assert!(tx.seal(b"overflow").is_err());
        Ok(())
    }

    #[test]
    #[ignore = "run with --release --ignored --nocapture for timings"]
    fn packet_cost() -> Result<()> {
        let mut tx = Sealer {
            key: [7; 32],
            counter: 0,
        };
        let mut rx = Opener {
            key: tx.key,
            highest: 0,
            seen: 0,
        };
        let data = [0x44; 1200];
        let mut times = Vec::new();
        for _ in 0..101 {
            let start = std::time::Instant::now();
            for _ in 0..1000 {
                let wire = tx.seal(std::hint::black_box(&data))?;
                let plain = rx.open(&wire).unwrap();
                assert_eq!(&plain[..], &data);
            }
            times.push(start.elapsed().as_nanos() / 1000);
        }
        times.sort_unstable();
        println!(
            "1200 bytes seal + open ns/packet: median {} p95 {}",
            times[50], times[95]
        );
        Ok(())
    }
}
