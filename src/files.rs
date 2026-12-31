//! One file batch per authenticated display. The worker owns the files. Only
//! bounded messages cross the main loop, and credit returns after a disk write.
use std::collections::{HashMap, VecDeque};
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, ensure};
use gtk4::glib;
use openssl::hash::{Hasher, MessageDigest};
use serde::{Deserialize, Serialize};

const BLOCK: usize = 36 * 1024;
const WINDOW: usize = 16;
/// What peers without folder support take: this many plain files.
pub const MAX_FILES: usize = 128;
/// Files and folders in one batch, counting what the folders hold.
pub const MAX_ENTRIES: usize = 20_000;
const MAX_DEPTH: usize = 32;
/// Room for the message around one part of a long list.
const PART: usize = crate::proto::MAX_LINE - 1024;
const IDLE: Duration = Duration::from_secs(60);
/// Clipboard copies are only a stepping stone to a paste. The original stays
/// on the sending computer, so old ones are removed.
const STAGED: Duration = Duration::from_secs(24 * 60 * 60);
/// Written when a staged batch is complete. Anything newer was saved by the user.
const MARK: &str = ".tonari-received";
pub const COPY: &str = "x-special/gnome-copied-files";
pub const URIS: &str = "text/uri-list";

#[derive(Clone, PartialEq, Serialize, Deserialize)]
pub struct Entry {
    /// A path inside the batch, "/"-separated. A folder comes before what it
    /// holds.
    pub name: String,
    size: u64,
    /// Seconds since 1970, or 0 when unknown.
    #[serde(default)]
    mtime: u64,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    dir: bool,
}

fn zero(n: &u64) -> bool {
    *n == 0
}

#[derive(Clone, PartialEq, Serialize, Deserialize)]
pub enum Op {
    // Arm just the next selection following a remote Ctrl+C. Never accept a
    // path to open from the wire, even from a paired peer.
    Copy,
    Offer {
        entries: Vec<Entry>,
        drop: bool,
        /// Another part of this list follows.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        more: bool,
        /// Links and special files left out of the folders.
        #[serde(default, skip_serializing_if = "zero")]
        skipped: u64,
    },
    // Put the batch already uploaded under this id back on the clipboard.
    Reuse,
    /// Client -> server: put files on the host's clipboard that are sent only
    /// once something there pastes them.
    Announce,
    /// Send the files that were announced or listed, now.
    Fetch,
    /// Server -> client: files were copied there. Nothing is sent until Fetch.
    Listed {
        /// The first of them, and how many were selected.
        name: String,
        items: u64,
        folder: bool,
        /// Their size, unless folders are among them.
        bytes: u64,
        /// Cut, not copied. Pasting on the viewer still leaves them here.
        #[serde(default)]
        cut: bool,
    },
    Ready,
    Data {
        offset: u64,
        bytes: String,
    },
    Ack(u64),
    Finish(String),
    Done {
        folder: String,
        selected: bool,
        /// What the first file is called where it landed.
        #[serde(default)]
        saved: String,
    },
    Cancel,
    Failed(Failure),
}

impl std::fmt::Debug for Op {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Files(redacted)")
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub enum Failure {
    Source,
    Count,
    Type,
    Space,
    Write,
    Interrupted,
    Busy,
}

impl Failure {
    pub fn message(self) -> &'static str {
        match self {
            Self::Count => {
                "一度に渡せるのは、フォルダーの中身も数えて2万件までです。分けるか、圧縮して送ってください"
            }
            Self::Type => "リンクや特殊なファイルは送れません",
            Self::Source => {
                "読み取れないファイルがあります（移動や削除、権限がない、書き込み中、同じ名前）"
            }
            Self::Space => "保存先の空き容量が足りません",
            Self::Write => "受信したファイルを保存できませんでした",
            Self::Interrupted => "ファイル転送が中断されました。もう一度お試しください",
            Self::Busy => "今は転送できません。接続先のロックと、ほかの転送を確認してください",
        }
    }
}

pub fn folder(paths: &[PathBuf]) -> String {
    paths[0]
        .parent()
        .unwrap()
        .file_name()
        .unwrap()
        .to_string_lossy()
        .into_owned()
}

pub fn first_name(paths: &[PathBuf]) -> String {
    paths[0].file_name().unwrap().to_string_lossy().into_owned()
}

pub fn parse(mime: &str, bytes: &[u8]) -> Option<Vec<PathBuf>> {
    let mut lines = std::str::from_utf8(bytes).ok()?.lines();
    if mime == COPY && !matches!(lines.next(), Some("copy" | "cut")) {
        return None;
    }
    let mut paths = vec![];
    for line in lines.filter(|l| !l.is_empty() && !l.starts_with('#')) {
        if paths.len() > MAX_ENTRIES {
            break;
        }
        if !line.starts_with("file:///") || line.contains('\0') {
            return None;
        }
        let (path, host) = glib::filename_from_uri(line).ok()?;
        if host.is_some() || !path.is_absolute() {
            return None;
        }
        paths.push(path);
    }
    (!paths.is_empty()).then_some(paths)
}

