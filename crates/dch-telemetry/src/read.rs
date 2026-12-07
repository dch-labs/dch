//! Reading the telemetry back: which sessions a root holds, and one
//! session's records, file by file.
//!
//! The reader is the mirror of [`crate::sink::file`]: the same layout —
//! `<root>/<session id>/events.jsonl` beside its rotated parts
//! `events.NNNN.jsonl`, and `pending/<instance>/` for a session no run has
//! named yet — read in the order the sink wrote it. It never trusts a line
//! whole: a kind the catalog does not know is counted and skipped; a torn
//! line is counted rather than raised — the last line of the last file while
//! the writer has not finished it, and a line another process completed with
//! its newline wherever it sits, the trace a crash mid-write leaves on a
//! session the next run resumes; and a JSON line that is not a record is an
//! error naming its file and line.

use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use serde_json::Value;

use crate::record::{Kind, Record};
use crate::sink::file::{EVENTS_FILE, FileLock, PENDING_DIR};

/// One recorded session under a root.
///
/// What [`sessions`] lists: the directory, its size and the time of its
/// newest write. The id is the directory's name, as the sink spells it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionEntry {
    /// The session's id — the name of its directory.
    ///
    /// The sink's `rekey` names the directory after the session a run adopted.
    pub id: uuid::Uuid,

    /// The directory its files live in.
    ///
    /// `<root>/<id>`: the spelling the retention keeps and the reader reads.
    pub dir: PathBuf,

    /// The bytes of its events files, the parts and the live one together.
    ///
    /// The sum over `events.jsonl` and every rotated part beside it.
    pub bytes: u64,

    /// The newest write among its files: what "newest first" sorts by.
    ///
    /// The listing orders on it, newest first; a tie falls back to the id.
    pub modified: SystemTime,
}

/// A session staged under `pending/`, which no run has named yet.
///
/// What [`read_pending`] returns, one per staging directory: the name the
/// operator refers to it by until a `run.start` adopts it, and what it holds.
#[derive(Debug, Clone, PartialEq)]
pub struct PendingEntry {
    /// The staging directory's name, `<instance>` or `<instance>.<n>`.
    ///
    /// The configure step's `<pid>-<started-ms>`, with the suffix a session switch adds.
    pub name: String,

    /// The staging directory.
    ///
    /// `<root>/pending/<name>`, removed once a run adopts the file.
    pub dir: PathBuf,

    /// The time of the file's newest write.
    ///
    /// What the retention judges a staging directory stale by.
    pub modified: SystemTime,

    /// The staged records, read as any session's are, or why they cannot be.
    ///
    /// The same parser and the same torn-line rule as an adopted session's.
    /// A file the reader refuses is kept as its error, so a listing says
    /// that one entry unreadable and goes on with the rest, as it does for
    /// an adopted session's.
    pub outcome: Result<ReadOutcome, ReadError>,
}

/// Where the live file's reading stopped, for a tail to start from.
///
/// The page's own view, taken from the very read that made the page: the
/// live file's path, its first line and the bytes of it the page judged —
/// through its last newline. A tail that starts here reads only what was
/// appended after the page, and a rotation landing between the page and the
/// tail's first tick is still found: the old live file keeps its first line
/// as a part.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PageTail {
    /// The last file the page read.
    ///
    /// `events.jsonl`, in the session's directory, when there is one; the
    /// last rotated part when the page found none — a session between a
    /// rotation and the writer's next line. The cursor is taken from the
    /// page's own read either way, so a live file a resumed writer creates
    /// after the page is read from its start, not from wherever it has got.
    pub path: PathBuf,

    /// Its first line, the marker a rotation changes.
    ///
    /// Without the newline, as text.
    pub head: String,

    /// The bytes of it the page judged: through its last newline.
    ///
    /// Where a tail resumes: only what was appended after is new.
    pub offset: usize,
}

/// One session's records, read whole.
///
/// The records come back in file order — the parts ascending, then the live
/// file, line by line — and nothing is sorted: a gap in `seq` is the
/// renderer's to mark, and a resumed file's two processes are told apart by
/// their `session.open` records, not by ordering.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ReadOutcome {
    /// The records that parsed, in file order.
    ///
    /// The lines that parsed, in the order the files were written.
    pub records: Vec<Record>,

    /// How many torn lines were counted rather than raised.
    ///
    /// The last line of the last file while the writer has not finished it
    /// — a process killed mid-write leaves exactly that — and every complete
    /// line that is not JSON at all, wherever it sits: the trace a crash left
    /// on a session the next run resumed. Each is counted, and every record
    /// around them is present.
    pub torn_lines: usize,

    /// How many lines carried a kind the catalog does not know.
    ///
    /// A newer writer's kinds, skipped one by one; the file is still read.
    pub unknown_kinds: usize,

    /// Where the last file's reading stopped, for a tail to start from.
    ///
    /// The last file the read judged: the live file when the session has
    /// one, the last rotated part otherwise, as [`PageTail::path`] says.
    /// `Some` on every read that stands, since the last file's whole lines
    /// are the tail whatever file it is.
    pub tail: Option<PageTail>,
}

/// Why a session could not be read.
///
/// The reader's only failure modes: a file the operating system would not
/// hand over, and a line that is not a record. A torn line is not a failure
/// — it is counted.
#[derive(Debug, thiserror::Error, Clone, PartialEq)]
pub enum ReadError {
    /// A file could not be read, named with the system's reason.
    ///
    /// The path and the system's reason, as one message.
    #[error("{0}")]
    Io(String),

    /// A line that is neither a record, an unknown kind nor a torn line.
    ///
    /// A complete line of JSON that is not a record: not an object, or one
    /// that will not deserialize as the envelope. A complete line that is
    /// not JSON at all — a cut inside a character that a resume finished
    /// included — is counted torn, not raised.
    #[error("{}: {line}: {reason}", path.display())]
    BadLine {
        /// The file the line is in.
        ///
        /// The events file, as the reader found it.
        path: PathBuf,

        /// The line's number, from one, counting every line of the file.
        ///
        /// Physical lines, the blank ones included.
        line: usize,

        /// Why it is not a record.
        ///
        /// One of four spellings: `no kind`, `not a JSON object`, `not a
        /// record` (one that will not deserialize), or `an incomplete line
        /// before the file's end`. A complete line that is not UTF-8 is no
        /// longer among them: it is not JSON, and counted torn.
        /// A complete line that does not parse as JSON at all is none of
        /// these — it is counted torn.
        reason: String,
    },
}

/// What one file's text holds.
///
/// [`parse_part`]'s answer: the records that parsed, the count of the kinds
/// the catalog does not know, the count of the complete lines that are not
/// JSON at all, and the text after the last newline — a line the writer may
/// not have finished — handed back unjudged for the caller to judge by its
/// place.
#[derive(Debug, Default, PartialEq)]
pub struct Parsed {
    /// The records that parsed, in file order.
    ///
    /// The lines that parsed, in the order the files were written.
    pub records: Vec<Record>,

    /// How many lines carried a kind the catalog does not know.
    ///
    /// A newer writer's kinds, skipped one by one; the file is still read.
    pub unknown_kinds: usize,

    /// How many complete lines were not JSON at all.
    ///
    /// A line another process completed with its newline — the trace of a
    /// crash mid-write on a session the next run resumes — counted wherever
    /// it sits, so the file is still read; the count rides to the header.
    pub torn_lines: usize,

    /// The text after the file's last newline, when it is not blank.
    ///
    /// `None` when the file ends on a newline, or when the text after the
    /// last one is blank; a torn line otherwise.
    pub trailing: Option<String>,
}

