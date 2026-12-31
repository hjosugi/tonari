//! The window on the PC whose screen, keyboard and mouse are lent out.
//!
//! The window shows the remote virtual monitor, normally fullscreen. While it
//! has input focus, keys and clicks go to the remote machine, system
//! shortcuts included. The server can composite the actual desktop cursor.
//! Keep a local fallback for older servers and high-latency connections.
mod displays;
pub use displays::{Selection, selector};
mod edge;
mod edge_geometry;
mod files;
mod settings;

use std::cell::RefCell;
use std::collections::VecDeque;
use std::net::IpAddr;
use std::rc::{Rc, Weak};
use std::time::{Duration, Instant};

use gstreamer::prelude::{ElementExt, PadExt};
use gtk4::prelude::*;
use gtk4::{gdk, gio, glib, graphene};

use crate::clipboard;
use crate::geometry;
use crate::inputmap::{self, Hotkey, PressedSet, ScrollKind};
use crate::link::{Hello, Link, LinkEvent};
use crate::media;
use crate::proto::Msg;
use crate::receiver::{Receiver, ReceiverEvent};

#[derive(
    Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum, serde::Serialize, serde::Deserialize,
)]
pub enum CursorMode {
    Remote,
    Local,
    Both,
}

// Only explicit CLI choices go to an already running window. Re-reading the
// defaults there would reset live settings or silently restore input.
#[derive(serde::Serialize, serde::Deserialize, Default, PartialEq)]
pub struct ViewUpdate {
    #[serde(default)]
    pub selection: Option<Selection>,
    #[serde(default)]
    pub relative_to: Option<String>,
    pub position: Option<crate::proto::Side>,
    pub monitor: Option<u32>,
    pub size: Option<(u32, u32)>,
    pub refresh: Option<f64>,
    pub max_kbps: Option<u32>,
    pub cursor: Option<CursorMode>,
    pub edge: Option<bool>,
    pub side: Option<crate::proto::Side>,
    pub stats: bool,
    pub windowed: bool,
    pub no_grab: bool,
}

impl ViewUpdate {
    fn apply(&self, c: &Client) -> ConnectOptions {
        let mut next = c.opts.clone();
        if let Some(selection) = &self.selection {
            next.selection = selection.clone();
        }
        if let Some(name) = &self.relative_to {
            next.relative_to = (name != "primary").then(|| name.clone());
        }
        next.position = self.position.or(next.position);
        next.monitor = self.monitor.unwrap_or(next.monitor);
        next.size = self.size.or(next.size);
        next.refresh = self.refresh.or(next.refresh);
        next.max_kbps = self.max_kbps.unwrap_or(next.max_kbps);
        next.cursor = self.cursor.unwrap_or(next.cursor);
        if let Some(edge) = self.edge {
            next.edge = edge;
            if edge {
                next.side = self.side;
            }
        }
        next.windowed = self.windowed || !c.window.is_fullscreen();
        next.stats = self.stats || c.stats.is_visible();
        next.grab_shortcuts &= !self.no_grab;
        next
    }

    /// The options to apply, or why this window cannot use them.
    fn checked(&self, c: &Client, mirror: bool) -> Result<ConnectOptions, &'static str> {
        let mut next = self.apply(c);
        next.mirror = mirror;
        if (mirror || !next.selection.0.is_empty())
            && c.link
                .as_ref()
                .is_some_and(|l| l.is_ready() && !l.allows_mirror())
        {
            return Err("接続先がミラー共有を許可していません");
        }
        let monitors = gdk::Display::default().map_or(0, |d| d.monitors().n_items());
        let mirrors = self.selection.iter().flat_map(|s| &s.0);
        if self
            .monitor
            .into_iter()
            .chain(mirrors.filter_map(|v| v.local))
            .any(|m| m >= monitors)
        {
            return Err("指定した手元の画面がありません。番号は 0 から数えます");
        }
        if c.receiver.is_some() && (self.selection.is_some() || self.relative_to.is_some()) {
            let name = |s: &str| crate::link::resolve(&c.screens, s);
            let mut known = next.selection.pin(&c.screens).is_ok()
                && next.selection.0.iter().all(|v| name(&v.source).is_some());
            if !mirror && let Some(anchor) = &next.relative_to {
                // A live update need not reconnect. Pin numbers now, before
                // settings can be saved or the host can reorder its screens.
                if let Some(connector) = name(anchor) {
                    next.relative_to = Some(connector);
                } else if self.relative_to.is_some() || next.active_anchor().is_some() {
                    known = false;
                }
            }
            if !known {
                return Err(
                    "指定した画面を使えません。接続先の画面一覧と共有設定を確認してください",
                );
            }
        }
        Ok(next)
    }
}

impl CursorMode {
    fn name(self) -> &'static str {
        match self {
            Self::Remote => "remote",
            Self::Local => "local",
            Self::Both => "both",
        }
    }
}

