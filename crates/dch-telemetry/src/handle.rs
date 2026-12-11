//! The producer side: the handle every emitter writes through, and the
//! state it shares with the recorder thread.
//!
//! `record` is all a producer ever runs — the policy check, the stamping,
//! one `try_send` — so the engine and the UI never wait on telemetry and
//! never pay for a large payload: scrubbing and capping happen on the
//! recorder thread. A disabled handle is a `None` behind an `Arc`, and
//! every method on it is a constant.

use std::collections::BTreeMap;
use std::sync::Weak;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, SyncSender, TrySendError};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use loopctl::metrics::MetricsObserver;
use uuid::Uuid;

use crate::config::ContentPolicy;
use crate::record::{Kind, Parts, Record, Recorded};
use crate::recorder::{Item, SessionItem, SharedClock, ShutdownReport, StopRequest};

/// How a stamped record fared with the queue.
///
/// The handle's own answer, before it is told to a producer as
/// [`Recorded`].
enum Sent {
    /// The queue took it, under this sequence number.
    ///
    /// It will be handed to the sinks unless the process ends first.
    Queued(u64),

    /// A full or closed queue turned it away.
    ///
    /// Counted, and reported in the next `telemetry.dropped`.
    Dropped,
}

/// The reasons a batch is given up, as the drop report spells them.
///
/// The http sink's own words: its outbox, its exhausted retries, the batch
/// a rejection disabled it mid-flight, and the batch it set aside at
/// shutdown; and the recorder's word for a batch a sink's write left
/// uncommitted, [`WRITE_FAILED`]. The queue-full drop and the session cap
/// have their named fields in the report and are not in the table; a sink
/// naming a reason the table does not hold is counted in the dropped total
/// alone.
/// The recorder's own reason for a record a sink's write left uncommitted.
///
/// One of [`DROP_REASONS`], so a drop report carries the loss beside the
/// sink's own words: the failure's notice says a write failed, and the
/// report says how many records went with it. Committed records and the
/// cap's refusals are not under it — written, and the cap's own figure.
pub(crate) const WRITE_FAILED: &str = "write_failed";

pub(crate) const DROP_REASONS: [&str; 5] = [
    "http_outbox",
    "http_retry_exhausted",
    "http_rejected",
    "http_shutdown",
    WRITE_FAILED,
];

/// What the handles and the recorder share, with no sender in it.
///
/// The queue's sender lives in [`Inner`], behind the handles alone, so that
/// the last handle's departure closes the queue and the recorder's loop
/// ends; this part holds only what both sides read or count through, every
/// field atomic or behind a short mutex, so a producer never waits on the
/// recorder.
pub(crate) struct Shared {
    /// The next record's sequence number; the first record is 1.
    ///
    /// Fetched under the sending lock, so the numbers' order is the
    /// queue's order.
    seq: AtomicU64,

    /// The policy every `record` is checked against.
    ///
    /// A copy of the options' policy, read on every call without a lock.
    pub(crate) policy: ContentPolicy,

    /// The longest string a field may carry, for the host that sizes its capture against it.
    ///
    /// The options' figure, kept as it was given so a handle can answer
    /// without reaching into the recorder thread.
    pub(crate) max_field_bytes: usize,

    /// The session the following records belong to, published by the `run.start` that names one.
    ///
    /// Read under a short mutex on every `record`; `None` until the first
    /// run, which the envelope carries as `null`.
    session: Mutex<Option<Uuid>>,

    /// The clock the stamping reads.
    ///
    /// Both stamps on a record come from it: the wall clock for `ts`, the
    /// monotonic one for `mono_ns`.
    pub(crate) clock: SharedClock,

    /// Held across stamping and sending, so the queue's order is the sequence's order.
    ///
    /// A plain `Mutex<()>` rather than a sequence of atomics: the stamping
    /// reads two clocks and a session and then sends, and only a lock makes
    /// that one step. It is held for microseconds and never across the
    /// recorder, so producers wait on each other only as long as a stamp
    /// takes.
    sending: Mutex<()>,

    /// The records the queue took.
    ///
    /// The first figure of the shutdown report.
    queued: AtomicU64,

    /// The records the queue admits at once.
    ///
    /// The configured bound. The channel is
    /// [`RESERVED_SLOTS`](crate::recorder::RESERVED_SLOTS) deeper, and the
    /// depth beyond it is the control items' alone.
    record_slots: u64,

    /// The records and session items in the queue, sent and not yet taken.
    ///
    /// Counted in under the sending lock by whoever sends one, and out as
    /// the recorder takes it: a producer is admitted only while fewer than
    /// `record_slots` stand, so the channel's extra slot is always free for
    /// the next session item. Read a moment late — the recorder counts an
    /// item out only once it has it in hand — which turns a record away
    /// early at worst, and never lets the reserve be taken.
    in_queue: AtomicU64,

    /// The stops in the queue, sent and not yet taken.
    ///
    /// Counted apart from `in_queue`, which is the records' admission and
    /// must stay exact for it: a stop takes a channel slot without taking
    /// an admission slot. Read by the owed word's taking together with
    /// `in_queue`, since a stop still queued is an item the word must not
    /// overtake — the forced close it carries belongs to the session the
    /// word would move the sinks off.
    stops_in_queue: AtomicU64,

    /// Every record dropped, by any path: a full or closed queue, a sink, or the exit.
    ///
    /// The paths are a full or closed queue's refusals, every record a sink
    /// gave up, every record the recorder itself could not place — a snapshot
    /// whose session the sink left before it was delivered — and every record
    /// the exit found still in an open queue after the sinks finished. Read
    /// again at shutdown for the report and the close; the drop
    /// reports read the two halves below, each against its own last
    /// reading, so no figure of theirs is derived from two counters a
    /// sink's thread may move between, and the exit's own loss is in no
    /// report.
    dropped: AtomicU64,

    /// The records a full or closed queue turned away.
    ///
    /// The queue's half of `dropped`, kept on its own so the drop report
    /// reads it without subtracting the sinks' half from the total: the
    /// producers bump it, the recorder reads the difference.
    queue_dropped: AtomicU64,

    /// Whether the recorder has stopped taking records.
    ///
    /// Set by the recorder as its loop ends, read by every `record` under
    /// the sending lock: from then a record is refused at the handle, its
    /// number consumed and the refusal booked like a full queue's, so a
    /// producer that keeps sending can no longer delay the finish.
    closed: AtomicBool,

    /// Whether any sink configured can lose a batch on its own time.
    ///
    /// Set by the recorder once, from its sinks, before the first record;
    /// read by the observers through [`TelemetryHandle::lossy_sinks`].
    lossy: AtomicBool,

    /// Whether a `turn.history` reached no sink, since the last turn ended.
    ///
    /// Set by the recorder when every active sink refused or failed a
    /// history record, and taken by the observer at the next turn's end:
    /// the prefix the baseline claims is on record nowhere, so that
    /// history is written whole. One-shot — a later history that lands
    /// leaves the delta path as it was.
    history_lost: AtomicBool,

    /// The sequence number of the last `turn.history` every active sink has written.
    ///
    /// Set by the recorder as the history lands in all of them, and taken
    /// by the observer at its next turn's end: the baseline that history
    /// covered is confirmed by it, and only a confirmed baseline is a
    /// delta's starting point. Keyed on the record — its sequence number is
    /// the process's one — never on its turn, which another run of the same
    /// session numbers alike.
    history_delivered: std::sync::Mutex<Option<u64>>,

    /// The session item the queue refused, kept for the recorder to apply.
    ///
    /// Set under the sending lock when a session word finds the queue's
    /// control slot taken by an unread word — the queue holding a record and
    /// that word, as a one-slot queue does behind a held sink — and replaced,
    /// under the same lock, by every later word the host sends while it
    /// stands: a record is refused while a word is owed and a stop is not
    /// sent, so nothing can stand between the two words, and the later one is
    /// the whole of what the host asked since. The word is kept as it was, a
    /// switch to a session or the return to none, from either arm of the
    /// handle; the recorder takes it under the sending lock, once nothing
    /// counted stands in the queue — behind everything sent before it — and
    /// applies it before a normal close is written — a forced close is
    /// written first, and the word follows it in that tick — and admission
    /// stays shut while it stands, so no record queues behind it. A queue
    /// that took the word never sets it.
    owed: Mutex<Option<SessionItem>>,

    /// The session the host keys its transcript by, when it differs from the engine's own.
    ///
    /// A resumed session's transcript keeps the restored id while the rebuilt
    /// engine mints another; the observer publishes this one in `run.start`
    /// instead, so the recorder files the run under the transcript's session
    /// and the continuation appends to the restored file.
    session_override: Mutex<Option<Uuid>>,

    /// The records the sinks gave up, by [`DROP_REASONS`] entry.
    ///
    /// A fixed table, so a reason is an index and counting one needs no
    /// lock; the drop report reads the differences since its last reading.
    drops: [AtomicU64; DROP_REASONS.len()],
    /// The batches the Langfuse ingest dropped without counting, as dch's own layer saw it.
    ///
    /// Upstream counts evictions alone; a 4xx or an exhausted ladder is
    /// lost with a warning and no counter, and dch's log is off by default,
    /// so the binary's layer counts them here for the close.
    langfuse_losses: AtomicU64,

    /// The exporter's guard, opaque to the crate, for the exit to flush and drop off the runtime.
    ///
    /// Set once by the binary as it builds an exporter whose guard must not
    /// be dropped on the runtime thread (the Langfuse flusher would be
    /// starved); the exit takes it, flushes it on the runtime, and drops it
    /// in a blocking closure. Unset, an exit has none to move.
    export_guard: Mutex<Option<Box<dyn std::any::Any + Send>>>,

    /// The exporters' figures for the close, set once before the close.
    ///
    /// One object per exporter (`{ "langfuse": { "evicted": n, "batches_lost": m } }`),
    /// handed over by the exit after its flush and read by the close; unset
    /// when no exporter stood, so a close without one carries no `export`.
    export_figures: OnceLock<serde_json::Value>,

    /// The exporters' flush, set by the binary once an exporter stands.
    ///
    /// Set once: the `OpenTelemetry` layer's shutdown consumes the layer, so
    /// the exit sites reach it through the handle rather than through a
    /// copy of their own. Unset, an exit flushes nothing.
    export_flush: OnceLock<ExportFlush>,

    /// Stop requests that reached the queue, for the recorder's pins.
    ///
    /// A test's observable: a stop is queued before its caller blocks on the
    /// reply, so a pin waits on this count rather than sleeping and hoping
    /// the other thread was scheduled.
    #[cfg(test)]
    stops_queued: AtomicU64,

