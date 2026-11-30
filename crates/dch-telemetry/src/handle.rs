//! The producer side: the handle every emitter writes through, and the
//! state it shares with the recorder thread.
//!
//! `record` is all a producer ever runs — the policy check, the stamping,
//! one `try_send` — so the engine and the UI never wait on telemetry and
//! never pay for a large payload: scrubbing and capping happen on the
//! recorder thread. A disabled handle is a `None` behind an `Arc`, and
//! every method on it is a constant.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, SyncSender, TrySendError};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use uuid::Uuid;

use crate::config::ContentPolicy;
use crate::record::{Kind, Parts, Record, Recorded};
use crate::recorder::{Item, SharedClock, ShutdownReport};

/// How a stamped record fared with the queue.
///
/// The handle's own answer, before it is told to a producer as
/// [`Recorded`].
enum Sent {
    /// The queue took it.
    ///
    /// It will be handed to the sinks unless the process ends first.
    Queued,

    /// A full or closed queue turned it away.
    ///
    /// Counted, and reported in the next `telemetry.dropped`.
    Dropped,
}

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

    /// The longest string a field may carry, for the host that sizes its
    /// own capture against it.
    ///
    /// The options' figure, kept as it was given so a handle can answer
    /// without reaching into the recorder thread.
    pub(crate) max_field_bytes: usize,

    /// The session the following records belong to, published by the
    /// producer that sends a `run.start` naming one.
    ///
    /// Read under a short mutex on every `record`; `None` until the first
    /// run, which the envelope carries as `null`.
    session: Mutex<Option<Uuid>>,

    /// The clock the stamping reads.
    ///
    /// Both stamps on a record come from it: the wall clock for `ts`, the
    /// monotonic one for `mono_ns`.
    pub(crate) clock: SharedClock,

    /// Held across stamping and sending, so the queue's order is the
    /// sequence's order.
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

    /// The records a full or closed queue turned away.
    ///
    /// Read by the recorder for its drop reports and again at shutdown.
    dropped: AtomicU64,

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
}

impl Shared {
    /// A shared state with its counters at zero and its sequence at one.
    ///
    /// The sequence starts at one, so the first record is 1 and the counters
    /// a reader sees after a run count records, not increments; the session
    /// is unknown until a `run.start` names one.
    pub(crate) fn new(policy: ContentPolicy, clock: SharedClock, max_field_bytes: usize) -> Self {
        Self {
            seq: AtomicU64::new(1),
            policy,
            max_field_bytes,
            session: Mutex::new(None),
            clock,
            sending: Mutex::new(()),
            queued: AtomicU64::new(0),
            dropped: AtomicU64::new(0),
            written: AtomicU64::new(0),
            sink_errors: AtomicU64::new(0),
        }
    }

    /// Stamp `parts` into a record: the next sequence number, both clocks,
    /// and the session — everything but the queue.
    ///
    /// The stamp takes the sending lock, so a record the recorder stamps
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

    /// Count a record the queue took, after a successful `try_send`.
    ///
    /// The first figure of the shutdown report; a record dropped for a full
    /// queue is counted elsewhere.
    fn count_queued(&self) {
        self.queued.fetch_add(1, Ordering::Relaxed);
    }

    /// Count a record dropped — a full or closed queue.
    ///
    /// The gap the sequence shows and this count agree.
    fn count_dropped(&self) {
        self.dropped.fetch_add(1, Ordering::Relaxed);
    }

    /// The counters as they stand, with `flushed` saying whether the
    /// recorder itself confirmed them.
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

    /// Stamp and send under one lock, so the queue's order is the
    /// sequence's order; a full or closed queue consumes the number all
    /// the same, which is the gap a drop leaves.
    ///
    /// A `run.start` whose `data.session` names a session publishes that
    /// session first, still under the lock, so the record itself and every
    /// record stamped after it carry the new id: producers need not wait
    /// for the recorder to learn the switch.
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
        match self.tx.try_send(Item::Record(record)) {
            Ok(()) => Sent::Queued,
            Err(TrySendError::Full(_) | TrySendError::Disconnected(_)) => Sent::Dropped,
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

    /// Whether the policy records this kind — the check an emitter makes
    /// before it builds a payload.
    ///
    /// A false here is the cheapest answer telemetry gives: the emitter
    /// spares itself the payload, and nothing reaches the recorder.
    #[must_use]
    pub fn records(&self, kind: Kind) -> bool {
        self.inner
            .as_ref()
            .is_some_and(|inner| inner.shared.policy.records(kind))
    }

    /// Offer one record to the recorder: the policy check, the stamping,
    /// and one non-blocking send.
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
            Sent::Queued => {
                inner.shared.count_queued();
                Recorded::Queued
            }
            Sent::Dropped => {
                inner.shared.count_dropped();
                Recorded::Skipped
            }
        }
    }

    /// The session the following records belong to, once a `run.start`
    /// has named it.
    ///
    /// `None` before the first run and on a disabled handle alike; a
    /// reader that needs the id before then asks the resume machinery,
    /// which knows it when a session is resumed.
    #[must_use]
    pub fn session(&self) -> Option<Uuid> {
        self.inner.as_ref().and_then(|inner| inner.session())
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
        let Some(inner) = &self.inner else {
            return ShutdownReport::default();
        };
        let started = std::time::Instant::now();
        let (reply, answers) = mpsc::channel();
        if !send_stop(&inner.tx, Item::Stop(reply), || started.elapsed() >= bound) {
            return inner.shared.report(false);
        }
        let left = bound.saturating_sub(started.elapsed());
        match answers.recv_timeout(left) {
            Ok(report) => report,
            Err(_) => inner.shared.report(false),
        }
    }

    /// The longest string a field may carry, for the host that sizes its
    /// own capture against the recorder's cap.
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

    /// The policy in force, for the emitters that gate fields on it.
    ///
    /// A clone, so an emitter reads it without holding anything.
    #[must_use]
    pub fn policy(&self) -> ContentPolicy {
        self.inner
            .as_ref()
            .map_or_else(ContentPolicy::off, |inner| inner.shared.policy.clone())
    }

    /// Build a handle over `inner`, for the recorder that spawns it.
    ///
    /// The only constructor that yields a live handle.
    pub(crate) fn over(inner: Arc<Inner>) -> Self {
        Self { inner: Some(inner) }
    }
}

/// Hand the stop request to the queue, retrying while the queue is full
/// and `expired` says the bound is not spent yet; `false` when the queue
/// closed or the bound ran out.
///
/// The queue may be full when `shutdown` is called — a busy recorder, a
/// slow sink — so one `try_send` is not enough. Each failed attempt sleeps
/// a millisecond and tries again while `expired` says there is time; a
/// closed queue ends it at once, since no recorder will ever read the
/// request.
fn send_stop(tx: &SyncSender<Item>, stop: Item, expired: impl Fn() -> bool) -> bool {
    let mut pending = stop;
    loop {
        match tx.try_send(pending) {
            Ok(()) => return true,
            Err(TrySendError::Full(item)) => {
                pending = item;
                if expired() {
                    return false;
                }
                std::thread::sleep(Duration::from_millis(1));
            }
            Err(TrySendError::Disconnected(_)) => return false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn assert_send_sync<T: Send + Sync + 'static>() {}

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