// Generate both clipboard representations from receiver-local paths only.
// "cut" on the source always becomes "copy" across computers.
pub fn selection(paths: &[PathBuf], mime: &str) -> Vec<u8> {
    let uris: Vec<_> = paths
        .iter()
        .map(|p| glib::filename_to_uri(p, None).unwrap())
        .collect();
    if mime == COPY {
        format!("copy\n{}", uris.join("\n")).into_bytes()
    } else {
        format!("{}\r\n", uris.join("\r\n")).into_bytes()
    }
}

pub enum Job {
    Send {
        paths: Vec<PathBuf>,
        drop: bool,
        /// The peer takes folders and long lists.
        tree: bool,
    },
    /// `into` is a staging batch for the clipboard. Without it the files are
    /// kept in Downloads. `more` parts of the list are still to come.
    Receive {
        entries: Vec<Entry>,
        more: bool,
        into: Option<PathBuf>,
    },
}

pub enum Event {
    Wire(Op),
    Progress {
        written: u64,
        total: u64,
    },
    Received(Vec<PathBuf>),
    Sent {
        folder: String,
        selected: bool,
        saved: String,
        skipped: u64,
    },
    /// With the file at fault, when one was.
    Failed(Failure, Option<String>),
}

pub struct Transfer {
    pub id: u64,
    input: async_channel::Sender<Op>,
    task: glib::JoinHandle<()>,
}

impl Transfer {
    pub fn start(id: u64, job: Job, mut handle: impl FnMut(Event) + 'static) -> Self {
        // A sender stops at WINDOW blocks, and after each part of a long list.
        let (input, rx) = async_channel::bounded(WINDOW + 2);
        let (tx, output) = async_channel::bounded(WINDOW + 2);
        let worker = Worker { rx, tx };
        let _ = std::thread::Builder::new()
            .name("file-transfer".into())
            .spawn(move || {
                let result = match job {
                    Job::Send { paths, drop, tree } => worker.send(paths, drop, tree),
                    Job::Receive {
                        entries,
                        more,
                        into,
                    } => {
                        let staged = into.is_some();
                        let base = match into.as_deref().and_then(Path::parent) {
                            Some(base) => {
                                prune(base, STAGED);
                                base.into()
                            }
                            None => downloads(),
                        };
                        worker.receive(entries, more, &base, into).map(|paths| {
                            if staged && let Some(batch) = paths[0].parent() {
                                let _ = File::create(batch.join(MARK));
                            }
                            Event::Received(paths)
                        })
                    }
                };
                let event = result.unwrap_or_else(|e| {
                    let file = e.downcast_ref::<Culprit>().map(|c| c.0.clone());
                    Event::Failed(
                        e.downcast::<Failure>().unwrap_or(Failure::Interrupted),
                        file,
                    )
                });
                let _ = worker.tx.send_blocking(event);
            });
        let task = glib::spawn_future_local(async move {
            loop {
                let event = glib::future_with_timeout(IDLE, output.recv())
                    .await
                    .ok()
                    .and_then(Result::ok)
                    .unwrap_or(Event::Failed(Failure::Interrupted, None));
                let done = !matches!(event, Event::Progress { .. } | Event::Wire(_));
                handle(event);
                if done {
                    break;
                }
            }
        });
        Self { id, input, task }
    }

    pub fn push(&self, op: Op) -> bool {
        self.input.try_send(op).is_ok()
    }
}

impl Drop for Transfer {
    fn drop(&mut self) {
        self.task.abort();
        self.input.close();
    }
}

fn downloads() -> PathBuf {
    glib::user_special_dir(glib::UserDirectory::Downloads)
        .unwrap_or_else(|| glib::home_dir().join("Downloads"))
        .join("tonari")
}

pub fn staging() -> PathBuf {
    glib::user_cache_dir().join("tonari/clipboard")
}

fn batch_name(base: &Path, suffix: &str) -> Result<PathBuf> {
    let stamp = glib::DateTime::now_local()?.format("%Y%m%d-%H%M%S")?;
    Ok(base.join(format!("tonari-{stamp}-{suffix}")))
}

/// Where an incoming clipboard batch will appear once it is complete.
pub fn new_batch() -> Result<PathBuf> {
    let random = glib::uuid_string_random();
    batch_name(&staging(), &random[..6])
}

/// Remove abandoned batches, and finished ones nothing was saved into since,
/// once they are older than `age`.
fn prune(base: &Path, age: Duration) {
    let Ok(entries) = fs::read_dir(base) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let ours = name
            .to_str()
            .is_some_and(|n| n.starts_with("tonari-") || n.starts_with(".partial-"));
        if ours && expired(&entry.path(), age) {
            let _ = fs::remove_dir_all(entry.path());
        }
    }
}

fn expired(batch: &Path, age: Duration) -> bool {
    // Neither this nor read_dir's entries follow a symlink.
    let Some(meta) = batch.symlink_metadata().ok().filter(|m| m.is_dir()) else {
        return false;
    };
    let old = |t: SystemTime| t.elapsed().is_ok_and(|e| e > age);
    let Ok(done) = fs::metadata(batch.join(MARK)).and_then(|m| m.modified()) else {
        return meta.modified().is_ok_and(old);
    };
    // An editor saves in place or by renaming a new file over the old one.
    let untouched = |m: std::io::Result<fs::Metadata>| {
        m.and_then(|m| m.modified())
            .is_ok_and(|t| t <= done + Duration::from_secs(1))
    };
    old(done) && untouched(Ok(meta)) && untouched_below(batch, &untouched)
}

