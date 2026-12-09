//! The file sink: one JSONL file per session under the telemetry
//! directory, staged until the session's id is known.
//!
//! The layout is `root/<session id>/events.jsonl`, with a session that
//! outgrows `rotate_mb` split into `events.NNNN.jsonl` parts in ascending
//! order, and `root/pending/<instance>/events.jsonl` for the records
//! written before the first `run.start` names the session. A resumed
//! session appends to the file it already has.

use std::fs::{self, File};
use std::io::{BufWriter, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

use uuid::Uuid;

use crate::config::FileSinkOptions;
use crate::private_file::{
    create_new_private, create_private_dir_all, open_append_private, open_writable_private,
};
use crate::record::{Kind, Record};
use crate::sink::{SessionCap, Sink, SinkError};

/// The unit the rotation and cap options are given in.
///
/// The two size options are mebibytes; the sink works in bytes.
const MIB: u64 = 1024 * 1024;

/// The live file's name inside a session directory.
///
/// A rotated part is `events.NNNN.jsonl` beside it.
pub(crate) const EVENTS_FILE: &str = "events.jsonl";

/// The directory a session is staged under before its id is known.
///
/// The retention removes nothing under it but a staging directory nothing
/// has written to for a day — one left by a process that died before its
/// first rekey — and never the one a live sink is writing: the sink touches
/// its staging file at every flush, so its directory stays inside the
/// window for as long as the process runs. A process suspended for longer
/// than the window loses its directory, and its first run then fails to
/// adopt.
pub(crate) const PENDING_DIR: &str = "pending";

/// The `tracing` target of the sink's own per-write fault diagnostics.
///
/// Not `dch::telemetry`: the relay admits that target, and a relayed
/// record of a failing write is dispatched by the next failing write, so a
/// disk that stays broken would keep the recorder spinning on its own
/// word. No relayed target begins with `dch_telemetry::`, so these lines
/// reach the log layer alone.
const FAULT_LOG_TARGET: &str = "dch_telemetry::file";

/// A file's advisory lock, held for the guard's life.
///
/// Every writer of one file takes it around each batch and around an
/// adoption: the length a rollback restores, the bytes a rotation's tail
/// reads, and the emptying that follows are then the lock holder's alone,
/// and a line another writer appends waits for
/// the lock instead of falling into the gap. Advisory on Unix, so a writer
/// that does not take it is not stopped — the rollback still refuses to cut
/// past what it did not write, and the rotation's tail keeps what was
/// appended during the copy. Mandatory on Windows, where the lock stands
/// against every other handle of the file, this process's own included: a
/// writer that does not take it waits, or fails, while the lock is held.
pub(crate) struct FileLock(File);

impl FileLock {
    /// Hold a clone of `file`'s lock, blocking until it is free.
    ///
    /// The clone shares the open file, so the lock is the file's, and the
    /// guard's drop releases it.
    ///
    /// # Errors
    ///
    /// The clone's or the lock's own I/O error, with nothing held.
    pub(crate) fn hold(file: &File) -> std::io::Result<Self> {
        let handle = file.try_clone()?;
        handle.lock()?;
        Ok(Self(handle))
    }

    /// Take the lock without waiting, or say it is held elsewhere.
    ///
    /// `Ok(None)` when another holder has it: the attempt answers
    /// [`std::fs::TryLockError::WouldBlock`]. Any other error is the lock's
    /// own — a platform or file system without the lock — and reaches the
    /// caller as it is.
    ///
    /// # Errors
    ///
    /// The clone's or the lock's own I/O error, with nothing held.
    pub(crate) fn try_hold(file: &File) -> std::io::Result<Option<Self>> {
        let handle = file.try_clone()?;
        match handle.try_lock() {
            Ok(()) => Ok(Some(Self(handle))),
            Err(std::fs::TryLockError::WouldBlock) => Ok(None),
            Err(std::fs::TryLockError::Error(error)) => Err(error),
        }
    }
}

impl Drop for FileLock {
    fn drop(&mut self) {
        if let Err(error) = self.0.unlock() {
            tracing::debug!(
                target: FAULT_LOG_TARGET,
                %error,
                "a telemetry file's lock could not be released; closing the file releases it"
            );
        }
    }
}

/// Set `file` back to `prior`, unless another writer appended after the bytes this one left.
///
/// After a failed write the file's position is the end of what this
/// writer put down; a length past it is another's, and a rollback to
/// `prior` would take that too — so the file is kept as it is, and the
/// torn line this writer left is a reader's to skip. A rollback that
/// fails is said at `warn` and leaves the bytes the same way.
fn roll_back_to(file: &mut File, prior: u64) {
    let position = file.stream_position().unwrap_or(prior);
    let length = file.metadata().map_or(position, |meta| meta.len());
    if length > position {
        tracing::warn!(
            target: FAULT_LOG_TARGET,
            prior,
            position,
            length,
            "a failed write was not rolled back: another writer appended after it"
        );
        return;
    }
    if let Err(truncate) = file.set_len(prior) {
        tracing::warn!(
            target: FAULT_LOG_TARGET,
            %truncate,
            "a failed write could not be rolled back; the file keeps its partial bytes"
        );
    }
}

/// Send `file`'s cursor to its end, where its next write belongs.
///
/// An append-mode handle lands a write at the end whatever its cursor says;
/// one opened to write at its cursor — a live file's where the platform's
/// append mode cannot change its length — writes where the cursor stands,
/// which a fresh open, a rotation's emptying and a read all leave
/// elsewhere. Every write through a live file takes this first, under the
/// write lock, so the two opens write alike.
///
/// # Errors
///
/// The OS error behind a file that cannot be sought.
fn to_end(file: &mut File) -> std::io::Result<()> {
    file.seek(SeekFrom::End(0)).map(|_| ())
}

/// The open every live file of the file sink takes on this platform.
///
/// Where the platform has an append mode the file is opened for append. On
/// Windows that mode withholds from every open the right `set_len` needs,
/// and a rotation's emptying would fail after the part was published; there
/// the file is opened to read and write at its cursor, and every write
/// through it is sent to the end first ([`to_end`]).
fn live_opener() -> fn(&Path) -> std::io::Result<File> {
    if cfg!(windows) {
        open_writable_private
    } else {
        open_append_private
    }
}

/// The file being appended to, and where it lives.
///
/// One at a time: the staging file, then the session's.
#[derive(Debug)]
struct SessionFile {
    /// The directory the file is in: the staging directory, or the session's own once it moved.
    ///
    /// Kept beside the path because rotation looks for parts beside the live
    /// file, and because the staging directory is removed once its file has
    /// moved on.
    dir: PathBuf,

    /// The file's path.
    ///
    /// The staging file's, or the session's once the file has moved.
    path: PathBuf,

    /// The buffered appender.
    ///
    /// Flushed on every `flush` and `finish`. A rotation keeps the handle:
    /// the bytes are copied into a part and the live file emptied in place,
    /// so the appender stays on the live file for the session's whole life.
    writer: BufWriter<File>,

    /// The bytes written to this file so far, for the rotation decision.
    ///
    /// Compared with the next line before the line is written.
    bytes: u64,
}

/// The local file sink.
///
/// Owned by the recorder thread like every sink, and built by the binary from
/// a `file` sink table.
#[derive(Debug)]
pub struct FileSink {
    /// The telemetry directory every session lives under.
    ///
    /// Made private at open; the retention runs over it then too.
    root: PathBuf,

    /// The staging name: the pid and the start time, with a suffix once a second session is staged.
    ///
    /// Named by the binary as the pid and the start time, so two processes
    /// never stage under one name; `staging_dir` adds `.<n>` for each
    /// session switch after the first.
    instance: String,

    /// How many staging directories this process has opened after the first.
    ///
    /// Zero for the process's first staging directory, which goes unnamed;
    /// one more for each session switch, which names the next
    /// `pending/<instance>.<n>`. Saturating, since a process will not
    /// switch four billion times.
    staging_seq: u32,

    /// The size a file is rotated at, in bytes.
    ///
    /// The option in mebibytes, multiplied out once; zero where the root
    /// cannot publish a part, which never rotates.
    rotate_at: u64,

    /// Why rotation is off for this run, when it is.
    ///
    /// `Some` when the probe at open found the root's file system cannot
    /// carry the hard link a rotated part is published by: the sink never
    /// rotates, and the session file grows past `rotate_mb` rather than
    /// losing every record past it. The binary says the reason once at
    /// configure, through [`Self::rotation_off_reason`].
    rotation_off: Option<String>,

    /// The open every live file of this sink takes.
    ///
    /// The platform's own ([`live_opener`]): for append where the platform
    /// has an append mode, and to write at the cursor where that mode cannot
    /// change a file's length, every write through it sent to the end first
    /// ([`to_end`]).
    open: fn(&Path) -> std::io::Result<File>,

    /// The per-session cap: what the current session has written against its limit.
    ///
    /// It decides which records that stops. Rebuilt at its limit on every
    /// switch to a new session, so one
    /// session's bulk never silences the next; a resumed session starts
    /// with the bytes its file already held counted against it.
    cap: SessionCap,

    /// The cap's limit in bytes, kept so a new session can start afresh.
    ///
    /// The option in mebibytes, multiplied out once; a switch to a new
    /// session rebuilds the cap from it.
    cap_limit: u64,

    /// How many session directories the retention keeps.
    ///
    /// The option as given; the retention runs once, after the first session
    /// is named, and spares the live one whatever its age.
    keep_sessions: usize,

    /// Whether the retention has run for this sink.
    ///
    /// It runs once, after the first session is named, so the live session
    /// can be spared.
    retention_done: bool,

    /// The file being appended to; absent only before the first open.
    ///
    /// Present from the constructor on, so a write before any rekey lands in
    /// the staging file.
    writer: Option<SessionFile>,

    /// The session the current file belongs to.
    ///
    /// `None` while staging; a change of id moves the file.
    session: Option<Uuid>,

    /// The session the current staging file is for, once a rekey named one.
    ///
    /// Kept apart from `session`, which is set only once the staging file
    /// has been adopted: a failed adoption leaves the staging file the named
    /// session's, and a later rekey for that session retries it rather than
    /// adopting it into another.
    staging_owner: Option<Uuid>,

    /// Staging files set aside for sessions that are not the current one.
    ///
    /// A staging file whose adoption failed keeps its session's records
    /// when another session starts: it is set aside here under its owner,
    /// and a later rekey for that session makes it current again and adopts
    /// it. Never reclaimed by the sink itself; the pending reclamation takes
    /// a stale one in time.
    orphans: Vec<(Uuid, PathBuf)>,

    /// An empty unnamed staging directory an orphan's adoption left, to go once any adoption commits.
    ///
    /// Kept, not removed, as the orphan is taken: a bound that defers or
    /// fails the adoption puts the sink back on that file, and the directory
    /// must be there to reopen. It goes when any adoption commits — the
    /// orphan's own, or a retry's through the staging file — and a failure
    /// keeps it, for the retry or the rollback.
    spent_staging: Option<PathBuf>,

    /// Everything this sink has written, across sessions and parts.
    ///
    /// The figure the metrics snapshot reports.
    bytes_written: u64,

    /// Whether the live file holds writes no sync has made durable.
    ///
    /// Set as a group lands, cleared as the file is synced — by a finish,
    /// or the flush before a rekey. A finish with no budget left reads it:
    /// success means durable, and with writes unsynced it answers the
    /// error the recorder counts, rather than a success the exit believes.
    unsynced: bool,

    /// The pin's seam: a group write fails partway `n` groups from now.
    ///
    /// `Some(0)` is the next group and `None` is never; a group that lands
    /// brings the count down.
    #[cfg(test)]
    fail_group_after: Option<usize>,

    /// The pin's seam: a function run in the next rotation's gap.
    ///
    /// It runs under the lock the batch holds there, on the live file's
    /// path.
    #[cfg(test)]
    in_gap: Option<fn(&Path)>,

    /// The pin's seam: a finish's sync thread is refused with this text.
    ///
    /// Set, no thread is started and the finish answers the refusal as its
    /// error, the file left marked unsynced, as when the OS refuses the
    /// thread. It holds until set back to `None`, refusing every finish in
    /// between.
    #[cfg(test)]
    refuse_sync_thread: Option<&'static str>,
}

impl FileSink {
    /// Open the file sink: validate the staging name, make the root, and start the staging file.
    ///
    /// The root is `options.dir` when the configuration names one, else
    /// `telemetry` under `config_dir`, the directory the default root is
    /// placed under. Both are made private to the operator as they are
    /// created. The staging file is opened at once, so the first record —
    /// even one that arrives before any session is known — has a file
    /// waiting. The retention does not run here: it waits for the first
    /// session to be named, so a resumed session older than the window is
    /// spared as the live one.
    ///
    /// The root is asked once whether it can carry the hard link a rotation
    /// publishes a part by; where it cannot, rotation is off for the run and
    /// [`Self::rotation_off_reason`] says why.
    ///
    /// # Errors
    ///
    /// [`SinkError::Disabled`] when the staging name is empty, `.` or
    /// `..`, or contains a path separator — it becomes a directory name,
    /// and one that escaped the root would write outside it.
    /// [`SinkError::Io`] when the root cannot be made or the staging file
    /// cannot be opened; a sink that cannot open its own file is not
    /// returned.
    pub fn new(options: &FileSinkOptions, config_dir: &Path) -> Result<Self, SinkError> {
        Self::with_rotation_probe(
            options,
            config_dir,
            |from, to| fs::hard_link(from, to),
            live_opener(),
        )
    }

    /// [`Self::new`] over a `link` and an `open` the caller names, the pin's seams.
    ///
    /// The one call the open makes to learn whether the root can publish a
    /// part — a pin hands a refusing one — and the open every live file of the
    /// sink takes, which a pin hands the positioned one to exercise where the
    /// platform has an append mode of its own. Everything else is as
    /// [`Self::new`] describes.
    ///
    /// # Errors
    ///
    /// As [`Self::new`].
    fn with_rotation_probe(
        options: &FileSinkOptions,
        config_dir: &Path,
        link: fn(&Path, &Path) -> std::io::Result<()>,
        open: fn(&Path) -> std::io::Result<File>,
    ) -> Result<Self, SinkError> {
        if !is_directory_name(&options.instance) {
            return Err(SinkError::Disabled(format!(
                "the staging name {:?} is not a directory name",
                options.instance
            )));
        }
        let root = options
            .dir
            .clone()
            .unwrap_or_else(|| config_dir.join("telemetry"));
        create_private_dir_all(&root)?;
        let rotation_off = hard_links_unsupported(&root, link);
        let rotate_at = if rotation_off.is_some() {
            0
        } else {
            options.rotate_mb.saturating_mul(MIB)
        };
        let mut sink = Self {
            root,
            instance: options.instance.clone(),
            staging_seq: 0,
            rotate_at,
            rotation_off,
            open,
            cap_limit: options.max_session_mb.saturating_mul(MIB),
            cap: SessionCap::new(options.max_session_mb.saturating_mul(MIB)),
            keep_sessions: options.keep_sessions,
            retention_done: false,
            writer: None,
            session: None,
            staging_owner: None,
            orphans: Vec::new(),
            spent_staging: None,
            bytes_written: 0,
            unsynced: false,
            #[cfg(test)]
            fail_group_after: None,
            #[cfg(test)]
            in_gap: None,
            #[cfg(test)]
            refuse_sync_thread: None,
        };
        sink.open_staging()?;
        Ok(sink)
    }

    /// [`Self::new`] with every live file opened to write at its cursor, the pin's seam.
    ///
    /// The open a platform without a usable append mode takes, exercised
    /// where the platform has one: a pin through it proves the writes land at
    /// the end without the append mode's help.
    #[cfg(test)]
    fn positioned(options: &FileSinkOptions, config_dir: &Path) -> Result<Self, SinkError> {
        Self::with_rotation_probe(
            options,
            config_dir,
            |from, to| fs::hard_link(from, to),
            open_writable_private,
        )
    }

    /// The session the live file belongs to, once one has been named.
    ///
    /// `None` while the sink is staging: the first rekey has not come, or
    /// failed and left the sink as it was.
    #[must_use]
    pub fn session(&self) -> Option<Uuid> {
        self.session
    }

    /// Why rotation is off for this run, when it is.
    ///
    /// `Some` when the root's file system could not carry the link a rotated
    /// part is published by: the sink never rotates, and the binary says the
    /// reason once at configure. `None` while rotation stands.
    #[must_use]
    pub fn rotation_off_reason(&self) -> Option<&str> {
        self.rotation_off.as_deref()
    }

    /// The path of the file being written now, for a pin.
    ///
    /// The staging file while the sink stages, and the session's own once
    /// adopted — a pin reads what landed before any session was known, or
    /// judges the staging file's time. `None` with no file open.
    #[cfg(test)]
    fn staging_path(&self) -> Option<PathBuf> {
        self.writer.as_ref().map(|current| current.path.clone())
    }

    /// The directory `session`'s records live in: `<root>/<session id>`.
    ///
    /// The same spelling the reader uses and the retention keeps, so the
    /// three agree by construction. It is `rekey` that moves the staged
    /// file here; this only computes the path, and never touches the disk.
    #[must_use]
    pub fn session_dir(&self, session: Uuid) -> PathBuf {
        self.root.join(session.to_string())
    }

    /// Where this process stages records until a session is known.
    ///
    /// `pending/<instance>` for the first staging file of the process, and
    /// `pending/<instance>.<n>` for each one after a session switch, so a
    /// second session in one process never stages into a directory the
    /// first one left behind. The directory does not exist until
    /// `open_staging` makes it.
    fn staging_dir(&self) -> PathBuf {
        let name = if self.staging_seq == 0 {
            self.instance.clone()
        } else {
            format!("{}.{}", self.instance, self.staging_seq)
        };
        self.root.join(PENDING_DIR).join(name)
    }

    /// Make this process's staging directory and open its events file for appending.
    ///
    /// The sink writes there from here on. Called once, from the constructor. A
    /// session switch opens its fresh
    /// staging file through [`Self::fresh_staging`] instead, before it sets
    /// the current file aside.
    ///
    /// # Errors
    ///
    /// [`SinkError::Io`] as [`Self::fresh_staging`] gives it. The sink has
    /// nowhere to write without the file, so the constructor fails rather
    /// than returning a sink that drops.
    fn open_staging(&mut self) -> Result<(), SinkError> {
        let fresh = self.fresh_staging()?;
        self.writer = Some(fresh);
        Ok(())
    }

    /// A fresh staging file in a directory named by `staging_dir`, opened empty for appending.
    ///
    /// The directory is made private to the operator. Nothing in the sink
    /// changes: each call is into a fresh directory,
    /// and `rekey` opens the file for the session it switches to before it
    /// touches the current one, so a failure here leaves the sink exactly
    /// as it was. Nothing is written here — the first line lands with the
    /// first record.
    ///
    /// # Errors
    ///
    /// [`SinkError::Io`] when the staging directory cannot be made or its
    /// file opened; the directory just made goes with the failure, so no
    /// empty staging directory is left behind for a listing to trip on.
    fn fresh_staging(&self) -> Result<SessionFile, SinkError> {
        let dir = self.staging_dir();
        create_private_dir_all(&dir)?;
        let path = dir.join(EVENTS_FILE);
        let file = open_staging_file(&dir, &path, self.open)?;
        Ok(SessionFile {
            dir,
            path,
            writer: BufWriter::new(file),
            bytes: 0,
        })
    }

    /// Move the live file into `session`'s directory, the first time a session is named.
    ///
    /// Two cases. A session directory the disk has never seen gets the
    /// staging directory renamed into place: the file and its bytes move
    /// together, and the open handle follows the inode. A session directory
    /// that exists already — with the session's live file from an earlier
    /// process or run, or with only its rotated parts, the state a crash
    /// inside a rotation leaves and one a rename could not replace — gets
    /// the staged bytes appended to that live file, created or continued,
    /// in order; the staging file is one whole file, since staging never
    /// rotates. That append is
    /// made safe to repeat: the target's prior length is taken first, and a
    /// failure after bytes have landed truncates the file back to it, so a
    /// retry appends once and not twice. In the resumed case the staging
    /// directory is then removed, best effort — one left behind by a
    /// read-only parent costs a stray directory under `pending/` and
    /// nothing else; in the fresh case it has become the session's own and
    /// is left alone. Either way the session becomes the current one, its
    /// existing bytes count toward the rotation and the cap, and the
    /// retention runs once with the live session spared.
    ///
    /// The rename path never reads the staging file back: its length is the
    /// stat's, and the bytes are read only where they are appended. While a
    /// rekey is owed the recorder retries every tick, and a sink that stays
    /// in staging would otherwise re-read a session's content each time.
    ///
    /// # Errors
    ///
    /// [`SinkError::Io`] when the staging file cannot be measured or read
    /// back, the session file cannot be opened, or the append fails — the
    /// file is then restored to its prior length, and the sink is left
    /// staging with no session.
    fn adopt(&mut self, session: Uuid, by: Option<Instant>) -> Result<(), SinkError> {
        let target_dir = self.session_dir(session);
        let target = target_dir.join(EVENTS_FILE);
        let Some(staging_dir) = self.writer.as_ref().map(|current| current.dir.clone()) else {
            return Ok(());
        };
        let staged_len = self.staged_len()?;
        let (prior, resumed) = if target_dir.exists() {
            let staged = self.staged_reader()?;
            let staged: Box<dyn std::io::Read> = match staged {
                Some(file) => Box::new(file),
                None => Box::new(std::io::empty()),
            };
            let (prior, writer) = resume_into(
                &target,
                u64::try_from(staged_len).unwrap_or(u64::MAX),
                staged,
                self.open,
                by,
            )?;
            (prior, Some(writer))
        } else {
            if let Some(deadline) = by
                && Instant::now() >= deadline
            {
                return Err(spent("before the session could be named"));
            }
            fs::rename(&staging_dir, &target_dir)?;
            (0, None)
        };
        let was_resumed = resumed.is_some();
        let parts = parts_bytes(&target_dir).unwrap_or(0);
        self.move_to(target_dir, target, resumed, prior, parts, staged_len);
        self.session = Some(session);
        self.staging_owner = None;
        if was_resumed {
            drop(fs::remove_dir_all(&staging_dir));
        }
        self.clear_spent_staging();
        self.run_retention();
        Ok(())
    }

    /// The staged records' length in bytes, with the live writer flushed.
    ///
    /// # Errors
    ///
    /// [`SinkError::Io`] when the staging file cannot be flushed or measured.
    fn staged_len(&mut self) -> Result<usize, SinkError> {
        let Some(current) = self.writer.as_mut() else {
            return Ok(0);
        };
        current.writer.flush()?;
        let len = fs::metadata(&current.path)?.len();
        Ok(usize::try_from(len).unwrap_or(usize::MAX))
    }

    /// The staged records as a reader over the staging file, the live writer flushed first.
    ///
    /// Streamed into the resumed file, never read whole: a staging file
    /// that grew past the rotation size while adoption was blocked is
    /// copied in bounded buffers.
    ///
    /// # Errors
    ///
    /// [`SinkError::Io`] when the staging file cannot be flushed or opened.
    fn staged_reader(&mut self) -> Result<Option<File>, SinkError> {
        let Some(current) = self.writer.as_mut() else {
            return Ok(None);
        };
        current.writer.flush()?;
        Ok(Some(File::open(&current.path)?))
    }

    /// Point the live file at the session's path with `prior` bytes behind it and `parts` parts.
    ///
    /// Both count toward the cap, and the live bytes toward the rotation. A
    /// fresh session has both zero; a resumed one carries what its file
    /// already held, so the rotation threshold is measured from the live
    /// file's real size and the cap from the session's real use across
    /// every part it ever wrote.
    fn move_to(
        &mut self,
        target_dir: PathBuf,
        target: PathBuf,
        resumed: Option<BufWriter<File>>,
        prior: u64,
        parts: u64,
        staged: usize,
    ) {
        let Some(current) = self.writer.as_mut() else {
            return;
        };
        if let Some(writer) = resumed {
            current.writer = writer;
        }
        current.dir = target_dir;
        current.path = target;
        current.bytes = prior.saturating_add(u64::try_from(staged).unwrap_or(u64::MAX));
        self.cap.add(prior.saturating_add(parts));
    }

    /// Read the session's committed bytes again from its files.
    ///
    /// Under the write lock, before a batch is admitted: two processes
    /// resuming one session append to one file, and a count kept from this
    /// process's own writes alone would admit content past the limit the
    /// other has reached. This process's buffered bytes go to the file
    /// first, so the files' lengths are all that is committed — the
    /// session's parts and its live file — and the batch's own bytes stay
    /// counted as pending beside them.
    ///
    /// # Errors
    ///
    /// The writer's flush, or the live file's metadata.
    fn refresh_cap(&mut self) -> Result<(), SinkError> {
        let Some(current) = self.writer.as_mut() else {
            return Ok(());
        };
        current.writer.flush()?;
        let live = current.writer.get_ref().metadata()?.len();
        match parts_bytes(&current.dir) {
            Some(parts) => self.cap.set_written(parts.saturating_add(live)),
            None => self.cap.withhold(),
        }
        Ok(())
    }

    /// Apply the retention once the live session is known, sparing it.
    ///
    /// Runs on the first rekey only — the open cannot know which session a
    /// resume will name, and deleting it there would lose the history the
    /// resume came for. A second rekey in the same process finds nothing
    /// to do. Nothing under `pending/` is the sink's own by then: its
    /// staging directory has been renamed into the session's or removed,
    /// so the reclamation needs nothing spared.
    fn run_retention(&mut self) {
        if self.retention_done {
            return;
        }
        self.retention_done = true;
        if let Some(live) = self.session {
            retain_newest(&self.root, self.keep_sessions, live, SystemTime::now());
        }
    }

    /// Set the current staging file aside for `owner`, for a later rekey.
    ///
    /// The staging directory stays under `pending/` with its records; a
    /// rekey for `owner` makes it current again. The writer is replaced by
    /// the caller right after.
    fn orphan_staging(&mut self, owner: Uuid) {
        if let Some(current) = self.writer.take() {
            self.orphans.push((owner, current.dir));
        }
    }

    /// Remove the empty unnamed staging directory an orphan's adoption left, once an adoption has committed.
    ///
    /// Not the current file's own directory — a take-back may have made it
    /// current again, and then it is cleared without a removal when that
    /// happened. A removal that fails is said at `debug` and left to the
    /// retention.
    fn clear_spent_staging(&mut self) {
        if let Some(dir) = self.spent_staging.take()
            && self
                .writer
                .as_ref()
                .is_none_or(|current| current.dir != dir)
            && let Err(error) = fs::remove_dir_all(&dir)
        {
            tracing::debug!(
                target: "dch::telemetry",
                %error,
                path = %dir.display(),
                "an empty unnamed staging directory an orphan's adoption left could not be removed"
            );
        }
    }

    /// Make the staging file set aside for `session` current again, when one was.
    ///
    /// The file is opened again before anything changes, so `false` — no
    /// staging file was set aside for the session, or its file cannot be
    /// opened now — leaves the sink as it was, and the caller stages
    /// afresh. On `true` the sink is staging with no session: the staging
    /// file current until now is set aside for its own owner first, so no
    /// session's records are lost either way, and a live session's file is
    /// only closed, whole on disk. A staging file for no session in
    /// particular is neither set aside nor dropped: its bytes are carried
    /// into the orphan's file first, under that file's lock and on a fresh
    /// line, so the adoption takes both in order — and a carry that fails
    /// leaves the orphan set aside and the unnamed file current, each as it
    /// was, for the retry. An orphan whose directory the retention has
    /// reclaimed is no input: its entry is dropped as the stale one it is,
    /// and `false` sends the caller to the unnamed file — a file where the
    /// directory should be is the same stale entry. The directory is looked
    /// up for what it is, and a lookup that fails for any other reason is
    /// no stale entry: the rekey fails with the sink as it was, the orphan
    /// still set aside and both inputs kept for the retry. With nothing to
    /// carry the orphan opens before anything changes, an empty unnamed
    /// file's directory included — that goes only once the orphan is in
    /// hand, so a failed open leaves the unnamed file for the caller's
    /// fallback.
    ///
    /// # Errors
    ///
    /// [`SinkError::Io`] when the orphan's directory cannot be looked up,
    /// when the unnamed file cannot be read back or when its bytes cannot
    /// be carried into the orphan's; the sink is then as it was.
    fn take_orphan(&mut self, session: Uuid, by: Option<Instant>) -> Result<Orphan, SinkError> {
        let Some((_, dir)) = self.orphans.iter().find(|(owner, _)| *owner == session) else {
            return Ok(Orphan::None);
        };
        let dir = dir.clone();
        let stale = match fs::metadata(&dir) {
            Ok(meta) => !meta.is_dir(),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => true,
            Err(error) => return Err(SinkError::Io(error.to_string())),
        };
        if stale {
            self.orphans.retain(|(owner, _)| *owner != session);
            return Ok(Orphan::None);
        }
        let path = dir.join(EVENTS_FILE);
        let unnamed = match (self.session, &self.staging_owner, self.writer.as_ref()) {
            (None, None, Some(current)) if current.path != path => {
                Some((current.dir.clone(), current.bytes))
            }
            _ => None,
        };
        if let Some((unnamed_dir, unnamed_bytes)) = &unnamed
            && *unnamed_bytes > 0
        {
            let staged = self.staged_reader()?;
            let staged: Box<dyn std::io::Read> = match staged {
                Some(file) => Box::new(file),
                None => Box::new(std::io::empty()),
            };
            let (_, writer) = resume_into(&path, *unnamed_bytes, staged, self.open, by)?;
            self.orphans.retain(|(owner, _)| *owner != session);
            self.writer = Some(SessionFile {
                dir,
                path: path.clone(),
                writer,
                bytes: fs::metadata(&path).map_or(0, |meta| meta.len()),
            });
            drop(fs::remove_dir_all(unnamed_dir));
            self.spent_staging = None;
            self.session = None;
            self.staging_owner = Some(session);
            return Ok(Orphan::Taken(None));
        }
        let Ok(file) = (self.open)(&path) else {
            return Ok(Orphan::None);
        };
        self.orphans.retain(|(owner, _)| *owner != session);
        match self.staging_owner {
            Some(owner) => self.orphan_staging(owner),
            None => self.writer = None,
        }
        self.session = None;
        let bytes = fs::metadata(&path).map_or(0, |meta| meta.len());
        self.writer = Some(SessionFile {
            dir,
            path,
            writer: BufWriter::new(file),
            bytes,
        });
        self.staging_owner = Some(session);
        Ok(Orphan::Taken(unnamed.map(|(unnamed_dir, _)| unnamed_dir)))
    }

    /// Flush the current file and make it durable, as a switch away from it begins.
    ///
    /// A file left behind — set aside, closed for another session, or
    /// returned to staging for none — is whole on disk from here, and no
    /// longer counts as holding unsynced writes.
    ///
    /// # Errors
    ///
    /// [`SinkError::Io`] when the buffer cannot be written out or the file
    /// synced.
    fn settle_current(&mut self, by: Option<Instant>) -> Result<(), SinkError> {
        let Some(current) = self.writer.as_mut() else {
            return Ok(());
        };
        current.writer.flush()?;
        match by {
            None => {
                current.writer.get_ref().sync_all()?;
            }
            Some(deadline) if self.unsynced => {
                #[cfg(test)]
                let refusal = self.refuse_sync_thread;
                #[cfg(not(test))]
                let refusal: Option<&'static str> = None;
                sync_by(
                    current.writer.get_ref(),
                    &current.path,
                    Some(deadline),
                    "rekey",
                    refusal,
                )?;
            }
            Some(_) => {}
        }
        self.unsynced = false;
        Ok(())
    }

    /// Return to a fresh staging file for no session in particular.
    ///
    /// What a rekey to no session asks: the session adopted ahead of a run
    /// did not commit, and the records that follow are stamped with none.
    /// The current file is finished where it is — a session's own, whole on
    /// disk; a staging file a failed adoption left its session's, set aside
    /// for it as any other, so a later rekey for that session takes it back
    /// — and a fresh staging file is opened for whichever session names one
    /// next. A sink already staging for no session changes nothing.
    ///
    /// # Errors
    ///
    /// As [`Self::settle_current`] and then [`Self::switch_to_fresh_staging`]
    /// give them, the sink left as it was.
    fn stage_afresh(&mut self, by: Option<Instant>) -> Result<(), SinkError> {
        if self.session.is_none() && self.staging_owner.is_none() {
            return Ok(());
        }
        self.settle_current(by)?;
        self.switch_to_fresh_staging(None)
    }

    /// Leave the current file for a fresh staging file opened for `owner`.
    ///
    /// The fresh file is opened before anything changes, so a failure
    /// leaves the sink exactly as it was. A staging file the sink was
    /// writing for a session is set aside for it, and a session's own file
    /// only closed, whole on disk; the cap starts over with the new file.
    ///
    /// # Errors
    ///
    /// [`SinkError::Io`] as [`Self::fresh_staging`] gives it, with the sink
    /// as it was.
    fn switch_to_fresh_staging(&mut self, owner: Option<Uuid>) -> Result<(), SinkError> {
        let earlier_seq = self.staging_seq;
        self.staging_seq = self.staging_seq.saturating_add(1);
        let fresh = match self.fresh_staging() {
            Ok(fresh) => fresh,
            Err(error) => {
                self.staging_seq = earlier_seq;
                return Err(error);
            }
        };
        match self.staging_owner {
            Some(owner) => self.orphan_staging(owner),
            None => self.writer = None,
        }
        self.session = None;
        self.writer = Some(fresh);
        self.staging_owner = owner;
        self.cap = SessionCap::new(self.cap_limit);
        Ok(())
    }

    /// Rename the live file to the next part and start a fresh one.
    ///
    /// Called from `write_batch` just before a line would carry the file
    /// past `rotate_mb`; a size of zero never rotates, and neither does a
    /// staging file. The part is
    /// `events.NNNN.jsonl`, one past the highest number already in the
    /// directory, so a resumed session continues its own sequence rather
    /// than starting over; the reader concatenates the parts in that order
    /// and then the live file. The live file is emptied in place, and its
    /// byte count restarts at zero — the session cap's count does not.
    ///
    /// The part's name is claimed rather than assumed: two processes
    /// resuming one session both rotate, and a part named by a listing
    /// alone can be the other's. The live file's bytes are copied into a
    /// private temporary beside the part and synced; the temporary is then
    /// published under the part's name by a link, which fails where the
    /// name is taken — then the next name is tried, the copy made again —
    /// so a numbered part is never a file still being written, and a copy
    /// that fails partway publishes nothing and leaves the live file as it
    /// is. The copy and the tail's read both go through the writer's own
    /// handle, the one that holds the lock: a second open of the path reads
    /// none of the locked bytes where the platform enforces its locks
    /// against every other handle. The live file is emptied in place, and its
    /// byte count restarts at zero — the session cap's count does not — so
    /// every writer's open handle stays on the live file and nothing is
    /// renamed from under it.
    ///
    /// The whole rotation runs under the live file's lock, which the
    /// caller holds: a writer that takes it cannot append between the
    /// tail's read and the emptying, and its line lands in the emptied
    /// file after. One that does not take it is not stopped: whatever it
    /// appended during the copy is kept at the head of the emptied file,
    /// and what it appends in the gap between the tail's read and the
    /// emptying is lost — the one window left, a few microseconds wide.
    /// The part is put on the disk before the emptying begins, so a crash
    /// in between leaves the bytes in both files — the reader,
    /// concatenating parts and then the live file, sees that part twice;
    /// the emptying narrows the window to itself, and cannot close it.
    ///
    /// # Errors
    ///
    /// [`SinkError::Io`] when the directory cannot be listed, the part
    /// cannot be created, filled or synced, or the live file cannot be
    /// emptied;
    /// the line that triggered the rotation is then not written.
    fn rotate(&mut self) -> Result<(), SinkError> {
        #[cfg(test)]
        if let Some(in_gap) = self.in_gap.take() {
            return self.rotate_between(in_gap);
        }
        self.rotate_between(|_| {})
    }

    /// [`Self::rotate`] with `between` run on the live file's path after the part is written.
    ///
    /// It runs after the tail is read and before the live file is emptied — the
    /// pin's seam for the gap, which the lock keeps closed to a writer that
    /// takes it. The caller holds the live file's lock.
    ///
    /// # Errors
    ///
    /// As [`Self::rotate`].
    fn rotate_between(&mut self, between: impl FnOnce(&Path)) -> Result<(), SinkError> {
        self.rotate_with(claim_part, between)
    }

    /// [`Self::rotate_between`] over the `claim` that copies the live file into its part.
    ///
    /// The pin's seam for a copy another writer's line lands in the middle of,
    /// which the tail must keep. `claim` is handed the live file's own handle
    /// and reads it from its first byte to its end.
    ///
    /// # Errors
    ///
    /// As [`Self::rotate`], and as `claim` gives them.
    fn rotate_with(
        &mut self,
        claim: impl FnOnce(&mut File, &Path) -> Result<(PathBuf, u64), SinkError>,
        between: impl FnOnce(&Path),
    ) -> Result<(), SinkError> {
        let Some(current) = self.writer.as_mut() else {
            return Ok(());
        };
        current.writer.flush()?;
        let live = current.writer.get_mut();
        let (_part, copied) = claim(live, &current.dir)?;
        let tail = tail_of(live, copied)?;
        between(&current.path);
        live.set_len(0)?;
        to_end(live)?;
        live.write_all(&tail)?;
        current.bytes = u64::try_from(tail.len()).unwrap_or(u64::MAX);
        Ok(())
    }

    /// One record's line: its JSON and a newline, built before anything is written.
    ///
    /// Its length is known first.
    ///
    /// # Errors
    ///
    /// [`SinkError::Io`] when the record cannot be serialized (it always
    /// can, but the error is carried rather than assumed away).
    fn line_of(record: &Record) -> Result<Vec<u8>, SinkError> {
        let mut line = serde_json::to_vec(record).map_err(|err| SinkError::Io(err.to_string()))?;
        line.push(b'\n');
        Ok(line)
    }

    /// The record as a line, with one payload field left out.
    ///
    /// # Errors
    ///
    /// As [`Self::line_of`]: the copy that does not serialize.
    fn line_without(record: &Record, field: &str) -> Result<Vec<u8>, SinkError> {
        let mut copy = record.clone();
        if let Some(data) = copy.data.as_object_mut() {
            data.remove(field);
        }
        Self::line_of(&copy)
    }

    /// Whether a line of `line_len` bytes rotates the live file first, with `pending` bytes buffered.
    ///
    /// A line that would carry the file past the rotation size rotates
    /// first — the file's bytes and the batch's buffered ones both count,
    /// since the buffered ones land before the line — unless that size is
    /// zero, which never rotates, the file is a staging one, both the file
    /// and the buffer are empty, where a first line larger than the size
    /// lands rather than an empty file being rotated away, or the cap's
    /// last scan could not complete, where the rotation waits with the
    /// scan since naming the next part needs the same directory listing; a
    /// record that exactly fills the file is kept whole.
    fn rotates_before(&self, pending: u64, line_len: u64) -> bool {
        let Some(current) = self.writer.as_ref() else {
            return false;
        };
        let ahead = current.bytes.saturating_add(pending);
        self.session.is_some()
            && self.cap.established()
            && self.rotate_at > 0
            && ahead > 0
            && ahead.saturating_add(line_len) > self.rotate_at
    }

    /// Count a written group: its records committed, its bytes charged.
    ///
    /// The cap reads committed bytes only, so a group that fails and rolls
    /// back charges nothing and a later one is admitted as if it had never
    /// been; a group that was written is charged before the rotation it
    /// triggers is attempted, so a failed rotation cannot hand its records
    /// back for a second writing.
    fn commit_group(&mut self, lines: &mut Vec<Vec<u8>>, pending: &mut u64, committed: &mut usize) {
        self.cap.add(*pending);
        *committed = committed.saturating_add(lines.len());
        *pending = 0;
        lines.clear();
    }

    /// Tighten the sink for a pin.
    ///
    /// The session cap of `cap_bytes`, set as the configuration's own so a
    /// rebuilt cap reads it too, and a rotation at every `rotate_at` bytes.
    #[cfg(test)]
    pub(crate) fn tighten_for_test(&mut self, cap_bytes: u64, rotate_at: u64) {
        self.cap_limit = cap_bytes;
        self.cap = SessionCap::new(cap_bytes);
        self.rotate_at = rotate_at;
    }

    /// Write `lines` to the live file as one step that either holds or is rolled back.
    ///
    /// The lines land through one write, under the lock the caller holds;
    /// when it fails partway the file is set back to the length it had
    /// before — unless another writer appended after the bytes this one
    /// left — so a retried batch appends every line at most once. The
    /// buffer is flushed first, so the file holds nothing the length does
    /// not count.
    ///
    /// # Errors
    ///
    /// The write's own I/O error, after the rollback.
    fn write_group(&mut self, lines: &[Vec<u8>]) -> Result<(), SinkError> {
        let Some(current) = self.writer.as_mut() else {
            return Ok(());
        };
        current.writer.flush()?;
        let mut written = Vec::new();
        for line in lines {
            written.extend_from_slice(line);
        }
        #[cfg(test)]
        let cut = match self.fail_group_after {
            Some(0) => {
                self.fail_group_after = None;
                Some(written.len() / 2)
            }
            Some(left) => {
                self.fail_group_after = Some(left.saturating_sub(1));
                None
            }
            None => None,
        };
        let file = current.writer.get_mut();
        to_end(file)?;
        let prior = file.metadata()?.len();
        let outcome = {
            #[cfg(test)]
            match cut {
                Some(cut) => {
                    file.write_all(&written[..cut])?;
                    Err(std::io::Error::other("the pin's partway failure"))
                }
                None => file.write_all(&written),
            }
            #[cfg(not(test))]
            file.write_all(&written)
        };
        match outcome {
            Ok(()) => {
                let length = u64::try_from(written.len()).unwrap_or(u64::MAX);
                current.bytes = current.bytes.saturating_add(length);
                self.bytes_written = self.bytes_written.saturating_add(length);
                self.unsynced = true;
                Ok(())
            }
            Err(error) => {
                roll_back_to(file, prior);
                Err(error.into())
            }
        }
    }

    /// Put the sink back on the file it held before a switch that did not land ([`HeldBack`]).
    ///
    /// The writer is reopened where it was, through the sink's own opener,
    /// and only then is anything else restored: a file that cannot be
    /// reopened leaves the sink as the failed switch had it — staging for
    /// the session, as a failed adoption without a bound leaves it — with
    /// the staging file the switch set aside still among the orphans. On
    /// the reopening, the orphans return as they stood — a staging file the
    /// switch set aside current again, an orphan's entry back for its retry
    /// — and the key, the ownership and the cap with them; and a replacement
    /// staging file the switch made (`replacement`), empty and no one's now,
    /// is closed and removed, so a listing of pending sessions does not
    /// show it. An orphan's adoption names none: the orphan's file it made
    /// current is the orphan's still, and stays.
    fn take_back(&mut self, held: Option<HeldBack>, replacement: Option<&Path>) {
        let Some(held) = held else {
            return;
        };
        let file = match (self.open)(&held.path) {
            Ok(file) => file,
            Err(error) => {
                tracing::debug!(
                    target: "dch::telemetry",
                    %error,
                    path = %held.path.display(),
                    "the file a bounded switch left could not be taken back; the sink stages on"
                );
                return;
            }
        };
        if let Some(replacement) = replacement
            && replacement != held.dir
            && let Err(error) = fs::remove_dir_all(replacement)
        {
            tracing::debug!(
                target: "dch::telemetry",
                %error,
                path = %replacement.display(),
                "the replacement staging file a failed switch made could not be removed"
            );
        }
        if self.spent_staging.as_ref() == Some(&held.dir) {
            self.spent_staging = None;
        }
        self.orphans = held.orphans;
        self.writer = Some(SessionFile {
            dir: held.dir,
            path: held.path,
            writer: BufWriter::new(file),
            bytes: held.bytes,
        });
        self.session = held.session;
        self.staging_owner = held.staging_owner;
        self.cap = held.cap;
    }

    /// [`Self::rekey`] under a deadline: every sync waits no later than `by`, `None` for none.
    ///
    /// The same steps in the same order, with the device's syncs — the file
    /// set aside as the switch begins, a resumed session's appended bytes —
    /// made on the device's own thread and waited for only until `by`
    /// ([`sync_by`]). A sync the deadline outlives fails the rekey before
    /// the sink has changed: the file set aside stays current, still marked
    /// unsynced, and the caller reads the failure as any rekey's — the
    /// recorder leaves the sink owing what it owed. A file already durable
    /// is not synced again. The unbounded [`Self::rekey`] is the run's own
    /// call; this one is the recorder's exit, whose bound the close must
    /// not outlive.
    ///
    /// # Errors
    ///
    /// As [`Self::rekey`] gives them; and [`SinkError::Io`] when the bound
    /// was spent, or a lock or a sync outlived it, or records were left to
    /// copy that no bound can hold — the sink as it was, the orphan still
    /// set aside, the staged records still staged.
    fn rekey_by(&mut self, session: Option<Uuid>, by: Option<Instant>) -> Result<(), SinkError> {
        let Some(session) = session else {
            return self.stage_afresh(by);
        };
        if self.session == Some(session) {
            return Ok(());
        }
        self.settle_current(by)?;
        let held = by.map(|_| HeldBack::of(self));
        if let Orphan::Taken(aside) = self.take_orphan(session, by)? {
            if aside.is_some() {
                self.spent_staging = aside;
            }
            let staged = self.writer.as_ref().map_or(0, |current| current.bytes);
            self.cap = SessionCap::resumed(self.cap_limit, staged);
            let adopted = self.adopt(session, by);
            if adopted.is_err()
                && let Some(held) = held
            {
                self.take_back(held, None);
            }
            return adopted;
        }
        if self.staging_owner == Some(session)
            || (self.staging_owner.is_none() && self.session.is_none())
        {
            let owner = self.staging_owner;
            self.staging_owner = Some(session);
            let adopted = self.adopt(session, by);
            if adopted.is_err() && by.is_some() {
                self.staging_owner = owner;
            }
            return adopted;
        }
        let Some(deadline) = by else {
            self.switch_to_fresh_staging(Some(session))?;
            return self.adopt(session, by);
        };
        if Instant::now() >= deadline {
            return Err(spent("before the session could be named"));
        }
        let held = HeldBack::of(self);
        self.switch_to_fresh_staging(Some(session))?;
        let replacement = self.writer.as_ref().map(|current| current.dir.clone());
        if let Err(error) = self.adopt(session, Some(deadline)) {
            self.take_back(held, replacement.as_deref());
            return Err(error);
        }
        Ok(())
    }
}

/// What [`FileSink::take_orphan`] answers.
///
/// Read by [`FileSink::rekey_by`] as the branch it is in: no orphan leaves
/// the switch to the staging branches, and a taken one carries the one
/// thing the caller must do once the adoption commits.
#[derive(Debug)]
enum Orphan {
    /// Nothing was set aside for the session, or none could be opened.
    ///
    /// The sink is as it was, and the session's adoption takes the other
    /// paths — the staging file it holds, or a fresh one.
    None,

    /// The orphan is current; the empty unnamed staging directory it left goes once the adoption commits, when there was one.
    ///
    /// Kept on the sink ([`FileSink::spent_staging`]) until any adoption commits,
    /// and never removed before: a deferred or failed adoption puts the sink
    /// back on that unnamed file.
    Taken(Option<PathBuf>),
}

/// The file a sink held before a switch it may have to undo.
///
/// Taken by [`FileSink::rekey_by`] under a bound before a switch — an
/// orphan's adoption, or one to a fresh staging file: the adoption that
/// follows can run out on its lock or its sync, and the sink is then put
/// back on this file ([`FileSink::take_back`]) — the writer reopened where
/// it was, the key and the staging ownership as they stood, the cap with
/// its refusals, the orphans as they stood. Nothing of it is written or
/// closed in the meantime: the switch itself settles the file first.
#[derive(Debug, Clone)]
struct HeldBack {
    /// The file's directory, as the sink spells it.
    ///
    /// A session's own, or a staging one under `pending/`; kept with the
    /// path so the sink taken back reports them as it did.
    dir: PathBuf,

    /// The file's path under it.
    ///
    /// Reopened through the sink's own opener when the sink is taken back.
    path: PathBuf,

    /// The bytes the sink counted in the file.
    ///
    /// The rotation's and the cap's measure, kept as it stood: the file was
    /// settled before the switch, and nothing was written to it since.
    bytes: u64,

    /// The session the sink was keyed to.
    ///
    /// `None` while it staged. Restored as it was, so the recorder's reading
    /// of the key and the sink's own agree again.
    session: Option<Uuid>,

    /// The session the file was staged for, when it was a staging file.
    ///
    /// The switch set that file aside for its session; taking it back takes
    /// it off the orphans again, since it is current once more.
    staging_owner: Option<Uuid>,

    /// The cap as it stood, the session's use and its refusals.
    ///
    /// Kept before the switch, which starts the cap over with the new file:
    /// the session's refusals are neither counted twice nor lost.
    cap: SessionCap,

    /// The staging files set aside for their sessions, as they stood.
    ///
    /// An orphan's adoption takes its entry off the list as it takes the
    /// file; a switch sets a staging file aside and adds one. Both come
    /// back with the file, so a session's records stay findable for the
    /// retry whether the switch made them an orphan or unmade one.
    orphans: Vec<(Uuid, PathBuf)>,
}

impl HeldBack {
    /// What the sink holds now, or `None` with no file open.
    ///
    /// Read before the switch changes anything: the writer stays the sink's
    /// until the switch replaces it.
    fn of(sink: &FileSink) -> Option<Self> {
        let current = sink.writer.as_ref()?;
        Some(Self {
            dir: current.dir.clone(),
            path: current.path.clone(),
            bytes: current.bytes,
            session: sink.session,
            staging_owner: sink.staging_owner,
            cap: sink.cap.clone(),
            orphans: sink.orphans.clone(),
        })
    }
}

impl Sink for FileSink {
    /// The sink's name in records and snapshots: `file`.
    ///
    /// One file sink per recorder is the shape the options describe, so
    /// the name needs no disambiguation; a second would report under the
    /// same key.
    fn name(&self) -> &'static str {
        "file"
    }

    /// Take every kind the policy let through.
    ///
    /// The file is the operator's own disk and the record of the whole run;
    /// the policy has already decided what is recorded, and the session
    /// cap, not this, decides what is refused once a session runs long.
    fn accepts(&self, _kind: Kind) -> bool {
        true
    }

    /// Append a batch, one line per record, rotating before a line would cross `rotate_mb`.
    ///
    /// Each record is serialized to its line before anything is written, so
    /// a record that cannot be serialized fails the batch before any line
    /// of it lands. A record the session cap refuses is counted and skipped
    /// while the rest of the batch is written.
    ///
    /// # Errors
    ///
    /// [`SinkError::Full`] when the session cap refused at least one
    /// record of the batch — naming their positions — everything else
    /// written; [`SinkError::Partial`] when a write failed partway, naming
    /// the records before the failure, which are in the file, the rest left
    /// to the recorder's retry.
    fn write_batch(&mut self, records: &[Record]) -> Result<(), SinkError> {
        let lock = self
            .writer
            .as_ref()
            .map(|current| FileLock::hold(current.writer.get_ref()))
            .transpose()
            .map_err(SinkError::from)?;
        self.refresh_cap()?;
        let mut refused = Vec::new();
        let mut lines: Vec<Vec<u8>> = Vec::new();
        let mut pending = 0_u64;
        let mut committed = 0_usize;
        let mut failure: Option<SinkError> = None;
        for (position, record) in records.iter().enumerate() {
            if !self.cap.admits_record(record, pending) {
                self.cap.refuse();
                refused.push(position);
                continue;
            }
            let capped_end = record.kind == Kind::RunEnd && !self.cap.has_room(pending);
            let line = match if capped_end {
                Self::line_without(record, "unfinished_input")
            } else {
                Self::line_of(record)
            } {
                Ok(line) => line,
                Err(error) => {
                    failure = Some(error);
                    break;
                }
            };
            let length = u64::try_from(line.len()).unwrap_or(u64::MAX);
            if self.rotates_before(pending, length) {
                if let Err(error) = self.write_group(&lines) {
                    failure = Some(error);
                    break;
                }
                self.commit_group(&mut lines, &mut pending, &mut committed);
                if let Err(error) = self.rotate() {
                    failure = Some(error);
                    break;
                }
            }
            lines.push(line);
            pending = pending.saturating_add(length);
        }
        if failure.is_none()
            && !lines.is_empty()
            && let Err(error) = self.write_group(&lines)
        {
            failure = Some(error);
        }
        if failure.is_none() && !lines.is_empty() {
            self.commit_group(&mut lines, &mut pending, &mut committed);
        }
        drop(lock);
        if let Some(error) = failure {
            return Err(SinkError::Partial {
                written: committed,
                refused,
                error: error.to_string(),
            });
        }
        if refused.is_empty() {
            Ok(())
        } else {
            Err(SinkError::Full(refused))
        }
    }

    /// Push the buffered lines to the file.
    ///
    /// The lines are appended through a `BufWriter`, so until this runs a
    /// reader may see the file one buffer behind; the recorder calls it on
    /// its interval, after a run or turn ends, and before `finish`. Each
    /// flush also touches the file it holds, staging or a session's own:
    /// its time is what the retention reads, and the interval is the tick a
    /// live sink can always be counted on to reach — so a process alive for
    /// longer than the window keeps its directory, and one that died does
    /// not. A session's own file is touched for another process's sake: an
    /// idle TUI on a session older than the window holds the file open, and
    /// a retention that read only its age would delete the directory under
    /// it — the writes still landing in a file no reader could find.
    ///
    /// # Errors
    ///
    /// [`SinkError::Io`] when the buffer cannot be written out.
    fn flush(&mut self) -> Result<(), SinkError> {
        if let Some(current) = self.writer.as_mut() {
            current.writer.flush()?;
            current
                .writer
                .get_ref()
                .set_modified(SystemTime::now())
                .ok();
        }
        Ok(())
    }

    /// Move the live file to the session the recorder learned.
    ///
    /// `None` returns the sink to no session, through `stage_afresh`.
    /// The first id moves the staging file into
    /// the session's directory — or appends to the file a resumed session
    /// already has — and a later, different id finishes the current file
    /// and opens a fresh staging one for the new session, so two sessions
    /// never share a file. An id equal to the current one is a no-op,
    /// which is what every `run.start` of the same session meets.
    ///
    /// The staging file belongs to one session: the one it was opened for,
    /// or, for the process's first, whichever session is named first. A
    /// rekey for that session — the first, one whose adoption failed and
    /// left the sink staging, or one that started again after another
    /// session had its file set aside — makes it current and adopts it with
    /// every record it holds; a rekey for any other session leaves it that
    /// session's and stages afresh, so no session's records are ever
    /// adopted into another's file.
    ///
    /// # Errors
    ///
    /// As `adopt` gives it, after the switch; as `fresh_staging` gives it
    /// before it, which leaves the sink exactly as it was. A failed
    /// adoption leaves the sink staging with no session, the records with
    /// their own session, and the next rekey for it retries. As
    /// `stage_afresh` gives it for no session.
    fn rekey(&mut self, session: Option<Uuid>) -> Result<(), SinkError> {
        self.rekey_by(session, None)
    }

    /// [`Self::rekey`] within `bound`: the exit's last attempt, which the close must not wait out.
    ///
    /// # Errors
    ///
    /// As [`Self::rekey`] gives them; and [`SinkError::Io`] when the bound
    /// ran out before a file could be made durable, with the sink as it was.
    fn rekey_within(
        &mut self,
        session: Option<Uuid>,
        bound: std::time::Duration,
    ) -> Result<(), SinkError> {
        self.rekey_by(session, Instant::now().checked_add(bound))
    }

    /// Where the next write lands: the current file's session, or the session its staging file is for.
    ///
    /// A session's own file answers its session. A staging file a rekey
    /// named — adopted since, or left staging by a failed adoption — answers
    /// that session, since what lands in it is adopted into that session's
    /// file; the process's first staging file, before any session is named,
    /// answers none. The recorder's reading is not consulted: after a failed
    /// adoption it names a session whose file this sink no longer holds.
    fn destination(&self, _keyed: Option<Uuid>) -> Option<Uuid> {
        self.session.or(self.staging_owner)
    }

    /// Flush, and make everything written durable.
    ///
    /// `sync_all` on the file is the sync at the end of the recorder
    /// thread — the sink asks the disk for more than a write here, at
    /// switches and at each rotation besides — and it runs when the cost
    /// no longer competes with the run. The file is left
    /// open: the sink is dropped with the recorder.
    ///
    /// # Errors
    ///
    /// [`SinkError::Io`] when the buffer cannot be written or the file
    /// synced.
    fn finish(&mut self) -> Result<(), SinkError> {
        if let Some(current) = self.writer.as_mut() {
            current.writer.flush()?;
            current.writer.get_ref().sync_all()?;
            self.unsynced = false;
        }
        Ok(())
    }

    /// Flush what is buffered; sync on the device's own thread, under the bound.
    ///
    /// A sync is the device's to take as long as it takes, and the
    /// recorder calls this with what remains of its shutdown bound — zero,
    /// once the deadline has passed. The buffered lines still go out, which
    /// is the write's own cost; the sync is skipped when nothing is left to
    /// spend on it, and otherwise runs on a thread of its own that the
    /// finish waits for only until the bound runs out: a stalled device
    /// cannot hold the recorder's thread past the budget the run was
    /// promised, and a sync the bound outlived is reported as unconfirmed,
    /// the file left marked unsynced for a later finish to make durable.
    /// A thread the OS refuses is that same unconfirmed answer, never a
    /// panic: the file stays marked unsynced, and a later finish makes it
    /// durable. The bound is one budget for the whole call: the flush, the
    /// thread's start and the wait all spend it, so the finish answers no
    /// later than `bound` after its entry.
    ///
    /// # Errors
    ///
    /// [`SinkError::Io`] when the buffer cannot be written, when the file
    /// cannot be synced, when the bound ran out before the sync answered,
    /// or when the sync's thread could not be started.
    fn finish_within(&mut self, bound: std::time::Duration) -> Result<(), SinkError> {
        let entered = std::time::Instant::now();
        let deadline = entered.checked_add(bound);
        if let Some(current) = self.writer.as_mut() {
            current.writer.flush()?;
            if bound.is_zero() {
                if self.unsynced {
                    return Err(SinkError::Io(
                        "the finish's budget was spent before the file could be made durable"
                            .to_string(),
                    ));
                }
                return Ok(());
            }
            #[cfg(test)]
            let refusal = self.refuse_sync_thread;
            #[cfg(not(test))]
            let refusal: Option<&'static str> = None;
            sync_by(
                current.writer.get_ref(),
                &current.path,
                Some(deadline.unwrap_or_else(Instant::now)),
                "finish",
                refusal,
            )?;
            self.unsynced = false;
        }
        Ok(())
    }

    /// The content records the session cap has refused.
    ///
    /// Counted since the current session began, so a new session starts
    /// from zero with the cap itself; the recorder reports the difference
    /// from one drop report to the next.
    fn refused(&self) -> u64 {
        self.cap.refused()
    }

    /// Everything this sink has written, the envelopes included.
    ///
    /// Counted line by line as written, across sessions and rotated parts;
    /// the metrics snapshot reports it under the sink's name.
    fn bytes_written(&self) -> u64 {
        self.bytes_written
    }
}

