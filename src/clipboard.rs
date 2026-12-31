//! Focus-scoped clipboard exchange on the authenticated control channel.
//! A client sends local data only on a paste gesture or a drop. A host reports
//! new selections, never the selection present at attach time. Files cross only
//! when something on the other computer asks for them.
use std::cell::{Cell, RefCell};
use std::os::unix::fs::MetadataExt;
use std::path::PathBuf;
use std::pin::Pin;
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime};

use gtk4::{gdk, gio, glib, prelude::*, subclass::prelude::*};
use serde::{Deserialize, Serialize};

use crate::files;
use crate::mutter::{RD_BUS, RD_SESSION};
use crate::proto::Msg;

const MAX: usize = 1024 * 1024;
/// A list of file names, which can be long.
const LIST: usize = 8 * 1024 * 1024;
const BLOCK: usize = 24 * 1024;
const TIMEOUT: Duration = Duration::from_secs(3);
const TEXT: &[&str] = &[
    "text/plain;charset=utf-8",
    "text/plain;charset=UTF-8",
    "UTF8_STRING",
    "text/plain",
];
const PNG: &[&str] = &["image/png"];
/// Marks a viewer's offer of its host's files, with a number so that two
/// offers differ. Reading such a list fetches the files.
const OFFER: &str = "application/x-tonari-offer-";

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

async fn read(stream: &gio::InputStream, limit: usize) -> Option<Vec<u8>> {
    let mut buf = Vec::new();
    loop {
        let bytes = stream
            .read_bytes_future(BLOCK, glib::Priority::DEFAULT)
            .await
            .ok()?;
        if bytes.is_empty() {
            break;
        }
        if buf.len() + bytes.len() > limit {
            return None;
        }
        buf.extend_from_slice(&bytes);
    }
    Some(buf)
}

pub enum Selection {
    Bytes(Content),
    Files(Vec<PathBuf>),
    /// Files still on the other computer, fetched once something pastes them.
    Pending,
}

/// Where the files a paste asked for will be, or None if they cannot be had.
pub type Fetching = Pin<Box<dyn Future<Output = Option<Vec<PathBuf>>>>>;

mod provider {
    use super::*;

    type Fetch = Rc<dyn Fn() -> Fetching>;

    #[derive(Default)]
    pub struct HostFiles {
        pub id: Cell<u64>,
        pub fetch: RefCell<Option<Fetch>>,
    }

    #[glib::object_subclass]
    impl ObjectSubclass for HostFiles {
        const NAME: &'static str = "TonariHostFiles";
        type Type = super::HostFiles;
        type ParentType = gdk::ContentProvider;
    }
    impl ObjectImpl for HostFiles {}
    impl ContentProviderImpl for HostFiles {
        fn formats(&self) -> gdk::ContentFormats {
            let mark = format!("{OFFER}{}-{}", std::process::id(), self.id.get());
            gdk::ContentFormats::new(&[files::URIS, &mark])
        }

        // Nothing to hand to a clipboard manager: asking would fetch the files.
        fn storable_formats(&self) -> gdk::ContentFormats {
            gdk::ContentFormats::new(&[])
        }

        fn write_mime_type_future(
            &self,
            mime: &str,
            stream: &gio::OutputStream,
            priority: glib::Priority,
        ) -> Pin<Box<dyn Future<Output = Result<(), glib::Error>> + 'static>> {
            let fetch = self.fetch.borrow().clone();
            let mime = mime.to_string();
            let stream = stream.clone();
            Box::pin(async move {
                if mime != files::URIS {
                    return Ok(());
                }
                let paths = match fetch {
                    Some(fetch) => fetch().await,
                    None => None,
                };
                let paths = paths.ok_or_else(|| {
                    glib::Error::new(gio::IOErrorEnum::Cancelled, "the files were not received")
                })?;
                stream
                    .write_all_future(files::selection(&paths, &mime), priority)
                    .await
                    .map(|_| ())
                    .map_err(|(_, e)| e)
            })
        }
    }
}