fn untouched_below(dir: &Path, untouched: &impl Fn(std::io::Result<fs::Metadata>) -> bool) -> bool {
    fs::read_dir(dir).is_ok_and(|all| {
        all.flatten().all(|e| {
            untouched(e.metadata())
                && (!e.file_type().is_ok_and(|t| t.is_dir())
                    || untouched_below(&e.path(), untouched))
        })
    })
}

/// What was selected, without reading any of it.
pub fn list(paths: &[PathBuf], cut: bool) -> Result<Op, Failure> {
    if paths.len() > MAX_ENTRIES {
        return Err(Failure::Count);
    }
    let mut name = None;
    let mut folder = false;
    let mut bytes = 0_u64;
    let mut items = 0;
    for path in paths {
        let meta = path.symlink_metadata().map_err(|_| Failure::Source)?;
        if meta.is_dir() {
            folder = true;
        } else if meta.is_file() {
            bytes = bytes.saturating_add(meta.len());
        } else {
            continue;
        }
        items += 1;
        name = name.or(Some(path.file_name().and_then(|n| n.to_str())));
    }
    // Nothing but links and special files.
    if items == 0 && !paths.is_empty() {
        return Err(Failure::Type);
    }
    Ok(Op::Listed {
        name: name.flatten().ok_or(Failure::Source)?.into(),
        items,
        folder,
        bytes,
        cut,
    })
}

pub fn validate(entries: &[Entry]) -> Result<u64> {
    ensure!((1..=MAX_ENTRIES).contains(&entries.len()), "file count");
    let mut total = 0_u64;
    // Names seen so far, and whether each is a folder.
    let mut seen = HashMap::new();
    for entry in entries {
        let name = entry.name.as_str();
        ensure!(
            name.len() <= 4000
                && name.split('/').count() <= MAX_DEPTH
                && name.split('/').all(|part| !part.is_empty()
                    && part.len() <= 255
                    && !matches!(part, "." | "..")
                    && !part.contains(char::is_control)),
            "file name"
        );
        if let Some((parent, _)) = name.rsplit_once('/') {
            ensure!(seen.get(parent) == Some(&true), "no such folder");
        }
        ensure!(seen.insert(name, entry.dir).is_none(), "same name twice");
        ensure!(!entry.dir || entry.size == 0, "folder size");
        total = total.checked_add(entry.size).context("batch size")?;
    }
    Ok(total)
}

/// One file or folder to send, as it was when the list was made.
struct Source {
    path: PathBuf,
    entry: Entry,
    identity: (u64, u64, Option<SystemTime>),
}

fn source(path: PathBuf, name: String, meta: &fs::Metadata) -> Source {
    let dir = meta.is_dir();
    Source {
        identity: (meta.dev(), meta.ino(), meta.modified().ok()),
        entry: Entry {
            name,
            size: if dir { 0 } else { meta.len() },
            mtime: meta
                .modified()
                .ok()
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .map_or(0, |d| d.as_secs()),
            dir,
        },
        path,
    }
}

/// The file that stopped a transfer, by the name it had in the selection.
#[derive(Debug)]
struct Culprit(String);

impl std::fmt::Display for Culprit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

/// What the selected paths hold. Links are never followed: those inside a
/// folder are left out and counted.
fn scan(paths: &[PathBuf], tree: bool) -> Result<(Vec<Source>, u64)> {
    if paths.is_empty() {
        return Err(anyhow::anyhow!("empty").context(Failure::Source));
    }
    let limit = if tree { MAX_ENTRIES } else { MAX_FILES };
    if paths.len() > limit {
        return Err(anyhow::anyhow!("count").context(Failure::Count));
    }
    let mut found = Vec::new();
    let mut skipped = 0;
    for path in paths {
        let name = path
            .file_name()
            .and_then(|n| n.to_str())
            .context(Failure::Source)?;
        let meta = path
            .symlink_metadata()
            .context(Failure::Source)
            .with_context(|| Culprit(name.into()))?;
        // Left out like a link inside a folder, rather than losing the rest.
        if tree && !meta.is_file() && !meta.is_dir() {
            skipped += 1;
            continue;
        }
        if !path.is_absolute() || !(meta.is_file() || tree && meta.is_dir()) {
            return Err(anyhow::anyhow!("regular file").context(Failure::Type));
        }
        let mut walk = vec![source(path.clone(), name.into(), &meta)];
        // Depth first, so a folder is listed before what it holds.
        while let Some(next) = walk.pop() {
            if next.entry.dir {
                let mut children = fs::read_dir(&next.path)
                    .and_then(|all| all.collect::<std::io::Result<Vec<_>>>())
                    .context(Failure::Source)
                    .with_context(|| Culprit(next.entry.name.clone()))?;
                children.sort_by_key(|c| std::cmp::Reverse(c.file_name()));
                for child in children {
                    let meta = child.path().symlink_metadata().context(Failure::Source)?;
                    if !meta.is_file() && !meta.is_dir() {
                        skipped += 1;
                        continue;
                    }
                    let part = child.file_name();
                    let part = part.to_str().context(Failure::Source)?;
                    let name = format!("{}/{part}", next.entry.name);
                    walk.push(source(child.path(), name, &meta));
                }
            }
            found.push(next);
            if found.len() + walk.len() > limit {
                return Err(anyhow::anyhow!("count").context(Failure::Count));
            }
        }
    }
    // Nothing but links and special files were selected.
    if found.is_empty() {
        return Err(anyhow::anyhow!("nothing to send").context(Failure::Type));
    }
    Ok((found, skipped))
}