/// Make `file` durable on the device's own thread, waiting no later than `deadline`.
///
/// A sync is the device's to take as long as it takes, and the sink asks
/// for one where a bound stands — the finish, the exit's last rekey — with
/// `None` where none does: then the sync is the caller's own wait. Under a
/// deadline the sync runs on a thread of its own and the caller waits for it
/// only until then: a stalled device cannot hold the recorder's thread past
/// the budget the run was promised, and a sync the deadline outlived is
/// answered unconfirmed — the error says so, and names `what` asked — with
/// nothing undone: the thread goes on and makes the file durable in its own
/// time. A thread the OS refuses is that same unconfirmed answer, never a
/// panic. Under `cfg(test)`, a park queued for `path` is slept before the
/// sync — on the thread, or by the caller where no deadline stands — and
/// `refusal` stands in for an OS that refuses the thread.
///
/// # Errors
///
/// The sync's own; the thread's refusal; or the deadline outlived, said so
/// in the error's words.
fn sync_by(
    file: &File,
    #[cfg(test)] path: &Path,
    #[cfg(not(test))] _path: &Path,
    deadline: Option<Instant>,
    what: &'static str,
    #[cfg(test)] refusal: Option<&'static str>,
    #[cfg(not(test))] _refusal: Option<&'static str>,
) -> std::io::Result<()> {
    #[cfg(test)]
    let park = SYNC_PARK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .extract_if(.., |(parked, _)| *parked == path)
        .next()
        .map(|(_, park)| park);
    let Some(deadline) = deadline else {
        #[cfg(test)]
        if let Some(park) = park {
            std::thread::sleep(park);
        }
        return file.sync_all();
    };
    let handle = file.try_clone()?;
    let (done, answered) = std::sync::mpsc::channel::<std::io::Result<()>>();
    #[cfg(not(test))]
    let refusal: Option<&'static str> = None;
    let started = match refusal {
        Some(refusal) => Err(std::io::Error::other(refusal)),
        None => start_finish_thread(move || {
            #[cfg(test)]
            if let Some(park) = park {
                std::thread::sleep(park);
            }
            let _sent = done.send(handle.sync_all());
        }),
    };
    if let Err(error) = started {
        return Err(std::io::Error::other(format!(
            "the file's sync could not be started: {error}; its durability is unconfirmed"
        )));
    }
    let remaining = deadline.saturating_duration_since(Instant::now());
    match answered.recv_timeout(remaining) {
        Ok(result) => result,
        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => Err(std::io::Error::new(
            std::io::ErrorKind::TimedOut,
            format!(
                "the {what}'s budget ran out before the file was made durable; \
                 its durability is unconfirmed"
            ),
        )),
        Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => Err(std::io::Error::other(
            "the sync ended without a word on the file's durability",
        )),
    }
}