/// The recorded sessions under `root`, newest first.
///
/// Every UUID-named directory under `root` that holds an events file or a
/// part, with the bytes of those files and the time of the newest write
/// among them; `pending/` is not a session and is skipped, as is any
/// directory with another name. A root that does not exist is an empty
/// list: nothing has recorded yet.
///
/// # Errors
///
/// [`ReadError::Io`] when the root cannot be listed or an entry's metadata
/// cannot be read.
pub fn sessions(root: &Path) -> Result<Vec<SessionEntry>, ReadError> {
    let mut entries = Vec::new();
    for dir in subdirectories(root)? {
        let Some(name) = dir.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        let Ok(id) = name.parse::<uuid::Uuid>() else {
            continue;
        };
        if id.to_string() != name {
            continue;
        }
        let files = events_files(&dir)?;
        if files.is_empty() {
            continue;
        }
        let mut bytes = 0_u64;
        let mut modified = None;
        for path in files {
            let meta = match std::fs::metadata(&path) {
                Ok(meta) => meta,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                Err(error) => {
                    return Err(ReadError::Io(format!("{}: {error}", path.display())));
                }
            };
            bytes = bytes.saturating_add(meta.len());
            let written = meta
                .modified()
                .map_err(|error| ReadError::Io(format!("{}: {error}", path.display())))?;
            modified = Some(match modified {
                Some(seen) if seen >= written => seen,
                _ => written,
            });
        }
        let Some(modified) = modified else {
            continue;
        };
        entries.push(SessionEntry {
            id,
            dir,
            bytes,
            modified,
        });
    }
    entries.sort_by(|a, b| b.modified.cmp(&a.modified).then_with(|| a.id.cmp(&b.id)));
    Ok(entries)
}

/// One session's records: the parts ascending, then the live file.
///
/// Every line of every file in turn, through [`parse_part`]; the text after
/// the last file's last newline is a torn line, counted, while the same text
/// in any other file is a [`ReadError::BadLine`], since only the last file is
/// still being written. A directory whose live file is missing but whose
/// parts exist reads as its parts — what a live file removed by hand, or
/// not yet recreated after its removal, leaves.
///
/// The writer's rotation lock is held over the snapshot alone — the live
/// file's bytes, a handle on every published part, the listing taken again,
/// the live file's identity — and released before a line is parsed or a
/// part is read: a page can cover hundreds of `MiB` of parts, and the
/// recorder, which takes the same lock to write, must wait out neither a
/// read's parsing nor its parts' reads, or its queue fills behind a
/// `show`. The live file is copied whole under the lock, since a rotation
/// truncates it in place; a published part nothing rewrites, so its handle
/// reads it true once the lock is gone, one part at a time, and no page is
/// ever held twice over — raw beside parsed.
///
/// # Errors
///
/// [`ReadError::Io`] when the directory cannot be listed, holds no events
/// file, a file cannot be opened or read, or a writer keeps rotating the
/// live file under the read past the retry budget; [`ReadError::BadLine`]
/// for a JSON line that is not a record or an incomplete line anywhere but
/// the last file's end. A complete line that is not JSON at all is counted
/// torn, wherever it sits.
pub fn read_session(dir: &Path) -> Result<ReadOutcome, ReadError> {
    read_session_with(dir, &mut || {})
}

/// [`read_session`] with `on_parse` run once as the parsing starts.
///
/// The rotation lock is released before the hook runs. A pin's entrance,
/// handed to the one read it means to park: no hook
/// stands process-wide for a parallel reader to take.
///
/// # Errors
///
/// As [`read_session`].
fn read_session_with(dir: &Path, on_parse: &mut dyn FnMut()) -> Result<ReadOutcome, ReadError> {
    let mut files = events_files(dir)?;
    if files.is_empty() {
        return Err(ReadError::Io(format!("{}: no events file", dir.display())));
    }
    let mut outcome;
    let mut retried = false;
    let mut rotations = 0_u8;
    'files: loop {
        let mut rotation = lock_live(dir);
        let held = rotation
            .as_ref()
            .and_then(|(live, _lock)| live.metadata().ok())
            .as_ref()
            .map(FileId::of);
        let last = files.len().saturating_sub(1);
        let mut snapshot: Vec<Snapshot> = Vec::with_capacity(files.len());
        let mut locked_live = rotation.as_mut().map(|(live, _lock)| live);
        for (index, path) in files.iter().enumerate() {
            #[cfg(test)]
            if is_live(path)
                && let Some(mut hook) = ON_LIVE_READ.with_borrow_mut(Option::take)
            {
                hook(path);
            }
            #[cfg(test)]
            if is_live(path)
                && let Some(mut hook) = ON_EACH_LIVE_READ.with_borrow_mut(Option::take)
            {
                hook(path);
                ON_EACH_LIVE_READ.with_borrow_mut(|slot| *slot = Some(hook));
            }
            let opened = if index < last {
                std::fs::File::open(path).map(|file| {
                    let len = file.metadata().map_or(0, |meta| meta.len());
                    Snapshot::Part(file, len)
                })
            } else {
                match locked_live.as_mut() {
                    Some(live) => {
                        let mut bytes = Vec::new();
                        live.read_to_end(&mut bytes).map(|_| Snapshot::Live(bytes))
                    }
                    None => std::fs::read(path).map(Snapshot::Live),
                }
            };
            let opened = match opened {
                Ok(opened) => opened,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound && !retried => {
                    retried = true;
                    files = events_files(dir)?;
                    if files.is_empty() {
                        return Err(ReadError::Io(format!("{}: no events file", dir.display())));
                    }
                    continue 'files;
                }
                Err(error) => {
                    return Err(ReadError::Io(format!("{}: {error}", path.display())));
                }
            };
            snapshot.push(opened);
        }
        let live_before = files.get(last).and_then(|path| identity(path).ok());
        let listed_again = events_files(dir)?;
        let stands = listed_again == files
            && files.get(last).and_then(|path| identity(path).ok()) == live_before
            && held.is_none_or(|held| Some(held) == live_before);
        drop(rotation);
        if !stands {
            if rotations < ROTATION_RETRIES {
                rotations = rotations.saturating_add(1);
                files = listed_again;
                if files.is_empty() {
                    return Err(ReadError::Io(format!("{}: no events file", dir.display())));
                }
                continue 'files;
            }
            return Err(ReadError::Io(format!(
                "{}: the live file kept rotating under the read",
                dir.display()
            )));
        }
        outcome = ReadOutcome::default();
        let mut page_tail = None;
        on_parse();
        for (index, (path, source)) in files.iter().zip(&mut snapshot).enumerate() {
            let bytes = match source {
                Snapshot::Part(file, len) => {
                    let mut bytes = Vec::new();
                    if let Ok(capacity) = usize::try_from(*len) {
                        bytes.reserve(capacity.min(MAX_PART_HINT));
                    }
                    file.read_to_end(&mut bytes)
                        .map_err(|error| ReadError::Io(format!("{}: {error}", path.display())))?;
                    bytes
                }
                Snapshot::Live(bytes) => std::mem::take(bytes),
            };
            let (complete, rest) = split_last_newline(&bytes);
            let newlines = complete.split_inclusive(|&byte| byte == b'\n').count();
            let mut parsed = parse_bytes(path, complete)?;
            let rest = String::from_utf8_lossy(rest);
            if !rest.trim().is_empty() {
                parsed.trailing = Some(rest.into_owned());
            }
            if let Some(trailing) = parsed.trailing.take() {
                if index == last {
                    outcome.torn_lines = outcome.torn_lines.saturating_add(1);
                } else {
                    return Err(ReadError::BadLine {
                        path: path.clone(),
                        line: newlines.saturating_add(1),
                        reason: format!("an incomplete line before the file's end: {trailing:?}"),
                    });
                }
            }
            outcome.records.append(&mut parsed.records);
            outcome.unknown_kinds = outcome.unknown_kinds.saturating_add(parsed.unknown_kinds);
            outcome.torn_lines = outcome.torn_lines.saturating_add(parsed.torn_lines);
            if index == last {
                page_tail = Some(PageTail {
                    path: path.clone(),
                    head: first_line(&bytes),
                    offset: complete.len(),
                });
            }
        }
        outcome.tail = page_tail;
        break;
    }
    Ok(outcome)
}

/// What the snapshot holds for one file of the session.
///
/// A part by handle, the one nothing rewrites; the live file by its bytes,
/// the one a rotation truncates in place.
enum Snapshot {
    /// A published part, by handle and length.
    ///
    /// Opened under the lock and read after it, one at a time.
    Part(std::fs::File, u64),

