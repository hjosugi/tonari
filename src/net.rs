//! Socket helpers on top of the GLib main loop.

use std::cell::RefCell;
use std::io::{ErrorKind, Read, Write};
use std::net::{IpAddr, Shutdown, TcpStream};
use std::os::fd::AsRawFd;
use std::process::{Command, Stdio};
use std::rc::Rc;
use std::time::{Duration, Instant};

use gtk4::glib;
use socket2::SockRef;

/// DSCP EF. On Wi-Fi this puts packets in the video access category (WMM),
/// which waits less behind bulk traffic. Tunnels such as WireGuard do not copy
/// it to the outer packet, so it only helps on a direct LAN path.
pub const TOS_EF: u32 = 0xB8;

/// Resolve a host name, IP address or Tailscale node name.
///
/// Tailscale names are tried first because MagicDNS is often not wired into
/// the system resolver.
pub fn resolve_host(name: &str) -> anyhow::Result<IpAddr> {
    if let Ok(ip) = name.parse::<IpAddr>() {
        return Ok(ip);
    }
    if let Some(ip) = tailscale_ip(name) {
        return Ok(ip);
    }
    use std::net::ToSocketAddrs;
    let mut addrs: Vec<IpAddr> = (name, 0).to_socket_addrs()?.map(|a| a.ip()).collect();
    addrs.sort_by_key(|a| !a.is_ipv4());
    addrs
        .into_iter()
        .next()
        .ok_or_else(|| anyhow::anyhow!("{name}: no address"))
}

fn tailscale_ip(name: &str) -> Option<IpAddr> {
    let mut child = Command::new("tailscale")
        .args(["ip", "-4", name])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(20)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    }
    let mut out = String::new();
    child.stdout.take()?.read_to_string(&mut out).ok()?;
    out.split_whitespace().find_map(|w| w.parse().ok())
}

/// Low-latency options: no Nagle on TCP, EF marking on everything.
pub fn tune<S: std::os::fd::AsFd>(sock: &S, ipv6: bool, tcp: bool) {
    let s = SockRef::from(sock);
    if tcp {
        let _ = s.set_tcp_nodelay(true);
    }
    let r = if ipv6 {
        s.set_tclass_v6(TOS_EF)
    } else {
        s.set_tos_v4(TOS_EF)
    };
    if let Err(e) = r {
        log::debug!("cannot set TOS: {e}");
    }
}

pub fn random_hex(bytes: usize) -> String {
    let mut buf = vec![0u8; bytes];
    if std::fs::File::open("/dev/urandom")
        .and_then(|mut f| f.read_exact(&mut buf))
        .is_err()
    {
        // Not secret material; only has to differ between sessions.
        let t = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default();
        let seed = t.as_nanos() ^ u128::from(std::process::id());
        for (i, b) in buf.iter_mut().enumerate() {
            *b = (seed >> ((i % 16) * 8)) as u8;
        }
    }
    buf.iter().map(|b| format!("{b:02x}")).collect()
}

struct OutInner {
    stream: TcpStream,
    pending: Vec<u8>,
    watch: Option<glib::SourceId>,
    failed: bool,
}

/// Ordered, non-blocking writer for a TCP stream.
///
/// A write error shuts the socket down, so the owner's read watch sees the
/// end of the stream and cleans up in one place.
#[derive(Clone)]
pub struct Outbox {
    inner: Rc<RefCell<OutInner>>,
}

const MAX_PENDING: usize = 4 * 1024 * 1024;

impl Outbox {
    pub fn new(stream: TcpStream) -> Self {
        Outbox {
            inner: Rc::new(RefCell::new(OutInner {
                stream,
                pending: Vec::new(),
                watch: None,
                failed: false,
            })),
        }
    }

    pub fn send(&self, data: &[u8]) {
        let mut i = self.inner.borrow_mut();
        if i.failed {
            return;
        }
        if !i.pending.is_empty() {
            i.pending.extend_from_slice(data);
            if i.pending.len() > MAX_PENDING {
                log::warn!("peer is not reading; dropping the connection");
                Self::fail(&mut i);
            }
            return;
        }
        let written = match i.stream.write(data) {
            Ok(n) => n,
            Err(e) if e.kind() == ErrorKind::WouldBlock => 0,
            Err(e) => {
                log::debug!("send: {e}");
                Self::fail(&mut i);
                return;
            }
        };
        if written < data.len() {
            i.pending.extend_from_slice(&data[written..]);
            let fd = i.stream.as_raw_fd();
            let weak = Rc::downgrade(&self.inner);
            i.watch = Some(glib_unix::unix_fd_add_local(
                fd,
                glib::IOCondition::OUT,
                move |_, _| {
                    let Some(inner) = weak.upgrade() else {
                        return glib::ControlFlow::Break;
                    };
                    let mut i = inner.borrow_mut();
                    let pending = std::mem::take(&mut i.pending);
                    match i.stream.write(&pending) {
                        Ok(n) => i.pending.extend_from_slice(&pending[n..]),
                        Err(e) if e.kind() == ErrorKind::WouldBlock => i.pending = pending,
                        Err(_) => {
                            i.watch = None;
                            Self::fail(&mut i);
                            return glib::ControlFlow::Break;
                        }
                    }
                    if i.pending.is_empty() {
                        i.watch = None;
                        glib::ControlFlow::Break
                    } else {
                        glib::ControlFlow::Continue
                    }
                },
            ));
        }
    }

    fn fail(i: &mut OutInner) {
        i.failed = true;
        i.pending.clear();
        if let Some(w) = i.watch.take() {
            w.remove();
        }
        let _ = i.stream.shutdown(Shutdown::Both);
    }

    pub fn close(&self) {
        let mut i = self.inner.borrow_mut();
        if let Some(w) = i.watch.take() {
            w.remove();
        }
        i.pending.clear();
        i.failed = true;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hex() {
        let a = random_hex(16);
        assert_eq!(a.len(), 32);
        assert!(a.chars().all(|c| c.is_ascii_hexdigit()));
        assert_ne!(a, random_hex(16));
    }

    #[test]
    fn resolve_literal() {
        assert_eq!(
            resolve_host("127.0.0.1").unwrap(),
            "127.0.0.1".parse::<IpAddr>().unwrap()
        );
        assert_eq!(
            resolve_host("::1").unwrap(),
            "::1".parse::<IpAddr>().unwrap()
        );
    }
}