/// Split a long list so that each message stays within the line limit.
fn parts(entries: Vec<Entry>) -> Result<Vec<Vec<Entry>>> {
    let mut all = vec![vec![]];
    let mut length = 0;
    for entry in entries {
        let n = serde_json::to_vec(&entry)?.len() + 1;
        if length + n > PART && length > 0 {
            all.push(vec![]);
            length = 0;
        }
        length += n;
        all.last_mut().unwrap().push(entry);
    }
    Ok(all)
}

/// The selected files and folders themselves, not what the folders hold.
fn top(entries: &[Entry]) -> impl Iterator<Item = &Entry> {
    entries.iter().filter(|e| !e.name.contains('/'))
}

struct Worker {
    rx: async_channel::Receiver<Op>,
    tx: async_channel::Sender<Event>,
}

impl Worker {
    fn output(&self, event: Event) -> Result<()> {
        self.tx.send_blocking(event).ok().context("cancelled")
    }

    fn next(&self) -> Result<Op> {
        ensure!(!self.rx.is_closed(), "cancelled");
        Ok(self.rx.recv_blocking()?)
    }

    fn send(&self, paths: Vec<PathBuf>, drop: bool, tree: bool) -> Result<Event> {
        let (sources, skipped) = scan(&paths, tree)?;
        let entries: Vec<_> = sources.iter().map(|s| s.entry.clone()).collect();
        let total = validate(&entries).context(Failure::Source)?;
        let parts = parts(entries)?;
        let count = parts.len();
        for (index, entries) in parts.into_iter().enumerate() {
            let more = index + 1 < count;
            self.output(Event::Wire(Op::Offer {
                entries,
                drop,
                more,
                skipped,
            }))?;
            if more {
                ensure!(matches!(self.next()?, Op::Ack(0)), "rejected");
            }
        }
        ensure!(matches!(self.next()?, Op::Ready), "rejected");
        let mut hash = Hasher::new(MessageDigest::sha256())?;
        let mut buf = vec![0; BLOCK];
        let mut offset = 0;
        let mut pending = VecDeque::new();
        let ack = || -> Result<u64> {
            let Op::Ack(n) = self.next()? else {
                anyhow::bail!("missing ack")
            };
            self.output(Event::Progress { written: n, total })?;
            Ok(n)
        };
        for source in sources.iter().filter(|s| !s.entry.dir) {
            let culprit = || Culprit(source.entry.name.clone());
            // Opened one at a time: a folder can hold more files than a
            // process may keep open.
            let mut file = OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
                .open(&source.path)
                .context(Failure::Source)
                .with_context(culprit)?;
            let meta = file
                .metadata()
                .context(Failure::Source)
                .with_context(culprit)?;
            if !meta.is_file()
                || (meta.dev(), meta.ino(), meta.modified().ok()) != source.identity
                || meta.len() != source.entry.size
            {
                return Err(anyhow::anyhow!("changed")
                    .context(Failure::Source)
                    .context(culprit()));
            }
            let mut left = meta.len();
            while left > 0 {
                if pending.len() == WINDOW {
                    ensure!(pending.pop_front() == Some(ack()?), "bad ack");
                }
                let count = left.min(BLOCK as u64) as usize;
                let bytes = &mut buf[..count];
                file.read_exact(bytes)
                    .context(Failure::Source)
                    .with_context(culprit)?;
                hash.update(bytes)?;
                self.output(Event::Wire(Op::Data {
                    offset,
                    bytes: glib::base64_encode(bytes).into(),
                }))?;
                offset += count as u64;
                left -= count as u64;
                pending.push_back(offset);
            }
            let now = file.metadata()?;
            if now.len() != meta.len() || now.modified()? != meta.modified()? {
                return Err(anyhow::anyhow!("changed")
                    .context(Failure::Source)
                    .context(culprit()));
            }
        }
        while let Some(next) = pending.pop_front() {
            ensure!(next == ack()?, "bad ack");
        }
        self.output(Event::Wire(Op::Finish(
            glib::base64_encode(&hash.finish()?).into(),
        )))?;
        let Op::Done {
            folder,
            selected,
            saved,
        } = self.next()?
        else {
            anyhow::bail!("no confirmation")
        };
        let batch = folder.strip_prefix("tonari-").is_some_and(|s| {
            s.len() == 22 && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
        });
        ensure!(
            if drop { folder == "tonari" } else { batch },
            "invalid receipt"
        );
        ensure!(
            saved.len() <= 255 && !saved.contains('/') && !saved.contains(char::is_control),
            "invalid receipt"
        );
        Ok(Event::Sent {
            folder,
            selected,
            saved,
            skipped,
        })
    }

