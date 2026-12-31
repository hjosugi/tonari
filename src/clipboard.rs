//! Focus-scoped clipboard exchange on the authenticated control channel.
//! A client sends local data only on a paste gesture or a drop. A host reports
//! new selections, never the selection present at attach time.
use std::cell::{Cell, RefCell};
use std::path::PathBuf;
use std::rc::Rc;
use std::time::{Duration, Instant, SystemTime};

use gtk4::{gdk, gio, glib, prelude::*};
use serde::{Deserialize, Serialize};

use crate::files;
use crate::mutter::{RD_BUS, RD_SESSION};
use crate::proto::Msg;

const MAX: usize = 1024 * 1024;
const BLOCK: usize = 24 * 1024;
const TIMEOUT: Duration = Duration::from_secs(3);
const TEXT: &[&str] = &[
    "text/plain;charset=utf-8",
    "text/plain;charset=UTF-8",
    "UTF8_STRING",
    "text/plain",
];
const PNG: &[&str] = &["image/png"];

/// GNOME can permit an authenticated mirror of its lock screen. The desktop
/// clipboard must stay private while the screen shield is active, even when
/// the viewer had focus before locking or connects after locking.
pub fn watch_screen_shield(
    bus: &gio::DBusConnection,
    changed: impl Fn(bool) + 'static,
) -> (bool, gio::SignalSubscription) {
    const SHELL: &str = "org.gnome.Shell.ScreenShield";
    const PATH: &str = "/org/gnome/ScreenSaver";
    const INTERFACE: &str = "org.gnome.ScreenSaver";
    let watch = bus.subscribe_to_signal(
        Some(SHELL),
        Some(INTERFACE),
        Some("ActiveChanged"),
        Some(PATH),
        None,
        gio::DBusSignalFlags::NONE,
        move |signal| {
            if let Some((active,)) = signal.parameters.get::<(bool,)>() {
                changed(active);
            }
        },
    );
    let active = match bus.call_sync(
        Some(SHELL),
        PATH,
        INTERFACE,
        "GetActive",
        None,
        None,
        gio::DBusCallFlags::NO_AUTO_START,
        1000,
        gio::Cancellable::NONE,
    ) {
        Ok(value) => value.get::<(bool,)>().is_none_or(|(active,)| active),
        // Standalone Mutter has no GNOME Shell or screen shield.
        Err(e)
            if e.matches(gio::DBusError::NameHasNoOwner)
                || e.matches(gio::DBusError::ServiceUnknown) =>
        {
            false
        }
        Err(e) => {
            log::warn!("cannot check the GNOME screen shield, pausing clipboard: {e}");
            true
        }
    };
    (active, watch)
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq)]
pub enum Format {
    Text,
    Png,
}

impl Format {
    fn types(self) -> &'static [&'static str] {
        match self {
            Self::Text => TEXT,
            Self::Png => PNG,
        }
    }
    fn choose(types: &[impl AsRef<str>]) -> Option<(Self, &'static str)> {
        if types
            .iter()
            .any(|m| sensitive(m.as_ref()) || matches!(m.as_ref(), files::URIS | files::COPY))
        {
            return None;
        }
        for format in [Self::Png, Self::Text] {
            for &mime in format.types() {
                if types.iter().any(|s| s.as_ref() == mime) {
                    return Some((format, mime));
                }
            }
        }
        None
    }
    fn valid(self, data: &[u8]) -> bool {
        if data.is_empty() || data.len() > MAX {
            return false;
        }
        match self {
            Self::Text => !data.contains(&0) && std::str::from_utf8(data).is_ok(),
            // Transfer encoded bytes, never decode a peer's image in tonari.
            Self::Png => {
                data.starts_with(b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR")
                    && data.get(16..24).is_some_and(|size| {
                        size.as_chunks::<4>()
                            .0
                            .iter()
                            .all(|d| (1..=8192).contains(&u32::from_be_bytes(*d)))
                    })
            }
        }
    }
}

