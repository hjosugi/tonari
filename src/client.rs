//! The window on the PC whose screen, keyboard and mouse are lent out.
//!
//! The window shows the remote virtual monitor, normally fullscreen. While it
//! has focus every key, click and scroll goes to the remote machine, system
//! shortcuts included. The pointer is the local one, drawn by the local
//! compositor, so it moves without any network delay; only its position is
//! sent.

use std::cell::RefCell;
use std::net::IpAddr;
use std::rc::{Rc, Weak};
use std::time::Duration;

use gstreamer::prelude::{ElementExt, PadExt};
use gtk4::prelude::*;
use gtk4::{gdk, gio, glib, graphene};

use crate::geometry;
use crate::inputmap::{self, Hotkey, PressedSet, ScrollKind};
use crate::link::{Hello, Link, LinkEvent};
use crate::media;
use crate::proto::Msg;
use crate::receiver::{Receiver, ReceiverEvent};

#[derive(Clone)]
pub struct ConnectOptions {
    pub mirror: bool,
    pub tls: openssl::ssl::SslContext,
    pub host: String,
    pub port: u16,
    pub monitor: u32,
    pub size: Option<(u32, u32)>,
    pub refresh: Option<f64>,
    pub windowed: bool,
    pub grab_shortcuts: bool,
    pub stats: bool,
}