    fn receive(
        &self,
        mut entries: Vec<Entry>,
        mut more: bool,
        base: &Path,
        into: Option<PathBuf>,
    ) -> Result<Vec<PathBuf>> {
        while more {
            self.output(Event::Wire(Op::Ack(0)))?;
            let Op::Offer {
                entries: part,
                more: next,
                ..
            } = self.next()?
            else {
                anyhow::bail!("missing list")
            };
            ensure!(entries.len() + part.len() <= MAX_ENTRIES, "file count");
            entries.extend(part);
            more = next;
        }
        let total = validate(&entries)?;
        let stage = Stage::new(base, total)?;
        let mut hash = Hasher::new(MessageDigest::sha256())?;
        self.output(Event::Wire(Op::Ready))?;
        let mut written = 0;
        for entry in &entries {
            let path = stage.0.join(&entry.name);
            if entry.dir {
                fs::create_dir(path).context(Failure::Write)?;
                continue;
            }
            let mut file = File::create_new(path).context(Failure::Write)?;
            let mut left = entry.size;
            while left > 0 {
                let Op::Data { offset, bytes } = self.next()? else {
                    anyhow::bail!("missing data")
                };
                ensure!(
                    offset == written && bytes.len() <= BLOCK * 4 / 3 && !bytes.contains('\0'),
                    "bad block"
                );
                let data = glib::base64_decode(&bytes);
                ensure!(
                    data.len() as u64 == left.min(BLOCK as u64)
                        && glib::base64_encode(&data).as_str() == bytes,
                    "bad data"
                );
                file.write_all(&data).context(Failure::Write)?;
                hash.update(&data)?;
                written += data.len() as u64;
                left -= data.len() as u64;
                self.output(Event::Wire(Op::Ack(written)))?;
                self.output(Event::Progress { written, total })?;
            }
            date(&file, entry.mtime);
        }
        let Op::Finish(digest) = self.next()? else {
            anyhow::bail!("missing digest")
        };
        ensure!(
            digest == glib::base64_encode(&hash.finish()?).as_str(),
            "bad digest"
        );
        // Folders last, deepest first: writing into one changes its date.
        for entry in entries.iter().rev().filter(|e| e.dir) {
            if let Ok(folder) = File::open(stage.0.join(&entry.name)) {
                date(&folder, entry.mtime);
            }
        }
        rustix::fs::syncfs(File::open(&stage.0).context(Failure::Write)?)
            .context(Failure::Write)?;
        ensure!(!self.rx.is_closed(), "cancelled");
        match into {
            Some(batch) => stage.publish(&entries, &batch),
            None => stage.settle(&entries, base),
        }
        .context(Failure::Write)
    }
}

/// A copy keeps its date, but a failure here loses no data.
fn date(file: &File, mtime: u64) {
    if mtime > 0
        && let Some(time) = UNIX_EPOCH.checked_add(Duration::from_secs(mtime))
    {
        let _ = file.set_modified(time);
    }
}

// Private staging directory on the same filesystem. Publish the whole batch
// with one no-replace rename, including empty files, only after verification.
struct Stage(PathBuf);
impl Stage {
    fn new(base: &Path, total: u64) -> Result<Self> {
        fs::create_dir_all(base).context(Failure::Write)?;
        ensure!(base.symlink_metadata()?.is_dir(), "unsafe directory");
        let stat = rustix::fs::statvfs(base).context(Failure::Write)?;
        if total.saturating_add(64 * 1024 * 1024) > stat.f_bavail.saturating_mul(stat.f_frsize) {
            return Err(anyhow::anyhow!("disk full").context(Failure::Space));
        }
        Ok(Self(
            glib::mkdtemp(base.join(".partial-XXXXXX")).context(Failure::Write)?,
        ))
    }

    fn publish(mut self, entries: &[Entry], target: &Path) -> Result<Vec<PathBuf>> {
        use rustix::fs::{CWD, RenameFlags, renameat_with};
        renameat_with(CWD, &self.0, CWD, target, RenameFlags::NOREPLACE)?;
        self.0.clear();
        Ok(top(entries).map(|entry| target.join(&entry.name)).collect())
    }

    /// Move each one straight into `base`, numbering names already taken.
    fn settle(self, entries: &[Entry], base: &Path) -> Result<Vec<PathBuf>> {
        use rustix::fs::{CWD, RenameFlags, renameat_with};
        use rustix::io::Errno;
        let place = |entry: &Entry| -> Result<PathBuf> {
            let from = self.0.join(&entry.name);
            for n in 1..10_000 {
                let to = base.join(numbered(&entry.name, n, entry.dir));
                match renameat_with(CWD, &from, CWD, &to, RenameFlags::NOREPLACE) {
                    Ok(()) => return Ok(to),
                    Err(Errno::EXIST) => (),
                    Err(e) => return Err(e.into()),
                }
            }
            anyhow::bail!("too many files of one name")
        };
        top(entries).map(place).collect()
    }
}

/// "report.pdf" becomes "report (2).pdf", a folder "v1.2" becomes "v1.2 (2)".
fn numbered(name: &str, n: u32, folder: bool) -> String {
    if n == 1 {
        return name.into();
    }
    let dot = name
        .rfind('.')
        .filter(|i| *i > 0 && !folder)
        .unwrap_or(name.len());
    let (stem, ext) = name.split_at(dot);
    let tag = format!(" ({n})");
    let mut end = stem
        .len()
        .min(255_usize.saturating_sub(tag.len() + ext.len()));
    while !stem.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}{tag}{ext}", &stem[..end])
}
impl Drop for Stage {
    fn drop(&mut self) {
        if !self.0.as_os_str().is_empty() {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
}

impl std::fmt::Display for Failure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.message())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::proto::{self, Msg};

