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
use std::time::{Duration, SystemTime};

use uuid::Uuid;

use crate::config::FileSinkOptions;
use crate::private_file::{create_new_private, create_private_dir_all, open_append_private};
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

/// The file being appended to, and where it lives.
///
/// One at a time: the staging file, then the session's.
#[derive(Debug)]
struct SessionFile {
    /// The directory the file is in: the staging directory, or the
    /// session's own once the file has moved there.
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

    /// The staging name: the pid and the start time, with a suffix once a
    /// second session has been staged in one process.
    ///
    /// Named by the binary as the pid and the start time, so two processes
    /// never stage under one name; `staging_dir` adds `.<n>` for each
    /// session switch after the first.
    instance: String,

    /// How many staging directories this process has opened after the
    /// first.
    ///
    /// Zero for the process's first staging directory, which goes unnamed;
    /// one more for each session switch, which names the next
    /// `pending/<instance>.<n>`. Saturating, since a process will not
    /// switch four billion times.
    staging_seq: u32,

    /// The size a file is rotated at, in bytes.
    ///
    /// The option in mebibytes, multiplied out once.
    rotate_at: u64,

    /// The per-session cap: what the current session has written against
    /// its limit, and which records that stops.
    ///
    /// Rebuilt at its limit on every switch to a new session, so one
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

    /// Everything this sink has written, across sessions and parts.
    ///
    /// The figure the metrics snapshot reports.
    bytes_written: u64,
}

impl FileSink {
    /// Open the file sink: validate the staging name, make the root, and
    /// start the staging file.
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
    /// # Errors
    ///
    /// [`SinkError::Disabled`] when the staging name is empty, `.` or
    /// `..`, or contains a path separator — it becomes a directory name,
    /// and one that escaped the root would write outside it.
    /// [`SinkError::Io`] when the root cannot be made or the staging file
    /// cannot be opened; a sink that cannot open its own file is not
    /// returned.
    pub fn new(options: &FileSinkOptions, config_dir: &Path) -> Result<Self, SinkError> {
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
        let mut sink = Self {
            root,
            instance: options.instance.clone(),
            staging_seq: 0,
            rotate_at: options.rotate_mb.saturating_mul(MIB),
            cap_limit: options.max_session_mb.saturating_mul(MIB),
            cap: SessionCap::new(options.max_session_mb.saturating_mul(MIB)),
            keep_sessions: options.keep_sessions,
            retention_done: false,
            writer: None,
            session: None,
            bytes_written: 0,
        };
        sink.open_staging()?;
        Ok(sink)
    }

