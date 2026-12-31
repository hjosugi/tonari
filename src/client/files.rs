use std::cell::Cell;
use std::collections::VecDeque;
use std::path::PathBuf;
use std::rc::Rc;
use std::time::{Duration, Instant};

use gtk4::{gdk, gio, glib, prelude::*};

use super::{Client, Shared};
use crate::clipboard::{HostFiles, Stamp};
use crate::files::{self, Event, Failure, Job, Op, Transfer};
use crate::proto::Msg;

/// Files copied on the host and offered here. `paths` once they have arrived.
struct Claim {
    id: u64,
    batch: PathBuf,
    summary: String,
    paths: Option<Vec<PathBuf>>,
    fetched: Option<Instant>,
    /// Cut there; here it is only ever a copy.
    cut: bool,
    /// From a session that has ended: the host no longer knows it.
    lost: bool,
}

/// One paste may read the clipboard more than once. After this, a paste asks
/// for the files as they are now.
const SAME_PASTE: Duration = Duration::from_secs(3);

/// Local files the host's clipboard offers, sent if something there pastes.
/// Without `paths` they are another viewer's, still to be fetched by it.
struct Offered {
    id: u64,
    paths: Option<Vec<PathBuf>>,
    stamp: Stamp,
}

/// Local files that could take the place of what the host pasted or will paste.
struct Instead {
    paths: Vec<PathBuf>,
    stamp: Stamp,
    /// The paste key to press again.
    key: Option<u32>,
}

/// A desktop notice for a paste made while this window is not in front.
#[derive(Clone, Default)]
struct Notice(Rc<Cell<u32>>);

const FAILURE: Duration = Duration::from_secs(12);

const NOTICES: &str = "org.freedesktop.Notifications";
const NOTICES_PATH: &str = "/org/freedesktop/Notifications";

impl Notice {
    fn show(&self, title: &str, body: &str, cancel: bool) {
        let Ok(bus) = gio::bus_get_sync(gio::BusType::Session, gio::Cancellable::NONE) else {
            return;
        };
        let actions: Vec<&str> = if cancel {
            vec!["cancel", "中止"]
        } else {
            vec![]
        };
        let hints = glib::VariantDict::new(None);
        hints.insert_value("desktop-entry", &crate::APP_ID.to_variant());
        let args = glib::Variant::tuple_from_iter([
            "tonari".to_variant(),
            self.0.get().to_variant(),
            "".to_variant(),
            title.to_variant(),
            body.to_variant(),
            actions.to_variant(),
            hints.end(),
            (-1_i32).to_variant(),
        ]);
        let id = self.0.clone();
        bus.call(
            Some(NOTICES),
            NOTICES_PATH,
            NOTICES,
            "Notify",
            Some(&args),
            None,
            gio::DBusCallFlags::NONE,
            3000,
            gio::Cancellable::NONE,
            move |r| {
                if let Some((shown,)) = r.ok().and_then(|v| v.get::<(u32,)>()) {
                    id.set(shown);
                }
            },
        );
    }

    fn close(&self) {
        let id = self.0.take();
        if id != 0
            && let Ok(bus) = gio::bus_get_sync(gio::BusType::Session, gio::Cancellable::NONE)
        {
            bus.call(
                Some(NOTICES),
                NOTICES_PATH,
                NOTICES,
                "CloseNotification",
                Some(&(id,).to_variant()),
                None,
                gio::DBusCallFlags::NONE,
                3000,
                gio::Cancellable::NONE,
                |_| {},
            );
        }
    }
}

/// A long name, cut in the middle, and how many more come with it.
fn summarize(name: &str, count: u64) -> String {
    let name: Vec<_> = name.chars().filter(|c| !c.is_control()).collect();
    let short = if name.len() > 22 {
        format!(
            "{}…{}",
            name[..11].iter().collect::<String>(),
            name[name.len() - 10..].iter().collect::<String>()
        )
    } else {
        name.iter().collect()
    };
    if count > 1 {
        format!("{short} ほか{}件", count - 1)
    } else {
        short
    }
}

fn left_out(skipped: u64) -> String {
    if skipped == 0 {
        String::new()
    } else {
        format!("\nリンクや特殊なファイル{skipped}件は含まれていません")
    }
}

fn all_here(paths: &[PathBuf]) -> bool {
    paths.iter().all(|p| p.symlink_metadata().is_ok())
}

pub(super) struct Panel {
    pub enabled: bool,
    /// The host takes folders, and files only when they are pasted.
    pub on_demand: bool,
    claims: Vec<Claim>,
    /// The host's files as put on the local clipboard. While they are there,
    /// the title bar holds them to drag.
    offer: Option<(gdk::ContentProvider, u64)>,
    chip: gtk4::Box,
    chip_name: gtk4::Label,
    chip_drag: gtk4::DragSource,
    /// Drops waiting for the line to be free.
    queue: VecDeque<Vec<PathBuf>>,
    /// A finished notice that came while the user was elsewhere.
    unseen: Option<Duration>,
    /// The user chose to close although files are on their way.
    pub leave: bool,
    /// Pastes and drops here that wait for a claim's files.
    waiting: Vec<(u64, async_channel::Sender<Vec<PathBuf>>)>,
    /// The claim whose files are asked for or on their way.
    fetching: Option<u64>,
    offered: Option<Offered>,
    /// The host asked for the offered files while the line was busy.
    upload_wanted: bool,
    /// Another viewer's offer that is being read for a paste on this host.
    reading: Option<u64>,
    /// The way back to this computer was mentioned once.
    told_way_back: bool,
    /// The `shown` number of the note that says so.
    waiting_note: Option<u64>,
    /// View-only, or sharing is off: nothing is handed over.
    pub off: bool,
    /// The running upload answers a paste on the host.
    asked: bool,
    instead: Option<Instead>,
    other: gtk4::Button,
    notice: Notice,
    skipped: u64,
    /// Counts what was shown, so a timer hides only its own notice.
    shown: u64,
    next: u64,
    request: Option<(u64, Instant)>,
    transfer: Option<Transfer>,
    receiving: bool,
    upload: bool,
    busy: gtk4::Label,
    summary: String,
    /// The first file of the current transfer, under its full name.
    first: String,
    /// The batch the local clipboard names, possibly before it has arrived.
    claimed: Option<PathBuf>,
    hint: gtk4::Label,
    paste: Option<u32>,
    /// The computer on the other end, as the user names it.
    peer: String,
    progress: gtk4::ProgressBar,
    /// Why the current drag cannot be dropped, to show after it leaves.
    refused: std::cell::RefCell<Option<String>>,
    /// What the running upload was copied from, then where the host keeps it.
    sending: Option<Stamp>,
    uploaded: Option<(u64, Stamp, String)>,
    /// The notice asks for something: a click on the video must not hide it.
    keep: bool,
    reuse: Option<Reuse>,
    started: Instant,
    updated: Option<Instant>,
    bar: gtk4::Box,
    label: gtk4::Label,
    copy: gtk4::Button,
    close: gtk4::Button,
    drag: gtk4::DragSource,
    received: Vec<PathBuf>,
}