    /// The records the sinks were handed, kept by the recorder.
    ///
    /// Counted as records leave the queue; the recorder's own notices are
    /// not among them.
    written: AtomicU64,

    /// The sink errors the recorder counted.
    ///
    /// One per failed call to a sink — writes, flushes, finishes and
    /// rekeys; a notice delivery retried after a refusal is not counted
    /// again.
    sink_errors: AtomicU64,

    /// When the recorder started, for the session's elapsed time.
    ///
    /// Taken when the shared state is made, which is when the recorder
    /// thread is spawned; the totals read it as milliseconds since.
    started: Instant,

    /// The records the sinks took, by kind.
    ///
    /// Counted once per record when a batch is taken — a dispatch's batch
    /// as the sinks write it, the recorder's own records as they are
    /// delivered — the recorder's self records excepted
    /// ([`Shared::is_self`]); kept under one lock, taken once per batch. A
    /// reader of [`Shared::totals`] compares these figures with the file's
    /// own counts.
    by_kind: Mutex<BTreeMap<&'static str, u64>>,

    /// loopctl's metrics observer, when the recorder was spawned with one.
    ///
    /// Set once at spawn, before the first handle is cloned, and read by
    /// [`TelemetryHandle::metrics_observer`]: the binary registers it on a
    /// runner as a second observer, so the engine's callbacks fill the
    /// rollup a snapshot carries.
    metrics_observer: Option<Arc<MetricsObserver>>,
}

impl Shared {
    /// A shared state with its counters at zero and its sequence at one.
    ///
    /// The sequence starts at one, so the first record is 1 and the counters
    /// a reader sees after a run count records, not increments; the session
    /// is unknown until a `run.start` names one, and no loopctl observer is
    /// kept until [`Shared::with_observer`] names one.
    pub(crate) fn new(policy: ContentPolicy, clock: SharedClock, max_field_bytes: usize) -> Self {
        Self {
            seq: AtomicU64::new(1),
            policy,
            max_field_bytes,
            session: Mutex::new(None),
            clock,
            sending: Mutex::new(()),
            queued: AtomicU64::new(0),
            record_slots: u64::MAX,
            in_queue: AtomicU64::new(0),
            stops_in_queue: AtomicU64::new(0),
            dropped: AtomicU64::new(0),
            queue_dropped: AtomicU64::new(0),
            closed: AtomicBool::new(false),
            lossy: AtomicBool::new(false),
            history_lost: AtomicBool::new(false),
            history_delivered: std::sync::Mutex::new(None),
            owed: Mutex::new(None),
            session_override: Mutex::new(None),
            drops: std::array::from_fn(|_| AtomicU64::new(0)),
            langfuse_losses: AtomicU64::new(0),
            export_guard: Mutex::new(None),
            export_figures: OnceLock::new(),
            export_flush: OnceLock::new(),
            #[cfg(test)]
            stops_queued: AtomicU64::new(0),
            written: AtomicU64::new(0),
            sink_errors: AtomicU64::new(0),
            started: Instant::now(),
            by_kind: Mutex::new(BTreeMap::new()),
            metrics_observer: None,
        }
    }

    /// The same state, keeping loopctl's observer for the handle to hand out.
    ///
    /// Called by the spawn that has the hooks, before the state is shared
    /// and the first handle cloned; `None` keeps what `new` made.
    pub(crate) fn with_observer(mut self, observer: Option<Arc<MetricsObserver>>) -> Self {
        self.metrics_observer = observer;
        self
    }

    /// The same state, admitting `slots` records into the queue at once.
    ///
    /// Called by the spawn that makes the channel, with the bound the
    /// channel was made [`RESERVED_SLOTS`](crate::recorder::RESERVED_SLOTS)
    /// beyond; a state made without it admits without bound, as one with no
    /// producers to refuse.
    pub(crate) fn with_record_slots(mut self, slots: usize) -> Self {
        self.record_slots = u64::try_from(slots).unwrap_or(u64::MAX);
        self
    }

    /// Whether the queue admits one more record.
    ///
    /// Asked under the sending lock, with the count that lock makes exact
    /// for a sender: fewer than the bound in the queue, and no session item
    /// owed — while one stands, its place in the order is not yet taken, and
    /// a record admitted now would queue behind it. A record refused here is
    /// an admission refusal, booked with the queue's own as a full queue's
    /// is. A session item itself is never refused this way: it is what the
    /// reserve is for, and while a word stands owed a later one takes the
    /// owed slot's place instead of the queue's.
    pub(crate) fn room_for_a_record(&self) -> bool {
        self.owed().is_none() && self.in_queue.load(Ordering::Relaxed) < self.record_slots
    }

    /// The session item the queue refused, if one still stands owed.
    ///
    /// Asked under the sending lock by the senders — a record's admission, a
    /// later word's enqueue, a stop's attempt — which stay behind it while a
    /// word stands: its place in the queue's order is not yet taken.
    pub(crate) fn owed(&self) -> Option<SessionItem> {
        *self
            .owed
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Keep a session item the queue refused, or that found an older one owed, for the recorder to apply.
    ///
    /// The later of two replaces the earlier: the handles' session is the
    /// later one's already, and an earlier word replayed after it would move
    /// the sinks back.
    pub(crate) fn owe(&self, item: SessionItem) {
        *self
            .owed
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(item);
    }

    /// Take the session item the queue refused, once nothing counted stands in the queue.
    ///
    /// Called by the recorder at the end of a tick's drain and after the
    /// exit's first drain, holding nothing it has taken. The taking and the
    /// emptiness check are one critical section under the sending lock: a
    /// word is owed under that lock, every record, session item and stop is
    /// counted in under it, and nothing is sent while a word stands — so,
    /// the lock held and both counts at zero, every item sent before the
    /// word has been taken and acted on, a queued stop included, whose
    /// forced close the word must not get ahead of. The word is read once
    /// and cleared by the reading, so it is applied exactly once; `None`
    /// while anything counted is still queued.
    pub(crate) fn take_owed(&self) -> Option<SessionItem> {
        let _sending = self.hold_sending();
        self.take_owed_locked()
    }

    /// [`Shared::take_owed`] for a caller that holds the sending lock.
    ///
    /// The same reading under the same condition, made without taking the
    /// lock again: the exit's last look holds it while it reads the queue.
    pub(crate) fn take_owed_locked(&self) -> Option<SessionItem> {
        if self.in_queue.load(Ordering::Relaxed) != 0
            || self.stops_in_queue.load(Ordering::Relaxed) != 0
        {
            return None;
        }
        self.owed
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
    }

    /// The records and session items in the queue, for a pin's reading.
    ///
    /// The same count admission asks by, read without the sending lock: a
    /// pin checks what a drain left behind, never a figure it decides by.
    #[cfg(test)]
    pub(crate) fn in_queue(&self) -> u64 {
        self.in_queue.load(Ordering::Relaxed)
    }

    /// The stops in the queue, for a pin's reading.
    ///
    /// The count the owed word's taking waits on beside `in_queue`; read
    /// without the sending lock, for a pin that checks what a drain left.
    #[cfg(test)]
    pub(crate) fn stops_in_queue(&self) -> u64 {
        self.stops_in_queue.load(Ordering::Relaxed)
    }

    /// Count an item into the queue's admission, as its sender sends it.
    ///
    /// A record's count is taken by [`Self::count_queued`]; this is the
    /// session items', which are no record of the report's.
    pub(crate) fn count_in_queue(&self) {
        self.in_queue.fetch_add(1, Ordering::Relaxed);
    }

    /// Count an item out of the queue's admission, as the recorder takes it.
    ///
    /// A record or a session item, never a stop: a stop was not counted in,
    /// and taking it out would admit a record into the slot it holds. From
    /// here a producer may fill the slot the item occupied, the reserved one
    /// excepted while a session item still stands in the queue.
    pub(crate) fn count_taken(&self) {
        self.in_queue.fetch_sub(1, Ordering::Relaxed);
    }

    /// Count a stop into the queue, as its sender sends it.
    ///
    /// Under the sending lock, after the send took and before the lock goes,
    /// as [`Self::count_queued`] does for a record; the owed word's taking
    /// waits for it to be counted out.
    pub(crate) fn count_stop_queued(&self) {
        self.stops_in_queue.fetch_add(1, Ordering::Relaxed);
    }

    /// Count a stop out of the queue, as the recorder takes it.
    ///
    /// Every stop was counted in by its sender, so the figure returns to
    /// zero once every queued stop has been read.
    pub(crate) fn count_stop_taken(&self) {
        self.stops_in_queue.fetch_sub(1, Ordering::Relaxed);
    }

    /// The observer the recorder was spawned with, for a runner to register.
    ///
    /// A clone of the `Arc` the hooks hold, so one observer serves the
    /// process and its figures stay cumulative across its sessions.
    pub(crate) fn metrics_observer(&self) -> Option<Arc<MetricsObserver>> {
        self.metrics_observer.clone()
    }

    /// Whether a kind is one of the recorder's self records, which the totals leave out.
    ///
    /// A reader checks the totals against a file, and the notices and the
    /// snapshot a run's length decides would make the comparison depend on
    /// timing rather than on what the run recorded: the two `telemetry.*`
    /// notices, `metrics.snapshot`, and `session.close` itself. A
    /// `session.switch` is not among them: a record of the run's own path,
    /// counted like any other though the recorder writes it.
    pub(crate) fn is_self(kind: Kind) -> bool {
        matches!(
            kind,
            Kind::TelemetryDropped
                | Kind::TelemetrySink
                | Kind::MetricsSnapshot
                | Kind::SessionClose
        )
    }

    /// Count the records the sinks wrote, by kind, the self records excepted.
    ///
    /// Called once per batch with the records some active sink wrote,
    /// whatever the number of sinks that wrote each, so a record counts once
    /// however many files hold it — and a record every sink refused, or none
    /// took, is not counted, as it is in no file.
    pub(crate) fn count_kinds<'a>(&self, records: impl IntoIterator<Item = &'a Record>) {
        let mut by_kind = self
            .by_kind
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for record in records {
            if Self::is_self(record.kind) {
                continue;
            }
            let count = by_kind.entry(record.kind.name()).or_insert(0);
            *count = count.saturating_add(1);
        }
    }

    /// The session's totals as the shared state knows them right now.
    ///
    /// Each figure is loaded on its own, so a reader mid-run sees a
    /// moment's truth rather than a snapshot; the recorder reads them
    /// after its drain, when nothing more moves.
    pub(crate) fn totals(&self) -> Totals {
        Totals {
            queued: self.queued.load(Ordering::Relaxed),
            dropped: self.dropped.load(Ordering::Relaxed),
            sink_errors: self.sink_errors.load(Ordering::Relaxed),
            elapsed_ms: u64::try_from(self.started.elapsed().as_millis()).unwrap_or(u64::MAX),
            by_kind: self
                .by_kind
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone(),
        }
    }

