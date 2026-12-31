//! Client side of the control connection, shared by the window and the probe.

use std::cell::RefCell;
use std::io::{ErrorKind, Read};
use std::net::{IpAddr, SocketAddr, TcpStream, UdpSocket};
use std::os::fd::AsRawFd;
use std::rc::Rc;
use std::time::{Duration, Instant};

use gtk4::glib;
use socket2::{Domain, Protocol, SockAddr, Socket, Type};

use crate::crypto::{Control, Opener, Sealer};
use crate::net::{self, Outbox};
use crate::proto::{self, LineReader, Msg};

// The first datagram can arrive before Hello establishes the UDP keys.
const PUNCH_FAST: Duration = Duration::from_millis(40);
const PUNCH_SLOW: Duration = Duration::from_secs(2);
const PING_EVERY: Duration = Duration::from_secs(1);
const DEAD_AFTER: Duration = Duration::from_secs(4);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(4);

pub enum LinkEvent {
    /// Control RTT in milliseconds and optional server minus client time in µs.
    RoundTrip(f64, Option<i64>),
    /// Video is about to flow to `udp`.
    Ready {
        mirror: bool,
        position: Option<proto::Side>,
        input_only: bool,
        max_kbps: u32,
        repair: bool,
        fec: bool,
        clipboard: bool,
        files: bool,
        on_demand: bool,
        cursor: bool,
        codec: String,
        width: u32,
        height: u32,
        udp: UdpSocket,
        video: Opener,
    },
    Screens(Vec<proto::Screen>),
    Layout(Option<proto::Side>, u32, u32, Option<proto::Desktop>),
    Clipboard(crate::clipboard::Chunk),
    Files(u64, crate::files::Op),
    ClipboardUnavailable,
    /// The host's clipboard took a newer copy, or was emptied.
    ClipboardOwner {
        cleared: bool,
        away: bool,
        refused: bool,
    },
    /// The link is over; make a new one to retry.
    Closed(String),
}

#[derive(Default)]
pub struct Hello {
    pub list_only: bool,
    pub monitor: Option<String>,
    pub clock: bool,
    pub edge: bool,
    pub position: Option<proto::Side>,
    pub hide_cursor: bool,
    pub mirror: bool,
    pub width: u32,
    pub height: u32,
    pub refresh: f64,
    pub client_id: String,
}

/// Numbers in the displayed list start at one. Send only exact connector
/// names over the wire, so an output disappearing cannot renumber a request.
pub fn resolve(screens: &[proto::Screen], name: &str) -> Option<String> {
    let s = match name.parse::<usize>() {
        Ok(index) => screens.get(index.checked_sub(1)?)?,
        Err(_) => screens.iter().find(|s| s.connector == name)?,
    };
    Some(s.connector.clone())
}

/// Stop after the authenticated welcome. Do not create a virtual output,
/// start a mirror, inject input, or replace an existing viewer's session.
pub fn list(ctx: &openssl::ssl::SslContext, host: IpAddr, port: u16) -> anyhow::Result<()> {
    let main_loop = glib::MainLoop::new(None, false);
    let done = main_loop.clone();
    let result = Rc::new(RefCell::new(Err(anyhow::anyhow!("no response"))));
    let out = result.clone();
    let _link = Link::connect(
        ctx,
        host,
        port,
        Hello {
            list_only: true,
            ..Default::default()
        },
        move |ev| match ev {
            LinkEvent::Screens(screens) if !screens.is_empty() => {
                for (i, s) in screens.iter().enumerate() {
                    println!(
                        "{}  {}  {}×{}  ({}, {}){}",
                        i + 1,
                        s.connector,
                        s.width,
                        s.height,
                        s.area.x,
                        s.area.y,
                        if s.primary { "  primary" } else { "" }
                    );
                }
                *out.borrow_mut() = Ok(());
            }
            LinkEvent::Closed(reason) => {
                if reason != "done" {
                    *out.borrow_mut() = Err(anyhow::anyhow!("{reason}"));
                } else if out.borrow().is_err() {
                    *out.borrow_mut() = Err(anyhow::anyhow!(
                        "no shared monitors: check server version and permissions"
                    ));
                }
                done.quit();
            }
            _ => (),
        },
    )?;
    main_loop.run();
    result.replace(Ok(()))
}