#[derive(Clone, Serialize, Deserialize, PartialEq)]
pub struct Chunk {
    format: Format,
    total: usize,
    offset: usize,
    data: String,
}

impl std::fmt::Debug for Chunk {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Clipboard(redacted)")
    }
}

pub struct Content(Format, Vec<u8>);

impl Content {
    pub fn send(&self, mut send: impl FnMut(&Msg)) {
        for (index, bytes) in self.1.chunks(BLOCK).enumerate() {
            send(&Msg::Clipboard {
                chunk: Chunk {
                    format: self.0,
                    total: self.1.len(),
                    offset: index * BLOCK,
                    data: glib::base64_encode(bytes).into(),
                },
            });
        }
    }

    pub fn stamp(&self) -> Stamp {
        Stamp::Bytes(self.0, self.1.clone())
    }

    pub fn publish(self, clipboard: &gdk::Clipboard) {
        match self.0 {
            Format::Text => clipboard.set_text(std::str::from_utf8(&self.1).unwrap()),
            Format::Png => {
                let bytes = glib::Bytes::from_owned(self.1);
                let _ =
                    clipboard.set_content(Some(&gdk::ContentProvider::for_bytes(PNG[0], &bytes)));
            }
        }
    }
}

#[derive(Default)]
pub struct Incoming(Option<(Format, usize, Vec<u8>)>);

impl Incoming {
    pub fn push(&mut self, chunk: Chunk) -> Option<Content> {
        let Chunk {
            format,
            total,
            offset,
            data,
        } = chunk;
        let prev = self.0.take();
        if total > MAX
            || offset >= total
            || data.len() > BLOCK * 4 / 3
            || data.as_bytes().contains(&0)
        {
            return None;
        }
        let mut buf = if offset == 0 {
            Vec::new()
        } else {
            let (kind, len, bytes) = prev?;
            if kind != format || len != total || offset != bytes.len() {
                return None;
            }
            bytes
        };
        let bytes = glib::base64_decode(&data);
        if bytes.len() != BLOCK.min(total - offset) || glib::base64_encode(&bytes).as_str() != data
        {
            return None;
        }
        buf.extend_from_slice(&bytes);
        if buf.len() == total {
            return format.valid(&buf).then_some(Content(format, buf));
        }
        self.0 = Some((format, total, buf));
        None
    }
}

async fn read(stream: &gio::InputStream) -> Option<Vec<u8>> {
    let mut buf = Vec::new();
    loop {
        let bytes = stream
            .read_bytes_future(BLOCK, glib::Priority::DEFAULT)
            .await
            .ok()?;
        if bytes.is_empty() {
            break;
        }
        if buf.len() + bytes.len() > MAX {
            return None;
        }
        buf.extend_from_slice(&bytes);
    }
    Some(buf)
}

pub enum Selection {
    Bytes(Content),
    Files(Vec<PathBuf>),
}

/// Tells a new local copy from the one seen before. Wayland re-announces the
/// same selection on every focus change, so change signals cannot.
#[derive(PartialEq)]
pub enum Stamp {
    Empty,
    Bytes(Format, Vec<u8>),
    Files(Vec<(PathBuf, Option<(u64, SystemTime)>)>),
    Other(Vec<String>),
}

impl Stamp {
    /// Files put on the clipboard before they have arrived.
    pub fn claimed(paths: &[PathBuf]) -> Self {
        Self::Files(paths.iter().map(|p| (p.clone(), None)).collect())
    }

    /// Like ==, but a file seen before it existed matches it afterwards.
    fn same_copy(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Files(a), Self::Files(b)) => {
                a.len() == b.len()
                    && a.iter()
                        .zip(b)
                        .all(|(a, b)| a.0 == b.0 && (a.1 == b.1 || a.1.is_none() || b.1.is_none()))
            }
            _ => self == other,
        }
    }

    pub fn files(paths: &[PathBuf]) -> Self {
        Self::Files(
            paths
                .iter()
                .map(|p| {
                    let meta = p.metadata().ok();
                    let state = meta.and_then(|m| Some((m.len(), m.modified().ok()?)));
                    (p.clone(), state)
                })
                .collect(),
        )
    }
}