    /// Stamp `parts` into a record: the next sequence number, both clocks, and the session.
    ///
    /// Everything but the queue. The stamp takes the sending lock, so a record the recorder stamps
    /// for itself cannot take a number out of turn against the producers.
    pub(crate) fn stamp(&self, parts: Parts<'_>) -> Record {
        let _sending = self
            .sending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        self.stamp_locked(parts)
    }

    /// Stamp without the sending lock; the caller holds it.
    ///
    /// The sequence number and both clocks are read here and nowhere else.
    fn stamp_locked(&self, parts: Parts<'_>) -> Record {
        let seq = self.seq.fetch_add(1, Ordering::Relaxed);
        Record::stamped(
            parts,
            seq,
            self.clock.now(),
            self.clock.monotonic_nanos(),
            self.session(),
        )
    }

    /// The session the following records belong to.
    ///
    /// Read under a short mutex on every `record`; `None` until a `run.start`
    /// publishes one, which the envelope carries as `null`.
    pub(crate) fn session(&self) -> Option<Uuid> {
        *self
            .session
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Note the session learned.
    ///
    /// Written by the producer that sends a `run.start` carrying a session
    /// id, under the sending lock so the record itself is stamped with it.
    /// The next record any producer stamps carries the new id; the recorder
    /// never writes it, since it reads the record after every later send.
    pub(crate) fn set_session(&self, session: Option<Uuid>) {
        *self
            .session
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = session;
    }

    /// The monotonic clock, for the recorder's timers.
    ///
    /// Nanoseconds since the recorder started, the unit every timer is
    /// given in.
    pub(crate) fn mono(&self) -> u64 {
        self.clock.monotonic_nanos()
    }

    /// The records dropped so far.
    ///
    /// The total since the recorder started; a drop report counts the
    /// difference since the last one.
    pub(crate) fn dropped(&self) -> u64 {
        self.dropped.load(Ordering::Relaxed)
    }

    /// The records a full or closed queue turned away.
    ///
    /// The queue's half of the drops, for the drop report to read against
    /// its own last reading.
    pub(crate) fn queue_dropped(&self) -> u64 {
        self.queue_dropped.load(Ordering::Relaxed)
    }

    /// The records the sinks were handed so far.
    ///
    /// For the metrics snapshot.
    pub(crate) fn written(&self) -> u64 {
        self.written.load(Ordering::Relaxed)
    }

    /// Count a record a sink was handed.
    ///
    /// Once per record that leaves the queue, whichever sinks take it.
    pub(crate) fn count_written(&self) {
        self.written.fetch_add(1, Ordering::Relaxed);
    }

    /// Count a sink error.
    ///
    /// A sink that fails every batch is counted every batch; a retry of a
    /// notice it already refused is not a new failure and is not counted.
    pub(crate) fn count_sink_error(&self) {
        self.sink_errors.fetch_add(1, Ordering::Relaxed);
    }

    /// The sink errors counted so far.
    ///
    /// For the metrics snapshot; the figure the shutdown report carries.
    pub(crate) fn sink_errors(&self) -> u64 {
        self.sink_errors.load(Ordering::Relaxed)
    }

    /// The exporters' figures for the close, when an exit handed any over.
    ///
    /// The recorder's read, for the close to carry under `export`; `None`
    /// when none stood, so the close carries no `export`.
    pub(crate) fn export_figures(&self) -> Option<serde_json::Value> {
        self.export_figures.get().cloned()
    }

    /// Hold the sending lock, for the recorder's exit drain, its last look and the owed word's taking.
    ///
    /// The lock every stamp is taken under; a drain that holds it sees no
    /// record whose producer is still inside its own send, so the drain's
    /// figures are never behind a producer's.
    pub(crate) fn hold_sending(&self) -> std::sync::MutexGuard<'_, ()> {
        self.sending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Try to hold the sending lock without waiting, for a caller with a deadline.
    ///
    /// `None` while another thread holds it; a poisoned lock is taken as
    /// [`Shared::hold_sending`] takes it, since the figures under it are
    /// plain counts a panic cannot leave half-written.
    pub(crate) fn try_hold_sending(&self) -> Option<std::sync::MutexGuard<'_, ()>> {
        match self.sending.try_lock() {
            Ok(sending) => Some(sending),
            Err(std::sync::TryLockError::Poisoned(poisoned)) => Some(poisoned.into_inner()),
            Err(std::sync::TryLockError::WouldBlock) => None,
        }
    }

    /// Count a record the queue took, after a successful `try_send` and before the lock goes.
    ///
    /// The first figure of the shutdown report; a record dropped for a full
    /// queue is counted elsewhere. Under the lock, so the recorder's exit
    /// drain — which takes the same lock — never books a record as lost
    /// before its queued figure has landed. Into the queue's admission with
    /// it, for the same reason.
    fn count_queued(&self) {
        self.queued.fetch_add(1, Ordering::Relaxed);
        self.in_queue.fetch_add(1, Ordering::Relaxed);
    }

    /// Stop taking records and session words: every `record` from here is refused, and no word is sent or owed.
    ///
    /// The recorder's doing, as its loop ends. A word still owed at that
    /// point is the exit's to drop, with the queue it drains under the same
    /// lock.
    pub(crate) fn close_admission(&self) {
        self.closed.store(true, Ordering::Release);
    }

    /// Note whether any sink configured can lose a batch on its own time.
    ///
    /// Set once, as the recorder assembles its state from the sinks it was
    /// handed and before the first record; read by the observers through
    /// [`TelemetryHandle::lossy_sinks`], which shape a history by it.
    pub(crate) fn set_lossy(&self, lossy: bool) {
        self.lossy.store(lossy, Ordering::Relaxed);
    }

    /// Whether admission has closed.
    ///
    /// Read under the sending lock, beside the send it governs.
    fn admission_closed(&self) -> bool {
        self.closed.load(Ordering::Acquire)
    }

    /// Count a record dropped — a full or closed queue.
    ///
    /// The gap the sequence shows and this count agree; the total and the
    /// queue's own half grow together, on the producer's thread.
    pub(crate) fn count_dropped(&self) {
        self.dropped.fetch_add(1, Ordering::Relaxed);
        self.queue_dropped.fetch_add(1, Ordering::Relaxed);
    }

    /// Count a record the exit lost: taken by an open queue, never dispatched.
    ///
    /// It was found in the queue after the sinks finished. The total alone grows
    /// — no queue refused it, so the queue's half
    /// stays where it is and no drop report reads it as a full queue's.
    pub(crate) fn count_late(&self) {
        self.dropped.fetch_add(1, Ordering::Relaxed);
    }

    /// Count a record a sink can no longer deliver.
    ///
    /// The causes: a snapshot or a producer record whose session the sink
    /// left before it was delivered — the sink holds another session's file
    /// or stages for none, and a retry would file the record under the wrong
    /// one; a record the pending list's bound set aside for a sink that never
    /// drains; and a record a sink still holds when
    /// the exit's last replay is over, with no destination left to write it
    /// to. The total alone grows — no queue refused it and the sink gave up
    /// nothing it could have written. A record a sink's failed write left
    /// uncommitted is not among these: it is booked under its own reason,
    /// so a drop report says it.
    pub(crate) fn count_undelivered(&self) {
        self.dropped.fetch_add(1, Ordering::Relaxed);
    }

    /// Count `n` records a sink gave up under `reason`, one of [`DROP_REASONS`].
    ///
    /// The total grows by `n` whatever the reason, so the close's figure
    /// counts every drop; the reason's own slot grows only when the table
    /// knows the word. A count of zero books nothing. The total is bumped
    /// after the slot, and a drop report reads the slots without reading
    /// the total, so a report never carries one drop under two names.
    pub(crate) fn note_drop(&self, reason: &'static str, n: u64) {
        for (slot, known) in self.drops.iter().zip(DROP_REASONS) {
            if known == reason {
                slot.fetch_add(n, Ordering::Relaxed);
            }
        }
        if n > 0 {
            self.dropped.fetch_add(n, Ordering::Relaxed);
        }
    }

    /// Note that a `turn.history` reached no sink.
    ///
    /// Read once by the observer at the next turn's end, through
    /// [`Self::take_history_lost`]: the prefix that history covered is on
    /// record nowhere, and the next one is written whole.
    pub(crate) fn note_history_lost(&self) {
        self.history_lost.store(true, Ordering::SeqCst);
    }

    /// Take the note that a `turn.history` reached no sink.
    ///
    /// `true` when one did since the last take, which this clears; `false`
    /// when none did.
    pub(crate) fn take_history_lost(&self) -> bool {
        self.history_lost.swap(false, Ordering::SeqCst)
    }

    /// Note that every active sink has written the history record `seq`.
    ///
    /// The observer's confirmation that the baseline the history covered is
    /// on record in every sink it has.
    pub(crate) fn note_history_delivered(&self, seq: u64) {
        *self
            .history_delivered
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(seq);
    }

    /// The sequence number of the last history every active sink wrote.
    ///
    /// Read without taking the note.
    #[cfg(test)]
    pub(crate) fn history_delivered_seq(&self) -> Option<u64> {
        *self
            .history_delivered
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Take the note of the last history every active sink wrote.
    ///
    /// `None` when none has since the last take, which this clears.
    pub(crate) fn take_history_delivered(&self) -> Option<u64> {
        self.history_delivered
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
    }

    /// The reasons that moved since `last` read them, with their counts.
    ///
    /// `last` is brought up to date. In table order, and only the entries that
    /// grew: a report carries
    /// what moved since the one before it, nothing else.
    pub(crate) fn drops_since(
        &self,
        last: &mut [u64; DROP_REASONS.len()],
    ) -> Vec<(&'static str, u64)> {
        let mut moved = Vec::new();
        for ((slot, known), seen) in self.drops.iter().zip(DROP_REASONS).zip(last.iter_mut()) {
            let now = slot.load(Ordering::Relaxed);
            if now > *seen {
                moved.push((known, now.saturating_sub(*seen)));
                *seen = now;
            }
        }
        moved
    }

    /// The counters as they stand, with `flushed` saying whether the recorder confirmed them.
    ///
    /// Every figure is a relaxed load of a counter the recorder or the
    /// handles kept as they went, so the report is consistent enough to
    /// read and never waits on the thread it describes.
    pub(crate) fn report(&self, flushed: bool) -> ShutdownReport {
        ShutdownReport {
            queued: self.queued.load(Ordering::Relaxed),
            written: self.written(),
            dropped: self.dropped(),
            sink_errors: self.sink_errors.load(Ordering::Relaxed),
            flushed,
        }
    }
}

/// The exporters' flush: what an exit hands its bound to, run off the runtime.
///
/// It answers why the flush failed when it did. Behind an `Arc` because the
/// handle, the recorder's shared state and the
/// exit's blocking task all hold it; a `String` rather than a sink error,
/// since the exporters are no sink's.
pub type ExportFlush = Arc<dyn Fn(Duration) -> Result<(), String> + Send + Sync>;

/// A handle's bookkeeping without its sender, for a sink that keeps one.
///
/// Made by the handle's `sink_side`: the shared counters a sink books
/// its drops into, and a weak view of the handle for its notices, so a
/// sink in the recorder outlives the producers without keeping the queue
/// open. A notice after the recorder is gone is skipped, since there is
/// nothing left to record into.
#[derive(Clone)]
pub struct SinkSide {
    /// The counters the sink books its drops into.
    ///
    /// The same `Arc<Shared>` every handle holds, so a drop booked here is
    /// in the drop report and the close's figure as if a handle had booked
    /// it; `None` for a disabled handle's side, which books nothing.
    shared: Option<Arc<Shared>>,