/// A repeated paste, waiting for the host to put its copy back.
struct Reuse {
    batch: u64,
    paths: Vec<PathBuf>,
    key: Option<u32>,
}

fn publish(clipboard: &gdk::Clipboard, paths: &[PathBuf]) -> bool {
    let providers = [files::COPY, files::URIS].map(|mime| {
        let bytes = glib::Bytes::from_owned(files::selection(paths, mime));
        gdk::ContentProvider::for_bytes(mime, &bytes)
    });
    clipboard
        .set_content(Some(&gdk::ContentProvider::new_union(&providers)))
        .is_ok()
}

impl Panel {
    pub fn new(overlay: &gtk4::Overlay, header: &gtk4::HeaderBar, peer: &str) -> Self {
        // What the host copied, to drag out. In the title bar: it covers
        // nothing of the host's screen.
        let chip = gtk4::Box::new(gtk4::Orientation::Horizontal, 6);
        chip.add_css_class("tonari-chip");
        chip.append(&gtk4::Image::from_icon_name("edit-paste-symbolic"));
        let chip_name = gtk4::Label::new(None);
        chip_name.set_ellipsize(gtk4::pango::EllipsizeMode::Middle);
        chip_name.set_max_width_chars(24);
        chip.append(&chip_name);
        chip.set_cursor_from_name(Some("grab"));
        chip.set_visible(false);
        let chip_drag = gtk4::DragSource::new();
        chip_drag.set_actions(gdk::DragAction::COPY);
        chip.add_controller(chip_drag.clone());
        // Claim the press at once, or dragging the chip moves the window.
        let chip_press = gtk4::GestureClick::new();
        chip_press.connect_pressed(|press, _, _, _| {
            press.set_state(gtk4::EventSequenceState::Claimed);
        });
        chip.add_controller(chip_press.clone());
        chip_press.group_with(&chip_drag);
        chip.set_cursor_from_name(Some("grab"));
        header.pack_end(&chip);
        let bar = gtk4::Box::new(gtk4::Orientation::Vertical, 8);
        bar.set_halign(gtk4::Align::Center);
        bar.set_valign(gtk4::Align::End);
        bar.set_margin_bottom(16);
        bar.add_css_class("tonari-status");
        let label = gtk4::Label::new(None);
        label.set_wrap(true);
        label.set_max_width_chars(48);
        label.set_wrap_mode(gtk4::pango::WrapMode::WordChar);
        label.set_xalign(0.);
        let hint = gtk4::Label::new(None);
        hint.add_css_class("tonari-status");
        hint.set_can_target(false);
        hint.set_visible(false);
        hint.set_halign(gtk4::Align::Center);
        hint.set_valign(gtk4::Align::Start);
        // Below the view-only indicator.
        hint.set_margin_top(56);
        hint.set_wrap(true);
        overlay.add_overlay(&hint);
        let other = gtk4::Button::new();
        other.set_focus_on_click(false);
        other.set_visible(false);
        let copy = gtk4::Button::with_label("コピー");
        let close = gtk4::Button::with_label("中止");
        let drag = gtk4::DragSource::new();
        drag.set_actions(gdk::DragAction::COPY);
        label.add_controller(drag.clone());
        bar.append(&label);
        let progress = gtk4::ProgressBar::new();
        progress.set_visible(false);
        // Holds the panel still while the numbers above it change.
        progress.set_size_request(380, -1);
        bar.append(&progress);
        let busy = gtk4::Label::new(Some("次の転送は完了後にもう一度お試しください"));
        busy.set_wrap(true);
        busy.set_visible(false);
        bar.append(&busy);
        let actions = gtk4::Box::new(gtk4::Orientation::Horizontal, 8);
        actions.set_halign(gtk4::Align::Center);
        actions.append(&other);
        actions.append(&copy);
        actions.append(&close);
        bar.append(&actions);
        bar.set_visible(false);
        overlay.add_overlay(&bar);
        Self {
            enabled: false,
            on_demand: false,
            claims: vec![],
            offer: None,
            chip,
            chip_name,
            chip_drag,
            queue: VecDeque::new(),
            unseen: None,
            leave: false,
            waiting: vec![],
            fetching: None,
            offered: None,
            upload_wanted: false,
            reading: None,
            waiting_note: None,
            told_way_back: false,
            off: false,
            asked: false,
            instead: None,
            other,
            notice: Notice::default(),
            skipped: 0,
            shown: 0,
            next: 0,
            request: None,
            transfer: None,
            receiving: false,
            upload: false,
            busy,
            summary: String::new(),
            first: String::new(),
            claimed: None,
            hint,
            paste: None,
            peer: peer.into(),
            progress,
            refused: Default::default(),
            sending: None,
            uploaded: None,
            keep: false,
            reuse: None,
            started: Instant::now(),
            updated: None,
            bar,
            label,
            copy,
            close,
            drag,
            received: vec![],
        }
    }