/// Last copy wins. Once something is copied or cut on the host, a paste leaves
/// the host's clipboard alone until something else is copied here.
#[derive(Default)]
pub struct Newer {
    generation: u64,
    /// The local copy the host's is newer than. Some(None) while reading it.
    than: Option<Option<Stamp>>,
    /// The window lost focus since, so the same thing may have been re-copied.
    pub away: bool,
}

impl Newer {
    pub fn host_copied(&mut self) -> u64 {
        self.away = false;
        self.generation += 1;
        self.than = Some(None);
        self.generation
    }

    /// The local content at the time of that copy, once read.
    pub fn seen(&mut self, generation: u64, local: Stamp) {
        if generation == self.generation && self.than.is_some() {
            self.than = Some(Some(local));
        }
    }

    /// The host's content was mirrored into the local clipboard.
    pub fn mirrored(&mut self, local: Stamp) {
        self.generation += 1;
        self.than = Some(Some(local));
    }

    pub fn clear(&mut self) {
        self.generation += 1;
        self.than = None;
    }

    pub fn keeps_host(&self, local: &Stamp) -> bool {
        match &self.than {
            _ if *local == Stamp::Empty => true,
            None => false,
            Some(seen) => seen.as_ref().is_none_or(|seen| seen.same_copy(local)),
        }
    }
}

impl Selection {
    fn types(&self) -> &'static [&'static str] {
        match self {
            Self::Bytes(content) => content.0.types(),
            Self::Files(_) => &[files::COPY, files::URIS],
        }
    }
    fn bytes(&self, mime: &str) -> Vec<u8> {
        match self {
            Self::Bytes(content) => content.1.clone(),
            Self::Files(paths) => files::selection(paths, mime),
        }
    }
}

fn choose(
    types: &[impl AsRef<str>],
    files_allowed: bool,
) -> Option<(Option<Format>, &'static str)> {
    if files_allowed && !types.iter().any(|m| sensitive(m.as_ref())) {
        for mime in [files::COPY, files::URIS] {
            if types.iter().any(|m| m.as_ref() == mime) {
                return Some((None, mime));
            }
        }
    }
    Format::choose(types).map(|(f, m)| (Some(f), m))
}

fn sensitive(mime: &str) -> bool {
    matches!(
        mime,
        "x-kde-passwordManagerHint"
            | "application/x-kde-passwordmanagerhint"
            | "application/x-keepassxc"
    )
}

async fn read_selection(
    stream: &gio::InputStream,
    format: Option<Format>,
    mime: &str,
    skip_cut: bool,
) -> Option<Selection> {
    let data = read(stream).await?;
    // A cut is a move within one computer: never send it across.
    if skip_cut && mime == files::COPY && data.starts_with(b"cut") {
        return None;
    }
    match format {
        Some(f) => f.valid(&data).then_some(Selection::Bytes(Content(f, data))),
        None => Some(Selection::Files(
            files::parse(mime, &data).unwrap_or_default(),
        )),
    }
}

/// The shareable local selection, if any, and what identifies it.
pub async fn local(clipboard: gdk::Clipboard) -> (Option<Selection>, Stamp) {
    let mut types: Vec<String> = clipboard
        .formats()
        .mime_types()
        .iter()
        .map(|m| m.to_string())
        .collect();
    types.sort();
    let data = glib::future_with_timeout(TIMEOUT, async {
        let (format, mime) = choose(&types, true)?;
        let (stream, _) = clipboard
            .read_future(&[mime], glib::Priority::DEFAULT)
            .await
            .ok()?;
        read_selection(&stream, format, mime, false).await
    })
    .await
    .ok()
    .flatten();
    let stamp = match &data {
        Some(Selection::Bytes(content)) => content.stamp(),
        Some(Selection::Files(paths)) => Stamp::files(paths),
        None if types.is_empty() => Stamp::Empty,
        None => Stamp::Other(types),
    };
    (data, stamp)
}

