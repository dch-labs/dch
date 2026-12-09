//! The sink every destination implements, and the per-session byte cap a
//! sink applies to content.
//!
//! A sink is owned by the recorder thread alone: nothing else calls it,
//! nothing it does can fail the run, and every error it returns is
//! counted and reported by the recorder, never propagated to a producer.

use uuid::Uuid;

use crate::config::ContentPolicy;
use crate::record::{Kind, Record};

pub mod file;
#[cfg(feature = "http-sink")]
pub mod http;

/// Where a batch of records goes.
///
/// The recorder calls the methods in one order — `rekey` when the session
/// changes, `write_batch` for each batch, `flush` on the interval,
/// `finish_within` once at the end, its default calling `finish` — and an
/// error from any of them is the recorder's to report, never the caller's
/// to see.
pub trait Sink: Send {
    /// The sink's name, the key its byte count is reported under.
    ///
    /// A `&'static str`: it is written into records, so it cannot be borrowed
    /// from the sink.
    fn name(&self) -> &'static str;

    /// Whether the sink takes records of this kind.
    ///
    /// Asked of every record in every batch; a sink that takes everything
    /// answers a constant.
    fn accepts(&self, kind: Kind) -> bool;

    /// Whether the sink refuses `record` for more than its kind.
    ///
    /// Asked before a record is written to a sink and before a notice is
    /// queued on one; a sink that judges by the kind alone answers `false`,
    /// and the http sink — which refuses the telemetry's own reports of
    /// its losses — is the one that does not. A refused record is never
    /// stripped, sent or counted for that sink.
    fn refuses(&self, _record: &Record) -> bool {
        false
    }

    /// Whether the sink takes `record`: its kind accepted, and nothing else refusing it.
    ///
    /// What the recorder asks of every record in every batch.
    fn takes(&self, record: &Record) -> bool {
        self.accepts(record.kind) && !self.refuses(record)
    }

    /// Write a batch, in `seq` order.
    ///
    /// Called once per batch per sink, records in `seq` order, never with an
    /// empty slice. A sink that fails the batch should have written nothing
    /// of it when it can, so the recorder's count of what was handed over
    /// stays the truth of what the file holds.
    ///
    /// # Errors
    ///
    /// [`SinkError::Full`] when the sink's own cap refused some of the
    /// batch, naming the positions it refused — the rest is written, and
    /// the recorder counts what was written record by record from them;
    /// the destination's error otherwise.
    fn write_batch(&mut self, records: &[Record]) -> Result<(), SinkError>;

    /// Push what was written to its destination.
    ///
    /// Called on the recorder's flush interval and once more just before
    /// `finish_within`. A sink that buffers must make every accepted record
    /// visible to a reader of the destination here — unless it posts on an
    /// interval of its own, as the http sink does, which answers only its
    /// standing failure here and drains at `finish_within`; one that writes
    /// through may do nothing.
    ///
    /// # Errors
    ///
    /// The destination's error.
    fn flush(&mut self) -> Result<(), SinkError>;

    /// Learn the session the following records belong to; `None` returns the sink to no session.
    ///
    /// Called when a record names a session different from the one the
    /// recorder last passed — a `run.start`, or any record's envelope —
    /// and again — at most once a tick — while a
    /// sink cannot make the switch, until it does. `None` is the rollback of
    /// a session a host adopted ahead of a run that did not commit: the
    /// records that follow are stamped with none, and a sink that files by
    /// session stages afresh for whichever session names one; a sink that
    /// files nothing by session keeps writing as it was. The records that
    /// follow belong to the new session once it is made.
    ///
    /// # Errors
    ///
    /// The destination's error — a file that cannot be moved or opened.
    fn rekey(&mut self, session: Option<Uuid>) -> Result<(), SinkError>;

    /// Make the rekey within `bound`: the recorder's exit asking once more.
    ///
    /// What [`Self::rekey`] asks, with the time the recorder may spend on
    /// it — the exit's last attempt at a rekey a sink still owes, made
    /// before the held records are booked, under what is left of the stop's
    /// budget. The attempt is the exit's courtesy: the close and the healthy
    /// sinks' finishes must not wait out a disk that will not answer, so a
    /// sink whose rekey can block — on a device's sync, a destination's
    /// answer — overrides this, reads the bound itself and answers an error
    /// when it runs out first, the sink left as it was; the recorder then
    /// books what the sink held as it would have without the attempt. The
    /// default is [`Self::rekey`] itself and enforces nothing: a sink whose
    /// rekey is its own quick answer needs no bound.
    ///
    /// # Errors
    ///
    /// The destination's error, as [`Self::rekey`] gives it; or the bound
    /// running out with the switch not made.
    fn rekey_within(
        &mut self,
        session: Option<Uuid>,
        bound: std::time::Duration,
    ) -> Result<(), SinkError> {
        let _ = bound;
        self.rekey(session)
    }