    /// The session the live file belongs to, once one has been named.
    ///
    /// `None` while the sink is staging: the first rekey has not come, or
    /// failed and left the sink as it was.
    #[must_use]
    pub fn session(&self) -> Option<Uuid> {
        self.session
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

    /// Make this process's staging directory and open its events file for
    /// appending.
    ///
    /// Both are created private to the operator. Called once from the
    /// constructor and once more on every session switch, each time into a
    /// fresh directory named by `staging_dir`; the previous staging
    /// directory has been renamed away or removed by then. Nothing is
    /// written here — the first line lands with the first record.
    ///
    /// # Errors
    ///
    /// [`SinkError::Io`] when the staging directory cannot be made or its
    /// file opened. The sink has nowhere to write without it, so the
    /// constructor fails rather than returning a sink that drops; and the
    /// directory it just made goes with the failure, so no empty staging
    /// directory is left behind for a listing to trip on. Called again by
    /// `switch_to`, which opens the fresh file before it touches the
    /// session state, so a failure there leaves the old session whole.
    fn open_staging(&mut self) -> Result<(), SinkError> {
        let dir = self.staging_dir();
        create_private_dir_all(&dir)?;
        let path = dir.join(EVENTS_FILE);
        let file = open_staging_file(&dir, &path, open_append_private)?;
        self.writer = Some(SessionFile {
            dir,
            path,
            writer: BufWriter::new(file),
            bytes: 0,
        });
        Ok(())
    }

    /// Move the live file into `session`'s directory, the first time a
    /// session is named.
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
    fn adopt(&mut self, session: Uuid) -> Result<(), SinkError> {
        let target_dir = self.session_dir(session);
        let target = target_dir.join(EVENTS_FILE);
        let Some(staging_dir) = self.writer.as_ref().map(|current| current.dir.clone()) else {
            return Ok(());
        };
        let staged_len = self.staged_len()?;
        let (prior, resumed) = if target_dir.exists() {
            let (prior, writer) = resume_into(&target, &self.staged_bytes()?)?;
            (prior, Some(writer))
        } else {
            fs::rename(&staging_dir, &target_dir)?;
            (0, None)
        };
        let was_resumed = resumed.is_some();
        let parts = parts_bytes(&target_dir);
        self.move_to(target_dir, target, resumed, prior, parts, staged_len);
        self.session = Some(session);
        if was_resumed {
            drop(fs::remove_dir_all(&staging_dir));
        }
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

    /// The staged records as one buffer, with the live writer flushed.
    ///
    /// # Errors
    ///
    /// [`SinkError::Io`] when the staging file cannot be read.
    fn staged_bytes(&mut self) -> Result<Vec<u8>, SinkError> {
        let Some(current) = self.writer.as_mut() else {
            return Ok(Vec::new());
        };
        current.writer.flush()?;
        Ok(fs::read(&current.path)?)
    }

    /// Point the live file at the session's path with `prior` bytes
    /// already behind it and `parts` in its rotated parts, counting both
    /// toward the cap and the live bytes toward the rotation.
    ///
    /// A fresh session has both zero; a resumed one carries what its file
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

    /// Finish the current session's file and stage the next one, on a
    /// change of session, with the byte cap starting over.
    ///
    /// Called when a `run.start` names a session other than the current
    /// one — `/clear`, or an in-process `/resume` that starts a new
    /// session in one process. The current file is flushed, made durable,
    /// and closed; nothing more is written to it, since the task that
    /// emits `session.switch` records that first. Then a fresh staging
    /// directory is opened and adopted into the new session's directory,
    /// so the two sessions never share a file, and the cap is rebuilt at
    /// its limit: the new session's content is judged on its own bytes,
    /// not on the one before.
    ///
    /// # Errors
    ///
    /// As `adopt`, plus the sync of the file being left. The fresh staging
    /// file is opened before anything is reset: a failure up to that point
    /// leaves the sink exactly the old session's — its file, its session
    /// and its cap — so the old session's records keep landing in the old
    /// session's file, and the next rekey retries the switch. A failure in
    /// the adoption after it leaves the new session's records in the fresh
    /// staging file, where a later rekey finds them.
    fn switch_to(&mut self, session: Uuid) -> Result<(), SinkError> {
        if let Some(current) = self.writer.as_mut() {
            current.writer.flush()?;
            current.writer.get_ref().sync_all()?;
        }
        let earlier_seq = self.staging_seq;
        self.staging_seq = self.staging_seq.saturating_add(1);
        if let Err(error) = self.open_staging() {
            self.staging_seq = earlier_seq;
            return Err(error);
        }
        self.session = None;
        self.cap = SessionCap::new(self.cap_limit);
        self.adopt(session)
    }

    /// Rename the live file to the next part and start a fresh one.
    ///
    /// Called from `write_one` just before a line would carry the file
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
    /// alone can be the other's. The part is created new under that name,
    /// which fails when the name is taken — then the next is tried — the
    /// live file's bytes are copied into it, and the live file is emptied
    /// in place, so every writer's open handle stays on the live file and
    /// nothing is renamed from under it. Whatever another process appended
    /// during the copy is kept at the head of the emptied file: a window
    /// of milliseconds; the gap between the tail's read and the emptying
    /// is the one a line can still fall in. The part is put on the disk
    /// before the emptying begins, so a crash in between leaves the bytes
    /// in both files — the reader, concatenating parts and then the live
    /// file, sees that part twice; the emptying narrows the window to
    /// itself, and cannot close it.
    ///
    /// # Errors
    ///
    /// [`SinkError::Io`] when the directory cannot be listed, the part
    /// cannot be created, filled or synced, or the live file cannot be
    /// emptied;
    /// the line that triggered the rotation is then not written.
    fn rotate(&mut self) -> Result<(), SinkError> {
        let Some(current) = self.writer.as_mut() else {
            return Ok(());
        };
        current.writer.flush()?;
        let (_part, copied) = claim_part(&current.path, &current.dir)?;
        let tail = tail_of(&current.path, copied)?;
        let live = current.writer.get_mut();
        live.set_len(0)?;
        live.write_all(&tail)?;
        current.bytes = u64::try_from(tail.len()).unwrap_or(u64::MAX);
        Ok(())
    }

    /// Serialize one record to its line and append it.
    ///
    /// The line is the record's JSON followed by a newline, built in memory
    /// first so its length is known before anything is written: a line
    /// that would carry the live file past the rotation size rotates first
    /// — unless that size is zero, which never rotates, or the live file is
    /// still empty, where a first line larger than the size lands rather
    /// than an empty file being rotated away — and a record that exactly
    /// fills the file is kept whole. Staging never rotates: the staging
    /// file holds everything written before the session is named, so
    /// adoption moves or appends one whole file, and the first write after
    /// adoption rotates if the adopted bytes already pass the size. The
    /// length then feeds three totals — the live file's, for the next
    /// rotation decision; the session cap's; and the sink's lifetime figure
    /// for the metrics snapshot.
    ///
    /// # Errors
    ///
    /// [`SinkError::Io`] when the record cannot be serialized (it always
    /// can, but the error is carried rather than assumed away), the
    /// rotation fails, or the write does; [`SinkError::Disabled`] as
    /// `rotate` gives it.
    fn write_one(&mut self, record: &Record) -> Result<(), SinkError> {
        let mut line = serde_json::to_vec(record).map_err(|err| SinkError::Io(err.to_string()))?;
        line.push(b'\n');
        let length = u64::try_from(line.len()).unwrap_or(u64::MAX);
        let Some(current) = self.writer.as_mut() else {
            return Ok(());
        };
        if self.session.is_some()
            && self.rotate_at > 0
            && current.bytes > 0
            && current.bytes.saturating_add(length) > self.rotate_at
        {
            self.rotate()?;
        }

        let Some(current) = self.writer.as_mut() else {
            return Ok(());
        };
        current.writer.write_all(&line)?;
        current.bytes = current.bytes.saturating_add(length);
        self.cap.add(length);
        self.bytes_written = self.bytes_written.saturating_add(length);
        Ok(())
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

    /// Append a batch, one line per record, rotating before a line would
    /// carry the live file past `rotate_mb`.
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
    /// written; [`SinkError::Io`] as `write_one` gives it, with the lines
    /// before the failure already in the file.
    fn write_batch(&mut self, records: &[Record]) -> Result<(), SinkError> {
        let mut refused = Vec::new();
        for (position, record) in records.iter().enumerate() {
            if self.cap.admits(record.kind) {
                self.write_one(record)?;
            } else {
                self.cap.refuse();
                refused.push(position);
            }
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
    /// its interval, after a run or turn ends, and before `finish`. While
    /// the sink is still staging, each flush also touches the staging file:
    /// its time is what the retention reads, and the interval is the tick a
    /// live sink can always be counted on to reach — so a process alive for
    /// longer than the window keeps its directory, and one that died does
    /// not.
    ///
    /// # Errors
    ///
    /// [`SinkError::Io`] when the buffer cannot be written out.
    fn flush(&mut self) -> Result<(), SinkError> {
        if let Some(current) = self.writer.as_mut() {
            current.writer.flush()?;
            if self.session.is_none() {
                current
                    .writer
                    .get_ref()
                    .set_modified(SystemTime::now())
                    .ok();
            }
        }
        Ok(())
    }

    /// Move the live file to the session the recorder learned.
    ///
    /// `None` changes nothing. The first id moves the staging file into
    /// the session's directory — or appends to the file a resumed session
    /// already has — and a later, different id finishes the current file
    /// and opens a fresh staging one for the new session, so two sessions
    /// never share a file. An id equal to the current one is a no-op,
    /// which is what every `run.start` of the same session meets.
    ///
    /// # Errors
    ///
    /// As `adopt` and `switch_to` give it.
    fn rekey(&mut self, session: Option<Uuid>) -> Result<(), SinkError> {
        let Some(session) = session else {
            return Ok(());
        };
        if self.session == Some(session) {
            return Ok(());
        }
        if self.session.is_none() {
            self.adopt(session)
        } else {
            self.switch_to(session)
        }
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

impl From<std::io::Error> for SinkError {
    /// Carry an I/O error's own words into a sink error.
    ///
    /// The text is the OS's, kept whole, so the `telemetry.sink` record a
    /// failure produces says what the disk or the network said.
    fn from(err: std::io::Error) -> Self {
        Self::Io(err.to_string())
    }
}

/// Append the staged bytes to a resumed session's file, on a fresh line,
/// rolling the file back to its prior length if the append fails partway.
///
/// The target's last byte is read first: a hard crash mid-flush can leave
/// a partial trailing line, and a newline is put down before the staged
/// bytes unless the file already ends on one, so every staged line still
/// parses — the partial line above it stays, unparsable, for a reader to
/// skip. The prior length is the file's before that newline, so a rollback
/// removes both. A file the directory does not hold yet starts at zero; a
/// stat that fails for any other reason is the error, since a wrong prior
/// length would turn a later rollback into a truncation of the session. An
/// adoption that appends nothing marks the file written now: the retention
/// reads an old time as another process's session and may remove it.
///
/// # Errors
///
/// [`SinkError::Io`] when the file cannot be opened, written or synced;
/// after a failed write or sync the file is set back to its prior length
/// when the truncation succeeds. A truncation that itself fails is logged
/// and leaves the partial bytes, which the next adoption's line check
/// keeps from gluing to a staged record.
fn resume_into(target: &Path, staged: &[u8]) -> Result<(u64, BufWriter<File>), SinkError> {
    resume_into_with(target, staged, append_and_sync)
}

/// [`resume_into`] over an `append` the caller names.
///
/// The production `append` writes and syncs; a test's fails partway, so the
/// rollback after a partial write is reached by a pin.
///
/// # Errors
///
/// [`SinkError::Io`] as for [`resume_into`]: the target's stat, the open,
/// the leading newline or the `append`; after a failed `append` the file
/// is set back to its prior length when the truncation succeeds.
fn resume_into_with(
    target: &Path,
    staged: &[u8],
    append: impl FnOnce(&mut File, &[u8]) -> std::io::Result<()>,
) -> Result<(u64, BufWriter<File>), SinkError> {
    let prior = match fs::metadata(target) {
        Ok(meta) => meta.len(),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => 0,
        Err(error) => return Err(error.into()),
    };
    let mut resumed = open_append_private(target)?;
    let newline_first = prior > 0 && !ends_on_newline(target)?;
    if newline_first {
        resumed.write_all(b"\n")?;
    }
    if let Err(error) = append(&mut resumed, staged) {
        if let Err(truncate) = resumed.set_len(prior) {
            tracing::warn!(
                target: "dch::telemetry",
                %truncate,
                path = %target.display(),
                "a failed append could not be rolled back; the file keeps its partial bytes"
            );
        }
        return Err(error.into());
    }
    // An adoption that wrote nothing leaves no trace in the file's time,
    // which the retention reads as "another process may be writing this
    // one": the session just resumed is one this process writes, so it is
    // marked now. The append has held by here; a touch that fails is the
    // retention's business, never a reason to append again.
    if staged.is_empty()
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
    Ok((prior, BufWriter::new(resumed)))
}

/// Write `staged` and make it durable, as one step that either holds or
/// is rolled back.
///
/// # Errors
///
/// The write's or the sync's own I/O error, with nothing rolled back
/// here — `resume_into` does that.
fn append_and_sync(file: &mut File, staged: &[u8]) -> std::io::Result<()> {
    file.write_all(staged)?;
    file.sync_all()
}

/// Whether the file's last byte is a newline, read from its end.
///
/// A handle of its own, opened read-only: the appender is write-only, and
/// a reader seeking from the end leaves the append's cursor no concern.
///
/// # Errors
///
/// The OS error behind a file that cannot be opened, sought or read.
fn ends_on_newline(path: &Path) -> std::io::Result<bool> {
    let mut reader = File::open(path)?;
    let mut last = [0_u8; 1];
    reader.seek(SeekFrom::End(-1))?;
    reader.read_exact(&mut last)?;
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

/// The bytes of the rotated parts under `dir`, a resumed session's
/// earlier writing.
///
/// Summed best effort: a part whose size cannot be read is skipped and
/// said at `debug`, since the cap is a bound on what a session may still
/// write, and an unreadable part makes it looser by its size and nothing
/// else.
fn parts_bytes(dir: &Path) -> u64 {
    let Ok(entries) = fs::read_dir(dir) else {
        return 0;
    };
    entries
        .flatten()
        .filter(|entry| {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            name.starts_with("events.") && name.ends_with(".jsonl") && name != EVENTS_FILE
        })
        .filter_map(|entry| match entry.metadata() {
            Ok(meta) => Some(meta.len()),
            Err(error) => {
                tracing::debug!(
                    target: "dch::telemetry",
                    %error,
                    path = %entry.path().display(),
                    "a rotated part's size could not be read; the cap does not count it"
                );
                None
            }
        })
        .fold(0_u64, u64::saturating_add)
}

/// Copy `live` into a new part under the next free name in `dir`,
/// claiming the name exclusively.
///
/// A new file fails with `AlreadyExists` where a rename would replace, so
/// a part another process claimed between the listing and the creation
/// sends this to the next name; the listing is taken again each time,
/// since the other's part is in it by then. The part is private like the
/// live file, and the answer is its path with the byte count copied.
/// Bounded, so a directory that fills names as fast as they are listed
/// ends in an error rather than a loop.
///
/// # Errors
///
/// [`SinkError::Io`] when the live file cannot be opened or read, a part
/// cannot be created, written or synced, the directory cannot be listed, or
/// every name tried was taken.
fn claim_part(live: &Path, dir: &Path) -> Result<(PathBuf, u64), SinkError> {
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
    live: &Path,
    dir: &Path,
    mut between: impl FnMut(&Path),
) -> Result<(PathBuf, u64), SinkError> {
    let mut input = File::open(live)?;
    for _ in 0..64 {
        let part = next_part(dir)?;
        between(&dir.join(&part));
        let mut out = match create_new_private(&dir.join(&part)) {
            Ok(out) => out,
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error.into()),
        };
        let copied = std::io::copy(&mut input, &mut out)?;
        out.sync_all()?;
        return Ok((dir.join(part), copied));
    }
    Err(SinkError::Io(
        "64 part names were taken as fast as they were listed".to_string(),
    ))
}

/// The bytes of `live` past its first `copied` ones, as written to the
/// part.
///
/// What another process appended while the copy ran, kept for the emptied
/// live file's head; nothing when the file grew by none.
///
/// # Errors
///
/// [`SinkError::Io`] when the live file cannot be measured, opened or read
/// past `copied`.
fn tail_of(live: &Path, copied: u64) -> Result<Vec<u8>, SinkError> {
    let len = fs::metadata(live)?.len();
    if len <= copied {
        return Ok(Vec::new());
    }
    let mut file = File::open(live)?;
    file.seek(std::io::SeekFrom::Start(copied))?;
    let mut tail = Vec::new();
    std::io::Read::read_to_end(&mut file, &mut tail)?;
    Ok(tail)
}

/// The next rotation part's name in `dir`: one past the highest
/// `events.NNNN.jsonl` there.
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
/// The window is time, not liveness. A live session idle for longer than a
/// day — a TUI left open after its last run — is a candidate like any
/// other: once `keep` newer sessions exist, another process's retention
/// removes its directory, and the process that holds it goes on writing
/// into the unlinked file until its next rotation fails.
const RECENT_SESSION: Duration = Duration::from_hours(24);

/// Apply the retention to `root`: keep the `keep` newest session
/// directories other than `live`, delete the rest, and reclaim stale
/// staging directories — all as well as may be.
///
/// Newest by the last write to the session's events files, which every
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

/// The last write into `dir`: the newest of its events files' times, or
/// `None` when it holds none and is no session of this sink's.
///
/// The directory's own time is deliberately not consulted: it moves on any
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
            let written = entry.metadata()?.modified()?;
            newest = Some(newest.map_or(written, |seen| seen.max(written)));
        }
    }
    Ok(newest)
}

/// Whether `name` is an events file: the live `events.jsonl`, or a rotated
/// `events.NNNN.jsonl` part.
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

/// Remove every staging directory under `pending` that nothing has
/// written to for the recent window.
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

#[cfg(test)]
mod tests {
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt as _;
    use std::time::{Duration, SystemTime};

    use serde_json::json;

    use super::*;
    use crate::test_support::{SESSION_X, SESSION_Y, record};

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
        let mut claims = 0;
        let (part, copied) = claim_part_with(&live, &session_dir, |offered| {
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
        // The copy reads the live file to its end; a line that lands after
        // that, before the emptying, is the tail the emptying keeps at the
        // head of the live file, so no writer's line is lost to a rotation
        // it did not make.
        let dir = tempfile::tempdir().expect("a tempdir");
        let live = dir.path().join("events.jsonl");
        std::fs::write(&live, b"first\nsecond\n").expect("the live file");
        let (_part, copied) = claim_part(&live, dir.path()).expect("the claim stands");
        std::fs::OpenOptions::new()
            .append(true)
            .open(&live)
            .expect("the live file opens")
            .write_all(b"late\n")
            .expect("another writer appends after the copy read its fill");
        let tail = tail_of(&live, copied).expect("the tail");
        assert_eq!(
            tail, b"late\n",
            "the late line is the tail the emptying keeps"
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
    fn a_failed_append_leaves_the_file_whole_and_the_retry_appends_once() {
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
        let staged = sink.staged_bytes().expect("the staged bytes read");
        let half = |file: &mut File, bytes: &[u8]| -> std::io::Result<()> {
            let cut = bytes.len() / 2;
            file.write_all(&bytes[..cut])?;
            Err(std::io::Error::other("the disk filled mid-write"))
        };
        assert!(
            resume_into_with(&target, &staged, half).is_err(),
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
            sink.staged_bytes().expect("the staged bytes read").len(),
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