#[derive(Clone)]
struct Session(gio::DBusConnection, String);

impl Session {
    fn notify(&self, method: &'static str, args: Option<&glib::Variant>) {
        self.0.call(
            Some(RD_BUS),
            &self.1,
            RD_SESSION,
            method,
            args,
            None,
            gio::DBusCallFlags::NONE,
            3000,
            gio::Cancellable::NONE,
            move |r| {
                if r.is_err() {
                    log::debug!("clipboard {method} failed")
                }
            },
        );
    }
    async fn pipe(&self, method: &str, args: glib::Variant) -> Option<std::os::fd::OwnedFd> {
        let (result, fds) = self
            .0
            .call_with_unix_fd_list_future(
                Some(RD_BUS),
                &self.1,
                RD_SESSION,
                method,
                Some(&args),
                Some(glib::VariantTy::new("(h)").unwrap()),
                gio::DBusCallFlags::NONE,
                3000,
                None::<&gio::UnixFDList>,
            )
            .await
            .ok()?;
        let (handle,) = result.get::<(glib::variant::Handle,)>()?;
        fds?.get(handle.0).ok()
    }
}

pub enum Change {
    /// Something on the host was copied or cut.
    Owner,
    /// Content to forward. The id names the Ctrl+C that asked for files.
    Data(Selection, Option<u64>),
}

pub struct Host {
    session: Session,
    incoming: Incoming,
    selection: Rc<RefCell<Option<Selection>>>,
    request: Rc<Cell<Option<(u64, Instant)>>>,
    revision: Rc<Cell<u64>>,
    _signals: Vec<gio::SignalSubscription>,
    reader: Rc<RefCell<Option<glib::JoinHandle<()>>>>,
}