    /// The session whose file the sink's next write lands in, as the sink itself knows it.
    ///
    /// `keyed` is the recorder's reading — the session of the last rekey that
    /// succeeded — and is the answer of every sink whose writes land where
    /// that reading says. A sink whose writes can land elsewhere answers the
    /// place: the file sink after a failed adoption is on the named
    /// session's staging file, not on the file of the key the recorder still
    /// holds, and a record of another session must not be written there.
    fn destination(&self, keyed: Option<Uuid>) -> Option<Uuid> {
        keyed
    }

    /// Flush and make everything written durable: what [`Self::finish_within`] asks by default.
    ///
    /// The last call the sink receives when it keeps that default, after a
    /// final flush. A sink that overrides `finish_within` runs its own end
    /// there and is never called here by the recorder, so its durability
    /// work belongs in the override. A sink that cannot make everything
    /// durable must still return, since the recorder's shutdown waits on
    /// `finish_within` within its bound.
    ///
    /// # Errors
    ///
    /// The destination's error.
    fn finish(&mut self) -> Result<(), SinkError>;

    /// Make everything written durable, within `bound`.
    ///
    /// The last call the sink receives, after a final flush: what
    /// [`Self::finish`] asks, with the time the recorder may spend on it.
    /// A sink that posts to a destination waits here for what it still
    /// holds and answers [`SinkError::Io`] when the bound runs out first; a
    /// sink with nothing to wait for ignores the bound. The default calls
    /// `finish` and enforces nothing: a sink whose `finish` can block — on
    /// a device's sync, a destination's answer — overrides this and reads
    /// the bound itself.
    ///
    /// # Errors
    ///
    /// The destination's error, or the bound running out with work undone.
    fn finish_within(&mut self, bound: std::time::Duration) -> Result<(), SinkError> {
        let _ = bound;
        self.finish()
    }

    /// The records the sink's own cap refused since the current session began.
    ///
    /// Read for the drop report; a sink without a cap refuses nothing. The
    /// recorder reports the difference between two readings as the
    /// `session_cap` figure of a drop report, and takes a reading before
    /// every rekey: a sink that starts its counter over with a session has
    /// the session before reported first, so no refusal is lost to the
    /// reset.
    fn refused(&self) -> u64 {
        0
    }

    /// The bytes the sink has written since it opened, for the snapshot.
    ///
    /// Zero for a sink that does not count.
    fn bytes_written(&self) -> u64 {
        0
    }

    /// The policy an export sink records under, or `None` for a sink that keeps records on the machine.
    ///
    /// A sink that answers with a policy sends its records off the machine,
    /// and the recorder hands it a copy of every batch with the content that
    /// policy does not capture removed — the kind's gated field unless the
    /// class is captured, and `trace.event`'s message and `run.end`'s
    /// unfinished input always. The file sink answers `None` and writes the
    /// operator's own records as the recorder scrubbed them.
    fn export(&self) -> Option<&ContentPolicy> {
        None
    }

    /// Whether this sink can lose a batch it has taken, on its own time.
    ///
    /// The HTTP batcher gives batches up when its retries run out or the
    /// exit's bound does, after the recorder counted them written; a file
    /// sink's batch is on disk when it answers. A sink that can shapes what
    /// the recorder's observers write: a `turn.history` delta over a prefix
    /// such a sink may have lost would leave a reader with a gap no reset
    /// marks, so with one configured every history is whole.
    fn may_lose_batches(&self) -> bool {
        false
    }

    /// Learn the recorder's bookkeeping side, once the recorder stands.
    ///
    /// The sinks are built before the recorder is, so a sink that needs the
    /// recorder — to book a drop it makes on its own time, or to say a
    /// notice — receives its [`SinkSide`](crate::SinkSide) here, right after the recorder is
    /// spawned: the shared counters, and a weak view of the handle for the
    /// notice, upgraded for one call and dropped again. Never the handle
    /// itself, whose sender a sink in the recorder outlives every producer
    /// with: kept, it would hold the queue open with nothing left to read
    /// it. A sink that needs nothing of the recorder ignores the side.
    fn set_handle(&self, _side: crate::handle::SinkSide) {}
}

/// Why a sink could not take what the recorder handed it.
///
/// Reported and counted, never propagated: the recorder may write a
/// `telemetry.sink` record about it and the run goes on.
#[derive(Debug, thiserror::Error)]
pub enum SinkError {
    /// The destination failed: the OS or the network, with its own words.
    ///
    /// The sink stays in the run; a flaky disk may come back.
    #[error("{0}")]
    Io(String),