    /// The live file's bytes.
    ///
    /// Copied under the lock, since a rotation truncates it in place.
    Live(Vec<u8>),
}

/// The most a part's length hints at a buffer's capacity.
///
/// A length is a hint and not a promise — the part is read to its end
/// whatever it holds — so a length beyond any part is not believed enough
/// to reserve it up front.
const MAX_PART_HINT: usize = 64 * 1024 * 1024;

/// The writer's lock on the live file, when there is one to lock.
///
/// A session with parts and no live file has nothing to rotate and nothing
/// to wait for; one whose live file cannot be opened or locked is read
/// without the lock rather than not at all — the re-listing below still
/// catches a rotation that moved under the read.
fn lock_live(dir: &Path) -> Option<(std::fs::File, FileLock)> {
    let live = std::fs::File::open(dir.join(EVENTS_FILE)).ok()?;
    let lock = FileLock::hold(&live).ok()?;
    Some((live, lock))
}

/// A hold on a session's rotation lock, for a reader outside this crate.
///
/// The lock the file sink takes to write or rotate a session's live file;
/// held, the file's bytes and its directory's listing are one generation,
/// and a rotation waits for the hold to end. Dropped, the writer goes on.
/// The hold is taken on the caller's own open of the file, and the bytes
/// are read through that same open: Windows lets no second open read the
/// bytes a locked open holds.
pub struct RotationLock {
    /// The writer's lock on the live file.
    ///
    /// Released when the hold drops; nothing else is asked of it.
    _lock: FileLock,
}

impl RotationLock {
    /// Take the lock on `file` without waiting, when it is free.
    ///
    /// `Ok(None)` when another holder has it — the writer is mid-write or
    /// mid-rotation — and nothing is held; a reader leaves its cursor where
    /// it was and comes back on its next pass. An error is the lock's own:
    /// a platform or file system without the lock, which a reader takes as
    /// it takes a session with no live file, reading without the lock.
    ///
    /// # Errors
    ///
    /// The clone's or the lock's own I/O error, with nothing held.
    pub fn try_hold(file: &std::fs::File) -> std::io::Result<Option<Self>> {
        Ok(FileLock::try_hold(file)?.map(|lock| Self { _lock: lock }))
    }

    /// Take the lock on `file`, waiting for whoever holds it.
    ///
    /// For the writer's side of a pin, and the reader's own whole-session
    /// snapshot, which waits rather than reads a generation half-rotated.
    #[must_use]
    pub fn hold(file: &std::fs::File) -> Option<Self> {
        FileLock::hold(file).ok().map(|lock| Self { _lock: lock })
    }
}

/// How many times a read straddling a rotation starts over.
///
/// A writer rotating faster than that is reported, not chased.
const ROTATION_RETRIES: u8 = 3;

/// Whether `path` is the live events file by its name.
///
/// `events.jsonl`, the sink's spelling. A pin's hook alone asks: the
/// page tail is taken from the last file read, live or part.
#[cfg(test)]
fn is_live(path: &Path) -> bool {
    path.file_name().is_some_and(|name| name == EVENTS_FILE)
}

/// The first line of `bytes`, without its newline, as text.
///
/// Lossy over bytes that are not UTF-8: a head is compared, never parsed.
fn first_line(bytes: &[u8]) -> String {
    let end = bytes
        .iter()
        .position(|&byte| byte == b'\n')
        .unwrap_or(bytes.len());
    String::from_utf8_lossy(bytes.get(..end).unwrap_or_default()).into_owned()
}

/// A file's identity across a read.
///
/// What a rename replaces and an append leaves alone: the device and the
/// inode on unix, the creation time elsewhere.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct FileId {
    /// The device the file's inode lives on, from the stat's `st_dev`.
    ///
    /// The first half of unix's pair. A rename keeps it, as it keeps the
    /// inode; a file created under the old name is another inode, usually
    /// on the same device; and a file moved across devices keeps neither.
    #[cfg(unix)]
    device: u64,

    /// The file's inode number, unique on its device, from the stat's `st_ino`.
    ///
    /// The second half of unix's pair, and the one a replacement under the
    /// name changes: an appended file keeps its inode, so the pair says
    /// "the same file" across an append and "another file" across a rename
    /// onto the name.
    #[cfg(unix)]
    inode: u64,

    /// The file's creation time, where no inode is had.
    ///
    /// Windows' stand-in for the pair, as `std` reports it through a
    /// metadata's `created()`. `None` when the OS gives none: every file
    /// then answers the same `None`, and a replace under the name is not
    /// told apart — the identity degenerates to "a file" for as long as
    /// that lasts.
    #[cfg(not(unix))]
    created: Option<SystemTime>,
}

impl FileId {
    /// The identity of the file a stat reports, whether taken by name or from a handle.
    ///
    /// The same fields from either stat, so a reader compares one taken by
    /// name with one taken through the handle it holds to learn whether the
    /// name still leads to the file it opened. Where the creation time
    /// stands in for the pair and the OS gives none, every file answers the
    /// same `None`, and a replace under the name is not told apart.
    fn of(meta: &std::fs::Metadata) -> Self {
        Self {
            #[cfg(unix)]
            device: {
                use std::os::unix::fs::MetadataExt as _;
                meta.dev()
            },
            #[cfg(unix)]
            inode: {
                use std::os::unix::fs::MetadataExt as _;
                meta.ino()
            },
            #[cfg(not(unix))]
            created: meta.created().ok(),
        }
    }
}

/// The file's identity as its name reports it.
///
/// # Errors
///
/// The OS's reason when the file cannot be stat'd.
fn identity(path: &Path) -> std::io::Result<FileId> {
    Ok(FileId::of(&std::fs::metadata(path)?))
}

/// What a pin runs on the live file just before it is read.
///
/// Set with [`on_live_read`], and run once.
#[cfg(test)]
type LiveReadHook = Box<dyn FnMut(&Path)>;

#[cfg(test)]
thread_local! {
    static ON_LIVE_READ: std::cell::RefCell<Option<LiveReadHook>> =
        const { std::cell::RefCell::new(None) };
}

/// Run `hook` on the live file just before [`read_session`] reads it.
///
/// Once: the first pass to reach the live file takes the hook, and the read
/// it provokes — a replacement under the name — starts over on its own.
/// Thread-local, so it reaches the reads of the thread that set it and no
/// other test's.
#[cfg(test)]
pub(crate) fn on_live_read(hook: impl FnMut(&Path) + 'static) {
    ON_LIVE_READ.with_borrow_mut(|slot| *slot = Some(Box::new(hook)));
}

#[cfg(test)]
thread_local! {
    static ON_EACH_LIVE_READ: std::cell::RefCell<Option<LiveReadHook>> =
        const { std::cell::RefCell::new(None) };
}

/// A hook kept for every pass's live read, cleared when this drops.
///
/// The hook is taken for a pass and put back for the next, so it sees every
/// attempt — the passes a retry starts over included — for as long as the
/// pin holds this. Dropped, the hook is cleared however the case ended.
#[cfg(test)]
pub(crate) struct EachLiveRead;

#[cfg(test)]
impl Drop for EachLiveRead {
    fn drop(&mut self) {
        ON_EACH_LIVE_READ.with_borrow_mut(|slot| *slot = None);
    }
}

/// Run `hook` as every pass of [`read_session`] reads the live file, until the guard drops.
///
/// Unlike [`on_live_read`], a pass the hook makes start over comes back to
/// it, so a pin's replacement is met again on the retry. Keep the guard in a
/// binding: dropped, the hook is cleared.
#[cfg(test)]
pub(crate) fn on_each_live_read(hook: impl FnMut(&Path) + 'static) -> EachLiveRead {
    ON_EACH_LIVE_READ.with_borrow_mut(|slot| *slot = Some(Box::new(hook)));
    EachLiveRead
}