const MOTION_INTERVAL: Duration = Duration::from_millis(4);

#[derive(Default)]
struct Motion {
    last: Option<Instant>,
    pending: Option<Msg>,
}

impl Motion {
    // Merge only adjacent positions for the same display. Every click, key,
    // scroll and target switch is a barrier, even when TCP is backed up.
    fn enqueue(&mut self, msg: &Msg, now: Instant, backlogged: bool) -> Option<Msg> {
        let motion = msg.motion_target().is_some();
        let compatible = self
            .pending
            .as_ref()
            .is_none_or(|p| p.motion_target() == msg.motion_target());
        let previous = if motion && compatible {
            None
        } else {
            self.pending.take()
        };
        if motion {
            if compatible
                && (backlogged
                    || self
                        .last
                        .is_some_and(|t| now.duration_since(t) < MOTION_INTERVAL))
            {
                self.pending = Some(msg.clone());
            } else {
                // The timer may be late when the main loop is busy. The new
                // point replaces a still pending point on the same surface.
                self.pending = None;
                self.last = Some(now);
            }
        } else {
            self.last = None;
        }
        previous
    }
}

struct Inner {
    motion: Motion,
    flush_motion: Option<glib::SourceId>,
    server: SocketAddr,
    hello: Hello,
    tcp: TcpStream,
    udp: UdpSocket,
    tls: Control,
    punch_key: Option<Sealer>,
    video: Option<Opener>,
    reader: LineReader,
    nonce: Option<String>,
    udp_port: u16,
    sources: Vec<glib::SourceId>,
    connect_watch: Option<glib::SourceId>,
    connect_timeout: Option<glib::SourceId>,
    punch: Option<glib::SourceId>,
    ping_id: u64,
    pings: Vec<(u64, i64)>,
    last_pong: Instant,
    rtt_ms: Option<f64>,
    closed: bool,
    ready: bool,
    allow_mirror: bool,
}

/// One attempt to talk to a server. Cheap to clone.
#[derive(Clone)]
pub struct Link {
    inner: Rc<RefCell<Inner>>,
    on_event: Rc<dyn Fn(LinkEvent)>,
}

impl Link {
    pub fn connect(
        ctx: &openssl::ssl::SslContext,
        host: IpAddr,
        port: u16,
        hello: Hello,
        on_event: impl Fn(LinkEvent) + 'static,
    ) -> anyhow::Result<Link> {
        let server = SocketAddr::new(host, port);
        let domain = Domain::for_address(server);
        let sock = Socket::new(domain, Type::STREAM, Some(Protocol::TCP))?;
        sock.set_nonblocking(true)?;
        match sock.connect(&SockAddr::from(server)) {
            Ok(()) => {}
            Err(e)
                if e.raw_os_error() == Some(libc_einprogress())
                    || e.kind() == ErrorKind::WouldBlock => {}
            Err(e) => return Err(anyhow::anyhow!("connect {server}: {e}")),
        }
        let tcp: TcpStream = sock.into();
        net::tune(&tcp, host.is_ipv6(), true);
        let udp = UdpSocket::bind(if host.is_ipv6() {
            "[::]:0"
        } else {
            "0.0.0.0:0"
        })?;
        udp.set_nonblocking(true)?;
        let _ = socket2::SockRef::from(&udp).set_recv_buffer_size(8 * 1024 * 1024);
        net::tune(&udp, host.is_ipv6(), false);
        let out = Outbox::new(tcp.try_clone()?);
        let link = Link {
            inner: Rc::new(RefCell::new(Inner {
                motion: Motion::default(),
                flush_motion: None,
                server,
                hello,
                tcp,
                udp,
                tls: Control::new(ctx, false, out)?,
                punch_key: None,
                video: None,
                reader: LineReader::default(),
                nonce: None,
                udp_port: port,
                sources: Vec::new(),
                connect_watch: None,
                connect_timeout: None,
                punch: None,
                ping_id: 0,
                pings: Vec::new(),
                last_pong: Instant::now(),
                rtt_ms: None,
                closed: false,
                ready: false,
                allow_mirror: false,
            })),
            on_event: Rc::new(on_event),
        };
        let fd = link.inner.borrow().tcp.as_raw_fd();
        let l = link.clone();
        let watch = glib_unix::unix_fd_add_local(
            fd,
            glib::IOCondition::OUT | glib::IOCondition::ERR | glib::IOCondition::HUP,
            move |_, _| {
                l.connected();
                glib::ControlFlow::Break
            },
        );
        let l = link.clone();
        let timeout = glib::timeout_add_local_once(CONNECT_TIMEOUT, move || {
            // This source is finishing; forget its id before anything else.
            let pending = {
                let mut i = l.inner.borrow_mut();
                let _ = i.connect_timeout.take();
                i.nonce.is_none()
            };
            if pending {
                l.close("connect: timed out");
            }
        });
        let mut i = link.inner.borrow_mut();
        i.connect_watch = Some(watch);
        i.connect_timeout = Some(timeout);
        drop(i);
        Ok(link)
    }