    pub fn bind(client: &Shared, video: &gtk4::GraphicsOffload) {
        let c = client.borrow();
        let weak = c.weak.clone();
        c.files.close.connect_clicked(move |_| {
            if let Some(c) = weak.upgrade() {
                let mut c = c.borrow_mut();
                let cancelled = c.files.busy_line().then(|| {
                    let way = if c.files.receiving {
                        "受信"
                    } else {
                        "送信"
                    };
                    format!("{} の{way}を中止しました", c.files.summary)
                });
                match cancelled {
                    // Closing the note must not call the paste off.
                    None if c.files.waiting_note == Some(c.files.shown) => {
                        c.files.bar.set_visible(false)
                    }
                    None => c.stop_files(),
                    Some(note) => {
                        c.cancel_current();
                        // Otherwise the next one's progress is showing.
                        if !c.files.busy_line() {
                            c.files.show(&note);
                            c.hide_files_later();
                        }
                    }
                }
                if c.sharing && c.window.is_active() {
                    c.video_focus = true;
                    c.focus_changed();
                }
            }
        });
        let weak = c.weak.clone();
        let signal = c.window.clipboard().connect_changed(move |_| {
            let weak = weak.clone();
            glib::idle_add_local_once(move || {
                if let Some(c) = weak.upgrade() {
                    let mut c = c.borrow_mut();
                    c.files.refresh_receipt();
                    c.files.refresh_chip();
                }
            });
        });
        let signal = std::cell::RefCell::new(Some(signal));
        c.window.connect_destroy(move |w| {
            if let Some(id) = signal.take() {
                w.clipboard().disconnect(id);
            }
        });
        let weak = c.weak.clone();
        c.files.copy.connect_clicked(move |_| {
            if let Some(c) = weak.upgrade() {
                let mut c = c.borrow_mut();
                if c.sharing && publish(&c.window.clipboard(), &c.files.received) {
                    // Copied on this computer, so this is now the newest copy.
                    c.newer.clear();
                    c.mirrored = c.window.clipboard().content();
                    c.files.show_received();
                }
            }
        });
        let weak = c.weak.clone();
        c.files.other.connect_clicked(move |_| {
            if let Some(c) = weak.upgrade() {
                c.borrow_mut().take_instead();
            }
        });
        // "中止" on the desktop notification.
        if let Ok(bus) = gio::bus_get_sync(gio::BusType::Session, gio::Cancellable::NONE) {
            let weak = c.weak.clone();
            let notice = c.files.notice.clone();
            let watch = bus.subscribe_to_signal(
                Some(NOTICES),
                Some(NOTICES),
                Some("ActionInvoked"),
                Some(NOTICES_PATH),
                None,
                gio::DBusSignalFlags::NONE,
                move |signal| {
                    if let Some((id, action)) = signal.parameters.get::<(u32, String)>()
                        && action == "cancel"
                        && id == notice.0.get()
                        && let Some(c) = weak.upgrade()
                    {
                        c.borrow_mut().cancel_current();
                    }
                },
            );
            let watch = std::cell::RefCell::new(Some(watch));
            c.window.connect_destroy(move |_| {
                watch.take();
            });
        }
        let target = gtk4::DropTarget::new(gdk::FileList::static_type(), gdk::DragAction::COPY);
        // Refuse folders and oversized selections while still dragging.
        target.set_preload(true);
        // Preloading what is dragged from the title bar would fetch it from the
        // host, though it cannot be dropped here.
        let own = target.clone();
        c.files
            .chip_drag
            .connect_drag_begin(move |_, _| own.set_preload(false));
        let own = target.clone();
        c.files
            .chip_drag
            .connect_drag_end(move |_, _, _| own.set_preload(true));
        let weak = c.weak.clone();
        target.connect_enter(move |t, _, _| {
            weak.upgrade()
                .map_or(gdk::DragAction::empty(), |c| c.borrow().drag_over(t))
        });
        let weak = c.weak.clone();
        target.connect_motion(move |t, _, _| {
            weak.upgrade()
                .map_or(gdk::DragAction::empty(), |c| c.borrow().drag_over(t))
        });
        let weak = c.weak.clone();
        target.connect_leave(move |_| {
            if let Some(c) = weak.upgrade()
                && let Ok(c) = c.try_borrow()
            {
                c.files.hint.set_visible(false);
                if let Some(reason) = c.files.refused.take() {
                    c.notice(&reason);
                }
            }
        });
        let weak = c.weak.clone();
        target.connect_drop(move |_, value, _, _| {
            let Some(c) = weak.upgrade() else {
                return false;
            };
            let Ok(list) = value.get::<gdk::FileList>() else {
                return false;
            };
            let paths = list
                .files()
                .iter()
                .map(gio::File::path)
                .collect::<Option<Vec<_>>>();
            let mut c = c.borrow_mut();
            c.files.hint.set_visible(false);
            let Some(paths) = paths else {
                c.notice("この PC に保存したファイルを選んでください");
                return false;
            };
            if paths == c.files.received {
                return false;
            }
            if c.files.on_demand && c.files.busy_line() && c.blocked().is_none() {
                c.files.queue.push_back(paths);
                c.files.updated = None;
                return true;
            }
            c.send_files(paths, None)
        });
        video.add_controller(target);
    }

    fn id(&mut self) -> u64 {
        self.next += 1;
        self.next
    }

    /// Whether a transfer is running or has been asked for.
    fn busy_line(&self) -> bool {
        self.transfer.is_some() || self.fetching.is_some()
    }

    fn show_received(&mut self) {
        let fullscreen = self
            .bar
            .root()
            .and_downcast::<gtk4::Window>()
            .is_some_and(|w| w.is_fullscreen());
        // Nothing to drop onto while this window covers the screen.
        let clipboard = self.bar.clipboard();
        // Text mirrored from the host since is ours too, but not these files.
        let ours = clipboard.is_local() && clipboard.formats().contain_mime_type(files::COPY);
        let hint = match (ours, fullscreen) {
            // Keys go to the host until the window is put away.
            (true, true) => "手元に戻り（Ctrl+Alt+Shift+D）\nCtrl+V で貼り付けます",
            (true, false) => "Ctrl+V で貼り付け、またはここからドラッグ",
            (false, true) => "「コピー」を押すと貼り付けられます",
            (false, false) => "「コピー」を押すか、ここからドラッグ",
        };
        self.copy.set_visible(!ours);
        self.show(&format!(
            "{} から受信しました  {}\n{hint}",
            self.peer, self.summary
        ));
    }

    /// Whether a widget belongs to the transfer panel.
    pub fn owns(&self, widget: &gtk4::Widget) -> bool {
        widget == self.bar.upcast_ref::<gtk4::Widget>() || widget.is_ancestor(&self.bar)
    }

    /// A short tip at the top, clear of the host's menu.
    pub fn tip(&self, text: &str) {
        self.hint.set_text(text);
        self.hint.set_visible(true);
        let hint = self.hint.clone();
        let text = text.to_string();
        glib::timeout_add_local_once(Duration::from_secs(5), move || {
            if hint.text() == text {
                hint.set_visible(false);
            }
        });
    }

    /// Whether the host already has these files from this viewer.
    pub fn holds(&self, stamp: &Stamp) -> bool {
        self.uploaded
            .as_ref()
            .is_some_and(|(_, sent, _)| sent == stamp)
    }

    pub fn refresh_chip(&mut self) {
        let clipboard = self.bar.clipboard();
        let current = self
            .offer
            .as_ref()
            .filter(|(offer, _)| clipboard.content().as_ref() == Some(offer))
            .and_then(|(_, id)| self.claims.iter().find(|c| c.id == *id && !c.lost))
            .filter(|_| !self.off);
        if let Some(claim) = current {
            self.chip_name.set_text(&claim.summary);
            self.chip.set_tooltip_text(Some(&format!(
                "{} でコピーした物です。手元で Ctrl+V、またはここからフォルダーへドラッグ",
                self.peer
            )));
        }
        self.chip.set_visible(current.is_some());
    }

    /// Why files are still on their way, if they are.
    pub fn unfinished(&self) -> Option<String> {
        self.busy_line().then(|| {
            let way = if self.receiving { "受信" } else { "送信" };
            format!("{} を{way}しています", self.summary)
        })
    }

    /// Drops that wait behind the running transfer.
    pub fn queued(&self) -> usize {
        self.queue.len()
    }

    pub fn refresh_receipt(&mut self) {
        if !self.received.is_empty() && self.bar.is_visible() {
            self.show_received();
        }
    }

    /// The user went back to work: put a finished notice away.
    pub fn dismiss(&mut self) {
        if !self.busy_line() && self.reuse.is_none() && !self.keep {
            self.instead = None;
            self.other.set_visible(false);
            self.bar.set_visible(false);
        }
    }

    fn reason(&self, failure: Failure) -> String {
        let receiver = if self.receiving {
            "この PC"
        } else {
            &self.peer
        };
        match failure {
            Failure::Count if !self.on_demand => {
                "一度に渡せるのは128件までです。分けるか、圧縮して送ってください".into()
            }
            Failure::Type if !self.on_demand => {
                "フォルダーとリンクは送れません。フォルダーは圧縮してください".into()
            }
            Failure::Space => format!("{receiver} の空き容量が足りません"),
            Failure::Write => format!("{receiver} でファイルを保存できませんでした"),
            other => other.message().into(),
        }
    }