    /// A weak view of the handle, for the sink's own notices.
    ///
    /// Upgraded for the length of one `record` call and dropped again, so
    /// the queue's sender is alive only while a notice is on its way in;
    /// once the recorder is gone the upgrade fails and the notice is
    /// skipped, there being nothing left to record into.
    inner: Option<Weak<Inner>>,
}

impl SinkSide {
    /// Count `n` records a sink gave up under `reason`, for a sink that drops on its own time.
    ///
    /// The http sink's batcher runs off the recorder thread and gives
    /// batches up there; the next drop report carries the reason — unless
    /// the sink books it at its finish, after the recorder's last report,
    /// when the shutdown report alone carries it. Nothing is booked without
    /// a recorder behind the side.
    pub fn note_drop(&self, reason: &'static str, n: u64) {
        if let Some(shared) = &self.shared {
            shared.note_drop(reason, n);
        }
    }

    /// Record one notice through the handle, while the recorder stands.
    ///
    /// The handle's own path — the policy check, the stamping, the one
    /// `try_send` — over a handle that lives only for the call; skipped
    /// once the recorder that made the side is gone.
    #[must_use]
    pub fn record(&self, parts: Parts<'_>) -> Recorded {
        let Some(inner) = self.inner.as_ref().and_then(Weak::upgrade) else {
            return Recorded::Skipped;
        };
        TelemetryHandle { inner: Some(inner) }.record(parts)
    }
}

/// What a handle holds: the queue's sending end and the shared state.
///
/// The sender lives here, behind the handles alone, and nowhere in the
/// recorder: when the last handle is dropped the sender goes with it, the
/// queue closes, and the recorder's loop ends on the next wait.
pub(crate) struct Inner {
    /// The queue's sending end.
    ///
    /// A bounded channel's sender; `try_send` is the only thing a producer
    /// does with it. When the last handle drops, this drops with it and the
    /// queue closes, which is what ends the recorder's loop.
    tx: SyncSender<Item>,

    /// The state both sides share.
    ///
    /// The counters, the policy, the session and the clocks, without the
    /// sender; the recorder holds the same `Arc`.
    pub(crate) shared: Arc<Shared>,
}

impl Inner {
    /// A handle's state over `tx`, sharing `shared` with the recorder.
    ///
    /// The one constructor: a sender and the shared state are made together
    /// in `spawn_with_clock`, and every handle clone shares both.
    pub(crate) fn new(tx: SyncSender<Item>, shared: Arc<Shared>) -> Self {
        Self { tx, shared }
    }

    /// The session the following records belong to.
    ///
    /// The shared session, read without the sending lock: a reader of it
    /// may see the id a `run.start` published a moment ago, which is the
    /// point of publishing at emission.
    fn session(&self) -> Option<Uuid> {
        self.shared.session()
    }

    /// Stamp and send under one lock, so the queue's order is the sequence's order.
    ///
    /// A full or closed queue consumes the number all the same, which is the gap
    /// a drop leaves — and a queue holding its bound is full to a producer
    /// while the channel keeps a slot beyond it for the control items, so a
    /// session item sent under this same lock hold always finds room behind
    /// the records queued before it. A `run.start` whose `data.session` names a session publishes that
    /// session first, still under the lock, so the record itself and every
    /// record stamped after it carry the new id: producers need not wait
    /// for the recorder to learn the switch. A record the queue takes is
    /// counted before the lock goes, so a count is never behind its record:
    /// the recorder's exit drains under the same lock and finds no record
    /// whose queued figure has not landed — and one it refuses is counted
    /// there too, so the exit's report, taken under the same lock, never
    /// reads a refusal's record without its count. A recorder that has
    /// stopped taking records refuses every record: its number is consumed
    /// all the same, the gap a drop leaves.
    fn stamp_and_send(&self, parts: Parts<'_>) -> Sent {
        let _sending = self
            .shared
            .sending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if parts.kind == Kind::RunStart
            && let Some(session) = session_in(&parts.data)
        {
            self.shared.set_session(Some(session));
        }
        let record = self.shared.stamp_locked(parts);
        if self.shared.admission_closed() {
            self.shared.count_dropped();
            return Sent::Dropped;
        }
        let seq = record.seq;
        if !self.shared.room_for_a_record() {
            self.shared.count_dropped();
            return Sent::Dropped;
        }
        match self.tx.try_send(Item::Record(record)) {
            Ok(()) => {
                self.shared.count_queued();
                Sent::Queued(seq)
            }
            Err(TrySendError::Full(_) | TrySendError::Disconnected(_)) => {
                self.shared.count_dropped();
                Sent::Dropped
            }
        }
    }
}

/// The session id a `run.start`'s payload names, when it names one.
///
/// Read from `data.session` as a string and parsed as a UUID; anything
/// else — absent, not a string, not an id — answers `None`, and the
/// record is stamped with whatever session the handles already know.
fn session_in(data: &serde_json::Value) -> Option<Uuid> {
    data.get("session")
        .and_then(serde_json::Value::as_str)
        .and_then(|text| Uuid::parse_str(text).ok())
}

impl std::fmt::Debug for TelemetryHandle {
    /// Show whether a recorder stands behind the handle, and nothing else.
    ///
    /// The shared state holds a sender, counters and a clock; none of it is
    /// a reader's business, and a `Debug` that printed it would put queue
    /// internals into every log line that names a handle.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TelemetryHandle")
            .field("on", &self.is_on())
            .finish()
    }
}

/// How a stopping run closes its session.
///
/// Given to [`TelemetryHandle::shutdown_closing`]. A run that ends on its
/// own closes after the drain, with the figures the file holds; a run
/// forced out — the second interrupt — closes the moment the stop is seen,
/// ahead of every record not yet dispatched, since the process is leaving
/// and may not wait for the drain.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Closing {
    /// The run ended on its own: the close follows the drain.
    ///
    /// Written after everything queued has been written, with the figures
    /// the file then holds.
    Normal,

    /// The run was forced out: the close leads whatever is still queued.
    ///
    /// Written the moment the recorder sees the stop, with the figures
    /// known at that moment, since the process may not wait for a drain.
    Forced,
}

/// The session's totals, as [`TelemetryHandle::totals`] answers them and `session.close` carries them.
///
/// The recorder's figures for the run so far: the records the producers
/// queued, the ones dropped — a full or closed queue's refusals and every
/// record a sink gave up alike — the failed calls to a sink, the
/// milliseconds since the recorder started, and the records the sinks took
/// by kind — the recorder's own notices and snapshots left out, so a reader
/// can check the per-kind figures against a file's counts. A disabled
/// handle answers zeros.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Totals {
    /// The records the producers queued.
    ///
    /// Counted after a successful `try_send`: a record a full or closed
    /// queue turns away takes a sequence number and is counted in
    /// `dropped`, not here.
    pub queued: u64,

    /// Every record dropped, by any path, as the shutdown report and the close carry it.
    ///
    /// The paths are a full or closed queue's refusals, every record a sink
    /// gave up — refused by a write nothing retries, or left uncommitted past
    /// the head a partway write took — every record the recorder itself
    /// could not place — a snapshot whose session the sink left before it
    /// was delivered, or a notice the pending bound set aside — and every
    /// record the exit found still in an open queue after the sinks finished; the
    /// drop reports hold the split by reason, and the exit's own loss is
    /// in no report, since the thread ends before the next.
    pub dropped: u64,

    /// The failed calls to a sink: writes, flushes, finishes and rekeys.
    ///
    /// One per failed call, as the shutdown report counts them.
    pub sink_errors: u64,

    /// The milliseconds since the recorder started; 0 on a disabled handle.
    ///
    /// Monotonic time — an `Instant`'s elapsed reading, not the wall
    /// clock's — measured from the shared state's making, which is when the
    /// recorder thread is spawned.
    pub elapsed_ms: u64,

    /// The records the sinks wrote, by wire name, the self records excepted.
    ///
    /// Counted once per record whatever the number of sinks that wrote it,
    /// so a reader can check each figure against a file's own count: a
    /// record the session cap refused is left out as it is out of the file,
    /// though the rest of its batch was written. A process that switched
    /// sessions counts every session's records, the switch among them, while
    /// the close lands in the last file.
    pub by_kind: BTreeMap<&'static str, u64>,
}

/// The handle every emitter writes through.
///
/// Cheap to clone — an `Option<Arc<Inner>>` — and `Send + Sync`. A
/// disabled handle (`Default`, or [`TelemetryHandle::disabled`]) records
/// nothing without touching the clock, so a run with telemetry off pays
/// one branch per call site.
#[derive(Clone, Default)]
pub struct TelemetryHandle {
    /// The shared state and the sender; `None` when telemetry is off.
    ///
    /// The `None` is the disabled handle: every method returns a constant
    /// without touching the clock.
    inner: Option<Arc<Inner>>,
}

impl TelemetryHandle {
    /// The handle that records nothing.
    ///
    /// `Default` gives the same handle; the constructor is for call sites
    /// that want to say so.
    #[must_use]
    pub fn disabled() -> Self {
        Self { inner: None }
    }

    /// Whether a recorder stands behind the handle.
    ///
    /// False for a disabled handle, true once a recorder has been spawned,
    /// whatever the policy records.
    #[must_use]
    pub fn is_on(&self) -> bool {
        self.inner.is_some()
    }

    /// Whether the policy records this kind — the check an emitter makes before it builds a payload.
    ///
    /// A false here is the cheapest answer telemetry gives: the emitter
    /// spares itself the payload, and nothing reaches the recorder.
    #[must_use]
    pub fn records(&self, kind: Kind) -> bool {
        self.inner
            .as_ref()
            .is_some_and(|inner| inner.shared.policy.records(kind))
    }