    fn entry(name: &str, size: u64) -> Entry {
        Entry {
            name: name.into(),
            size,
            mtime: 1_700_000_000,
            dir: false,
        }
    }

    fn folder_entry(name: &str) -> Entry {
        Entry {
            dir: true,
            ..entry(name, 0)
        }
    }

    #[test]
    fn staged_batches_expire_without_touching_other_files() {
        let dir = temp();
        for name in ["tonari-a", ".partial-b", "keep"] {
            fs::create_dir(dir.0.join(name)).unwrap();
        }
        File::create(dir.0.join("tonari-file")).unwrap();
        prune(&dir.0, Duration::from_secs(3600));
        assert_eq!(fs::read_dir(&dir.0).unwrap().count(), 4);
        std::thread::sleep(Duration::from_millis(20));
        prune(&dir.0, Duration::ZERO);
        let mut left: Vec<_> = fs::read_dir(&dir.0)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        left.sort();
        assert_eq!(left, ["keep", "tonari-file"]);
        // A file saved after the batch arrived keeps the whole batch.
        let edited = dir.0.join("tonari-edited");
        fs::create_dir(&edited).unwrap();
        fs::write(edited.join("report"), b"received").unwrap();
        File::create(edited.join(MARK)).unwrap();
        assert!(expired(&edited, Duration::ZERO));
        File::options()
            .write(true)
            .open(edited.join("report"))
            .unwrap()
            .set_modified(SystemTime::now() + Duration::from_secs(5))
            .unwrap();
        assert!(!expired(&edited, Duration::ZERO));
    }

    fn temp() -> Stage {
        Stage(glib::mkdtemp(std::env::temp_dir().join("tonari-files-XXXXXX")).unwrap())
    }

    #[test]
    fn local_lists_and_copy_semantics() {
        let paths = vec![PathBuf::from("/tmp/空 白#1"), PathBuf::from("/tmp/%")];
        for mime in [COPY, URIS] {
            assert_eq!(parse(mime, &selection(&paths, mime)), Some(paths.clone()));
        }
        let cut = parse(COPY, b"cut\nfile:///tmp/x").unwrap();
        assert_eq!(selection(&cut, COPY), b"copy\nfile:///tmp/x");
        for input in [
            "",
            "https://invalid/",
            "file://other/x",
            "file:///x\0",
            "file:///a\nfile://other/b",
        ] {
            assert!(parse(URIS, input.as_bytes()).is_none());
        }
        assert_eq!(
            parse(URIS, "file:///x\n".repeat(MAX_ENTRIES + 500).as_bytes())
                .unwrap()
                .len(),
            MAX_ENTRIES + 1
        );
    }

    #[test]
    fn manifest_bounds_and_wire_size() {
        for name in [
            "",
            ".",
            "..",
            "../x",
            "/file",
            "dir/a",
            "a\nb",
            "a\0b",
            &"a".repeat(256),
        ] {
            assert!(validate(&[entry(name, 1)]).is_err());
        }
        assert!(validate(&[]).is_err());
        assert!(validate(&[entry("a", 0), entry("a", 1)]).is_err());
        assert!(validate(&[entry("a", u64::MAX), entry("b", 1)]).is_err());
        // What a folder holds comes after it, and only a folder holds anything.
        assert!(validate(&[folder_entry("a"), entry("a/b", 1)]).is_ok());
        assert!(validate(&[entry("a/b", 1), folder_entry("a")]).is_err());
        assert!(validate(&[entry("a", 0), entry("a/b", 1)]).is_err());
        for name in ["a/..", "a//b", "a/./b", "a/"] {
            assert!(validate(&[folder_entry("a"), entry(name, 1)]).is_err());
        }
        assert!(validate(&[folder_entry(&"a/".repeat(MAX_DEPTH))]).is_err());
        let mut entries: Vec<_> = (0..MAX_ENTRIES)
            .map(|i| entry(&i.to_string(), 1 << 32))
            .collect();
        assert_eq!(validate(&entries).unwrap(), (MAX_ENTRIES as u64) << 32);
        // A long list is split into messages that fit a line.
        let split = parts(entries.clone()).unwrap();
        assert!(split.len() > 1);
        assert_eq!(split.iter().map(Vec::len).sum::<usize>(), MAX_ENTRIES);
        for part in split {
            let msg = Msg::Files {
                id: u64::MAX,
                op: Op::Offer {
                    entries: part,
                    drop: false,
                    more: true,
                    skipped: u64::MAX,
                },
            };
            assert!(proto::encode(&msg).len() < proto::MAX_LINE);
        }
        entries.push(entry("extra", 0));
        assert!(validate(&entries).is_err());
        let msg = Msg::Files {
            id: u64::MAX,
            op: Op::Data {
                offset: u64::MAX,
                bytes: glib::base64_encode(&vec![0; BLOCK]).into(),
            },
        };
        let wire = proto::encode(&msg);
        assert!(wire.len() < proto::MAX_LINE);
        assert!(format!("{msg:?}").len() < 100);
        assert_eq!(proto::LineReader::default().feed(&wire).unwrap(), [msg]);
    }