    fn reset(&mut self) {
        // Files that never arrived must not stay on the clipboard. Only take
        // back what this viewer put there.
        if let Some(batch) = self.claimed.take()
            && !batch.exists()
            && self.bar.clipboard().is_local()
        {
            let _ = self.bar.clipboard().set_content(gdk::ContentProvider::NONE);
        }
        self.keep = false;
        self.busy.set_visible(false);
        self.transfer = None;
        self.paste = None;
        self.sending = None;
        self.reuse = None;
        self.request = None;
        self.updated = None;
        self.bar.set_visible(false);
        self.received.clear();
        self.instead = None;
        self.other.set_visible(false);
        self.copy.set_visible(false);
        self.asked = false;
        self.skipped = 0;
        self.label.set_cursor_from_name(Some("default"));
        self.drag.set_content(gdk::ContentProvider::NONE);
    }

    fn show(&mut self, text: &str) {
        self.shown += 1;
        self.unseen = None;
        self.label.set_text(text);
        self.progress.set_visible(self.transfer.is_some());
        self.close.set_label(if self.busy_line() {
            "中止"
        } else {
            "閉じる"
        });
        self.bar.set_visible(true);
    }

    pub fn cancel_paste(&mut self) {
        self.paste = None;
        if let Some(reuse) = &mut self.reuse {
            reuse.key = None;
        }
    }

    /// A new session starts with nothing on the host, and nothing to fetch
    /// from the last one.
    pub fn forget_session(&mut self) {
        self.uploaded = None;
        self.offered = None;
        self.upload_wanted = false;
        self.queue.clear();
        self.fetching = None;
        // Dropping the senders gives the waiting pastes nothing.
        self.waiting.clear();
        for claim in &mut self.claims {
            claim.lost = true;
        }
        self.offer = None;
        self.chip.set_visible(false);
    }
}

impl Client {
    pub(super) fn stop_files(&mut self) {
        let running = self.files.transfer.as_ref().map(|t| t.id);
        if let Some(id) = running.or(self.files.fetching) {
            self.send(&Msg::Files { id, op: Op::Cancel });
        }
        self.files.fetching = None;
        self.files.waiting.clear();
        self.give_up_upload();
        self.files.queue.clear();
        self.files.notice.close();
        self.files.reset();
    }

    /// Stop what is on the line now. What was asked for after it still goes.
    pub(super) fn cancel_current(&mut self) {
        self.drop_current();
        self.next_transfer();
    }

    fn drop_current(&mut self) {
        let running = self.files.transfer.as_ref().map(|t| t.id);
        if let Some(id) = running.or(self.files.fetching) {
            self.send(&Msg::Files { id, op: Op::Cancel });
        }
        if let Some(id) = self.files.fetching.take() {
            self.files.waiting.retain(|(n, _)| *n != id);
        }
        self.files.notice.close();
        self.files.reset();
    }

    /// A paste on the host still waits for files it will not get: tell it.
    fn give_up_upload(&mut self) {
        if std::mem::take(&mut self.files.upload_wanted)
            && let Some(id) = self.files.offered.as_ref().map(|o| o.id)
        {
            self.send(&Msg::Files { id, op: Op::Cancel });
        }
    }

    pub(super) fn files_focus_changed(&mut self) {
        self.files.off = self.opts.view_only || !self.opts.clipboard;
        self.files.refresh_chip();
        // What finished while the user was away is seen now: start its time.
        if self.window.is_active()
            && let Some(wait) = self.files.unseen.take()
        {
            self.hide_files_after(wait);
        }
        if !self.opts.clipboard
            || self.opts.view_only
            || self.quitting
            || self.receiver.is_none()
            || !self.clipboard
        {
            self.files.request = None;
            self.files.reuse = None;
            self.files.cancel_paste();
            // Keep finished notices: only a running transfer stops.
            if self.files.busy_line() {
                let mut note = format!(
                    "{}\n転送を中断しました。必要ならコピーし直してください",
                    self.files.summary
                );
                let dropped = self.files.queue.len();
                if dropped > 0 {
                    note = format!("{note}\n待っていた{dropped}回分も送っていません");
                }
                self.stop_files();
                self.files.show(&note);
                self.hide_files_after(FAILURE);
            }
        } else if !self.sharing {
            self.newer.away = true;
            // Finish an explicit transfer in the background, but don't paste
            // into a different application or start a new clipboard read.
            self.files.request = None;
            self.files.cancel_paste();
        }
    }

    pub(super) fn request_files(&mut self) {
        // Newer hosts list every copy without being asked.
        if self.files.enabled
            && self.sharing
            && !self.files.on_demand
            && self.files.transfer.is_none()
        {
            let id = self.files.id();
            self.files.request = Some((id, Instant::now()));
            self.send(&Msg::Files { id, op: Op::Copy });
        }
    }

    /// Why files cannot go to the host at all.
    pub(super) fn blocked(&self) -> Option<String> {
        let peer = &self.files.peer;
        Some(if self.opts.view_only {
            "閲覧専用です。Ctrl+Alt+Shift+Z で解除できます".into()
        } else if !self.opts.clipboard {
            "設定の「クリップボードとファイルを共有」がオフです".into()
        } else if self.receiver.is_none() || self.quitting {
            "接続してからもう一度お試しください".into()
        } else if !self.files.enabled || !self.clipboard {
            format!(
                "{peer} はファイルを受け付けていません\n{peer} の ~/.config/tonari/config の [server] に\nclipboard = true と files = true を入れて、\nsystemctl --user restart tonari.service を実行してください"
            )
        } else {
            return None;
        })
    }

    fn drop_blocked(&self) -> Option<String> {
        self.blocked().or_else(|| {
            self.files
                .busy_line()
                .then(|| "ファイル転送中です。完了後にもう一度お試しください".into())
        })
    }

    fn drag_over(&self, target: &gtk4::DropTarget) -> gdk::DragAction {
        let dragged = target.value_as::<gdk::FileList>().map(|l| l.files());
        let on_demand = self.files.on_demand;
        let own = self.files.drag.drag().is_some() || self.files.chip_drag.drag().is_some();
        // A newer host takes another batch while one is still going.
        let waits = on_demand && self.files.busy_line() && !own;
        let refused = if own {
            Some("別の接続先か手元のフォルダーへドラッグしてください".into())
        } else if waits {
            self.blocked()
        } else {
            self.drop_blocked()
        };
        let refused = refused.or_else(|| {
            let files = dragged?;
            let limit = if on_demand {
                files::MAX_ENTRIES
            } else {
                files::MAX_FILES
            };
            if files.len() > limit {
                return Some(self.files.reason(Failure::Count));
            }
            let folder = files.iter().any(|f| f.path().is_some_and(|p| p.is_dir()));
            (folder && !on_demand).then(|| self.files.reason(Failure::Type))
        });
        let peer = &self.files.peer;
        self.files
            .hint
            .set_text(&refused.clone().unwrap_or_else(|| {
                format!("どこで離しても {peer} のダウンロード/tonari に保存します")
            }));
        self.files.hint.set_visible(true);
        let action = if refused.is_none() {
            gdk::DragAction::COPY
        } else {
            gdk::DragAction::empty()
        };
        // Passing over our own window on the way elsewhere needs no notice.
        self.files.refused.replace(refused.filter(|_| !own));
        action
    }