    /// Name the session the transcript is keyed by, for the observer.
    ///
    /// Set by the host with the transcript's own id at every launch,
    /// resume and rotation, and read by the observer at `run.start`, so
    /// the recorder files each run under the session the transcript is
    /// saved in. It agrees with the engine's id wherever the runner was
    /// built for that session, and stands in for it where the engine kept
    /// an older one — a rebuild the host could not stand. `None` returns
    /// to the engine's.
    pub fn set_session_override(&self, session: Option<uuid::Uuid>) {
        if let Some(inner) = &self.inner {
            *inner
                .shared
                .session_override
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = session;
        }
    }

    /// The session the transcript is keyed by, when the host named one.
    ///
    /// `None` when the host named none or withdrew the name, and then the
    /// engine's own id is the session.
    #[must_use]
    pub fn session_override(&self) -> Option<uuid::Uuid> {
        self.inner.as_ref().and_then(|inner| {
            *inner
                .shared
                .session_override
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
        })
    }

    /// Whether a sink that can lose a batch on its own time is configured.
    ///
    /// The observers read it to shape what they write: a history is whole
    /// rather than a delta over a prefix such a sink may have dropped.
    #[must_use]
    pub fn lossy_sinks(&self) -> bool {
        self.inner
            .as_ref()
            .is_some_and(|inner| inner.shared.lossy.load(Ordering::Relaxed))
    }

    /// The sequence number of the last history every active sink wrote, as
    /// it stands.
    ///
    /// Read without taking it, for a pin waiting on a delivery; a disabled
    /// handle has nothing to show.
    #[cfg(test)]
    pub(crate) fn history_delivered_seq(&self) -> Option<u64> {
        self.inner
            .as_ref()
            .and_then(|inner| inner.shared.history_delivered_seq())
    }

    /// Note that every active sink wrote the history record `seq`.
    ///
    /// The recorder's word, for a pin that stands in for a delivery.
    #[cfg(test)]
    pub(crate) fn note_history_delivered(&self, seq: u64) {
        if let Some(inner) = &self.inner {
            inner.shared.note_history_delivered(seq);
        }
    }

    /// Note that a `turn.history` reached no sink, for a pin.
    ///
    /// The recorder's word, for a pin that needs the next history whole.
    #[cfg(test)]
    pub(crate) fn note_history_lost(&self) {
        if let Some(inner) = &self.inner {
            inner.shared.note_history_lost();
        }
    }

    /// The sequence number of the last history every active sink wrote, since the observer last asked.
    ///
    /// The note is taken with the answer; a disabled handle has nothing to
    /// note.
    pub(crate) fn take_history_delivered(&self) -> Option<u64> {
        self.inner
            .as_ref()
            .and_then(|inner| inner.shared.take_history_delivered())
    }

    /// Whether a `turn.history` reached no sink since the observer last asked.
    ///
    /// The note is taken with the answer, so the next ask starts clear; a
    /// disabled handle has nothing to note.
    pub(crate) fn take_history_lost(&self) -> bool {
        self.inner
            .as_ref()
            .is_some_and(|inner| inner.shared.take_history_lost())
    }

    /// Offer one record to the recorder: the policy check, the stamping, and one non-blocking send.
    ///
    /// A kind the policy does not record, a disabled handle, or a full or
    /// closed queue yields [`Recorded::Skipped`]; only the last is counted,
    /// in the `telemetry.dropped` report.
    ///
    /// The answer is `#[must_use]`: a caller that does not read it still
    /// binds it (`let _taken = …`), since a record skipped is a fact
    /// about the run, not noise.
    #[must_use]
    pub fn record(&self, parts: Parts<'_>) -> Recorded {
        let Some(inner) = &self.inner else {
            return Recorded::Skipped;
        };
        if !inner.shared.policy.records(parts.kind) {
            return Recorded::Skipped;
        }
        match inner.stamp_and_send(parts) {
            Sent::Queued(_) => Recorded::Queued,
            Sent::Dropped => Recorded::Skipped,
        }
    }

    /// Record `parts` and answer the sequence number it was queued under.
    ///
    /// `None` when the policy skipped it or the queue turned it away. The
    /// number is the record's identity for the process: a producer that
    /// needs to know which of its records a later word is about — a
    /// history's delivery — keeps this, never a turn, which another run of
    /// the same session numbers alike.
    #[must_use]
    pub fn record_seq(&self, parts: Parts<'_>) -> Option<u64> {
        let inner = self.inner.as_ref()?;
        if !inner.shared.policy.records(parts.kind) {
            return None;
        }
        match inner.stamp_and_send(parts) {
            Sent::Queued(seq) => Some(seq),
            Sent::Dropped => None,
        }
    }

    /// The session the following records belong to, once a `run.start` has named it.
    ///
    /// `None` before the first run and on a disabled handle alike; a
    /// reader that needs the id before then asks the resume machinery,
    /// which knows it when a session is resumed.
    #[must_use]
    pub fn session(&self) -> Option<Uuid> {
        self.inner.as_ref().and_then(|inner| inner.session())
    }

    /// Make `session` the session every record stamped after carries, and the sinks' as well, in the queue's order.
    ///
    /// What a `run.start` does for the session it names, ahead of it: a
    /// host that rebuilds its runner for a resumed session — whose build
    /// emits records of its own, the request's shape among them — adopts
    /// the resumed id first, so those records are filed under the session
    /// they belong to and not the one the transcript just left. The switch
    /// is the recorder's too, in the queue's order: an item stands behind
    /// every record stamped before it and ahead of every record stamped
    /// after, and the sinks take the session once it is read — so a host that
    /// puts a previous session back after a failed resume has the records
    /// after it, a close among them, filed under that session and not under
    /// the one that was not resumed. The queue keeps a slot for the item; an
    /// unread item holding it — an adoption the recorder has not yet read —
    /// refuses this one, and the word is owed to the recorder instead; a
    /// word already owed takes this one's place, and nothing is sent. Either
    /// way the recorder applies the owed word where it would have read the
    /// item — once nothing counted stands in the queue, and before a normal
    /// close is written, a forced close first with the word after it in that
    /// tick — and admission stays shut until then, so no record queues
    /// behind it and the close is filed under the host's session for want of
    /// no room. A disabled handle names nothing. Once the recorder has left
    /// or stopped admitting, the handles' session is set all the same, as
    /// the host asked, but the word is neither sent nor owed: no recorder
    /// will ever apply it.
    pub fn adopt_session(&self, session: uuid::Uuid) {
        if let Some(inner) = &self.inner {
            let _sending = inner
                .shared
                .sending
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            inner.shared.set_session(Some(session));
            Self::enqueue_session(inner, SessionItem(Some(session)));
        }
    }

    /// Queue the session item `item`, or keep its word owed for the recorder.
    ///
    /// Called under the sending lock, after the handles' session is set, by
    /// either arm. A word already owed takes this one's place: nothing can
    /// stand between the two in the queue — a record is refused while a word
    /// is owed, and a stop is not sent — so the later word is the whole of
    /// what the host asked since, and the queue is not asked. Otherwise the
    /// item takes the control slot when one stands free, and when an unread
    /// item holds that slot the word is owed instead. The recorder applies an
    /// owed word where it would have read the item — once nothing counted
    /// stands in the queue, and before a normal close is written, a forced
    /// close first with the word after it in that tick — and admission stays
    /// shut until then, so nothing queues behind it. A recorder that has
    /// stopped admitting takes nothing and owes nothing, whether its queue
    /// is closed or still draining: no recorder will ever apply it.
    fn enqueue_session(inner: &Inner, item: SessionItem) {
        if inner.shared.admission_closed() {
            return;
        }
        if inner.shared.owed().is_some() {
            inner.shared.owe(item);
            return;
        }
        match inner.tx.try_send(Item::Session(item)) {
            Ok(()) => inner.shared.count_in_queue(),
            Err(TrySendError::Full(_)) => inner.shared.owe(item),
            Err(TrySendError::Disconnected(_)) => {}
        }
    }

    /// Ask the recorder to stop, and wait at most `bound` for its report.
    ///
    /// The stop request waits its turn behind a full queue like any record,
    /// and is retried while the recorder drains, until the bound is spent.
    /// A recorder that does not answer in time — a sink stuck in
    /// `finish` — yields the counters as last seen with `flushed: false`;
    /// the thread is left to finish on its own. So does a recorder whose
    /// thread is long gone and whose queue closed behind it: there is
    /// nobody to confirm the figures, and the report says so the same way.
    #[must_use]
    pub fn shutdown(&self, bound: Duration) -> ShutdownReport {
        self.stop_with(bound, None)
    }

    /// Return to no session adopted, as before the first `run.start`.
    ///
    /// What a host does when an adoption it made ahead of a run did not
    /// commit — the session it named is not the one the run will be — so
    /// the records that follow are stamped with none, as the opening
    /// records are, and adopted into the session that names one. The return
    /// is the recorder's too, in the queue's order: a boundary stands behind
    /// every record stamped with the session and ahead of every record
    /// stamped with none, and the sinks take a fresh staging file once it is
    /// read, so no record stamped with none lands in the file of the session
    /// that was not resumed. The queue keeps a slot for the item, so it is
    /// taken even behind a queue producers filled; an unread item holding
    /// that slot — an adoption the recorder has not yet read — refuses it,
    /// and the word is owed to the recorder instead; a word already owed
    /// takes its place, and nothing is sent. The recorder applies the owed
    /// word once nothing counted stands in the queue and before a normal
    /// close is written, a forced close first with the word after it in that
    /// tick, with admission shut until then, so no record queues behind it.
    /// A disabled handle names nothing. Once the recorder has left or
    /// stopped admitting, the handles' session is set all the same, as the
    /// host asked, but the word is neither sent nor owed: no recorder will
    /// ever apply it.
    pub fn unadopt_session(&self) {
        if let Some(inner) = &self.inner {
            let _sending = inner
                .shared
                .sending
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            inner.shared.set_session(None);
            Self::enqueue_session(inner, SessionItem(None));
        }
    }

    /// The handle's bookkeeping without its sender, for a sink that keeps one.
    ///
    /// A sink lives in the recorder, outliving every producer: a handle kept
    /// there would keep the queue's sender alive past the last producer's
    /// drop, and the recorder's loop would never see the queue close. The
    /// side holds the shared counters and a weak view of the rest, so the
    /// sink books its drops and says its notices while the recorder stands
    /// and holds nothing of the queue.
    pub(crate) fn sink_side(&self) -> SinkSide {
        SinkSide {
            shared: self.inner.as_ref().map(|inner| Arc::clone(&inner.shared)),
            inner: self.inner.as_ref().map(Arc::downgrade),
        }
    }