    fn emit(&self, events: Vec<LinkEvent>) {
        for e in events {
            (self.on_event)(e);
        }
    }

    fn connected(&self) {
        let err = {
            let mut i = self.inner.borrow_mut();
            // The connect watch is finishing on its own.
            let _ = i.connect_watch.take();
            i.tcp.take_error().ok().flatten()
        };
        if let Some(e) = err {
            self.close(&format!("connect: {e}"));
            return;
        }
        let started = self.inner.borrow_mut().tls.receive(&[]);
        if let Err(e) = started {
            self.close(&format!("TLS: {e}"));
            return;
        }
        let fd = self.inner.borrow().tcp.as_raw_fd();
        let l = self.clone();
        let read = glib_unix::unix_fd_add_local_full(
            fd,
            glib::Priority::HIGH,
            glib::IOCondition::IN | glib::IOCondition::HUP | glib::IOCondition::ERR,
            move |_, _| l.readable(),
        );
        let l = self.clone();
        let ping = glib::timeout_add_local(PING_EVERY, move || l.ping());
        let mut i = self.inner.borrow_mut();
        i.sources.push(read);
        i.sources.push(ping);
        i.last_pong = Instant::now();
    }

    fn readable(&self) -> glib::ControlFlow {
        let mut buf = [0u8; 65536];
        let read = self.inner.borrow_mut().tcp.read(&mut buf);
        let n = match read {
            Ok(0) => {
                self.close("server closed the connection");
                return glib::ControlFlow::Continue;
            }
            Ok(n) => n,
            Err(e) if e.kind() == ErrorKind::WouldBlock || e.kind() == ErrorKind::Interrupted => {
                return glib::ControlFlow::Continue;
            }
            Err(e) => {
                self.close(&format!("recv: {e}"));
                return glib::ControlFlow::Continue;
            }
        };
        let data = self.inner.borrow_mut().tls.receive(&buf[..n]);
        let data = match data {
            Ok(d) => d,
            Err(e) => {
                self.close(&format!("TLS: {e}"));
                return glib::ControlFlow::Continue;
            }
        };
        let msgs = self.inner.borrow_mut().reader.feed(&data);
        let msgs = match msgs {
            Ok(m) => m,
            Err(e) => {
                self.close(&format!("protocol: {e}"));
                return glib::ControlFlow::Continue;
            }
        };
        for msg in msgs {
            if self.inner.borrow().closed {
                break;
            }
            self.handle(msg);
        }
        // close() removes this source itself.
        glib::ControlFlow::Continue
    }