    /// The sink's byte cap for the session is reached: content records were refused and counted.
    ///
    /// Everything else was written. The payload names the refused records by
    /// their positions in the
    /// batch as the sink was given it, so the recorder's count of what was
    /// written holds record by record. Refusals are counted on the sink
    /// (`Sink::refused`) and reported by the recorder as the `session_cap`
    /// figure of a drop report; the batch that triggered it has already
    /// written everything else.
    #[error("the session reached its byte cap")]
    Full(Vec<usize>),

    /// The destination failed partway through a batch: the first `written` records are on it.
    ///
    /// The rest are not, counting past the positions in `refused`. Counted over
    /// the records the sink accepts, as the sink saw them.
    /// `refused` names the positions a session cap turned away before the
    /// write, as [`Self::Full`] would name them alone: the recorder books
    /// them as that error's and never retries them, counts the written
    /// ones, and writes nothing more of the rest. What becomes of the
    /// unwritten tail depends on the path: a dispatch hands an ordinary
    /// batch over once, so its tail is neither queued nor retried — booked
    /// undelivered under the recorder's own reason, the loss in the drop
    /// total and in the next drop report beside the failure's notice; and
    /// a delivery of a held list is the one path that retries, so the
    /// unwritten, non-refused tail returns to the pending list ahead of
    /// what waited, producer records held for a rekey among them, to be
    /// offered again with the next delivery, and none lands twice. The
    /// words are the destination's own.
    #[error("{error} (the first {written} records were written, {refused:?} refused)")]
    Partial {
        /// How many of the records the sink accepts are on the destination.
        ///
        /// Counted from the first of them, so the recorder's count of what
        /// was written holds record by record against the file.
        written: usize,

        /// The positions a session cap turned away before the write.
        ///
        /// Among the records the sink accepted, as the sink saw them — the
        /// shape [`Self::Full`] names when it stands alone.
        refused: Vec<usize>,

        /// The destination's own words for the failure.
        ///
        /// Kept whole, so the notice the recorder writes says what the disk
        /// or the network said.
        error: String,
    },

    /// The sink took itself out of the run.
    ///
    /// The cause is a configuration the destination rejected or a failure it
    /// will not recover from. The recorder marks the sink inactive and writes
    /// nothing more to it, not even the notice that says so; the other sinks carry on. The
    /// text names the reason, as the destination gave it.
    #[error("{0}")]
    Disabled(String),

    /// The sink gave the batch up: nothing of it was written, and the sink stays in the run.
    ///
    /// A full outbox, a destination that failed every attempt, or a batch
    /// set aside at shutdown: the payload names the reason with one of the
    /// recorder's drop words, and the recorder books every record of the
    /// batch under it — in the dropped total and in the per-reason `drops`
    /// of the next drop report. Not the session cap's word: [`Self::Full`]
    /// is booked as a cap refusal, and an outbox must never borrow it.
    #[error("the sink dropped the batch: {reason}")]
    Dropped {
        /// Why the batch was given up, in the recorder's drop vocabulary.
        ///
        /// One of the words a drop report's `drops` list carries, so the
        /// recorder books every record of the batch under it.
        reason: &'static str,
    },
}

/// The per-session byte cap: what a session has written so far against its limit.
///
/// The cap decides which records that stops: only content-bearing records —
/// a record-level content class or a gated
/// field — are refused once the cap is reached; metadata keeps flowing so
/// the session's shape survives in the file even when its bulk does not.
/// The session's own files hold the full text of a tool result in any
/// case, so a refused record loses the telemetry copy and nothing else.
#[derive(Debug, Clone)]
pub struct SessionCap {
    /// The limit in bytes.
    ///
    /// The option is given in mebibytes; this is the same number as the sink
    /// counts in.
    limit: u64,

    /// The bytes written so far in the session.
    ///
    /// Every line the sink wrote, the envelope included.
    written: u64,

    /// The content-bearing records refused so far.
    ///
    /// Reported as the `session_cap` figure of a drop report.
    refused: u64,

    /// Whether the session's use is known from a complete read of its files.
    ///
    /// `false` after a scan that could not be completed: the count in
    /// `written` is then no measure of the session, and content is refused
    /// — metadata still flows — until a complete scan establishes it.
    established: bool,
}

impl SessionCap {
    /// A cap of `limit_bytes`; a limit of zero refuses content from the first record.
    ///
    /// The sink converts its mebibyte option into bytes once and hands the
    /// number here; nothing is refused until the sink itself has written past
    /// the limit.
    #[must_use]
    pub fn new(limit_bytes: u64) -> Self {
        Self {
            limit: limit_bytes,
            written: 0,
            refused: 0,
            established: true,
        }
    }