/// Start the finish's sync thread, as the OS allows.
///
/// `Builder::spawn`, never `thread::spawn`: a refused thread is an answer
/// the finish turns into an unconfirmed durability, where a panicking spawn
/// would unwind the recorder's thread inside its finish.
///
/// # Errors
///
/// The OS's reason when it refuses the thread, with nothing started.
fn start_finish_thread(
    body: impl FnOnce() + Send + 'static,
) -> std::io::Result<std::thread::JoinHandle<()>> {
    std::thread::Builder::new()
        .name("dch-telemetry-sync".to_string())
        .spawn(body)
}

impl From<std::io::Error> for SinkError {
    /// Carry an I/O error's own words into a sink error.
    ///
    /// The text is the OS's, kept whole, so the `telemetry.sink` record a
    /// failure produces says what the disk or the network said.
    fn from(err: std::io::Error) -> Self {
        Self::Io(err.to_string())
    }
}

/// Append the staged bytes to a resumed session's file, on a fresh line.
///
/// The file is rolled back to its prior length if the append fails partway.
/// The target's last byte is read first: a hard crash mid-flush can leave
/// a partial trailing line, and a newline is put down before the staged
/// bytes unless the file already ends on one, so every staged line still
/// parses — the partial line above it stays, unparsable, for a reader to
/// skip. The prior length is the file's before that newline, so a rollback
/// removes both. A file the directory does not hold yet starts at zero. An
/// adoption that appends nothing marks the file written now: the retention
/// reads an old time as another process's session and may remove it.
///
/// The staged bytes are streamed from `staged` in bounded buffers, never
/// read whole, and the whole step runs under the file's lock: another
/// writer of the same file waits for it, so the rollback's length is this
/// adoption's alone to restore.
///
/// # Errors
///
/// [`SinkError::Io`] when the file cannot be opened, written or synced;
/// after a failed write the file is set back to its prior length — unless
/// another writer appended after the bytes this one left, which are then
/// kept, said at `warn`. A rollback that itself fails is logged and leaves
/// the partial bytes, which the next adoption's line check keeps from
/// gluing to a staged record.
fn resume_into(
    target: &Path,
    staged_bytes: u64,
    staged: impl std::io::Read,
    open: fn(&Path) -> std::io::Result<File>,
    by: Option<Instant>,
) -> Result<(u64, BufWriter<File>), SinkError> {
    let mut staged = staged;
    resume_into_with(
        target,
        staged_bytes,
        &mut staged,
        open,
        |file, staged| append_and_sync(file, staged, target, by),
        by,
    )
}

/// The rekey's answer when its bound is spent: the step it refused, named.
///
/// One spelling for every step a bound can run out before — naming the
/// session, copying the staged records, making the file durable, taking its
/// lock — so a pin and a reader of the error can tell which one, and the
/// sink's state can be read against it.
fn spent(before: &'static str) -> SinkError {
    SinkError::Io(format!("the rekey's budget was spent {before}"))
}

/// [`resume_into`] over the live file's `open` and an `append` the caller names, answering the bytes it copied.
///
/// The production `append` copies and syncs; a test's fails partway, so
/// the rollback after a partial write is reached by a pin.
///
/// Under a bound (`by`), the one step that cannot be bounded is not begun:
/// the copy of the staged records is a write the device may keep as long as
/// it likes, and its rollback would be one too — so with records to copy
/// the adoption is deferred, and the staged records stay where they are,
/// for the run's own unbounded rekey, or in the staging file after it —
/// which the next run does not adopt: that run opens a staging directory of
/// its own and starts with no orphans, so records left there stay readable
/// only through an explicit pending-session reference, until the retention
/// removes them. A repair of the target's torn last line is a write under the
/// same rule, deferred with the copy. A lock and a sync are asked within the
/// bound, and nothing is written to the target on the recorder's stopping
/// thread: a bounded failure that made no write is not truncated either.
/// The target's time is marked as the ordinary adoption marks it — a
/// metadata call, not a write — so the retention spares a session even an
/// empty bounded adoption confirmed.
///
/// # Errors
///
/// [`SinkError::Io`] when `staged_bytes` is not zero under a bound; as for
/// [`resume_into`] otherwise — the target's stat, the open,
/// the lock, the leading newline or the `append`; after a failed `append`
/// the file is set back to its prior length unless another writer appended
/// after the bytes this one left.
fn resume_into_with(
    target: &Path,
    staged_bytes: u64,
    staged: &mut dyn std::io::Read,
    open: fn(&Path) -> std::io::Result<File>,
    append: impl FnOnce(&mut File, &mut dyn std::io::Read) -> std::io::Result<u64>,
    by: Option<Instant>,
) -> Result<(u64, BufWriter<File>), SinkError> {
    if by.is_some() && staged_bytes > 0 {
        return Err(SinkError::Io(
            "the adoption's copy of the staged records is deferred: no bound holds a copy \
             on the recorder's stopping thread"
                .to_string(),
        ));
    }
    let mut resumed = open(target)?;
    let lock = hold_by(&resumed, by)?;
    if let Some(deadline) = by
        && Instant::now() >= deadline
    {
        return Err(spent("before the staged records could be copied"));
    }
    let prior = resumed.metadata()?.len();
    let newline_first = prior > 0 && !ends_on_newline(&mut resumed)?;
    if newline_first && by.is_some() {
        return Err(SinkError::Io(
            "the adoption's repair of the session file's torn last line is deferred: no bound \
             holds a write on the recorder's stopping thread"
                .to_string(),
        ));
    }
    if newline_first {
        resumed.write_all(b"\n")?;
    }
    let copied = match append(&mut resumed, staged) {
        Ok(copied) => copied,
        Err(error) => {
            if by.is_none() {
                roll_back_to(&mut resumed, prior);
            }
            return Err(error.into());
        }
    };
    if copied == 0
        && !newline_first
        && let Err(error) = resumed.set_modified(SystemTime::now())
    {
        tracing::debug!(
            target: "dch::telemetry",
            %error,
            path = %target.display(),
            "a resumed adoption could not mark the session file recent"
        );
    }
    drop(lock);
    Ok((prior, BufWriter::new(resumed)))
}

/// How often a bounded lock is asked for again while another holder has it.
///
/// Short enough that a lock released inside the bound is taken on the
/// moment, long enough not to spin on a holder that means to keep it: five
/// milliseconds, as the finish waits on its sync.
const LOCK_POLL: Duration = Duration::from_millis(5);

/// Hold a clone of `file`'s lock, waiting until it is free — no later than `by`, where a bound stands.
///
/// Another writer may hold the resumed session's file for as long as it
/// likes; a rekey under a bound ([`FileSink::rekey_by`]) asks for the lock
/// again every few milliseconds until it has it or the bound runs out,
/// rather than blocking ahead of the deadline-aware steps it was to
/// bound. An ordinary rekey keeps the blocking wait.
///
/// # Errors
///
/// The clone's or the lock's own I/O error, with nothing held; or the
/// bound outlived while another holder had the lock.
fn hold_by(file: &File, by: Option<Instant>) -> std::io::Result<FileLock> {
    let Some(deadline) = by else {
        return FileLock::hold(file);
    };
    loop {
        if let Some(lock) = FileLock::try_hold(file)? {
            return Ok(lock);
        }
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "the rekey's budget ran out before the session's file could be locked",
            ));
        }
        std::thread::sleep(LOCK_POLL.min(left));
    }
}

/// Copy `staged` into the file and make it durable, as one step that either holds or rolls back.
///
/// # Errors
///
/// The copy's or the sync's own I/O error, with nothing rolled back here —
/// `resume_into` does that.
fn append_and_sync(
    file: &mut File,
    staged: &mut dyn std::io::Read,
    path: &Path,
    by: Option<Instant>,
) -> std::io::Result<u64> {
    let copied = std::io::copy(staged, file)?;
    match by {
        None => file.sync_all()?,
        Some(deadline) => sync_by(file, path, Some(deadline), "rekey", None)?,
    }
    Ok(copied)
}

/// Whether the file's last byte is a newline, read from its end.
///
/// Read through the appender's own handle, the one the adoption holds the
/// lock on: a second open could read no byte the lock covers where the
/// platform enforces its locks against every other handle. The read leaves
/// the cursor at the file's end, where the newline and the append that
/// follow land under either open.
///
/// # Errors
///
/// The OS error behind a file that cannot be sought or read.
fn ends_on_newline(file: &mut File) -> std::io::Result<bool> {
    let mut last = [0_u8; 1];
    file.seek(SeekFrom::End(-1))?;
    file.read_exact(&mut last)?;
    Ok(last.first().is_some_and(|byte| *byte == b'\n'))
}

/// Whether `name` can be one directory under `pending/`.
///
/// A non-empty single path component: neither path separator, and neither
/// of the two names that would not stay under the root.
///
/// Both separators are refused on every platform, so a name is one
/// directory wherever the sink runs; the name is the binary's own,
/// spelled from the pid and the start time.
fn is_directory_name(name: &str) -> bool {
    !name.is_empty() && name != "." && name != ".." && !name.contains(['/', '\\'])
}

/// Whether the root's file system cannot carry the hard link a rotation
/// publishes a part by, with the reason when it cannot.
///
/// The probe lives in a directory of its own under the root, named by a
/// fresh id and made private: nothing else stands in it, so neither of its
/// two names is ever a file to remove first, and the link is made between
/// two files the probe alone created. The directory is removed afterwards,
/// whatever the link answered — nothing of the probe stays in the root.
/// `link` is the call, a parameter so a pin can refuse it. `Some` when the
/// link fails, and when the probe's directory or file cannot be made — a
/// root that cannot hold a probe is not one to trust with a part; the
/// reason names the call and the system's words, never a session's file.
fn hard_links_unsupported(
    root: &Path,
    link: fn(&Path, &Path) -> std::io::Result<()>,
) -> Option<String> {
    let probe = root.join(format!(".hard-link-probe-{}", Uuid::new_v4()));
    if let Err(error) = create_private_dir_all(&probe) {
        return Some(format!(
            "a probe directory could not be made in the telemetry directory: {error}"
        ));
    }
    let outcome = probe_the_link(&probe, link);
    drop(fs::remove_dir_all(&probe));
    outcome
}

/// Make the probe's two files in `dir` and link one under the other.
///
/// The file is created new under a name the probe's directory holds for it
/// alone, so a file that already stands there is refused rather than
/// replaced, and rotation is switched off for a root that cannot carry the
/// probe. `None` when the link was made.
fn probe_the_link(dir: &Path, link: fn(&Path, &Path) -> std::io::Result<()>) -> Option<String> {
    let probe = dir.join("probe");
    let linked = dir.join("probe.link");
    if let Err(error) = create_new_private(&probe) {
        return Some(format!(
            "a probe file could not be made in the telemetry directory: {error}"
        ));
    }
    link(&probe, &linked).err().map(|error| {
        format!(
            "the directory's file system does not carry the link a rotated part is published by: {error}"
        )
    })
}

/// The bytes of the rotated parts under `dir`, a resumed session's earlier writing.
///
/// `None` when the sum cannot be complete: a directory that cannot be
/// listed, or a part whose size cannot be read — each said at `debug` —
/// makes the reading no measure of the session. The cap is a bound on what
/// a session may still write, so an incomplete sum is never taken for the
/// whole; the caller decides what an incomplete scan means for it, and
/// the cap withholds content under one.
fn parts_bytes(dir: &Path) -> Option<u64> {
    parts_bytes_with(dir, |_| {})
}

/// [`parts_bytes`] over a hook run between the listing and each part's reading.
///
/// The pin's seam: a part is removed under the listing in that gap, the
/// reading failure a sink on a faulted device sees, logged at the sink's
/// fault target and answered as an incomplete scan.
pub(crate) fn parts_bytes_with(dir: &Path, mut between: impl FnMut(&Path)) -> Option<u64> {
    let entries = fs::read_dir(dir).ok()?;
    let mut total = 0_u64;
    for entry in entries {
        let entry = entry.ok()?;
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if !(name.starts_with("events.") && name.ends_with(".jsonl") && name != EVENTS_FILE) {
            continue;
        }
        between(&entry.path());
        let len = entry
            .metadata()
            .map_err(|error| {
                tracing::debug!(
                    target: FAULT_LOG_TARGET,
                    %error,
                    path = %entry.path().display(),
                    "a rotated part's size could not be read; the scan is incomplete"
                );
            })
            .ok()?;
        total = total.saturating_add(len.len());
    }
    Some(total)
}

/// Copy `live` into a new part under the next free name in `dir`, claiming the name exclusively.
///
/// `live` is the writer's own handle, the one that holds the lock the
/// rotation runs under: the copy reads it from its first byte and leaves its
/// cursor at its end. The copy lands in a private temporary beside the part
/// and is synced; the temporary is then published under the part's name by a
/// link, which fails with `AlreadyExists` where a rename would replace — so
/// a part another process claimed between the listing and the link sends
/// this to the next name, copied again from the first byte; the listing is
/// taken again each time, since the other's part is in it by then. A
/// numbered part is therefore never a file still being written, and a copy
/// that fails partway publishes nothing. The part is private like the live
/// file, and the answer is its path with the byte count copied. Bounded, so
/// a directory that fills names as fast as they are listed ends in an error
/// rather than a loop.
///
/// # Errors
///
/// [`SinkError::Io`] when the live file cannot be read, a part cannot be
/// created, written or synced, the directory cannot be listed, or every name
/// tried was taken.
fn claim_part(live: &mut File, dir: &Path) -> Result<(PathBuf, u64), SinkError> {
    claim_part_with(live, dir, |_| {})
}

/// [`claim_part`] over a hook run between the listing and the creation.
///
/// The pin's seam: another writer's part is put under the offered name in
/// that gap, the interleave a listing alone cannot see.
///
/// # Errors
///
/// As for [`claim_part`].
fn claim_part_with(
    live: &mut File,
    dir: &Path,
    between: impl FnMut(&Path),
) -> Result<(PathBuf, u64), SinkError> {
    claim_part_copying(live, dir, between, std::io::copy)
}

/// [`claim_part`] over a `between` run in the listing gap and a `copy` of the live file's bytes.
///
/// The pin's seams: another writer's part is put under the offered name
/// in that gap, the interleave a listing alone cannot see, and a copy
/// that fails partway, which must publish nothing. `copy` reads the live
/// file through the writer's own handle.
///
/// # Errors
///
/// As for [`claim_part`].
fn claim_part_copying(
    live: &mut File,
    dir: &Path,
    mut between: impl FnMut(&Path),
    mut copy: impl FnMut(&mut File, &mut File) -> std::io::Result<u64>,
) -> Result<(PathBuf, u64), SinkError> {
    for _ in 0..64 {
        live.rewind()?;
        let part = next_part(dir)?;
        between(&dir.join(&part));
        let published = dir.join(&part);
        let temporary = dir.join(format!(".{part}.copying"));
        drop(fs::remove_file(&temporary));
        let mut out = create_new_private(&temporary)?;
        let copied = match copy(live, &mut out).and_then(|copied| {
            out.sync_all()?;
            Ok(copied)
        }) {
            Ok(copied) => copied,
            Err(error) => {
                drop(fs::remove_file(&temporary));
                return Err(error.into());
            }
        };
        drop(out);
        let published_by = fs::hard_link(&temporary, &published).inspect_err(|_| {
            drop(fs::remove_file(&temporary));
        });
        match published_by {
            Ok(()) => {
                drop(fs::remove_file(&temporary));
                return Ok((published, copied));
            }
            Err(error) if error.kind() != std::io::ErrorKind::AlreadyExists => {
                return Err(error.into());
            }
            Err(_) => {}
        }
    }
    Err(SinkError::Io(
        "64 part names were taken as fast as they were listed".to_string(),
    ))
}

/// The bytes of `live` past its first `copied` ones, as written to the part.
///
/// What another process appended while the copy ran, kept for the emptied
/// live file's head; nothing when the file grew by none. Read through the
/// writer's own handle, which leaves its cursor at the file's end.
///
/// # Errors
///
/// [`SinkError::Io`] when the live file cannot be measured or read past
/// `copied`.
fn tail_of(live: &mut File, copied: u64) -> Result<Vec<u8>, SinkError> {
    let len = live.metadata()?.len();
    if len <= copied {
        return Ok(Vec::new());
    }
    live.seek(SeekFrom::Start(copied))?;
    let mut tail = Vec::new();
    live.read_to_end(&mut tail)?;
    Ok(tail)
}

/// The next rotation part's name in `dir`: one past the highest `events.NNNN.jsonl` there.
///
/// Only names of exactly that shape count, so a stray file beside the
/// parts never changes the sequence; with no part yet, the first is
/// `0001`. The number is four digits wide and grows beyond it rather
/// than failing, so a session that rotates ten thousand times is still
/// ordered correctly.
///
/// # Errors
///
/// [`SinkError::Io`] when the directory cannot be listed.
fn next_part(dir: &Path) -> Result<String, SinkError> {
    let mut highest: Option<u32> = None;
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        if let Some(number) = name
            .strip_prefix("events.")
            .and_then(|rest| rest.strip_suffix(".jsonl"))
            .and_then(|digits| digits.parse::<u32>().ok())
        {
            highest = Some(highest.map_or(number, |seen| seen.max(number)));
        }
    }
    let next = highest.map_or(1, |seen| seen.saturating_add(1));
    Ok(format!("events.{next:04}.jsonl"))
}

/// How long after its last write a session stays spared by the retention.
///
/// A directory written to within this window may be another process's live
/// session — two processes do share one telemetry root — so it is never a
/// candidate, whatever the count; the bound the retention gives is then
/// the `keep` newest plus at most a day's sessions.
///
/// The window is time, not liveness, and a live recorder keeps its session
/// inside it without writing a record: every flush, on the recorder's
/// interval, touches the file it holds. The one process that does not is
/// one suspended for longer than the window, its flushes stopped with it;
/// once `keep` newer sessions exist another process's retention removes
/// its directory, and on resuming it writes into the unlinked file until
/// its next rotation fails.
const RECENT_SESSION: Duration = Duration::from_hours(24);

/// Apply the retention to `root`: keep the `keep` newest sessions other than `live`.
///
/// The rest are deleted and stale staging directories reclaimed, all as
/// well as may be. Newest by the last write to the session's events files, which every
/// append refreshes; the directory's own time would only move on a
/// structural change and would rank a long session by the hour it began.
/// A session written to within [`RECENT_SESSION`] is spared whatever the
/// count, since another process may be writing it, and the live session is
/// spared whatever its age, so resuming a session older than the window
/// keeps its history. Under `pending/`, a staging directory nothing has
/// written to for as long again is removed — a process that died before
/// its first rekey leaves one behind.
///
/// A directory counts as a session, or as a staging directory, only by its
/// signature: it holds an events file. The root is the operator's to point
/// at any directory, and another tool may fill it with directories named
/// like ids; in the root's scan one without an events file is never a
/// candidate and is never touched, however old — under `pending/` the
/// reclamation takes an empty one once the window passes. An entry the sink
/// cannot stat or remove is
/// skipped and noted in the debug log rather than failing the sink: a
/// telemetry directory it cannot tidy is still one it can write to.
fn retain_newest(root: &Path, keep: usize, live: Uuid, now: SystemTime) {
    let mut sessions: Vec<(SystemTime, PathBuf)> = Vec::new();
    let Ok(entries) = fs::read_dir(root) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        let Some(name) = path.file_name().and_then(std::ffi::OsStr::to_str) else {
            continue;
        };
        let Ok(id) = Uuid::parse_str(name) else {
            continue;
        };
        if id == live {
            continue;
        }
        match last_write(&path) {
            Ok(Some(written)) if is_recent(written, now) => {}
            Ok(Some(written)) => sessions.push((written, path)),
            Ok(None) => {}
            Err(error) => {
                tracing::debug!(target: "dch::telemetry", %error, path = %path.display(), "retention skipped a session directory it cannot read");
            }
        }
    }
    sessions.sort_by_key(|entry| std::cmp::Reverse(entry.0));
    for (_, path) in sessions.into_iter().skip(keep) {
        if let Err(error) = fs::remove_dir_all(&path) {
            tracing::debug!(target: "dch::telemetry", %error, path = %path.display(), "retention could not remove a session directory");
        }
    }
    reclaim_stale_pending(&root.join(PENDING_DIR), now);
}

/// The last write into `dir`: the newest of its events files' times, or `None` for none.
///
/// A directory with none is no session of this sink's. The directory's own
/// time is deliberately not consulted: it moves on any
/// structural change, and a directory another tool fills would have one.
///
/// # Errors
///
/// The OS error behind a directory that cannot be listed or a time that
/// cannot be read.
fn last_write(dir: &Path) -> std::io::Result<Option<SystemTime>> {
    let mut newest: Option<SystemTime> = None;
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        if is_events_file(name) {
            let meta = entry.metadata()?;
            if !meta.is_file() {
                continue;
            }
            let written = meta.modified()?;
            newest = Some(newest.map_or(written, |seen| seen.max(written)));
        }
    }
    Ok(newest)
}

/// Whether `name` is an events file: the live `events.jsonl`, or a rotated `events.NNNN.jsonl` part.
///
/// The one signature a directory is a session's, or a staging directory's,
/// by; anything else in it is no business of the sink's.
fn is_events_file(name: &str) -> bool {
    name == EVENTS_FILE
        || name
            .strip_prefix("events.")
            .and_then(|rest| rest.strip_suffix(".jsonl"))
            .is_some_and(|digits| !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()))
}

/// Whether `written` falls inside the recent window ending at `now`.
///
/// A time in the future counts as recent: a clock that moved backwards
/// must not make a live session a candidate.
fn is_recent(written: SystemTime, now: SystemTime) -> bool {
    match now.duration_since(written) {
        Ok(age) => age < RECENT_SESSION,
        Err(_) => true,
    }
}