    /// Let the host paste these local files. Nothing is sent until it does.
    pub(super) fn offer_local(&mut self, paths: Vec<PathBuf>, stamp: Stamp) {
        // The same files keep their id, so the host need not receive them
        // twice. What a folder holds can change unnoticed: send it again.
        let running = self.files.transfer.as_ref().map(|t| t.id);
        let same = self.files.offered.as_ref().filter(|o| {
            o.stamp == stamp && (running == Some(o.id) || !paths.iter().any(|p| p.is_dir()))
        });
        let id = match same {
            Some(offered) => offered.id,
            None => {
                // A paste still waiting belongs to the files offered before.
                self.give_up_upload();
                self.files.id()
            }
        };
        self.announce(Offered {
            id,
            paths: Some(paths),
            stamp,
        });
    }

    /// Let the host paste files that another viewer offers here.
    pub(super) fn offer_foreign(&mut self, stamp: Stamp) {
        self.give_up_upload();
        let id = self.files.id();
        self.announce(Offered {
            id,
            paths: None,
            stamp,
        });
    }

    fn announce(&mut self, offered: Offered) {
        let id = offered.id;
        self.files.offered = Some(offered);
        self.files.instead = None;
        self.files.other.set_visible(false);
        self.send(&Msg::Files {
            id,
            op: Op::Announce,
        });
    }

    /// The host's copy goes first, being newer as far as anyone can tell. Offer
    /// the local files instead: they may have been copied again meanwhile.
    pub(super) fn offer_instead(&mut self, paths: Vec<PathBuf>, stamp: Stamp, key: Option<u32>) {
        // The host's own files, brought here: nothing else to offer.
        if self.files.busy_line() || paths.iter().all(|p| p.starts_with(files::staging())) {
            return;
        }
        // The local files cannot go there at all: say why, offer nothing.
        if let Some(reason) = self.blocked() {
            self.notice(&reason);
            return;
        }
        let Some(name) = paths.first().and_then(|p| p.file_name()?.to_str()) else {
            return;
        };
        let name = summarize(name, paths.len() as u64);
        let peer = &self.files.peer;
        let (note, button) = if key.is_some() {
            (
                format!("{peer} でコピーした物を貼り付けました"),
                format!("手元の「{name}」も貼る"),
            )
        } else {
            (
                format!("「貼り付け」で入るのは、{peer} でコピーした物です"),
                format!("手元の「{name}」にする"),
            )
        };
        self.files.reset();
        self.files.instead = Some(Instead { paths, stamp, key });
        self.files.other.set_label(&button);
        self.files.other.set_visible(true);
        self.files.show(&note);
        self.hide_files_after(Duration::from_secs(12));
    }

    fn take_instead(&mut self) {
        let Some(instead) = self.files.instead.take() else {
            return;
        };
        self.files.other.set_visible(false);
        self.files.bar.set_visible(false);
        if !self.sharing {
            return;
        }
        // Chosen here and now, so it is the newest copy.
        self.newer.clear();
        let Instead { paths, stamp, key } = instead;
        if self.files.on_demand {
            self.offer_local(paths, stamp);
            if let Some(code) = key {
                self.press_paste(code);
            }
        } else if let Some(code) = key {
            self.paste_files(paths, stamp, code);
        }
    }

    /// Files were copied on the host. Offer them here without fetching them.
    fn host_listed(&mut self, id: u64, name: &str, items: u64, cut: bool) {
        if !self.sharing || !self.files.enabled || !self.files.on_demand {
            return;
        }
        let Ok(batch) = files::new_batch() else {
            return;
        };
        let offer: gdk::ContentProvider = self.host_files(id).upcast();
        if self.window.clipboard().set_content(Some(&offer)).is_err() {
            return;
        }
        self.mirrored = Some(offer.clone());
        self.newer.mirrored(Stamp::Offered(id));
        // Earlier offers can still be asked for by a paste already waiting.
        self.files.claims.retain(|c| c.id != id);
        if self.files.claims.len() >= 4 {
            self.files.claims.remove(0);
        }
        self.files.claims.push(Claim {
            id,
            batch,
            summary: summarize(name, items),
            paths: None,
            fetched: None,
            cut,
            lost: false,
        });
        self.files.chip_drag.set_content(Some(&offer));
        self.files.offer = Some((offer, id));
        self.files.refresh_chip();
        // Whatever the panel said about the copy before this one is over.
        self.files.dismiss();
        // Fullscreen shows neither the name nor a way to the local desktop.
        if self.window.is_fullscreen() && !std::mem::replace(&mut self.files.told_way_back, true) {
            self.notice("手元でも貼り付けられます。この PC に戻るには Ctrl+Alt+Shift+D");
        }
    }

    fn host_files(&self, id: u64) -> HostFiles {
        let weak = self.weak.clone();
        HostFiles::new(id, move || {
            let weak = weak.clone();
            Box::pin(async move {
                // The clipboard may ask while the viewer is busy with itself.
                glib::timeout_future(Duration::ZERO).await;
                let files = weak.upgrade()?.borrow_mut().want(id)?;
                files.recv().await.ok()
            })
        })
    }

    /// Something here takes the host's files: hand them over, as they are now.
    fn want(&mut self, id: u64) -> Option<async_channel::Receiver<Vec<PathBuf>>> {
        let connected = self.receiver.is_some() && !self.quitting && self.files.enabled;
        // Nothing crosses in view-only or with sharing off. What is already
        // here can still be pasted.
        let off = self.opts.view_only || !self.opts.clipboard;
        let claim = self.files.claims.iter().find(|c| c.id == id)?;
        let lost = claim.lost || !connected || off;
        let (send, receive) = async_channel::bounded(1);
        let kept = claim.paths.as_ref().filter(|p| all_here(p));
        let recent = claim.fetched.is_some_and(|t| t.elapsed() < SAME_PASTE);
        if let Some(paths) = kept.filter(|_| lost || recent) {
            let _ = send.try_send(paths.clone());
            return Some(receive);
        }
        if lost {
            let reason = match self.blocked() {
                Some(reason) if off => reason,
                _ => format!(
                    "{} との接続が切れたので受け取れません。もう一度コピーしてください",
                    self.files.peer
                ),
            };
            let note = format!("{}\n{reason}", claim.summary);
            self.tell_failure(&note);
            return None;
        }
        self.files.waiting.push((id, send));
        self.next_transfer();
        Some(receive)
    }

    /// Something did not work, wherever the user is looking.
    fn tell_failure(&mut self, note: &str) {
        if !self.files.busy_line() {
            self.files.reset();
            self.files.show(note);
            self.hide_files_after(FAILURE);
        }
        let more = !self.files.waiting.is_empty()
            || self.files.upload_wanted
            || !self.files.queue.is_empty();
        if more || !self.window.is_active() {
            self.files
                .notice
                .show("ファイルを渡せませんでした", note, false);
        }
    }