    fn handle(&self, msg: Msg) {
        let mut events = Vec::new();
        match msg {
            Msg::Welcome {
                v,
                nonce,
                udp,
                allow_mirror,
                screens,
            } => {
                // Older servers ignore unknown fields. Never send a mirror
                // request to one that might silently add a virtual monitor.
                if self.inner.borrow().hello.mirror && !allow_mirror {
                    self.close("mirror unavailable: update the server and enable [server] allow_mirror = true");
                    return;
                }
                if v != proto::PROTOCOL_VERSION {
                    self.close(&format!(
                        "server speaks protocol {v}, this client {}",
                        proto::PROTOCOL_VERSION
                    ));
                    return;
                }
                if self.inner.borrow().nonce.is_some() || nonce.len() != 32 {
                    self.close("invalid welcome");
                    return;
                }
                let screens = screens.unwrap_or_default();
                if !proto::valid_screens(&screens) {
                    self.close("invalid monitor list");
                    return;
                }
                self.emit(vec![LinkEvent::Screens(screens.clone())]);
                if self.inner.borrow().hello.list_only {
                    self.close("done");
                    return;
                }
                let requested = self.inner.borrow().hello.monitor.clone();
                if let Some(name) = requested {
                    let Some(connector) = resolve(&screens, &name) else {
                        self.close("monitor unavailable: check tonari displays, server version and allow_displays");
                        return;
                    };
                    self.inner.borrow_mut().hello.monitor = Some(connector);
                }
                let keys = {
                    let i = self.inner.borrow();
                    i.tls.keys(&i.hello.client_id)
                };
                let Ok((punch_key, video)) = keys else {
                    self.close("TLS key export failed");
                    return;
                };
                let hello = {
                    let mut i = self.inner.borrow_mut();
                    i.allow_mirror = allow_mirror;
                    i.punch_key = Some(punch_key);
                    i.video = Some(video);
                    i.nonce = Some(nonce);
                    i.udp_port = udp;
                    Msg::Hello {
                        v: proto::PROTOCOL_VERSION,
                        mirror: i.hello.mirror,
                        edge: i.hello.edge,
                        hide_cursor: i.hello.hide_cursor,
                        position: i.hello.position,
                        monitor: i.hello.monitor.clone(),
                        repair: true,
                        fec: true,
                        on_demand: true,
                        w: i.hello.width,
                        h: i.hello.height,
                        hz: i.hello.refresh,
                        id: i.hello.client_id.clone(),
                    }
                };
                if let Some(t) = self.inner.borrow_mut().connect_timeout.take() {
                    t.remove();
                }
                self.send(&hello);
                self.punch_now();
                self.set_punch_interval(PUNCH_FAST);
            }
            Msg::Ready {
                monitor,
                max_kbps,
                position,
                repair,
                fec,
                input_only,
                clipboard,
                files,
                on_demand,
                cursor,
                codec,
                w,
                h,
                mirror,
            } => {
                if self.inner.borrow().hello.monitor != monitor {
                    self.close("server did not confirm the selected monitor");
                    return;
                }
                if self.inner.borrow().hello.mirror && !mirror {
                    self.close("server did not confirm mirror mode");
                    return;
                }
                if mirror {
                    if let Some(name) = monitor {
                        log::info!("mirroring {name}");
                    } else {
                        log::info!("mirroring the primary monitor");
                    }
                }
                let video = self.inner.borrow_mut().video.take();
                let Some(video) = video else {
                    self.close("unexpected ready");
                    return;
                };
                let udp = {
                    let mut i = self.inner.borrow_mut();
                    i.ready = true;
                    i.udp.try_clone()
                };
                self.set_punch_interval(PUNCH_SLOW);
                match udp {
                    Ok(udp) => events.push(LinkEvent::Ready {
                        max_kbps,
                        position,
                        repair,
                        fec,
                        input_only,
                        mirror,
                        clipboard,
                        files,
                        on_demand,
                        cursor,
                        codec,
                        width: w,
                        height: h,
                        udp,
                        video,
                    }),
                    Err(e) => {
                        self.close(&format!("udp: {e}"));
                        return;
                    }
                }
                // Calibrate even a one-second probe, after decoder setup so
                // time spent starting the receiver doesn't bias the first RTT.
                self.emit(events);
                if self.inner.borrow().hello.clock {
                    let _ = self.ping();
                }
                return;
            }
            Msg::Screens { screens } if self.is_ready() && proto::valid_screens(&screens) => {
                events.push(LinkEvent::Screens(screens));
            }
            Msg::Layout {
                desktop,
                side,
                width,
                height,
            } if self.is_ready() && self.inner.borrow().hello.edge => {
                if desktop.as_ref().is_some_and(|d| !d.valid()) {
                    self.close("invalid display layout");
                    return;
                }
                events.push(LinkEvent::Layout(side, width, height, desktop));
            }
            Msg::Files { id, op } if self.is_ready() => events.push(LinkEvent::Files(id, op)),
            Msg::ClipboardOwner {
                cleared,
                away,
                refused,
            } if self.is_ready() => events.push(LinkEvent::ClipboardOwner {
                cleared,
                away,
                refused,
            }),
            Msg::Clipboard { chunk } if self.is_ready() => events.push(LinkEvent::Clipboard(chunk)),
            Msg::ClipboardFocus { active: false } if self.is_ready() => {
                events.push(LinkEvent::ClipboardUnavailable)
            }
            Msg::Pong { id, clock_us } => {
                let mut i = self.inner.borrow_mut();
                let now = glib::monotonic_time();
                i.last_pong = Instant::now();
                if let Some(pos) = i.pings.iter().position(|(p, _)| *p == id) {
                    let (_, sent) = i.pings.remove(pos);
                    let ms = (now - sent) as f64 / 1000.;
                    let offset = clock_us.and_then(|remote| remote.checked_sub(sent.midpoint(now)));
                    i.rtt_ms = Some(ms);
                    events.push(LinkEvent::RoundTrip(ms, offset));
                }
            }
            Msg::Error { msg } => {
                let msg: String = msg.chars().filter(|c| !c.is_control()).take(512).collect();
                log::warn!("server: {msg}");
                // Both protocol errors and failed session creation are fatal.
                // Preserve the reason on the retry screen instead of replacing
                // it with the EOF that immediately follows.
                self.close(&format!("server: {msg}"));
                return;
            }
            _ => log::debug!("ignoring unexpected server message"),
        }
        self.emit(events);
    }