#[derive(Clone)]
pub struct ConnectOptions {
    pub selection: Selection,
    pub relative_to: Option<String>,
    pub position: Option<crate::proto::Side>,
    pub repair: bool,
    pub adaptive: bool,
    pub max_kbps: u32,
    pub mirror: bool,
    pub edge: bool,
    pub protect_corners: bool,
    pub view_only: bool,
    pub side: Option<crate::proto::Side>,
    pub reconnect: bool,
    pub cursor: CursorMode,
    pub clipboard: bool,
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
.tonari-bar { min-height: 32px; padding: 0 4px; }
.tonari-bar > windowhandle > box { border-spacing: 4px; }
.tonari-chip { padding: 4px 10px; border-radius: 6px;
  background: alpha(currentColor, 0.08); }
.tonari-bar button, button.tonari-control {
  padding: 2px;
  min-height: 24px;
  min-width: 24px;
  margin: 0;
}
button.tonari-control image { -gtk-icon-size: 16px; }
.tonari-status {
  color: #ffffff;
  background-color: rgba(0, 0, 0, 0.75);
  font-size: 1rem;
  padding: 12px 16px;
  border-radius: 6px;
}
.tonari-hint { font-size: 0.875rem; }
.tonari-stats {
  color: #ffffff;
  background-color: rgba(0, 0, 0, 0.75);
  font-size: 0.875rem;
  font-feature-settings: \"tnum\";
  padding: 4px 8px;
}
";

struct Click {
    task: glib::JoinHandle<()>,
    /// The button came up again before the press was sent.
    released: bool,
}

struct Paste {
    task: glib::JoinHandle<()>,
    held: PressedSet,
    events: Vec<Msg>,
}

struct Client {
    parent: Option<Weak<RefCell<Client>>>,
    children: Vec<Shared>,
    other_selection: Option<Selection>,
    screens: Vec<crate::proto::Screen>,
    opts: ConnectOptions,
    host_ip: IpAddr,
    request: (u32, u32, f64),
    client_id: String,
    window: gtk4::ApplicationWindow,
    picture: gtk4::Picture,
    status: gtk4::Label,
    stats: gtk4::Label,
    stats_since: Instant,
    round_trips: VecDeque<f64>,
    view_indicator: gtk4::Label,
    view_key_down: bool,
    link: Option<Link>,
    receiver: Option<Receiver>,
    stream: (u32, u32),
    keys: PressedSet,
    alt: inputmap::WindowAlt,
    /// The host's context menu may be open: the next click may pick "Copy".
    menu: bool,
    buttons: PressedSet,
    pointer: (f64, f64),
    hidden: bool,
    cursor: bool,
    cursor_hidden: bool,
    clipboard: bool,
    sharing: bool,
    incoming: clipboard::Incoming,
    files: files::Panel,
    newer: clipboard::Newer,
    paste: Option<Paste>,
    /// A right press waiting until the host's menu can paste the local files.
    click: Option<Click>,
    /// What the local clipboard got from the host, to take back once the host
    /// has copied something else.
    mirrored: Option<gdk::ContentProvider>,
    /// What the local clipboard held when this window last gained the
    /// keyboard, and the time before that.
    focused: Option<clipboard::Stamp>,
    before_away: Option<clipboard::Stamp>,
    /// Where the left button went down, and whether the drag since has left
    /// this window.
    drag_origin: (f64, f64),
    pulled: bool,
    grab_requested: bool,
    video_focus: bool,
    /// This connection has heard that the host does not hand files over.
    told_refused: bool,
    /// Ctrl+V with local files while sharing is off was explained once.
    told_off: bool,
    edge_task: Option<glib::JoinHandle<()>>,
    on_peer: bool,
    edge_ready: bool,
    supports_input_only: bool,
    host_max_kbps: u32,
    supports_repair: bool,
    key_exchange: String,
    layout: Option<edge::Target>,
    edge_running: Option<edge::Plan>,
    edge_updates: Option<async_channel::Sender<edge::Plan>>,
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
        .item(opts.local_index())
        // A saved index can outlive a docking station.
        .or_else(|| monitors.item(0))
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

pub fn run(
    opts: ConnectOptions,
    host_ip: IpAddr,
    client_id: String,
    update: ViewUpdate,
    explicit_mode: bool,
) -> anyhow::Result<()> {
    gstreamer::init()?;
    // Keep commands for this endpoint together, without retargeting another
    // viewer. Different hosts can then be tiled side by side for file drops.
    use std::hash::{DefaultHasher, Hash, Hasher};
    let endpoint = format!("{}:{}", opts.host, opts.port);
    let mut hash = DefaultHasher::new();
    endpoint.hash(&mut hash);
    let app = gtk4::Application::builder()
        .application_id(format!("{}.Host{:016x}", crate::APP_ID, hash.finish()))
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
    // When a window of this viewer last had focus, for `tonari toggle`.
    app.add_action(&gio::SimpleAction::new_stateful(
        USED,
        None,
        &0_i64.to_variant(),
    ));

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
    let mode = if !explicit_mode && (update != ViewUpdate::default() || opts.view_only) {
        "keep"
    } else if opts.mirror {
        "mirror"
    } else {
        "extend"
    };
    // Older instances would ignore selection fields and show the primary.
    // Use a distinct command that they reject before changing mode.
    let mode = if update.selection.as_ref().is_some_and(|s| !s.0.is_empty())
        || update.relative_to.is_some()
    {
        if opts.mirror {
            "mirror-selected"
        } else {
            "extend-selected"
        }
    } else {
        mode
    };
    let view_only = opts.view_only;
    let expected = endpoint.clone();
    app.connect_command_line(move |app, cmd| {
        let Some(command) = Invocation::parse(&cmd.arguments(), &expected) else {
            return glib::ExitCode::FAILURE;
        };
        if let Some(c) = state.borrow().as_ref() {
            return command.run(c);
        }
        let c = Client::build(app, opts.clone(), host_ip, client_id.clone(), None);
        *state.borrow_mut() = Some(c);
        glib::ExitCode::SUCCESS
    });
    let mut args = vec!["tonari", &endpoint, mode];
    let json;
    if update != ViewUpdate::default() {
        json = serde_json::to_string(&update)?;
        args.push(if view_only { "view" } else { "keep" });
        args.push(&json);
    } else if view_only {
        args.push("view");
    }
    anyhow::ensure!(
        app.run_with_args(&args) == glib::ExitCode::SUCCESS,
        "the open tonari window refused this: see its message"
    );
    Ok(())
}

/// What a `connect` command asks of the window that is already open.
struct Invocation {
    /// None keeps the current mode.
    mirror: Option<bool>,
    view_only: bool,
    update: Option<String>,
}

impl Invocation {
    fn parse(args: &[std::ffi::OsString], endpoint: &str) -> Option<Self> {
        if !(3..=5).contains(&args.len()) || args[1] != endpoint {
            return None;
        }
        let mirror = match args[2].to_str()? {
            "mirror" | "mirror-selected" => Some(true),
            "extend" | "extend-selected" => Some(false),
            "keep" => None,
            _ => return None,
        };
        let view_only = match args.get(3).map(|a| a.to_str()) {
            Some(Some("view")) => true,
            Some(Some("keep")) | None => false,
            _ => return None,
        };
        let update = match args.get(4) {
            Some(json) => Some(json.to_str()?.to_string()),
            None => None,
        };
        Some(Self {
            mirror,
            view_only,
            update,
        })
    }