    /// A cap for a session whose file already holds `written` bytes.
    ///
    /// For a session resumed from a file this process did not fill through
    /// its own cap — an orphaned staging file taken back — so the bytes on
    /// disk count against the limit from the first record.
    #[must_use]
    pub fn resumed(limit_bytes: u64, written: u64) -> Self {
        Self {
            limit: limit_bytes,
            written,
            refused: 0,
            established: true,
        }
    }

    /// Count `bytes` written in this session.
    ///
    /// Called once per line, with the line's length.
    pub fn add(&mut self, bytes: u64) {
        self.written = self.written.saturating_add(bytes);
    }

    /// Whether a record of this kind may still be written.
    ///
    /// Metadata is always admitted; content only under the limit. With no
    /// bytes of this group pending; a sink that charges the cap as it
    /// commits asks [`Self::admits_pending`] instead, so a group buffered
    /// but not yet written still counts against the next record.
    #[must_use]
    pub fn admits(&self, kind: Kind) -> bool {
        self.admits_pending(kind, 0)
    }

    /// Whether this record may be written with `pending` bytes of its group buffered ahead.
    ///
    /// The record is read by its payload as well as its kind. A `turn.start`
    /// that carries no query is a boundary, not content, and
    /// is admitted past the limit as any metadata is — the timeline keeps
    /// its start beside the `turn.end` that always reaches the file. A
    /// `run.end` past the limit is admitted for its counters, on the
    /// understanding that the caller withholds its `unfinished_input`.
    #[must_use]
    pub fn admits_record(&self, record: &Record, pending: u64) -> bool {
        if self.admits_pending(record.kind, pending) {
            return true;
        }
        match record.kind {
            Kind::TurnStart => record.data.get("query").is_none(),
            Kind::RunEnd => true,
            _ => false,
        }
    }

    /// Whether `pending` more buffered bytes still leave the limit room.
    ///
    /// The question every admission asks of the bytes; a metadata record is
    /// admitted whatever it answers, and a `run.end` admitted past the
    /// limit is written without its prompt text.
    #[must_use]
    pub fn has_room(&self, pending: u64) -> bool {
        self.established && self.written.saturating_add(pending) < self.limit
    }

    /// Whether a record may be written with `pending` bytes of its group buffered ahead.
    ///
    /// The limit reads the committed bytes and the buffered ones together,
    /// so a group in flight refuses what a committed one would.
    #[must_use]
    pub fn admits_pending(&self, kind: Kind, pending: u64) -> bool {
        self.has_room(pending) || !kind.is_content_bearing()
    }

    /// Set the committed bytes to what the session's files hold.
    ///
    /// Read again under the write lock before a batch is admitted: two
    /// processes resuming one session each keep a count of their own
    /// writes, and one would admit content past the limit the other has
    /// already reached.
    pub fn set_written(&mut self, written: u64) {
        self.written = written;
        self.established = true;
    }

    /// Withhold content until a complete scan establishes the session's use.
    ///
    /// The count known so far stands, and metadata keeps flowing.
    pub fn withhold(&mut self) {
        self.established = false;
    }

    /// Whether a complete scan has established the session's use.
    ///
    /// `false` while content is withheld; a rotation, which needs the same
    /// directory listing the scan could not make, waits with it.
    #[must_use]
    pub fn established(&self) -> bool {
        self.established
    }

    /// Count one refused content record.
    ///
    /// Once per refused record, never per batch.
    pub fn refuse(&mut self) {
        self.refused = self.refused.saturating_add(1);
    }

    /// The content records refused so far.
    ///
    /// The total since the session opened.
    #[must_use]
    pub fn refused(&self) -> u64 {
        self.refused
    }

    /// Whether the cap is reached.
    ///
    /// True once the written count reaches the limit; content is refused
    /// from then on, so a record that exactly fills the file is the last
    /// one admitted.
    #[must_use]
    pub fn is_full(&self) -> bool {
        self.written >= self.limit
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_reached_cap_refuses_a_delta_record_and_admits_the_stream_beside_it() {
        // A delta record carries up to 4 KiB of the model's output, so it is
        // content the cap refuses; the `model.stream` metadata reported
        // beside it keeps flowing, as the session's shape must.
        let cap = SessionCap::new(0);
        assert!(
            !cap.admits(Kind::ModelTextDelta),
            "a reached cap refuses a text delta"
        );
        assert!(
            !cap.admits(Kind::ModelThinkingDelta),
            "and a thinking delta"
        );
        assert!(
            cap.admits(Kind::ModelStream),
            "but admits the stream's metadata"
        );
        assert!(cap.admits(Kind::TurnEnd), "and the turn's end");
    }
}
