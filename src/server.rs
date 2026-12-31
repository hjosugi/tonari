//! Server: runs in the GNOME session of the machine that gains monitors.
//!
//! Each client that says hello gets its own virtual monitor of the client's
//! size. Its frames are encoded and sent to that client, and the client's
//! keyboard and mouse events are injected back. If a connection drops without
//! a goodbye, the monitor stays for a grace period so a Wi-Fi hiccup does not
//! shuffle windows around; a reconnect with the same client id takes it back.

mod files;
use std::cell::RefCell;
use std::collections::HashMap;
use std::io::{ErrorKind, Read};
use std::net::{IpAddr, Shutdown, SocketAddr, TcpListener, TcpStream, UdpSocket};
use std::os::fd::AsRawFd;
use std::rc::{Rc, Weak};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_video as gst_video;
use gtk4::{gio, glib};

use crate::audit::{Audit, Event, Session};
use crate::crypto::{Control, Opener, Sealer};
use crate::inputmap::PressedSet;
use crate::media::{self, Codec, SenderSettings};
use crate::mutter::{Capture, Monitor, Output, Snapshot};
use crate::net::{self, Outbox};
use crate::proto::{self, LineReader, Msg, Network};

const LIVENESS_TIMEOUT: Duration = Duration::from_secs(5);
const KEYFRAME_MIN_INTERVAL: Duration = Duration::from_millis(150);

pub struct ServeOptions {
    pub fec: bool,
    pub keep_awake: bool,
    pub mirror: bool,
    pub allow_mirror: bool,
    pub allow_displays: bool,
    pub allow_position: bool,
    pub clipboard: bool,
    pub files: bool,
    pub audit: Audit,
    pub tls: openssl::ssl::SslContext,
    pub listen: IpAddr,
    pub port: u16,
    pub allow: Vec<Network>,
    pub codec: Codec,
    pub bitrate_kbps: u32,
    pub adaptive_bitrate: bool,
    pub encoder: media::EncoderSettings,
    pub grace_secs: u32,
    pub max_clients: usize,
}

struct Conn {
    sleep: Option<crate::power::Inhibitor>,
    edge: bool,
    repair: bool,
    fec: bool,
    clipboard_focused: bool,
    clipboard: Option<crate::clipboard::Host>,
    transfer: Option<crate::files::Transfer>,
    paste_files: Option<u64>,
    /// The last batch pasted from this client, so a repeat is not re-sent.
    uploaded: Option<(u64, Vec<std::path::PathBuf>)>,
    /// The viewer takes folders, and files only when they are pasted.
    on_demand: bool,
    /// What was copied here and listed to the viewer, latest last.
    offered: Vec<(u64, Vec<std::path::PathBuf>)>,
    /// The viewer's files now on this clipboard, and pastes waiting for them.
    announced: Option<u64>,
    wanted: Vec<(u64, crate::clipboard::Waiting)>,
    session: Option<Session>,
    inputs: u64,
    stream: TcpStream,
    peer: IpAddr,
    nonce: String,
    reader: LineReader,
    tls: Control,
    punch_key: Option<Opener>,
    last_seen: Instant,
    client_id: Option<String>,
    mode: Option<(u32, u32, f64)>,
    udp_addr: Option<SocketAddr>,
    sent_ready: bool,
    watch: Option<glib::SourceId>,
}

impl Conn {
    fn send(&mut self, msg: &Msg) {
        self.tls.send(&proto::encode(msg));
    }
}

// Change destination and key together, including on grace-period reuse.
struct Route {
    addr: Option<SocketAddr>,
    video: Sealer,
    fec: Option<crate::fec::Encoder>,
    cache: Option<crate::repair::Cache>,
    last_packet: Instant,
    recovering: bool,
    failed: bool,
}