    fn set_punch_interval(&self, every: Duration) {
        let l = self.clone();
        let src = glib::timeout_add_local(every, move || {
            l.punch_now();
            glib::ControlFlow::Continue
        });
        if let Some(old) = self.inner.borrow_mut().punch.replace(src) {
            old.remove();
        }
    }

    fn punch_now(&self) {
        let mut i = self.inner.borrow_mut();
        let Some(key) = i.punch_key.as_mut() else {
            return;
        };
        let Ok(proof) = key.seal(b"punch") else {
            drop(i);
            self.close("cannot authenticate UDP punch");
            return;
        };
        if let Some(nonce) = &i.nonce {
            let to = SocketAddr::new(i.server.ip(), i.udp_port);
            if let Err(e) = i.udp.send_to(&proto::punch_payload(nonce, &proof), to) {
                log::debug!("punch: {e}");
            }
        }
    }

    fn ping(&self) -> glib::ControlFlow {
        let msg = {
            let mut i = self.inner.borrow_mut();
            if i.closed {
                return glib::ControlFlow::Break;
            }
            let now = Instant::now();
            if now - i.last_pong > DEAD_AFTER {
                None
            } else {
                i.ping_id += 1;
                let id = i.ping_id;
                i.pings.push((id, glib::monotonic_time()));
                if i.pings.len() > 16 {
                    i.pings.remove(0);
                }
                Some(Msg::Ping {
                    id,
                    clock: i.hello.clock,
                    rtt_ms: i.rtt_ms.map(|r| r.round() as u32),
                })
            }
        };
        match msg {
            Some(m) => {
                self.send(&m);
                glib::ControlFlow::Continue
            }
            None => {
                self.close("server stopped answering");
                glib::ControlFlow::Continue
            }
        }
    }