impl Host {
    pub fn enable(
        bus: &gio::DBusConnection,
        path: &str,
        send: impl Fn(Change) + 'static,
    ) -> Result<Self, glib::Error> {
        let session = Session(bus.clone(), path.into());
        // Enable emits the existing selection before replying. Subscribe only
        // afterwards to avoid exporting a pre-session clipboard.
        bus.call_sync(
            Some(RD_BUS),
            path,
            RD_SESSION,
            "EnableClipboard",
            Some(&glib::Variant::tuple_from_iter([glib::VariantDict::new(
                None,
            )
            .end()])),
            None,
            gio::DBusCallFlags::NONE,
            1000,
            gio::Cancellable::NONE,
        )?;
        let selection: Rc<RefCell<Option<Selection>>> = Rc::default();
        let request: Rc<Cell<Option<(u64, Instant)>>> = Rc::default();
        let reader: Rc<RefCell<Option<glib::JoinHandle<()>>>> = Rc::default();
        let revision = Rc::new(Cell::new(0));
        let owner = {
            let revision = revision.clone();
            let request = request.clone();
            let session = session.clone();
            let send = Rc::new(send);
            let reader = reader.clone();
            bus.subscribe_to_signal(
                Some(RD_BUS),
                Some(RD_SESSION),
                Some("SelectionOwnerChanged"),
                Some(path),
                None,
                gio::DBusSignalFlags::NONE,
                move |signal| {
                    if let Some(task) = reader.borrow_mut().take() {
                        task.abort();
                    }
                    let opts = glib::VariantDict::new(Some(&signal.parameters.child_value(0)));
                    if opts.lookup::<bool>("session-is-owner") != Ok(Some(false)) {
                        return;
                    }
                    revision.set(revision.get() + 1);
                    send(Change::Owner);
                    // Mutter's RemoteDesktop interface can wrap the array in
                    // a single-element tuple, unlike the Clipboard interface.
                    let Some(types) = opts.lookup_value("mime-types", None).and_then(|v| {
                        v.get::<Vec<String>>()
                            .or_else(|| v.get::<(Vec<String>,)>().map(|t| t.0))
                    }) else {
                        return;
                    };
                    let id = request
                        .take()
                        .filter(|(_, t)| t.elapsed() < TIMEOUT)
                        .map(|(id, _)| id);
                    let Some((format, mime)) = choose(&types, id.is_some()) else {
                        return;
                    };
                    let session = session.clone();
                    let send = send.clone();
                    *reader.borrow_mut() = Some(glib::spawn_future_local(async move {
                        if let Ok(Some(data)) = glib::future_with_timeout(TIMEOUT, async {
                            let fd = session.pipe("SelectionRead", (mime,).to_variant()).await?;
                            read_selection(
                                gio_unix::InputStream::take_fd(fd).upcast_ref(),
                                format,
                                mime,
                                true,
                            )
                            .await
                        })
                        .await
                        {
                            send(Change::Data(data, id));
                        }
                    }));
                },
            )
        };
        let transfer = {
            let session = session.clone();
            let selection = selection.clone();
            let writers = Rc::new(Cell::new(0));
            bus.subscribe_to_signal(
                Some(RD_BUS),
                Some(RD_SESSION),
                Some("SelectionTransfer"),
                Some(path),
                None,
                gio::DBusSignalFlags::NONE,
                move |signal| {
                    let Some((mime, serial)) = signal.parameters.get::<(String, u32)>() else {
                        return;
                    };
                    let slot = selection.borrow();
                    let Some(data) = slot
                        .as_ref()
                        .filter(|c| writers.get() < 4 && c.types().contains(&mime.as_str()))
                    else {
                        session.notify("SelectionWriteDone", Some(&(serial, false).to_variant()));
                        return;
                    };
                    let bytes = data.bytes(&mime);
                    let session = session.clone();
                    let writers = writers.clone();
                    writers.set(writers.get() + 1);
                    glib::spawn_future_local(async move {
                        let result = glib::future_with_timeout(TIMEOUT, async {
                            let fd = session
                                .pipe("SelectionWrite", (serial,).to_variant())
                                .await?;
                            let stream = gio_unix::OutputStream::take_fd(fd);
                            let (_, _, err) = stream
                                .write_all_future(bytes, glib::Priority::DEFAULT)
                                .await
                                .ok()?;
                            err.is_none().then_some(())
                        })
                        .await;
                        writers.set(writers.get() - 1);
                        session.notify(
                            "SelectionWriteDone",
                            Some(&(serial, matches!(result, Ok(Some(())))).to_variant()),
                        );
                    });
                },
            )
        };
        Ok(Self {
            session,
            selection,
            request,
            revision,
            incoming: Incoming::default(),
            _signals: vec![owner, transfer],
            reader,
        })
    }

    pub fn receive(&mut self, chunk: Chunk) {
        if let Some(data) = self.incoming.push(chunk) {
            self.publish(Selection::Bytes(data), |_| {});
        }
    }

    pub fn revision(&self) -> u64 {
        self.revision.get()
    }

    pub fn arm(&self, id: u64) {
        self.request.set(Some((id, Instant::now())));
    }

    pub fn publish(&self, data: Selection, done: impl FnOnce(bool) + 'static) {
        if let Some(task) = self.reader.borrow_mut().take() {
            task.abort();
        }
        self.request.set(None);
        self.revision.set(self.revision.get() + 1);
        let options = glib::VariantDict::new(None);
        options.insert_value("mime-types", &data.types().to_variant());
        *self.selection.borrow_mut() = Some(data);
        // Same bus as NotifyKeyboardKeycode, so SetSelection precedes V.
        self.session.0.call(
            Some(RD_BUS),
            &self.session.1,
            RD_SESSION,
            "SetSelection",
            Some(&glib::Variant::tuple_from_iter([options.end()])),
            None,
            gio::DBusCallFlags::NONE,
            3000,
            gio::Cancellable::NONE,
            move |r| done(r.is_ok()),
        );
    }
}