impl Route {
    fn send(&mut self, rtp: &[u8], socket: &UdpSocket, addr: SocketAddr) -> anyhow::Result<()> {
        let (packet, parity) = if let Some(fec) = &mut self.fec {
            let (data, parity) = fec.encode(rtp)?;
            (self.video.seal(&data)?, parity)
        } else {
            (self.video.seal(rtp)?, None)
        };
        self.last_packet = Instant::now();
        self.recovering = false;
        let _ = socket.send_to(&packet, addr);
        if let Some(cache) = &mut self.cache {
            cache.insert(packet, self.last_packet);
        }
        if let Some(parity) = parity {
            let _ = socket.send_to(&self.video.seal(&parity)?, addr);
        }
        Ok(())
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Activity {
    Video,
    InputOnly,
    Paused,
}

struct Display {
    monitor: Option<String>,
    source: Option<proto::Screen>,
    // Reuse compares the request even when the position was occupied.
    placed: Option<proto::Side>,
    mirror: bool,
    position: Option<proto::Side>,
    embed_cursor: bool,
    keys: PressedSet,
    buttons: PressedSet,
    session: Session,
    generation: u64,
    width: u32,
    height: u32,
    refresh: f64,
    vm: Option<Monitor>,
    pipeline: Option<gst::Pipeline>,
    bus_watch: Option<gst::bus::BusWatchGuard>,
    /// Frames are dropped at the source while this is set.
    hold: Arc<AtomicBool>,
    enc: Option<gst::Element>,
    rate: media::RateControl,
    route: Arc<Mutex<Option<Route>>>,
    ready: bool,
    activity: Activity,
    video_open: bool,
    input_open: bool,
    last_keyframe: Option<Instant>,
    grace: Option<glib::SourceId>,
    conn: Option<u64>,
}

impl Display {
    fn set_target(&mut self, addr: Option<SocketAddr>) {
        if let Some(route) = self.route.lock().unwrap().as_mut() {
            route.addr = addr;
        }
        self.apply();
    }

    fn set_activity(&mut self, activity: Activity) {
        self.activity = activity;
        self.apply();
    }

    fn apply(&mut self) {
        if !self.ready {
            return;
        }
        let connected = self
            .route
            .lock()
            .unwrap()
            .as_ref()
            .is_some_and(|r| r.addr.is_some());
        let input = connected && self.activity != Activity::Paused;
        if self.input_open
            && !input
            && let Some(vm) = &self.vm
        {
            // During grace the virtual input devices stay alive. A lost key-up
            // must not leave a modifier down or let the compositor repeat it.
            for key in self.keys.release_all() {
                vm.key(key, false);
            }
            for button in self.buttons.release_all() {
                vm.button(button, false);
            }
        }
        self.input_open = input;
        let want_open = connected && self.activity == Activity::Video;
        if want_open == self.video_open {
            return;
        }
        self.video_open = want_open;
        self.hold.store(!want_open, Ordering::Relaxed);
        log::info!("video {}", if want_open { "flowing" } else { "held" });
        if want_open {
            if let Some(r) = self.route.lock().unwrap().as_mut() {
                r.last_packet = Instant::now();
            }
            self.force_keyframe(true);
        }
    }

    fn adjust_rate(&mut self, rtt_ms: Option<u32>) {
        let Some(enc) = &self.enc else { return };
        if let Some(rate) = self.rate.sample(Instant::now(), rtt_ms) {
            // Older VA drivers may not support live changes. Do not restart
            // the pipeline or interrupt the user's display in that case.
            if enc
                .find_property("bitrate")
                .is_some_and(|p| p.flags().contains(gst::PARAM_FLAG_MUTABLE_PLAYING))
            {
                enc.set_property("bitrate", rate);
                log::info!("adaptive video bitrate: {rate} kbit/s");
            }
        }
    }

    fn force_keyframe(&mut self, force: bool) {
        let Some(enc) = &self.enc else { return };
        let now = Instant::now();
        if !force
            && self
                .last_keyframe
                .is_some_and(|t| now - t < KEYFRAME_MIN_INTERVAL)
        {
            return;
        }
        self.last_keyframe = Some(now);
        let event = gst_video::UpstreamForceKeyUnitEvent::builder()
            .all_headers(true)
            .build();
        if let Some(pad) = enc.static_pad("src") {
            pad.send_event(event);
        }
    }

    fn stop(&mut self) {
        self.ready = false;
        self.bus_watch = None;
        if let Some(p) = self.pipeline.take() {
            let _ = p.set_state(gst::State::Null);
        }
        self.enc = None;
        *self.route.lock().unwrap() = None;
        if let Some(g) = self.grace.take() {
            g.remove();
        }
        if let Some(mut vm) = self.vm.take() {
            vm.stop();
        }
    }
}

pub struct Server {
    opts: ServeOptions,
    bus: gio::DBusConnection,
    tcp: TcpListener,
    udp: UdpSocket,
    conns: HashMap<u64, Conn>,
    displays: HashMap<String, Display>,
    next_id: u64,
    dispatching: Option<u64>,
    layout_watch: Option<gio::SignalSubscription>,
    shield_watch: Option<gio::SignalSubscription>,
    shield_active: bool,
    weak: Weak<RefCell<Server>>,
}

type Shared = Rc<RefCell<Server>>;

impl Server {
    pub fn new(opts: ServeOptions) -> anyhow::Result<Shared> {
        let bus = gio::bus_get_sync(gio::BusType::Session, gio::Cancellable::NONE)?;
        let addr = SocketAddr::new(opts.listen, opts.port);
        let tcp =
            TcpListener::bind(addr).map_err(|e| anyhow::anyhow!("cannot listen on {addr}: {e}"))?;
        tcp.set_nonblocking(true)?;
        let udp =
            UdpSocket::bind(addr).map_err(|e| anyhow::anyhow!("cannot bind udp {addr}: {e}"))?;
        udp.set_nonblocking(true)?;
        let _ = socket2::SockRef::from(&udp).set_send_buffer_size(4 * 1024 * 1024);
        net::tune(&udp, opts.listen.is_ipv6(), false);
        log::info!(
            "listening on {addr} (tcp+udp), allowed: {}",
            opts.allow
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join(", ")
        );
        let tcp_fd = tcp.as_raw_fd();
        let udp_fd = udp.as_raw_fd();
        let server = Rc::new_cyclic(|weak| {
            RefCell::new(Server {
                opts,
                bus,
                tcp,
                udp,
                conns: HashMap::new(),
                displays: HashMap::new(),
                next_id: 1,
                dispatching: None,
                layout_watch: None,
                shield_watch: None,
                shield_active: false,
                weak: weak.clone(),
            })
        });
        let w = Rc::downgrade(&server);
        glib_unix::unix_fd_add_local(tcp_fd, glib::IOCondition::IN, move |_, _| {
            if let Some(s) = w.upgrade() {
                s.borrow_mut().accept();
            }
            glib::ControlFlow::Continue
        });
        let w = Rc::downgrade(&server);
        glib_unix::unix_fd_add_local(udp_fd, glib::IOCondition::IN, move |_, _| {
            if let Some(s) = w.upgrade() {
                s.borrow_mut().on_udp();
            }
            glib::ControlFlow::Continue
        });
        let w = Rc::downgrade(&server);
        glib::timeout_add_local(Duration::from_millis(250), move || {
            if let Some(s) = w.upgrade() {
                s.borrow_mut().tick();
            }
            glib::ControlFlow::Continue
        });
        let w = Rc::downgrade(&server);
        let bus = server.borrow().bus.clone();
        if server.borrow().opts.clipboard {
            let weak = Rc::downgrade(&server);
            let (active, watch) = crate::clipboard::watch_screen_shield(&bus, move |active| {
                if let Some(server) = weak.upgrade() {
                    server.borrow_mut().screen_shield_changed(active);
                }
            });
            let mut s = server.borrow_mut();
            s.shield_watch = Some(watch);
            s.shield_active = active;
        }
        let name = "org.gnome.Mutter.DisplayConfig";
        server.borrow_mut().layout_watch = Some(bus.subscribe_to_signal(
            Some(name),
            Some(name),
            Some("MonitorsChanged"),
            Some("/org/gnome/Mutter/DisplayConfig"),
            None,
            gio::DBusSignalFlags::NONE,
            move |_| {
                if let Some(server) = w.upgrade() {
                    let mut s = server.borrow_mut();
                    let clients: Vec<_> = s
                        .conns
                        .iter()
                        .filter(|(_, c)| c.sent_ready)
                        .map(|(&id, _)| id)
                        .collect();
                    s.send_layouts(&clients);
                }
            },
        ));
        Ok(server)
    }

    fn next(&mut self) -> u64 {
        self.next_id += 1;
        self.next_id
    }

    // Connections

    fn accept(&mut self) {
        for _ in 0..32 {
            let (stream, addr) = match self.tcp.accept() {
                Ok(x) => x,
                Err(e) if e.kind() == ErrorKind::WouldBlock => return,
                Err(e) => {
                    log::warn!("accept: {e}");
                    return;
                }
            };
            let peer = proto::unmap(addr.ip());
            if !proto::is_allowed(peer, &self.opts.allow) {
                log::warn!("refused {peer}: not in an allowed network (see --allow)");
                continue;
            }
            if self.conns.len() >= self.opts.max_clients.saturating_mul(2) {
                log::warn!("refused {peer}: too many connections");
                continue;
            }
            if stream.set_nonblocking(true).is_err() {
                continue;
            }
            net::tune(&stream, addr.is_ipv6(), true);
            let Ok(write_half) = stream.try_clone() else {
                continue;
            };
            let Ok(tls) = Control::new(&self.opts.tls, true, Outbox::new(write_half)) else {
                log::warn!("TLS initialization failed");
                continue;
            };
            let id = self.next();
            let w = self.weak.clone();
            let watch = glib_unix::unix_fd_add_local(
                stream.as_raw_fd(),
                glib::IOCondition::IN | glib::IOCondition::HUP | glib::IOCondition::ERR,
                move |_, _| match w.upgrade() {
                    Some(s) => s.borrow_mut().on_readable(id),
                    None => glib::ControlFlow::Break,
                },
            );
            let Ok(nonce) = net::random_hex(16) else {
                watch.remove();
                continue;
            };
            let conn = Conn {
                sleep: None,
                edge: false,
                repair: false,
                fec: false,
                clipboard_focused: false,
                clipboard: None,
                transfer: None,
                paste_files: None,
                uploaded: None,
                on_demand: false,
                offered: Vec::new(),
                announced: None,
                wanted: Vec::new(),
                session: None,
                inputs: 0,
                stream,
                peer,
                nonce,
                reader: LineReader::default(),
                tls,
                punch_key: None,
                last_seen: Instant::now(),
                client_id: None,
                mode: None,
                udp_addr: None,
                sent_ready: false,
                watch: Some(watch),
            };
            self.conns.insert(id, conn);
        }
    }

    fn on_readable(&mut self, id: u64) -> glib::ControlFlow {
        self.dispatching = Some(id);
        let flow = self.read_conn(id);
        self.dispatching = None;
        flow
    }

    fn read_conn(&mut self, id: u64) -> glib::ControlFlow {
        let Some(conn) = self.conns.get_mut(&id) else {
            return glib::ControlFlow::Break;
        };
        let mut buf = [0u8; 65536];
        let n = match conn.stream.read(&mut buf) {
            Ok(0) => {
                self.close_conn(id, "peer closed", false);
                return glib::ControlFlow::Break;
            }
            Ok(n) => n,
            Err(e) if e.kind() == ErrorKind::WouldBlock || e.kind() == ErrorKind::Interrupted => {
                return glib::ControlFlow::Continue;
            }
            Err(e) => {
                self.close_conn(id, &format!("recv: {e}"), false);
                return glib::ControlFlow::Break;
            }
        };
        let pending = !conn.tls.established();
        let data = match conn.tls.receive(&buf[..n]) {
            Ok(d) => d,
            Err(e) => {
                self.close_conn(id, &format!("TLS: {e}"), false);
                return glib::ControlFlow::Break;
            }
        };
        if pending && conn.tls.established() {
            conn.send(&Msg::Welcome {
                v: proto::PROTOCOL_VERSION,
                nonce: conn.nonce.clone(),
                udp: self.opts.port,
                allow_mirror: self.opts.mirror || self.opts.allow_mirror,
                screens: (self.opts.allow_mirror || self.opts.mirror || self.opts.allow_position)
                    .then(|| {
                        Snapshot::current(&self.bus)
                            .map(|s| s.screens(self.opts.allow_displays))
                            .unwrap_or_default()
                    }),
            });
        }
        if conn.client_id.is_some() && !data.is_empty() {
            conn.last_seen = Instant::now();
        }
        let msgs = match conn.reader.feed(&data) {
            Ok(m) => proto::coalesce_motion(m),
            Err(e) => {
                conn.send(&Msg::Error { msg: e.to_string() });
                self.close_conn(id, &format!("protocol: {e}"), false);
                return glib::ControlFlow::Break;
            }
        };
        for msg in msgs {
            self.handle(id, msg);
            if !self.conns.contains_key(&id) {
                return glib::ControlFlow::Break;
            }
        }
        glib::ControlFlow::Continue
    }

    /// Remove a connection. Its monitor waits for the grace period unless the
    /// client said goodbye.
    fn close_conn(&mut self, id: u64, reason: &str, bye: bool) {
        let Some(mut conn) = self.conns.remove(&id) else {
            return;
        };
        log::info!("client {} gone (#{id}): {reason}", conn.peer);
        if let Some(w) = conn.watch.take() {
            // Returning Break from its own callback removes the watch.
            if self.dispatching != Some(id) {
                w.remove();
            }
        }
        if let Some(session) = &conn.session {
            if let Some(lock) = conn.sleep.take()
                && lock.release()
            {
                self.opts.audit.record(session, Event::SleepReleased, None);
                log::info!("sleep inhibitor released for #{id}");
            }
            self.opts
                .audit
                .record(session, Event::Disconnect, Some(conn.inputs));
        }
        conn.clipboard = None;
        conn.tls.close();
        let _ = conn.stream.shutdown(Shutdown::Both);
        let Some(cid) = conn.client_id else { return };
        // A mirror has no windows to preserve. End capture immediately.
        let grace = self.opts.grace_secs;
        let Some(d) = self.displays.get_mut(&cid) else {
            return;
        };
        if d.conn != Some(id) {
            return;
        }
        d.conn = None;
        *d.route.lock().unwrap() = None;
        d.apply();
        if bye || d.mirror || grace == 0 {
            self.teardown(
                &cid,
                if bye {
                    "client said goodbye"
                } else {
                    "client left"
                },
            );
            return;
        }
        log::info!("keeping the monitor of {cid} for {grace}s in case the client comes back");
        let w = self.weak.clone();
        let generation = d.generation;
        let key = cid.clone();
        d.grace = Some(glib::timeout_add_seconds_local(grace, move || {
            if let Some(s) = w.upgrade() {
                s.borrow_mut().grace_expired(&key, generation);
            }
            glib::ControlFlow::Break
        }));
    }

    fn grace_expired(&mut self, cid: &str, generation: u64) {
        let Some(d) = self.displays.get_mut(cid) else {
            return;
        };
        if d.generation != generation {
            return;
        }
        // The source is finishing on its own.
        let _ = d.grace.take();
        if d.conn.is_none() {
            self.teardown(cid, "grace period over");
        }
    }

    fn teardown(&mut self, cid: &str, reason: &str) {
        if let Some(mut d) = self.displays.remove(cid) {
            let event = if d.mirror {
                log::info!("stopping mirror of {cid}: {reason}");
                Event::MirrorStop
            } else {
                log::info!("removing the virtual monitor of {cid}: {reason}");
                Event::MonitorRemove
            };
            d.stop();
            self.opts.audit.record(&d.session, event, None);
        }
    }

    fn on_udp(&mut self) {
        let mut buf = [0u8; 2048];
        for _ in 0..64 {
            let (n, addr) = match self.udp.recv_from(&mut buf) {
                Ok(x) => x,
                Err(e) if e.kind() == ErrorKind::WouldBlock => return,
                Err(e) => {
                    log::debug!("udp recv: {e}");
                    return;
                }
            };
            let Some((nonce, proof)) = proto::parse_punch(&buf[..n]) else {
                continue;
            };
            let Some((&id, conn)) = self.conns.iter_mut().find(|(_, c)| c.nonce == nonce) else {
                continue;
            };
            if proto::unmap(addr.ip()) != conn.peer {
                log::warn!(
                    "punch from {} does not match client {}",
                    addr.ip(),
                    conn.peer
                );
                continue;
            }
            if conn
                .punch_key
                .as_mut()
                .and_then(|k| k.open(proof))
                .as_deref()
                != Some(b"punch")
            {
                continue;
            }
            conn.last_seen = Instant::now();
            if conn.udp_addr == Some(addr) {
                continue;
            }
            conn.udp_addr = Some(addr);
            log::info!("video for #{id} goes to {addr}");
            if let Some(cid) = conn.client_id.clone()
                && let Some(d) = self.displays.get_mut(&cid)
                && d.conn == Some(id)
            {
                d.set_target(Some(addr));
            }
            self.maybe_ready(id);
        }
    }

    fn tick(&mut self) {
        let now = Instant::now();
        let dead: Vec<u64> = self
            .conns
            .iter()
            .filter(|(_, c)| now - c.last_seen > LIVENESS_TIMEOUT)
            .map(|(&id, _)| id)
            .collect();
        let mut failures = Vec::new();
        for (cid, d) in self.displays.iter_mut().filter(|(_, d)| d.video_open) {
            let mut route = d.route.lock().unwrap();
            let Some(r) = route.as_mut() else { continue };
            if r.failed {
                failures.push((
                    cid.clone(),
                    d.generation,
                    "video encryption failed or key exhausted",
                ));
                continue;
            }
            // Expect keepalives every 100 ms even on a static desktop.
            // Restart once after a PipeWire stall, preserving the UDP key and
            // counter. Never hold the route lock while joining a streaming thread.
            let idle = now.saturating_duration_since(r.last_packet);
            if r.recovering {
                if idle > Duration::from_secs(2) {
                    failures.push((cid.clone(), d.generation, "capture stalled after restart"));
                }
            } else if idle > Duration::from_millis(650)
                && let Some(p) = &d.pipeline
            {
                r.recovering = true;
                r.last_packet = now;
                drop(route);
                log::warn!("restarting stalled capture");
                if p.set_state(gst::State::Null)
                    .and_then(|_| p.set_state(gst::State::Playing))
                    .is_err()
                {
                    failures.push((cid.clone(), d.generation, "cannot restart capture"));
                } else {
                    d.force_keyframe(true);
                }
            }
        }
        for (cid, generation, reason) in failures {
            self.display_failed(&cid, generation, reason);
        }
        for id in dead {
            self.close_conn(id, "no traffic", false);
        }
    }

    // Displays

    fn ensure_display(
        &mut self,
        id: u64,
        video: Sealer,
        primary: Option<Output>,
        monitor: Option<String>,
        embed_cursor: bool,
        position: Option<proto::Side>,
    ) {
        let Some(conn) = self.conns.get(&id) else {
            return;
        };
        let (Some(cid), Some((w, h, hz))) = (conn.client_id.clone(), conn.mode) else {
            return;
        };
        let edge = conn.edge;
        let repair = conn.repair;
        let fec = conn.fec;
        let Some(session) = conn.session.clone() else {
            return;
        };
        // An older connection of the same client is a zombie now.
        let stale: Vec<u64> = self
            .conns
            .iter()
            .filter(|(other, c)| **other != id && c.client_id.as_deref() == Some(cid.as_str()))
            .map(|(&other, _)| other)
            .collect();
        for other in stale {
            self.close_conn(other, "replaced by a new connection", false);
        }
        let route = Some(Route {
            fec: fec.then(crate::fec::Encoder::default),
            cache: repair.then(crate::repair::Cache::default),
            addr: None,
            video,
            last_packet: Instant::now(),
            recovering: false,
            failed: false,
        });
        if let Some(d) = self.displays.get_mut(&cid) {
            if primary.is_none()
                && !d.mirror
                && d.embed_cursor == embed_cursor
                && d.position == position
                && d.monitor == monitor
                && d.vm.as_ref().is_some_and(Monitor::has_targets) == edge
                && (d.width, d.height) == (w, h)
                && (d.refresh - hz).abs() < 0.5
            {
                log::info!("reusing the virtual monitor {w}x{h} of {cid}");
                if let Some(g) = d.grace.take() {
                    g.remove();
                }
                d.session = session;
                d.conn = Some(id);
                d.activity = Activity::Video;
                d.rate.configure(0, true);
                *d.route.lock().unwrap() = route;
                d.apply();
                self.maybe_ready(id);
                return;
            }
            self.teardown(&cid, "size changed");
        }
        if self.displays.len() >= self.opts.max_clients {
            self.fail_conn(
                id,
                &format!(
                    "this server allows {} monitors at a time",
                    self.opts.max_clients
                ),
            );
            return;
        }
        let generation = self.next();
        let (w1, w2) = (self.weak.clone(), self.weak.clone());
        let (k1, k2) = (cid.clone(), cid.clone());
        let before = (edge || position.is_some())
            .then(|| Snapshot::current(&self.bus).ok())
            .flatten();
        let capture = if let Some(p) = &primary {
            Capture::Mirror(p)
        } else {
            Capture::Virtual
        };
        let vm = Monitor::start(
            &self.bus,
            (w, h, hz),
            embed_cursor,
            capture,
            move |node| {
                let w = w1.clone();
                let key = k1.clone();
                // Leave the D-Bus callback before touching the server.
                glib::idle_add_local_once(move || {
                    if let Some(s) = w.upgrade() {
                        s.borrow_mut().display_node(&key, generation, node);
                    }
                });
            },
            move || {
                let w = w2.clone();
                let key = k2.clone();
                glib::idle_add_local_once(move || {
                    if let Some(s) = w.upgrade() {
                        s.borrow_mut().display_failed(
                            &key,
                            generation,
                            "mutter closed the session",
                        );
                    }
                });
            },
        );
        match vm {
            Ok(mut vm) => {
                let placed = before.and_then(|original| {
                    match vm.identify(&original, position, monitor.as_deref()) {
                        Ok(()) => position,
                        Err(e) => {
                            log::warn!("keeping GNOME's monitor layout: {e}");
                            None
                        }
                    }
                });
                if edge && let Ok(state) = Snapshot::current(&self.bus) {
                    vm.refresh_targets(&state, self.opts.allow_displays);
                }
                let event = if primary.is_some() {
                    Event::MirrorStart
                } else {
                    Event::MonitorCreate
                };
                self.opts.audit.record(&session, event, None);
                self.displays.insert(
                    cid,
                    Display {
                        monitor,
                        mirror: primary.is_some(),
                        source: primary.map(|o| o.screen),
                        placed,
                        position,
                        embed_cursor,
                        keys: PressedSet::default(),
                        buttons: PressedSet::default(),
                        session,
                        generation,
                        width: w,
                        height: h,
                        refresh: hz,
                        vm: Some(vm),
                        pipeline: None,
                        bus_watch: None,
                        hold: Arc::new(AtomicBool::new(true)),
                        enc: None,
                        rate: media::RateControl::new(self.opts.bitrate_kbps),
                        route: Arc::new(Mutex::new(route)),
                        ready: false,
                        activity: Activity::Video,
                        video_open: false,
                        input_open: false,
                        last_keyframe: None,
                        grace: None,
                        conn: Some(id),
                    },
                );
            }
            Err(e) => {
                log::error!("cannot start the Mutter session: {e}");
                self.fail_conn(id, &format!("mutter: {e}"));
            }
        }
    }

    fn fail_conn(&mut self, id: u64, reason: &str) {
        if let Some(conn) = self.conns.get_mut(&id) {
            conn.send(&Msg::Error {
                msg: reason.to_string(),
            });
        }
        self.close_conn(id, reason, true);
    }

    fn display_node(&mut self, cid: &str, generation: u64, node: u32) {
        let Some(d) = self.displays.get_mut(cid) else {
            return;
        };
        if d.generation != generation || d.pipeline.is_some() {
            return;
        }
        let settings = SenderSettings {
            // The payloader survives reconnects, including client upgrades.
            fec: self.opts.fec,
            codec: self.opts.codec,
            bitrate_kbps: self.opts.bitrate_kbps,
            fps: d.refresh,
            encoder: self.opts.encoder,
            keepalive_ms: 100,
            mirror_size: d.mirror.then_some((d.width, d.height)),
        };
        let desc = media::sender_description(node, &settings);
        log::debug!("sender pipeline: {desc}");
        let built = (|| -> anyhow::Result<()> {
            let pipeline = gst::parse::launch(&desc)?
                .downcast::<gst::Pipeline>()
                .map_err(|_| anyhow::anyhow!("not a pipeline"))?;
            // pipewiresrc only has a provide-clock property since PipeWire 1.6.
            pipeline.use_clock(Some(&gst::SystemClock::obtain()));
            let sink = pipeline
                .by_name("sink")
                .ok_or_else(|| anyhow::anyhow!("no sink"))?;
            // Only sealed packets have a socket. A missing handoff or
            // encryption error can never put plaintext RTP on the network.
            let socket = self.udp.try_clone()?;
            let route = d.route.clone();
            sink.connect("handoff", false, move |args| {
                let buf = args[1].get::<gst::Buffer>().ok()?;
                let data = buf.map_readable().ok()?;
                let mut guard = route.lock().ok()?;
                let r = guard.as_mut()?;
                let addr = r.addr?;
                if r.send(&data, &socket, addr).is_err() {
                    r.failed = true;
                    r.addr = None;
                }
                None
            });
            let w = self.weak.clone();
            let key = cid.to_string();
            let bus_watch = pipeline.bus().unwrap().add_watch_local(move |_, msg| {
                if let Some(s) = w.upgrade() {
                    s.borrow_mut().display_bus(&key, generation, msg);
                }
                glib::ControlFlow::Continue
            })?;
            let hold = d.hold.clone();
            pipeline
                .by_name("src")
                .and_then(|src| src.static_pad("src"))
                .ok_or_else(|| anyhow::anyhow!("no source pad"))?
                .add_probe(gst::PadProbeType::BUFFER, move |_, _| {
                    if hold.load(Ordering::Relaxed) {
                        gst::PadProbeReturn::Drop
                    } else {
                        gst::PadProbeReturn::Ok
                    }
                });
            d.enc = pipeline.by_name("enc");

            d.bus_watch = Some(bus_watch);
            pipeline.set_state(gst::State::Playing)?;
            d.pipeline = Some(pipeline);
            Ok(())
        })();
        if let Err(e) = built {
            log::error!("cannot start the pipeline: {e}");
            self.display_failed(cid, generation, &format!("pipeline: {e}"));
            return;
        }
        d.ready = true;
        d.apply();
        if let Some(id) = d.conn {
            self.maybe_ready(id);
        }
    }

    fn display_bus(&mut self, cid: &str, generation: u64, msg: &gst::Message) {
        use gst::MessageView;
        match msg.view() {
            MessageView::Error(err) => {
                let src = msg.src().map(|s| s.name().to_string()).unwrap_or_default();
                log::error!(
                    "pipeline error from {src}: {} ({:?})",
                    err.error(),
                    err.debug()
                );
                let reason = err.error().to_string();
                let w = self.weak.clone();
                let key = cid.to_string();
                glib::idle_add_local_once(move || {
                    if let Some(s) = w.upgrade() {
                        s.borrow_mut().display_failed(&key, generation, &reason);
                    }
                });
            }
            MessageView::Warning(warn) => {
                let src = msg.src().map(|s| s.name().to_string()).unwrap_or_default();
                log::warn!("pipeline warning from {src}: {}", warn.error());
            }
            MessageView::Latency(_) => {
                if let Some(p) = self.displays.get(cid).and_then(|d| d.pipeline.as_ref()) {
                    let _ = p.recalculate_latency();
                }
            }
            _ => {}
        }
    }

    fn display_failed(&mut self, cid: &str, generation: u64, reason: &str) {
        let Some(d) = self.displays.get(cid) else {
            return;
        };
        if d.generation != generation {
            return;
        }
        let conn = d.conn;
        self.teardown(cid, reason);
        if let Some(id) = conn {
            self.fail_conn(id, reason);
        }
    }

    fn maybe_ready(&mut self, id: u64) {
        let Some(conn) = self.conns.get_mut(&id) else {
            return;
        };
        if conn.sent_ready || conn.udp_addr.is_none() {
            return;
        }
        let Some(cid) = conn.client_id.as_deref() else {
            return;
        };
        let Some(d) = self.displays.get_mut(cid) else {
            return;
        };
        if !d.ready || d.conn != Some(id) {
            return;
        }
        conn.sent_ready = true;
        conn.send(&Msg::Ready {
            position: d.placed,
            monitor: d.monitor.clone(),
            max_kbps: if self.opts.adaptive_bitrate
                && d.enc.as_ref().is_some_and(|e| {
                    e.find_property("bitrate")
                        .is_some_and(|p| p.flags().contains(gst::PARAM_FLAG_MUTABLE_PLAYING))
                }) {
                self.opts.bitrate_kbps
            } else {
                0
            },
            repair: conn.repair,
            fec: conn.fec,
            cursor: d.embed_cursor,
            input_only: d.mirror || d.vm.as_ref().is_some_and(Monitor::has_targets),
            clipboard: self.opts.clipboard,
            files: self.opts.clipboard && self.opts.files,
            on_demand: true,
            codec: self.opts.codec.name.to_string(),
            mirror: d.mirror,
            w: d.width,
            h: d.height,
        });
        d.force_keyframe(true);
        // Only a paired client with a verified UDP route and a working
        // display can keep the host awake. A paused viewer is still connected.
        if self.opts.keep_awake {
            let server = self.weak.clone();
            conn.sleep = Some(crate::power::Inhibitor::request(move |result| {
                let Some(server) = server.upgrade() else {
                    return;
                };
                let mut server = server.borrow_mut();
                let Some(conn) = server.conns.get_mut(&id) else {
                    return;
                };
                let event = match result {
                    Ok(lock) => {
                        conn.sleep = Some(lock);
                        log::info!("sleep inhibited for #{id}");
                        Event::SleepInhibited
                    }
                    Err(e) => {
                        conn.sleep = None;
                        log::warn!("cannot inhibit sleep for #{id}: {e:#}");
                        Event::SleepInhibitFailed
                    }
                };
                if let Some(session) = &server.conns[&id].session {
                    server.opts.audit.record(session, event, None);
                }
            }));
        }
        if conn.edge {
            self.send_layouts(&[id]);
        }
    }

    fn send_layouts(&mut self, clients: &[u64]) {
        if clients.is_empty()
            || !(self.opts.allow_mirror || self.opts.mirror || self.opts.allow_position)
        {
            return;
        }
        // One synchronous Mutter query and one encoding per notification.
        // Each connection still checks its own source and pointer targets.
        let Ok(state) = Snapshot::current(&self.bus) else {
            return;
        };
        let screens = state.screens(self.opts.allow_displays);
        let update = proto::encode(&Msg::Screens {
            screens: screens.clone(),
        });
        for &id in clients {
            let Some(conn) = self.conns.get_mut(&id) else {
                continue;
            };
            conn.tls.send(&update);
            let edge = conn.edge;
            self.update_layout(id, edge, &state, &screens);
        }
    }

    fn update_layout(&mut self, id: u64, edge: bool, state: &Snapshot, screens: &[proto::Screen]) {
        let multi = self.opts.allow_displays;
        let Some(d) = self.display_of(id) else { return };
        if let Some(source) = &d.source {
            if !screens.iter().any(|s| {
                s.connector == source.connector
                    && (s.width, s.height) == (source.width, source.height)
                    && (d.monitor.is_some() || s.primary)
            }) {
                self.fail_conn(id, "mirror source changed");
            }
            return;
        }
        let Some(vm) = d.vm.as_mut().filter(|_| edge) else {
            return;
        };
        vm.refresh_targets(state, multi);
        let desktop = vm.layout(state);
        // Older viewers only know how to inject on the primary.
        let primary = vm.primary();
        let side = desktop
            .as_ref()
            .and_then(|desk| primary?.area.adjacent_to(desk.view));
        let layout = Msg::Layout {
            side,
            width: primary.map_or(0, |p| p.width),
            height: primary.map_or(0, |p| p.height),
            desktop,
        };
        if let Some(conn) = self.conns.get_mut(&id) {
            conn.send(&layout);
        }
    }

    // Messages

    fn display_of(&mut self, id: u64) -> Option<&mut Display> {
        let cid = self.conns.get(&id)?.client_id.as_deref()?;
        self.displays.get_mut(cid).filter(|d| d.conn == Some(id))
    }

    fn handle(&mut self, id: u64, msg: Msg) {
        match msg {
            Msg::Hello {
                v,
                w,
                h,
                hz,
                id: client_id,
                hide_cursor,
                position,
                monitor,
                repair,
                fec,
                mirror,
                edge,
                on_demand,
            } => {
                let Some(conn) = self.conns.get_mut(&id) else {
                    return;
                };
                if conn.mode.is_some() {
                    return;
                }
                conn.on_demand = on_demand;
                match proto::validate_hello(v, w, h, hz) {
                    Ok(mode) => {
                        if client_id.is_empty()
                            || client_id.len() > 64
                            || !client_id
                                .bytes()
                                .all(|c| c.is_ascii_alphanumeric() || c == b'-' || c == b'_')
                        {
                            self.fail_conn(id, "invalid client id");
                            return;
                        }
                        let (Ok(pin), Ok((video, punch))) =
                            (conn.tls.peer(), conn.tls.keys(&client_id))
                        else {
                            self.fail_conn(id, "TLS key export failed");
                            return;
                        };
                        // Only the server operator can expose an existing desktop.
                        if mirror && !(self.opts.mirror || self.opts.allow_mirror) {
                            self.fail_conn(id, "mirror requests are disabled");
                            return;
                        }
                        let mirroring = self.opts.mirror || mirror;
                        if monitor.is_some()
                            && (!mirroring && !self.opts.allow_position && !self.opts.allow_mirror
                                || !mirror && mirroring)
                        {
                            self.fail_conn(id, "monitor selection not allowed");
                            return;
                        }
                        let selected = if mirroring || monitor.is_some() {
                            match Snapshot::current(&self.bus).and_then(|s| {
                                s.select(monitor.as_deref(), self.opts.allow_displays)
                                    .cloned()
                            }) {
                                Ok(p) => Some(p),
                                Err(e) => {
                                    self.fail_conn(id, &format!("display: {e}"));
                                    return;
                                }
                            }
                        } else {
                            None
                        };
                        let primary = selected.filter(|_| mirroring);
                        let mode = primary.as_ref().map_or(mode, |p| p.fit(mode.0, mode.1));
                        // A different trusted device cannot claim this display by copying the id.
                        let cid = format!("{pin}/{client_id}");
                        conn.repair = repair;
                        conn.fec = self.opts.fec && fec;
                        conn.edge = edge && self.opts.allow_mirror && primary.is_none();
                        conn.punch_key = Some(punch);
                        log::info!(
                            "client {} ({cid}) wants {}x{}@{:.2}, key exchange {}",
                            conn.peer,
                            mode.0,
                            mode.1,
                            mode.2,
                            conn.tls.key_exchange()
                        );
                        let session = Session {
                            session_id: conn.nonce.clone(),
                            client_id,
                            fingerprint: pin,
                            source: conn.peer,
                            width: mode.0,
                            height: mode.1,
                            refresh: mode.2,
                        };
                        self.opts.audit.record(&session, Event::Connect, None);
                        conn.session = Some(session);
                        conn.client_id = Some(cid);
                        conn.mode = Some(mode);
                        let position =
                            position.filter(|_| self.opts.allow_position && primary.is_none());
                        self.ensure_display(id, video, primary, monitor, !hide_cursor, position);
                    }
                    Err(e) => self.fail_conn(id, &e.to_string()),
                }
            }
            Msg::Ping {
                id: ping,
                rtt_ms,
                clock,
            } => {
                if let Some(conn) = self.conns.get_mut(&id) {
                    conn.send(&Msg::Pong {
                        id: ping,
                        clock_us: clock.then(glib::monotonic_time),
                    });
                }
                if self.opts.adaptive_bitrate
                    && let Some(d) = self.display_of(id).filter(|d| d.video_open)
                {
                    d.adjust_rate(rtt_ms);
                }
            }
            Msg::Bye => {
                if let Some(cid) = self.conns.get(&id).and_then(|c| c.client_id.clone())
                    && self.displays.get(&cid).is_some_and(|d| d.conn == Some(id))
                {
                    self.teardown(&cid, "client said goodbye");
                }
                self.close_conn(id, "goodbye", true);
            }
            Msg::VideoSettings { max_kbps, adaptive } => {
                if self.opts.adaptive_bitrate
                    && let Some(d) = self.display_of(id)
                {
                    d.rate.configure(max_kbps, adaptive);
                }
            }
            Msg::Repair { first, count } => {
                // Only the current connection can reach this cache and its
                // authenticated UDP destination. Never accept an address here.
                let Some(d) = self.display_of(id).filter(|d| d.video_open) else {
                    return;
                };
                d.rate.loss();
                let route = d.route.clone();
                let mut guard = route.lock().unwrap();
                if let Some(r) = guard.as_mut()
                    && let (Some(addr), Some(cache)) = (r.addr, &mut r.cache)
                {
                    cache.resend(first, count, Instant::now(), |packet| {
                        let _ = self.udp.send_to(packet, addr);
                    });
                }
            }
            Msg::Keyframe => {
                if let Some(d) = self.display_of(id).filter(|d| d.video_open) {
                    d.rate.loss();
                    d.force_keyframe(false);
                }
            }
            Msg::Files { id: batch, op } => self.files(id, batch, op),
            Msg::ClipboardFocus { active } => self.clipboard_focus(id, active),
            Msg::Clipboard { chunk } => {
                if let Some(host) = self
                    .conns
                    .get_mut(&id)
                    .filter(|c| c.clipboard_focused)
                    .and_then(|c| c.clipboard.as_mut())
                {
                    host.receive(chunk);
                }
            }
            Msg::InputOnly => {
                self.clipboard_end(id);
                if let Some(d) = self.display_of(id)
                    && (d.mirror || d.vm.as_ref().is_some_and(Monitor::has_targets))
                {
                    d.set_activity(Activity::InputOnly);
                }
            }
            Msg::Pause => {
                self.clipboard_end(id);
                if let Some(d) = self.display_of(id) {
                    d.set_activity(Activity::Paused);
                }
            }
            Msg::Resume => {
                if let Some(d) = self.display_of(id) {
                    d.set_activity(Activity::Video);
                }
            }
            input => {
                let Some(d) = self.display_of(id) else { return };
                let Some(vm) = d.vm.as_ref().filter(|_| d.input_open) else {
                    return;
                };
                match input {
                    Msg::PrimaryMotion { x, y } if vm.primary().is_some() => {
                        vm.physical_motion(None, x, y)
                    }
                    Msg::ScreenMotion { monitor, x, y } if vm.has_targets() => {
                        vm.physical_motion(Some(&monitor), x, y)
                    }
                    Msg::Motion { x, y }
                        if (0.0..f64::from(d.width)).contains(&x)
                            && (0.0..f64::from(d.height)).contains(&y) =>
                    {
                        vm.motion(x, y)
                    }
                    Msg::Button {
                        b: b @ 0x110..=0x114,
                        p,
                    } if d.buttons.update(b, p) => vm.button(b, p),
                    Msg::Key {
                        k: k @ 1..=0x2ff,
                        p,
                    } if d.keys.update(k, p) => vm.key(k, p),
                    Msg::Scroll {
                        dx,
                        dy,
                        f: f @ (2 | 4 | 5),
                    } if dx.abs() <= 8192.0 && dy.abs() <= 8192.0 => vm.axis(dx, dy, f),
                    Msg::ScrollDiscrete {
                        a: a @ 0..=1,
                        n: n @ (-1 | 1),
                    } => vm.axis_discrete(a, n),
                    _ => return,
                }
                if let Some(conn) = self.conns.get_mut(&id) {
                    conn.inputs = conn.inputs.saturating_add(1);
                }
            }
        }
    }

    fn screen_shield_changed(&mut self, active: bool) {
        self.shield_active = active;
        if active {
            // Nothing copied before the lock can be fetched afterwards.
            for conn in self.conns.values_mut() {
                conn.offered.clear();
                conn.announced = None;
                conn.wanted.clear();
            }
        }
        // Only one connection can hold the clipboard. Dropping Host cancels
        // reads and discards partial transfers. On unlock subscribe anew so
        // the selection present during the lock is never exported.
        if active {
            for conn in self.conns.values_mut() {
                conn.paste_files = None;
                conn.clipboard = None;
            }
        } else if let Some((&id, _)) = self.conns.iter().find(|(_, c)| c.clipboard_focused) {
            self.clipboard_focus(id, true);
        }
    }

    /// The display went away, so its clipboard does too.
    fn clipboard_end(&mut self, id: u64) {
        self.clipboard_focus(id, false);
        if let Some(conn) = self.conns.get_mut(&id) {
            conn.clipboard = None;
        }
    }

    fn clipboard_focus(&mut self, id: u64, active: bool) {
        if !self.opts.clipboard {
            return;
        }
        if !active {
            if let Some(conn) = self.conns.get_mut(&id) {
                conn.clipboard_focused = false;
                conn.paste_files = None;
                if !conn.on_demand {
                    conn.clipboard = None;
                } else if let Some(host) = &conn.clipboard {
                    // Kept, to learn whether something is copied meanwhile.
                    host.pause();
                }
            }
            return;
        }
        let Some(path) = self
            .display_of(id)
            .filter(|d| d.video_open)
            .and_then(|d| d.vm.as_ref())
            .map(|vm| vm.rd_path.clone())
        else {
            return;
        };
        // One system clipboard. Do not bridge selections across paired clients.
        let busy = self
            .conns
            .iter()
            .any(|(&other, c)| other != id && c.clipboard_focused);
        if !busy {
            for (_, other) in self.conns.iter_mut().filter(|(other, _)| **other != id) {
                other.clipboard = None;
            }
        }
        let shield = self.shield_active;
        let list_files = self.opts.files;
        let Some(conn) = self.conns.get_mut(&id) else {
            return;
        };
        if !conn.sent_ready || (conn.clipboard_focused && conn.clipboard.is_some()) {
            return;
        }
        if !busy && shield {
            conn.clipboard_focused = true;
            return;
        }
        if !busy && let Some(host) = &conn.clipboard {
            let missed = host.resume();
            conn.clipboard_focused = true;
            if missed {
                conn.send(&Msg::ClipboardOwner {
                    cleared: false,
                    away: true,
                    refused: false,
                });
            }
            return;
        }
        let weak = self.weak.clone();
        let on_demand = conn.on_demand;
        if !busy
            && let Ok(host) = crate::clipboard::Host::enable(
                &self.bus,
                &path,
                on_demand && list_files,
                move |change| {
                    if let Some(s) = weak.upgrade()
                        && let Some(c) = s
                            .borrow_mut()
                            .conns
                            .get_mut(&id)
                            .filter(|c| c.clipboard.is_some())
                    {
                        use crate::clipboard::{Change, Selection};
                        match change {
                            Change::Owner { cleared, files } => c.send(&Msg::ClipboardOwner {
                                cleared,
                                away: false,
                                refused: files && on_demand && !list_files,
                            }),
                            Change::Data(Selection::Bytes(content), ..) => {
                                content.send(|m| c.send(m))
                            }
                            Change::Data(Selection::Files(paths), Some(batch), cut)
                                if on_demand =>
                            {
                                c.list_files(batch, paths, cut)
                            }
                            Change::Data(Selection::Files(paths), Some(batch), _) => c.start_files(
                                weak.clone(),
                                id,
                                batch,
                                crate::files::Job::Send {
                                    paths,
                                    drop: false,
                                    tree: false,
                                },
                            ),
                            Change::Data(..) => (),
                            Change::Wanted(waiting) => c.wanted(waiting),
                        }
                    }
                },
            )
        {
            conn.clipboard_focused = true;
            conn.clipboard = Some(host);
        } else {
            conn.clipboard_focused = false;
            conn.send(&Msg::ClipboardFocus { active: false });
        }
    }

    fn shutdown(&mut self) {
        let ids: Vec<u64> = self.conns.keys().copied().collect();
        for id in ids {
            self.close_conn(id, "server stopping", true);
        }
        let cids: Vec<String> = self.displays.keys().cloned().collect();
        for cid in cids {
            self.teardown(&cid, "server stopping");
        }
    }
}

pub fn run(opts: ServeOptions) -> anyhow::Result<()> {
    if opts.files && !opts.clipboard {
        log::warn!("file transfers stay off: they need clipboard sharing too (--clipboard)");
    }
    log::info!(
        "{} target-usage={} rate-control={}",
        opts.codec.encoder,
        opts.encoder.target_usage,
        if opts.encoder.vbr { "vbr" } else { "cbr" }
    );
    let main_loop = glib::MainLoop::new(None, false);
    let server = Server::new(opts)?;
    for sig in [libc_sigint(), libc_sigterm()] {
        let s = server.clone();
        let l = main_loop.clone();
        glib_unix::unix_signal_add_local(sig, move || {
            s.borrow_mut().shutdown();
            l.quit();
            glib::ControlFlow::Break
        });
    }
    main_loop.run();
    Ok(())
}

const fn libc_sigint() -> i32 {
    2
}

const fn libc_sigterm() -> i32 {
    15
}