    /// Start what waited for the line to be free.
    fn next_transfer(&mut self) {
        if self.files.busy_line() {
            return;
        }
        if let Some(&(id, _)) = self.files.waiting.first() {
            self.fetch(id);
        } else if self.files.upload_wanted {
            self.upload_offered();
        } else if let Some(paths) = self.files.queue.pop_front() {
            self.send_files(paths, None);
        }
    }

    fn fetch(&mut self, id: u64) {
        let Some(summary) = self
            .files
            .claims
            .iter()
            .find(|c| c.id == id)
            .map(|c| c.summary.clone())
        else {
            self.files.waiting.retain(|(n, _)| *n != id);
            return;
        };
        self.files.reset();
        self.files.fetching = Some(id);
        self.files.receiving = true;
        self.files.summary = summary;
        self.send(&Msg::Files { id, op: Op::Fetch });
        self.files.show("受信を準備中…");
        let weak = self.weak.clone();
        // Small files arrive before a notification could be read.
        glib::timeout_add_local_once(Duration::from_millis(1500), move || {
            let Some(c) = weak.upgrade() else { return };
            let c = c.borrow();
            if c.files.fetching == Some(id) && !c.window.is_active() {
                let peer = &c.files.peer;
                c.files.notice.show(
                    &format!("{peer} から受信しています"),
                    &format!("{}\n届くまで、そのままお待ちください", c.files.summary),
                    true,
                );
            }
        });
        let weak = self.weak.clone();
        glib::timeout_add_local_once(Duration::from_secs(60), move || {
            let Some(c) = weak.upgrade() else { return };
            let mut c = c.borrow_mut();
            if c.files.fetching == Some(id) && c.files.transfer.is_none() {
                c.fetch_failed(id, Failure::Interrupted);
            }
        });
    }

    /// The pastes waiting for this claim get nothing: say why, where the user is.
    fn fetch_failed(&mut self, id: u64, reason: Failure) {
        let note = format!("{}\n{}", self.files.summary, self.files.reason(reason));
        self.files.fetching = None;
        self.files.waiting.retain(|(n, _)| *n != id);
        self.files.reset();
        self.files.notice.close();
        self.tell_failure(&note);
        self.next_transfer();
    }

    fn upload_offered(&mut self) {
        self.files.upload_wanted = false;
        let Some(offered) = &self.files.offered else {
            return;
        };
        let (id, stamp) = (offered.id, offered.stamp.clone());
        let Some(paths) = offered.paths.clone() else {
            return self.read_offered(id, stamp);
        };
        self.start_files(
            id,
            Job::Send {
                paths,
                drop: false,
                tree: true,
            },
        );
        self.files.asked = true;
        self.files.sending = Some(stamp);
    }

    /// The host pasted another viewer's offer: have that viewer fetch the
    /// files, then send them on.
    fn read_offered(&mut self, id: u64, stamp: Stamp) {
        self.files.reading = Some(id);
        let weak = self.weak.clone();
        // Small files are here before this could be read.
        glib::timeout_add_local_once(Duration::from_secs(1), move || {
            let Some(c) = weak.upgrade() else { return };
            let mut c = c.borrow_mut();
            if c.files.reading == Some(id) && !c.files.busy_line() {
                c.files.reset();
                c.files
                    .show("ほかの接続先から受け取っています\n届くまで、そのままお待ちください");
                c.files.waiting_note = Some(c.files.shown);
            }
        });
        let weak = self.weak.clone();
        let clipboard = self.window.clipboard();
        glib::spawn_future_local(async move {
            // Only what was announced, not whatever is copied by now.
            let (_, now) = crate::clipboard::local(clipboard.clone()).await;
            let paths = if now == stamp {
                crate::clipboard::offered_files(clipboard).await
            } else {
                None
            };
            let Some(c) = weak.upgrade() else { return };
            let mut c = c.borrow_mut();
            c.files.reading = None;
            // Progress or a failure takes the note's place.
            if c.files.waiting_note.take() == Some(c.files.shown) {
                c.files.reset();
            }
            let Some(offered) = c.files.offered.as_mut().filter(|o| o.id == id) else {
                c.send(&Msg::Files { id, op: Op::Cancel });
                return;
            };
            if paths.is_some() {
                offered.paths = paths;
                c.files.upload_wanted = true;
                c.next_transfer();
            } else {
                c.send(&Msg::Files { id, op: Op::Cancel });
                c.tell_failure("ほかの接続先から受け取らずに終わりました\n中止していなければ、もう一度コピーしてください");
            }
        });
    }

    /// Ctrl+V with local files. The same files pasted again are not re-sent.
    pub(super) fn paste_files(&mut self, paths: Vec<PathBuf>, stamp: Stamp, key: u32) {
        let again = self
            .files
            .uploaded
            .as_ref()
            .filter(|(_, sent, _)| *sent == stamp && self.drop_blocked().is_none())
            .map(|(batch, _, summary)| (*batch, summary.clone()));
        if let Some((batch, summary)) = again {
            self.files.reset();
            self.files.summary = summary;
            self.files.reuse = Some(Reuse {
                batch,
                paths,
                key: Some(key),
            });
            self.send(&Msg::Files {
                id: batch,
                op: Op::Reuse,
            });
        } else if self.send_files(paths, Some(key)) {
            self.files.sending = Some(stamp);
        }
    }

    fn press_paste(&self, code: u32) {
        // Do not hold Ctrl or queue keystrokes for the duration of a copy.
        let modifiers = if code == 110 { [42, 54] } else { [29, 97] };
        let held = modifiers.iter().any(|k| self.keys.contains(*k));
        let key = |k, p| self.send(&Msg::Key { k, p });
        if !held {
            key(modifiers[0], true);
        }
        key(code, true);
        key(code, false);
        if !held {
            key(modifiers[0], false);
        }
    }

    /// Hide a short notice, unless the user is away and has not seen it.
    fn hide_files_later(&self) {
        self.hide_files_after(Duration::from_secs(6));
    }

    fn hide_files_after(&self, wait: Duration) {
        let weak = self.weak.clone();
        let shown = self.files.shown;
        glib::timeout_add_local_once(wait, move || {
            if let Some(c) = weak.upgrade() {
                let mut c = c.borrow_mut();
                if c.files.shown != shown {
                } else if c.window.is_active() {
                    c.files.dismiss();
                } else {
                    c.files.unseen = Some(wait);
                }
            }
        });
    }

    pub(super) fn send_files(&mut self, paths: Vec<PathBuf>, paste: Option<u32>) -> bool {
        if let Some(reason) = self.drop_blocked() {
            if !self.files.busy_line() {
                self.notice(&reason);
            } else {
                self.files.busy.set_visible(true);
            }
            return false;
        }
        let id = self.files.id();
        self.start_files(
            id,
            Job::Send {
                paths,
                drop: paste.is_none(),
                tree: self.files.on_demand,
            },
        );
        self.files.paste = paste;
        true
    }

