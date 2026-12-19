//! Mutually pinned TLS 1.3 control and per-connection UDP keys.
//! Only the TLS record layer and authenticated datagrams reach the sockets.

use std::collections::VecDeque;
use std::ffi::{CStr, c_char, c_int};
use std::fs::{self, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};

use anyhow::{Context, Result, ensure};
use foreign_types::ForeignTypeRef;
use openssl::asn1::Asn1Time;
use openssl::bn::{BigNum, MsbOption};
use openssl::cipher::Cipher;
use openssl::cipher_ctx::CipherCtx;
use openssl::hash::{MessageDigest, hash};
use openssl::pkey::{PKey, Private};
use openssl::ssl::{
    ErrorCode, Ssl, SslContext, SslMethod, SslRef, SslStream, SslVerifyMode, SslVersion,
};
use openssl::x509::{X509, X509Name, X509Ref};

use crate::config::Config;
use crate::net::Outbox;

unsafe extern "C" {
    fn SSL_group_to_name(ssl: *mut openssl_sys::SSL, id: c_int) -> *const c_char;
}

/// P-256 ECDH combined with ML-KEM-768 (FIPS 203): a recorded session stays
/// private even if elliptic curves are broken later. OpenSSL 3.5 or newer.
const HYBRID_GROUP: &str = "SecP256r1MLKEM768";

/// Whether this OpenSSL can offer the hybrid. Peers still have to agree.
pub fn hybrid_available() -> bool {
    !crate::fips::enabled()
        && SslContext::builder(SslMethod::tls())
            .is_ok_and(|mut ctx| ctx.set_groups_list(HYBRID_GROUP).is_ok())
}

