use std::path::PathBuf;
use std::time::{Duration, Instant};

use gtk4::{gdk, gio, glib, prelude::*};

use super::{Client, Shared};
use crate::clipboard::Stamp;
use crate::files::{self, Event, Failure, Job, Op, Transfer};
use crate::proto::Msg;

pub(super) struct Panel {
    pub enabled: bool,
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
    pub fn new(overlay: &gtk4::Overlay, peer: &str) -> Self {
        let bar = gtk4::Box::new(gtk4::Orientation::Vertical, 8);
        bar.set_halign(gtk4::Align::Center);
        bar.set_valign(gtk4::Align::End);
        bar.set_margin_bottom(16);
        bar.add_css_class("tonari-status");
        let label = gtk4::Label::new(None);
        label.set_wrap(true);
        label.set_max_width_chars(48);
        label.set_wrap_mode(gtk4::pango::WrapMode::WordChar);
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
        let copy = gtk4::Button::with_label("コピー");
        let close = gtk4::Button::with_label("中止");
        let drag = gtk4::DragSource::new();
        drag.set_actions(gdk::DragAction::COPY);
        label.add_controller(drag.clone());
        bar.append(&label);
        let progress = gtk4::ProgressBar::new();
        progress.set_visible(false);
        bar.append(&progress);
        let busy = gtk4::Label::new(Some("次の転送は完了後にもう一度お試しください"));
        busy.set_wrap(true);
        busy.set_visible(false);
        bar.append(&busy);
        let actions = gtk4::Box::new(gtk4::Orientation::Horizontal, 8);
        actions.set_halign(gtk4::Align::Center);
        actions.append(&copy);
        actions.append(&close);
        bar.append(&actions);
        bar.set_visible(false);
        overlay.add_overlay(&bar);
        Self {
            enabled: false,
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
                let cancelled = c.files.transfer.is_some();
                c.stop_files();
                if cancelled {
                    c.files.show("中止しました");
                    c.hide_files_later(c.files.next);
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
                    c.borrow().files.refresh_receipt();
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
                    c.files.show_received();
                }
            }
        });
        let target = gtk4::DropTarget::new(gdk::FileList::static_type(), gdk::DragAction::COPY);
        // Refuse folders and oversized selections while still dragging.
        target.set_preload(true);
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
            c.send_files(paths, None)
        });
        video.add_controller(target);
    }

    fn id(&mut self) -> u64 {
        self.next += 1;
        self.next
    }

    fn show_received(&self) {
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

    pub fn refresh_receipt(&self) {
        if !self.received.is_empty() && self.bar.is_visible() {
            self.show_received();
        }
    }

    /// The user went back to work: put a finished notice away.
    pub fn dismiss(&self) {
        if self.transfer.is_none() && self.reuse.is_none() && !self.keep {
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
        self.copy.set_visible(false);
        self.label.set_cursor_from_name(Some("default"));
        self.drag.set_content(gdk::ContentProvider::NONE);
    }

    fn show(&self, text: &str) {
        self.label.set_text(text);
        self.progress.set_visible(self.transfer.is_some());
        self.close.set_label(if self.transfer.is_some() {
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

    /// A new session starts with nothing on the host.
    pub fn forget_uploads(&mut self) {
        self.uploaded = None;
    }
}

impl Client {
    pub(super) fn stop_files(&mut self) {
        if let Some(t) = &self.files.transfer {
            self.send(&Msg::Files {
                id: t.id,
                op: Op::Cancel,
            });
        }
        self.files.reset();
    }

    pub(super) fn files_focus_changed(&mut self) {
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
            if self.files.transfer.is_some() {
                self.stop_files();
                self.files.keep = true;
                self.files.show(Failure::Interrupted.message());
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
        if self.files.enabled && self.sharing && self.files.transfer.is_none() {
            let id = self.files.id();
            self.files.request = Some((id, Instant::now()));
            self.send(&Msg::Files { id, op: Op::Copy });
        }
    }

    fn drop_blocked(&self) -> Option<String> {
        let peer = &self.files.peer;
        Some(if self.files.drag.drag().is_some() {
            "別の接続先か手元のフォルダーへドラッグしてください".into()
        } else if self.opts.view_only {
            "閲覧専用です。Ctrl+Alt+Shift+Z で解除できます".into()
        } else if !self.opts.clipboard {
            "設定の「クリップボードとファイルを共有」がオフです".into()
        } else if self.receiver.is_none() || self.quitting {
            "接続してからもう一度お試しください".into()
        } else if !self.files.enabled || !self.clipboard {
            format!(
                "{peer} の ~/.config/tonari/config の [server] に clipboard = true と files = true を入れ、tonari を再起動してください"
            )
        } else if self.files.transfer.is_some() {
            "ファイル転送中です。完了後にもう一度お試しください".into()
        } else {
            return None;
        })
    }

    fn drag_over(&self, target: &gtk4::DropTarget) -> gdk::DragAction {
        let dragged = target.value_as::<gdk::FileList>().map(|l| l.files());
        let refused = self.drop_blocked().or_else(|| {
            let files = dragged?;
            if files.len() > files::MAX_FILES {
                return Some(Failure::Count.message().into());
            }
            let folder = files.iter().any(|f| f.path().is_some_and(|p| p.is_dir()));
            folder.then(|| Failure::Type.message().into())
        });
        let peer = &self.files.peer;
        self.files
            .hint
            .set_text(&refused.clone().unwrap_or_else(|| {
                format!("ドロップすると {peer} のダウンロード/tonari に保存します")
            }));
        self.files.hint.set_visible(true);
        let action = if refused.is_none() {
            gdk::DragAction::COPY
        } else {
            gdk::DragAction::empty()
        };
        // Passing over our own window on the way elsewhere needs no notice.
        let own = self.files.drag.drag().is_some();
        self.files.refused.replace(refused.filter(|_| !own));
        action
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
    fn hide_files_later(&self, id: u64) {
        let weak = self.weak.clone();
        glib::timeout_add_local_once(Duration::from_secs(6), move || {
            if let Some(c) = weak.upgrade() {
                let c = c.borrow();
                if c.files.next == id && c.window.is_active() {
                    c.files.dismiss();
                }
            }
        });
    }

    pub(super) fn send_files(&mut self, paths: Vec<PathBuf>, paste: Option<u32>) -> bool {
        if let Some(reason) = self.drop_blocked() {
            if self.files.transfer.is_none() {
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
            Job::Send { paths, .. } => (
                paths.first().and_then(|p| p.file_name()?.to_str()),
                paths.len(),
            ),
            Job::Receive { entries, .. } => {
                (entries.first().map(|e| e.name.as_str()), entries.len())
            }
        };
        self.files.first = name.unwrap_or("").into();
        let name: Vec<_> = name
            .unwrap_or("")
            .chars()
            .filter(|c| !c.is_control())
            .collect();
        let short = if name.len() > 22 {
            format!(
                "{}…{}",
                name[..11].iter().collect::<String>(),
                name[name.len() - 10..].iter().collect::<String>()
            )
        } else {
            name.iter().collect()
        };
        self.files.summary = if count > 1 {
            format!("{short} ほか{}件", count - 1)
        } else {
            short
        };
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

    pub(super) fn file_message(&mut self, id: u64, op: Op) {
        if let Op::Offer {
            entries,
            drop: false,
        } = op
        {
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
                self.start_files(id, Job::Receive { entries, into });
                // Put the files on the clipboard already, while this window
                // may still do so: nothing copied earlier is pasted instead,
                // and they are there even if the user moves on.
                if valid && publish(&self.window.clipboard(), &paths) {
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
                            "{} を {} に渡し、Ctrl+V を押しました",
                            self.files.summary, self.files.peer
                        );
                        self.files.show(&note);
                        self.hide_files_later(self.files.next);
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
            if active.is_some() || self.files.request.is_some_and(|(n, _)| n == id) {
                let mut note = self.files.reason(reason);
                let requested = self.files.transfer.is_none();
                if !requested {
                    note = format!("{}\n{note}", self.files.summary);
                } else if reason == Failure::Type {
                    note = format!("{note}\n手元のクリップボードは前のままです");
                }
                self.files.reset();
                self.files.show(&note);
                if requested {
                    self.hide_files_later(self.files.next);
                }
            }
        } else if let Some(t) = active
            && (op == Op::Cancel || !t.push(op))
        {
            self.stop_files();
            self.files.show(Failure::Interrupted.message());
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
                        _ if !self.files.upload || elapsed < 2. => "",
                        Some(_) => "\n操作せずに待つと、そのまま貼り付けます",
                        None => "\n貼り付けは保留中です。終わったら Ctrl+V を押してください",
                    };
                    self.files
                        .progress
                        .set_fraction(written as f64 / total.max(1) as f64);
                    self.files.show(&format!(
                        "{}\n{action}  {} / {}{rest}{after}",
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
                self.files.received = paths;
                self.files.show_received();
                // Nothing can be dragged from it here: get out of the way.
                if self.window.is_fullscreen() {
                    self.hide_files_later(id);
                }
            }
            Event::Sent {
                folder,
                selected,
                saved,
            } => {
                let paste = self.files.paste.take();
                let sent = self.files.sending.take();
                let upload = self.files.upload;
                self.files.reset();
                if let Some(stamp) = sent {
                    self.files.uploaded = Some((id, stamp, self.files.summary.clone()));
                }
                let summary = &self.files.summary;
                let peer = &self.files.peer;
                // The host confirmed SetSelection.
                let pasted = paste.filter(|_| selected && self.sharing);
                let note = if let Some(code) = pasted {
                    self.press_paste(code);
                    format!("{summary} を {peer} に渡し、Ctrl+V を押しました")
                } else if upload {
                    format!(
                        "{summary} は送信済みで、まだ貼り付けていません\n{peer} で保存先を開いて Ctrl+V を押してください。その前に手元で別の物をコピーすると、そちらが貼られます"
                    )
                } else {
                    let numbered = if saved.is_empty() || saved == self.files.first {
                        String::new()
                    } else {
                        format!("\n同じ名前があるため「{saved}」にしました")
                    };
                    format!("{summary} を {peer} のダウンロード/{folder} に保存しました{numbered}")
                };
                let postponed = upload && pasted.is_none();
                self.files.keep = postponed;
                self.files.show(&note);
                if !postponed {
                    self.hide_files_later(id);
                }
            }
            Event::Failed(reason) => {
                self.send(&Msg::Files {
                    id,
                    op: Op::Failed(reason),
                });
                let note = format!("{}\n{}", self.files.summary, self.files.reason(reason));
                self.files.reset();
                self.files.show(&note);
            }
        }
    }
}