    /// Set the exporters' flush, run by an exit within its bound.
    ///
    /// Set once, by the binary as it builds an exporter; a second call is
    /// noted and ignored, and a disabled handle keeps nothing.
    pub fn set_export_flush(&self, flush: ExportFlush) {
        if let Some(inner) = &self.inner
            && inner.shared.export_flush.set(flush).is_err()
        {
            tracing::debug!(target: "dch::telemetry", "a second exporter flush was offered and ignored");
        }
    }

    /// Count a batch the Langfuse ingest dropped.
    ///
    /// Seen by the binary's own layer in upstream's warning, since upstream
    /// counts only evictions; a disabled handle counts nothing.
    pub fn note_langfuse_loss(&self) {
        if let Some(inner) = &self.inner {
            inner.shared.langfuse_losses.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// The batches the Langfuse ingest dropped.
    ///
    /// The count the exit hands the close as `batches_lost`; zero on a
    /// disabled handle.
    #[must_use]
    pub fn langfuse_losses(&self) -> u64 {
        self.inner.as_ref().map_or(0, |inner| {
            inner.shared.langfuse_losses.load(Ordering::Relaxed)
        })
    }

    /// Keep an exporter's guard for the exit, opaque to the crate.
    ///
    /// Set once, by the binary as it builds an exporter whose guard must be
    /// flushed and dropped off the runtime; a second offer is ignored, and
    /// a disabled handle keeps nothing.
    pub fn set_export_guard(&self, guard: Box<dyn std::any::Any + Send>) {
        if let Some(inner) = &self.inner {
            let mut slot = inner
                .shared
                .export_guard
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if slot.is_some() {
                tracing::debug!(target: "dch::telemetry", "a second exporter guard was offered and ignored");
            }
            slot.get_or_insert(guard);
        }
    }

    /// Take the exporter's guard, for the exit.
    ///
    /// Taken once: the exit that takes it flushes it and drops it; a later
    /// exit finds none.
    #[must_use]
    pub fn take_export_guard(&self) -> Option<Box<dyn std::any::Any + Send>> {
        self.inner.as_ref().and_then(|inner| {
            inner
                .shared
                .export_guard
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .take()
        })
    }

    /// Hand the exporters' figures over, for the close to carry.
    ///
    /// Set once, by the exit after its flush; the next close writes them
    /// under `export`. A disabled handle keeps nothing.
    pub fn set_export_figures(&self, figures: serde_json::Value) {
        if let Some(inner) = &self.inner
            && inner.shared.export_figures.set(figures).is_err()
        {
            tracing::debug!(target: "dch::telemetry", "a second set of export figures was offered and ignored");
        }
    }

    /// The exporters' figures, when an exit handed any over.
    ///
    /// Set once; `None` before the exit's flush, and on a disabled handle.
    #[must_use]
    pub fn export_figures(&self) -> Option<serde_json::Value> {
        self.inner
            .as_ref()
            .and_then(|inner| inner.shared.export_figures.get().cloned())
    }

    /// The exporters' flush, when an exporter stands behind the recorder.
    ///
    /// The closure an exit hands its bound to; `None` when no exporter was
    /// built, so an exit has nothing to wait for.
    #[must_use]
    pub fn export_flush(&self) -> Option<ExportFlush> {
        self.inner
            .as_ref()
            .and_then(|inner| inner.shared.export_flush.get().cloned())
    }

    /// Stop the recorder and close the session, waiting at most `bound`.
    ///
    /// As [`Self::shutdown`], and the recorder writes the `session.close`
    /// record around its drain as `closing` says: a normal close after the
    /// drain, carrying the totals the file then holds; a forced close the
    /// moment the stop leaves the queue, ahead of every record not yet
    /// dispatched, with the totals known at that moment. One close is
    /// written however many callers stop the recorder. A disabled handle
    /// writes nothing and answers the disabled report.
    #[must_use]
    pub fn shutdown_closing(&self, bound: Duration, closing: Closing) -> ShutdownReport {
        self.stop_with(bound, Some(closing))
    }

    /// The one stop path: queue the request, wait for the report.
    ///
    /// [`Self::shutdown`] and [`Self::shutdown_closing`] differ only in the
    /// closing they ask for; the request's turn behind a full queue or behind
    /// a session word the queue refused, the retry until the bound, and the
    /// answer are the same for both. A stop is not sent while a word stands
    /// owed: the word's place in the order is ahead of the stop's, and the
    /// stop waits for the recorder to apply it, within its bound — a recorder
    /// held in a sink makes it answer `flushed: false` after the bound, as a
    /// full queue does.
    fn stop_with(&self, bound: Duration, closing: Option<Closing>) -> ShutdownReport {
        let Some(inner) = &self.inner else {
            return ShutdownReport::default();
        };
        let started = Instant::now();
        let deadline = started.checked_add(bound).unwrap_or_else(|| {
            Instant::now()
                .checked_add(Duration::from_secs(3600))
                .unwrap_or(started)
        });
        let (reply, answers) = mpsc::channel();
        let request = StopRequest {
            reply,
            closing,
            deadline,
        };
        if !send_stop(
            &inner.shared,
            &inner.tx,
            Item::Stop(request),
            || Instant::now() >= deadline,
            || deadline.saturating_duration_since(Instant::now()),
        ) {
            return inner.shared.report(false);
        }
        #[cfg(test)]
        inner.shared.stops_queued.fetch_add(1, Ordering::Relaxed);
        match answers.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
            Ok(report) => report,
            Err(_) => inner.shared.report(false),
        }
    }

    /// The records a full or closed queue turned away.
    ///
    /// The queue's own figure, for the pins to tell an exit's loss from a
    /// queue's refusal.
    #[cfg(test)]
    pub(crate) fn queue_dropped(&self) -> u64 {
        self.inner
            .as_ref()
            .map_or(0, |inner| inner.shared.queue_dropped())
    }

    /// How many sink errors are counted so far, for a pin's wait.
    ///
    /// Counted by the recorder as it reports a sink's failure, before the
    /// record of it is queued; a pin waits on the count to know the recorder
    /// has judged a call, whatever became of the notice.
    #[cfg(test)]
    pub(crate) fn sink_errors(&self) -> u64 {
        self.inner
            .as_ref()
            .map_or(0, |inner| inner.shared.sink_errors())
    }

    /// How many stop requests have reached the queue, for a pin's wait.
    ///
    /// Queued before the caller blocks on its reply, so the count says the
    /// request is in the channel whatever the recorder is doing.
    #[cfg(test)]
    pub(crate) fn stops_queued(&self) -> u64 {
        self.inner
            .as_ref()
            .map_or(0, |inner| inner.shared.stops_queued.load(Ordering::Relaxed))
    }

    /// The session word the queue refused and the handle still owes, for a pin's reading.
    ///
    /// `None` when none stands or the handle is disabled; read without the
    /// sending lock, since a pin reads it between the host's calls.
    #[cfg(test)]
    pub(crate) fn owed_word(&self) -> Option<SessionItem> {
        self.inner.as_ref().and_then(|inner| inner.shared.owed())
    }

    /// The longest string a field may carry, for the host that sizes its capture against the recorder's cap.
    ///
    /// The options' figure; the default one for a disabled handle, which
    /// records nothing to cap.
    #[must_use]
    pub fn max_field_bytes(&self) -> usize {
        self.inner
            .as_ref()
            .map_or(crate::config::DEFAULT_MAX_FIELD_BYTES, |inner| {
                inner.shared.max_field_bytes
            })
    }

    /// The session's totals so far; zeros on a disabled handle.
    ///
    /// Read between two records, so a figure can lag the queue by what is
    /// in flight. The recorder's own `session.close` carries the figures
    /// taken when it is written, which are the file's; these are for a
    /// reader who asks while the run goes on.
    #[must_use]
    pub fn totals(&self) -> Totals {
        self.inner
            .as_ref()
            .map_or_else(Totals::default, |inner| inner.shared.totals())
    }

    /// The policy in force, for the emitters that gate fields on it.
    ///
    /// A clone, so an emitter reads it without holding anything.
    #[must_use]
    pub fn policy(&self) -> ContentPolicy {
        self.inner
            .as_ref()
            .map_or_else(ContentPolicy::off, |inner| inner.shared.policy.clone())
    }

    /// loopctl's metrics observer behind this handle, when there is one.
    ///
    /// The observer the recorder was spawned with, for a runner to register
    /// as a second observer beside the telemetry observer, so the engine's
    /// callbacks fill the rollup every `metrics.snapshot` carries under
    /// `loopctl`. `None` on a disabled handle, and on a recorder spawned
    /// without the hooks.
    #[must_use]
    pub fn metrics_observer(&self) -> Option<Arc<MetricsObserver>> {
        self.inner
            .as_ref()
            .and_then(|inner| inner.shared.metrics_observer())
    }

    /// Build a handle over `inner`, for the recorder that spawns it.
    ///
    /// The only constructor that yields a live handle.
    pub(crate) fn over(inner: Arc<Inner>) -> Self {
        Self { inner: Some(inner) }
    }
}

/// Hand the stop request to the queue, retrying while the queue is full or a session word stands owed, and time is left.
///
/// `false` when the queue closed or the bound ran out. The queue may be full
/// when `shutdown` is called — a busy recorder, a slow sink — so one
/// `try_send` is not enough; and a session word the queue refused stands
/// ahead of the stop's place in the order, so the stop is not sent while it
/// stands: the recorder applies the word at the end of its tick, and the
/// stop goes in behind it. Each attempt is made under the sending lock,
/// taken without waiting, so a word refused a moment before the attempt is
/// seen by it and a lock held by another thread never holds the caller past
/// the deadline: the first attempt takes it or goes by, and a retry takes it
/// in the same one-millisecond loop, looking at the deadline again once it
/// is held — a lock that frees after the bound queues nothing. Each failed
/// attempt sleeps a millisecond and tries again while `expired` says there
/// is time; a closed queue ends it at once when no word stands owed, since
/// no recorder will ever read the request — while one does, a recorder is
/// alive to apply it and keeps the queue open.
///
/// One attempt at once whatever the deadline — a zero bound still reaches
/// the queue once when no word stands owed and the lock is free — and the
/// deadline checked before every retry after it, with no sleep crossing it,
/// so a stop is never queued after the bound. `left` is the time left before
/// the deadline.
fn send_stop(
    shared: &Shared,
    tx: &SyncSender<Item>,
    stop: Item,
    expired: impl Fn() -> bool,
    left: impl Fn() -> Duration,
) -> bool {
    let mut pending = stop;
    let mut first = true;
    loop {
        if !first && expired() {
            return false;
        }
        let sending = shared.try_hold_sending().or_else(|| {
            if first {
                return None;
            }
            loop {
                if let Some(sending) = shared.try_hold_sending() {
                    return Some(sending);
                }
                let left = left();
                if left.is_zero() {
                    return None;
                }
                std::thread::sleep(Duration::from_millis(1).min(left));
            }
        });
        let Some(sending) = sending else {
            let left = left();
            if left.is_zero() {
                return false;
            }
            std::thread::sleep(Duration::from_millis(1).min(left));
            first = false;
            continue;
        };
        if !first && expired() {
            return false;
        }
        if shared.owed().is_none() {
            match tx.try_send(pending) {
                Ok(()) => {
                    shared.count_stop_queued();
                    return true;
                }
                Err(TrySendError::Full(item)) => pending = item,
                Err(TrySendError::Disconnected(_)) => return false,
            }
        }
        drop(sending);
        let left = left();
        if left.is_zero() {
            return false;
        }
        std::thread::sleep(Duration::from_millis(1).min(left));
        first = false;
    }
}

#[cfg(test)]
mod tests {
    use std::thread;