    fn run(&self, c: &Shared) -> glib::ExitCode {
        let mirror = self.mirror.unwrap_or(c.borrow().opts.mirror);
        // A second invocation can restrict input, never restore it silently.
        let view = self.view_only && !c.borrow().opts.view_only;
        if let Some(json) = &self.update {
            let Ok(update) = serde_json::from_str::<ViewUpdate>(json) else {
                return glib::ExitCode::FAILURE;
            };
            let next = update.checked(&c.borrow(), mirror);
            let mut next = match next {
                Ok(next) => next,
                Err(reason) => {
                    c.borrow().notice(reason);
                    return glib::ExitCode::FAILURE;
                }
            };
            next.view_only |= view;
            let window = c.borrow().window.clone();
            settings::apply_options(c, next);
            if c.borrow().idle() {
                Client::restart(c);
            }
            window.present();
            return glib::ExitCode::SUCCESS;
        }
        if view {
            c.borrow_mut().set_view_only(true);
        }
        if c.borrow().opts.mirror != mirror {
            Client::switch_mode(c, mirror);
        } else if c.borrow().idle() {
            Client::restart(c);
        } else if view {
            let window = c.borrow().window.clone();
            window.present();
        } else {
            Client::toggle(c);
        }
        glib::ExitCode::SUCCESS
    }
}

impl Client {
    fn build(
        app: &gtk4::Application,
        opts: ConnectOptions,
        host_ip: IpAddr,
        client_id: String,
        parent: Option<Weak<RefCell<Client>>>,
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

        let header = gtk4::HeaderBar::new();
        header.add_css_class("tonari-bar");
        window.set_titlebar(Some(&header));
        let picture = gtk4::Picture::new();
        picture.set_cursor_from_name(Some("default"));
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
        status.set_can_target(false);
        status.set_max_width_chars(60);

        let stats = gtk4::Label::new(None);
        stats.add_css_class("tonari-stats");
        stats.set_halign(gtk4::Align::Start);
        stats.set_valign(gtk4::Align::End);
        stats.set_can_target(false);
        stats.set_wrap(true);
        stats.set_margin_start(16);
        stats.set_margin_bottom(16);
        stats.set_visible(opts.stats);

        let view_indicator = gtk4::Label::new(Some("閲覧専用  ·  Ctrl+Alt+Shift+Z で解除"));
        view_indicator.add_css_class("tonari-stats");
        view_indicator.set_halign(gtk4::Align::Start);
        view_indicator.set_valign(gtk4::Align::Start);
        view_indicator.set_can_target(false);
        view_indicator.set_margin_start(16);
        view_indicator.set_margin_top(16);
        view_indicator.set_wrap(true);
        view_indicator.set_visible(opts.view_only);

        let overlay = gtk4::Overlay::new();
        overlay.set_child(Some(&offload));
        overlay.add_overlay(&status);
        overlay.add_overlay(&stats);
        overlay.add_overlay(&view_indicator);
        window.set_child(Some(&overlay));

        let client = Rc::new_cyclic(|weak| {
            RefCell::new(Client {
                parent,
                screens: Vec::new(),
                children: Vec::new(),
                other_selection: None,
                opts: opts.clone(),
                host_ip,
                request: (w, h, hz),
                client_id,
                window: window.clone(),
                picture: picture.clone(),
                status,
                stats,
                stats_since: Instant::now(),
                round_trips: VecDeque::new(),
                view_indicator,
                view_key_down: false,
                link: None,
                receiver: None,
                stream: (w, h),
                keys: PressedSet::default(),
                alt: inputmap::WindowAlt::default(),
                menu: false,
                buttons: PressedSet::default(),
                pointer: (-1.0, -1.0),
                cursor: false,
                cursor_hidden: false,
                clipboard: false,
                sharing: false,
                incoming: clipboard::Incoming::default(),
                paste: None,
                click: None,
                mirrored: None,
                focused: None,
                before_away: None,
                drag_origin: (-1., -1.),
                pulled: false,
                files: files::Panel::new(&overlay, &header, &opts.host),
                newer: clipboard::Newer::default(),
                grab_requested: false,
                video_focus: false,
                told_refused: false,
                told_off: false,
                edge_task: None,
                on_peer: false,
                edge_ready: false,
                supports_input_only: false,
                host_max_kbps: 0,
                supports_repair: false,
                key_exchange: String::new(),
                layout: None,
                edge_running: None,
                edge_updates: None,
                hidden: false,
                quitting: false,
                retry_delay: Duration::from_millis(500),
                retry: None,
                weak: weak.clone(),
            })
        });

        files::Panel::bind(&client, &offload);
        settings::controls(&client, &header, &overlay);
        // GTK synthesizes widget crossings within a surface (including the
        // title bar). A GDK LeaveNotify alone misses these and some blur cases.
        let motion = gtk4::EventControllerMotion::new();
        motion.set_propagation_phase(gtk4::PropagationPhase::Capture);
        let weak = Rc::downgrade(&client);
        motion.connect_leave(move |_| {
            if let Some(c) = weak.upgrade() {
                let mut c = c.borrow_mut();
                if !c.over_panel() {
                    c.pointer_left();
                }
            }
        });
        offload.add_controller(motion);
        // Capture keys before GTK accelerators, but restrict pointer events to
        // the video, leaving the title bar and fullscreen controls local.
        for keyboard in [true, false] {
            let input = gtk4::EventControllerLegacy::new();
            input.set_propagation_phase(gtk4::PropagationPhase::Capture);
            {
                let weak = Rc::downgrade(&client);
                input.connect_event(move |_, event| {
                    let Some(c) = weak.upgrade() else {
                        return glib::Propagation::Proceed;
                    };
                    if keyboard
                        != matches!(
                            event.event_type(),
                            gdk::EventType::KeyPress | gdk::EventType::KeyRelease
                        )
                    {
                        return glib::Propagation::Proceed;
                    }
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
            if keyboard {
                window.add_controller(input);
            } else {
                offload.add_controller(input);
            }
        }

        {
            let weak = Rc::downgrade(&client);
            window.connect_is_active_notify(move |w| {
                if w.is_active()
                    && let Some(app) = w.application()
                {
                    app.change_action_state(USED, &glib::monotonic_time().to_variant());
                }
                if let Some(c) = weak.upgrade() {
                    c.borrow_mut().focus_changed();
                }
            });
        }
        {
            let weak = Rc::downgrade(&client);
            window.connect_fullscreened_notify(move |_| {
                let weak = weak.clone();
                // GTK may notify from inside the call that changes the window.
                glib::idle_add_local_once(move || {
                    if let Some(c) = weak.upgrade() {
                        let mut c = c.borrow_mut();
                        c.sync_edge();
                        c.files.refresh_receipt();
                    }
                });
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
        // The application id is per host, but every window must keep the
        // installed desktop file's id to get its name and icon. GTK sets its
        // own while realizing, so replace it once the window is mapped.
        window.connect_map(|w| {
            if let Some(toplevel) = w
                .surface()
                .and_then(|s| s.downcast::<gdk4_wayland::WaylandToplevel>().ok())
            {
                toplevel.set_application_id(crate::APP_ID);
            }
        });
        {
            let weak = Rc::downgrade(&client);
            window.connect_close_request(move |window| {
                if let Some(c) = weak.upgrade() {
                    if Client::ask_before_leaving(&c, window) {
                        return glib::Propagation::Stop;
                    }
                    c.borrow().tell_unfetched();
                    Client::quit(&c);
                    if let Some(parent) = c.borrow().parent.as_ref().and_then(Weak::upgrade) {
                        let mut owner = parent.borrow_mut();
                        if let Some(i) = owner
                            .children
                            .iter()
                            .position(|child| Rc::ptr_eq(child, &c))
                        {
                            owner.children.remove(i);
                            let index = i + usize::from(owner.opts.mirror);
                            owner.opts.selection.0.remove(index);
                        }
                    }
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
                c.borrow_mut().update_stats();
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

    /// Neither connected nor about to retry.
    fn idle(&self) -> bool {
        self.link.is_none() && self.retry.is_none()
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
            "{} に接続中（{} × {}、{:.0} Hz）…",
            c.opts.host, w, h, hz
        )));
        let weak = c.weak.clone();
        let hello = Hello {
            list_only: false,
            monitor: c.opts.source(),
            clock: false,
            position: c.opts.position.filter(|_| !c.opts.mirror),
            hide_cursor: c.opts.cursor == CursorMode::Local,
            edge: c.opts.edge && !c.opts.mirror,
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
        let reason = if reason.contains("Session creation inhibited") {
            "接続先の GNOME が画面共有を停止しています。\nロック中は接続先での解除か、ロック画面の共有許可が必要です。"
        } else {
            reason
        };
        if !c.opts.reconnect {
            c.set_status(Some(&format!(
                "{} との接続が切れました\n{reason}\n設定から再接続できます",
                c.opts.host
            )));
            return;
        }
        let delay = c.retry_delay;
        c.retry_delay = (delay * 2).min(Duration::from_secs(5));
        c.set_status(Some(&format!(
            "{} との接続が切れました\n{reason}\n再接続中…",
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
            LinkEvent::Screens(screens) => this.borrow_mut().update_screens(screens),
            LinkEvent::Ready {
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
                    crate::repair::Stream::new(video, repair, fec),
                    "gtk4paintablesink name=sink sync=false",
                    move |ev| {
                        let Some(c) = weak.upgrade() else { return };
                        match ev {
                            ReceiverEvent::Repair { first, count } => {
                                let c = c.borrow();
                                if !c.hidden && c.opts.repair {
                                    c.send(&Msg::Repair { first, count });
                                }
                            }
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
                let receiver = match receiver.and_then(|r| {
                    r.enable_repair(repair && c.opts.repair);
                    r.start().map(|()| r)
                }) {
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
                c.round_trips.clear();
                c.stats_since = Instant::now();
                c.stats.set_text("");
                c.host_max_kbps = max_kbps;
                c.supports_repair = repair;
                c.key_exchange = c.link.as_ref().map(Link::key_exchange).unwrap_or_default();
                log::info!("key exchange: {}", c.key_exchange);
                c.sync_video();
                c.stream = (width, height);
                c.cursor = cursor;
                c.pointer = (-1., -1.);
                c.clipboard = clipboard;
                c.files.enabled = files;
                c.files.on_demand = on_demand;
                c.files.forget_session();
                c.told_refused = false;
                c.told_off = false;
                c.newer.clear();
                c.supports_input_only = input_only;
                c.layout = mirror.then_some(edge::Target {
                    desktop: None,
                    side: None,
                    width,
                    height,
                    mirror,
                });
                c.sync_edge();
                c.focus_changed();
                c.retry_delay = Duration::from_millis(500);
                c.set_status(None);
                if !mirror && c.opts.position.is_some() && c.opts.position != position {
                    c.notice(
                        "配置を変更できません。接続先の allow_position と空き位置を確認してください",
                    );
                }
                if cursor && c.opts.cursor == CursorMode::Local {
                    c.notice("接続先が手元だけの表示に未対応のため、両方のカーソルを表示します");
                }
                if !c.opts.view_only && c.opts.clipboard && !clipboard {
                    let host = c.opts.host.clone();
                    c.notice(&format!(
                        "{host} でクリップボードの共有がオフです（tonari の設定の clipboard）"
                    ));
                }
                log::info!("showing {}x{} {}", width, height, codec.name);
                if c.hidden {
                    c.send(&Msg::Pause);
                }
                drop(c);
                Self::sync_extras(this);
            }
            LinkEvent::RoundTrip(ms, _) => {
                let mut c = this.borrow_mut();
                if c.round_trips.len() == 30 {
                    c.round_trips.pop_front();
                }
                c.round_trips.push_back(ms);
            }
            LinkEvent::Layout(side, width, height, desktop) => {
                let mut c = this.borrow_mut();
                if c.receiver.is_some() && !c.opts.mirror && c.opts.edge {
                    c.layout = ((64..=16384).contains(&width) && (64..=16384).contains(&height))
                        .then_some(edge::Target {
                            desktop,
                            side,
                            width,
                            height,
                            mirror: false,
                        });
                    c.sync_edge();
                }
            }
            LinkEvent::Files(id, op) => this.borrow_mut().file_message(id, op),
            LinkEvent::Clipboard(chunk) => {
                let mut c = this.borrow_mut();
                if c.sharing
                    && c.window.is_active()
                    && let Some(data) = c.incoming.push(chunk)
                {
                    let stamp = data.stamp();
                    data.publish(&c.window.clipboard());
                    c.mirrored = c.window.clipboard().content();
                    c.newer.mirrored(stamp);
                }
            }
            LinkEvent::ClipboardOwner { away: true, .. } => Client::host_copied_away(this),
            LinkEvent::ClipboardOwner {
                cleared, refused, ..
            } => {
                {
                    let mut c = this.borrow_mut();
                    // A 0.9.0 host leaves what it gave this clipboard alone.
                    if !cleared && c.files.on_demand {
                        c.drop_mirrored();
                    }
                    if refused && !std::mem::replace(&mut c.told_refused, true) {
                        let peer = &c.opts.host;
                        let note = format!(
                            "{peer} でコピーしたファイルは手元に届きません\n{peer} の ~/.config/tonari/config の [server] に\nclipboard = true と files = true を入れて、\nsystemctl --user restart tonari.service を実行してください"
                        );
                        c.notice(&note);
                    }
                }
                Client::host_copied(this)
            }
            LinkEvent::ClipboardUnavailable => {
                let mut c = this.borrow_mut();
                c.clipboard = false;
                c.focus_changed();
                c.notice("接続先のクリップボードを利用できません");
            }
            LinkEvent::Closed(reason) => {
                {
                    let mut c = this.borrow_mut();
                    c.link = None;
                    c.receiver = None;
                    c.clipboard = false;
                    c.cursor = false;
                    c.layout = None;
                    c.sync_edge();
                    c.focus_changed();
                    c.files.forget_session();
                    c.picture.set_paintable(None::<&gdk::Paintable>);
                    // The server lost everything we held down along with us.
                    c.keys.release_all();
                    c.buttons.release_all();
                }
                Client::schedule_retry(this, &reason);
            }
        }
    }

    /// Something else was copied on the host. What it gave this clipboard
    /// before must not be what a paste here finds.
    fn drop_mirrored(&mut self) {
        let clipboard = self.window.clipboard();
        if let Some(ours) = self.mirrored.take()
            && clipboard.content() == Some(ours)
        {
            let _ = clipboard.set_content(gdk::ContentProvider::NONE);
        }
    }

    /// The host copied something while this window was not looking, so there
    /// is no telling whether it or a local copy made meanwhile came first. The
    /// local one wins if there is one: its maker is the one at this keyboard.
    fn host_copied_away(this: &Shared) {
        let (clipboard, before, mirrored) = {
            let c = this.borrow();
            let clipboard = c.window.clipboard();
            let mirrored = c.mirrored.is_some() && clipboard.content() == c.mirrored;
            (clipboard, c.before_away.clone(), mirrored)
        };
        if mirrored {
            this.borrow_mut().drop_mirrored();
        }
        let weak = this.borrow().weak.clone();
        glib::spawn_future_local(async move {
            let (_, stamp) = clipboard::local(clipboard).await;
            let Some(c) = weak.upgrade() else { return };
            let mut c = c.borrow_mut();
            if mirrored || before.is_some_and(|before| before.same_choice(&stamp)) {
                let generation = c.newer.host_copied();
                c.newer.seen(generation, stamp);
                // The same files may have been copied again here meanwhile.
                c.newer.away = true;
            }
        });
    }

    /// Ask before closing a window that still has files on their way.
    fn ask_before_leaving(this: &Shared, window: &gtk4::ApplicationWindow) -> bool {
        let (busy, children, waiting) = {
            let c = this.borrow();
            if c.files.leave {
                return false;
            }
            let children = c.children.clone();
            let busy = c
                .files
                .unfinished()
                .or_else(|| children.iter().find_map(|c| c.borrow().files.unfinished()));
            let waiting = c.files.queued()
                + children
                    .iter()
                    .map(|c| c.borrow().files.queued())
                    .sum::<usize>();
            (busy, children, waiting)
        };
        let Some(busy) = busy else {
            return false;
        };
        let dialog = gtk4::AlertDialog::builder()
            .modal(true)
            .message(busy)
            .detail(match waiting {
                0 => "閉じると中止します".into(),
                n => format!("閉じると中止します。待っている{n}回分も送りません"),
            })
            .buttons(["続ける", "中止して閉じる"])
            .cancel_button(0)
            .default_button(0)
            .build();
        let this = this.clone();
        let closing = window.clone();
        // Once nothing is on its way, there is nothing left to ask.
        let asked = gio::Cancellable::new();
        let (watched, open) = (asked.clone(), Rc::downgrade(&this));
        let others: Vec<_> = children.iter().map(Rc::downgrade).collect();
        glib::timeout_add_local(Duration::from_millis(500), move || {
            let busy = others
                .iter()
                .chain([&open])
                .filter_map(Weak::upgrade)
                .any(|c| c.borrow().files.unfinished().is_some());
            if watched.is_cancelled() || !busy {
                watched.cancel();
                return glib::ControlFlow::Break;
            }
            glib::ControlFlow::Continue
        });
        dialog.choose(Some(window), Some(&asked.clone()), move |answer| {
            asked.cancel();
            if answer == Ok(1) {
                for c in children.iter().chain([&this]) {
                    c.borrow_mut().files.leave = true;
                }
                closing.close();
            }
        });
        true
    }

    /// Note which local copy the host's new one supersedes.
    fn host_copied(this: &Shared) {
        let (generation, clipboard) = {
            let mut c = this.borrow_mut();
            (c.newer.host_copied(), c.window.clipboard())
        };
        let weak = this.borrow().weak.clone();
        glib::spawn_future_local(async move {
            let (_, stamp) = clipboard::local(clipboard).await;
            if let Some(c) = weak.upgrade() {
                c.borrow_mut().newer.seen(generation, stamp);
            }
        });
    }

    fn sync_video(&self) {
        if let Some(receiver) = &self.receiver {
            receiver.enable_repair(self.supports_repair && self.opts.repair);
            if self.host_max_kbps > 0 {
                self.send(&Msg::VideoSettings {
                    max_kbps: self.opts.max_kbps,
                    adaptive: self.opts.adaptive,
                });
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

    fn notice(&self, text: &str) {
        self.set_status(Some(text));
        let weak = self.weak.clone();
        let text = text.to_string();
        // Instructions take longer to read than a remark.
        let wait = if text.chars().count() > 60 { 15 } else { 4 };
        glib::timeout_add_local_once(Duration::from_secs(wait), move || {
            if let Some(c) = weak.upgrade()
                && c.borrow().status.text() == text
            {
                c.borrow().set_status(None);
            }
        });
    }

    fn release_remote(&mut self) {
        self.alt.released();
        self.files.cancel_paste();
        if let Some(click) = self.click.take() {
            click.task.abort();
        }
        if std::mem::take(&mut self.pulled) {
            self.set_status(None);
        }
        if let Some(paste) = self.paste.take() {
            paste.task.abort();
            self.keys = paste.held;
        }
        for k in self.keys.release_all() {
            self.send(&Msg::Key { k, p: false });
        }
        for b in self.buttons.release_all() {
            self.send(&Msg::Button { b, p: false });
        }
    }

    fn set_cursor_hidden(&mut self, hidden: bool) {
        let hide = hidden
            && self.cursor
            && self.opts.cursor == CursorMode::Remote
            && self.window.is_active()
            && self
                .receiver
                .as_ref()
                .is_some_and(Receiver::has_recent_frame);
        if self.cursor_hidden != hide {
            self.cursor_hidden = hide;
            self.picture
                .set_cursor_from_name(Some(if hide { "none" } else { "default" }));
        }
    }

    /// A drag inside the host's screen cannot carry anything out of it.
    fn hint_drag_out(&self) {
        if self.files.enabled && self.sharing && self.buttons.contains(272) {
            self.notice(
                "ドラッグでは持ち出せません。ここで離すと接続先の画面の端に落ちます\nPC の間で渡すには Ctrl+C して、渡す先で貼り付けるか\nタイトルバーに出る名前をドラッグします",
            );
        }
    }

    /// Whether the pointer is beyond this window, over something local.
    fn outside_window(&self, event: &gdk::Event) -> bool {
        let Some((x, y)) = event.position() else {
            return false;
        };
        let (tx, ty) = self.window.surface_transform();
        let (x, y) = (x - tx, y - ty);
        x < 0.
            || y < 0.
            || x >= f64::from(self.window.width())
            || y >= f64::from(self.window.height())
    }

    /// A drag pulled out of the window is called off: the host's pointer goes
    /// back to where it was pressed, so releasing there moves nothing.
    fn call_off_drag(&mut self) {
        if !std::mem::replace(&mut self.pulled, true) {
            self.set_status(Some(if self.files.enabled {
                "ここで離すと取り消します\nPC の間で渡すには Ctrl+C して、渡す先で貼り付けるか\nタイトルバーに出る名前をドラッグします"
            } else {
                "ここで離すと取り消します"
            }));
        }
        if self.pointer != self.drag_origin {
            self.pointer = self.drag_origin;
            let (x, y) = self.pointer;
            self.send(&Msg::Motion { x, y });
        }
    }

    /// The pointer left the video. A drag keeps its button: where it is let go
    /// decides what happens to it.
    fn pointer_left(&mut self) {
        if self.buttons.contains(272) && self.window.is_active() && !self.on_peer {
            return;
        }
        self.leave_video();
    }

    fn leave_video(&mut self) {
        if self.on_peer {
            return;
        }
        self.hint_drag_out();
        self.pointer = (-1., -1.);
        self.video_focus = false;
        self.focus_changed();
    }

    /// Files are on the local clipboard, copied by another application.
    fn has_local_files(&self) -> bool {
        let clipboard = self.window.clipboard();
        !clipboard.is_local() && {
            let types = clipboard.formats();
            types.contain_mime_type(crate::files::COPY)
                || types.contain_mime_type(crate::files::URIS)
        }
    }

    /// Put the local files behind the host's menu before the click opens it.
    fn offer_then_click(&mut self) {
        let weak = self.weak.clone();
        let clipboard = self.window.clipboard();
        let task = glib::spawn_future_local(async move {
            let (data, stamp) = clipboard::local(clipboard).await;
            let Some(c) = weak.upgrade() else { return };
            let mut c = c.borrow_mut();
            let Some(click) = c.click.take() else { return };
            if !c.sharing || !c.window.is_active() {
                return;
            }
            let newest = !c.newer.keeps_host(&stamp);
            match data {
                Some(clipboard::Selection::Files(paths)) if newest && c.blocked().is_none() => {
                    c.newer.clear();
                    c.offer_local(paths, stamp);
                }
                Some(clipboard::Selection::Files(paths)) if !newest && c.newer.away => {
                    c.offer_instead(paths, stamp, None);
                }
                None if newest && clipboard::is_offer(&stamp) && c.blocked().is_none() => {
                    c.newer.clear();
                    c.offer_foreign(stamp);
                }
                _ => (),
            }
            if c.buttons.press(273) {
                c.send(&Msg::Button { b: 273, p: true });
            }
            if click.released && c.buttons.release(273) {
                c.send(&Msg::Button { b: 273, p: false });
            }
        });
        self.click = Some(Click {
            task,
            released: false,
        });
    }

    /// The host's own menu pastes the host's clipboard, not the files copied
    /// here. Say so as the menu opens.
    fn explain_host_paste(&self) {
        let clipboard = self.window.clipboard();
        if !self.files.enabled || !self.sharing || clipboard.is_local() {
            return;
        }
        let weak = self.weak.clone();
        glib::spawn_future_local(async move {
            let (data, stamp) = clipboard::local(clipboard).await;
            let Some(c) = weak.upgrade() else { return };
            let c = c.borrow();
            if matches!(data, Some(clipboard::Selection::Files(_)))
                && !c.newer.keeps_host(&stamp)
                && !c.files.holds(&stamp)
            {
                c.files
                    .tip("手元のファイルは、右クリックではなく Ctrl+V で貼り付けます");
            }
        });
    }

    /// The transfer panel can appear under a resting pointer. GTK reports that
    /// as leaving the video, but the user did not go anywhere.
    fn over_panel(&self) -> bool {
        let pointer = WidgetExt::display(&self.window)
            .default_seat()
            .and_then(|s| s.pointer());
        let Some((x, y, _)) = self
            .window
            .surface()
            .zip(pointer)
            .and_then(|(s, p)| s.device_position(&p))
        else {
            return false;
        };
        let (tx, ty) = self.window.surface_transform();
        self.window
            .pick(x - tx, y - ty, gtk4::PickFlags::DEFAULT)
            .is_some_and(|w| self.files.owns(&w))
    }

    fn set_view_only(&mut self, enabled: bool) {
        for child in &self.children {
            child.borrow_mut().set_view_only(enabled);
        }
        self.opts.view_only = enabled;
        self.view_indicator.set_visible(enabled);
        self.sync_edge();
        self.focus_changed();
    }

    fn focus_changed(&mut self) {
        if !self.window.is_active() {
            self.view_key_down = false;
            self.alt = inputmap::WindowAlt::default();
        }
        let active = !self.opts.view_only
            && self.window.is_active()
            && !self.hidden
            && !self.quitting
            && self.receiver.is_some();
        if !active {
            self.video_focus = false;
            self.pointer = (-1., -1.);
        }
        if !self.video_focus && !self.on_peer {
            self.release_remote();
            self.set_cursor_hidden(false);
        }
        let sharing = active && self.opts.clipboard && self.clipboard && !self.on_peer;
        if sharing != self.sharing {
            self.sharing = sharing;
            self.incoming = clipboard::Incoming::default();
            self.send(&Msg::ClipboardFocus { active: sharing });
            if sharing {
                self.before_away = self.focused.take();
                let weak = self.weak.clone();
                let clipboard = self.window.clipboard();
                glib::spawn_future_local(async move {
                    let (_, stamp) = clipboard::local(clipboard).await;
                    if let Some(c) = weak.upgrade() {
                        c.borrow_mut().focused = Some(stamp);
                    }
                });
            }
        }
        self.files_focus_changed();
        let grab = active && self.video_focus && self.opts.grab_shortcuts && !self.on_peer;
        if grab == self.grab_requested {
            return;
        }
        self.grab_requested = grab;
        if let Some(t) = self
            .window
            .surface()
            .and_then(|s| s.downcast::<gdk::Toplevel>().ok())
        {
            if grab {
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
            self.focus_changed();
            if !self.on_peer {
                self.send(&Msg::Pause);
            } else if self.supports_input_only {
                self.send(&Msg::InputOnly);
            }
        } else {
            self.send(&Msg::Resume);
            self.focus_changed();
        }
    }

    /// Map directly into stream pixels. Ignore letterbox bars except
    /// while dragging a pressed button out of the picture.
    fn stream_point(&self, event: &gdk::Event) -> Option<(f64, f64, bool)> {
        // GTK 4 scroll events carry no position. Ask the surface where the
        // pointer that produced them is.
        let (x, y) = event.position().or_else(|| {
            let seat = event
                .seat()
                .or_else(|| WidgetExt::display(&self.window).default_seat())?;
            let (x, y, _) = self.window.surface()?.device_position(&seat.pointer()?)?;
            Some((x, y))
        })?;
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

    // Delay just the keyboard while reading a local selection. Preserve the
    // order of Ctrl/V releases, even when the source is an asynchronous app.
    fn start_paste(&mut self, code: u32) {
        let weak = self.weak.clone();
        let clipboard = self.window.clipboard();
        let task = glib::spawn_future_local(async move {
            let (data, stamp) = clipboard::local(clipboard).await;
            let Some(c) = weak.upgrade() else {
                return;
            };
            let mut c = c.borrow_mut();
            if !c.sharing || !c.window.is_active() {
                c.release_remote();
                return;
            }
            let Some(paste) = c.paste.take() else {
                return;
            };
            // The host's own files, offered here: it can paste its own.
            let hosts = c.newer.keeps_host(&stamp) || matches!(stamp, clipboard::Stamp::Offered(_));
            let forward = match data {
                // Copied or cut on the host since: let it paste its own.
                data if hosts => {
                    if c.newer.away
                        && let Some(clipboard::Selection::Files(paths)) = data
                    {
                        c.offer_instead(paths, stamp, Some(code));
                    }
                    true
                }
                Some(clipboard::Selection::Files(paths))
                    if paths
                        .iter()
                        .any(|p| p.starts_with(crate::files::staging()) && !p.exists()) =>
                {
                    c.notice("ファイルはまだ届いていません。受信が終わってから貼り付けてください");
                    false
                }
                Some(clipboard::Selection::Bytes(content)) => {
                    content.send(|msg| c.send(msg));
                    c.newer.clear();
                    true
                }
                // Sent once the host asks: the key goes through right away.
                Some(clipboard::Selection::Files(paths)) if c.files.on_demand => {
                    if let Some(reason) = c.blocked() {
                        c.notice(&reason);
                        false
                    } else {
                        c.newer.clear();
                        c.offer_local(paths, stamp);
                        true
                    }
                }
                Some(clipboard::Selection::Files(paths)) => {
                    // The host is about to hold this copy, not a newer one.
                    c.newer.clear();
                    c.paste_files(paths, stamp, code);
                    false
                }
                // Another viewer's files, which it has yet to fetch.
                None if clipboard::is_offer(&stamp) => {
                    if let Some(reason) = c.blocked() {
                        c.notice(&reason);
                        false
                    } else if c.files.on_demand {
                        c.newer.clear();
                        c.offer_foreign(stamp);
                        true
                    } else {
                        c.notice(
                            "接続先の tonari を更新すると、そのまま貼れます。今は一度手元のフォルダーへ貼ってください",
                        );
                        false
                    }
                }
                Some(clipboard::Selection::Pending) | None => {
                    c.notice(
                        "通常のファイル、または 1 MiB 以下のテキストと PNG をコピーしてください",
                    );
                    false
                }
            };
            for msg in paste.events {
                if forward || !matches!(msg, Msg::Key { k, .. } if k == code) {
                    c.send(&msg);
                }
            }
        });
        self.paste = Some(Paste {
            task,
            held: self.keys.clone(),
            events: vec![],
        });
    }

    fn send_key(&mut self, code: u32, pressed: bool) {
        if !self.keys.update(code, pressed) {
            return;
        }
        let msg = Msg::Key {
            k: code,
            p: pressed,
        };
        if let Some(paste) = &mut self.paste {
            if paste.events.len() < 256 {
                paste.events.push(msg);
            } else {
                self.release_remote();
            }
        } else {
            self.send(&msg);
        }
    }

    fn on_input(&mut self, event: &gdk::Event) -> (glib::Propagation, Option<Hotkey>) {
        use gdk::EventType as T;
        use glib::Propagation::{Proceed, Stop};
        if self.on_peer {
            return (Stop, None);
        }
        let ready =
            !self.opts.view_only && self.receiver.is_some() && !self.hidden && !self.quitting;
        match event.event_type() {
            T::KeyPress | T::KeyRelease => {
                let Some(k) = event.downcast_ref::<gdk::KeyEvent>() else {
                    return (Proceed, None);
                };
                let Some(code) = inputmap::evdev_key(k.keycode()) else {
                    return (Proceed, None);
                };
                let pressed = event.event_type() == T::KeyPress;
                self.alt.observe(code, pressed);
                if code == inputmap::KEY_Z && self.view_key_down {
                    self.view_key_down = pressed;
                    return (Stop, None);
                }
                let mods = k.modifier_state();
                let ctrl = mods.contains(gdk::ModifierType::CONTROL_MASK);
                let shift = mods.contains(gdk::ModifierType::SHIFT_MASK);
                let alt = mods.contains(gdk::ModifierType::ALT_MASK) && !self.alt.known_up();
                if pressed && let Some(h) = inputmap::hotkey(code, ctrl, alt, shift) {
                    if h == Hotkey::ViewOnly {
                        self.view_key_down = true;
                    }
                    self.release_remote();
                    return (Stop, Some(h));
                }
                if !ready || !self.video_focus || !self.window.is_active() {
                    return (Proceed, None);
                }
                if pressed {
                    self.files.cancel_paste();
                }
                if pressed
                    && code == 46
                    && ctrl
                    && !shift
                    && self.paste.is_none()
                    && !self.keys.contains(code)
                    && !alt
                    && !mods
                        .intersects(gdk::ModifierType::SUPER_MASK | gdk::ModifierType::META_MASK)
                {
                    self.request_files();
                }
                // Otherwise the host silently pastes something of its own.
                if pressed
                    && !self.opts.clipboard
                    && ctrl
                    && code == 47
                    && self.has_local_files()
                    && !std::mem::replace(&mut self.told_off, true)
                {
                    self.notice("共有がオフのため、手元のファイルは渡していません");
                }
                if pressed
                    && self.sharing
                    && self.paste.is_none()
                    && !alt
                    && !mods
                        .intersects(gdk::ModifierType::SUPER_MASK | gdk::ModifierType::META_MASK)
                    && ((ctrl && code == 47) || (!ctrl && shift && code == 110))
                    && !self.window.clipboard().is_local()
                    && !self.keys.contains(code)
                {
                    self.start_paste(code);
                }
                if (!pressed || !k.is_modifier())
                    && let Some((alt, down)) = self.alt.reconcile(&self.keys, code, pressed, alt)
                {
                    self.send_key(alt, down);
                }
                self.send_key(code, pressed);
                (Stop, None)
            }
            T::LeaveNotify => {
                self.pointer_left();
                (Proceed, None)
            }
            T::MotionNotify => {
                if !ready {
                    return (Proceed, None);
                }
                let Some((x, y, inside)) = self.stream_point(event) else {
                    return (Proceed, None);
                };
                if !inside && self.buttons.is_empty() {
                    self.leave_video();
                    return (Proceed, None);
                }
                if !self.window.is_active() {
                    return (Proceed, None);
                }
                if self.buttons.contains(272) && self.outside_window(event) {
                    self.call_off_drag();
                    return (Stop, None);
                }
                if std::mem::take(&mut self.pulled) {
                    self.set_status(None);
                }
                if !inside {
                    self.hint_drag_out();
                }
                self.set_cursor_hidden(inside);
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
                        self.leave_video();
                        return (Proceed, None);
                    }
                    self.files.cancel_paste();
                    // Out of the way of what the click opens on the host. An
                    // offer made for this click is shown after this.
                    self.files.dismiss();
                    self.video_focus = true;
                    self.focus_changed();
                    self.set_cursor_hidden(true);
                    self.pointer = (x, y);
                    self.send(&Msg::Motion { x, y });
                    // Arm the host before the click that may copy from a menu.
                    if code == 272 && std::mem::take(&mut self.menu) {
                        self.request_files();
                    }
                    if code == 272 {
                        self.drag_origin = (x, y);
                    }
                    if code == 273 {
                        self.menu = true;
                        if self.files.on_demand
                            && self.files.enabled
                            && self.sharing
                            && self.click.is_none()
                            && self.has_local_files()
                        {
                            self.offer_then_click();
                            return (Stop, None);
                        }
                        self.explain_host_paste();
                    }
                    if self.buttons.press(code) {
                        self.send(&Msg::Button { b: code, p: true });
                    }
                    (Stop, None)
                } else if code == 273
                    && let Some(click) = &mut self.click
                {
                    click.released = true;
                    (Stop, None)
                } else if code == 272 && self.buttons.contains(code) {
                    let outside = !self.stream_point(event).is_some_and(|p| p.2);
                    if self.outside_window(event) {
                        self.call_off_drag();
                    }
                    self.buttons.release(code);
                    self.send(&Msg::Button { b: code, p: false });
                    if std::mem::take(&mut self.pulled) {
                        self.set_status(None);
                    }
                    // The leave was held back for the drag.
                    if outside {
                        self.leave_video();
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
                if !self.window.is_active() || !self.stream_point(event).is_some_and(|p| p.2) {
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
            Hotkey::Settings => settings::show(this),
            Hotkey::Local => window.minimize(),
            Hotkey::Quit => window.close(),
            Hotkey::Fullscreen => {
                if window.is_fullscreen() {
                    window.unfullscreen();
                } else if let Some(monitor) = local_mode(&this.borrow().opts).3 {
                    window.fullscreen_on_monitor(&monitor);
                } else {
                    window.fullscreen();
                }
            }
            Hotkey::Mirror if this.borrow().parent.is_some() => settings::show(&Self::owner(this)),
            Hotkey::Mirror => {
                let mirror = !this.borrow().opts.mirror;
                Self::switch_mode(this, mirror);
            }
            Hotkey::ViewOnly => {
                let owner = Self::owner(this);
                let mut c = owner.borrow_mut();
                let enabled = !c.opts.view_only;
                c.set_view_only(enabled);
                if !enabled {
                    c.notice("操作を再開しました。キーを送るには映像をクリックします");
                }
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
            this.borrow()
                .notice("接続先を更新し、[server] の allow_mirror を true にしてください");
            return;
        }
        // A round trip through Ctrl+Alt+Shift+M must restore each set of
        // connectors, including a mixed extension + mirrors configuration.
        let mut next = this.borrow().opts.clone();
        let previous = next.selection.clone();
        if let Some(saved) = this.borrow_mut().other_selection.take() {
            next.selection = saved;
        } else if !mirror {
            next.selection = Selection::default();
        }
        next.mirror = mirror;
        next.windowed = !this.borrow().window.is_fullscreen();
        settings::apply_options(this, next);
        this.borrow_mut().other_selection = Some(previous);
    }

    fn restart(this: &Shared) {
        // Suppress retries while tearing down the previous session.
        Self::quit(this);
        let window = {
            let mut c = this.borrow_mut();
            c.quitting = false;
            c.retry_delay = Duration::from_millis(500);
            c.window.clone()
        };
        window.present();
        Self::connect(this);
    }

    fn disconnect(this: &Shared) {
        Self::quit(this);
        let mut c = this.borrow_mut();
        c.quitting = false;
        c.set_status(Some("切断しました。設定から再接続できます"));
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
        Self::close_extras(this);
        let (link, retry) = {
            let mut c = this.borrow_mut();
            c.quitting = true;
            c.sync_edge();
            c.focus_changed();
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

    fn update_stats(&mut self) {
        let Some(r) = &self.receiver else {
            self.stats.set_text("映像なし");
            return;
        };
        let (frames, bytes) = r.take_stats();
        let elapsed = self.stats_since.elapsed().as_secs_f64();
        self.stats_since = Instant::now();
        if !self.stats.is_visible() || elapsed <= 0. {
            return;
        }
        let fps = frames as f64 / elapsed;
        let mbps = bytes as f64 * 8.0 / elapsed / 1e6;
        let mut text = format!(
            "{}×{} · {fps:.0} fps · {mbps:.1} Mbit/s",
            self.stream.0, self.stream.1
        );
        if let Some(rtt) = self.round_trips.back() {
            let peak = self.round_trips.iter().copied().fold(0., f64::max);
            text.push_str(&format!(
                "\nRTT {rtt:.1} ms · 直近{}回の最大 {peak:.1} ms",
                self.round_trips.len()
            ));
        }
        let (recovered, missing) = r.packet_counts();
        text.push_str(&format!(
            "\n接続後のパケット  復旧 {recovered} · 欠落 {missing}"
        ));
        if !self.key_exchange.is_empty() {
            let note = if self.key_exchange.contains("ML-KEM") {
                "（耐量子）"
            } else {
                ""
            };
            text.push_str(&format!("\n鍵交換  {}{note}", self.key_exchange));
        }
        self.stats.set_text(&text);
    }
}

const USED: &str = "used";

fn last_used(bus: &gio::DBusConnection, name: &str) -> i64 {
    let path = format!("/{}", name.replace('.', "/"));
    bus.call_sync(
        Some(name),
        &path,
        "org.gtk.Actions",
        "Describe",
        Some(&(USED,).to_variant()),
        None,
        gio::DBusCallFlags::NO_AUTO_START,
        1000,
        gio::Cancellable::NONE,
    )
    .ok()
    // ((enabled, parameter type, [state]))
    .and_then(|reply| {
        let state = reply.child_value(0).child_value(2);
        (state.n_children() == 1).then(|| state.child_value(0).as_variant())?
    })
    .and_then(|state| state.get())
    .unwrap_or(0)
}

/// Ask a running client window to show or hide itself.
pub fn toggle_running() -> anyhow::Result<()> {
    let bus = gio::bus_get_sync(gio::BusType::Session, gio::Cancellable::NONE)?;
    let (names,) = bus
        .call_sync(
            Some("org.freedesktop.DBus"),
            "/org/freedesktop/DBus",
            "org.freedesktop.DBus",
            "ListNames",
            None,
            None,
            gio::DBusCallFlags::NONE,
            3000,
            gio::Cancellable::NONE,
        )?
        .get::<(Vec<String>,)>()
        .ok_or_else(|| anyhow::anyhow!("cannot list tonari windows"))?;
    let prefix = format!("{}.Host", crate::APP_ID);
    let name = names
        .iter()
        .filter(|n| {
            n.as_str() == crate::APP_ID
                || n.strip_prefix(&prefix)
                    .is_some_and(|id| id.len() == 16 && id.bytes().all(|b| b.is_ascii_hexdigit()))
        })
        .max_by_key(|n| last_used(&bus, n))
        .ok_or_else(|| anyhow::anyhow!("no tonari window is running"))?;
    let app = gio::Application::new(Some(name), gio::ApplicationFlags::empty());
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn commands_from_other_versions() {
        let parse = |args: &[&str]| {
            let args: Vec<_> = ["tonari"].iter().chain(args).map(|&a| a.into()).collect();
            Invocation::parse(&args, "e14:7290").map(|c| (c.mirror, c.view_only, c.update))
        };
        assert_eq!(
            parse(&["e14:7290", "mirror"]),
            Some((Some(true), false, None))
        );
        assert_eq!(
            parse(&["e14:7290", "extend", "view"]),
            Some((Some(false), true, None))
        );
        assert_eq!(
            parse(&["e14:7290", "keep", "keep", "{}"]),
            Some((None, false, Some("{}".into())))
        );
        assert_eq!(
            parse(&["e14:7290", "mirror-selected", "keep", "{}"]),
            Some((Some(true), false, Some("{}".into())))
        );
        for bad in [
            &["e14:7290"][..],
            &["other:7290", "mirror"],
            &["e14:7290", "mirror-later"],
            &["e14:7290", "keep", "control"],
            &["e14:7290", "keep", "keep", "{}", "more"],
        ] {
            assert_eq!(parse(bad), None, "{bad:?}");
        }
    }
}