    fn receive(base: &Path, ops: Vec<Op>) -> Result<Vec<PathBuf>> {
        let (input, rx) = async_channel::unbounded();
        let (tx, _events) = async_channel::unbounded();
        for op in ops {
            input.try_send(op).unwrap();
        }
        let entries = vec![entry("empty", 0), entry("x", 3)];
        let batch = base.join(format!("tonari-{}", glib::uuid_string_random()));
        Worker { rx, tx }.receive(entries, false, base, Some(batch))
    }

    #[test]
    fn drops_keep_their_names_and_number_the_taken_ones() {
        let dir = temp();
        let drop = |entries: &[Entry]| {
            let stage = Stage::new(&dir.0, 0).unwrap();
            for entry in entries {
                if entry.dir {
                    fs::create_dir(stage.0.join(&entry.name)).unwrap();
                } else {
                    File::create_new(stage.0.join(&entry.name)).unwrap();
                }
            }
            stage.settle(entries, &dir.0).unwrap()
        };
        let entries = [entry("見積 書.tar.gz", 0), entry(".env", 0)];
        assert_eq!(folder(&drop(&entries)), folder(&[dir.0.join("x")]));
        let again = drop(&entries);
        assert_eq!(again[0], dir.0.join("見積 書.tar (2).gz"));
        assert_eq!(again[1], dir.0.join(".env (2)"));
        // No staging directory is left behind.
        assert_eq!(fs::read_dir(&dir.0).unwrap().count(), 4);
        // A folder keeps its dots, and its contents move with it.
        let folders = [folder_entry("v1.2"), entry("v1.2/a.txt", 0)];
        assert_eq!(drop(&folders), [dir.0.join("v1.2")]);
        assert_eq!(drop(&folders), [dir.0.join("v1.2 (2)")]);
        assert!(dir.0.join("v1.2 (2)/a.txt").is_file());
        let long = "あ".repeat(85);
        assert!(
            numbered(&long, 2, false).len() <= 255 && numbered(&long, 2, false).ends_with(" (2)")
        );
    }

    /// Run a sender and a receiver against each other.
    fn exchange(paths: Vec<PathBuf>, base: &Path) -> Result<(Vec<PathBuf>, u64, usize)> {
        let (to_sender, sender_rx) = async_channel::unbounded();
        let (to_receiver, receiver_rx) = async_channel::unbounded();
        let (sender_tx, from_sender) = async_channel::unbounded();
        let (receiver_tx, from_receiver) = async_channel::unbounded();
        let worker = Worker {
            rx: sender_rx,
            tx: sender_tx,
        };
        let sender = std::thread::spawn(move || worker.send(paths, true, true));
        let Ok(Event::Wire(Op::Offer {
            entries,
            more,
            skipped,
            ..
        })) = from_sender.recv_blocking()
        else {
            return Err(sender.join().unwrap().err().unwrap());
        };
        let base = base.to_path_buf();
        let worker = Worker {
            rx: receiver_rx,
            tx: receiver_tx,
        };
        let receiver = std::thread::spawn(move || worker.receive(entries, more, &base, None));
        let mut lists = 1;
        while !receiver.is_finished() || !from_receiver.is_empty() || !from_sender.is_empty() {
            while let Ok(event) = from_receiver.try_recv() {
                if let Event::Wire(op) = event {
                    to_sender.send_blocking(op).unwrap();
                }
            }
            while let Ok(event) = from_sender.try_recv() {
                if let Event::Wire(op) = event {
                    lists += usize::from(matches!(op, Op::Offer { .. }));
                    to_receiver.send_blocking(op).unwrap();
                }
            }
            std::thread::yield_now();
        }
        let received = receiver.join().unwrap()?;
        to_sender
            .send_blocking(Op::Done {
                folder: "tonari".into(),
                selected: false,
                saved: String::new(),
            })
            .unwrap();
        sender.join().unwrap()?;
        Ok((received, skipped, lists))
    }

    #[test]
    fn folders_arrive_whole_and_links_stay_behind() {
        let dir = temp();
        let from = dir.0.join("from");
        let photos = from.join("写真");
        fs::create_dir_all(photos.join("2026/空")).unwrap();
        fs::write(photos.join("2026/a.txt"), b"abc").unwrap();
        fs::write(photos.join("メモ"), vec![7; BLOCK + 5]).unwrap();
        fs::write(from.join("外"), b"secret").unwrap();
        std::os::unix::fs::symlink(from.join("外"), photos.join("link")).unwrap();
        std::os::unix::fs::symlink(&from, photos.join("2026/loop")).unwrap();
        let old = UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        File::open(photos.join("2026"))
            .unwrap()
            .set_modified(old)
            .unwrap();
        // Enough long names to need more than one list message.
        let many = from.join("many");
        fs::create_dir(&many).unwrap();
        for i in 0..700 {
            File::create(many.join(format!("{i:0>120}"))).unwrap();
        }
        let base = dir.0.join("to");
        let (received, skipped, lists) =
            exchange(vec![photos.clone(), many.clone()], &base).unwrap();
        assert_eq!(received, [base.join("写真"), base.join("many")]);
        assert_eq!(skipped, 2);
        assert!(lists > 1);
        assert_eq!(fs::read(base.join("写真/2026/a.txt")).unwrap(), b"abc");
        assert_eq!(fs::read(base.join("写真/メモ")).unwrap().len(), BLOCK + 5);
        assert!(base.join("写真/2026/空").is_dir());
        assert!(!base.join("写真/link").exists() && !base.join("写真/2026/loop").exists());
        assert_eq!(
            base.join("写真/2026")
                .metadata()
                .unwrap()
                .modified()
                .unwrap(),
            old
        );
        assert_eq!(fs::read_dir(base.join("many")).unwrap().count(), 700);
        // A selected link is left out, alone it is refused, and older peers
        // take no folders.
        assert!(scan(&[photos.join("link")], true).is_err());
        let (found, skipped) = scan(&[photos.join("link"), photos.join("メモ")], true).unwrap();
        assert_eq!((found.len(), skipped), (1, 1));
        let Ok(Op::Listed { name, items, .. }) =
            list(&[photos.join("link"), photos.join("メモ")], false)
        else {
            panic!("not listed")
        };
        assert_eq!((name.as_str(), items), ("メモ", 1));
        assert!(scan(&[photos], false).is_err());
    }