/// Open the staging file, taking the directory with the failure.
///
/// The directory was made for the file; without the file it is a stray a
/// listing would have to pass over, so a failed open removes it while it is
/// this process's own and still empty. The opener is a parameter so the
/// cleanup is pinned without a failing disk.
///
/// # Errors
///
/// [`SinkError::Io`] with the opener's reason, the directory removed.
fn open_staging_file(
    dir: &Path,
    path: &Path,
    open: impl FnOnce(&Path) -> std::io::Result<File>,
) -> Result<File, SinkError> {
    match open(path) {
        Ok(file) => Ok(file),
        Err(error) => {
            if let Err(removal) = fs::remove_dir(dir) {
                tracing::debug!(target: "dch::telemetry", %removal, path = %dir.display(), "the empty staging directory stayed after its file refused to open");
            }
            Err(error.into())
        }
    }
}

/// Remove every staging directory under `pending` that nothing has written to for the recent window.
///
/// A process that died before its first rekey leaves one behind; one still
/// being written is another process's live staging, and stays — its file is
/// touched at every flush. A directory without an events file is aged by
/// its own time: the process that made it died before the file was opened,
/// and past the window the directory is reclaimed too — only while it is
/// empty, so a directory another tool has put a file in is left alone.
fn reclaim_stale_pending(pending: &Path, now: SystemTime) {
    let Ok(entries) = fs::read_dir(pending) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }

        match last_write(&path) {
            Ok(Some(written)) if is_recent(written, now) => {}
            Ok(Some(_)) => {
                if let Err(error) = fs::remove_dir_all(&path) {
                    tracing::debug!(target: "dch::telemetry", %error, path = %path.display(), "retention could not remove a stale staging directory");
                }
            }
            Ok(None) => {
                let stale = fs::metadata(&path)
                    .and_then(|meta| meta.modified())
                    .is_ok_and(|made| !is_recent(made, now));
                let empty = fs::read_dir(&path).is_ok_and(|mut entries| entries.next().is_none());
                if stale
                    && empty
                    && let Err(error) = fs::remove_dir(&path)
                {
                    tracing::debug!(target: "dch::telemetry", %error, path = %path.display(), "retention could not reclaim an empty staging directory");
                }
            }
            Err(error) => {
                tracing::debug!(target: "dch::telemetry", %error, path = %path.display(), "retention skipped a staging directory it cannot read");
            }
        }
    }
}

/// How long the sync of the file at a path sleeps before it syncs, for a pin.
///
/// A pin that needs a slow device parks its own file here by path; the
/// sync's thread takes the park when it reaches that file, and no other
/// sink's sync is held.
#[cfg(test)]
static SYNC_PARK: std::sync::Mutex<Vec<(std::path::PathBuf, std::time::Duration)>> =
    std::sync::Mutex::new(Vec::new());

/// Park the next sync of the file at `path` for `park` before it syncs.
///
/// Queued by path for any sink's file, on whatever thread syncs it: the
/// first sync of that file — a finish's, a rekey's, bounded or not — takes
/// every park queued for it and sleeps the first, before the sync; taken
/// before the thread is started, so a finish whose thread is refused spends
/// it as well.
#[cfg(test)]
pub(crate) fn park_sync_at(path: &Path, park: std::time::Duration) {
    SYNC_PARK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .push((path.to_path_buf(), park));
}

#[cfg(test)]
mod tests {
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt as _;
    use std::time::{Duration, SystemTime};

    use serde_json::json;

    use super::*;
    use crate::test_support::{SESSION_X, SESSION_Y, SESSION_Z, permission_bits_enforced, record};

    const INSTANCE: &str = "inst-1";

    /// The sink's options with the root fixed to the test's directory.
    ///
    /// Every other field is the default, so a test that needs a
    /// smaller rotation or cap overrides just that one.
    fn options(root: &Path) -> FileSinkOptions {
        FileSinkOptions {
            dir: Some(root.to_path_buf()),
            ..FileSinkOptions::new(INSTANCE.to_string())
        }
    }

    /// The staging directory the first session of the process is written
    /// under.
    ///
    /// Spelled out from the root and the instance name so a test can assert
    /// on it without going through the sink.
    fn staging(root: &Path) -> PathBuf {
        root.join(PENDING_DIR).join(INSTANCE)
    }

    /// The lines of a telemetry file, as written.
    ///
    /// One per record, newline-terminated; the tests compare them whole.
    fn lines(path: &Path) -> Vec<String> {
        std::fs::read_to_string(path)
            .expect("the file reads")
            .lines()
            .map(str::to_owned)
            .collect()
    }

    /// The sequence numbers of a telemetry file's records, in file order.
    ///
    /// Parsed, not matched as text, so a test proves the records read back
    /// as well as land.
    fn seqs(path: &Path) -> Vec<u64> {
        lines(path)
            .iter()
            .map(|line| {
                serde_json::from_str::<Record>(line)
                    .expect("a line parses")
                    .seq
            })
            .collect()
    }

    /// A record carrying a `4 KiB` string, to reach a rotation or cap with
    /// few records.
    ///
    /// Three hundred of them pass a mebibyte, which is the smallest
    /// rotation the options can name.
    fn bulky(seq: u64, kind: Kind) -> Record {
        let mut record = record(seq, kind);
        record.data = json!({ "text": "x".repeat(4_096) });
        record
    }

    #[test]
    fn the_file_follows_the_session_id_of_the_first_run() {
        let dir = tempfile::tempdir().expect("a tempdir");
        let root = dir.path().join("telemetry");
        let mut sink = FileSink::new(&options(&root), dir.path()).expect("the sink opens");
        let staged = staging(&root).join(EVENTS_FILE);
        assert!(staged.exists(), "records start under pending/");
        let mut start = record(1, Kind::RunStart);
        start.data = json!({ "session": SESSION_X.to_string() });
        sink.write_batch(&[start, record(2, Kind::TurnEnd)])
            .expect("written");
        sink.rekey(Some(SESSION_X)).expect("rekeyed");
        sink.finish().expect("finished");
        let file = sink.session_dir(SESSION_X).join(EVENTS_FILE);
        assert_eq!(seqs(&file), [1, 2], "both records, bytes intact");
        assert!(!staging(&root).exists(), "the staging directory is gone");
        assert!(root.join(PENDING_DIR).is_dir(), "pending/ itself stays");
        assert_eq!(
            sink.session_dir(SESSION_X),
            root.join(SESSION_X.to_string()),
            "the session's directory is named by its id"
        );
    }

    #[test]
    fn a_resumed_session_appends_to_its_existing_file() {
        let dir = tempfile::tempdir().expect("a tempdir");
        let root = dir.path().join("telemetry");
        let session_dir = root.join(SESSION_X.to_string());
        create_private_dir_all(&session_dir).expect("the session directory");
        let existing = session_dir.join(EVENTS_FILE);
        let earlier = serde_json::to_string(&record(7, Kind::SessionOpen)).expect("serializes");
        std::fs::write(&existing, format!("{earlier}\n")).expect("the earlier line");
        let mut sink = FileSink::new(&options(&root), dir.path()).expect("the sink opens");
        sink.write_batch(&[record(8, Kind::RunStart)])
            .expect("staged");
        sink.rekey(Some(SESSION_X)).expect("rekeyed");
        sink.write_batch(&[record(9, Kind::TurnEnd)])
            .expect("appended");
        sink.finish().expect("finished");
        assert_eq!(
            seqs(&existing),
            [7, 8, 9],
            "the earlier line first, then the staged ones, in order"
        );
        assert!(
            !staging(&root).join(EVENTS_FILE).exists(),
            "the staging file is gone"
        );
    }

    #[test]
    fn a_second_session_id_opens_a_new_file() {
        let dir = tempfile::tempdir().expect("a tempdir");
        let root = dir.path().join("telemetry");
        let mut sink = FileSink::new(&options(&root), dir.path()).expect("the sink opens");
        sink.rekey(Some(SESSION_X)).expect("rekeyed to X");
        sink.write_batch(&[record(1, Kind::TurnEnd)])
            .expect("written to X");
        sink.rekey(Some(SESSION_Y)).expect("rekeyed to Y");
        sink.write_batch(&[record(2, Kind::TurnEnd)])
            .expect("written to Y");
        sink.finish().expect("finished");
        assert_eq!(
            seqs(&sink.session_dir(SESSION_X).join(EVENTS_FILE)),
            [1],
            "X's file holds X's record"
        );
        assert_eq!(
            seqs(&sink.session_dir(SESSION_Y).join(EVENTS_FILE)),
            [2],
            "and Y's holds Y's"
        );
        assert!(
            !staging(&root).exists(),
            "no staging directory is left behind"
        );
    }

    #[test]
    fn rotation_keeps_the_sequence_across_files() {
        let dir = tempfile::tempdir().expect("a tempdir");
        let root = dir.path().join("telemetry");
        let tiny = FileSinkOptions {
            rotate_mb: 1,
            ..options(&root)
        };
        let mut sink = FileSink::new(&tiny, dir.path()).expect("the sink opens");
        sink.rekey(Some(SESSION_X)).expect("rekeyed");
        let batch: Vec<Record> = (1..=300_u64).map(|seq| bulky(seq, Kind::TurnEnd)).collect();
        sink.write_batch(&batch).expect("written");
        sink.finish().expect("finished");
        let session_dir = sink.session_dir(SESSION_X);
        let first = session_dir.join("events.0001.jsonl");
        let live = session_dir.join(EVENTS_FILE);
        assert!(first.exists(), "a part was rotated out");
        let all: Vec<u64> = [seqs(&first), seqs(&live)].concat();
        assert_eq!(
            all,
            (1..=300).collect::<Vec<u64>>(),
            "contiguous across parts"
        );
        assert_eq!(
            sink.bytes_written(),
            std::fs::metadata(&first).unwrap().len() + std::fs::metadata(&live).unwrap().len(),
            "the lifetime figure is the sum of the files' sizes"
        );
    }

    #[test]
    fn a_rotation_claims_its_part_name_and_never_replaces_a_taken_one() {
        // Two writers on one session: the other process's part lands under
        // the very name this rotation's listing offered, between the
        // listing and the creation — the interleave a rename would turn
        // into a replaced part. The claim fails on the taken name, takes
        // the next, and leaves the other's part byte for byte.
        let dir = tempfile::tempdir().expect("a tempdir");
        let root = dir.path().join("telemetry");
        let session_dir = root.join(SESSION_X.to_string());
        create_private_dir_all(&session_dir).expect("the session directory");
        let live = session_dir.join(EVENTS_FILE);
        let batch: Vec<Record> = (1..=300_u64).map(|seq| bulky(seq, Kind::TurnEnd)).collect();
        let mut text = Vec::new();
        for record in &batch {
            serde_json::to_writer(&mut text, record).expect("serializable");
            text.push(b'\n');
        }
        std::fs::write(&live, &text).expect("a live file past the rotation size");
        let mut handle = open_append_private(&live).expect("the live file's handle");
        let mut claims = 0;
        let (part, copied) = claim_part_with(&mut handle, &session_dir, |offered| {
            claims += 1;
            if claims == 1 {
                std::fs::write(offered, b"the other process's part\n")
                    .expect("the other's part lands first");
            }
        })
        .expect("the claim stands");
        assert_eq!(
            part,
            session_dir.join("events.0002.jsonl"),
            "the next name after the taken one"
        );
        assert_eq!(
            copied,
            text.len() as u64,
            "the live file's bytes, all of them"
        );
        assert_eq!(
            std::fs::read_to_string(session_dir.join("events.0001.jsonl"))
                .expect("the taken part reads"),
            "the other process's part\n",
            "a taken part name is never replaced"
        );
        assert_eq!(
            std::fs::read(&part).expect("the new part reads"),
            text,
            "the part holds the live file's bytes"
        );
        assert_eq!(claims, 2, "one refusal, then the next name");
    }

    #[test]
    fn an_emptied_live_file_keeps_what_another_writer_appended_during_the_copy() {
        // Through the rotation itself: a line that lands after the copy
        // read its fill and before the emptying is the tail the emptying
        // keeps at the head of the live file, so a writer that takes no
        // lock loses no line to a rotation it did not make; the part holds
        // the lines it copied, and nothing else.
        let dir = tempfile::tempdir().expect("a tempdir");
        let root = dir.path().join("telemetry");
        let mut sink = FileSink::new(&options(&root), dir.path()).expect("the sink opens");
        sink.rekey(Some(SESSION_X)).expect("rekeyed");
        sink.write_batch(&[record(1, Kind::TurnEnd), record(2, Kind::TurnEnd)])
            .expect("the live file's lines");
        sink.flush().expect("flushed");
        let live = sink.session_dir(SESSION_X).join(EVENTS_FILE);
        let mut late = std::fs::OpenOptions::new()
            .append(true)
            .open(&live)
            .expect("a writer that takes no lock");
        let late_line = format!(
            "{}\n",
            serde_json::to_string(&record(3, Kind::TurnEnd)).expect("serializes")
        );
        sink.rotate_with(
            |live, dir| {
                claim_part_copying(
                    live,
                    dir,
                    |_| {},
                    |input, out| {
                        let copied = std::io::copy(input, out)?;
                        late.write_all(late_line.as_bytes())
                            .expect("another writer appends after the copy read its fill");
                        Ok(copied)
                    },
                )
            },
            |_| {},
        )
        .expect("the rotation");
        drop(late);
        let session_dir = sink.session_dir(SESSION_X);
        assert_eq!(
            seqs(&session_dir.join("events.0001.jsonl")),
            vec![1, 2],
            "the part holds the lines it copied"
        );
        assert_eq!(
            seqs(&live),
            vec![3],
            "the late line is the tail the emptying keeps"
        );
        sink.write_batch(&[record(4, Kind::TurnEnd)])
            .expect("written after the rotation");
        sink.flush().expect("flushed");
        assert_eq!(
            seqs(&live),
            vec![3, 4],
            "the live file goes on from the tail, its count restarted"
        );
    }

    #[test]
    fn a_directory_named_like_an_events_file_is_no_evidence_of_a_session() {
        // Retention reads a session's age from its events files; a
        // directory that merely carries the name is no file of records,
        // and an old one beside other contents must not mark the session
        // for deletion on the strength of its name.
        let dir = tempfile::tempdir().expect("a tempdir");
        let session = dir.path().join(SESSION_X.to_string());
        std::fs::create_dir_all(session.join(EVENTS_FILE)).expect("a directory by the name");
        assert!(
            last_write(&session).expect("lists").is_none(),
            "no events file here"
        );
        std::fs::write(session.join("events.0001.jsonl"), "x\n").expect("a part");
        assert!(
            last_write(&session).expect("lists").is_some(),
            "a regular file by the name is the evidence"
        );
    }

    #[test]
    fn retention_keeps_the_newest_sessions_only() {
        let dir = tempfile::tempdir().expect("a tempdir");
        let root = dir.path().join("telemetry");
        create_private_dir_all(&root.join(PENDING_DIR).join("older-instance")).expect("pending");
        std::fs::write(
            root.join(PENDING_DIR)
                .join("older-instance")
                .join(EVENTS_FILE),
            b"x\n",
        )
        .expect("a staged file");
        create_private_dir_all(&root.join("not-a-session")).expect("a stray directory");
        // Beyond the recent window, so every one of them is a candidate.
        let base = SystemTime::now() - Duration::from_hours(72);
        let ids: Vec<Uuid> = (0..6_u128).map(|i| Uuid::from_u128(0x1000 + i)).collect();
        for (index, id) in ids.iter().enumerate() {
            let path = root.join(id.to_string());
            create_private_dir_all(&path).expect("a session directory");
            std::fs::write(path.join(EVENTS_FILE), b"{}\n").expect("a file inside");
            let when = base + Duration::from_secs(60 * 60 * u64::try_from(index).unwrap_or(0));
            File::open(path.join(EVENTS_FILE))
                .expect("opened")
                .set_modified(when)
                .expect("mtime set");
        }
        let keep_two = FileSinkOptions {
            keep_sessions: 2,
            ..options(&root)
        };
        let mut sink = FileSink::new(&keep_two, dir.path()).expect("the sink opens");
        assert!(
            ids.iter().all(|id| root.join(id.to_string()).exists()),
            "nothing is deleted before a session is named"
        );
        sink.rekey(Some(SESSION_X))
            .expect("the live session is named");
        for (index, id) in ids.iter().enumerate() {
            let exists = root.join(id.to_string()).exists();
            assert_eq!(
                exists,
                index >= 4,
                "session {index} ({id}) kept only among the two newest"
            );
        }
        assert!(
            root.join(PENDING_DIR)
                .join("older-instance")
                .join(EVENTS_FILE)
                .exists(),
            "pending/ untouched"
        );
        assert!(
            root.join("not-a-session").exists(),
            "a directory not named like a session is left alone"
        );
    }

    #[test]
    fn the_session_cap_refuses_content_and_keeps_metadata() {
        let dir = tempfile::tempdir().expect("a tempdir");
        let root = dir.path().join("telemetry");
        let capped = FileSinkOptions {
            max_session_mb: 1,
            ..options(&root)
        };
        let mut sink = FileSink::new(&capped, dir.path()).expect("the sink opens");
        sink.rekey(Some(SESSION_X)).expect("rekeyed");
        let filler: Vec<Record> = (1..=300_u64).map(|seq| bulky(seq, Kind::TurnEnd)).collect();
        sink.write_batch(&filler).expect("under the cap");
        sink.flush().expect("flushed");
        let before = seqs(&sink.session_dir(SESSION_X).join(EVENTS_FILE)).len();
        let result = sink.write_batch(&[bulky(301, Kind::ToolResult), record(302, Kind::TurnEnd)]);
        assert!(
            matches!(&result, Err(SinkError::Full(refused)) if refused == &[0]),
            "the cap is reported, naming the record it refused: {result:?}"
        );
        sink.finish().expect("finished");
        let after = seqs(&sink.session_dir(SESSION_X).join(EVENTS_FILE));
        assert_eq!(
            after,
            (1..=300).chain([302]).collect::<Vec<u64>>(),
            "the field-gated tool.result is refused, turn.end is written"
        );
        assert_eq!(
            before, 300,
            "three hundred records were written before the cap"
        );
        assert_eq!(sink.refused(), 1, "the refusal is counted");
    }

    #[test]
    fn retention_spares_the_resumed_session_however_old() {
        let dir = tempfile::tempdir().expect("a tempdir");
        let root = dir.path().join("telemetry");
        let old = SystemTime::now() - Duration::from_hours(48);
        let mut ids = Vec::new();
        for index in 0..4_u128 {
            let id = Uuid::from_u128(0x2000 + index);
            let path = root.join(id.to_string());
            create_private_dir_all(&path).expect("a session directory");
            std::fs::write(path.join(EVENTS_FILE), b"{}\n").expect("a file inside");
            let when = old + Duration::from_secs(3_600 * u64::try_from(index).unwrap_or(0));
            File::open(path.join(EVENTS_FILE))
                .expect("opened")
                .set_modified(when)
                .expect("mtime set");
            ids.push(id);
        }
        let resumed = ids[0];
        let keep_two = FileSinkOptions {
            keep_sessions: 2,
            ..options(&root)
        };
        let mut sink = FileSink::new(&keep_two, dir.path()).expect("the sink opens");
        sink.rekey(Some(resumed))
            .expect("the old session is resumed");
        assert!(
            root.join(resumed.to_string()).exists(),
            "the live session survives the window"
        );
        assert!(
            root.join(ids[3].to_string()).exists(),
            "the newest other one is kept"
        );
        assert!(
            root.join(ids[2].to_string()).exists(),
            "the second newest is kept"
        );
        assert!(
            !root.join(ids[1].to_string()).exists(),
            "the third newest goes"
        );
    }

    #[test]
    fn a_second_session_gets_its_own_byte_cap() {
        let dir = tempfile::tempdir().expect("a tempdir");
        let root = dir.path().join("telemetry");
        let capped = FileSinkOptions {
            max_session_mb: 1,
            ..options(&root)
        };
        let mut sink = FileSink::new(&capped, dir.path()).expect("the sink opens");
        sink.rekey(Some(SESSION_X)).expect("rekeyed to X");
        let filler: Vec<Record> = (1..=300_u64).map(|seq| bulky(seq, Kind::TurnEnd)).collect();
        sink.write_batch(&filler).expect("under the cap");
        assert!(
            matches!(
                sink.write_batch(&[bulky(301, Kind::ToolResult)]),
                Err(SinkError::Full(_))
            ),
            "X is over its cap"
        );
        assert_eq!(sink.refused(), 1, "the refusal is counted once");
        sink.rekey(Some(SESSION_Y)).expect("rekeyed to Y");
        assert!(
            sink.write_batch(&[bulky(1, Kind::ToolResult)]).is_ok(),
            "Y starts from zero: its first content record is admitted"
        );
        assert_eq!(sink.refused(), 0, "and the refusal count starts over too");
    }

    #[test]
    fn a_resumed_sessions_bytes_count_toward_its_cap() {
        let dir = tempfile::tempdir().expect("a tempdir");
        let root = dir.path().join("telemetry");
        let session_dir = root.join(SESSION_X.to_string());
        create_private_dir_all(&session_dir).expect("the session directory");
        let existing = session_dir.join(EVENTS_FILE);
        std::fs::write(&existing, vec![b'x'; 1024 * 1024 + 16]).expect("a mebibyte already there");
        let capped = FileSinkOptions {
            max_session_mb: 1,
            ..options(&root)
        };
        let mut sink = FileSink::new(&capped, dir.path()).expect("the sink opens");
        sink.rekey(Some(SESSION_X))
            .expect("rekeyed to the resumed session");
        assert!(
            matches!(
                sink.write_batch(&[bulky(1, Kind::ToolResult)]),
                Err(SinkError::Full(_))
            ),
            "the resumed session's earlier bytes count against its cap"
        );
        assert!(
            sink.write_batch(&[record(2, Kind::TurnEnd)]).is_ok(),
            "metadata still flows"
        );
    }

    #[test]
    fn a_second_writers_appends_count_before_the_next_batch_is_admitted() {
        // Two processes resume one session; the first wrote its share and
        // the second appends a mebibyte to the same live file under the
        // lock's turn-taking. The first's own count knows nothing of it,
        // and would admit a batch past the limit. The count is read again
        // from the files before each batch: the other's bytes count, and
        // the content is refused as the session's own would have been.
        use std::io::Write as _;
        let dir = tempfile::tempdir().expect("a tempdir");
        let root = dir.path().join("telemetry");
        let capped = FileSinkOptions {
            max_session_mb: 1,
            ..options(&root)
        };
        let mut sink = FileSink::new(&capped, dir.path()).expect("the sink opens");
        sink.rekey(Some(SESSION_X)).expect("rekeyed");
        sink.write_batch(&[record(1, Kind::TurnEnd)])
            .expect("a first line of its own");
        let live = root.join(SESSION_X.to_string()).join(EVENTS_FILE);
        let mut other = std::fs::OpenOptions::new()
            .append(true)
            .open(&live)
            .expect("the other process opens the live file");
        other
            .write_all(&vec![b'x'; 1024 * 1024])
            .expect("the other process appends a mebibyte");
        drop(other);
        assert!(
            matches!(
                sink.write_batch(&[bulky(2, Kind::ToolResult)]),
                Err(SinkError::Full(_))
            ),
            "the other writer's bytes count against the cap"
        );
        assert_eq!(sink.refused(), 1, "the content record refused once");
        assert!(
            sink.write_batch(&[record(3, Kind::TurnEnd)]).is_ok(),
            "metadata still flows"
        );
    }

    #[test]
    fn a_sync_thread_the_os_refuses_is_answered_unconfirmed_and_leaves_the_file_unsynced() {
        // The thread the finish would sync on is refused: the finish
        // answers an unconfirmed durability instead of panicking, the file
        // stays marked unsynced, and a finish after it syncs as if nothing
        // happened.
        let dir = tempfile::tempdir().expect("a config dir");
        let mut file = FileSinkOptions::new("refused".to_owned());
        file.dir = Some(dir.path().join("telemetry"));
        let mut sink = FileSink::new(&file, dir.path()).expect("the file sink opens");
        let _written = sink.write_batch(&[record(1, Kind::RunStart)]);
        sink.refuse_sync_thread = Some("the pin's refused thread");
        let Err(error) = sink.finish_within(Duration::from_secs(1)) else {
            panic!("a refused thread is not a finish");
        };
        assert!(
            matches!(&error, SinkError::Io(text) if text.contains(
                "could not be started: the pin's refused thread"
            )),
            "the refusal is the answer: {error:?}"
        );
        assert!(sink.unsynced, "the file stays marked unsynced");
        sink.refuse_sync_thread = None;
        sink.finish_within(Duration::from_secs(2))
            .expect("a later finish syncs");
        assert!(!sink.unsynced, "made durable by the finish after");
    }

    #[cfg(unix)]
    #[test]
    fn a_rotation_reads_the_live_file_through_its_own_handle_never_the_path() {
        // The live file is made unreadable through its path — owner-write
        // only — while the sink's handle, open already, still reads it. On a
        // platform that enforces a file's lock against every other handle,
        // the lock the batch holds refuses a second open of the path the
        // same way. The rotation copies the live file's bytes into the part
        // and reads its tail through the handle that holds the lock.
        use std::os::unix::fs::PermissionsExt as _;
        if !permission_bits_enforced() {
            return;
        }
        let dir = tempfile::tempdir().expect("a tempdir");
        let root = dir.path().join("telemetry");
        let mut sink = FileSink::new(&options(&root), dir.path()).expect("the sink opens");
        sink.rekey(Some(SESSION_X)).expect("rekeyed");
        sink.write_batch(&[record(1, Kind::TurnEnd), record(2, Kind::TurnEnd)])
            .expect("the live file's lines");
        sink.flush().expect("flushed");
        let live = sink.session_dir(SESSION_X).join(EVENTS_FILE);
        let before = std::fs::read(&live).expect("read while the path allows it");
        std::fs::set_permissions(&live, std::fs::Permissions::from_mode(0o200))
            .expect("unreadable through its path");
        assert!(
            std::fs::File::open(&live).is_err(),
            "the premise: a fresh read open of the path is refused"
        );
        sink.rotate()
            .expect("the rotation needs no second open of the path");
        std::fs::set_permissions(&live, std::fs::Permissions::from_mode(0o600))
            .expect("readable again");
        assert_eq!(
            std::fs::read(sink.session_dir(SESSION_X).join("events.0001.jsonl"))
                .expect("the part reads"),
            before,
            "the part holds the live file's bytes"
        );
        assert_eq!(
            std::fs::read(&live).expect("the live file reads"),
            Vec::<u8>::new(),
            "and the live file is emptied"
        );
    }

    #[test]
    fn a_positioned_live_file_taken_back_appends_behind_what_it_holds() {
        // The live file is opened to write at its cursor — the open a
        // platform whose append mode cannot change a file's length takes.
        // The first session's adoption fails, its staging file is set aside
        // for a second session, and the first session's next rekey takes it
        // back: a fresh open, its cursor at the start of a file that already
        // holds a line. The write lands behind that line, not over it.
        let dir = tempfile::tempdir().expect("a tempdir");
        let root = dir.path().join("telemetry");
        let mut sink = FileSink::positioned(&options(&root), dir.path()).expect("the sink opens");
        std::fs::create_dir_all(&root).expect("the root");
        std::fs::write(sink.session_dir(SESSION_X), b"not a directory")
            .expect("the session's place is taken");
        assert!(
            sink.rekey(Some(SESSION_X)).is_err(),
            "the first adoption fails, and the sink stays staging"
        );
        sink.write_batch(&[record(1, Kind::TurnEnd)])
            .expect("written into the staging file");
        sink.rekey(Some(SESSION_Y))
            .expect("the second session stages afresh");
        std::fs::remove_file(sink.session_dir(SESSION_X)).expect("the session's place is free");
        sink.rekey(Some(SESSION_X))
            .expect("the first session's staging file is taken back");
        sink.write_batch(&[record(2, Kind::TurnEnd)])
            .expect("written behind the first line");
        assert_eq!(
            seqs(&sink.session_dir(SESSION_X).join(EVENTS_FILE)),
            [1, 2],
            "the line the file held, then the new one"
        );
    }