/// The key agreement a finished handshake settled on, for people to read.
fn key_exchange(ssl: &SslRef) -> String {
    const SSL_CTRL_GET_NEGOTIATED_GROUP: c_int = 134;
    // SAFETY: a live handle. Both calls only read the session, and the name
    // is a static string owned by the provider that registered the group.
    let name = unsafe {
        let id = openssl_sys::SSL_ctrl(
            ssl.as_ptr(),
            SSL_CTRL_GET_NEGOTIATED_GROUP,
            0,
            std::ptr::null_mut(),
        );
        let name = SSL_group_to_name(ssl.as_ptr(), id as c_int);
        if name.is_null() {
            return "unknown".into();
        }
        CStr::from_ptr(name).to_string_lossy()
    };
    if name.eq_ignore_ascii_case(HYBRID_GROUP) {
        "P-256 + ML-KEM-768".into()
    } else if ["secp256r1", "prime256v1", "P-256"]
        .iter()
        .any(|n| name.eq_ignore_ascii_case(n))
    {
        "P-256".into()
    } else {
        name.into_owned()
    }
}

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
        match OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(&path)
        {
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
        self.context_with(pins, !crate::fips::enabled())
    }

    fn context_with(&self, pins: Vec<String>, hybrid: bool) -> Result<SslContext> {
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
        // Offer the hybrid first. Older peers and libraries, and the FIPS
        // profile, stay on P-256 alone.
        if !(hybrid
            && ctx
                .set_groups_list(&format!("{HYBRID_GROUP}:P-256"))
                .is_ok())
        {
            ctx.set_groups_list("P-256")?;
        }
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
                (chain.error() == openssl::x509::X509VerifyResult::OK
                    || chain.error().as_raw()
                        == openssl_sys::X509_V_ERR_DEPTH_ZERO_SELF_SIGNED_CERT)
                    && chain.error_depth() == 0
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

    pub fn key_exchange(&self) -> String {
        key_exchange(self.0.ssl())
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

    pub fn backlogged(&self) -> bool {
        self.0.get_ref().out.backlogged()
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

fn keys(ssl: &SslRef, id: &str) -> Result<(Sealer, Opener)> {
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
    Ok((Sealer::new(tx)?, Opener::new(rx)?))
}

// Big-endian sequence (AAD) | IV | encrypted RTP or punch | GCM tag.
// 32 bytes + 1200 byte RTP + 48 byte IPv6/UDP header fit a 1280 byte MTU.
// Each direction has its own key. Never clone or reset a live counter.
pub struct Sealer {
    ctx: CipherCtx,
    internal_iv_key: Option<[u8; 32]>,
    counter: u32,
}

pub struct Opener {
    ctx: CipherCtx,
    highest: u32,
    seen: u128,
}

impl Sealer {
    fn new(key: [u8; 32]) -> Result<Self> {
        let mut ctx = CipherCtx::new()?;
        ctx.encrypt_init(Some(Cipher::aes_256_gcm()), Some(&key), None)?;
        Ok(Self {
            ctx,
            internal_iv_key: crate::fips::enabled().then_some(key),
            counter: 0,
        })
    }

    pub fn seal(&mut self, packet: &[u8]) -> Result<Vec<u8>> {
        self.counter = self
            .counter
            .checked_add(1)
            .context("packet limit reached: reconnect")?;
        let seq = self.counter.to_be_bytes();
        let mut out = vec![0; packet.len() + 32];
        out[..4].copy_from_slice(&seq);
        if let Some(key) = &self.internal_iv_key {
            // A fresh cipher initialization lets the FIPS provider generate
            // the IV inside the module. Never retry with an external IV.
            self.ctx
                .encrypt_init(Some(Cipher::aes_256_gcm()), Some(key), None)?;
        } else {
            out[12..16].copy_from_slice(&seq);
            self.ctx.encrypt_init(None, None, Some(&out[4..16]))?;
        }
        self.ctx.cipher_update(&seq, None)?;
        let n = self.ctx.cipher_update(packet, Some(&mut out[16..]))?;
        ensure!(
            n == packet.len() && self.ctx.cipher_final(&mut [0; 16])? == 0,
            "unexpected GCM length"
        );
        if self.internal_iv_key.is_some() {
            out[4..16].copy_from_slice(&crate::fips::generated_iv(&self.ctx)?);
        }
        self.ctx.tag(&mut out[16 + n..])?;
        Ok(out)
    }
}

impl Opener {
    fn new(key: [u8; 32]) -> Result<Self> {
        let mut ctx = CipherCtx::new()?;
        ctx.decrypt_init(Some(Cipher::aes_256_gcm()), Some(&key), None)?;
        Ok(Self {
            ctx,
            highest: 0,
            seen: 0,
        })
    }

    pub fn open(&mut self, wire: &[u8]) -> Option<Vec<u8>> {
        if wire.len() < 32 || wire.len() > 1232 {
            return None;
        }
        let counter = u32::from_be_bytes(wire[..4].try_into().ok()?);
        let age = self.highest.saturating_sub(counter);
        if counter == 0 || age >= 128 || (counter <= self.highest && self.seen & (1 << age) != 0) {
            return None;
        }
        let (data, tag) = wire[16..].split_at(wire.len() - 32);
        self.ctx.decrypt_init(None, None, Some(&wire[4..16])).ok()?;
        self.ctx.cipher_update(&wire[..4], None).ok()?;
        self.ctx.set_tag(tag).ok()?;
        let mut packet = vec![0; data.len()];
        let n = self.ctx.cipher_update(data, Some(&mut packet)).ok()?;
        if self.ctx.cipher_final(&mut [0; 16]).ok()? != 0 || n != data.len() {
            return None;
        }
        // Only release plaintext and advance the window after authentication.
        if counter > self.highest {
            self.seen = self.seen.checked_shl(counter - self.highest).unwrap_or(0);
            self.highest = counter;
        }
        self.seen |= 1 << age;
        Some(packet)
    }
}

#[cfg(test)]
pub(crate) fn test_video_pair() -> (Sealer, Opener) {
    let mut key = [0; 32];
    openssl::rand::rand_bytes(&mut key).unwrap();
    (Sealer::new(key).unwrap(), Opener::new(key).unwrap())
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
    fn control_wire_is_tls_even_for_goodbye() -> Result<()> {
        use crate::proto::{Msg, encode};
        use std::net::{TcpListener, TcpStream};
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let mut a = TcpStream::connect(listener.local_addr()?)?;
        let (mut b, _) = listener.accept()?;
        for socket in [&a, &b] {
            socket.set_read_timeout(Some(std::time::Duration::from_secs(2)))?;
        }
        let server = Identity::generate()?;
        let client = Identity::generate()?;
        let sctx = server.context(vec![fingerprint(&client.cert)?])?;
        let cctx = client.context(vec![fingerprint(&server.cert)?])?;
        let mut s = Control::new(&sctx, true, Outbox::new(b.try_clone()?))?;
        let mut c = Control::new(&cctx, false, Outbox::new(a.try_clone()?))?;
        let mut buf = [0; 16384];
        c.receive(&[])?;
        while !s.established() {
            let n = b.read(&mut buf)?;
            ensure!(n > 0, "unexpected EOF");
            for chunk in buf[..n].chunks(33) {
                assert!(s.receive(chunk)?.is_empty());
            }
            if !s.established() {
                while !c.established() {
                    let n = a.read(&mut buf)?;
                    ensure!(n > 0, "unexpected EOF");
                    assert!(c.receive(&buf[..n])?.is_empty());
                }
            }
        }
        for msg in [Msg::Key { k: 30, p: true }, Msg::Bye] {
            let clear = encode(&msg);
            c.send(&clear);
            b.read_exact(&mut buf[..5])?;
            assert_eq!(buf[0], 23); // TLS application_data
            let len = u16::from_be_bytes([buf[3], buf[4]]) as usize;
            b.read_exact(&mut buf[5..5 + len])?;
            let record = &buf[..5 + len];
            assert!(!record.windows(clear.len()).any(|w| w == clear));
            assert_eq!(s.receive(record)?, clear);
            // A captured TLS record cannot dispatch the input a second time.
            if matches!(msg, Msg::Bye) {
                assert!(s.receive(record).is_err());
            }
        }
        let mut legacy = Control::new(&sctx, true, Outbox::new(b))?;
        assert!(legacy.receive(&encode(&Msg::Bye)).is_err());
        Ok(())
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
        let expected = if hybrid_available() {
            "P-256 + ML-KEM-768"
        } else {
            "P-256"
        };
        assert_eq!(key_exchange(s.ssl()), expected);
        assert_eq!(key_exchange(c.ssl()), expected);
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
    fn older_peers_agree_on_p256_in_either_role() -> Result<()> {
        let a = Identity::generate()?;
        let b = Identity::generate()?;
        for (server_hybrid, client_hybrid) in [(false, true), (true, false), (false, false)] {
            let server = a.context_with(vec![fingerprint(&b.cert)?], server_hybrid)?;
            let client = b.context_with(vec![fingerprint(&a.cert)?], client_hybrid)?;
            let (s, c) = handshake(&server, &client);
            let (s, c) = (s?, c?);
            assert_eq!(key_exchange(s.ssl()), "P-256");
            assert_eq!(key_exchange(c.ssl()), "P-256");
            let (mut video, _) = keys(s.ssl(), "client")?;
            let (_, mut frames) = keys(c.ssl(), "client")?;
            assert_eq!(frames.open(&video.seal(b"frame")?).unwrap(), b"frame");
        }
        Ok(())
    }

    #[test]
    fn reject_corruption_replay_and_counter_wrap() -> Result<()> {
        let mut tx = Sealer::new([7; 32])?;
        let mut rx = Opener::new([7; 32])?;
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
        tx.counter = u32::MAX;
        assert!(tx.seal(b"overflow").is_err());
        Ok(())
    }

    #[test]
    #[ignore = "run with --release --ignored --nocapture for timings"]
    fn packet_cost() -> Result<()> {
        let mut tx = Sealer::new([7; 32])?;
        let mut rx = Opener::new([7; 32])?;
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