/// The complete lines of a file's bytes, judged one by one.
///
/// Each complete line is judged on its own bytes. One that is not UTF-8 — a
/// crash's partial record completed by the next run's newline, cut inside a
/// character — is torn: counted and read past, never a record carrying
/// replacement characters. A line's number in a [`ReadError::BadLine`] is
/// its number in the file.
///
/// # Errors
///
/// [`ReadError::BadLine`] for a complete line that parses as JSON and is not
/// a record, naming its line.
pub fn parse_bytes(path: &Path, complete: &[u8]) -> Result<Parsed, ReadError> {
    let mut parsed = Parsed::default();
    for (index, line) in complete.split_inclusive(|&byte| byte == b'\n').enumerate() {
        let Ok(text) = std::str::from_utf8(line) else {
            parsed.torn_lines = parsed.torn_lines.saturating_add(1);
            continue;
        };
        let one = parse_part(path, text).map_err(|error| match error {
            ReadError::BadLine { path, reason, .. } => ReadError::BadLine {
                path,
                line: index.saturating_add(1),
                reason,
            },
            other @ ReadError::Io(_) => other,
        })?;
        parsed.records.extend(one.records);
        parsed.unknown_kinds = parsed.unknown_kinds.saturating_add(one.unknown_kinds);
        parsed.torn_lines = parsed.torn_lines.saturating_add(one.torn_lines);
    }
    Ok(parsed)
}

/// The file's bytes split at its last newline: the complete part, and the bytes after it.
///
/// The complete part ends on the newline when there is one; the rest is the
/// writer's unfinished line whatever its bytes — a cut that lands inside a
/// multibyte character makes it no less torn, and the kernel cuts partial
/// writes at page boundaries, so for text heavy with such characters it
/// lands there more often than not.
fn split_last_newline(bytes: &[u8]) -> (&[u8], &[u8]) {
    match bytes.iter().rposition(|&byte| byte == b'\n') {
        Some(at) => bytes.split_at(at.saturating_add(1)),
        None => (&[], bytes),
    }
}

/// The sessions staged under `root/pending/`, by name.
///
/// One [`PendingEntry`] per staging directory that holds an events file,
/// each read as any session's records are; a directory without one — a
/// process that died between making it and opening the file — is passed
/// over, and a `pending/` that does not exist is an empty list.
///
/// # Errors
///
/// [`ReadError::Io`] when `pending/` cannot be listed — the listing's own
/// failure. A staging file the reader refuses is no listing failure: its
/// entry carries the error.
pub fn read_pending(root: &Path) -> Result<Vec<PendingEntry>, ReadError> {
    let pending = root.join(PENDING_DIR);
    let mut entries = Vec::new();
    for dir in subdirectories(&pending)? {
        if !dir.join(EVENTS_FILE).is_file() {
            continue;
        }
        let name = dir
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or_default()
            .to_owned();
        let outcome = read_session(&dir);
        if outcome.is_err() && !dir.join(EVENTS_FILE).is_file() {
            // Gone between the listing and the read: adopted or reclaimed.
            continue;
        }
        let modified = std::fs::metadata(dir.join(EVENTS_FILE))
            .ok()
            .and_then(|meta| meta.modified().ok())
            .unwrap_or(SystemTime::UNIX_EPOCH);
        entries.push(PendingEntry {
            name,
            dir,
            modified,
            outcome,
        });
    }
    entries.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(entries)
}

/// Parse one file's text into records, judging every complete line.
///
/// The one parser both paths share. A complete line that is a JSON object
/// whose `kind` the catalog knows becomes a [`Record`]; one whose `kind` it
/// does not know is counted in [`Parsed::unknown_kinds`] and skipped, so a
/// newer writer's file still reads; a blank line is no record and is passed
/// over; a complete line that is not JSON at all is counted in
/// [`Parsed::torn_lines`], since a crash mid-write leaves one behind on a
/// session the next run resumes; and a JSON line that is not a record is a
/// [`ReadError::BadLine`] naming the line. The text after the last newline
/// is returned unjudged in [`Parsed::trailing`]: the caller knows whether
/// the file is the last one being written.
///
/// # Errors
///
/// [`ReadError::BadLine`] for a complete line that is a JSON object without
/// a `kind`, or one that fails to deserialize as a record.
pub fn parse_part(path: &Path, text: &str) -> Result<Parsed, ReadError> {
    let mut parsed = Parsed::default();
    let mut rest = text;
    let mut line = 0_usize;
    while !rest.is_empty() {
        line = line.saturating_add(1);
        let Some((complete, next)) = rest.split_once('\n') else {
            if !rest.trim().is_empty() {
                parsed.trailing = Some(rest.to_owned());
            }
            break;
        };
        rest = next;
        if complete.trim().is_empty() {
            continue;
        }
        match parse_line(complete) {
            Ok(Some(record)) => parsed.records.push(record),
            Ok(None) => parsed.unknown_kinds = parsed.unknown_kinds.saturating_add(1),
            Err(LineFault::NotJson) => {
                parsed.torn_lines = parsed.torn_lines.saturating_add(1);
            }
            Err(LineFault::NotRecord(reason)) => {
                return Err(ReadError::BadLine {
                    path: path.to_path_buf(),
                    line,
                    reason,
                });
            }
        }
    }
    Ok(parsed)
}

/// Why a complete line is not a record.
///
/// The two judgments a line that is not a record can take: torn, which the
/// reader counts and reads on, and raised, which fails the session naming
/// the line.
#[derive(Debug)]
enum LineFault {
    /// The line does not parse as JSON.
    ///
    /// The prefix of a record a crash left, completed by the next run's
    /// newline; counted torn, since the file is still a session's. The
    /// parser's reason is not kept: a torn line has no other story.
    NotJson,

    /// The line parses as JSON and is not a record.
    ///
    /// Not an object, no `kind`, or a record that will not deserialize —
    /// a writer's fault rather than a crash's; raised.
    NotRecord(String),
}

/// One complete line: a record, an unknown kind, or why it is neither.
///
/// A line that does not parse as JSON is [`LineFault::NotJson`], a torn
/// line another process completed; a JSON value that is not a record object
/// is [`LineFault::NotRecord`], which the reader raises.
///
/// # Errors
///
/// [`LineFault::NotJson`] when the line does not parse, and
/// [`LineFault::NotRecord`] when it parses and is not a record.
fn parse_line(line: &str) -> Result<Option<Record>, LineFault> {
    let value: Value = serde_json::from_str(line).map_err(|_error| LineFault::NotJson)?;
    let Value::Object(fields) = &value else {
        return Err(LineFault::NotRecord("not a JSON object".to_owned()));
    };
    let Some(kind) = fields.get("kind").and_then(Value::as_str) else {
        return Err(LineFault::NotRecord("no kind".to_owned()));
    };
    if Kind::from_name(kind).is_none() {
        return Ok(None);
    }
    serde_json::from_value::<Record>(value)
        .map(Some)
        .map_err(|error| LineFault::NotRecord(format!("not a record: {error}")))
}

/// The events files of `dir`, the parts by number ascending, the live one last.
///
/// # Errors
///
/// [`ReadError::Io`] when `dir` cannot be listed.
fn events_files(dir: &Path) -> Result<Vec<PathBuf>, ReadError> {
    let mut parts: Vec<(u64, PathBuf)> = Vec::new();
    let mut live = None;
    for path in subdirectories_and_files(dir)? {
        let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        if name == EVENTS_FILE {
            live = Some(path);
        } else if let Some(number) = part_number(name) {
            parts.push((number, path));
        }
    }
    parts.sort_by_key(|(number, _)| *number);
    let mut files: Vec<PathBuf> = parts.into_iter().map(|(_, path)| path).collect();
    files.extend(live);
    Ok(files)
}

/// A rotated part's number, when `name` spells one: `events.<digits>.jsonl`.
///
/// A file the sink rotated out.
fn part_number(name: &str) -> Option<u64> {
    name.strip_prefix("events.")?
        .strip_suffix(".jsonl")?
        .parse()
        .ok()
}