    #[test]
    fn a_positioned_live_file_emptied_by_a_rotation_holds_its_tail_and_nothing_before_it() {
        // The same rotation through a live file opened to write at its
        // cursor. The emptying leaves the cursor where the old end was, and
        // a tail written there would stand past a hole of nothing: the tail
        // — a line another writer appended during the copy — is the file's
        // first bytes, and the file holds nothing before it.
        let dir = tempfile::tempdir().expect("a tempdir");
        let root = dir.path().join("telemetry");
        let mut sink = FileSink::positioned(&options(&root), dir.path()).expect("the sink opens");
        sink.rekey(Some(SESSION_X)).expect("rekeyed");
        sink.write_batch(&[record(1, Kind::TurnEnd), record(2, Kind::TurnEnd)])
            .expect("the live file's lines");
        sink.flush().expect("flushed");
        let live = sink.session_dir(SESSION_X).join(EVENTS_FILE);
        let mut late = std::fs::OpenOptions::new()
            .append(true)
            .open(&live)
            .expect("a writer that takes no lock");
        let late_line = format!(
            "{}\n",
            serde_json::to_string(&record(3, Kind::TurnEnd)).expect("serializes")
        );
        sink.rotate_with(
            |live, dir| {
                claim_part_copying(
                    live,
                    dir,
                    |_| {},
                    |input, out| {
                        let copied = std::io::copy(input, out)?;
                        late.write_all(late_line.as_bytes())
                            .expect("appended after the copy read its fill");
                        Ok(copied)
                    },
                )
            },
            |_| {},
        )
        .expect("the rotation");
        drop(late);
        assert_eq!(
            std::fs::read(&live).expect("the live file reads"),
            late_line.as_bytes(),
            "the tail at the head, and no hole before it"
        );
        assert_eq!(
            sink.writer.as_ref().map(|current| current.bytes),
            Some(u64::try_from(late_line.len()).expect("a length")),
            "the byte count restarts at the tail's"
        );
    }

    #[test]
    fn a_rekey_to_no_session_finishes_the_session_s_file_and_stages_afresh() {
        // The session's file holds a record of its own. A rekey to no
        // session — the rollback of an adoption that did not commit —
        // finishes that file where it is and opens a fresh staging file: the
        // record after it lands there, for whichever session names one, and
        // the session's file holds nothing of it. A staging file a failed
        // adoption left its session's is set aside the same way, and a later
        // rekey for that session takes it back with its records.
        let dir = tempfile::tempdir().expect("a tempdir");
        let root = dir.path().join("telemetry");
        let mut sink = FileSink::new(&options(&root), dir.path()).expect("the sink opens");
        sink.rekey(Some(SESSION_X)).expect("adopted");
        sink.write_batch(&[record(1, Kind::TurnEnd)])
            .expect("X's record");
        sink.rekey(None).expect("returned to staging");
        assert_eq!(
            sink.destination(None),
            None,
            "no session's file is where the next write lands"
        );
        sink.write_batch(&[record(2, Kind::TurnEnd)])
            .expect("an unnamed record");
        assert_eq!(
            seqs(&sink.session_dir(SESSION_X).join(EVENTS_FILE)),
            [1],
            "X's file, whole, and holding nothing of the unnamed record"
        );
        assert_eq!(
            seqs(&staging(&root).with_extension("1").join(EVENTS_FILE)),
            [2],
            "the fresh staging file, named after the first"
        );
        std::fs::write(sink.session_dir(SESSION_Y), b"not a directory")
            .expect("the session's place is taken");
        assert!(
            sink.rekey(Some(SESSION_Y)).is_err(),
            "Y's adoption fails, and the sink stays staging"
        );
        sink.write_batch(&[record(3, Kind::TurnEnd)])
            .expect("Y's record, into Y's staging");
        assert_eq!(
            sink.destination(None),
            Some(SESSION_Y),
            "the next write lands in Y's staging, wherever the recorder keys it"
        );
        sink.rekey(None).expect("returned to staging again");
        std::fs::remove_file(sink.session_dir(SESSION_Y)).expect("the way cleared");
        sink.rekey(Some(SESSION_Y))
            .expect("Y's staging file is taken back");
        assert_eq!(
            seqs(&sink.session_dir(SESSION_Y).join(EVENTS_FILE)),
            [2, 3],
            "Y's file holds what was staged for Y, the unnamed record with it"
        );
    }

    #[test]
    fn an_orphan_taken_back_carries_the_unnamed_staging_into_the_session() {
        // Y's adoption fails, and the rollback sets Y's staging aside; a
        // record stamped with none lands in the fresh staging file after
        // it. The retry for Y takes the orphan back and carries the unnamed
        // file's bytes into it before the adoption, so Y's file holds both,
        // in order, and the unnamed file goes with its bytes.
        let dir = tempfile::tempdir().expect("a tempdir");
        let root = dir.path().join("telemetry");
        let mut sink = FileSink::new(&options(&root), dir.path()).expect("the sink opens");
        std::fs::write(sink.session_dir(SESSION_Y), b"not a directory")
            .expect("the session's place is taken");
        assert!(
            sink.rekey(Some(SESSION_Y)).is_err(),
            "Y's adoption fails, and the sink stays staging for Y"
        );
        sink.write_batch(&[record(1, Kind::TurnEnd)])
            .expect("Y's record, into Y's staging");
        sink.rekey(None).expect("returned to staging");
        sink.write_batch(&[record(2, Kind::TurnEnd)])
            .expect("an unnamed record, into the fresh staging");
        std::fs::remove_file(sink.session_dir(SESSION_Y)).expect("the way cleared");
        sink.rekey(Some(SESSION_Y))
            .expect("Y's staging file is taken back, the unnamed bytes carried in");
        assert_eq!(
            seqs(&sink.session_dir(SESSION_Y).join(EVENTS_FILE)),
            [1, 2],
            "Y's file holds Y's record, then the unnamed one"
        );
        assert!(
            !root
                .join(PENDING_DIR)
                .join(format!("{INSTANCE}.1"))
                .exists(),
            "the unnamed staging file went into Y's with its bytes"
        );
    }

    /// A sink on Y's staging after a failed adoption, rolled back: Y's
    /// staging set aside as the orphan, a fresh unnamed file current.
    ///
    /// Answers the orphan's path, for a pin that unseats or reclaims it.
    fn orphaned_for_y(root: &Path, dir: &Path) -> (FileSink, PathBuf) {
        let mut sink = FileSink::new(&options(root), dir).expect("the sink opens");
        std::fs::write(sink.session_dir(SESSION_Y), b"not a directory")
            .expect("the session's place is taken");
        assert!(
            sink.rekey(Some(SESSION_Y)).is_err(),
            "Y's adoption fails, and the sink stays staging for Y"
        );
        sink.write_batch(&[record(1, Kind::TurnEnd)])
            .expect("Y's record, into Y's staging");
        let orphan = sink.staging_path().expect("Y's staging file");
        sink.rekey(None).expect("returned to staging");
        (sink, orphan)
    }

    #[test]
    fn an_empty_unnamed_file_stands_for_the_fallback_until_the_orphan_opens() {
        // The fresh unnamed file is empty, and the orphan cannot be opened —
        // a directory sits where its file goes. The unnamed file is not
        // removed before that is known: it stands, and the fallback adopts
        // it as Y's file, empty and whole. Before, its directory went before
        // the open was tried, and the fallback's adoption failed on a path
        // that was gone.
        let dir = tempfile::tempdir().expect("a tempdir");
        let root = dir.path().join("telemetry");
        let (mut sink, orphan) = orphaned_for_y(&root, dir.path());
        std::fs::remove_file(&orphan).expect("the orphan's file goes");
        std::fs::create_dir(&orphan)
            .expect("and a directory takes its place, which cannot be opened as a file");
        std::fs::remove_file(sink.session_dir(SESSION_Y)).expect("the way cleared");
        sink.rekey(Some(SESSION_Y))
            .expect("the orphan cannot open, and the unnamed file is adopted for Y");
        assert_eq!(sink.session(), Some(SESSION_Y));
        assert_eq!(
            seqs(&sink.session_dir(SESSION_Y).join(EVENTS_FILE)),
            Vec::<u64>::new(),
            "Y's file is the empty unnamed file, adopted"
        );
        assert!(
            !root
                .join(PENDING_DIR)
                .join(format!("{INSTANCE}.1"))
                .exists(),
            "and its directory went into Y's with it"
        );
    }

    #[test]
    fn a_reclaimed_orphan_is_a_stale_entry_and_the_unnamed_file_is_adopted() {
        // Another recorder's retention reclaims the orphan's directory while
        // its entry stands, and the unnamed file holds a record. The orphan
        // is confirmed missing — its directory gone — and dropped as the
        // stale entry it is: the unnamed file is adopted for Y with its
        // record.
        let dir = tempfile::tempdir().expect("a tempdir");
        let root = dir.path().join("telemetry");
        let (mut sink, orphan) = orphaned_for_y(&root, dir.path());
        sink.write_batch(&[record(2, Kind::TurnEnd)])
            .expect("an unnamed record, into the fresh staging");
        let reclaimed = orphan
            .parent()
            .expect("the orphan's directory")
            .to_path_buf();
        std::fs::remove_dir_all(&reclaimed).expect("the retention reclaims the orphan's directory");
        std::fs::remove_file(sink.session_dir(SESSION_Y)).expect("the way cleared");
        sink.rekey(Some(SESSION_Y))
            .expect("a stale entry is no input: the unnamed file is adopted for Y");
        assert_eq!(
            seqs(&sink.session_dir(SESSION_Y).join(EVENTS_FILE)),
            [2],
            "Y's file is the unnamed file, with its record"
        );
        assert!(
            !reclaimed.exists(),
            "and the stale entry is gone with its directory"
        );
    }

    #[test]
    fn an_orphan_that_cannot_open_keeps_the_unnamed_file_for_the_retry() {
        // The unnamed file holds a record, and a directory sits where the
        // orphan's file goes. The carry cannot open the orphan, and that is
        // no stale entry: the rekey fails with the sink as it was, the
        // orphan still set aside and the unnamed file still current — and
        // once the way is clear, the carry takes place as ever.
        let dir = tempfile::tempdir().expect("a tempdir");
        let root = dir.path().join("telemetry");
        let (mut sink, orphan) = orphaned_for_y(&root, dir.path());
        sink.write_batch(&[record(2, Kind::TurnEnd)])
            .expect("an unnamed record, into the fresh staging");
        std::fs::remove_file(&orphan).expect("the orphan's file goes");
        std::fs::create_dir(&orphan)
            .expect("and a directory takes its place, which cannot be opened as a file");
        std::fs::remove_file(sink.session_dir(SESSION_Y)).expect("the way cleared");
        assert!(
            sink.rekey(Some(SESSION_Y)).is_err(),
            "the carry fails on the orphan it cannot open"
        );
        assert_eq!(sink.session(), None, "and the sink stays as it was");
        std::fs::remove_dir(&orphan).expect("the way cleared for the orphan too");
        sink.rekey(Some(SESSION_Y))
            .expect("the orphan opens, and the carry takes the unnamed record in");
        assert_eq!(
            seqs(&sink.session_dir(SESSION_Y).join(EVENTS_FILE)),
            [2],
            "Y's file holds the unnamed record, carried in"
        );
    }

    #[test]
    fn an_orphan_whose_directory_cannot_be_looked_up_stays_for_the_retry() {
        // The unnamed file holds a record, and the orphan's entry stands; a
        // regular file sits where the staging directory goes, so the orphan's
        // directory cannot be looked up — not found, not missing, refused.
        // That is no stale entry: the rekey fails with the sink as it was, the
        // orphan still set aside and the unnamed file still current — and
        // once the directory stands again, the carry takes place as ever.
        // Before, the failed lookup read as a missing directory, the entry
        // went as stale, and the retry would have adopted the unnamed file
        // alone, Y's earlier record stranded.
        let dir = tempfile::tempdir().expect("a tempdir");
        let root = dir.path().join("telemetry");
        let (mut sink, orphan) = orphaned_for_y(&root, dir.path());
        sink.write_batch(&[record(2, Kind::TurnEnd)])
            .expect("an unnamed record, into the fresh staging");
        std::fs::remove_file(sink.session_dir(SESSION_Y)).expect("the way cleared");
        let pending = root.join(PENDING_DIR);
        let aside = root.join("pending-aside");
        std::fs::rename(&pending, &aside).expect("the staging directory stands aside");
        std::fs::write(&pending, b"not a directory").expect("and a file takes its place");
        let orphan_dir = orphan.parent().expect("the orphan's directory");
        assert!(
            matches!(std::fs::metadata(orphan_dir), Err(error) if error.kind() != std::io::ErrorKind::NotFound),
            "the premise: the orphan's directory cannot be looked up, and is not missing"
        );
        assert!(
            sink.rekey(Some(SESSION_Y)).is_err(),
            "the lookup fails, and that is no stale entry"
        );
        assert_eq!(sink.session(), None, "and the sink stays as it was");
        assert!(
            sink.orphans.iter().any(|(owner, _)| *owner == SESSION_Y),
            "the orphan is still set aside for Y"
        );
        std::fs::remove_file(&pending).expect("the file goes");
        std::fs::rename(&aside, &pending).expect("and the staging directory stands again");
        sink.rekey(Some(SESSION_Y))
            .expect("the lookup succeeds, and the carry takes the unnamed record in");
        assert_eq!(
            seqs(&sink.session_dir(SESSION_Y).join(EVENTS_FILE)),
            [1, 2],
            "Y's file holds Y's record, then the unnamed one carried in"
        );
    }

    #[test]
    fn a_root_that_cannot_carry_a_link_never_rotates_and_says_why() {
        // The probe at open is refused: rotation is off for the run — a
        // line of any size lands in the same file — and the reason names
        // the link. A root that carries the link keeps the configured size,
        // and neither open leaves a probe file behind.
        let dir = tempfile::tempdir().expect("a config dir");
        let mut file = FileSinkOptions::new("probe".to_owned());
        file.dir = Some(dir.path().join("telemetry"));
        file.rotate_mb = 1;
        let mut refused = FileSink::with_rotation_probe(
            &file,
            dir.path(),
            |_, _| Err(std::io::Error::other("Operation not permitted")),
            live_opener(),
        )
        .expect("the sink opens with rotation off");
        let reason = refused.rotation_off_reason().expect("the reason is kept");
        assert!(
            reason.contains("link"),
            "the reason names the link: {reason}"
        );
        refused
            .rekey(Some(SESSION_X))
            .expect("the staging file is adopted");
        let _written = refused.write_batch(&[record(1, Kind::RunStart)]);
        assert!(
            !refused.rotates_before(0, u64::MAX),
            "a line of any size does not rotate a file rotation is off for"
        );
        let mut carried = FileSink::new(&file, dir.path()).expect("the sink opens");
        assert!(
            carried.rotation_off_reason().is_none(),
            "a root that carries the link keeps rotation"
        );
        carried
            .rekey(Some(SESSION_Y))
            .expect("the staging file is adopted");
        let _written = carried.write_batch(&[record(1, Kind::RunStart)]);
        assert!(
            carried.rotates_before(0, MIB.saturating_add(1)),
            "a line past the configured size rotates it"
        );
        let probes: Vec<String> = std::fs::read_dir(dir.path().join("telemetry"))
            .expect("the root is listed")
            .flatten()
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .filter(|name| name.starts_with(".hard-link-probe"))
            .collect();
        assert!(
            probes.is_empty(),
            "no probe file is left behind: {probes:?}"
        );
    }

    #[test]
    fn the_link_probe_removes_nothing_that_stands_in_the_root() {
        // Two files stand in the root under the names a probe once spelled
        // from the instance. The probe at open makes a directory of its own
        // and removes that alone, the link carried or refused, so both files
        // keep their bytes and nothing of the probe remains beside them.
        let dir = tempfile::tempdir().expect("a config dir");
        let mut file = FileSinkOptions::new("planted".to_owned());
        let root = dir.path().join("telemetry");
        file.dir = Some(root.clone());
        create_private_dir_all(&root).expect("the root is made");
        let planted = [".hard-link-probe-planted", ".hard-link-probe-planted.link"];
        for name in planted {
            std::fs::write(root.join(name), b"an operator's own file").expect("planted");
        }
        let _carried = FileSink::new(&file, dir.path()).expect("the sink opens");
        let refused = FileSink::with_rotation_probe(
            &file,
            dir.path(),
            |_, _| Err(std::io::Error::other("Operation not permitted")),
            live_opener(),
        )
        .expect("the sink opens with rotation off");
        assert!(
            refused.rotation_off_reason().is_some(),
            "the refusal is the probe's own"
        );
        for name in planted {
            assert_eq!(
                std::fs::read_to_string(root.join(name)).ok().as_deref(),
                Some("an operator's own file"),
                "the file under {name} keeps its bytes"
            );
        }
        let mut probes: Vec<String> = std::fs::read_dir(&root)
            .expect("the root is listed")
            .flatten()
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .filter(|name| name.starts_with(".hard-link-probe"))
            .collect();
        probes.sort();
        assert_eq!(probes, planted, "nothing of the probe remains");
    }

    #[cfg(unix)]
    #[test]
    fn a_parts_scan_that_cannot_complete_keeps_the_cap_count_known() {
        // A part of 600 KiB beside a live file of 300: the session is at
        // 900 KiB of a mebibyte's cap. A scan that cannot be completed —
        // the directory no longer lists — must not reset the count to the
        // live file's 300 and admit a batch past the limit: the count from
        // the last complete scan stands, and the batch is refused as it was
        // before the directory closed.
        use std::os::unix::fs::PermissionsExt as _;
        if !permission_bits_enforced() {
            return;
        }
        let dir = tempfile::tempdir().expect("a tempdir");
        let root = dir.path().join("telemetry");
        let mut sink = FileSink::new(&options(&root), dir.path()).expect("the sink opens");
        sink.rekey(Some(SESSION_X)).expect("adopted");
        sink.tighten_for_test(1024 * 1024, 600 * 1024);
        for seq in 1..=150 {
            sink.write_batch(&[bulky(seq, Kind::ToolResult)])
                .expect("written");
        }
        sink.write_batch(
            &(200..=273)
                .map(|seq| bulky(seq, Kind::ToolResult))
                .collect::<Vec<_>>(),
        )
        .expect("written");
        let session = sink.session_dir(SESSION_X);
        let parts: Vec<_> = std::fs::read_dir(&session)
            .expect("lists")
            .map(|entry| entry.expect("an entry").path())
            .filter(|path| {
                path.file_name()
                    .is_some_and(|name| name.to_string_lossy().starts_with("events."))
            })
            .collect();
        assert!(!parts.is_empty(), "a part was rotated: {parts:?}");
        std::fs::set_permissions(&session, std::fs::Permissions::from_mode(0o300))
            .expect("the directory no longer lists");
        let refused = sink.write_batch(
            &(300..=400)
                .map(|seq| bulky(seq, Kind::ToolResult))
                .collect::<Vec<_>>(),
        );
        assert!(
            matches!(refused, Err(SinkError::Full(_))),
            "the known count stands: the batch past the limit is refused"
        );
        std::fs::set_permissions(&session, std::fs::Permissions::from_mode(0o700))
            .expect("listing again");
        sink.write_batch(&[record(600, Kind::TurnEnd)])
            .expect("metadata flows through it all");
    }

    #[test]
    fn a_rekey_under_a_bound_the_sync_outlives_leaves_the_sink_as_it_was() {
        // The file holds unsynced writes and the device holds its sync for
        // ten seconds; the rekey to no session has fifty milliseconds. The
        // sync runs on a thread of its own, the rekey stops waiting at its
        // bound and answers the durability unconfirmed, and nothing has
        // changed: the sink is still on the session's file, the file still
        // marked unsynced, no fresh staging file opened — the caller reads
        // the failure as any rekey's and leaves the sink owing. A file
        // already durable needs no sync at all: under no bound, the return
        // lands at once. Before, the rekey's sync was the caller's own wait.
        let dir = tempfile::tempdir().expect("a tempdir");
        let root = dir.path().join("telemetry");
        let mut sink = FileSink::new(&options(&root), dir.path()).expect("the sink opens");
        sink.rekey(Some(SESSION_X)).expect("adopted");
        sink.write_batch(&[record(1, Kind::RunStart)])
            .expect("written, not yet durable");
        park_sync_at(
            &sink.session_dir(SESSION_X).join(EVENTS_FILE),
            std::time::Duration::from_secs(10),
        );
        let started = std::time::Instant::now();
        let outcome = sink.rekey_within(None, std::time::Duration::from_millis(50));
        let elapsed = started.elapsed();
        assert!(
            matches!(&outcome, Err(SinkError::Io(text)) if text.contains(
                "the rekey's budget ran out before the file was made durable"
            ) && text.contains("unconfirmed")),
            "the bound outlived by the sync: {outcome:?}"
        );
        assert!(
            elapsed < std::time::Duration::from_secs(2),
            "the recorder's thread waits no longer than the bound: {elapsed:?}"
        );
        assert_eq!(sink.session(), Some(SESSION_X), "the sink is as it was");
        assert!(sink.unsynced, "and the file still marked unsynced");
        assert!(
            !root
                .join(PENDING_DIR)
                .join(format!("{INSTANCE}.1"))
                .exists(),
            "no fresh staging file was opened"
        );
        sink.finish().expect("made durable by the unbounded finish");
        sink.rekey_within(None, std::time::Duration::ZERO)
            .expect("a file already durable needs no sync: the return lands under no bound");
        assert_eq!(sink.session(), None, "staging again");
        assert!(
            root.join(PENDING_DIR)
                .join(format!("{INSTANCE}.1"))
                .join(EVENTS_FILE)
                .is_file(),
            "in a fresh staging file"
        );
    }

    #[test]
    fn a_bounded_switch_whose_adoption_runs_out_puts_the_sink_back_on_its_file() {
        // X is adopted, its file durable. Y's session is on the disk from
        // an earlier run, and its file's sync is the device's to hold for
        // ten seconds. The bounded rekey to Y has fifty milliseconds: the
        // append is made, its sync outlives the bound, the append is rolled
        // back — and the sink is back on X's file, its destination X, the
        // next line written there. Before, the sink was left on Y's empty
        // staging file with its destination Y: a close would have been
        // filed into staging for a session whose adoption never landed.
        let dir = tempfile::tempdir().expect("a tempdir");
        let root = dir.path().join("telemetry");
        let mut sink = FileSink::new(&options(&root), dir.path()).expect("the sink opens");
        sink.rekey(Some(SESSION_X)).expect("adopted");
        sink.write_batch(&[record(1, Kind::RunStart)])
            .expect("written");
        sink.finish().expect("durable");
        let y_dir = sink.session_dir(SESSION_Y);
        let y_file = y_dir.join(EVENTS_FILE);
        fs::create_dir_all(&y_dir).expect("Y's directory, from an earlier run");
        let earlier = "{\"seq\":40,\"kind\":\"earlier\"}\n";
        fs::write(&y_file, earlier).expect("Y's file, from an earlier run");
        // With no budget at all the switch is not begun: refused before
        // the replacement is even prepared, the sink where it is.
        let spent = sink.rekey_within(Some(SESSION_Y), std::time::Duration::ZERO);
        assert!(
            matches!(&spent, Err(SinkError::Io(text)) if text.contains(
                "before the session could be named"
            )),
            "a spent budget refuses the switch itself: {spent:?}"
        );
        assert_eq!(sink.session(), Some(SESSION_X), "with the sink as it was");
        park_sync_at(&y_file, std::time::Duration::from_secs(10));
        let started = std::time::Instant::now();
        let outcome = sink.rekey_within(Some(SESSION_Y), std::time::Duration::from_millis(50));
        let elapsed = started.elapsed();
        assert!(
            matches!(&outcome, Err(SinkError::Io(text)) if text.contains(
                "the rekey's budget ran out before the file was made durable"
            )),
            "the append's sync outlived the bound: {outcome:?}"
        );
        assert!(
            elapsed < std::time::Duration::from_secs(2),
            "the sink's thread waits no longer than the bound: {elapsed:?}"
        );
        assert_eq!(sink.session(), Some(SESSION_X), "back on X's file");
        assert_eq!(
            sink.destination(Some(SESSION_X)),
            Some(SESSION_X),
            "and its destination is X again"
        );
        sink.write_batch(&[record(2, Kind::TurnEnd)])
            .expect("written to X's file");
        sink.finish().expect("durable");
        assert_eq!(
            seqs(&sink.session_dir(SESSION_X).join(EVENTS_FILE)),
            [1, 2],
            "X's file takes the line that follows"
        );
        assert!(
            !root
                .join(PENDING_DIR)
                .join(format!("{INSTANCE}.1"))
                .exists(),
            "and the replacement staging file the switch made is gone: a listing of pending sessions shows nothing the sink is not on"
        );
        assert_eq!(
            std::fs::read_to_string(&y_file).expect("Y's file reads"),
            earlier,
            "and Y's file is as the earlier run left it: the append was rolled back"
        );
        sink.rekey(Some(SESSION_Y))
            .expect("with no bound, the switch is made and Y adopted");
        assert_eq!(sink.session(), Some(SESSION_Y));
        let _sent = std::thread::spawn(move || drop(sink));
    }

    #[test]
    fn a_bounded_adoption_with_records_to_copy_is_deferred_and_the_staging_keeps_them() {
        // Records accumulate in the process's staging file while Y's
        // adoption could not be made, and Y's session exists from an
        // earlier run, so adopting them means copying them into Y's file.
        // The bounded rekey to Y is asked at the exit: the lock would be
        // free and the sync bounded, but the copy is a write the device
        // may keep as long as it likes, with a rollback of its own — so
        // the adoption is deferred, at once, and the staged records stay
        // staged, the sink where it was. The run's own unbounded rekey
        // adopts them: Y's file holds every one. Before, the copy ran on
        // the stopping recorder with nothing bounding it.
        let dir = tempfile::tempdir().expect("a tempdir");
        let root = dir.path().join("telemetry");
        let mut sink = FileSink::new(&options(&root), dir.path()).expect("the sink opens");
        let records: Vec<Record> = (1_u64..=3).map(|seq| record(seq, Kind::TurnEnd)).collect();
        sink.write_batch(&records).expect("staged");
        let y_dir = sink.session_dir(SESSION_Y);
        fs::create_dir_all(&y_dir).expect("Y's directory, from an earlier run");
        let y_file = y_dir.join(EVENTS_FILE);
        let mut earlier = serde_json::to_string(&record(40, Kind::RunEnd)).expect("serializes");
        earlier.push('\n');
        fs::write(&y_file, &earlier).expect("Y's file");
        let staging = root.join(PENDING_DIR).join(INSTANCE).join(EVENTS_FILE);
        let started = std::time::Instant::now();
        let outcome = sink.rekey_within(Some(SESSION_Y), std::time::Duration::from_millis(50));
        assert!(
            matches!(&outcome, Err(SinkError::Io(text)) if text.contains("the adoption's copy of the staged records is deferred")),
            "a copy no bound can hold is not begun: {outcome:?}"
        );
        assert!(
            started.elapsed() < std::time::Duration::from_millis(50),
            "and it is refused at once, before the bound is spent on a lock or a sync: {:?}",
            started.elapsed()
        );
        assert_eq!(sink.session(), None, "the sink stages on, as it was");
        assert_eq!(
            seqs(&staging),
            [1, 2, 3],
            "and the staged records are still staged"
        );
        assert_eq!(
            std::fs::read_to_string(&y_file).expect("Y's file reads"),
            earlier,
            "with Y's file as the earlier run left it"
        );
        sink.rekey(Some(SESSION_Y))
            .expect("the run's own rekey copies and adopts");
        assert_eq!(sink.session(), Some(SESSION_Y));
        assert_eq!(
            seqs(&y_file),
            [40, 1, 2, 3],
            "Y's file holds the earlier records and every staged one, in order"
        );
    }