    pub fn send(&self, msg: &Msg) {
        let mut i = self.inner.borrow_mut();
        if i.closed {
            return;
        }
        let backlog = i.tls.backlogged();
        if let Some(previous) = i.motion.enqueue(msg, Instant::now(), backlog) {
            i.tls.send(&proto::encode(&previous));
        }
        if i.motion.pending.is_none() {
            i.tls.send(&proto::encode(msg));
        } else if i.flush_motion.is_none() {
            let weak = Rc::downgrade(&self.inner);
            i.flush_motion = Some(glib::timeout_add_local(MOTION_INTERVAL, move || {
                let Some(inner) = weak.upgrade() else {
                    return glib::ControlFlow::Break;
                };
                let mut i = inner.borrow_mut();
                if i.motion.pending.is_some() && i.tls.backlogged() {
                    return glib::ControlFlow::Continue;
                }
                if let Some(msg) = i.motion.pending.take() {
                    i.motion.last = Some(Instant::now());
                    i.tls.send(&proto::encode(&msg));
                }
                i.flush_motion = None;
                glib::ControlFlow::Break
            }));
        }
    }

    pub fn is_ready(&self) -> bool {
        let i = self.inner.borrow();
        i.ready && !i.closed
    }

    pub fn allows_mirror(&self) -> bool {
        self.inner.borrow().allow_mirror
    }

    pub fn rtt_ms(&self) -> Option<f64> {
        self.inner.borrow().rtt_ms
    }

    /// TLS key agreement of this connection, e.g. "P-256 + ML-KEM-768".
    pub fn key_exchange(&self) -> String {
        self.inner.borrow().tls.key_exchange()
    }

    pub fn close(&self, reason: &str) {
        self.shutdown(reason, false);
    }

    /// Say goodbye so the server removes the monitor at once.
    pub fn close_with_bye(&self) {
        self.shutdown("goodbye", true);
    }

    fn shutdown(&self, reason: &str, bye: bool) {
        {
            let mut i = self.inner.borrow_mut();
            if i.closed {
                return;
            }
            if bye {
                i.tls.send(&proto::encode(&Msg::Bye));
            }
            i.closed = true;
            if let Some(timer) = i.flush_motion.take() {
                timer.remove();
            }
            i.motion.pending = None;
            for s in i.sources.drain(..) {
                s.remove();
            }
            if let Some(s) = i.connect_watch.take() {
                s.remove();
            }
            if let Some(s) = i.connect_timeout.take() {
                s.remove();
            }
            if let Some(p) = i.punch.take() {
                p.remove();
            }
            i.tls.close();
            let _ = i.tcp.shutdown(std::net::Shutdown::Both);
        }
        log::info!("link closed: {reason}");
        self.emit(vec![LinkEvent::Closed(reason.to_string())]);
    }
}

const fn libc_einprogress() -> i32 {
    115
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn high_rate_motion_keeps_last_point_before_click_or_key() {
        let mut m = Motion::default();
        let t = Instant::now();
        let at = |n| Msg::Motion { x: n as f64, y: 0. };
        let click = Msg::Button { b: 272, p: true };
        assert_eq!(m.enqueue(&at(0), t, false), None);
        assert!(m.pending.is_none());
        for n in 1..1000 {
            assert_eq!(m.enqueue(&at(n), t, false), None);
        }
        assert_eq!(m.enqueue(&click, t, false), Some(at(999)));
        assert!(m.pending.is_none());
        m.enqueue(&at(2), t, true);
        m.enqueue(&at(4), t, true);
        assert_eq!(
            m.enqueue(&Msg::Key { k: 42, p: false }, t, true),
            Some(at(4))
        );
        assert!(m.pending.is_none());
    }

    #[test]
    fn motion_never_crosses_displays_or_overwrites_newer_input() {
        let mut m = Motion::default();
        let t = Instant::now();
        let a = Msg::Motion { x: 1., y: 3. };
        let b = Msg::PrimaryMotion { x: 8., y: 0. };
        m.enqueue(&a, t, true);
        assert_eq!(m.enqueue(&b, t, false), Some(a));
        assert!(m.pending.is_none());
        m.enqueue(&b, t, false);
        assert!(m.pending.is_some());
        m.enqueue(
            &Msg::PrimaryMotion { x: 9., y: 1. },
            t + MOTION_INTERVAL,
            false,
        );
        assert!(m.pending.is_none());
    }
}