impl Drop for Host {
    fn drop(&mut self) {
        if let Some(task) = self.reader.borrow_mut().take() {
            task.abort();
        }
        self.session.notify("DisableClipboard", None);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn bounded_roundtrip() {
        let data = "文字\n".repeat(MAX / 7).into_bytes();
        let content = Content(Format::Text, data.clone());
        let mut input = Incoming::default();
        let mut messages = vec![];
        content.send(|m| {
            assert!(crate::proto::encode(m).len() < crate::proto::MAX_LINE);
            let Msg::Clipboard { chunk } = m else {
                unreachable!()
            };
            assert!(!format!("{m:?}").contains(&chunk.data));
            messages.push(chunk.clone());
        });
        assert!(input.push(messages[1].clone()).is_none());
        assert!(input.push(messages[0].clone()).is_none());
        assert!(input.push(messages[2].clone()).is_none());
        assert!(input.0.is_none());
        let result = messages
            .into_iter()
            .filter_map(|m| input.push(m))
            .next()
            .unwrap();
        assert_eq!(result.1, data);
    }
    #[test]
    fn refuse_bad_chunks_and_oversized_declarations() {
        for (total, data) in [(3, "YW\0="), (MAX + 1, "YWJj"), (3, "YWJ!"), (4, "YWJj")] {
            let mut input = Incoming::default();
            assert!(
                input
                    .push(Chunk {
                        format: Format::Text,
                        offset: 0,
                        total,
                        data: data.into()
                    })
                    .is_none()
            );
            assert!(input.0.is_none());
        }
    }

    #[test]
    fn refuse_invalid_content_and_sensitive_types() {
        assert!(!Format::Text.valid(&[0xff]));
        assert!(!Format::Text.valid(b"foo\0bar"));
        assert!(!Format::Text.valid(&vec![b'a'; MAX + 1]));
        assert!(!Format::Png.valid(b"bad"));
        assert!(Format::choose(&["text/plain", "x-kde-passwordManagerHint"]).is_none());
        assert!(Format::choose(&["text/plain", "text/uri-list"]).is_none());
        let text = |s: &str| Stamp::Bytes(Format::Text, s.into());
        let mut newer = Newer::default();
        assert!(!newer.keeps_host(&text("a")));
        assert!(newer.keeps_host(&Stamp::Empty));
        let first = newer.host_copied();
        assert!(newer.keeps_host(&text("a")));
        newer.seen(first, text("a"));
        assert!(newer.keeps_host(&text("a")));
        assert!(!newer.keeps_host(&text("b")));
        let second = newer.host_copied();
        newer.mirrored(text("c"));
        newer.seen(second, text("a"));
        assert!(newer.keeps_host(&text("c")));
        assert!(!newer.keeps_host(&text("a")));
        newer.clear();
        assert!(!newer.keeps_host(&text("c")));
        // Claimed before it arrived, then found with its size and date.
        let path = [PathBuf::from("/nonexistent/tonari")];
        newer.mirrored(Stamp::claimed(&path));
        let arrived = Stamp::Files(vec![(path[0].clone(), Some((1, std::time::UNIX_EPOCH)))]);
        assert!(newer.keeps_host(&arrived));
        assert!(!newer.keeps_host(&Stamp::claimed(&[PathBuf::from("/other")])));
        assert!(choose(&[files::URIS, "text/plain"], false).is_none());
        assert!(choose(&[files::COPY, "application/x-keepassxc"], true).is_none());
        assert_eq!(
            choose(&[files::URIS, files::COPY], true),
            Some((None, files::COPY))
        );
    }
}