    use super::*;

    fn assert_send_sync<T: Send + Sync + 'static>() {}

    /// A handle over a queue `deep` slots deep, with its shared state and
    /// the queue's sending end kept for the pin.
    fn over_queue(deep: usize) -> (TelemetryHandle, Arc<Inner>, mpsc::Receiver<Item>) {
        let (tx, rx) = mpsc::sync_channel(deep);
        let shared = Arc::new(Shared::new(
            ContentPolicy::with_default_capture(crate::config::Detail::Full),
            Arc::new(crate::recorder::SystemClock::default()),
            65_536,
        ));
        let inner = Arc::new(Inner::new(tx, shared));
        (TelemetryHandle::over(Arc::clone(&inner)), inner, rx)
    }

    fn a_note() -> Parts<'static> {
        Parts {
            kind: Kind::TurnEnd,
            turn: None,
            call_id: None,
            span: None,
            data: serde_json::json!({}),
        }
    }

    #[test]
    fn a_refused_record_is_counted_where_it_is_refused_under_the_lock() {
        // A full queue refuses a record inside the sending lock, and the
        // refusal is booked there too, before the lock goes: the exit takes
        // the same lock for its report, so a refusal it can see is one it
        // has already counted. Before, the count was the caller's, made
        // after the lock's release, and a report taken in between showed a
        // gap nothing explained.
        let (handle, inner, _rx) = over_queue(1);
        assert_eq!(
            handle.record(a_note()),
            Recorded::Queued,
            "the slot is taken"
        );
        assert_eq!(inner.shared.dropped(), 0);
        assert!(
            matches!(inner.stamp_and_send(a_note()), Sent::Dropped),
            "the full queue refuses the next"
        );
        assert_eq!(
            inner.shared.dropped(),
            1,
            "booked by the refusing call itself, under the lock"
        );
        assert_eq!(inner.shared.queue_dropped(), 1, "as a queue's refusal");
        assert_eq!(
            handle.record(a_note()),
            Recorded::Skipped,
            "and the caller's answer is the skip, counted nowhere twice"
        );
        assert_eq!(inner.shared.dropped(), 2, "counted once per refusal");
    }

    #[test]
    fn a_record_is_refused_while_a_session_word_stands_owed() {
        // A word the queue refused stands owed: its place in the order is not
        // taken until the recorder applies it, and a record admitted now
        // would queue behind it. Admission refuses the record and books the
        // refusal; once the word is taken — nothing counted in the queue —
        // the next record is queued.
        let (handle, inner, _rx) = over_queue(4);
        inner
            .shared
            .owe(SessionItem(Some(crate::test_support::SESSION_X)));
        assert_eq!(
            handle.record(a_note()),
            Recorded::Skipped,
            "a record is refused while a word stands owed"
        );
        assert_eq!(
            inner.shared.queue_dropped(),
            1,
            "and the refusal is booked as an admission refusal"
        );
        assert_eq!(
            inner.shared.take_owed(),
            Some(SessionItem(Some(crate::test_support::SESSION_X))),
            "nothing counted in the queue: the word is taken"
        );
        assert_eq!(
            handle.record(a_note()),
            Recorded::Queued,
            "and the next record is queued behind nothing"
        );
    }

    #[test]
    fn a_session_word_on_a_closed_queue_is_not_kept_owed() {
        // The recorder is gone and the queue closed behind it: a word the
        // host adopts now reaches no recorder, and none is owed — the slot is
        // for a word the recorder will apply, and nothing here ever will.
        // Before, a closed queue's refusal owed the word like a full one's.
        let (handle, inner, rx) = over_queue(1);
        drop(rx);
        handle.adopt_session(crate::test_support::SESSION_X);
        assert_eq!(inner.shared.owed(), None, "a closed queue owes nothing");
        assert_eq!(
            inner.shared.session(),
            Some(crate::test_support::SESSION_X),
            "the handles' session is set all the same, as the host asked"
        );
    }

    /// A stop request answered nowhere, for `send_stop`'s pins.
    fn a_stop() -> Item {
        let (reply, _answers) = mpsc::channel();
        Item::Stop(StopRequest {
            reply,
            closing: None,
            deadline: Instant::now(),
        })
    }