const CSS: &str = "
window.tonari { background-color: #000000; }
.tonari-status {
  color: #ffffff;
  background-color: rgba(0, 0, 0, 0.75);
  font-size: 1rem;
  padding: 12px 16px;
  border-radius: 6px;
}
.tonari-stats {
  color: #ffffff;
  background-color: rgba(0, 0, 0, 0.75);
  font-size: 0.875rem;
  font-feature-settings: \"tnum\";
  padding: 4px 8px;
}
";

struct Client {
    opts: ConnectOptions,
    host_ip: IpAddr,
    request: (u32, u32, f64),
    client_id: String,
    window: gtk4::ApplicationWindow,
    picture: gtk4::Picture,
    status: gtk4::Label,
    stats: gtk4::Label,
    link: Option<Link>,
    receiver: Option<Receiver>,
    stream: (u32, u32),
    keys: PressedSet,
    buttons: PressedSet,
    pointer: (f64, f64),
    hidden: bool,
    quitting: bool,
    retry_delay: Duration,
    retry: Option<glib::SourceId>,
    weak: Weak<RefCell<Client>>,
}

type Shared = Rc<RefCell<Client>>;

/// Pick the monitor size to ask for: the chosen local monitor in device pixels.
fn local_mode(opts: &ConnectOptions) -> (u32, u32, f64, Option<gdk::Monitor>) {
    let display = gdk::Display::default().expect("no display");
    let monitors = display.monitors();
    let monitor = monitors
        .item(opts.monitor)
        .and_then(|o| o.downcast::<gdk::Monitor>().ok());
    let (mut w, mut h, mut hz) = (1920, 1080, 60.0);
    if let Some(m) = &monitor {
        let g = m.geometry();
        let scale = m.scale();
        w = (f64::from(g.width()) * scale).round() as u32;
        h = (f64::from(g.height()) * scale).round() as u32;
        let mhz = m.refresh_rate();
        if mhz > 0 {
            hz = f64::from(mhz) / 1000.0;
        }
    }
    if let Some((sw, sh)) = opts.size {
        (w, h) = (sw, sh);
    }
    if let Some(r) = opts.refresh {
        hz = r;
    }
    (w & !1, h & !1, hz, monitor)
}

pub fn run(opts: ConnectOptions, host_ip: IpAddr, client_id: String) -> anyhow::Result<()> {
    gstreamer::init()?;
    let app = gtk4::Application::builder()
        .application_id(crate::APP_ID)
        .flags(gio::ApplicationFlags::HANDLES_COMMAND_LINE)
        .build();
    let state: Rc<RefCell<Option<Shared>>> = Rc::new(RefCell::new(None));

    let toggle = gio::SimpleAction::new("toggle", None);
    {
        let state = state.clone();
        toggle.connect_activate(move |_, _| {
            if let Some(c) = state.borrow().as_ref() {
                Client::toggle(c);
            }
        });
    }
    app.add_action(&toggle);

    // Ctrl+C or SIGTERM: say goodbye so the server drops the monitor at once.
    for sig in [2, 15] {
        let state = state.clone();
        let app = app.clone();
        glib_unix::unix_signal_add_local(sig, move || {
            if let Some(c) = state.borrow().as_ref() {
                Client::quit(c);
            }
            app.quit();
            glib::ControlFlow::Break
        });
    }
    // A second invocation for the same peer can change capture mode without
    // spawning a competing client. Never retarget an active input session.
    let mode = if opts.mirror { "mirror" } else { "extend" };
    let endpoint = format!("{}:{}", opts.host, opts.port);
    let expected = endpoint.clone();
    app.connect_command_line(move |app, cmd| {
        let args = cmd.arguments();
        if args.len() != 3 || args[1] != expected.as_str() {
            return glib::ExitCode::FAILURE;
        }
        if let Some(c) = state.borrow().as_ref() {
            let mirror = args[2] == "mirror";
            if c.borrow().opts.mirror == mirror {
                Client::toggle(c);
            } else {
                Client::switch_mode(c, mirror);
            }
        } else {
            let c = Client::build(app, opts.clone(), host_ip, client_id.clone());
            *state.borrow_mut() = Some(c);
        }
        glib::ExitCode::SUCCESS
    });
    anyhow::ensure!(
        app.run_with_args(&["tonari", &endpoint, mode]) == glib::ExitCode::SUCCESS,
        "close the other tonari window before connecting to a different host"
    );
    Ok(())
}

impl Client {
    fn build(
        app: &gtk4::Application,
        opts: ConnectOptions,
        host_ip: IpAddr,
        client_id: String,
    ) -> Shared {
        let display = gdk::Display::default().expect("no display");
        let css = gtk4::CssProvider::new();
        css.load_from_string(CSS);
        gtk4::style_context_add_provider_for_display(
            &display,
            &css,
            gtk4::STYLE_PROVIDER_PRIORITY_APPLICATION,
        );

        let (w, h, hz, monitor) = local_mode(&opts);
        let window = gtk4::ApplicationWindow::builder()
            .application(app)
            .title(format!("tonari: {}", opts.host))
            .default_width(1280)
            .default_height(720)
            .build();
        window.add_css_class("tonari");

        let picture = gtk4::Picture::new();
        picture.set_content_fit(gtk4::ContentFit::Contain);
        picture.set_hexpand(true);
        picture.set_vexpand(true);
        picture.set_can_shrink(true);
        // Lets GTK hand DMA-BUF frames to the compositor as a subsurface.
        let offload = gtk4::GraphicsOffload::new(Some(&picture));

        let status = gtk4::Label::new(None);
        status.add_css_class("tonari-status");
        status.set_halign(gtk4::Align::Center);
        status.set_valign(gtk4::Align::Center);
        status.set_wrap(true);
        status.set_max_width_chars(60);

        let stats = gtk4::Label::new(None);
        stats.add_css_class("tonari-stats");
        stats.set_halign(gtk4::Align::Start);
        stats.set_valign(gtk4::Align::End);
        stats.set_margin_start(16);
        stats.set_margin_bottom(16);
        stats.set_visible(opts.stats);

        let overlay = gtk4::Overlay::new();
        overlay.set_child(Some(&offload));
        overlay.add_overlay(&status);
        overlay.add_overlay(&stats);
        window.set_child(Some(&overlay));

        let client = Rc::new_cyclic(|weak| {
            RefCell::new(Client {
                opts: opts.clone(),
                host_ip,
                request: (w, h, hz),
                client_id,
                window: window.clone(),
                picture: picture.clone(),
                status,
                stats,
                link: None,
                receiver: None,
                stream: (w, h),
                keys: PressedSet::default(),
                buttons: PressedSet::default(),
                pointer: (0.0, 0.0),
                hidden: false,
                quitting: false,
                retry_delay: Duration::from_millis(500),
                retry: None,
                weak: weak.clone(),
            })
        });

        let input = gtk4::EventControllerLegacy::new();
        input.set_propagation_phase(gtk4::PropagationPhase::Capture);
        {
            let weak = Rc::downgrade(&client);
            input.connect_event(move |_, event| {
                let Some(c) = weak.upgrade() else {
                    return glib::Propagation::Proceed;
                };
                let (propagation, hotkey) = c.borrow_mut().on_input(event);
                if let Some(h) = hotkey {
                    let weak = weak.clone();
                    // Act outside the event handler and the borrow.
                    glib::idle_add_local_once(move || {
                        if let Some(c) = weak.upgrade() {
                            Client::hotkey(&c, h);
                        }
                    });
                }
                propagation
            });
        }
        window.add_controller(input);

        {
            let weak = Rc::downgrade(&client);
            window.connect_is_active_notify(move |_| {
                if let Some(c) = weak.upgrade() {
                    c.borrow_mut().focus_changed();
                }
            });
        }
        {
            let weak = Rc::downgrade(&client);
            window.connect_realize(move |w| {
                let Some(toplevel) = w.surface().and_then(|s| s.downcast::<gdk::Toplevel>().ok())
                else {
                    return;
                };
                let weak = weak.clone();
                toplevel.connect_state_notify(move |t| {
                    if let Some(c) = weak.upgrade() {
                        let hidden = t.state().intersects(
                            gdk::ToplevelState::MINIMIZED | gdk::ToplevelState::SUSPENDED,
                        );
                        c.borrow_mut().set_hidden(hidden);
                    }
                });
            });
        }
        {
            let weak = Rc::downgrade(&client);
            window.connect_close_request(move |_| {
                if let Some(c) = weak.upgrade() {
                    Client::quit(&c);
                }
                glib::Propagation::Proceed
            });
        }
        {
            let weak = Rc::downgrade(&client);
            glib::timeout_add_local(Duration::from_secs(1), move || {
                let Some(c) = weak.upgrade() else {
                    return glib::ControlFlow::Break;
                };
                c.borrow().update_stats();
                glib::ControlFlow::Continue
            });
        }

        if !opts.windowed {
            match &monitor {
                Some(m) => window.fullscreen_on_monitor(m),
                None => window.fullscreen(),
            }
        }
        window.present();
        Client::connect(&client);
        client
    }

    fn set_status(&self, text: Option<&str>) {
        match text {
            Some(t) => {
                self.status.set_text(t);
                self.status.set_visible(true);
            }
            None => self.status.set_visible(false),
        }
    }

    fn connect(this: &Shared) {
        let mut c = this.borrow_mut();
        c.retry = None;
        if c.quitting {
            return;
        }
        let (w, h, hz) = c.request;
        c.set_status(Some(&format!(
            "Connecting to {} ({}x{} @ {:.0} Hz)…",
            c.opts.host, w, h, hz
        )));
        let weak = c.weak.clone();
        let hello = Hello {
            mirror: c.opts.mirror,
            width: w,
            height: h,
            refresh: hz,
            client_id: c.client_id.clone(),
        };
        let result = Link::connect(&c.opts.tls, c.host_ip, c.opts.port, hello, move |ev| {
            if let Some(c) = weak.upgrade() {
                Client::on_link(&c, ev);
            }
        });
        match result {
            Ok(link) => c.link = Some(link),
            Err(e) => {
                let reason = e.to_string();
                drop(c);
                Client::schedule_retry(this, &reason);
            }
        }
    }

    fn schedule_retry(this: &Shared, reason: &str) {
        let mut c = this.borrow_mut();
        if c.quitting || c.retry.is_some() {
            return;
        }
        let delay = c.retry_delay;
        c.retry_delay = (delay * 2).min(Duration::from_secs(5));
        c.set_status(Some(&format!(
            "Disconnected from {}: {reason}\nRetrying…",
            c.opts.host
        )));
        let weak = c.weak.clone();
        c.retry = Some(glib::timeout_add_local_once(delay, move || {
            if let Some(c) = weak.upgrade() {
                Client::connect(&c);
            }
        }));
    }

    fn on_link(this: &Shared, ev: LinkEvent) {
        match ev {
            LinkEvent::Ready {
                codec,
                width,
                height,
                udp,
                video,
            } => {
                let mut c = this.borrow_mut();
                let Some(codec) = media::codec(&codec) else {
                    c.set_status(Some(&format!(
                        "The server sends {codec}, which this client cannot decode"
                    )));
                    return;
                };
                let weak = c.weak.clone();
                let receiver = Receiver::new(
                    codec,
                    &udp,
                    video,
                    "gtk4paintablesink name=sink sync=false",
                    move |ev| {
                        let Some(c) = weak.upgrade() else { return };
                        match ev {
                            ReceiverEvent::KeyframeNeeded => {
                                let c = c.borrow();
                                if !c.hidden {
                                    c.send(&Msg::Keyframe);
                                }
                            }
                            ReceiverEvent::Error(e) => {
                                let link = c.borrow_mut().link.take();
                                if let Some(l) = link {
                                    l.close(&format!("video: {e}"));
                                }
                            }
                        }
                    },
                );
                let receiver = match receiver.and_then(|r| r.start().map(|()| r)) {
                    Ok(r) => r,
                    Err(e) => {
                        c.set_status(Some(&format!("Cannot play the video: {e}")));
                        return;
                    }
                };
                let paintable = receiver.sink.property::<gdk::Paintable>("paintable");
                c.picture.set_paintable(Some(&paintable));
                {
                    // How frames reach GTK decides whether there is a copy:
                    // memory:DMABuf means the decoder's buffers go straight
                    // to the compositor.
                    let sink = receiver.sink.clone();
                    glib::timeout_add_local_once(Duration::from_secs(2), move || {
                        if let Some(caps) = sink.static_pad("sink").and_then(|p| p.current_caps()) {
                            log::info!("display caps: {caps}");
                        }
                    });
                }
                c.receiver = Some(receiver);
                c.stream = (width, height);
                c.retry_delay = Duration::from_millis(500);
                c.set_status(None);
                log::info!("showing {}x{} {}", width, height, codec.name);
                if c.hidden {
                    c.send(&Msg::Pause);
                }
            }
            LinkEvent::ServerError(msg) => {
                this.borrow()
                    .set_status(Some(&format!("{}: {msg}", this.borrow().opts.host)));
            }
            LinkEvent::Closed(reason) => {
                {
                    let mut c = this.borrow_mut();
                    c.link = None;
                    c.receiver = None;
                    c.picture.set_paintable(None::<&gdk::Paintable>);
                    // The server lost everything we held down along with us.
                    c.keys.release_all();
                    c.buttons.release_all();
                }
                Client::schedule_retry(this, &reason);
            }
        }
    }

    fn send(&self, msg: &Msg) {
        if let Some(l) = &self.link
            && l.is_ready()
        {
            l.send(msg);
        }
    }

    fn release_remote(&mut self) {
        for k in self.keys.release_all() {
            self.send(&Msg::Key { k, p: false });
        }
        for b in self.buttons.release_all() {
            self.send(&Msg::Button { b, p: false });
        }
    }

    fn focus_changed(&mut self) {
        let active = self.window.is_active();
        if !active {
            self.release_remote();
        }
        if !self.opts.grab_shortcuts {
            return;
        }
        if let Some(t) = self
            .window
            .surface()
            .and_then(|s| s.downcast::<gdk::Toplevel>().ok())
        {
            if active {
                t.inhibit_system_shortcuts(None::<&gdk::Event>);
            } else {
                t.restore_system_shortcuts();
            }
        }
    }

    fn set_hidden(&mut self, hidden: bool) {
        if hidden == self.hidden {
            return;
        }
        self.hidden = hidden;
        if hidden {
            self.release_remote();
            self.send(&Msg::Pause);
        } else {
            self.send(&Msg::Resume);
        }
    }

    /// Map directly into stream pixels. Ignore letterbox bars except
    /// while dragging a pressed button out of the picture.
    fn stream_point(&self, event: &gdk::Event) -> Option<(f64, f64, bool)> {
        let (x, y) = event.position()?;
        let (tx, ty) = self.window.surface_transform();
        let p = self.window.compute_point(
            &self.picture,
            &graphene::Point::new((x - tx) as f32, (y - ty) as f32),
        )?;
        Some(geometry::to_stream(
            f64::from(p.x()),
            f64::from(p.y()),
            f64::from(self.picture.width()),
            f64::from(self.picture.height()),
            self.stream.0,
            self.stream.1,
        ))
    }

    fn on_input(&mut self, event: &gdk::Event) -> (glib::Propagation, Option<Hotkey>) {
        use gdk::EventType as T;
        use glib::Propagation::{Proceed, Stop};
        let ready = self.link.as_ref().is_some_and(Link::is_ready);
        match event.event_type() {
            T::KeyPress | T::KeyRelease => {
                let Some(k) = event.downcast_ref::<gdk::KeyEvent>() else {
                    return (Proceed, None);
                };
                let Some(code) = inputmap::evdev_key(k.keycode()) else {
                    return (Proceed, None);
                };
                let pressed = event.event_type() == T::KeyPress;
                if pressed {
                    let m = k.modifier_state();
                    if let Some(h) = inputmap::hotkey(
                        code,
                        m.contains(gdk::ModifierType::CONTROL_MASK),
                        m.contains(gdk::ModifierType::ALT_MASK),
                        m.contains(gdk::ModifierType::SHIFT_MASK),
                    ) {
                        // Ctrl, Alt and Shift already reached the server.
                        self.release_remote();
                        return (Stop, Some(h));
                    }
                }
                if !ready {
                    return (Proceed, None);
                }
                if pressed {
                    if self.keys.press(code) {
                        self.send(&Msg::Key { k: code, p: true });
                    }
                } else if self.keys.release(code) {
                    self.send(&Msg::Key { k: code, p: false });
                }
                (Stop, None)
            }
            T::MotionNotify => {
                if !ready {
                    return (Proceed, None);
                }
                let Some((x, y, inside)) = self.stream_point(event) else {
                    return (Proceed, None);
                };
                if !inside && self.buttons.is_empty() {
                    return (Proceed, None);
                }
                if (x, y) != self.pointer {
                    self.pointer = (x, y);
                    self.send(&Msg::Motion { x, y });
                }
                (Stop, None)
            }
            T::ButtonPress | T::ButtonRelease => {
                if !ready {
                    return (Proceed, None);
                }
                let Some(b) = event.downcast_ref::<gdk::ButtonEvent>() else {
                    return (Proceed, None);
                };
                let Some(code) = inputmap::evdev_button(b.button()) else {
                    return (Proceed, None);
                };
                if event.event_type() == T::ButtonPress {
                    let Some((x, y, inside)) = self.stream_point(event) else {
                        return (Proceed, None);
                    };
                    if !inside {
                        return (Proceed, None);
                    }
                    self.pointer = (x, y);
                    self.send(&Msg::Motion { x, y });
                    if self.buttons.press(code) {
                        self.send(&Msg::Button { b: code, p: true });
                    }
                    (Stop, None)
                } else if self.buttons.release(code) {
                    self.send(&Msg::Button { b: code, p: false });
                    (Stop, None)
                } else {
                    (Proceed, None)
                }
            }
            T::Scroll => {
                if !ready {
                    return (Proceed, None);
                }
                let Some(s) = event.downcast_ref::<gdk::ScrollEvent>() else {
                    return (Proceed, None);
                };
                if !self.stream_point(event).is_some_and(|p| p.2) {
                    return (Proceed, None);
                }
                let (dx, dy) = s.deltas();
                let kind = match s.direction() {
                    gdk::ScrollDirection::Up => ScrollKind::Up,
                    gdk::ScrollDirection::Down => ScrollKind::Down,
                    gdk::ScrollDirection::Left => ScrollKind::Left,
                    gdk::ScrollDirection::Right => ScrollKind::Right,
                    _ if s.unit() == gdk::ScrollUnit::Wheel => ScrollKind::Wheel,
                    _ => ScrollKind::Surface,
                };
                if let Some(msg) = inputmap::scroll_message(kind, dx, dy, s.is_stop()) {
                    self.send(&msg);
                }
                (Stop, None)
            }
            _ => (Proceed, None),
        }
    }

    fn hotkey(this: &Shared, h: Hotkey) {
        let window = this.borrow().window.clone();
        match h {
            Hotkey::Local => window.minimize(),
            Hotkey::Quit => window.close(),
            Hotkey::Fullscreen => {
                if window.is_fullscreen() {
                    window.unfullscreen();
                } else {
                    window.fullscreen();
                }
            }
            Hotkey::Mirror => {
                let mirror = !this.borrow().opts.mirror;
                Self::switch_mode(this, mirror);
            }
            Hotkey::Stats => {
                let c = this.borrow();
                c.stats.set_visible(!c.stats.is_visible());
            }
        }
    }

    fn switch_mode(this: &Shared, mirror: bool) {
        if mirror
            && this
                .borrow()
                .link
                .as_ref()
                .is_some_and(|l| l.is_ready() && !l.allows_mirror())
        {
            let c = this.borrow();
            c.set_status(Some(
                "Mirror unavailable. Update the server and set [server] allow_mirror = true.",
            ));
            let weak = c.weak.clone();
            glib::timeout_add_local_once(Duration::from_secs(4), move || {
                if let Some(c) = weak.upgrade()
                    && c.borrow().link.as_ref().is_some_and(Link::is_ready)
                {
                    c.borrow().set_status(None);
                }
            });
            return;
        }
        // Release held keys and end the previous capture before requesting
        // the other mode. quit suppresses automatic retries during teardown.
        Self::quit(this);
        let window = {
            let mut c = this.borrow_mut();
            c.quitting = false;
            c.opts.mirror = mirror;
            c.retry_delay = Duration::from_millis(500);
            c.window.clone()
        };
        window.present();
        Self::connect(this);
    }

    fn toggle(this: &Shared) {
        let window = this.borrow().window.clone();
        if window.is_active() && !this.borrow().hidden {
            window.minimize();
        } else {
            window.present();
        }
    }

    fn quit(this: &Shared) {
        let (link, retry) = {
            let mut c = this.borrow_mut();
            c.quitting = true;
            c.release_remote();
            (c.link.take(), c.retry.take())
        };
        if let Some(r) = retry {
            r.remove();
        }
        if let Some(l) = link {
            l.close_with_bye();
        }
        this.borrow_mut().receiver = None;
    }

    fn update_stats(&self) {
        if !self.stats.is_visible() {
            if let Some(r) = &self.receiver {
                r.take_stats();
            }
            return;
        }
        let Some(r) = &self.receiver else {
            self.stats.set_text("no video");
            return;
        };
        let (frames, bytes) = r.take_stats();
        let rtt = self
            .link
            .as_ref()
            .and_then(Link::rtt_ms)
            .map(|v| format!(" · RTT {v:.0} ms"))
            .unwrap_or_default();
        log::debug!("{frames} fps, {:.1} Mbit/s{rtt}", bytes as f64 * 8.0 / 1e6);
        self.stats.set_text(&format!(
            "{}x{} · {frames} fps · {:.1} Mbit/s{rtt}",
            self.stream.0,
            self.stream.1,
            bytes as f64 * 8.0 / 1e6
        ));
    }
}

/// Ask a running client window to show or hide itself.
pub fn toggle_running() -> anyhow::Result<()> {
    let app = gio::Application::new(Some(crate::APP_ID), gio::ApplicationFlags::empty());
    app.register(gio::Cancellable::NONE)?;
    if !app.is_remote() {
        anyhow::bail!("no tonari window is running");
    }
    app.activate_action("toggle", None);
    // Make sure the D-Bus message leaves before the process exits.
    if let Some(bus) = app.dbus_connection() {
        bus.flush_sync(gio::Cancellable::NONE)?;
    }
    Ok(())
}