    fn start_files(&mut self, id: u64, job: Job) {
        self.files.reset();
        self.files.receiving = matches!(job, Job::Receive { .. });
        self.files.upload = matches!(job, Job::Send { drop: false, .. });
        let (name, count) = match &job {
            Job::Send { paths, .. } => {
                // Links are left out: do not name the batch after one.
                let mut kept = paths.iter().filter(|p| !p.is_symlink());
                let first = kept.next().and_then(|p| p.file_name()?.to_str());
                (first, 1 + kept.count())
            }
            Job::Receive { entries, .. } => {
                (entries.first().map(|e| e.name.as_str()), entries.len())
            }
        };
        self.files.first = name.unwrap_or("").into();
        // A fetch already has its name, and its count may be in later parts.
        if self.files.fetching != Some(id) {
            self.files.summary = summarize(&self.files.first, count as u64);
        } else if let Some(claim) = self.files.claims.iter().find(|c| c.id == id) {
            self.files.summary = claim.summary.clone();
        }
        self.files.progress.set_fraction(0.);
        self.files.started = Instant::now();
        let weak = self.weak.clone();
        self.files.transfer = Some(Transfer::start(id, job, move |event| {
            if let Some(c) = weak.upgrade() {
                c.borrow_mut().file_event(id, event);
            }
        }));
        self.files.show(if self.files.receiving {
            "受信を準備中…"
        } else {
            "送信を準備中…"
        });
    }

    /// The window is going away with a host copy that was never fetched: this
    /// computer's clipboard empties with it, which nothing else would show.
    pub(super) fn tell_unfetched(&self) {
        let clipboard = self.window.clipboard();
        let Some(claim) = self
            .files
            .offer
            .as_ref()
            .filter(|(offer, _)| clipboard.content().as_ref() == Some(offer))
            .and_then(|(_, id)| self.files.claims.iter().find(|c| c.id == *id))
            .filter(|claim| claim.fetched.is_none())
        else {
            return;
        };
        self.files.notice.show(
            &format!("{} は受け取っていません", claim.summary),
            &format!(
                "tonari を閉じたので貼り付けられません。接続し直して {} でもう一度コピーしてください",
                self.files.peer
            ),
            false,
        );
        // The process may end right after this.
        if let Ok(bus) = gio::bus_get_sync(gio::BusType::Session, gio::Cancellable::NONE) {
            let _ = bus.flush_sync(gio::Cancellable::NONE);
        }
    }

    pub(super) fn file_message(&mut self, id: u64, op: Op) {
        match &op {
            Op::Listed {
                name, items, cut, ..
            } => {
                self.host_listed(id, name, *items, *cut);
                return;
            }
            Op::Fetch => {
                let ours = self.files.offered.as_ref().is_some_and(|o| o.id == id);
                if ours && self.blocked().is_none() {
                    self.files.upload_wanted = true;
                    self.next_transfer();
                } else {
                    self.send(&Msg::Files { id, op: Op::Cancel });
                }
                return;
            }
            _ => (),
        }
        let continued = self.files.transfer.as_ref().is_some_and(|t| t.id == id);
        if let Op::Offer {
            entries,
            drop: false,
            more,
            skipped,
        } = &op
            && !continued
            && self.files.fetching == Some(id)
        {
            let Some(claim) = self.files.claims.iter_mut().find(|c| c.id == id) else {
                self.cancel_current();
                return;
            };
            // The last copy of this batch was removed: take another place.
            if claim.batch.exists()
                && let Ok(batch) = files::new_batch()
            {
                claim.batch = batch;
            }
            let into = Some(claim.batch.clone());
            let (entries, more, skipped) = (entries.clone(), *more, *skipped);
            self.start_files(
                id,
                Job::Receive {
                    entries,
                    more,
                    into,
                },
            );
            self.files.fetching = Some(id);
            self.files.skipped = skipped;
            return;
        }
        if let Op::Offer {
            entries,
            drop: false,
            more,
            ..
        } = &op
            && !continued
        {
            let (entries, more) = (entries.clone(), *more);
            if self.sharing
                && self.files.enabled
                && self.files.transfer.is_none()
                && self
                    .files
                    .request
                    .is_some_and(|(n, at)| n == id && at.elapsed() < Duration::from_secs(10))
            {
                let Ok(batch) = files::new_batch() else {
                    self.send(&Msg::Files { id, op: Op::Cancel });
                    return;
                };
                let paths: Vec<_> = entries.iter().map(|e| batch.join(&e.name)).collect();
                let valid = files::validate(&entries).is_ok();
                let into = Some(batch.clone());
                self.start_files(
                    id,
                    Job::Receive {
                        entries,
                        more,
                        into,
                    },
                );
                // Put the files on the clipboard already, while this window
                // may still do so: nothing copied earlier is pasted instead,
                // and they are there even if the user moves on.
                if valid && publish(&self.window.clipboard(), &paths) {
                    self.mirrored = self.window.clipboard().content();
                    self.files.claimed = Some(batch);
                    self.newer.mirrored(Stamp::claimed(&paths));
                }
            } else {
                self.send(&Msg::Files { id, op: Op::Cancel });
            }
            return;
        }
        if self.files.reuse.as_ref().is_some_and(|r| r.batch == id) {
            let Some(reuse) = self.files.reuse.take() else {
                return;
            };
            match op {
                Op::Done { selected: true, .. } => {
                    if let Some(code) = reuse.key
                        && self.sharing
                    {
                        self.press_paste(code);
                        let note = format!(
                            "{}\n{} に渡し、Ctrl+V を押しました",
                            self.files.summary, self.files.peer
                        );
                        self.files.show(&note);
                        self.hide_files_later();
                    }
                }
                // The host no longer has them: send them again.
                _ => {
                    self.files.uploaded = None;
                    if let Some(code) = reuse.key
                        && self.sharing
                    {
                        let stamp = Stamp::files(&reuse.paths);
                        self.paste_files(reuse.paths, stamp, code);
                    }
                }
            }
            return;
        }
        let active = self.files.transfer.as_ref().filter(|t| t.id == id);
        if let Op::Failed(reason) = op {
            let unlisted = self.files.on_demand && id >= crate::clipboard::HOST_ID;
            if self.files.fetching == Some(id) {
                self.fetch_failed(id, reason);
            } else if active.is_some() {
                let note = format!("{}\n{}", self.files.summary, self.files.reason(reason));
                self.files.reset();
                self.tell_failure(&note);
                self.next_transfer();
            } else if (unlisted || self.files.request.is_some_and(|(n, _)| n == id))
                && !self.files.busy_line()
            {
                // What was just copied there cannot come here.
                let mut note = self.files.reason(reason);
                if reason == Failure::Type
                    && !self.window.clipboard().formats().mime_types().is_empty()
                {
                    note = format!("{note}\n手元のクリップボードは前のままです");
                }
                self.files.reset();
                self.files.show(&note);
                self.hide_files_later();
            }
        } else if let Some(t) = active
            && (op == Op::Cancel || !t.push(op))
        {
            let note = format!("{}\n{}", self.files.summary, Failure::Interrupted.message());
            self.drop_current();
            self.tell_failure(&note);
            self.next_transfer();
        }
    }