glib::wrapper! {
    /// Files copied on the host: a clipboard or drag source that fetches them
    /// only when something on this computer takes them.
    pub struct HostFiles(ObjectSubclass<provider::HostFiles>) @extends gdk::ContentProvider;
}

impl HostFiles {
    pub fn new(id: u64, fetch: impl Fn() -> Fetching + 'static) -> Self {
        let files: Self = glib::Object::new();
        files.imp().id.set(id);
        files.imp().fetch.replace(Some(Rc::new(fetch)));
        files
    }

    pub fn id(&self) -> u64 {
        self.imp().id.get()
    }
}

/// Tells a new local copy from the one seen before. Wayland re-announces the
/// same selection on every focus change, so change signals cannot.
/// Size, modification time, inode and change time. Unlike the first two, the
/// change time cannot be set back after the content was replaced.
type FileState = (u64, SystemTime, u64, i64, i64);

#[derive(Clone, PartialEq)]
pub enum Stamp {
    Empty,
    Bytes(Format, Vec<u8>),
    Files(Vec<(PathBuf, Option<FileState>)>),
    /// The host's files, offered here under this id.
    Offered(u64),
    Other(Vec<String>),
}

impl Stamp {
    /// Files put on the clipboard before they have arrived.
    pub fn claimed(paths: &[PathBuf]) -> Self {
        Self::Files(paths.iter().map(|p| (p.clone(), None)).collect())
    }