    #[test]
    fn a_bounded_orphan_adoption_that_runs_out_leaves_the_current_file_and_the_orphan() {
        // X is adopted, its file holding a line. Y's staging file was set
        // aside for Y by an earlier switch, empty, and Y's session exists
        // from an earlier run — with its file's lock held by another
        // writer, this thread, until the bounded call has answered. The
        // bounded rekey to Y takes the orphan back and tries Y's file: the
        // lock is never had within the bound. The sink is back on X's file,
        // its destination X, and the orphan is still set aside for Y: the
        // ordinary rekey finds it and adopts, once the lock is free.
        // Before, the early return left the sink on the orphan's file,
        // its destination Y — the close filed into a pending file — and
        // the orphan gone from the list.
        let dir = tempfile::tempdir().expect("a tempdir");
        let root = dir.path().join("telemetry");
        let mut sink = FileSink::new(&options(&root), dir.path()).expect("the sink opens");
        sink.rekey(Some(SESSION_X)).expect("adopted");
        sink.write_batch(&[record(1, Kind::RunStart)])
            .expect("written");
        sink.finish().expect("durable");
        let y_dir = sink.session_dir(SESSION_Y);
        fs::create_dir_all(&y_dir).expect("Y's directory, from an earlier run");
        let y_file = y_dir.join(EVENTS_FILE);
        fs::write(&y_file, "{\"seq\":40,\"kind\":\"earlier\"}\n").expect("Y's file");
        let orphan = root.join(PENDING_DIR).join("orphaned-for-y");
        fs::create_dir_all(&orphan).expect("the orphan's directory");
        fs::write(orphan.join(EVENTS_FILE), "").expect("the orphan's file, empty");
        sink.orphans.push((SESSION_Y, orphan.clone()));
        let other = fs::OpenOptions::new()
            .write(true)
            .open(&y_file)
            .expect("another writer");
        let lock = FileLock::hold(&other).expect("the other writer takes the lock");
        let outcome = sink.rekey_within(Some(SESSION_Y), std::time::Duration::from_millis(50));
        drop(lock);
        drop(other);
        assert!(
            matches!(&outcome, Err(SinkError::Io(text)) if text.contains(
                "before the session's file could be locked"
            )),
            "the lock was never had within the bound: {outcome:?}"
        );
        assert_eq!(sink.session(), Some(SESSION_X), "back on X's file");
        assert_eq!(
            sink.destination(Some(SESSION_X)),
            Some(SESSION_X),
            "and its destination is X again, for the close to be filed into"
        );
        assert!(
            orphan.join(EVENTS_FILE).is_file(),
            "and Y's staging file is still set aside for Y"
        );
        sink.rekey(Some(SESSION_Y))
            .expect("the lock free, the ordinary rekey takes the orphan back and adopts");
        assert_eq!(sink.session(), Some(SESSION_Y));
    }

    #[test]
    fn a_spent_budget_names_no_fresh_session() {
        // X is adopted; Y has no directory yet, so adopting it is a rename
        // of the staging directory — the commit. With no budget at all the
        // switch is refused before the replacement is even prepared: X
        // stays current, no directory is named for Y, and no staging file
        // is made for it. Before, the rename landed on a spent budget.
        let dir = tempfile::tempdir().expect("a tempdir");
        let root = dir.path().join("telemetry");
        let mut sink = FileSink::new(&options(&root), dir.path()).expect("the sink opens");
        sink.rekey(Some(SESSION_X)).expect("adopted");
        sink.finish().expect("durable");
        let outcome = sink.rekey_within(Some(SESSION_Y), std::time::Duration::ZERO);
        assert!(
            matches!(&outcome, Err(SinkError::Io(text)) if text.contains(
                "before the session could be named"
            )),
            "a spent budget names no session: {outcome:?}"
        );
        assert_eq!(sink.session(), Some(SESSION_X), "X stays current");
        assert!(
            !sink.session_dir(SESSION_Y).exists(),
            "and no directory is named for Y"
        );
        assert!(
            !root
                .join(PENDING_DIR)
                .join(format!("{INSTANCE}.1"))
                .exists(),
            "and no replacement staging file was made"
        );
        assert_eq!(
            sink.staging_dir(),
            root.join(PENDING_DIR).join(INSTANCE),
            "and none was even prepared: the sink's next staging file is still its first"
        );
    }

    #[test]
    fn an_empty_unnamed_staging_stays_until_the_orphan_adoption_commits() {
        // The process's staging file is empty, and Y's orphan holds records
        // with Y's session already on the disk. The bounded rekey to Y takes
        // the orphan back and would copy its records into Y's file: deferred,
        // as no bound holds a copy. The sink is put back on its unnamed
        // staging file — whose directory stayed until the adoption committed,
        // for exactly this — and Y's orphan is still on the list; the
        // ordinary rekey then adopts it, and only then does the unnamed
        // directory go. Before, the empty directory was removed as the orphan
        // was taken, so a deferred adoption could not put the sink back, and
        // the close would have landed in Y's pending file.
        let dir = tempfile::tempdir().expect("a tempdir");
        let root = dir.path().join("telemetry");
        let mut sink = FileSink::new(&options(&root), dir.path()).expect("the sink opens");
        sink.finish().expect("durable, and empty");
        let unnamed = root.join(PENDING_DIR).join(INSTANCE).join(EVENTS_FILE);
        let y_dir = sink.session_dir(SESSION_Y);
        fs::create_dir_all(&y_dir).expect("Y's directory, from an earlier run");
        let y_file = y_dir.join(EVENTS_FILE);
        fs::write(&y_file, "").expect("Y's file, empty");
        let orphan = root.join(PENDING_DIR).join("orphaned-for-y");
        fs::create_dir_all(&orphan).expect("the orphan's directory");
        let mut line = serde_json::to_string(&record(7, Kind::TurnEnd)).expect("serializes");
        line.push('\n');
        fs::write(orphan.join(EVENTS_FILE), &line).expect("the orphan's file, with a record");
        sink.orphans.push((SESSION_Y, orphan.clone()));
        let outcome = sink.rekey_within(Some(SESSION_Y), std::time::Duration::from_millis(50));
        assert!(
            matches!(&outcome, Err(SinkError::Io(text)) if text.contains("the staged records is deferred")),
            "the orphan's records are not copied under a bound: {outcome:?}"
        );
        assert_eq!(sink.session(), None, "the sink is on no session, as it was");
        assert_eq!(
            sink.destination(None),
            None,
            "and its destination is its unnamed staging file again, not Y's pending one"
        );
        assert!(
            unnamed.is_file(),
            "the unnamed staging file stayed: its directory goes only once an adoption commits"
        );
        assert!(
            orphan.join(EVENTS_FILE).is_file(),
            "and Y's orphan is still set aside"
        );
        sink.rekey(Some(SESSION_Y))
            .expect("the ordinary rekey takes the orphan back and adopts it");
        assert_eq!(sink.session(), Some(SESSION_Y), "Y adopted");
        assert_eq!(seqs(&y_file), [7], "with the orphan's record in Y's file");
        assert!(
            !unnamed.exists(),
            "and the unnamed staging file gone, the adoption having committed"
        );
    }

    #[test]
    fn a_bounded_adoption_is_deferred_when_the_target_s_last_line_is_torn() {
        // The staging file is empty and Y's file ends in a torn line. The
        // ordinary adoption repairs it with a newline before the append;
        // under a bound that repair is a write on the stopping recorder's
        // thread, and it is deferred with the copy: the file is left as it
        // was, and the sink on no session. The ordinary rekey makes the
        // repair and adopts. Before, the bounded call wrote the newline.
        let dir = tempfile::tempdir().expect("a tempdir");
        let root = dir.path().join("telemetry");
        let mut sink = FileSink::new(&options(&root), dir.path()).expect("the sink opens");
        sink.finish().expect("durable, and empty");
        let y_dir = sink.session_dir(SESSION_Y);
        fs::create_dir_all(&y_dir).expect("Y's directory, from an earlier run");
        let y_file = y_dir.join(EVENTS_FILE);
        let torn = "{\"seq\":40,\"kind\":\"run.end\"}";
        fs::write(&y_file, torn).expect("Y's file, its last line torn");
        let outcome = sink.rekey_within(Some(SESSION_Y), std::time::Duration::from_millis(50));
        assert!(
            matches!(&outcome, Err(SinkError::Io(text)) if text.contains("torn last line is deferred")),
            "the repair is not made under a bound: {outcome:?}"
        );
        assert_eq!(
            std::fs::read_to_string(&y_file).expect("Y's file reads"),
            torn,
            "and Y's file is as it was, newline and all"
        );
        assert_eq!(sink.session(), None, "the sink on no session");
        sink.rekey(Some(SESSION_Y))
            .expect("the ordinary rekey repairs and adopts");
        assert_eq!(sink.session(), Some(SESSION_Y));
        assert!(
            std::fs::read_to_string(&y_file)
                .expect("Y's file reads")
                .ends_with("}\n"),
            "the torn line closed, so the next record starts on a fresh line"
        );
    }

    #[test]
    fn a_spent_budget_leaves_the_unnamed_records_unnamed() {
        // Records sit in the process's staging file, and Y has no directory
        // yet, so adopting them is a rename. With no budget at all the
        // switch is refused before the rename — and the sink is put back as
        // it was: the records unnamed again, the destination no session's,
        // not Y's. Z named next takes them into Z's file. Before, the
        // ownership had passed to Y before the refusal, and Z's switch set
        // the records aside for Y instead.
        let dir = tempfile::tempdir().expect("a tempdir");
        let root = dir.path().join("telemetry");
        let mut sink = FileSink::new(&options(&root), dir.path()).expect("the sink opens");
        let records: Vec<Record> = (1_u64..=2).map(|seq| record(seq, Kind::TurnEnd)).collect();
        sink.write_batch(&records).expect("staged");
        // Durable first, so the spent budget is refused at the rename, past
        // the ownership's passing — not at the file's sync, before it.
        sink.finish().expect("durable");
        let outcome = sink.rekey_within(Some(SESSION_Y), std::time::Duration::ZERO);
        assert!(
            matches!(&outcome, Err(SinkError::Io(text)) if text.contains("before the session could be named")),
            "a spent budget names no session: {outcome:?}"
        );
        assert_eq!(sink.session(), None, "no session named");
        assert_eq!(
            sink.destination(None),
            None,
            "and the records are unnamed again, not Y's: a later session takes them"
        );
        sink.rekey(Some(SESSION_Z)).expect("Z names itself");
        assert_eq!(sink.session(), Some(SESSION_Z));
        assert_eq!(
            seqs(&sink.session_dir(SESSION_Z).join(EVENTS_FILE)),
            [1, 2],
            "and Z's file holds them"
        );
    }

    #[test]
    fn an_aside_an_ordinary_failure_kept_goes_once_a_retry_commits() {
        // The empty unnamed staging file, Y's orphan holding records, Y's
        // session on the disk — and Y's file unopenable. The ordinary rekey
        // takes the orphan and fails on Y's file: the sink stays on the
        // orphan, as an ordinary failure leaves it, and the unnamed
        // directory is kept with the sink's state rather than dropped. The
        // retry, Y's file openable, finds no orphan on the list and adopts
        // the staging file it holds — and that commit removes the unnamed
        // directory. Before, the failure dropped it from mind, and the
        // retry's commit left it under `pending/` for the listing to show.
        let dir = tempfile::tempdir().expect("a tempdir");
        let root = dir.path().join("telemetry");
        let mut sink = FileSink::new(&options(&root), dir.path()).expect("the sink opens");
        sink.finish().expect("durable, and empty");
        let unnamed = root.join(PENDING_DIR).join(INSTANCE);
        let y_dir = sink.session_dir(SESSION_Y);
        fs::create_dir_all(&y_dir).expect("Y's directory, from an earlier run");
        let y_file = y_dir.join(EVENTS_FILE);
        fs::create_dir_all(&y_file).expect("Y's file is a directory: it cannot be opened");
        let orphan = root.join(PENDING_DIR).join("orphaned-for-y");
        fs::create_dir_all(&orphan).expect("the orphan's directory");
        let mut line = serde_json::to_string(&record(7, Kind::TurnEnd)).expect("serializes");
        line.push('\n');
        fs::write(orphan.join(EVENTS_FILE), &line).expect("the orphan's file, with a record");
        sink.orphans.push((SESSION_Y, orphan));
        let failed = sink
            .rekey(Some(SESSION_Y))
            .expect_err("Y's file cannot be opened");
        assert!(
            matches!(&failed, SinkError::Io(_)),
            "the ordinary failure, as the disk gave it: {failed:?}"
        );
        assert_eq!(
            sink.session(),
            None,
            "the sink on the orphan, as an ordinary failure leaves it"
        );
        assert!(
            unnamed.join(EVENTS_FILE).is_file(),
            "and the unnamed directory kept for the retry, not dropped from mind"
        );
        fs::remove_dir_all(&y_file).expect("Y's place cleared");
        fs::write(&y_file, "").expect("Y's file, openable now");
        sink.rekey(Some(SESSION_Y))
            .expect("the retry adopts the staging file it holds");
        assert_eq!(sink.session(), Some(SESSION_Y), "Y adopted on the retry");
        assert_eq!(seqs(&y_file), [7], "with the orphan's record in Y's file");
        assert!(
            !unnamed.exists(),
            "and the unnamed directory gone: the retry's commit removed the aside the failure kept"
        );
    }