    fn file_event(&mut self, id: u64, event: Event) {
        if !self.files.transfer.as_ref().is_some_and(|t| t.id == id) {
            return;
        }
        match event {
            Event::Wire(op) => self.send(&Msg::Files { id, op }),
            Event::Progress { written, total } => {
                if self
                    .files
                    .updated
                    .is_none_or(|t| t.elapsed() >= Duration::from_millis(150))
                {
                    self.files.updated = Some(Instant::now());
                    let peer = &self.files.peer;
                    let action = if self.files.receiving {
                        format!("{peer} から受信中")
                    } else {
                        format!("{peer} へ送信中")
                    };
                    let elapsed = self.files.started.elapsed().as_secs_f64();
                    let rest = (total - written) as f64 * elapsed / written.max(1) as f64;
                    let rest = match rest.ceil() as u64 {
                        _ if elapsed < 2. || written == 0 => String::new(),
                        s @ 0..60 => format!("（残り約{s}秒）"),
                        s => format!("（残り約{}分）", s.div_ceil(60)),
                    };
                    let after = match self.files.paste {
                        _ if self.files.asked => {
                            "\n届くと貼り付けます。もう一度押す必要はありません"
                        }
                        _ if !self.files.upload || elapsed < 2. => "",
                        Some(_) => "\n操作せずに待つと、そのまま貼り付けます",
                        None => "\n貼り付けは保留中です。終わったら Ctrl+V を押してください",
                    };
                    self.files
                        .progress
                        .set_fraction(written as f64 / total.max(1) as f64);
                    let queued = match self.files.queue.len() {
                        0 => String::new(),
                        n => format!("\nほかに{n}回分の送信が待っています"),
                    };
                    self.files.show(&format!(
                        "{}\n{action}  {} / {}{rest}{after}{queued}",
                        self.files.summary,
                        glib::format_size(written),
                        glib::format_size(total)
                    ));
                }
            }
            Event::Received(paths) => {
                self.send(&Msg::Files {
                    id,
                    op: Op::Done {
                        folder: files::folder(&paths),
                        selected: false,
                        saved: files::first_name(&paths),
                    },
                });
                self.files.transfer = None;
                self.files.busy.set_visible(false);
                let files: Vec<_> = paths.iter().map(gio::File::for_path).collect();
                self.files
                    .drag
                    .set_content(Some(&gdk::ContentProvider::for_value(
                        &gdk::FileList::from_array(&files).to_value(),
                    )));
                self.files.label.set_cursor_from_name(Some("grab"));
                if self.files.fetching == Some(id) {
                    self.fetched(id, paths);
                    return;
                }
                self.files.received = paths;
                self.files.show_received();
                // Nothing can be dragged from it here: get out of the way.
                if self.window.is_fullscreen() {
                    self.hide_files_later();
                }
            }
            Event::Sent {
                folder,
                selected,
                saved,
                skipped,
            } => {
                let paste = self.files.paste.take();
                let sent = self.files.sending.take();
                let upload = self.files.upload;
                let asked = self.files.asked;
                let slow = self.files.started.elapsed() >= Duration::from_secs(3);
                self.files.reset();
                if let Some(stamp) = sent {
                    self.files.uploaded = Some((id, stamp, self.files.summary.clone()));
                }
                let summary = self.files.summary.clone();
                let peer = self.files.peer.clone();
                // The host confirmed SetSelection.
                let pasted = paste.filter(|_| selected && self.sharing);
                let postponed = upload && !asked && pasted.is_none();
                // A paste on the host shows its own result: say only what it
                // cannot show.
                let note = if let Some(code) = pasted {
                    self.press_paste(code);
                    Some(format!("{summary}\n{peer} に渡し、Ctrl+V を押しました"))
                } else if asked {
                    (skipped > 0).then(|| format!("{summary}\n{peer} に渡しました"))
                } else if upload {
                    Some(format!(
                        "{summary}\n送信済みで、まだ貼り付けていません\n{peer} で保存先を開いて Ctrl+V を押してください。その前に手元で別の物をコピーすると、そちらが貼られます"
                    ))
                } else {
                    let numbered = if saved.is_empty() || saved == self.files.first {
                        String::new()
                    } else {
                        format!("\n同じ名前があるため「{saved}」にしました")
                    };
                    Some(format!(
                        "{summary}\n{peer} のダウンロード/{folder} に保存しました{numbered}"
                    ))
                };
                if let Some(note) = note {
                    self.files.keep = postponed;
                    self.files.show(&format!("{note}{}", left_out(skipped)));
                    if !postponed && skipped == 0 {
                        self.hide_files_later();
                    }
                }
                if slow && !postponed && !self.window.is_active() {
                    let title = if asked {
                        format!("{peer} に送り終わりました")
                    } else {
                        format!("{peer} のダウンロード/{folder} に保存しました")
                    };
                    self.files.notice.show(&title, &summary, false);
                }
                if asked {
                    self.note_cut_sent();
                }
                self.next_transfer();
            }
            Event::Failed(reason, file) => {
                self.send(&Msg::Files {
                    id,
                    op: Op::Failed(reason),
                });
                if self.files.fetching == Some(id) {
                    self.fetch_failed(id, reason);
                    return;
                }
                let why = match file {
                    Some(file) => {
                        // A single file is already named above.
                        let which = if file == self.files.summary {
                            String::new()
                        } else {
                            format!("「{file}」を")
                        };
                        format!(
                            "{which}読み取れないため、何も送っていません\n移動や削除をしたか、権限がないか、書き込み中です"
                        )
                    }
                    None => self.files.reason(reason),
                };
                let note = format!("{}\n{why}", self.files.summary);
                self.files.reset();
                self.tell_failure(&note);
                self.next_transfer();
            }
        }
    }

    /// Files cut here were pasted there: they are still here too.
    fn note_cut_sent(&self) {
        let weak = self.weak.clone();
        let clipboard = self.window.clipboard();
        glib::spawn_future_local(async move {
            if !crate::clipboard::is_cut(clipboard).await {
                return;
            }
            if let Some(c) = weak.upgrade() {
                let mut c = c.borrow_mut();
                if !c.files.busy_line() {
                    c.files.reset();
                    c.files
                        .show("切り取りはコピーになりました\n元のファイルは手元に残っています");
                    c.hide_files_later();
                }
            }
        });
    }

    /// The host's files are here: give them to whatever asked. The files
    /// appearing there is the news; only what they cannot show is said.
    fn fetched(&mut self, id: u64, paths: Vec<PathBuf>) {
        self.files.fetching = None;
        let mut cut = false;
        if let Some(claim) = self.files.claims.iter_mut().find(|c| c.id == id) {
            claim.paths = Some(paths.clone());
            claim.fetched = Some(Instant::now());
            cut = claim.cut;
        }
        let (now, later) = std::mem::take(&mut self.files.waiting)
            .into_iter()
            .partition::<Vec<_>, _>(|(n, _)| *n == id);
        self.files.waiting = later;
        for (_, waiting) in now {
            let _ = waiting.try_send(paths.clone());
        }
        self.files.notice.close();
        let mut note = left_out(self.files.skipped);
        if cut {
            note = format!(
                "\n切り取りはコピーになりました。元は {} に残っています{note}",
                self.files.peer
            );
        }
        let summary = self.files.summary.clone();
        self.files.reset();
        if !note.is_empty() {
            self.files.show(&format!("{summary}\n受け取りました{note}"));
            self.hide_files_later();
        }
        self.next_transfer();
    }
}