/// Every entry under `dir`; an absent `dir` is no entries.
///
/// # Errors
///
/// [`ReadError::Io`] when `dir` cannot be listed or an entry cannot be read.
fn subdirectories_and_files(dir: &Path) -> Result<Vec<PathBuf>, ReadError> {
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(ReadError::Io(format!("{}: {error}", dir.display()))),
    };
    let mut paths = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|error| ReadError::Io(format!("{}: {error}", dir.display())))?;
        paths.push(entry.path());
    }
    Ok(paths)
}

/// Every directory under `dir`; an absent `dir` is no directories.
///
/// # Errors
///
/// As [`subdirectories_and_files`].
fn subdirectories(dir: &Path) -> Result<Vec<PathBuf>, ReadError> {
    Ok(subdirectories_and_files(dir)?
        .into_iter()
        .filter(|path| path.is_dir())
        .collect())
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::time::Duration;

    use serde_json::json;

    use super::*;
    use crate::config::FileSinkOptions;
    use crate::sink::Sink as _;
    use crate::sink::file::FileSink;
    use crate::test_support::{SESSION_X, SESSION_Y, record};

    /// The sink's options with the root fixed to the test's directory.
    fn options(root: &Path, instance: &str) -> FileSinkOptions {
        FileSinkOptions {
            dir: Some(root.to_path_buf()),
            ..FileSinkOptions::new(instance.to_string())
        }
    }

    /// A record carrying a `4 KiB` string, to reach a rotation with few records.
    fn bulky(seq: u64, kind: Kind) -> Record {
        let mut record = record(seq, kind);
        record.data = json!({ "text": "x".repeat(4_096) });
        record
    }

    /// Write `records` as a session's files, the sink's spelling of a line.
    fn write_lines(path: &Path, lines: &[String]) {
        fs::create_dir_all(path.parent().unwrap()).expect("the directory");
        fs::write(path, lines.concat()).expect("the file");
    }

    fn line_of(record: &Record) -> String {
        format!("{}\n", serde_json::to_string(record).expect("serializes"))
    }

    /// A session directory with two files: a part and a live file.
    fn two_part_session(root: &Path) -> PathBuf {
        let dir = root.join(SESSION_X.to_string());
        write_lines(
            &dir.join("events.0001.jsonl"),
            &[
                line_of(&record(1, Kind::RunStart)),
                line_of(&record(2, Kind::TurnEnd)),
            ],
        );
        write_lines(&dir.join(EVENTS_FILE), &[line_of(&record(3, Kind::RunEnd))]);
        dir
    }

    #[test]
    fn the_reader_concatenates_rotated_parts_in_order() {
        let dir = tempfile::tempdir().expect("a tempdir");
        let root = dir.path().join("telemetry");
        let tiny = FileSinkOptions {
            rotate_mb: 1,
            ..options(&root, "inst-1")
        };
        let mut sink = FileSink::new(&tiny, dir.path()).expect("the sink opens");
        sink.rekey(Some(SESSION_X)).expect("rekeyed");
        let batch: Vec<Record> = (1..=300_u64).map(|seq| bulky(seq, Kind::TurnEnd)).collect();
        sink.write_batch(&batch).expect("written");
        sink.finish().expect("finished");
        let session_dir = sink.session_dir(SESSION_X);
        assert!(
            session_dir.join("events.0001.jsonl").exists(),
            "the fixture rotated a part out"
        );
        let outcome = read_session(&session_dir).expect("reads");
        let seqs: Vec<u64> = outcome.records.iter().map(|record| record.seq).collect();
        assert_eq!(
            seqs,
            (1..=300).collect::<Vec<u64>>(),
            "contiguous across the part, then the live file"
        );
        assert_eq!(outcome.torn_lines, 0, "nothing was torn");
    }

    #[test]
    fn a_torn_last_line_is_reported_not_fatal() {
        let dir = tempfile::tempdir().expect("a tempdir");
        let root = dir.path().join("telemetry");
        let mut sink =
            FileSink::new(&options(&root, "inst-1"), dir.path()).expect("the sink opens");
        sink.rekey(Some(SESSION_X)).expect("rekeyed");
        sink.write_batch(&[record(1, Kind::RunStart), record(2, Kind::TurnEnd)])
            .expect("written");
        sink.finish().expect("finished");
        let file = sink.session_dir(SESSION_X).join(EVENTS_FILE);
        let mut text = fs::read_to_string(&file).expect("reads");
        text.push_str("{\"seq\":3,\"kind\":\"run.st");
        fs::write(&file, text).expect("torn");
        let outcome = read_session(&sink.session_dir(SESSION_X)).expect("a torn line is not fatal");
        assert_eq!(outcome.torn_lines, 1, "the one torn line is counted");
        assert_eq!(
            outcome.records.len(),
            2,
            "every record before it is present"
        );
    }

    #[test]
    fn a_torn_line_in_an_earlier_part_is_an_error() {
        let dir = tempfile::tempdir().expect("a tempdir");
        let session = two_part_session(dir.path());
        let part = session.join("events.0001.jsonl");
        let mut text = fs::read_to_string(&part).expect("reads");
        text.push_str("{\"seq\":9,\"kind\":\"tu");
        fs::write(&part, text).expect("torn");
        let error = read_session(&session).expect_err("an earlier part is complete on disk");
        match error {
            ReadError::BadLine { path, line, reason } => {
                assert_eq!(path, part, "names the file");
                assert_eq!(line, 3, "and the line after its last complete one");
                assert!(reason.contains("incomplete"), "{reason}");
            }
            ReadError::Io(reason) => panic!("a BadLine, not Io({reason})"),
        }
    }

    #[test]
    fn a_line_another_process_completed_is_counted_torn_not_raised() {
        // A crash mid-flush leaves a partial trailing line; the next run
        // adopts the session and the sink completes it with a newline before
        // its own records. The reader counts that line torn and reads the
        // session — the flight recorder is read exactly when it is needed.
        let dir = tempfile::tempdir().expect("a tempdir");
        let session = dir.path().join("98276523-dbf9-4f9a-be98-4a8e9b8b75c0");
        fs::create_dir_all(&session).expect("the session directory");
        let file = session.join(EVENTS_FILE);
        // The sink completes the partial line with its newline before the
        // staged bytes, as the resume does.
        let text = [
            line_of(&record(1, Kind::RunStart)),
            "{\"seq\":2,\"kind\":\"turn.st\n".to_owned(),
            line_of(&record(3, Kind::RunStart)),
            line_of(&record(4, Kind::TurnEnd)),
        ]
        .concat();
        fs::write(&file, text).expect("the resumed file");
        let outcome = read_session(&session).expect("a completed torn line is not fatal");
        assert_eq!(outcome.records.len(), 3, "every whole record is present");
        assert_eq!(
            outcome.records[1].seq, 3,
            "the records after the torn line are read"
        );
        assert_eq!(outcome.torn_lines, 1, "the completed line is counted torn");
        assert_eq!(outcome.unknown_kinds, 0, "and is not an unknown kind");
    }

    #[test]
    fn a_tail_cut_inside_a_multibyte_character_is_torn_not_an_error() {
        // The kernel cuts a partial write at a page boundary; for text heavy
        // with multibyte characters the cut lands inside one more often than
        // not. The bytes after the last newline are torn whatever they are.
        let dir = tempfile::tempdir().expect("a tempdir");
        let session = dir.path().join("98276523-dbf9-4f9a-be98-4a8e9b8b75c0");
        fs::create_dir_all(&session).expect("the session directory");
        let file = session.join(EVENTS_FILE);
        let mut bytes = line_of(&record(1, Kind::RunStart)).into_bytes();
        let cut: Vec<u8> = line_of(&bulky(2, Kind::ToolResult)).into_bytes()[..40].to_vec();
        bytes.extend_from_slice(&cut);
        bytes.extend_from_slice(&[0xE4, 0xB8]);
        fs::write(&file, &bytes).expect("a tail cut mid-character");
        let outcome = read_session(&session).expect("a torn tail is not an error");
        assert_eq!(
            outcome.records.len(),
            1,
            "the whole record before it is read"
        );
        assert_eq!(outcome.torn_lines, 1, "the cut tail is counted torn");
    }

    #[test]
    fn a_complete_line_cut_inside_a_character_is_counted_torn_not_raised() {
        // A writer cut inside a multibyte character and a resume finished
        // the line with its bare newline: the complete line is not UTF-8,
        // so not JSON — counted torn, as the same cut on a boundary is,
        // and the records around it read on. Raised, it would make a
        // healthy session unreadable over one completed fragment.
        let dir = tempfile::tempdir().expect("a tempdir");
        let session = dir.path().join("98276523-dbf9-4f9a-be98-4a8e9b8b75c0");
        fs::create_dir_all(&session).expect("the session directory");
        let file = session.join(EVENTS_FILE);
        let mut bytes = line_of(&record(1, Kind::RunStart)).into_bytes();
        bytes.extend_from_slice(b"{\"kind\":\"run.start\",\"seq\":\"\xe2\x9c");
        bytes.extend_from_slice(&[0xFF, 0xFE, b'\n']);
        bytes.extend_from_slice(line_of(&record(2, Kind::TurnEnd)).as_bytes());
        fs::write(&file, &bytes).expect("a fragment cut inside a character");
        let outcome = read_session(&session).expect("the part reads on");
        assert_eq!(outcome.torn_lines, 1, "the fragment counted torn");
        assert_eq!(
            outcome.records.len(),
            2,
            "both records: {:?}",
            outcome.records
        );
        assert_eq!(
            outcome.records[0].seq, 1,
            "the first record keeps its sequence"
        );
        assert_eq!(outcome.records[1].seq, 2, "the second keeps the next");
    }

    #[test]
    fn a_json_object_that_is_not_a_record_is_still_an_error() {
        let dir = tempfile::tempdir().expect("a tempdir");
        let session = dir.path().join("98276523-dbf9-4f9a-be98-4a8e9b8b75c0");
        fs::create_dir_all(&session).expect("the session directory");
        let file = session.join(EVENTS_FILE);
        write_lines(
            &file,
            &[
                line_of(&record(1, Kind::RunStart)),
                "{\"kind\":\"run.start\",\"seq\":\"two\"}\n".to_owned(),
            ],
        );
        match read_session(&session).expect_err("a known kind that will not deserialize is raised")
        {
            ReadError::BadLine { line, reason, .. } => {
                assert_eq!(line, 2, "the line is named");
                assert!(reason.starts_with("not a record"), "{reason}");
            }
            ReadError::Io(reason) => panic!("a BadLine, not Io({reason})"),
        }
    }

    #[test]
    fn a_staging_directory_without_an_events_file_is_not_a_session() {
        // The sink makes the directory and then opens the file; a process
        // that dies between the two leaves an empty directory behind. The
        // listing passes over it rather than failing for every session.
        let dir = tempfile::tempdir().expect("a tempdir");
        let root = dir.path().join("telemetry");
        let stray = root.join("pending").join("9999-1");
        fs::create_dir_all(&stray).expect("the empty staging directory");
        let staged = root.join("pending").join("90904-1764294612345");
        fs::create_dir_all(&staged).expect("the staging directory");
        write_lines(
            &staged.join(EVENTS_FILE),
            &[line_of(&record(1, Kind::SessionOpen))],
        );
        let pending = read_pending(&root).expect("an empty staging directory is not a failure");
        assert_eq!(
            pending.len(),
            1,
            "only the staging directory with a file is listed"
        );
        assert_eq!(pending[0].name, "90904-1764294612345", "by its name");
    }

    #[test]
    fn an_unknown_kind_is_counted_and_skipped() {
        let dir = tempfile::tempdir().expect("a tempdir");
        let session = dir.path().join(SESSION_X.to_string());
        let newer = "{\"seq\":2,\"ts\":\"1970-01-01T00:00:00.000002Z\",\"ts_us\":2,\"mono_ns\":2000,\"session\":null,\"turn\":null,\"call_id\":null,\"span\":null,\"kind\":\"no.such.kind\",\"data\":{\"n\":1}}\n";
        write_lines(
            &session.join(EVENTS_FILE),
            &[
                line_of(&record(1, Kind::RunStart)),
                newer.to_owned(),
                line_of(&record(3, Kind::RunEnd)),
            ],
        );
        let outcome = read_session(&session).expect("an unknown kind is not fatal");
        assert_eq!(outcome.unknown_kinds, 1, "counted");
        let seqs: Vec<u64> = outcome.records.iter().map(|record| record.seq).collect();
        assert_eq!(seqs, [1, 3], "its neighbours are present");
    }

    #[test]
    fn a_live_file_replaced_under_its_name_between_the_open_and_the_read_is_not_the_snapshot() {
        // The reader opens the live file and takes its lock, and before it
        // reads, another puts a new file under the name: the locked handle
        // reads the old file's bytes while the name now holds the new one.
        // The handle's identity is compared with the name's before the
        // snapshot stands: they differ, and the read starts over on the file
        // as it stands — the new one's record, never the old's bytes read
        // under the new name.
        let dir = tempfile::tempdir().expect("a tempdir");
        let session = dir.path().join("telemetry");
        write_lines(
            &session.join(EVENTS_FILE),
            &[line_of(&record(1, Kind::RunStart))],
        );
        let replacement = session.join("replacement");
        write_lines(&replacement, &[line_of(&record(2, Kind::RunEnd))]);
        let live_path = session.join(EVENTS_FILE);
        on_live_read(move |_| {
            fs::rename(&replacement, &live_path).expect("the name is replaced");
        });
        let outcome = read_session(&session).expect("reads the file as it stands");
        let seqs: Vec<u64> = outcome.records.iter().map(|record| record.seq).collect();
        assert_eq!(
            seqs,
            [2],
            "the new file's record, not the old's bytes under its name: {seqs:?}"
        );
    }

    #[test]
    fn a_read_waits_for_the_writers_rotation_lock() {
        // The writer holds the live file's lock from the part's copy to the
        // live file's truncation; a read in between would see the part and
        // the old live records both. The read takes the same lock over its
        // listing and live read: held by another for a while, the read
        // waits that long rather than straddling the rotation — timed by
        // the reader itself, since the holder's sleep is the test's own.
        let dir = tempfile::tempdir().expect("a tempdir");
        let session = dir.path().join("telemetry");
        write_lines(
            &session.join(EVENTS_FILE),
            &[line_of(&record(1, Kind::RunStart))],
        );
        let live = std::fs::File::open(session.join(EVENTS_FILE)).expect("the live file");
        let held = FileLock::hold(&live).expect("locked as the writer holds it");
        let reader = std::thread::spawn(move || {
            let started = std::time::Instant::now();
            let outcome = read_session(&session).expect("reads");
            (started.elapsed(), outcome.records.len())
        });
        std::thread::sleep(std::time::Duration::from_millis(400));
        drop(held);
        let (waited, records) = reader.join().expect("the reader thread ends");
        assert!(
            waited >= std::time::Duration::from_millis(300),
            "the read waited for the lock: {waited:?}"
        );
        assert_eq!(records, 1);
    }

    #[test]
    fn a_session_directory_under_a_noncanonical_name_is_not_listed() {
        // The listing prints the id it parsed, and the lookup rebuilds the
        // directory's name from an id in the canonical spelling; a
        // directory named otherwise — upper case, or without hyphens —
        // could be advertised and never opened, so it is not listed.
        let dir = tempfile::tempdir().expect("a tempdir");
        let root = dir.path().join("telemetry");
        let id = uuid::Uuid::from_u128(0xAB);
        for name in [id.to_string().to_uppercase(), id.simple().to_string()] {
            write_lines(
                &root.join(name).join(EVENTS_FILE),
                &[line_of(&record(1, Kind::RunStart))],
            );
        }
        assert!(
            sessions(&root).expect("lists").is_empty(),
            "no spelling but the canonical is a session to the listing"
        );
        // The canonical spelling on a root of its own: on a case-insensitive
        // filesystem, writing it under the first root would reopen the
        // directory the upper-case fixture made, and the listing — reading
        // the directory's own spelling back — would skip it.
        let positive = dir.path().join("positive");
        write_lines(
            &positive.join(id.to_string()).join(EVENTS_FILE),
            &[line_of(&record(1, Kind::RunStart))],
        );
        let listed = sessions(&positive).expect("lists");
        assert_eq!(listed.len(), 1, "the canonical directory alone: {listed:?}");
        assert_eq!(listed[0].id, id);
    }

    #[test]
    fn the_rotation_lock_is_released_before_the_page_is_parsed() {
        // The lock covers the snapshot — the files' bytes, the listing
        // again, the live file's identity — and no more. A page can cover
        // hundreds of MiB of parts, and the recorder takes the same lock to
        // write: held through the parsing, a `show` would stall it behind
        // JSON and its queue could fill. The pin parks the read at the
        // parse's start — the hook handed to that one read, so no parallel
        // reader takes it — and a writer takes the lock meanwhile and says
        // so before the read is let go: a writer that merely finished later
        // would prove nothing, since it finishes once the read ends anyhow.
        let dir = tempfile::tempdir().expect("a tempdir");
        let session = dir.path().join("telemetry");
        write_lines(
            &session.join(EVENTS_FILE),
            &[line_of(&record(1, Kind::RunStart))],
        );
        let (parsing_tx, parsing_rx) = std::sync::mpsc::channel::<()>();
        let (go_tx, go_rx) = std::sync::mpsc::channel::<()>();
        let (took_tx, took_rx) = std::sync::mpsc::channel::<()>();
        let reader_session = session.clone();
        let reader = std::thread::spawn(move || {
            read_session_with(&reader_session, &mut || {
                if parsing_tx.send(()).is_err() {
                    return;
                }
                if go_rx
                    .recv_timeout(std::time::Duration::from_secs(10))
                    .is_err()
                {
                    // The pin let go, or timed out: the read goes on either
                    // way.
                }
            })
            .map(|page| page.records.len())
        });
        parsing_rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("the read reached its parsing");
        let writer = std::thread::spawn(move || {
            let live = std::fs::File::open(session.join(EVENTS_FILE)).expect("the live file");
            let took = FileLock::hold(&live).is_ok();
            let said = took_tx.send(());
            debug_assert!(said.is_ok(), "the pin is still listening");
            took
        });
        // The writer's take is the read's precondition to go on, within a
        // bound shorter than the hook's own fallback; and whatever came of
        // it, both workers are let go and joined.
        let writer_took = took_rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .is_ok();
        let let_go = go_tx.send(());
        debug_assert!(let_go.is_ok(), "the reader is still parked");
        let writer_took = writer.join().expect("the writer thread ends") && writer_took;
        let records = reader.join().expect("the reader thread ends");
        assert!(
            writer_took,
            "a writer takes the rotation lock while the page is being parsed"
        );
        assert_eq!(records.expect("reads"), 1);
    }

    #[test]
    fn sessions_are_listed_newest_first_and_skip_pending() {
        let dir = tempfile::tempdir().expect("a tempdir");
        let root = dir.path().join("telemetry");
        let ids = [
            uuid::Uuid::from_u128(1),
            uuid::Uuid::from_u128(2),
            uuid::Uuid::from_u128(3),
        ];
        for (index, id) in ids.iter().enumerate() {
            let session = root.join(id.to_string());
            write_lines(
                &session.join(EVENTS_FILE),
                &[line_of(&record(1, Kind::RunStart))],
            );
            let stamped = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000 + index as u64 * 60);
            fs::File::options()
                .write(true)
                .open(session.join(EVENTS_FILE))
                .expect("opens")
                .set_modified(stamped)
                .expect("stamped");
        }
        write_lines(
            &root.join(PENDING_DIR).join("42-1").join(EVENTS_FILE),
            &[line_of(&record(1, Kind::SessionOpen))],
        );
        let listed = sessions(&root).expect("lists");
        let names: Vec<uuid::Uuid> = listed.iter().map(|entry| entry.id).collect();
        assert_eq!(
            names,
            [ids[2], ids[1], ids[0]],
            "newest first, pending/ skipped"
        );
        assert_eq!(
            listed[0].dir,
            root.join(ids[2].to_string()),
            "the directory is named by the id"
        );
        assert_eq!(
            listed[0].bytes,
            fs::metadata(listed[0].dir.join(EVENTS_FILE))
                .expect("stats")
                .len(),
            "the bytes are the files'"
        );
        assert_eq!(
            sessions(&root.join("elsewhere")).expect("an absent root"),
            Vec::<SessionEntry>::new(),
            "an absent root is an empty list"
        );
    }

    #[test]
    fn records_round_trip_through_file_and_reader() {
        let dir = tempfile::tempdir().expect("a tempdir");
        let root = dir.path().join("telemetry");
        let mut sink =
            FileSink::new(&options(&root, "inst-1"), dir.path()).expect("the sink opens");
        sink.rekey(Some(SESSION_X)).expect("rekeyed");
        let kinds = [
            Kind::RunStart,
            Kind::TurnEnd,
            Kind::ToolCall,
            Kind::ModelStream,
            Kind::SessionClose,
        ];
        let mut written: Vec<Record> = Vec::new();
        for seq in 1..=500_u64 {
            let index = usize::try_from(seq % (kinds.len() as u64)).expect("a small index");
            let kind = kinds[index];
            let mut record = record(seq, kind);
            record.session = Some(SESSION_X);
            record.turn = Some(usize::try_from(seq % 7).expect("a small turn"));
            record.call_id = (seq % 3 == 0).then(|| format!("call_{seq}"));
            record.data = json!({
                "model": "m",
                "tokens": seq,
                "nested": { "in": [1, "two", null, true], "out": "x".repeat(50) },
                // Quarters, exactly representable: a float the file cannot
                // round-trip to its own bits would fail the pin for serde_json's
                // sake, not for a lost field's.
                "cost": f64::from((seq % 4) as u8) / 4.0,
            });
            written.push(record);
        }
        sink.write_batch(&written).expect("written");
        sink.finish().expect("finished");
        let outcome = read_session(&sink.session_dir(SESSION_X)).expect("reads");
        if let Some((index, (back, sent))) = outcome
            .records
            .iter()
            .zip(&written)
            .enumerate()
            .find(|(_, (back, sent))| back != sent)
        {
            panic!("record {index} differs:\n  back: {back:?}\n  sent: {sent:?}");
        }
        assert_eq!(outcome.records, written, "field for field");
    }

    #[test]
    fn a_resumed_file_reads_as_two_processes_records() {
        let dir = tempfile::tempdir().expect("a tempdir");
        let root = dir.path().join("telemetry");
        let mut first =
            FileSink::new(&options(&root, "inst-1"), dir.path()).expect("the sink opens");
        first.rekey(Some(SESSION_X)).expect("rekeyed");
        first
            .write_batch(&[record(1, Kind::SessionOpen), record(2, Kind::RunStart)])
            .expect("written");
        first.finish().expect("finished");
        // The first process's last write lacks its newline: the adoption's
        // leading newline is what keeps the next record off its line.
        let file = first.session_dir(SESSION_X).join(EVENTS_FILE);
        let text = fs::read_to_string(&file).expect("reads");
        fs::write(&file, text.trim_end_matches('\n')).expect("no newline");
        let mut second =
            FileSink::new(&options(&root, "inst-2"), dir.path()).expect("the sink opens");
        second
            .write_batch(&[record(1, Kind::SessionResume), record(2, Kind::RunStart)])
            .expect("staged");
        second
            .rekey(Some(SESSION_X))
            .expect("adopted into the resumed file");
        second.finish().expect("finished");
        let outcome = read_session(&first.session_dir(SESSION_X)).expect("no BadLine");
        let seqs: Vec<u64> = outcome.records.iter().map(|record| record.seq).collect();
        assert_eq!(
            seqs,
            [1, 2, 1, 2],
            "both processes' records, the second's seq from 1"
        );
        assert_eq!(
            outcome.torn_lines, 0,
            "the adoption's newline left nothing torn"
        );
    }

    #[test]
    fn a_staged_session_is_read_by_its_pending_name() {
        let dir = tempfile::tempdir().expect("a tempdir");
        let root = dir.path().join("telemetry");
        let mut sink = FileSink::new(&options(&root, "90904-1764294612345"), dir.path())
            .expect("the sink opens");
        sink.write_batch(&[record(1, Kind::SessionOpen)])
            .expect("staged");
        sink.finish().expect("finished");
        let pending = read_pending(&root).expect("reads");
        assert_eq!(pending.len(), 1, "one staging directory");
        assert_eq!(
            pending[0].name, "90904-1764294612345",
            "by its instance name"
        );
        assert_eq!(
            pending[0]
                .outcome
                .as_ref()
                .expect("the staged file reads")
                .records
                .len(),
            1,
            "and its records"
        );
        assert_eq!(
            pending[0].dir,
            root.join(PENDING_DIR).join("90904-1764294612345"),
            "the staging directory under pending/, named by the instance"
        );
        assert_eq!(
            read_pending(&root.join(SESSION_Y.to_string())).expect("absent"),
            Vec::<PendingEntry>::new(),
            "an absent pending/ is an empty list"
        );
    }

    #[test]
    fn a_complete_line_that_is_not_utf8_is_torn_and_read_past() {
        // A crash's partial record, completed by the next run's newline and
        // cut inside a character: the complete line is not UTF-8, and it is
        // judged torn — counted and read past — never a record with
        // replacement characters in it, and never the file's refusal.
        let dir = tempfile::tempdir().expect("a tempdir");
        let mut bytes = Vec::new();
        bytes.extend(line_of(&record(1, Kind::SessionOpen)).into_bytes());
        bytes.extend(b"{\"kind\":\"turn.end\",\"note\":\"\xff\xfe\"}\n");
        bytes.extend(line_of(&record(2, Kind::TurnEnd)).into_bytes());
        let live = dir.path().join("events.jsonl");
        fs::write(&live, &bytes).expect("the file");
        let outcome = read_session(dir.path()).expect("the file reads");
        let seqs: Vec<u64> = outcome.records.iter().map(|record| record.seq).collect();
        assert_eq!(seqs, [1, 2], "the records around the torn line: {seqs:?}");
        assert_eq!(outcome.torn_lines, 1, "the line that is not UTF-8 is torn");
        assert!(
            outcome
                .records
                .iter()
                .all(|record| !record.data.to_string().contains('\u{FFFD}')),
            "no replacement character reaches a record"
        );
    }

    #[test]
    fn a_staging_file_the_reader_refuses_is_kept_as_its_error_not_the_listings() {
        // Two staging directories, one the reader refuses: the listing
        // still answers both entries, the refused one carrying its error,
        // so the verb can say that one unreadable and show the rest.
        let dir = tempfile::tempdir().expect("a tempdir");
        let root = dir.path().join("telemetry");
        for (name, lines) in [
            (
                "90904-1764294612345",
                vec![line_of(&record(1, Kind::SessionOpen))],
            ),
            (
                "90904-1764294612346",
                vec!["{\"kind\":\"turn.end\"}\n".to_owned()],
            ),
        ] {
            let staging = root.join(PENDING_DIR).join(name);
            fs::create_dir_all(&staging).expect("the staging directory");
            write_lines(&staging.join(EVENTS_FILE), &lines);
        }
        let pending = read_pending(&root).expect("the listing answers");
        assert_eq!(pending.len(), 2, "both entries kept");
        assert!(pending[0].outcome.is_ok(), "the healthy one reads");
        assert!(
            matches!(pending[1].outcome, Err(ReadError::BadLine { .. })),
            "the refused one carries its error: {:?}",
            pending[1].outcome
        );
    }

    #[test]
    fn a_writer_that_rotates_under_every_pass_is_chased_to_the_budget_and_refused() {
        // Before every pass's read of the live file the writer rotates
        // again — six times over, more than the budget of passes the read
        // starts over on. The read gives up with the error that says the
        // live file kept rotating, rather than chase it, and reads nothing
        // twice.
        let dir = tempfile::tempdir().expect("a tempdir");
        let live = dir.path().join("events.jsonl");
        fs::write(&live, line_of(&record(1, Kind::SessionOpen))).expect("one record");
        let rotations = std::rc::Rc::new(std::cell::Cell::new(0_u32));
        let counted = std::rc::Rc::clone(&rotations);
        let _hook = on_each_live_read(move |live| {
            let count = counted.get();
            counted.set(count.saturating_add(1));
            if count >= 6 {
                return;
            }
            let part = live.with_file_name(format!("events.{:04}.jsonl", count.saturating_add(1)));
            fs::rename(live, &part).expect("rotated away");
            fs::write(live, line_of(&record(2 + u64::from(count), Kind::TurnEnd)))
                .expect("the new live file");
        });
        let outcome = read_session(dir.path());
        assert!(
            matches!(&outcome, Err(ReadError::Io(text)) if text.contains("kept rotating under the read")),
            "the budget ends the chase: {:?}",
            outcome.as_ref().err()
        );
        assert_eq!(
            rotations.get(),
            u32::from(ROTATION_RETRIES) + 1,
            "one rotation judged per pass, to the budget and no further"
        );
    }

    #[test]
    fn a_live_file_replaced_under_the_read_is_found_as_a_part() {
        // The listing names the live file alone; before the read reaches it
        // a writer rotates — the file becomes a part, and a new live file
        // takes its name with the next record in it. The read takes the
        // listing and the live file's identity again once every file is
        // read, finds both changed, and starts over: the part's record and
        // the new live file's are both read, where the first read alone
        // would have shown a gap nothing explains.
        let dir = tempfile::tempdir().expect("a tempdir");
        let live = dir.path().join("events.jsonl");
        fs::write(&live, line_of(&record(1, Kind::SessionOpen))).expect("one record");
        on_live_read(|live| {
            let part = live.with_file_name("events.0001.jsonl");
            fs::rename(live, &part).expect("rotated away");
            fs::write(live, line_of(&record(2, Kind::TurnEnd))).expect("the new live file");
        });
        let outcome = read_session(dir.path()).expect("the read stands");
        let seqs: Vec<u64> = outcome.records.iter().map(|record| record.seq).collect();
        assert_eq!(
            seqs,
            [1, 2],
            "the part's record and the new live file's: {seqs:?}"
        );
        let tail = outcome
            .tail
            .expect("the page's tail names the new live file");
        assert_eq!(
            tail.path, live,
            "the live file as it stands after the retry"
        );
        assert_eq!(
            tail.offset,
            fs::read(&live).expect("readable").len(),
            "judged whole"
        );
    }

    #[test]
    fn a_session_with_parts_and_no_live_file_reads_as_its_parts() {
        let dir = tempfile::tempdir().expect("a tempdir");
        let session = two_part_session(dir.path());
        fs::remove_file(session.join(EVENTS_FILE)).expect("the crash between rename and reopen");
        let outcome = read_session(&session).expect("the parts are enough");
        let seqs: Vec<u64> = outcome.records.iter().map(|record| record.seq).collect();
        assert_eq!(seqs, [1, 2], "the part's records");
    }

    #[test]
    fn a_line_that_is_not_an_object_names_its_line() {
        let dir = tempfile::tempdir().expect("a tempdir");
        let session = dir.path().join(SESSION_X.to_string());
        write_lines(
            &session.join(EVENTS_FILE),
            &[
                line_of(&record(1, Kind::RunStart)),
                "[1, 2]\n".to_owned(),
                "not json\n".to_owned(),
            ],
        );
        match read_session(&session).expect_err("not a record") {
            ReadError::BadLine { line, reason, .. } => {
                assert_eq!(line, 2, "the first bad line");
                assert!(reason.contains("object"), "{reason}");
            }
            ReadError::Io(reason) => panic!("a BadLine, not Io({reason})"),
        }
    }
}