    /// The same thing as the user chose it, whatever happened to the files.
    pub fn same_choice(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Files(a), Self::Files(b)) => a.iter().map(|f| &f.0).eq(b.iter().map(|f| &f.0)),
            _ => self == other,
        }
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
                    let state = meta.and_then(|m| {
                        let changed = (m.ino(), m.ctime(), m.ctime_nsec());
                        Some((m.len(), m.modified().ok()?, changed.0, changed.1, changed.2))
                    });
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
            // Alone, so that nothing reads it before there is a paste.
            Self::Pending => &[files::URIS],
        }
    }
    fn bytes(&self, mime: &str) -> Vec<u8> {
        match self {
            Self::Bytes(content) => content.1.clone(),
            Self::Files(paths) => files::selection(paths, mime),
            Self::Pending => Vec::new(),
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
) -> Option<(Selection, bool)> {
    let limit = if format.is_some() { MAX } else { LIST };
    let data = read(stream, limit).await?;
    let cut = mime == files::COPY && data.starts_with(b"cut");
    // A cut is a move within one computer: never send it across.
    if skip_cut && cut {
        return None;
    }
    let selection = match format {
        Some(f) => f
            .valid(&data)
            .then_some(Selection::Bytes(Content(f, data)))?,
        None => Selection::Files(files::parse(mime, &data).unwrap_or_default()),
    };
    Some((selection, cut))
}

/// Whether the files on a local clipboard were cut rather than copied.
pub async fn is_cut(clipboard: gdk::Clipboard) -> bool {
    if clipboard.content().and_downcast::<HostFiles>().is_some()
        || !clipboard.formats().contain_mime_type(files::COPY)
    {
        return false;
    }
    let read = async {
        let (stream, _) = clipboard
            .read_future(&[files::COPY], glib::Priority::DEFAULT)
            .await
            .ok()?;
        read(&stream, LIST).await
    };
    glib::future_with_timeout(TIMEOUT, read)
        .await
        .ok()
        .flatten()
        .is_some_and(|data| data.starts_with(b"cut"))
}

/// Whether this is another viewer's offer of its host's files.
pub fn is_offer(stamp: &Stamp) -> bool {
    matches!(stamp, Stamp::Other(types) if types.iter().any(|t| t.starts_with(OFFER)))
}

/// The files of such an offer, however long they take to arrive.
pub async fn offered_files(clipboard: gdk::Clipboard) -> Option<Vec<PathBuf>> {
    let (stream, _) = clipboard
        .read_future(&[files::URIS], glib::Priority::DEFAULT)
        .await
        .ok()?;
    files::parse(files::URIS, &read(&stream, LIST).await?)
}

/// The shareable local selection, if any, and what identifies it.
pub async fn local(clipboard: gdk::Clipboard) -> (Option<Selection>, Stamp) {
    // Reading our own offer of the host's files would fetch them.
    if let Some(offered) = clipboard.content().and_downcast::<HostFiles>() {
        return (None, Stamp::Offered(offered.id()));
    }
    let mut types: Vec<String> = clipboard
        .formats()
        .mime_types()
        .iter()
        .map(|m| m.to_string())
        .collect();
    types.sort();
    // Another viewer's offer is only read when something takes the files.
    if types.iter().any(|t| t.starts_with(OFFER)) {
        return (None, Stamp::Other(types));
    }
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
    .flatten()
    .map(|(selection, _)| selection);
    let stamp = match &data {
        Some(Selection::Bytes(content)) => content.stamp(),
        Some(Selection::Files(paths)) => Stamp::files(paths),
        // Reading never yields Pending.
        Some(Selection::Pending) | None if types.is_empty() => Stamp::Empty,
        Some(Selection::Pending) | None => Stamp::Other(types),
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
    /// Something on the host was copied or cut, or its clipboard was emptied.
    /// `files` says that what was copied are files.
    Owner { cleared: bool, files: bool },
    /// Content to forward. The id names the Ctrl+C that asked for files.
    Data(Selection, Option<u64>, bool),
    /// Something on the host is pasting the announced files.
    Wanted(Waiting),
}

/// A paste on the host, waiting for its list of files. Dropping it gives the
/// pasting application nothing.
pub struct Waiting {
    session: Session,
    serial: u32,
    stream: gio_unix::OutputStream,
}

impl Waiting {
    pub fn finish(self, paths: Option<&[PathBuf]>) {
        let data = paths.map(|p| files::selection(p, files::URIS));
        glib::spawn_future_local(async move {
            let written = match data {
                Some(data) => matches!(
                    glib::future_with_timeout(
                        TIMEOUT,
                        self.stream.write_all_future(data, glib::Priority::DEFAULT)
                    )
                    .await,
                    Ok(Ok((_, _, None)))
                ),
                None => false,
            };
            let _ = self.stream.close(gio::Cancellable::NONE);
            // Fails harmlessly if the viewer lost focus meanwhile.
            self.session.notify(
                "SelectionWriteDone",
                Some(&(self.serial, written).to_variant()),
            );
        });
    }
}

/// Ids of batches the host lists by itself start here, clear of the viewer's.
pub const HOST_ID: u64 = 1 << 52;

pub struct Host {
    session: Session,
    incoming: Incoming,
    selection: Rc<RefCell<Option<Selection>>>,
    request: Rc<Cell<Option<(u64, Instant)>>>,
    revision: Rc<Cell<u64>>,
    /// The viewer is looking elsewhere: note that something was copied, but
    /// read and send nothing.
    paused: Rc<Cell<bool>>,
    missed: Rc<Cell<bool>>,
    _signals: Vec<gio::SignalSubscription>,
    reader: Rc<RefCell<Option<glib::JoinHandle<()>>>>,
}

impl Host {
    /// A viewer that fetches files only when they are pasted is told about every
    /// copy of files, cuts too. Older viewers receive files at once, so theirs
    /// must have been asked for, and a cut is never sent.
    pub fn enable(
        bus: &gio::DBusConnection,
        path: &str,
        list_files: bool,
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
        let paused = Rc::new(Cell::new(false));
        let missed = Rc::new(Cell::new(false));
        let send = Rc::new(send);
        let owner = {
            let revision = revision.clone();
            let request = request.clone();
            let session = session.clone();
            let send = send.clone();
            let reader = reader.clone();
            let paused = paused.clone();
            let missed = missed.clone();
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
                    // Mutter's RemoteDesktop interface can wrap the array in
                    // a single-element tuple, unlike the Clipboard interface.
                    let types = opts.lookup_value("mime-types", None).and_then(|v| {
                        v.get::<Vec<String>>()
                            .or_else(|| v.get::<(Vec<String>,)>().map(|t| t.0))
                    });
                    let cleared = types.as_ref().is_none_or(Vec::is_empty);
                    if paused.get() {
                        missed.set(missed.get() || !cleared);
                        return;
                    }
                    let files = types
                        .as_ref()
                        .is_some_and(|t| matches!(choose(t, true), Some((None, _))));
                    send(Change::Owner { cleared, files });
                    let Some(types) = types else {
                        return;
                    };
                    let id = request
                        .take()
                        .filter(|(_, t)| t.elapsed() < TIMEOUT)
                        .map(|(id, _)| id);
                    let Some((format, mime)) = choose(&types, list_files || id.is_some()) else {
                        return;
                    };
                    let session = session.clone();
                    let send = send.clone();
                    let id = id.or_else(|| {
                        (list_files && format.is_none()).then(|| {
                            static NEXT: AtomicU64 = AtomicU64::new(HOST_ID);
                            NEXT.fetch_add(1, Ordering::Relaxed)
                        })
                    });
                    *reader.borrow_mut() = Some(glib::spawn_future_local(async move {
                        if let Ok(Some((data, cut))) = glib::future_with_timeout(TIMEOUT, async {
                            let fd = session.pipe("SelectionRead", (mime,).to_variant()).await?;
                            read_selection(
                                gio_unix::InputStream::take_fd(fd).upcast_ref(),
                                format,
                                mime,
                                !list_files,
                            )
                            .await
                        })
                        .await
                        {
                            send(Change::Data(data, id, cut));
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
                    if matches!(*slot, Some(Selection::Pending)) && mime == files::URIS {
                        // Open the pipe now: mutter drops a request left
                        // unanswered for 15 s, but an open pipe can wait as
                        // long as the files take.
                        let session = session.clone();
                        let send = send.clone();
                        glib::spawn_future_local(async move {
                            let args = (serial,).to_variant();
                            if let Some(fd) = session.pipe("SelectionWrite", args).await {
                                send(Change::Wanted(Waiting {
                                    session,
                                    serial,
                                    stream: gio_unix::OutputStream::take_fd(fd),
                                }));
                            }
                        });
                        return;
                    }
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
            paused,
            missed,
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

    /// Stop watching for this viewer, and remember whether something new was
    /// copied meanwhile. What was published stays on the clipboard.
    pub fn pause(&self) {
        self.paused.set(true);
        self.request.set(None);
        if let Some(task) = self.reader.borrow_mut().take() {
            task.abort();
        }
    }

    /// Watch again. True if something was copied since pause.
    pub fn resume(&self) -> bool {
        self.paused.set(false);
        self.missed.replace(false)
    }

    /// The announced files are here: later pastes need not ask again.
    pub fn arrived(&self, paths: &[PathBuf]) {
        let mut slot = self.selection.borrow_mut();
        if matches!(*slot, Some(Selection::Pending)) {
            *slot = Some(Selection::Files(paths.to_vec()));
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
        // A rewrite of the same length with the old time put back is noticed.
        let file = std::env::temp_dir().join(format!("tonari-stamp-{}", std::process::id()));
        std::fs::write(&file, "AAAA").unwrap();
        let time = std::fs::metadata(&file).unwrap().modified().unwrap();
        let before = Stamp::files(std::slice::from_ref(&file));
        std::thread::sleep(std::time::Duration::from_millis(20));
        std::fs::write(&file, "BBBB").unwrap();
        std::fs::File::options()
            .write(true)
            .open(&file)
            .unwrap()
            .set_modified(time)
            .unwrap();
        assert!(before != Stamp::files(std::slice::from_ref(&file)));
        std::fs::remove_file(&file).unwrap();
        // Claimed before it arrived, then found with its size and date.
        let path = [PathBuf::from("/nonexistent/tonari")];
        newer.mirrored(Stamp::claimed(&path));
        let arrived = Stamp::Files(vec![(
            path[0].clone(),
            Some((1, std::time::UNIX_EPOCH, 0, 0, 0)),
        )]);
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