    #[test]
    fn a_stop_is_not_queued_when_the_sending_lock_arrives_after_the_deadline() {
        // The sending lock is held when the stop first asks for it, so the
        // one attempt a zero bound allows goes by; the retry waits for the
        // lock in its loop, and the deadline falls meanwhile — a flag the
        // test raises once the loop has looked at the time left — and the
        // lock frees after it. The stop is not sent: the deadline is looked
        // at again once the lock is held. Before, the lock was waited for
        // without a bound and the send never looked at the clock again, so a
        // lock that freed late queued a stop after the bound. Should the
        // lock be waited for unbounded, the loop never runs; the flag and
        // the release follow just the same, and the send decides.
        let (_handle, inner, rx) = over_queue(4);
        let held = inner.shared.hold_sending();
        let looks = Arc::new(AtomicU64::new(0));
        let seen = Arc::clone(&looks);
        let fell = Arc::new(AtomicBool::new(false));
        let fallen = Arc::clone(&fell);
        let shared = Arc::clone(&inner.shared);
        let tx = inner.tx.clone();
        let stopper = thread::spawn(move || {
            send_stop(
                &shared,
                &tx,
                a_stop(),
                || fallen.load(Ordering::SeqCst),
                || {
                    seen.fetch_add(1, Ordering::SeqCst);
                    Duration::from_secs(5)
                },
            )
        });
        let deadline = Instant::now() + Duration::from_secs(5);
        while looks.load(Ordering::SeqCst) < 3 && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(1));
        }
        fell.store(true, Ordering::SeqCst);
        drop(held);
        assert!(
            !stopper.join().expect("the stopper ends"),
            "not sent once the deadline fell, lock or no lock"
        );
        assert!(rx.try_recv().is_err(), "and the queue holds nothing");
    }

    #[test]
    fn a_zero_bound_reaches_the_queue_once_when_the_lock_is_free_and_not_when_it_is_taken() {
        // The one attempt a zero bound allows needs the lock free: taken,
        // the attempt goes by and nothing is retried, the time left being
        // nothing.
        let (_handle, inner, rx) = over_queue(4);
        assert!(
            send_stop(
                &inner.shared,
                &inner.tx,
                a_stop(),
                || true,
                || Duration::ZERO
            ),
            "one attempt, whatever the deadline"
        );
        assert!(rx.try_recv().is_ok(), "and it was queued");
        let (_handle, inner, rx) = over_queue(4);
        let held = inner.shared.hold_sending();
        let looks = AtomicU64::new(0);
        assert!(
            !send_stop(
                &inner.shared,
                &inner.tx,
                a_stop(),
                || true,
                || {
                    looks.fetch_add(1, Ordering::SeqCst);
                    Duration::ZERO
                }
            ),
            "the lock taken: the one attempt goes by"
        );
        assert_eq!(looks.load(Ordering::SeqCst), 1, "and no retry");
        assert!(rx.try_recv().is_err(), "nothing queued");
        drop(held);
    }

    #[test]
    fn a_stop_is_never_queued_after_its_bound_however_the_queue_frees_up() {
        // A queue one slot deep and full; after the first refusal the slot
        // frees up and the deadline falls, both through `send_stop`'s own
        // callbacks — the state is the test's to set, not a thread's
        // timing. The bound still has a millisecond to spend, so the loop
        // comes round to its retry: the deadline is checked there, first,
        // and the stop is not queued into the slot that just opened.
        // Before, the sleep was a fixed millisecond and the next attempt
        // went unchecked, so the stop was queued after the bound; and a
        // zero bound here exited at the refusal, never reaching the check.
        let (_handle, inner, rx) = over_queue(1);
        inner
            .tx
            .send(Item::Record(inner.shared.stamp(a_note())))
            .expect("the slot is taken");
        let (reply, _answers) = mpsc::channel();
        let stop = Item::Stop(crate::recorder::StopRequest {
            reply,
            closing: None,
            deadline: Instant::now() + Duration::from_secs(1),
        });
        let ticks = std::cell::Cell::new(0_u32);
        let freed = std::cell::Cell::new(false);
        let queued = send_stop(
            &inner.shared,
            &inner.tx,
            stop,
            || freed.get(),
            || {
                ticks.set(ticks.get().saturating_add(1));
                if !freed.get() {
                    let took = rx.try_recv();
                    freed.set(took.is_ok());
                }
                Duration::from_millis(1)
            },
        );
        assert_eq!(ticks.get(), 1, "one wait, then the retry's check");
        assert!(freed.get(), "the slot was freed by the first wait");
        assert!(
            !queued,
            "the deadline fell during the wait: no retry is made, however free the queue"
        );
        assert!(
            rx.try_recv().is_err(),
            "and the stop is not in the queue: the slot stands free"
        );
    }

    #[test]
    fn a_zero_bound_still_reaches_the_queue_once() {
        // A deadline already reached still gets its one attempt at once: on
        // an open queue the stop is queued; on a full one it is refused at
        // once, with no sleep and no retry.
        let (_handle, inner, rx) = over_queue(1);
        let stop = || {
            let (reply, _answers) = mpsc::channel();
            Item::Stop(crate::recorder::StopRequest {
                reply,
                closing: None,
                deadline: Instant::now(),
            })
        };
        assert!(
            send_stop(&inner.shared, &inner.tx, stop(), || true, || Duration::ZERO),
            "one attempt, whatever the deadline"
        );
        assert!(rx.try_recv().is_ok(), "and it was queued");
        inner
            .tx
            .send(Item::Record(inner.shared.stamp(a_note())))
            .expect("the slot is taken");
        assert!(
            !send_stop(&inner.shared, &inner.tx, stop(), || true, || Duration::ZERO),
            "a full queue and nothing left: refused at once"
        );
    }

    #[test]
    fn totals_on_a_disabled_handle_are_zero() {
        // Nothing ran, so there is nothing to count: every figure zero and
        // the per-kind map empty, as a reader of a disabled handle expects.
        assert_eq!(
            TelemetryHandle::disabled().totals(),
            Totals::default(),
            "a disabled handle counts nothing"
        );
    }

    #[test]
    fn a_sink_drop_is_booked_under_its_word_and_only_the_table_holds_words() {
        // The reason table in its order: a sink's drop moves its word's slot
        // by its count, the total by the same, and a word the table does not
        // hold moves the total alone; a count of zero books nothing; and
        // the difference is read once — a second reading since the same
        // baseline is empty.
        let (clock, _control) = crate::test_support::ManualClock::shared();
        let shared = Shared::new(ContentPolicy::default(), clock, 1024);
        shared.note_drop("http_retry_exhausted", 2);
        shared.note_drop("http_outbox", 5);
        shared.note_drop("a_word_no_table_holds", 3);
        shared.note_drop("http_shutdown", 0);
        assert_eq!(
            shared.dropped(),
            10,
            "two, five and three; the zero books nothing"
        );
        assert_eq!(
            shared.queue_dropped(),
            0,
            "the queue's half untouched by a sink"
        );
        let mut seen = [0_u64; DROP_REASONS.len()];
        assert_eq!(
            shared.drops_since(&mut seen),
            vec![("http_outbox", 5), ("http_retry_exhausted", 2)],
            "in table order, the word outside it in no slot, the zero in none"
        );
        assert!(shared.drops_since(&mut seen).is_empty(), "read once");
    }

    #[test]
    fn the_export_figures_are_set_once_and_the_first_stands() {
        // As the flush: set once by the exit, the first standing and a
        // second offer ignored; a disabled handle keeps nothing.
        let options = crate::config::TelemetryOptions {
            policy: ContentPolicy::with_default_capture(crate::config::Detail::Full),
            ..crate::config::TelemetryOptions::defaults()
        };
        let (handle, _join) = crate::recorder::Recorder::spawn(options, Vec::new(), None);
        let first = serde_json::json!({ "langfuse": { "evicted": 1, "batches_lost": 0 } });
        handle.set_export_figures(first.clone());
        handle.set_export_figures(serde_json::json!({}));
        assert_eq!(
            handle.export_figures(),
            Some(first),
            "the first setting stands"
        );
        let _report = handle.shutdown(Duration::from_secs(5));
        let disabled = TelemetryHandle::disabled();
        disabled.set_export_figures(serde_json::json!({}));
        assert_eq!(
            disabled.export_figures(),
            None,
            "a disabled handle keeps nothing"
        );
    }

    #[test]
    fn a_langfuse_loss_is_counted_on_the_handle() {
        // Every loss the binary's layer notes is one on the handle, read
        // for the close; a disabled handle counts nothing.
        let options = crate::config::TelemetryOptions {
            policy: ContentPolicy::with_default_capture(crate::config::Detail::Full),
            ..crate::config::TelemetryOptions::defaults()
        };
        let (handle, _join) = crate::recorder::Recorder::spawn(options, Vec::new(), None);
        assert_eq!(handle.langfuse_losses(), 0, "nothing lost yet");
        handle.note_langfuse_loss();
        handle.note_langfuse_loss();
        assert_eq!(handle.langfuse_losses(), 2, "each loss is counted");
        let _report = handle.shutdown(Duration::from_secs(5));
        TelemetryHandle::disabled().note_langfuse_loss();
        assert_eq!(
            TelemetryHandle::disabled().langfuse_losses(),
            0,
            "a disabled handle counts nothing"
        );
    }

    #[test]
    fn the_exporter_flush_is_set_once_and_the_first_stands() {
        // The layer's shutdown consumes the one exporter, so the slot is
        // set once: a second offer is ignored and the first closure is the
        // one an exit is handed. A disabled handle keeps nothing.
        let (clock, _control) = crate::test_support::ManualClock::shared();
        let sink = std::sync::Arc::new(crate::test_support::RecordingSink::new("kept"));
        let options = crate::config::TelemetryOptions {
            policy: ContentPolicy::with_default_capture(crate::config::Detail::Full),
            ..crate::config::TelemetryOptions::defaults()
        };
        let (handle, join) = crate::recorder::Recorder::spawn_for_test(
            &options,
            vec![Box::new(crate::test_support::SharedSink(
                std::sync::Arc::clone(&sink),
            ))],
            clock,
            None,
        );
        let first = Arc::new(std::sync::atomic::AtomicU32::new(0));
        let seen = Arc::clone(&first);
        handle.set_export_flush(Arc::new(move |_bound| {
            seen.fetch_add(1, Ordering::Relaxed);
            Ok(())
        }));
        handle.set_export_flush(Arc::new(move |_bound| {
            Err("the second offer must never run".to_string())
        }));
        let flush = handle.export_flush().expect("armed");
        assert!(
            flush(Duration::from_secs(1)).is_ok(),
            "the first closure ran and answered"
        );
        assert_eq!(first.load(Ordering::Relaxed), 1, "the first closure ran");
        drop(flush);
        let _report = handle.shutdown(Duration::from_secs(5));
        drop(join);

        let disabled = TelemetryHandle::disabled();
        disabled.set_export_flush(Arc::new(|_bound| Ok(())));
        assert!(
            disabled.export_flush().is_none(),
            "a disabled handle keeps nothing"
        );
    }

    #[test]
    fn an_adopted_session_is_the_one_the_next_records_carry() {
        // A host adopts a session ahead of the records it is about: each
        // takes that session as it is stamped, the recorder rekeys its sink
        // on the first of them, and `session()` names it ever after. A
        // disabled handle adopts nothing.
        let (clock, _control) = crate::test_support::ManualClock::shared();
        let sink = std::sync::Arc::new(crate::test_support::RecordingSink::new("kept"));
        let options = crate::config::TelemetryOptions {
            policy: ContentPolicy {
                detail: crate::config::Detail::Full,
                capture: [crate::config::Capture::Wire].into_iter().collect(),
            },
            flush_ms: 1,
            ..crate::config::TelemetryOptions::defaults()
        };
        let (handle, join) = crate::recorder::Recorder::spawn_for_test(
            &options,
            vec![Box::new(crate::test_support::SharedSink(
                std::sync::Arc::clone(&sink),
            ))],
            clock,
            None,
        );
        let resumed = Uuid::from_u128(0x77);
        handle.adopt_session(resumed);
        assert_eq!(handle.session(), Some(resumed), "adopted at once");
        let parts = |kind| Parts {
            kind,
            turn: None,
            call_id: None,
            span: None,
            data: serde_json::json!({}),
        };
        let _taken = handle.record(parts(Kind::ModelRequestShape));
        let _taken = handle.record(parts(Kind::TurnEnd));
        let _report = handle.shutdown(Duration::from_secs(5));
        drop(join);
        let records = sink.records();
        assert_eq!(records.len(), 2, "{records:?}");
        assert!(
            records.iter().all(|record| record.session == Some(resumed)),
            "every record after the adoption carries it: {records:?}"
        );
        TelemetryHandle::disabled().adopt_session(resumed);
    }

    #[test]
    fn every_stamp_takes_the_next_number_and_the_session_in_turn() {
        // The sequence starts at one and advances by one per stamp, read
        // under the sending lock so no two records share a number or skip
        // one; the clocks are read at the stamp, so a manual clock moved
        // between stamps shows in `mono_ns`; and the session rides once
        // set, `None` before. A stamp alone queues nothing: the counters
        // the report reads are the recorder's to move.
        let (clock, control) = crate::test_support::ManualClock::shared();
        let shared = Shared::new(ContentPolicy::default(), clock, 1024);
        let parts = |kind| Parts {
            kind,
            turn: None,
            call_id: None,
            span: None,
            data: serde_json::json!({}),
        };
        let first = shared.stamp(parts(Kind::RunStart));
        assert_eq!(first.seq, 1, "the sequence starts at one");
        assert_eq!(first.session, None, "no session before one is set");
        control.advance_nanos(2_000_000);
        let session = Uuid::new_v4();
        shared.set_session(Some(session));
        let second = shared.stamp(parts(Kind::RunEnd));
        assert_eq!(second.seq, 2, "the next number, with none skipped");
        assert_eq!(
            second.mono_ns, 2_000_000,
            "the monotonic clock is read at the stamp"
        );
        assert!(
            second.ts_us >= first.ts_us,
            "the wall clock never runs backwards between stamps"
        );
        assert_eq!(second.session, Some(session), "the session set in between");
        assert_eq!(second.kind, Kind::RunEnd, "and the parts' own kind");
        let report = shared.report(false);
        assert_eq!(
            (
                report.queued,
                report.written,
                report.dropped,
                report.sink_errors
            ),
            (0, 0, 0, 0),
            "a stamp queues nothing: {report:?}"
        );
    }

    #[test]
    fn a_disabled_handle_is_clone_and_send_sync() {
        assert_send_sync::<TelemetryHandle>();
        assert_send_sync::<Inner>();
        let handle = TelemetryHandle::disabled();
        let clone = handle.clone();
        assert_eq!(
            format!("{clone:?}"),
            "TelemetryHandle { on: false }",
            "the Debug shows whether a recorder stands behind the handle and nothing else"
        );
        assert!(
            !TelemetryHandle::default().is_on(),
            "disabled is the default"
        );
        assert_eq!(clone.is_on(), handle.is_on(), "a clone is the same handle");
        assert!(
            !clone.records(Kind::TurnEnd),
            "a clone of a disabled handle records nothing"
        );
        assert_eq!(clone.session(), None, "and knows no session");
        assert_eq!(
            clone.max_field_bytes(),
            crate::config::DEFAULT_MAX_FIELD_BYTES,
            "and answers the default field cap, having nothing to cap"
        );
        assert_eq!(
            clone.policy(),
            ContentPolicy::off(),
            "and reports the off policy"
        );
        assert_eq!(
            clone.record(Parts {
                kind: Kind::TurnEnd,
                turn: None,
                call_id: None,
                span: None,
                data: serde_json::json!({}),
            }),
            Recorded::Skipped,
            "a clone records through the same queue"
        );
        assert_eq!(
            clone.shutdown(Duration::from_secs(0)),
            ShutdownReport::default(),
            "and a shutdown of nothing is the empty report"
        );
    }
}