    #[test]
    fn a_failure_names_the_file_at_fault() {
        use std::os::unix::fs::PermissionsExt;
        let base = std::env::temp_dir().join(format!("tonari-culprit-{}", std::process::id()));
        let locked = base.join("写真/鍵つき");
        fs::create_dir_all(&locked).unwrap();
        let mode = |mode| fs::set_permissions(&locked, fs::Permissions::from_mode(mode)).unwrap();
        mode(0o000);
        // Root reads it anyway, and then there is nothing to name.
        if fs::read_dir(&locked).is_err() {
            let error = scan(&[base.join("写真")], true).err().unwrap();
            let culprit = error.downcast_ref::<Culprit>().map(|c| c.0.as_str());
            assert_eq!(culprit, Some("写真/鍵つき"));
            assert!(matches!(error.downcast::<Failure>(), Ok(Failure::Source)));
        }
        mode(0o700);
        fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn randomized_abort_reorder_corrupt_retry() {
        let dir = temp();
        let base = &dir.0;
        let data = Op::Data {
            offset: 0,
            bytes: "YWJj".into(),
        };
        let digest = openssl::hash::hash(MessageDigest::sha256(), b"abc").unwrap();
        let finish = Op::Finish(glib::base64_encode(&digest).into());
        let mut seed = 0x70_6e_61_72_69_u64;
        let mut successes = 0;
        for i in 0..150 {
            let mut ops = vec![];
            for _ in 0..i % 7 {
                seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
                ops.push(match (seed >> 32) % 6 {
                    0 => data.clone(),
                    1 => finish.clone(),
                    2 => Op::Data {
                        offset: 1,
                        bytes: "YWJj".into(),
                    },
                    3 => Op::Data {
                        offset: 0,
                        bytes: "YWFh".into(),
                    },
                    4 => Op::Data {
                        offset: 0,
                        bytes: "YW\0j".into(),
                    },
                    _ => Op::Cancel,
                });
            }
            ops.push(Op::Cancel);
            let valid = ops.starts_with(&[data.clone(), finish.clone()]);
            let result = receive(base, ops);
            assert_eq!(result.is_ok(), valid, "iteration {i}");
            if valid {
                successes += 1;
            }
            assert_eq!(fs::read_dir(base).unwrap().count(), successes);
        }
        for _ in 0..2 {
            let paths = receive(base, vec![data.clone(), finish.clone()]).unwrap();
            successes += 1;
            assert_eq!(fs::read(&paths[0]).unwrap(), b"");
            assert_eq!(fs::read(&paths[1]).unwrap(), b"abc");
            assert_eq!(
                paths[1].metadata().unwrap().modified().unwrap(),
                UNIX_EPOCH + Duration::from_secs(1_700_000_000)
            );
        }
        assert_eq!(fs::read_dir(base).unwrap().count(), successes);
    }

    #[test]
    fn reject_unavailable_space_and_symlink() {
        let dir = temp();
        assert!(Stage::new(&dir.0, u64::MAX).is_err());
        let link = dir.0.join("link");
        std::os::unix::fs::symlink(&dir.0, &link).unwrap();
        assert!(Stage::new(&link, 0).is_err());
        let (_input, rx) = async_channel::unbounded();
        let (tx, _events) = async_channel::unbounded();
        assert!(Worker { rx, tx }.send(vec![link], true, true).is_err());
    }

    #[test]
    fn cancel_at_a_full_window() {
        // No acknowledgments: the sender must stall after exactly WINDOW
        // messages, even if the TCP socket accepted every byte.
        let dir = temp();
        let path = dir.0.join("large");
        File::create(&path)
            .unwrap()
            .set_len((BLOCK * WINDOW + 1) as u64)
            .unwrap();
        let (input, rx) = async_channel::bounded(WINDOW);
        let (tx, events) = async_channel::unbounded();
        let send = std::thread::spawn(move || Worker { rx, tx }.send(vec![path], true, false));
        assert!(matches!(
            events.recv_blocking(),
            Ok(Event::Wire(Op::Offer { .. }))
        ));
        input.send_blocking(Op::Ready).unwrap();
        for i in 0..WINDOW {
            assert!(
                matches!(events.recv_blocking(),Ok(Event::Wire(Op::Data {offset,..})) if offset == (i*BLOCK) as u64)
            );
        }
        input.close();
        assert!(send.join().unwrap().is_err());
        assert!(events.is_empty());
    }
}