    #[test]
    fn a_bounded_adoption_marks_the_session_file_recent_for_the_retention() {
        // An empty staging file and Y's file from an earlier run, its time
        // a day old. The bounded adoption lands within its bound, and marks
        // Y's file with now — a metadata call, not a write — so the
        // retention spares the session the recorder just confirmed. Before,
        // the empty bounded adoption left the time as it found it, and a
        // day-old session read as one no live sink was writing.
        let dir = tempfile::tempdir().expect("a tempdir");
        let root = dir.path().join("telemetry");
        let mut sink = FileSink::new(&options(&root), dir.path()).expect("the sink opens");
        sink.finish().expect("durable, and empty");
        let y_dir = sink.session_dir(SESSION_Y);
        fs::create_dir_all(&y_dir).expect("Y's directory, from an earlier run");
        let y_file = y_dir.join(EVENTS_FILE);
        fs::write(&y_file, "").expect("Y's file, empty");
        let a_day_old = SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_000);
        fs::File::options()
            .write(true)
            .open(&y_file)
            .expect("Y's file opens")
            .set_modified(a_day_old)
            .expect("its time set a day back");
        let before = std::time::Instant::now();
        sink.rekey_within(Some(SESSION_Y), std::time::Duration::from_secs(2))
            .expect("the empty adoption lands within its bound");
        assert_eq!(sink.session(), Some(SESSION_Y));
        let marked = fs::metadata(&y_file)
            .expect("Y's file reads")
            .modified()
            .expect("its time");
        assert!(
            marked > a_day_old + std::time::Duration::from_hours(23),
            "Y's file is no longer a day old: {marked:?}"
        );
        assert!(
            before.elapsed() < std::time::Duration::from_secs(2),
            "and the marking cost the bound nothing it did not have: {:?}",
            before.elapsed()
        );
    }

    #[test]
    fn a_bounded_rekey_whose_target_is_locked_outlives_its_bound_without_waiting_for_the_lock() {
        // X is adopted. Y's file exists, and its lock is this test's own
        // — held across the bounded call, so no schedule can let it go
        // before the call has answered. The bounded rekey to Y has fifty
        // milliseconds: the lock is asked for again every few milliseconds
        // and never had, and the rekey answers that its budget ran out
        // before the file could be locked, the sink as it was. The lock
        // released, the ordinary rekey keeps its blocking wait, and lands.
        let dir = tempfile::tempdir().expect("a tempdir");
        let root = dir.path().join("telemetry");
        let mut sink = FileSink::new(&options(&root), dir.path()).expect("the sink opens");
        sink.rekey(Some(SESSION_X)).expect("adopted");
        sink.finish().expect("durable");
        let y_dir = sink.session_dir(SESSION_Y);
        fs::create_dir_all(&y_dir).expect("Y's directory, from an earlier run");
        let y_file = y_dir.join(EVENTS_FILE);
        fs::write(&y_file, "{\"seq\":40,\"kind\":\"earlier\"}\n").expect("Y's file");
        let other = fs::OpenOptions::new()
            .write(true)
            .open(&y_file)
            .expect("another writer");
        let lock = FileLock::hold(&other).expect("the other writer takes the lock");
        let started = std::time::Instant::now();
        let outcome = sink.rekey_within(Some(SESSION_Y), std::time::Duration::from_millis(50));
        let elapsed = started.elapsed();
        drop(lock);
        assert!(
            matches!(&outcome, Err(SinkError::Io(text)) if text.contains(
                "before the session's file could be locked"
            )),
            "the lock was never had within the bound: {outcome:?}"
        );
        assert!(
            elapsed < std::time::Duration::from_secs(2),
            "and the wait was the bound's, not the lock holder's: {elapsed:?}"
        );
        assert_eq!(sink.session(), Some(SESSION_X), "the sink is as it was");
        drop(other);
        sink.rekey(Some(SESSION_Y))
            .expect("the lock free, the ordinary rekey lands");
        assert_eq!(sink.session(), Some(SESSION_Y));
    }

    #[test]
    fn a_sync_the_device_holds_past_the_bound_is_reported_unconfirmed() {
        // The device holds its sync for ten seconds and the finish has
        // fifty milliseconds: the sync runs on a thread of its own, the
        // finish stops waiting at its bound and says the durability is
        // unconfirmed, and the file stays marked unsynced — a finish with
        // no budget left answers that it never became durable. The recorder's
        // thread is the budget's, not the device's.
        let dir = tempfile::tempdir().expect("a tempdir");
        let root = dir.path().join("telemetry");
        let mut sink = FileSink::new(&options(&root), dir.path()).expect("the sink opens");
        sink.rekey(Some(SESSION_X)).expect("adopted");
        park_sync_at(
            &sink.session_dir(SESSION_X).join(EVENTS_FILE),
            std::time::Duration::from_secs(10),
        );
        sink.write_batch(&[record(1, Kind::RunStart)])
            .expect("written");
        let started = std::time::Instant::now();
        let outcome = sink.finish_within(std::time::Duration::from_millis(50));
        let elapsed = started.elapsed();
        assert!(
            matches!(&outcome, Err(SinkError::Io(text)) if text.contains("unconfirmed")),
            "the bound outlived by the sync: {outcome:?}"
        );
        assert!(
            elapsed < std::time::Duration::from_secs(2),
            "the recorder's thread waits no longer than the bound: {elapsed:?}"
        );
        assert!(
            matches!(
                sink.finish_within(std::time::Duration::ZERO),
                Err(SinkError::Io(text)) if text.contains("spent before the file could be made durable")
            ),
            "and the file is still marked unsynced"
        );
        let _sent = std::thread::spawn(move || drop(sink));
    }

    #[cfg(unix)]
    #[test]
    fn metadata_at_the_rotation_threshold_is_written_while_the_scan_cannot_complete() {
        // The live file sits at its rotation threshold, and the directory
        // can no longer be listed: the cap's scan cannot complete, content
        // is withheld, and a metadata record is admitted — and its write
        // would rotate first, naming the next part by the listing that
        // just failed. The rotation waits with the scan: the record is
        // written past the threshold, and the first write after the listing
        // returns rotates as it would have.
        use std::os::unix::fs::PermissionsExt as _;
        if !permission_bits_enforced() {
            return;
        }
        let dir = tempfile::tempdir().expect("a tempdir");
        let root = dir.path().join("telemetry");
        let mut sink = FileSink::new(&options(&root), dir.path()).expect("the sink opens");
        sink.rekey(Some(SESSION_X)).expect("adopted");
        sink.tighten_for_test(1024 * 1024, u64::MAX);
        sink.write_batch(&[bulky(1, Kind::ToolResult)])
            .expect("written to the threshold");
        let session = sink.session_dir(SESSION_X);
        let live = session.join(EVENTS_FILE);
        let threshold = std::fs::metadata(&live).expect("the live file").len() + 1;
        sink.tighten_for_test(1024 * 1024, threshold);
        std::fs::set_permissions(&session, std::fs::Permissions::from_mode(0o300))
            .expect("the directory no longer lists");
        sink.write_batch(&[record(2, Kind::TurnEnd)])
            .expect("the admitted metadata is written, the rotation deferred");
        let text = std::fs::read_to_string(&live).expect("the live file");
        assert!(
            text.lines().any(|line| line.contains("\"turn.end\"")),
            "past the threshold: {text}"
        );
        assert!(
            matches!(
                sink.write_batch(&[bulky(3, Kind::ToolResult)]),
                Err(SinkError::Full(_))
            ),
            "content still withheld"
        );
        std::fs::set_permissions(&session, std::fs::Permissions::from_mode(0o700))
            .expect("listing again");
        sink.write_batch(&[record(4, Kind::TurnEnd)])
            .expect("written");
        let parts = std::fs::read_dir(&session)
            .expect("lists")
            .filter(|entry| {
                entry
                    .as_ref()
                    .is_ok_and(|entry| entry.file_name().to_string_lossy().starts_with("events."))
                    && entry
                        .as_ref()
                        .is_ok_and(|entry| entry.file_name() != "events.jsonl")
            })
            .count();
        assert_eq!(parts, 1, "the deferred rotation, once the listing returned");
    }

    #[cfg(unix)]
    #[test]
    fn a_failed_scan_mid_session_withholds_content_whatever_the_count() {
        // A session far under its cap, and a scan that cannot complete: the
        // count would admit, and content is refused all the same — the
        // session's use is unknown, not small. Metadata flows, and the
        // first complete scan restores admission.
        use std::os::unix::fs::PermissionsExt as _;
        if !permission_bits_enforced() {
            return;
        }
        let dir = tempfile::tempdir().expect("a tempdir");
        let root = dir.path().join("telemetry");
        let mut sink = FileSink::new(&options(&root), dir.path()).expect("the sink opens");
        sink.rekey(Some(SESSION_X)).expect("adopted");
        for seq in 1..=10 {
            sink.write_batch(&[bulky(seq, Kind::ToolResult)])
                .expect("written");
        }
        let session = sink.session_dir(SESSION_X);
        std::fs::set_permissions(&session, std::fs::Permissions::from_mode(0o300))
            .expect("the directory no longer lists");
        assert!(
            matches!(
                sink.write_batch(&[bulky(11, Kind::ToolResult)]),
                Err(SinkError::Full(_))
            ),
            "the count would admit; the unknown use withholds"
        );
        sink.write_batch(&[record(12, Kind::TurnEnd)])
            .expect("metadata flows");
        std::fs::set_permissions(&session, std::fs::Permissions::from_mode(0o700))
            .expect("listing again");
        sink.write_batch(&[bulky(13, Kind::ToolResult)])
            .expect("a complete scan restores admission");
    }

    #[cfg(unix)]
    #[test]
    fn an_adoption_whose_scan_cannot_complete_withholds_content_until_one_does() {
        // A session whose directory cannot be listed is adopted whole — the
        // staged append lands in its file, nothing is replayed — but its use
        // cannot be read, and a count of zero would admit content into a
        // session that may be at its cap. Content is refused from the
        // adoption on, metadata still flows, and the first complete scan
        // restores admission.
        use std::os::unix::fs::PermissionsExt as _;
        if !permission_bits_enforced() {
            return;
        }
        let dir = tempfile::tempdir().expect("a tempdir");
        let root = dir.path().join("telemetry");
        let mut sink = FileSink::new(&options(&root), dir.path()).expect("the sink opens");
        let session = root.join(SESSION_X.to_string());
        std::fs::create_dir_all(&session).expect("the session directory");
        std::fs::write(session.join(EVENTS_FILE), "a line\n").expect("an events file");
        sink.write_batch(&[record(1, Kind::RunStart)])
            .expect("staged");
        std::fs::set_permissions(&session, std::fs::Permissions::from_mode(0o300))
            .expect("the directory no longer lists");
        sink.rekey(Some(SESSION_X))
            .expect("the adoption completes without the listing");
        assert_eq!(sink.session(), Some(SESSION_X), "adopted");
        sink.write_batch(&[record(2, Kind::TurnEnd)])
            .expect("metadata flows");
        assert!(
            matches!(
                sink.write_batch(&[bulky(3, Kind::ToolResult)]),
                Err(SinkError::Full(_))
            ),
            "content waits for a complete scan"
        );
        std::fs::set_permissions(&session, std::fs::Permissions::from_mode(0o700))
            .expect("listing again");
        sink.write_batch(&[bulky(4, Kind::ToolResult)])
            .expect("a complete scan restores admission");
        let text = std::fs::read_to_string(session.join(EVENTS_FILE)).expect("the file");
        assert!(
            text.lines().any(|line| line.contains("\"run.start\"")),
            "the staged append landed once: {text}"
        );
    }

    #[test]
    fn a_resumed_sessions_rotated_parts_count_toward_its_cap() {
        // The session wrote past its rotation before the resume: a part of
        // a mebibyte sits beside a live file of a few bytes. The cap counts
        // every byte the session ever wrote, so a content record is refused
        // at once; the live file's own measure starts from its own bytes,
        // so metadata flows.
        let dir = tempfile::tempdir().expect("a tempdir");
        let root = dir.path().join("telemetry");
        let session_dir = root.join(SESSION_X.to_string());
        create_private_dir_all(&session_dir).expect("the session directory");
        std::fs::write(
            session_dir.join("events.0001.jsonl"),
            vec![b'x'; 1024 * 1024 + 16],
        )
        .expect("the part");
        std::fs::write(session_dir.join(EVENTS_FILE), b"{}\n").expect("the live file");
        let capped = FileSinkOptions {
            max_session_mb: 1,
            ..options(&root)
        };
        let mut sink = FileSink::new(&capped, dir.path()).expect("the sink opens");
        sink.rekey(Some(SESSION_X))
            .expect("rekeyed to the resumed session");
        assert!(
            matches!(
                sink.write_batch(&[bulky(1, Kind::ToolResult)]),
                Err(SinkError::Full(_))
            ),
            "the part's bytes count against the cap, not the live file's alone"
        );
        assert!(
            sink.write_batch(&[record(2, Kind::TurnEnd)]).is_ok(),
            "metadata still flows"
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_batch_that_fails_partway_reports_the_records_already_written() {
        // The recorder retries a notice batch whole after a failure, so the
        // sink must say what it committed: a batch split by a rotation whose
        // second group fails partway has the first group in the file — the
        // rollback takes only the failed group's bytes — and the error
        // names the count, so the retry appends the tail and not the head
        // twice.
        let dir = tempfile::tempdir().expect("a tempdir");
        let root = dir.path().join("telemetry");
        let tiny = FileSinkOptions {
            rotate_mb: 1,
            ..options(&root)
        };
        let mut sink = FileSink::new(&tiny, dir.path()).expect("the sink opens");
        sink.rekey(Some(SESSION_X)).expect("rekeyed");
        let batch: Vec<Record> = (1..=300_u64).map(|seq| bulky(seq, Kind::TurnEnd)).collect();
        // The rotation splits the batch: the first group lands, and the
        // pin's seam fails the second partway.
        sink.fail_group_after = Some(1);
        let failure = sink
            .write_batch(&batch)
            .expect_err("the failure is reported");
        let SinkError::Partial { written, .. } = &failure else {
            panic!("a partway failure is a partial one: {failure:?}");
        };
        let written = *written;
        assert!(
            written > 0 && written < batch.len(),
            "the first group's records are committed, the second's are not: {failure:?}"
        );
        let session_dir = sink.session_dir(SESSION_X);
        let part = session_dir.join("events.0001.jsonl");
        assert!(part.exists(), "the rotation before the failing group stood");
        let landed: Vec<u64> = [seqs(&part), seqs(&session_dir.join(EVENTS_FILE))].concat();
        assert_eq!(
            landed,
            (1..=written as u64).collect::<Vec<_>>(),
            "exactly the committed records, in order"
        );
        // The retry of the tail lands once, and nothing lands twice.
        sink.write_batch(&batch[written..])
            .expect("the tail's retry");
        sink.finish().expect("finished");
        let all: Vec<u64> = [seqs(&part), seqs(&session_dir.join(EVENTS_FILE))].concat();
        let mut sorted = all.clone();
        sorted.sort_unstable();
        sorted.dedup();
        assert_eq!(all, sorted, "no record twice: {all:?}");
        assert_eq!(sorted, (1..=300).collect::<Vec<_>>(), "every record once");
    }

    #[test]
    fn an_incomplete_rotation_part_is_never_published() {
        // The copy into a rotation part fails partway: no numbered part
        // shows the lines the live file still holds — the copy is made in a
        // private temporary and published only once whole — and the live
        // file is left as it was.
        let dir = tempfile::tempdir().expect("a tempdir");
        let session_dir = dir.path().join(SESSION_X.to_string());
        create_private_dir_all(&session_dir).expect("the session directory");
        let live = session_dir.join(EVENTS_FILE);
        let text = format!(
            "{}\n{}\n",
            serde_json::to_string(&record(1, Kind::RunStart)).expect("serializes"),
            serde_json::to_string(&record(2, Kind::TurnEnd)).expect("serializes")
        );
        std::fs::write(&live, &text).expect("the live file");
        let mut handle = open_append_private(&live).expect("the live file's handle");
        let error =
            claim_part_with(&mut handle, &session_dir, |_| {}).expect("a whole copy stands");
        assert_eq!(error.1, text.len() as u64);
        std::fs::remove_file(session_dir.join("events.0001.jsonl")).expect("the part goes");
        let failing = copy_failing_part(&mut handle, &session_dir);
        assert!(failing.is_err(), "the copy fails partway: {failing:?}");
        let shown: Vec<String> = std::fs::read_dir(&session_dir)
            .expect("the directory lists")
            .flatten()
            .filter_map(|entry| entry.file_name().to_str().map(str::to_owned))
            .filter(|name| name.starts_with("events.") || name.starts_with(".events."))
            .collect();
        assert_eq!(
            shown,
            vec![EVENTS_FILE.to_owned()],
            "no part, and no temporary, is left showing: {shown:?}"
        );
        assert_eq!(
            std::fs::read_to_string(&live).expect("the live file reads"),
            text
        );
    }

    /// [`claim_part`] over a copy that fails partway: the pin's seam.
    fn copy_failing_part(live: &mut File, dir: &Path) -> Result<(), SinkError> {
        claim_part_copying(
            live,
            dir,
            |_| {},
            |input, out| {
                let mut buffer = [0_u8; 16];
                let taken = input.read(&mut buffer)?;
                out.write_all(&buffer[..taken])?;
                Err(std::io::Error::other("the disk filled mid-copy"))
            },
        )
        .map(|_| ())
    }

    #[cfg(unix)]
    #[cfg(unix)]
    #[test]
    fn a_retry_of_a_failed_adoption_keeps_the_cap_the_staging_file_filled() {
        // Y's adoption fails; Y's content fills the cap in the staging
        // file; the retry for Y adopts that file as it is. The cap the
        // sink kept through those writes stands, so content is still
        // refused after the adoption — before, the retry reset it, and
        // every failed adoption let the same staging file fill past the
        // limit once more, the adopted file omitting all of it.
        use std::os::unix::fs::PermissionsExt as _;
        if !permission_bits_enforced() {
            eprintln!("skipped: permission bits are not enforced for this user (root)");
            return;
        }
        let dir = tempfile::tempdir().expect("a tempdir");
        let root = dir.path().join("telemetry");
        let mut sink = FileSink::new(&options(&root), dir.path()).expect("the sink opens");
        sink.tighten_for_test(1, u64::MAX);
        let blocked = root.join(SESSION_Y.to_string());
        std::fs::create_dir_all(&blocked).expect("a file where Y's directory would be");
        std::fs::write(blocked.join("held"), b"held").expect("content");
        std::fs::set_permissions(&blocked, std::fs::Permissions::from_mode(0o500))
            .expect("not writable");
        sink.rekey(Some(SESSION_Y)).expect_err("Y's adoption fails");
        sink.write_batch(&[record(1, Kind::ModelResponse)])
            .expect("the first content record fills the cap");
        assert!(
            matches!(
                sink.write_batch(&[record(2, Kind::ModelResponse)]),
                Err(SinkError::Full(_))
            ),
            "the cap refuses the second"
        );
        std::fs::set_permissions(&blocked, std::fs::Permissions::from_mode(0o700))
            .expect("writable again");
        std::fs::remove_dir_all(&blocked).expect("Y's way is clear");
        sink.rekey(Some(SESSION_Y))
            .expect("the retry adopts the staging file");
        assert_eq!(sink.session(), Some(SESSION_Y));
        assert!(
            matches!(
                sink.write_batch(&[record(3, Kind::ModelResponse)]),
                Err(SinkError::Full(_))
            ),
            "and the cap the staging file filled still refuses content"
        );
    }

    #[cfg(unix)]
    #[test]
    fn an_orphan_taken_back_counts_its_staged_bytes_in_the_cap() {
        // Y's adoption fails and Y's content fills the cap; Z takes over and
        // Y's staging file is set aside for it; Y comes back through the
        // orphan. The bytes on disk count against the cap from the first
        // record after — before, the cap was rebuilt from zero and Y's
        // file could take the limit's worth once more.
        use std::os::unix::fs::PermissionsExt as _;
        if !permission_bits_enforced() {
            eprintln!("skipped: permission bits are not enforced for this user (root)");
            return;
        }
        let dir = tempfile::tempdir().expect("a tempdir");
        let root = dir.path().join("telemetry");
        let mut sink = FileSink::new(&options(&root), dir.path()).expect("the sink opens");
        sink.tighten_for_test(1, u64::MAX);
        let blocked = root.join(SESSION_Y.to_string());
        std::fs::create_dir_all(&blocked).expect("a file where Y's directory would be");
        std::fs::write(blocked.join("held"), b"held").expect("content");
        std::fs::set_permissions(&blocked, std::fs::Permissions::from_mode(0o500))
            .expect("not writable");
        sink.rekey(Some(SESSION_Y)).expect_err("Y's adoption fails");
        sink.write_batch(&[record(1, Kind::ModelResponse)])
            .expect("Y's content fills the cap");
        std::fs::set_permissions(&blocked, std::fs::Permissions::from_mode(0o700))
            .expect("writable again");
        std::fs::remove_dir_all(&blocked).expect("Y's way is clear");
        let session_z = Uuid::from_u128(0x5000_0000_0000_0000_0000_0000_0000_0003);
        sink.rekey(Some(session_z)).expect("Z's adoption");
        sink.write_batch(&[record(2, Kind::ModelResponse)])
            .expect("Z's own cap admits its first");
        sink.rekey(Some(SESSION_Y))
            .expect("Y comes back through the orphan");
        assert_eq!(sink.session(), Some(SESSION_Y));
        assert!(
            matches!(
                sink.write_batch(&[record(3, Kind::ModelResponse)]),
                Err(SinkError::Full(_))
            ),
            "Y's staged bytes count against the cap from the first record back"
        );
    }

    #[test]
    fn a_failed_adoption_keeps_the_staging_file_for_its_own_session() {
        // Session Y's adoption fails — its directory cannot be made — and
        // Y's records land in the staging file; Z then starts: Z's records
        // go to a staging file of Z's own, never into Y's, and a later rekey
        // for Y adopts Y's staging file with Y's records and only those.
        if !permission_bits_enforced() {
            eprintln!("skipped: permission bits are not enforced for this user (root)");
            return;
        }
        let dir = tempfile::tempdir().expect("a tempdir");
        let root = dir.path().join("telemetry");
        let mut sink = FileSink::new(&options(&root), dir.path()).expect("the sink opens");
        let blocked = root.join(SESSION_Y.to_string());
        std::fs::create_dir_all(&blocked).expect("a file where Y's directory would be");
        std::fs::write(blocked.join("held"), b"not a directory to adopt into")
            .expect("it has content, so remove_dir_all is not the way");
        std::fs::set_permissions(&blocked, std::fs::Permissions::from_mode(0o500))
            .expect("not writable: the rename into it fails");
        sink.rekey(Some(SESSION_Y)).expect_err("Y's adoption fails");
        assert_eq!(sink.session(), None, "no session yet");
        sink.write_batch(&[record(1, Kind::RunStart), record(2, Kind::TurnEnd)])
            .expect("Y's records are staged");
        std::fs::set_permissions(&blocked, std::fs::Permissions::from_mode(0o700))
            .expect("writable again");
        std::fs::remove_dir_all(&blocked).expect("Y's way is clear now — but Y moved on");
        let session_z = Uuid::from_u128(0x5000_0000_0000_0000_0000_0000_0000_0003);
        sink.rekey(Some(session_z)).expect("Z's adoption");
        assert_eq!(sink.session(), Some(session_z));
        sink.write_batch(&[record(3, Kind::RunStart), record(4, Kind::TurnEnd)])
            .expect("Z's records land in Z's file");
        let z = seqs(&sink.session_dir(session_z).join(EVENTS_FILE));
        assert_eq!(z, vec![3, 4], "Z's file holds Z's records alone: {z:?}");
        sink.rekey(Some(SESSION_Y)).expect("Y comes back");
        assert_eq!(sink.session(), Some(SESSION_Y));
        let y = seqs(&sink.session_dir(SESSION_Y).join(EVENTS_FILE));
        assert_eq!(
            y,
            vec![1, 2],
            "and Y's file holds Y's staged records: {y:?}"
        );
    }

    #[test]
    fn a_failed_append_rolls_back_only_its_own_bytes() {
        // Another writer holds the file's lock when the adoption comes, and
        // appends its line before releasing it: the adoption waits, takes
        // the prior length only once it holds the lock, and the rollback
        // after its own failed append restores nothing of that line.
        let dir = tempfile::tempdir().expect("a tempdir");
        let target = dir.path().join("events.jsonl");
        let earlier = serde_json::to_string(&record(7, Kind::SessionOpen)).expect("serializes");
        std::fs::write(&target, format!("{earlier}\n")).expect("the earlier line");
        let other_path = target.clone();
        let (started, saw_started) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let mut other = open_append_private(&other_path).expect("the other writer opens");
            let lock = FileLock::hold(&other).expect("the other writer takes the lock");
            started.send(()).expect("the other writer is in");
            std::thread::sleep(Duration::from_millis(150));
            other
                .write_all(b"{\"seq\":8,\"kind\":\"other writer\"}\n")
                .expect("the other writer's line");
            drop(lock);
        });
        saw_started.recv().expect("the other writer holds the lock");
        let staged = b"{\"seq\":9}\n{\"seq\":10}\n";
        let result = resume_into_with(
            &target,
            0,
            &mut staged.as_slice(),
            live_opener(),
            |file, staged| {
                let mut bytes = Vec::new();
                staged.read_to_end(&mut bytes)?;
                file.write_all(&bytes[..bytes.len() / 2])?;
                Err(std::io::Error::other("the disk filled mid-write"))
            },
            None,
        );
        assert!(result.is_err(), "the append fails partway");
        let text = std::fs::read_to_string(&target).expect("the file reads");
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(
            lines,
            vec![earlier.as_str(), "{\"seq\":8,\"kind\":\"other writer\"}"],
            "the earlier line, then the other's — nothing of the partial bytes: {lines:?}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_line_landed_past_a_failed_append_is_left_standing() {
        // A writer that takes no lock appends while the adoption's own
        // append is failing: the rollback finds the file longer than where
        // the adoption's bytes ended and keeps everything — its partial
        // line included, for a reader to skip — rather than cut the
        // other's away. Where the lock is advisory, as on Unix: on Windows
        // the lock the adoption holds refuses that writer's write outright,
        // and the rollback every platform runs is the one
        // `a_failed_append_rolls_back_only_its_own_bytes` pins.
        let dir = tempfile::tempdir().expect("a tempdir");
        let target = dir.path().join("events.jsonl");
        std::fs::write(&target, "{\"seq\":7}\n").expect("the earlier line");
        let mut other = std::fs::OpenOptions::new()
            .append(true)
            .open(&target)
            .expect("a writer that takes no lock");
        let staged = b"{\"seq\":9}\n{\"seq\":10}\n";
        let result = resume_into_with(
            &target,
            0,
            &mut staged.as_slice(),
            live_opener(),
            |file, staged| {
                let mut bytes = Vec::new();
                staged.read_to_end(&mut bytes)?;
                file.write_all(&bytes[..5])?;
                other
                    .write_all(b"{\"seq\":8,\"kind\":\"other writer\"}\n")
                    .expect("the other writer's line");
                Err(std::io::Error::other("the disk filled mid-write"))
            },
            None,
        );
        assert!(result.is_err(), "the append fails partway");
        assert_eq!(
            std::fs::read_to_string(&target).expect("the file reads"),
            "{\"seq\":7}\n{\"seq{\"seq\":8,\"kind\":\"other writer\"}\n",
            "the other's line stands, after the partial bytes: nothing is cut away"
        );
    }

    #[test]
    fn a_line_another_writer_appends_in_the_rotation_gap_waits_and_is_kept() {
        // Through the batch's own rotation: another writer comes for the
        // live file in the gap between the tail's read and the emptying
        // and finds the lock held — so it waits — and its line lands in
        // the emptied file after the rewrite, once; every line the part
        // took is in the part alone.
        let dir = tempfile::tempdir().expect("a tempdir");
        let root = dir.path().join("telemetry");
        let tiny = FileSinkOptions {
            rotate_mb: 1,
            ..options(&root)
        };
        let mut sink = FileSink::new(&tiny, dir.path()).expect("the sink opens");
        sink.rekey(Some(SESSION_X)).expect("rekeyed");
        let batch: Vec<Record> = (1..=300_u64).map(|seq| bulky(seq, Kind::TurnEnd)).collect();
        sink.write_batch(&batch)
            .expect("the live file past the rotation size");
        sink.finish().expect("flushed");
        let other_path = sink.session_dir(SESSION_X).join(EVENTS_FILE);
        let foreign = format!(
            "{}\n",
            serde_json::to_string(&record(301, Kind::TurnEnd)).expect("serializes")
        );
        let other = std::thread::spawn(move || {
            let mut other = open_append_private(&other_path).expect("the other writer opens");
            let _lock = FileLock::hold(&other).expect("the other writer waits for the lock");
            other
                .write_all(foreign.as_bytes())
                .expect("the other writer's line");
        });
        sink.in_gap = Some(|live| {
            let probe = open_append_private(live).expect("the gap's probe opens");
            assert!(
                matches!(probe.try_lock(), Err(std::fs::TryLockError::WouldBlock)),
                "a writer that takes the lock waits out the gap"
            );
        });
        let more: Vec<Record> = (1001..=1300_u64)
            .map(|seq| bulky(seq, Kind::TurnEnd))
            .collect();
        sink.write_batch(&more).expect("the batch that rotates");
        other.join().expect("the other writer had its turn");
        let session_dir = sink.session_dir(SESSION_X);
        let mut all = Vec::new();
        for entry in std::fs::read_dir(&session_dir).expect("the session directory lists") {
            let entry = entry.expect("an entry");
            let name = entry.file_name();
            if name.to_string_lossy().ends_with(".jsonl") {
                all.extend(seqs(&entry.path()));
            }
        }
        all.sort_unstable();
        let mut expected: Vec<u64> = (1..=300).chain(1001..=1300).collect();
        expected.push(301);
        expected.sort_unstable();
        assert_eq!(all, expected, "every line once, the other writer's kept");
    }

    #[test]
    fn a_return_to_an_earlier_session_resumes_its_own_file_untouched() {
        // X live, then Y, then X again: the second rekey for X finds X's
        // file on disk, whole, and appends to it — the new records after
        // the old ones, none of them twice, nothing of Y's — Y's file
        // keeps Y's records alone, and no staging directory is left over.
        let dir = tempfile::tempdir().expect("a tempdir");
        let root = dir.path().join("telemetry");
        let mut sink = FileSink::new(&options(&root), dir.path()).expect("the sink opens");
        sink.rekey(Some(SESSION_X)).expect("X's adoption");
        sink.write_batch(&[record(1, Kind::RunStart), record(2, Kind::TurnEnd)])
            .expect("X's records");
        sink.rekey(Some(SESSION_Y)).expect("Y's adoption");
        sink.write_batch(&[record(3, Kind::RunStart)])
            .expect("Y's records");
        sink.rekey(Some(SESSION_X)).expect("X comes back");
        assert_eq!(sink.session(), Some(SESSION_X));
        sink.write_batch(&[record(4, Kind::TurnEnd)])
            .expect("X's later records");
        let x = seqs(&sink.session_dir(SESSION_X).join(EVENTS_FILE));
        assert_eq!(
            x,
            vec![1, 2, 4],
            "X's file: the old records, then the new, each once: {x:?}"
        );
        let y = seqs(&sink.session_dir(SESSION_Y).join(EVENTS_FILE));
        assert_eq!(y, vec![3], "Y's file holds Y's records alone: {y:?}");
        assert_eq!(
            sink.staging_owner, None,
            "a live file is no session's staging file"
        );
        let pending: Vec<_> = std::fs::read_dir(root.join(PENDING_DIR))
            .expect("the pending directory lists")
            .flatten()
            .collect();
        assert!(pending.is_empty(), "no staging directory is left over");
    }

    #[cfg(unix)]
    #[test]
    fn a_failed_append_leaves_the_file_whole_and_the_retry_appends_once() {
        if !permission_bits_enforced() {
            eprintln!("skipped: permission bits are not enforced for this user (root)");
            return;
        }
        let dir = tempfile::tempdir().expect("a tempdir");
        let root = dir.path().join("telemetry");
        let session_dir = root.join(SESSION_X.to_string());
        create_private_dir_all(&session_dir).expect("the session directory");
        let existing = session_dir.join(EVENTS_FILE);
        std::fs::write(
            &existing,
            format!(
                "{}\n",
                serde_json::to_string(&record(7, Kind::SessionOpen)).expect("serializes")
            ),
        )
        .expect("the earlier line");
        std::fs::set_permissions(&existing, std::fs::Permissions::from_mode(0o400))
            .expect("unwritable");
        let mut sink = FileSink::new(&options(&root), dir.path()).expect("the sink opens");
        sink.write_batch(&[record(8, Kind::RunStart), record(9, Kind::TurnEnd)])
            .expect("staged");
        assert!(
            sink.rekey(Some(SESSION_X)).is_err(),
            "the append cannot open the file"
        );
        assert_eq!(seqs(&existing), [7], "nothing landed on the failure");
        assert_eq!(sink.session(), None, "the sink is left with no session");
        std::fs::set_permissions(&existing, std::fs::Permissions::from_mode(0o600))
            .expect("writable again");
        sink.rekey(Some(SESSION_X)).expect("the retry succeeds");
        assert_eq!(
            seqs(&existing),
            [7, 8, 9],
            "each staged record once, not twice"
        );
        assert_eq!(sink.session(), Some(SESSION_X), "the retry adopts");
    }

    #[test]
    fn a_finish_with_no_bound_left_writes_the_buffer_and_refuses_success_it_cannot_mean() {
        // The recorder's finish with a spent budget: the buffered lines go
        // out — that is the write's own cost — and the sync, the device's
        // to take as long as it takes, is the step skipped. Before, the
        // default ran the whole of `finish`, sync included, past the bound;
        // and then the skip answered success, which the contract reads as
        // durable and the recorder counted as no error. With writes
        // unsynced the finish answers the error; with nothing left to sync,
        // success.
        let dir = tempfile::tempdir().expect("a tempdir");
        let mut sink = FileSink::new(&options(dir.path()), dir.path()).expect("the sink opens");
        sink.write_batch(&[record(1, Kind::RunStart)])
            .expect("buffered");
        let spent = sink.finish_within(std::time::Duration::ZERO);
        assert!(
            matches!(&spent, Err(SinkError::Io(text)) if text.contains("durable")),
            "writes unsynced are no success: {spent:?}"
        );
        let text = std::fs::read_to_string(staging(dir.path()).join(EVENTS_FILE))
            .expect("the staging file");
        assert!(
            text.contains("\"run.start\""),
            "the buffered line is in the file all the same: {text}"
        );
        sink.finish_within(std::time::Duration::from_secs(5))
            .expect("a bound syncs what was written");
        sink.write_batch(&[record(2, Kind::TurnEnd)])
            .expect("buffered again");
        sink.finish().expect("the unbounded finish syncs");
        sink.finish_within(std::time::Duration::ZERO)
            .expect("and a spent budget over nothing unsynced is success");
    }

    #[test]
    fn a_capped_run_end_is_written_without_its_unfinished_input_and_a_bare_turn_start_passes() {
        // Past the limit: a `turn.start` with only its turn and query length
        // is a boundary, and is written — the timeline keeps its start
        // beside the end that always reaches the file; one carrying a query
        // is content, and refused. A `run.end` is written for its counters
        // with the prompt text it can carry withheld; one with none is
        // written as it is.
        let dir = tempfile::tempdir().expect("a tempdir");
        let root = dir.path().join("telemetry");
        let mut sink = FileSink::new(&options(&root), dir.path()).expect("the sink opens");
        sink.rekey(Some(SESSION_X)).expect("adopted");
        sink.tighten_for_test(0, u64::MAX);
        let mut bare_start = record(1, Kind::TurnStart);
        bare_start.data = serde_json::json!({ "turn": 1, "query_chars": 5 });
        sink.write_batch(&[bare_start])
            .expect("a boundary passes the cap");
        let mut with_query = record(2, Kind::TurnStart);
        with_query.data = serde_json::json!({ "turn": 2, "query": "the next task" });
        assert!(
            matches!(sink.write_batch(&[with_query]), Err(SinkError::Full(_))),
            "a query is content, and refused"
        );
        let mut end = record(3, Kind::RunEnd);
        end.data = serde_json::json!({ "success": true, "unfinished_input": "do the other" });
        sink.write_batch(&[end])
            .expect("the boundary is written past the cap");
        sink.write_batch(&[record(4, Kind::RunEnd)])
            .expect("and one with nothing to withhold");
        let lines = lines(&sink.session_dir(SESSION_X).join(EVENTS_FILE));
        assert!(
            !lines.iter().any(|line| line.contains("unfinished_input")),
            "the prompt text never reaches the file: {lines:?}"
        );
        assert_eq!(lines.len(), 3, "the start and both ends: {lines:?}");
        assert!(
            lines[1].contains("\"success\":true"),
            "the counters stay: {}",
            lines[1]
        );
        assert!(
            lines[0].contains("\"query_chars\":5"),
            "the start's metadata stays: {}",
            lines[0]
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_group_written_before_a_failed_rotation_is_acknowledged_with_the_batchs_refusals() {
        // A cap of nothing refuses the first record; the turn.end after it
        // is written, and the rotation its group triggers fails — the
        // session's directory is read-only for the part's creation, while
        // the open file still takes the append. The answer names the
        // written group and the refused position both: before, the group
        // was left out of `written` and went back to the recorder for a
        // second writing, and the refusal was lost with it, to be retried
        // as unwritten. The written group's bytes are the cap's; the
        // unwritten tail's are not.
        if !permission_bits_enforced() {
            return;
        }
        let dir = tempfile::tempdir().expect("a tempdir");
        let root = dir.path().join("telemetry");
        let mut sink = FileSink::new(&options(&root), dir.path()).expect("the sink opens");
        sink.rekey(Some(SESSION_X))
            .expect("the staging file is adopted");
        sink.tighten_for_test(0, 1);
        let session = root.join(SESSION_X.to_string());
        std::fs::set_permissions(&session, std::fs::Permissions::from_mode(0o500))
            .expect("read-only for the part");
        let answer = sink.write_batch(&[
            record(1, Kind::ModelResponse),
            record(2, Kind::TurnEnd),
            record(3, Kind::TurnEnd),
        ]);
        std::fs::set_permissions(&session, std::fs::Permissions::from_mode(0o700))
            .expect("writable again");
        match answer {
            Err(SinkError::Partial {
                written, refused, ..
            }) => {
                assert_eq!(written, 1, "the group before the rotation is written");
                assert_eq!(refused, vec![0], "and the refused position rides along");
            }
            other => panic!("a partial answer: {other:?}"),
        }
        assert_eq!(
            seqs(&session.join(EVENTS_FILE)),
            [2],
            "the one line, once: nothing of it handed back for a retry"
        );
        assert_eq!(
            sink.cap.written,
            std::fs::metadata(session.join(EVENTS_FILE))
                .expect("the live file")
                .len(),
            "the written group's bytes are charged to the cap, the refused and the unwritten tail's are not"
        );
        assert_eq!(sink.refused(), 1, "the refusal counted once");
    }

    #[test]
    fn a_live_sink_touches_its_staging_file_at_every_flush_so_the_retention_spares_it() {
        // A TUI opens, stages its opening records and sits idle past the
        // window; the recorder's interval flush keeps touching the staging
        // file, so another process's retention reads the file as written to
        // now and leaves the directory — the first prompt then adopts as it
        // should. The flush is the interval's call, not `finish`'s, which
        // runs once at the end.
        let dir = tempfile::tempdir().expect("a tempdir");
        let root = dir.path().join("telemetry");
        let now = SystemTime::now();
        let mut sink = FileSink::new(&options(&root), dir.path()).expect("the sink opens");
        let staged = root.join(PENDING_DIR).join(INSTANCE).join(EVENTS_FILE);
        File::open(&staged)
            .expect("the staged file opens")
            .set_modified(now - Duration::from_hours(48))
            .expect("aged past the window");
        sink.flush().expect("flushed");
        let touched = std::fs::metadata(&staged)
            .expect("the staged file stats")
            .modified()
            .expect("its time");
        assert!(
            is_recent(touched, now),
            "the flush moved the staging file's time inside the window: {touched:?}"
        );
        retain_newest(&root, 1, Uuid::from_u128(0x9999), now);
        assert!(
            staged.is_file(),
            "a live sink's staging directory is never reclaimed, however long it has been open"
        );
    }

    #[test]
    fn a_live_sink_touches_its_session_file_at_every_flush_so_another_processs_retention_spares_it()
    {
        // A TUI adopts a session and sits idle on it for longer than the
        // window; a second process's retention reads the session by its
        // events file's age, and would have removed the directory under the
        // first's open handle. The interval flush touches the session's
        // file as it does a staging one, so the idle writer's session reads
        // as written to now and is spared; a writer that died touches
        // nothing, and its session is reclaimed as before.
        let dir = tempfile::tempdir().expect("a tempdir");
        let root = dir.path().join("telemetry");
        let now = SystemTime::now();
        let mut sink = FileSink::new(&options(&root), dir.path()).expect("the sink opens");
        sink.rekey(Some(SESSION_X)).expect("adopted");
        sink.write_batch(&[record(1, Kind::RunStart)])
            .expect("written");
        let live = root.join(SESSION_X.to_string()).join(EVENTS_FILE);
        File::open(&live)
            .expect("the session file opens")
            .set_modified(now - Duration::from_hours(48))
            .expect("aged past the window");
        sink.flush().expect("flushed");
        let touched = std::fs::metadata(&live)
            .expect("the session file stats")
            .modified()
            .expect("its time");
        assert!(
            is_recent(touched, now),
            "the flush moved the session file's time inside the window: {touched:?}"
        );
        retain_newest(&root, 1, Uuid::from_u128(0x9999), now);
        assert!(
            live.is_file(),
            "a live writer's session is never reclaimed, however long it has been idle"
        );
    }

    #[cfg(unix)]
    #[test]
    fn an_event_less_staging_directory_holding_a_foreign_file_stays() {
        // Aging a directory takes a handle on it: Unix's. The reclamation
        // takes an empty staging directory past the window and nothing
        // else — a directory another tool has put a file in is not the
        // sink's to remove, however old.
        let dir = tempfile::tempdir().expect("a tempdir");
        let root = dir.path().join("telemetry");
        let now = SystemTime::now();
        let stray = root.join(PENDING_DIR).join("9999-1");
        create_private_dir_all(&stray).expect("the staging directory");
        std::fs::write(stray.join("precious.txt"), b"not telemetry").expect("a foreign file");
        File::open(&stray)
            .expect("the directory opens")
            .set_modified(now - Duration::from_hours(48))
            .expect("aged past the window");
        retain_newest(&root, 1, Uuid::from_u128(0x9999), now);
        assert!(
            stray.join("precious.txt").is_file(),
            "a staging directory that is not empty is never reclaimed"
        );
    }

    #[test]
    fn an_empty_staging_directory_inside_the_window_stays() {
        let dir = tempfile::tempdir().expect("a tempdir");
        let root = dir.path().join("telemetry");
        let now = SystemTime::now();
        let empty = root.join(PENDING_DIR).join("9999-1");
        create_private_dir_all(&empty).expect("an empty staging directory");
        retain_newest(&root, 1, Uuid::from_u128(0x9999), now);
        assert!(
            empty.is_dir(),
            "made just now: not yet the retention's to take"
        );
    }

    #[cfg(unix)]
    #[test]
    fn an_empty_staging_directory_past_the_window_is_reclaimed() {
        // Aging a directory takes a handle on it: Unix's, as the pin above
        // the reclamation notes.
        let dir = tempfile::tempdir().expect("a tempdir");
        let root = dir.path().join("telemetry");
        let now = SystemTime::now();
        let empty = root.join(PENDING_DIR).join("9999-1");
        create_private_dir_all(&empty).expect("an empty staging directory");
        File::open(&empty)
            .expect("the directory opens")
            .set_modified(now - Duration::from_hours(48))
            .expect("aged past the window");
        retain_newest(&root, 1, Uuid::from_u128(0x9999), now);
        assert!(
            !empty.exists(),
            "a process that died before opening its file: reclaimed"
        );
    }

    #[test]
    fn a_staging_directory_whose_file_cannot_open_is_removed() {
        // The sink makes the directory and then opens the file; when the
        // open fails the directory goes with the failure, so no empty one is
        // left behind for a listing to trip on. The failing opener stands in
        // for the disk that would not hand over the file.
        let dir = tempfile::tempdir().expect("a tempdir");
        let staging = dir.path().join("pending").join("inst-1");
        create_private_dir_all(&staging).expect("the staging directory");
        let path = staging.join(EVENTS_FILE);
        let refused = open_staging_file(&staging, &path, |_| {
            Err(std::io::Error::other("No space left on device"))
        });
        assert!(refused.is_err(), "the open's failure is the sink's");
        assert!(!staging.exists(), "and the directory it made is removed");
        create_private_dir_all(&staging).expect("the staging directory again");
        let opened = open_staging_file(&staging, &path, open_append_private).expect("opened");
        drop(opened);
        assert!(staging.is_dir(), "a successful open leaves the directory");
        assert!(path.is_file(), "with its file");
    }

    // Gated for cause, like the read-only-directory pins: aging a directory
    // takes a handle on it, and `File::open` on a directory is Unix's. The
    // rule under test runs everywhere.
    #[cfg(unix)]
    #[test]
    fn a_uuid_directory_without_an_events_file_is_never_a_retention_candidate() {
        // The root is whatever directory the operator named, and another
        // tool may fill it with directories named like ids. Only a directory
        // holding an events file is a session's. The unrelated directory is
        // aged by its own time as well, so a retention that fell back to it
        // would take it; the oldest real session goes, and the newest stays.
        // The empty staging one, aged too, is the stray the reclamation
        // takes: a process that died before opening its file.
        let dir = tempfile::tempdir().expect("a tempdir");
        let root = dir.path().join("telemetry");
        let now = SystemTime::now();
        let older = aged_session(&root, Uuid::from_u128(0x4001), 200, 72, now);
        let newer = aged_session(&root, Uuid::from_u128(0x4002), 100, 48, now);
        let unrelated = root.join(Uuid::from_u128(0x4003).to_string());
        create_private_dir_all(&unrelated).expect("an unrelated directory");
        std::fs::write(unrelated.join("precious.txt"), b"not telemetry").expect("its file");
        File::open(unrelated.join("precious.txt"))
            .expect("the file opens")
            .set_modified(now - Duration::from_hours(96))
            .expect("older than either session");
        File::open(&unrelated)
            .expect("the directory opens")
            .set_modified(now - Duration::from_hours(96))
            .expect("as old");
        let staging = root.join(PENDING_DIR).join("some-other-instance");
        create_private_dir_all(&staging).expect("a staging directory");
        File::open(&staging)
            .expect("the directory opens")
            .set_modified(now - Duration::from_hours(96))
            .expect("as old");
        retain_newest(&root, 1, Uuid::from_u128(0x9999), now);
        assert!(!older.exists(), "the older real session goes");
        assert!(newer.exists(), "the newest stays");
        assert!(
            unrelated.exists(),
            "and a directory without an events file is never a candidate"
        );
        assert!(
            !staging.exists(),
            "an empty staging directory past the window is the reclamation's"
        );
    }

    #[test]
    fn a_partial_append_is_rolled_back_and_the_retry_appends_once() {
        // The write lands half the staged bytes and fails — a disk that
        // fills mid-write. The file is set back to its prior length, so the
        // retry appends every staged record once and not twice: the
        // rollback branch the open-failure pin never reaches.
        let dir = tempfile::tempdir().expect("a tempdir");
        let root = dir.path().join("telemetry");
        let session_dir = root.join(SESSION_X.to_string());
        create_private_dir_all(&session_dir).expect("the session directory");
        let target = session_dir.join(EVENTS_FILE);
        let earlier = serde_json::to_string(&record(7, Kind::SessionOpen)).expect("serializes");
        std::fs::write(&target, format!("{earlier}\n")).expect("the earlier line");
        let mut sink = FileSink::new(&options(&root), dir.path()).expect("the sink opens");
        sink.write_batch(&[record(8, Kind::RunStart), record(9, Kind::TurnEnd)])
            .expect("staged");
        let staged = std::fs::read_to_string(sink.staging_path().expect("a staging file"))
            .expect("the staged bytes read")
            .into_bytes();
        let half = |file: &mut File, staged: &mut dyn std::io::Read| -> std::io::Result<u64> {
            let mut bytes = Vec::new();
            staged.read_to_end(&mut bytes)?;
            let cut = bytes.len() / 2;
            file.write_all(&bytes[..cut])?;
            Err(std::io::Error::other("the disk filled mid-write"))
        };
        assert!(
            resume_into_with(
                &target,
                0,
                &mut staged.as_slice(),
                live_opener(),
                half,
                None
            )
            .is_err(),
            "the append fails partway"
        );
        assert_eq!(
            std::fs::read_to_string(&target).expect("the file reads"),
            format!("{earlier}\n"),
            "rolled back to the prior length: nothing of the staged bytes stays"
        );
        sink.rekey(Some(SESSION_X)).expect("the retry succeeds");
        assert_eq!(seqs(&target), [7, 8, 9], "each staged record once");
    }

    #[cfg(unix)]
    #[test]
    fn a_read_only_staging_directory_still_adopts_once() {
        if !permission_bits_enforced() {
            eprintln!("skipped: permission bits are not enforced for this user (root)");
            return;
        }
        let dir = tempfile::tempdir().expect("a tempdir");
        let root = dir.path().join("telemetry");
        let session_dir = root.join(SESSION_X.to_string());
        create_private_dir_all(&session_dir).expect("the session directory");
        let existing = session_dir.join(EVENTS_FILE);
        std::fs::write(
            &existing,
            format!(
                "{}\n",
                serde_json::to_string(&record(7, Kind::SessionOpen)).expect("serializes")
            ),
        )
        .expect("the earlier line");
        let mut sink = FileSink::new(&options(&root), dir.path()).expect("the sink opens");
        sink.write_batch(&[record(8, Kind::RunStart), record(9, Kind::TurnEnd)])
            .expect("staged");
        let staged_dir = staging(&root);
        let staged_path = staged_dir.join(EVENTS_FILE);
        std::fs::set_permissions(&staged_path, std::fs::Permissions::from_mode(0o400))
            .expect("the staged file left readable but not removable");
        std::fs::set_permissions(&staged_dir, std::fs::Permissions::from_mode(0o500))
            .expect("the staging directory left unreadable-only");
        sink.rekey(Some(SESSION_X))
            .expect("the append succeeds; the cleanup is best effort");
        assert_eq!(seqs(&existing), [7, 8, 9], "each staged record once");
        assert_eq!(
            sink.session(),
            Some(SESSION_X),
            "the session is the resumed one"
        );
        assert!(
            staged_dir.exists(),
            "the cleanup was best effort and left the directory"
        );
        std::fs::set_permissions(&staged_dir, std::fs::Permissions::from_mode(0o700))
            .expect("restored for the tempdir's own cleanup");
    }

    #[test]
    fn an_instance_name_that_leaves_the_root_is_refused() {
        let dir = tempfile::tempdir().expect("a tempdir");
        for name in ["../../escaped", "a/b", "a\\b", ".", "..", ""] {
            let opts = FileSinkOptions {
                dir: Some(dir.path().join("telemetry")),
                ..FileSinkOptions::new(name.to_string())
            };
            assert!(
                matches!(
                    FileSink::new(&opts, dir.path()),
                    Err(SinkError::Disabled(_))
                ),
                "{name:?} must be refused"
            );
        }
        assert!(
            !dir.path().join("escaped").exists(),
            "nothing was created outside the root"
        );
    }

    #[test]
    fn a_zero_rotation_size_never_rotates() {
        let dir = tempfile::tempdir().expect("a tempdir");
        let root = dir.path().join("telemetry");
        let never = FileSinkOptions {
            rotate_mb: 0,
            ..options(&root)
        };
        let mut sink = FileSink::new(&never, dir.path()).expect("the sink opens");
        sink.rekey(Some(SESSION_X)).expect("rekeyed");
        let batch: Vec<Record> = (1..=300_u64).map(|seq| bulky(seq, Kind::TurnEnd)).collect();
        sink.write_batch(&batch).expect("written");
        sink.finish().expect("finished");
        let session_dir = sink.session_dir(SESSION_X);
        assert!(
            !session_dir.join("events.0001.jsonl").exists(),
            "no part with a zero size"
        );
        assert_eq!(
            seqs(&session_dir.join(EVENTS_FILE)).len(),
            300,
            "every line is in the session's file"
        );
    }

    /// A session directory with its events file stamped `write_age` old
    /// and the directory itself `dir_age` old, for the retention pins.
    fn aged_session(
        root: &Path,
        id: Uuid,
        dir_age: u64,
        write_age: u64,
        now: SystemTime,
    ) -> PathBuf {
        let path = root.join(id.to_string());
        create_private_dir_all(&path).expect("a session directory");
        std::fs::write(path.join(EVENTS_FILE), b"{}\n").expect("a file inside");
        let written = now
            .checked_sub(Duration::from_hours(write_age))
            .expect("a write time after the epoch");
        File::open(path.join(EVENTS_FILE))
            .expect("the file opens")
            .set_modified(written)
            .expect("the write time set");
        let changed = now
            .checked_sub(Duration::from_hours(dir_age))
            .expect("a directory time after the epoch");
        File::open(&path)
            .expect("the directory opens")
            .set_modified(changed)
            .expect("the directory time set");
        path
    }

    #[test]
    fn retention_ranks_sessions_by_their_last_write_not_their_directory() {
        // A session that kept writing ranks by its events file's time,
        // which every append refreshes; the directory's own time moves
        // only on a structural change, and would rank the session by the
        // hour it began.
        let dir = tempfile::tempdir().expect("a tempdir");
        let root = dir.path().join("telemetry");
        let now = SystemTime::now();
        let written_late = Uuid::from_u128(0x3001);
        let written_early = Uuid::from_u128(0x3002);
        aged_session(&root, written_late, 100, 30, now);
        aged_session(&root, written_early, 10, 40, now);
        retain_newest(&root, 1, SESSION_X, now);
        assert!(
            root.join(written_late.to_string()).exists(),
            "the session written last is the one kept"
        );
        assert!(
            !root.join(written_early.to_string()).exists(),
            "the one written earlier goes, however recently its directory changed"
        );
    }

    #[test]
    fn retention_spares_a_session_another_process_may_be_writing() {
        // Two processes share one telemetry root; a session written to
        // within the recent window may be the other one's live session,
        // so it is never a candidate whatever the count.
        let dir = tempfile::tempdir().expect("a tempdir");
        let root = dir.path().join("telemetry");
        let now = SystemTime::now();
        let active = Uuid::from_u128(0x3101);
        let idle = Uuid::from_u128(0x3102);
        aged_session(&root, active, 0, 1, now);
        aged_session(&root, idle, 0, 48, now);
        retain_newest(&root, 0, SESSION_X, now);
        assert!(
            root.join(active.to_string()).exists(),
            "a session written to within the window is spared"
        );
        assert!(
            !root.join(idle.to_string()).exists(),
            "an idle one beyond the window goes at keep 0"
        );
    }

    #[test]
    fn retention_reclaims_stale_staging_directories_but_not_recent_ones() {
        // A process that died before its first rekey leaves a staging
        // directory behind; one nothing has written to for as long as
        // the recent window is removed, and a fresh one is left for the
        // process still writing it. The calling sink's own is never among
        // them: by the time the retention runs, its staging directory has
        // become the session's.
        let dir = tempfile::tempdir().expect("a tempdir");
        let root = dir.path().join("telemetry");
        let now = SystemTime::now();
        let mut stale = None;
        for (name, age) in [("stale-inst", 48_u64), ("fresh-inst", 1)] {
            let path = root.join(PENDING_DIR).join(name);
            create_private_dir_all(&path).expect("a staging directory");
            std::fs::write(path.join(EVENTS_FILE), b"{}\n").expect("a staged file");
            File::open(path.join(EVENTS_FILE))
                .expect("the file opens")
                .set_modified(now - Duration::from_hours(age))
                .expect("the write time set");
            if name == "stale-inst" {
                stale = Some(path);
            }
        }
        retain_newest(&root, 50, SESSION_X, now);
        assert!(!stale.expect("set").exists(), "the stale one is reclaimed");
        assert!(
            root.join(PENDING_DIR).join("fresh-inst").exists(),
            "a recently written one is left alone"
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_failed_switch_leaves_the_old_session_whole_and_the_retry_switches() {
        // The fresh staging file is opened before the session state is
        // touched: when `pending/` cannot take a new directory, the sink
        // stays the old session's — file, session and cap — so the old
        // session's records keep landing in the old session's file, and
        // the next rekey retries the switch instead of adopting a limbo.
        if !permission_bits_enforced() {
            eprintln!("skipped: permission bits are not enforced for this user (root)");
            return;
        }
        let dir = tempfile::tempdir().expect("a tempdir");
        let root = dir.path().join("telemetry");
        let mut sink = FileSink::new(&options(&root), dir.path()).expect("the sink opens");
        sink.rekey(Some(SESSION_X))
            .expect("the first session is adopted");
        sink.write_batch(&[record(1, Kind::TurnEnd)])
            .expect("written");
        let pending = root.join(PENDING_DIR);
        std::fs::set_permissions(&pending, std::fs::Permissions::from_mode(0o500))
            .expect("pending left read-only");
        assert!(
            sink.rekey(Some(SESSION_Y)).is_err(),
            "the switch cannot open a staging directory"
        );
        assert_eq!(sink.session(), Some(SESSION_X), "still the old session");
        sink.write_batch(&[record(2, Kind::TurnEnd)])
            .expect("the old session's file still takes records");
        sink.flush().expect("flushed to the file");
        assert_eq!(
            seqs(&root.join(SESSION_X.to_string()).join(EVENTS_FILE)),
            [1, 2],
            "recorded as the old session's, in its own file"
        );
        std::fs::set_permissions(&pending, std::fs::Permissions::from_mode(0o700))
            .expect("pending writable again");
        sink.rekey(Some(SESSION_Y)).expect("the retry switches");
        assert_eq!(
            sink.session(),
            Some(SESSION_Y),
            "the retry switches to the new session"
        );
        assert_eq!(
            seqs(&root.join(SESSION_X.to_string()).join(EVENTS_FILE)),
            [1, 2],
            "the old session's file is untouched by the switch"
        );
        assert!(
            root.join(SESSION_Y.to_string()).join(EVENTS_FILE).is_file(),
            "the new session has a live file of its own"
        );
    }

    #[test]
    fn a_resumed_session_continues_its_own_part_numbers() {
        // A resumed session finds its earlier parts beside its live file
        // and numbers the next one past the highest of them.
        let dir = tempfile::tempdir().expect("a tempdir");
        let root = dir.path().join("telemetry");
        let session_dir = root.join(SESSION_X.to_string());
        create_private_dir_all(&session_dir).expect("the session directory");
        std::fs::write(session_dir.join(EVENTS_FILE), b"{}\n").expect("the earlier live file");
        std::fs::write(session_dir.join("events.0002.jsonl"), b"{}\n").expect("an earlier part");
        let tiny = FileSinkOptions {
            rotate_mb: 1,
            ..options(&root)
        };
        let mut sink = FileSink::new(&tiny, dir.path()).expect("the sink opens");
        sink.rekey(Some(SESSION_X)).expect("resumed");
        let batch: Vec<Record> = (1..=300_u64).map(|seq| bulky(seq, Kind::TurnEnd)).collect();
        sink.write_batch(&batch).expect("written");
        sink.finish().expect("finished");
        assert!(
            session_dir.join("events.0003.jsonl").exists(),
            "the next part is one past the highest existing"
        );
        assert!(
            !session_dir.join("events.0001.jsonl").exists(),
            "no part is numbered below the earlier ones"
        );
    }

    #[test]
    fn staging_never_rotates_and_the_first_write_after_adoption_does() {
        // More than the rotation size is staged before the session is
        // named: the staging file takes all of it as one file — no part is
        // left behind for an adoption to lose — and the first write after
        // adoption, finding the adopted bytes past the size, rotates.
        let dir = tempfile::tempdir().expect("a tempdir");
        let root = dir.path().join("telemetry");
        let tiny = FileSinkOptions {
            rotate_mb: 1,
            ..options(&root)
        };
        let mut sink = FileSink::new(&tiny, dir.path()).expect("the sink opens");
        let batch: Vec<Record> = (1..=300_u64).map(|seq| bulky(seq, Kind::TurnEnd)).collect();
        sink.write_batch(&batch).expect("staged");
        sink.flush().expect("flushed");
        let staged = staging(&root);
        let names: Vec<std::ffi::OsString> = std::fs::read_dir(&staged)
            .expect("listed")
            .flatten()
            .map(|entry| entry.file_name())
            .collect();
        assert_eq!(
            names,
            [std::ffi::OsString::from(EVENTS_FILE)],
            "one staging file, however large"
        );
        assert!(
            std::fs::metadata(staged.join(EVENTS_FILE))
                .expect("stat")
                .len()
                > MIB,
            "and it is past the rotation size"
        );
        sink.rekey(Some(SESSION_X)).expect("adopted");
        let live = sink.session_dir(SESSION_X).join(EVENTS_FILE);
        assert_eq!(
            seqs(&live).len(),
            300,
            "the whole staging file is the session's"
        );
        assert!(
            !sink
                .session_dir(SESSION_X)
                .join("events.0001.jsonl")
                .exists(),
            "nothing rotated in staging"
        );
        sink.write_batch(&[record(301, Kind::TurnEnd)])
            .expect("written");
        sink.flush().expect("flushed");
        assert!(
            sink.session_dir(SESSION_X)
                .join("events.0001.jsonl")
                .exists(),
            "the first write after adoption rotates"
        );
        assert_eq!(
            seqs(&live),
            [301],
            "the write after adoption rotated, and only the new record is live"
        );
    }

    #[test]
    fn a_resumed_adoption_that_appends_nothing_marks_the_session_recent() {
        // A resumed session is adopted with an empty staging buffer when
        // nothing preceded its first run start, and the append then writes
        // nothing: the file's time would stay old until the first flush, a
        // flush interval later, and a second process's retention inside that
        // window would remove the directory under this process's feet. The
        // adoption marks the file written now, and the retention spares it.
        let dir = tempfile::tempdir().expect("a tempdir");
        let root = dir.path().join("telemetry");
        let now = SystemTime::now();
        let resumed = aged_session(&root, SESSION_X, 40, 40, now);
        let _newer = aged_session(&root, SESSION_Y, 0, 0, now);
        // A stale session newer than the resumed one, so that keeping one
        // session would take the resumed one on the count rule alone, were
        // it not marked recent.
        let newer_stale = aged_session(&root, Uuid::from_u128(0x5001), 0, 30, now);
        let mut sink = FileSink::new(&options(&root), dir.path()).expect("the sink opens");
        assert_eq!(
            std::fs::metadata(sink.staging_path().expect("a staging file"))
                .expect("the staging file stats")
                .len(),
            0,
            "nothing is staged before the first record"
        );
        sink.rekey(Some(SESSION_X)).expect("the resumed adoption");
        let written = last_write(&resumed)
            .expect("the time reads")
            .expect("an events file");
        assert!(
            is_recent(written, now),
            "the resumed file reads as written now: {written:?}"
        );
        assert_eq!(
            std::fs::read_to_string(resumed.join(EVENTS_FILE)).expect("the file reads"),
            "{}\n",
            "and its bytes are as they were"
        );
        // A second process, its first rekey inside the window, keeping one
        // session beside its own live one: the newer stale session takes
        // the keep slot, and the resumed one survives on its freshness.
        retain_newest(&root, 1, Uuid::from_u128(0x9999), now);
        assert!(
            resumed.exists(),
            "the just-resumed session is spared as a session being written"
        );
        assert!(
            newer_stale.exists(),
            "and the keep slot goes to the newer of the stale sessions"
        );
    }

    #[test]
    fn a_resumed_adoption_appends_the_whole_staged_file_however_large() {
        // The resumed case with more than the rotation size staged: every
        // staged record lands after the file's own, in order, and the next
        // write rotates — nothing is discarded with the staging directory.
        let dir = tempfile::tempdir().expect("a tempdir");
        let root = dir.path().join("telemetry");
        let session_dir = root.join(SESSION_X.to_string());
        create_private_dir_all(&session_dir).expect("the session directory");
        let existing = session_dir.join(EVENTS_FILE);
        std::fs::write(
            &existing,
            format!(
                "{}\n",
                serde_json::to_string(&record(7, Kind::SessionOpen)).expect("serializes")
            ),
        )
        .expect("the earlier live file");
        let tiny = FileSinkOptions {
            rotate_mb: 1,
            ..options(&root)
        };
        let mut sink = FileSink::new(&tiny, dir.path()).expect("the sink opens");
        let batch: Vec<Record> = (1..=300_u64).map(|seq| bulky(seq, Kind::TurnEnd)).collect();
        sink.write_batch(&batch).expect("staged");
        sink.rekey(Some(SESSION_X)).expect("resumed");
        let all = seqs(&existing);
        assert_eq!(all.len(), 301, "the earlier line and every staged record");
        assert_eq!(all.first(), Some(&7), "the file's own line first");
        assert_eq!(all.last(), Some(&300), "and the staged ones in order");
        sink.write_batch(&[record(301, Kind::TurnEnd)])
            .expect("written");
        sink.flush().expect("flushed");
        assert!(
            session_dir.join("events.0001.jsonl").exists(),
            "the next write rotates"
        );
        assert!(!staging(&root).exists(), "the staging directory is gone");
    }

    /// A reader over fixed bytes that notes the largest read asked of it and how many reads came.
    ///
    /// The pins over the bounded copy read both figures back: no read may
    /// exceed the bound, and a copy of a given size takes a countable number
    /// of reads.
    struct Probed<'a> {
        bytes: &'a [u8],
        max_asked: usize,
        reads: usize,
    }

    impl std::io::Read for Probed<'_> {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            self.max_asked = self.max_asked.max(buf.len());
            self.reads = self.reads.saturating_add(1);
            let taken = buf.len().min(self.bytes.len());
            buf[..taken].copy_from_slice(&self.bytes[..taken]);
            self.bytes = &self.bytes[taken..];
            Ok(taken)
        }
    }

    #[test]
    fn the_resumed_append_copies_in_bounded_buffers() {
        // The staged bytes reach the file through bounded reads — a staging
        // file far past the rotation size never has to be held whole — and
        // every byte lands, in order.
        let dir = tempfile::tempdir().expect("a tempdir");
        let target = dir.path().join("events.jsonl");
        let mut file = open_append_private(&target).expect("the target opens");
        let payload = vec![b'x'; 1 << 20];
        let mut probed = Probed {
            bytes: &payload,
            max_asked: 0,
            reads: 0,
        };
        let copied =
            append_and_sync(&mut file, &mut probed, &target, None).expect("the copy holds");
        assert_eq!(copied, 1 << 20, "every byte is counted");
        assert_eq!(
            std::fs::read(&target).expect("the file reads"),
            payload,
            "every byte lands"
        );
        assert!(
            probed.max_asked <= 64 * 1024,
            "no read asks for more than a bounded buffer: {}",
            probed.max_asked
        );
        assert!(
            probed.reads >= (1 << 20) / (64 * 1024),
            "the copy comes in many reads: {}",
            probed.reads
        );
    }

    #[test]
    fn a_session_directory_without_a_live_file_is_adopted_by_appending() {
        // The state a crash inside a rotation leaves — a session directory
        // with its parts but no live file — cannot be renamed over; the
        // staged records are appended to a live file created beside the
        // parts instead, and the parts stay.
        let dir = tempfile::tempdir().expect("a tempdir");
        let root = dir.path().join("telemetry");
        let session_dir = root.join(SESSION_X.to_string());
        create_private_dir_all(&session_dir).expect("the session directory");
        std::fs::write(session_dir.join("events.0002.jsonl"), b"{}\n").expect("an earlier part");
        let mut sink = FileSink::new(&options(&root), dir.path()).expect("the sink opens");
        sink.write_batch(&[record(8, Kind::RunStart), record(9, Kind::TurnEnd)])
            .expect("staged");
        sink.rekey(Some(SESSION_X)).expect("adopted by appending");
        sink.finish().expect("finished");
        assert_eq!(
            sink.session(),
            Some(SESSION_X),
            "the session is the resumed one"
        );
        assert_eq!(
            seqs(&session_dir.join(EVENTS_FILE)),
            [8, 9],
            "a live file beside the parts holds the staged records"
        );
        assert!(
            session_dir.join("events.0002.jsonl").exists(),
            "the part stays"
        );
        assert!(!staging(&root).exists(), "the staging directory is removed");
    }

    #[test]
    fn a_partial_trailing_line_does_not_glue_to_the_staged_records() {
        // A hard crash mid-flush leaves half a line at the end of the
        // session's file; the staged records start on a fresh line after
        // it, so each still parses, and the half line stays for a reader
        // to skip.
        let dir = tempfile::tempdir().expect("a tempdir");
        let root = dir.path().join("telemetry");
        let session_dir = root.join(SESSION_X.to_string());
        create_private_dir_all(&session_dir).expect("the session directory");
        let existing = session_dir.join(EVENTS_FILE);
        std::fs::write(&existing, b"{}\n{\"seq\":8,\"kind\":\"tur").expect("a half line");
        let mut sink = FileSink::new(&options(&root), dir.path()).expect("the sink opens");
        sink.write_batch(&[record(9, Kind::TurnEnd)])
            .expect("staged");
        sink.rekey(Some(SESSION_X)).expect("resumed");
        sink.finish().expect("finished");
        let all = lines(&existing);
        assert_eq!(
            all.len(),
            3,
            "the whole line, the half one, the staged one: {all:?}"
        );
        assert!(
            serde_json::from_str::<Record>(&all[1]).is_err(),
            "the half line stays, unparsable"
        );
        let staged = serde_json::from_str::<Record>(&all[2]).expect("the staged record parses");
        assert_eq!(staged.seq, 9, "the staged record parses back whole");
    }
}
