//! The recorder thread: the queue's one consumer.
//!
//! It drains whatever is queued in batches, scrubs and caps each record,
//! learns the session a record names — a `run.start`'s own, or any record's
//! envelope, stamped with the session its producer published — writes to
//! every sink that takes
//! the kind, counts it into the metrics store, flushes on the interval,
//! emits a metrics snapshot on its own — dch's series, loopctl's rollup and
//! the recorder's own figures — after every run's end and on its timer,
//! and reports drops and sink errors as records of its own. Nothing a
//! sink does can block a producer — producers only ever `try_send` — and
//! nothing that fails here propagates: it is counted, and reported.

use std::sync::Arc;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};
use loopctl::metrics::{MetricsObserver, MetricsRegistry};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::config::{Detail, TelemetryOptions};
use crate::handle::{Closing, DROP_REASONS, Inner, Shared, TelemetryHandle, WRITE_FAILED};
use crate::metrics::MetricsStore;
use crate::record::{Kind, Parts, Record, strip_for};
use crate::redact::Redactor;
use crate::sink::{Sink, SinkError};

/// How long one wait on the queue lasts when nothing arrives; every timer is checked per tick.
///
/// The granularity of everything timed: a batch is dispatched as soon
/// as it arrives, since the wait ends on the first record, and the
/// flush and snapshot intervals are noticed within one tick of their
/// due time. A rekey a sink could not make is retried on the tick that
/// follows the failure, and at most once a tick from then on.
const TICK_NANOS: u64 = 50_000_000;

/// [`TICK_NANOS`] as a duration, the unit the queue's wait takes.
///
/// The same figure in the two forms the recorder needs: the wait takes a
/// duration, the timers compare nanoseconds.
const TICK: Duration = Duration::from_nanos(TICK_NANOS);

/// The most one batch hands a sink.
///
/// A larger queue is drained in several batches; the shutdown drain keeps the
/// bound too.
const MAX_BATCH: usize = 1_024;

/// The recorder thread's name.
///
/// What `ps` and a debugger show.
const THREAD_NAME: &str = "dch-telemetry";

/// The most of the recorder's own records a sink may have waiting.
///
/// A sink that fails every write keeps the newest of what was said about
/// it, and no more. Sixty-four is far more than a healthy run ever queues and small
/// enough that a dead sink's backlog costs nothing; the oldest go first,
/// since the newest reports say the most about now.
const MAX_PENDING_NOTICES: usize = 64;

/// The batches one pass of the loop drains at most.
///
/// Sixteen batches of [`MAX_BATCH`] records before the tick gets its turn,
/// whatever a producer keeps putting behind them: the timers run under a
/// sustained load instead of waiting for a queue that never empties, and a
/// stop request read mid-pass is acted on at the pass's end. The shutdown
/// drain is not bounded — admission has closed by then, and the queue can
/// only shrink.
const MAX_PASSES: usize = 16;

/// Nanoseconds in a millisecond, for the timers given in milliseconds.
///
/// The timers are compared in nanoseconds, the monotonic clock's unit.
const NANOS_PER_MILLI: u64 = 1_000_000;

/// Nanoseconds in a second, for the timers given in seconds.
///
/// The timers are compared in nanoseconds, the monotonic clock's unit.
const NANOS_PER_SEC: u64 = 1_000_000_000;

/// Time as the recorder and the handle read it, so the tests can set it.
///
/// Production uses [`SystemClock`]; a test hands the recorder a clock it moves
/// by hand.
pub trait Clock: Send + Sync {
    /// The wall clock.
    ///
    /// Stamped on every record as `ts`.
    fn now(&self) -> DateTime<Utc>;

    /// Nanoseconds since the recorder started.
    ///
    /// Stamped on every record as `mono_ns`, and the unit of the timers.
    fn monotonic_nanos(&self) -> u64;
}

/// The production clock.
///
/// `Utc::now()` for the wall clock, and an `Instant` taken when the recorder
/// started for the monotonic one.
#[derive(Debug)]
pub struct SystemClock {
    /// When the recorder started, the zero of the monotonic clock.
    ///
    /// `Instant` has no `Default`, so the clock's constructor sets it.
    started: Instant,
}

impl Default for SystemClock {
    /// The system clock, started now.
    ///
    /// `Instant` has no `Default`, so the zero of the monotonic clock is taken
    /// here rather than derived; the wall clock needs no starting point.
    fn default() -> Self {
        Self {
            started: Instant::now(),
        }
    }
}

impl Clock for SystemClock {
    /// The wall clock as the system reads it, right now.
    ///
    /// Resolution is whatever the platform's clock offers; the wire keeps
    /// microseconds of it — the most a 53-bit integer holds exactly, and
    /// so the most any reader built on such integers can hold.
    fn now(&self) -> DateTime<Utc> {
        Utc::now()
    }

    /// Nanoseconds since this clock was constructed.
    ///
    /// Read from the `Instant` taken at construction, so it never steps
    /// backwards as the wall clock can. A reading past `u64` saturates rather
    /// than wrapping — some 584 years into a run.
    fn monotonic_nanos(&self) -> u64 {
        self.started
            .elapsed()
            .as_nanos()
            .try_into()
            .unwrap_or(u64::MAX)
    }
}

/// A clock shared between the handle and the recorder.
///
/// One `Arc`: the handle stamps with it, the recorder times with it.
pub type SharedClock = Arc<dyn Clock>;

/// What the recorder reports when it stops.
///
/// Answered through the stop request; when the recorder does not answer in
/// time, the handle builds the same shape from the counters with `flushed:
/// false`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ShutdownReport {
    /// The records the queue took.
    ///
    /// Stamped and sent, whether or not a sink took them.
    pub queued: u64,

    /// The records the queue delivered to the sinks; the recorder's own notices are not counted.
    ///
    /// Counted as records leave the queue for the sinks, whichever sinks take
    /// them; a record every sink refuses is still written, in this sense,
    /// because the recorder did its part.
    pub written: u64,

    /// Every record dropped, by the queue, by a sink, or found still queued or held at the exit.
    ///
    /// The paths are a full or closed queue's refusals, every record a sink
    /// gave up — a batch its write refused outright, the records past the
    /// head a partway write took, which nothing retries — every record the
    /// recorder itself could not place — a snapshot
    /// or a producer record whose session the sink left before it was
    /// delivered, a record the pending bound set aside, a record a sink still
    /// held when the exit's last replay was over — and every record found
    /// still in the queue after the sinks finished. The queue's part is a gap
    /// in the sequence; the whole is a drop report's `queue_full` and `drops`
    /// figures summed over the run, what a sink gives up at its finish, and
    /// the exit's own loss — the last two after the last report. A cap's
    /// refusals are reported under `session_cap` and counted nowhere here.
    pub dropped: u64,

    /// The sink errors counted during the run.
    ///
    /// One per failed call to a sink — writes, flushes, finishes and
    /// rekeys — and one for a refused delivery of a list of notices whose
    /// text is new to the sink; a cap refusal is not a failure, and a
    /// delivery refused again with a text the sink already failed with is
    /// a retry, not counted again.
    pub sink_errors: u64,

    /// Whether the recorder itself confirmed these numbers.
    ///
    /// `false` when it did not answer `shutdown` in time, or when its thread
    /// was already gone and the queue closed behind it. True only when the
    /// recorder itself answered the stop request with
    /// these numbers; `false` means the handle read its counters while
    /// the recorder was still finishing — a stuck sink, usually — and the
    /// figures are as good as the last moment the recorder updated them.
    pub flushed: bool,
}

/// What travels down the queue: a record, the session the host set, or the request to stop.
///
/// One channel, so each takes its place behind the records already queued,
/// and the drain is simply everything that precedes it.
pub(crate) enum Item {
    /// One record, stamped by its producer.
    ///
    /// Complete except for the scrubbing and capping the recorder does.
    Record(Record),

    /// The session the following records belong to, as the host set it: a switch to one, or the return to none.
    ///
    /// Sent under the lock hold that publishes the session to the handles,
    /// so it stands behind every record stamped before it and ahead of every
    /// record stamped after. The recorder reads it in that order: the
    /// records before it reach the file of the session they name, and the
    /// ones after it land where the item puts the sinks — a session's own
    /// file, or a fresh staging file for none, the rollback of a session
    /// adopted ahead of a run that did not commit. An item the queue refused
    /// — the control slot taken by an unread one — is owed to
    /// [`Shared::owe`], as is a later word that finds it owed, and the
    /// recorder applies the owed word where it would have read the item: once
    /// nothing counted stands in the queue, and before a normal close is
    /// written — a forced close is written first, and the word follows it in
    /// that tick.
    Session(SessionItem),

    /// Stop, drain, finish, and answer here.
    ///
    /// The request says where the report goes and whether the session
    /// closes around the drain.
    Stop(StopRequest),
}

/// The part of a stop's budget the exit keeps for the close and the finishes.
///
/// The courtesy rekeys at the exit — the last attempt, and the tick's
/// retry on the stop's own pass — ask within what is left of the budget
/// before this: a disk that takes its whole share to answer is not to have
/// the close arrive after the caller's deadline, when the caller has
/// already read `flushed: false` off the counters and gone. A stop that
/// leaves nothing to reserve — less than this — asks nothing.
const CLOSE_RESERVE: Duration = Duration::from_millis(100);

/// The queue slots kept for the control items, beyond the records' bound.
///
/// The channel is this much deeper than the records' bound, and a producer
/// is admitted only while fewer than the bound are in the queue — counted in
/// as it sends, under the sending lock, and out as the recorder takes an
/// item — so a session item sent under the same lock hold always finds
/// room: it stands behind the records queued before it, and the records
/// stamped after it queue behind it, a rollback ordered with record
/// admission even when producers filled the queue. The count is taken after
/// the recorder has an item in hand, so a producer may find the queue full
/// for the moment between the two and turn one record away early — the safe
/// direction, the reserve never taken. A stop waiting its turn may take a
/// reserved slot while no session item stands owed — while one does, the
/// stop waits for it; a session item sent behind an unread first one may
/// then find none, and the handle keeps that one owed for the recorder's
/// next tick.
pub(crate) const RESERVED_SLOTS: usize = 1;

/// What a session item names: a switch to a session, or the return to none.
///
/// The payload of [`Item::Session`] and of the owed slot alike, so the
/// handle hands the recorder the same word whether the queue took the item
/// or refused it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct SessionItem(pub(crate) Option<Uuid>);

/// A stop request: where the shutdown report goes, and whether the session closes around the drain.
///
/// What [`Item::Stop`] carries. The first request received sets the
/// recorder's course; every later one is kept and answered with the same
/// final report.
#[derive(Debug)]
pub(crate) struct StopRequest {
    /// The caller's reply channel for the shutdown report.
    ///
    /// Answered once the recorder has drained, flushed and finished, or
    /// not at all when the caller stops waiting first.
    pub(crate) reply: Sender<ShutdownReport>,

    /// How the session closes around the drain; `None` closes nothing.
    ///
    /// The first request's closing is the one honoured.
    pub(crate) closing: Option<Closing>,

    /// When the caller's whole budget runs out: one absolute deadline, set as the stop starts.
    ///
    /// The queue's wait, the drain, the exit's last attempt at a rekey
    /// still owed, the final flushes and every sink's
    /// finish all spend the same budget — each `rekey_within` and
    /// `finish_within` gets only what is left before it — so no step
    /// restarts it. The first
    /// request's deadline is the one honoured; a sink that holds records in
    /// flight gets at most what remains to send them.
    pub(crate) deadline: Instant,
}

/// How the recorder tells the operator what it could not do.
///
/// The binary hands in a closure that reaches the operator — a line on
/// the terminal — since the crate has no terminal of its own and must not
/// print. Called on the recorder thread, once per sink per failure and
/// never per record: a sink that cannot be keyed to its session is
/// retried until it can, and said once.
pub type SinkReporter = Arc<dyn Fn(&str) + Send + Sync>;

/// loopctl's metrics, handed to the recorder so a snapshot can carry them.
///
/// The binary creates the observer and the registry when telemetry is on
/// and hooks both in here; every `metrics.snapshot` then carries loopctl's
/// rollup under `loopctl` beside dch's own series. A recorder spawned with
/// none writes `null` there, and the handle hands the observer to a runner
/// as a second observer only when there is one.
#[derive(Clone, Default)]
pub struct Hooks {
    /// The observer loopctl's callbacks fill.
    ///
    /// `None` when the caller hooked none in: the snapshot's `agent` is
    /// `null` then, and the `loopctl` block still stands while a registry
    /// is hooked.
    pub agent: Option<Arc<MetricsObserver>>,

    /// The registry loopctl's own metric events fill.
    ///
    /// `None` when the caller hooked none in: a snapshot then carries
    /// `null` for the registry and only dch's own series.
    pub registry: Option<Arc<MetricsRegistry>>,
}

impl std::fmt::Debug for Hooks {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Hooks")
            .field("agent", &self.agent.is_some())
            .field("registry", &self.registry.is_some())
            .finish()
    }
}

impl Hooks {
    /// No hooks: what a recorder spawned without loopctl's metrics has.
    ///
    /// Both hooks `None`, so every snapshot carries dch's own series and
    /// nothing of loopctl's.
    #[must_use]
    pub fn none() -> Self {
        Self::default()
    }
}

/// Starts the recorder.
///
/// A unit struct: everything it does is in [`Recorder::spawn`].
pub struct Recorder;

impl Recorder {
    /// Start the recorder thread behind a handle, or return the disabled handle when there is nothing to do.
    ///
    /// `Detail::Off` means no recorder whatever the sinks: the policy
    /// records no kind, so there is nothing for a thread to write, and the
    /// disabled handle is returned with no join handle. Anything else
    /// starts one thread, named `dch-telemetry`, over the system clock,
    /// and the sinks move into it. `reporter` is where the recorder's own
    /// word to the operator goes: a sink that cannot be keyed to its
    /// session, said once, and a sink taken out of the run, said once;
    /// `None` says neither to anyone.
    ///
    /// The options are consumed: the policy moves into the state the
    /// handle reads, and the timers and the scrubbing into the thread. The
    /// options' own `sinks` list is not read here — the binary built
    /// `sinks` from it — and goes with the rest.
    ///
    /// A thread the OS refuses to start leaves telemetry off for the run,
    /// with a warning on the log: the handle returned is the disabled
    /// one, so no emitter builds a payload for a recorder that is not
    /// there.
    #[must_use]
    pub fn spawn(
        options: TelemetryOptions,
        sinks: Vec<Box<dyn Sink>>,
        reporter: Option<SinkReporter>,
    ) -> (TelemetryHandle, Option<JoinHandle<()>>) {
        Self::spawn_with_hooks(options, sinks, reporter, Hooks::none())
    }

    /// [`Recorder::spawn`] with loopctl's metrics hooked in.
    ///
    /// Everything is as [`Recorder::spawn`] describes, and the hooks hand
    /// the recorder loopctl's observer and registry: every snapshot then
    /// carries their rollup under `loopctl`, and the handle can hand the
    /// observer to a runner as a second observer
    /// ([`TelemetryHandle::metrics_observer`]).
    #[must_use]
    pub fn spawn_with_hooks(
        options: TelemetryOptions,
        sinks: Vec<Box<dyn Sink>>,
        reporter: Option<SinkReporter>,
        hooks: Hooks,
    ) -> (TelemetryHandle, Option<JoinHandle<()>>) {
        Self::spawn_with_clock(
            options,
            sinks,
            Arc::new(SystemClock::default()),
            reporter,
            hooks,
        )
    }

    /// [`Recorder::spawn`] over a clock the caller supplies.
    ///
    /// The tests' seam: production always builds the system clock, and a
    /// test hands in one it moves by hand. Everything else is as
    /// [`Recorder::spawn`] describes: the options are taken apart into the
    /// shared state and the thread's settings, the queue is bounded at the
    /// options' `queue` slots (one at least), the sender lives behind the
    /// handle alone, and the sinks move into the thread.
    fn spawn_with_clock(
        options: TelemetryOptions,
        sinks: Vec<Box<dyn Sink>>,
        clock: SharedClock,
        reporter: Option<SinkReporter>,
        hooks: Hooks,
    ) -> (TelemetryHandle, Option<JoinHandle<()>>) {
        let TelemetryOptions {
            policy,
            redaction,
            max_field_bytes,
            queue,
            flush_ms,
            snapshot_secs,
            sinks: _,
        } = options;
        if policy.detail == Detail::Off {
            return (TelemetryHandle::disabled(), None);
        }
        let record_slots = queue.max(1);
        let shared = Arc::new(
            Shared::new(policy, clock, max_field_bytes)
                .with_observer(hooks.agent.clone())
                .with_record_slots(record_slots),
        );
        let (tx, rx) = mpsc::sync_channel(record_slots.saturating_add(RESERVED_SLOTS));
        let inner = Arc::new(Inner::new(tx, Arc::clone(&shared)));
        let settings = RunnerSettings {
            redactor: Redactor::new(redaction, max_field_bytes),
            flush_every: flush_ms.saturating_mul(NANOS_PER_MILLI),
            snapshot_every: snapshot_secs.saturating_mul(NANOS_PER_SEC),
            reporter,
        };
        let handle = TelemetryHandle::over(Arc::clone(&inner));
        for sink in &sinks {
            sink.set_handle(handle.sink_side());
        }
        let runner = Runner::new(Arc::clone(&shared), rx, sinks, settings, hooks);
        let joined = thread::Builder::new()
            .name(THREAD_NAME.to_string())
            .spawn(move || runner.run());
        settle_spawn(inner, joined)
    }

    /// [`Recorder::spawn`] over a borrowed options value and a manual
    /// clock, for the tests.
    ///
    /// Compiled only under `cfg(test)`. A test usually builds its options
    /// once and changes them between runs, so the value is cloned here
    /// rather than moved; the reporter is the test's own or none, and no
    /// loopctl metrics are hooked in.
    #[cfg(test)]
    pub(crate) fn spawn_for_test(
        options: &TelemetryOptions,
        sinks: Vec<Box<dyn Sink>>,
        clock: SharedClock,
        reporter: Option<SinkReporter>,
    ) -> (TelemetryHandle, Option<JoinHandle<()>>) {
        Self::spawn_with_clock(options.clone(), sinks, clock, reporter, Hooks::none())
    }

    /// [`Recorder::spawn_for_test`] with loopctl's metrics hooked in.
    ///
    /// The pins' entrance to the rollup: the same borrowed options and
    /// manual clock as `spawn_for_test`, with the observer and the registry
    /// a test builds handed to the recorder as a live run hands them.
    #[cfg(test)]
    pub(crate) fn spawn_for_test_with_hooks(
        options: &TelemetryOptions,
        sinks: Vec<Box<dyn Sink>>,
        clock: SharedClock,
        reporter: Option<SinkReporter>,
        hooks: Hooks,
    ) -> (TelemetryHandle, Option<JoinHandle<()>>) {
        Self::spawn_with_clock(options.clone(), sinks, clock, reporter, hooks)
    }
}

/// Turn a spawn attempt into what the caller gets.
///
/// A started thread yields a live handle over it. A thread the OS would
/// not start — a process limit, exhausted memory — yields the disabled
/// pair and a warning, since a handle that looked live would have every
/// emitter building payloads for a queue nobody reads; the sender goes
/// with it, and the receiver was dropped with the runner it was handed
/// to.
fn settle_spawn(
    inner: Arc<Inner>,
    joined: std::io::Result<JoinHandle<()>>,
) -> (TelemetryHandle, Option<JoinHandle<()>>) {
    match joined {
        Ok(join) => (TelemetryHandle::over(inner), Some(join)),
        Err(error) => {
            tracing::warn!(
                target: "dch::telemetry",
                %error,
                "the recorder thread could not be started; telemetry is off for this run"
            );
            (TelemetryHandle::disabled(), None)
        }
    }
}

/// What the thread takes from the options, as the shared state takes the rest.
///
/// Built in `spawn_with_clock` from the destructured options and moved
/// into the thread with the sinks; the shared state takes the policy and
/// the queue, and nothing else crosses.
struct RunnerSettings {
    /// The scrub and cap pass every record goes through.
    ///
    /// Built once from the options; the only place a payload is inspected.
    redactor: Redactor,

    /// The flush interval in nanoseconds.
    ///
    /// Checked once per tick against the monotonic clock.
    flush_every: u64,

    /// The snapshot interval in nanoseconds; zero switches it off, which the configuration never asks for.
    ///
    /// Checked once per tick against the monotonic clock, after the flush.
    snapshot_every: u64,

    /// Where the recorder says what it cannot do: an unkeyable sink, a sink taken out of the run.
    ///
    /// Each is said once. The binary's line to the operator; `None` when the caller gave none.
    reporter: Option<SinkReporter>,
}

/// One sink under the recorder's care.
///
/// The sink, and what the recorder remembers about it.
struct SinkState {
    /// The sink itself.
    ///
    /// Owned by the recorder thread for the run.
    sink: Box<dyn Sink>,

    /// Whether the recorder still writes to it; `Disabled` turns it off.
    ///
    /// An I/O error leaves it in: a flaky disk may come back.
    active: bool,

    /// The last error text reported for this sink, so a repeated failure is reported once.
    ///
    /// The error's `Display` text, compared as a string: the same failure
    /// twice is reported once, a different one is reported again. Never
    /// cleared — a sink that recovers and fails the same way later has
    /// failed the same way.
    last_error: Option<String>,

    /// Whether what the sink holds pending was already tried and refused.
    ///
    /// Set when a notice delivery fails and its unwritten records stay
    /// pending; taken when the next delivery of that sink begins. The
    /// delivery that lands after a refusal is the recovery: the error's
    /// text, deduped for the notice until then, is forgotten with it, so
    /// the next failure in the same words is counted and said as a new one.
    delivery_is_retry: bool,

    /// The refusals already counted in a drop report.
    ///
    /// The next report counts the difference.
    reported_refused: u64,

    /// The records waiting for this sink to take them.
    ///
    /// The recorder's own notices, and the producer records a sink that
    /// owed a destination — or could not write a batch — holds until it can
    /// write them in order. A failed write hands the list back, a disabled
    /// sink drops it, and the exit books what no destination is left for.
    /// Bounded by [`MAX_PENDING_NOTICES`].
    pending: Vec<Record>,

    /// The session this sink is keyed to, as its own rekey confirmed it.
    ///
    /// `None` while it stages, or until a rekey succeeds. The recorder's
    /// own `keyed` moves only when every active sink has confirmed, so a
    /// snapshot or close queued to a sink that moved while another still
    /// owes its rekey must be stamped with the recipient's key, not the
    /// recorder's reading — the file sink moved to Y would file a close
    /// that said X.
    keyed: Option<Uuid>,

    /// The session a rekey could not deliver, kept until a retry can.
    ///
    /// Set when `rekey` answers an error other than `Disabled` and cleared
    /// when a retry succeeds or a later session names itself and the sink
    /// rekeys there. Until then the records naming that session are held in
    /// the sink's list, written nowhere — a record only goes where the sink's
    /// destination already says it belongs — and [`Runner::retry_rekeys`]
    /// keeps asking, at most once a tick.
    needs_rekey: Option<Uuid>,

    /// Whether the sink still owes the return to staging a boundary asked for.
    ///
    /// Set when `rekey(None)` answered an error other than `Disabled`, and
    /// cleared when a retry succeeds or a later session names itself and the
    /// sink rekeys there — the return is moot once a session is named again.
    /// Until then the file the sink holds is the one the rollback left, every
    /// record it is offered is held for it, and [`Runner::retry_rekeys`]
    /// keeps asking.
    staging_owed: bool,

    /// What the sink's file holds of the run's history, as the recorder can know it.
    ///
    /// Read as a batch or a held list is judged, in their order, and written
    /// back as the judgement and the write leave it. A delta history builds
    /// on the one before it, and a reader of a file applies it only over a
    /// prefix the file holds; the observer advances its baseline on the
    /// recorder's word that a history landed in every sink, a word a sink
    /// holding the record does not withhold — so a history that leaves a
    /// sink's list unwritten after that word leaves the next delta with
    /// nothing to build on in that file. [`Baseline::Lost`] standing, no
    /// delta is written to the sink: one offered is booked undelivered and
    /// counted offered, so the word leaves the observer's next history
    /// whole. A whole history the sink writes or holds stands the baseline
    /// up again; one it cannot deliver, or whose write fails, loses it.
    baseline: Baseline,
}

/// What a sink's file holds of the run's history.
///
/// The standing a delta history is judged against, kept per sink and read in
/// the records' own order; see [`SinkState::baseline`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Baseline {
    /// Every history the observer's baseline covers is in the file, or held in the list ahead of what builds on it.
    ///
    /// The standing a sink starts with and keeps while nothing of the
    /// history leaves it unwritten: the first history of a run is whole, and
    /// each delta after it is written in order behind the one it builds on.
    Held,

    /// A history the baseline covers left the sink unwritten, and no whole one has landed since.
    ///
    /// The standing after a loss: a delta offered meanwhile has nothing in
    /// the file to build on and is booked, not written, until a whole
    /// history lands — the one the observer writes next, having been told.
    Lost,
}

/// How one drain of the queue ended.
///
/// Read by the drains that fill batches: the loop's pass ends at a stop,
/// the shutdown's goes past every one, and a full batch is dispatched and
/// asked again.
enum Drained {
    /// The batch is full; the queue may hold more.
    ///
    /// The next drain takes what stands behind it.
    Full,

    /// A stop came off the queue, not yet acted on.
    ///
    /// The batch before it is dispatched first; then the stop is taken
    /// through [`Runner::take_stop`], so a forced stop's close never lands
    /// ahead of a boundary the batch carries. The queue may hold more.
    Stop(StopRequest),

    /// A session item came off the queue, not yet acted on.
    ///
    /// The batch before it is dispatched first, into the file of the session
    /// its records name; then the sinks take the item's session through
    /// [`Runner::switch_to`]. The queue may hold more.
    Session(SessionItem),

    /// The queue is empty or closed.
    ///
    /// Nothing stands behind the batch; a closed queue ends the loop's wait
    /// the same way.
    Exhausted,
}

/// The recorder thread's state.
///
/// Everything the loop touches, in one place, moved into the thread.
struct Runner {
    /// What the handle reads.
    ///
    /// The counters, which the recorder keeps updated as it goes — and no
    /// sender, so the queue closes when the last handle is gone.
    shared: Arc<Shared>,

    /// The queue's receiving end.
    ///
    /// Drained by `drain` and `drain_all` only.
    rx: Receiver<Item>,

    /// The sinks, written in order.
    ///
    /// In the order the options listed them.
    sinks: Vec<SinkState>,

    /// The scrub and cap pass every record goes through.
    ///
    /// Built once from the options; the only place a payload is inspected.
    redactor: Redactor,

    /// The flush interval in nanoseconds.
    ///
    /// Checked once per tick against the monotonic clock.
    flush_every: u64,

    /// The snapshot interval in nanoseconds; zero switches it off.
    ///
    /// Checked once per tick against the monotonic clock.
    snapshot_every: u64,

    /// The metrics store: dch's own series, counted from the records.
    ///
    /// Every record some sink takes is counted here once, after the
    /// scrubbing, and so is each notice the recorder makes, at the moment
    /// it makes it; a snapshot reads the store and never resets it.
    metrics: MetricsStore,

    /// loopctl's metrics, when the caller hooked them in.
    ///
    /// Read at each snapshot for the `loopctl` block; both `None` writes
    /// `null` there.
    hooks: Hooks,

    /// The session learned from the last record that named one.
    ///
    /// A `run.start` in its data, any record in its envelope; a change
    /// rekeys every sink.
    session: Option<Uuid>,

    /// The queue-full drops already counted in a report.
    ///
    /// The next report counts the difference against the queue's own
    /// counter; the sinks' drops are kept apart, per reason, below.
    reported_queue_dropped: u64,

    /// The per-reason drop counts as the last drop report read them, by [`DROP_REASONS`] entry.
    ///
    /// The differences since this reading are what the next report's
    /// `drops` list carries, so each reason is reported once and the two
    /// named figures are kept apart from them.
    reported_drops: [u64; DROP_REASONS.len()],

    /// The stop request, once received.
    ///
    /// Kept until the drain is done, then answered; its closing says
    /// whether, and how, the session closes around the drain.
    stop: Option<StopRequest>,

    /// Every stop request that arrived after the one being acted on.
    ///
    /// Each carries its own reply channel; they are answered with the
    /// final report once the recorder has finished, so a second caller
    /// is told the truth about the drain rather than losing its answer to
    /// an overwritten sender.
    surplus_stops: Vec<StopRequest>,

    /// Whether a dispatch is on the stack.
    ///
    /// The invariant that keeps the drain a loop: a dispatch writes and
    /// returns, and never drains — the callers do — delivering the pending
    /// notices in one place only, just before a rekey. Checked under
    /// `debug_assert`, so a regression that re-enters the drain fails the
    /// suite in a debug build rather than the process in the field, where
    /// a deep enough nesting would overflow the stack.
    dispatching: bool,

    /// The session every active sink is keyed to.
    ///
    /// `None` while they stage, and unchanged by a rekey any active sink
    /// could not make: it moves when the whole set has switched, on the
    /// first try, on the retry that clears the last debt, or when the sink
    /// that could not switch leaves the run. The session a
    /// drop report is stamped with and written under — the one whose file
    /// the sinks are writing — which the handles' published session may
    /// already have left, since a producer publishes a new session when it
    /// emits the `run.start`.
    keyed: Option<Uuid>,

    /// When a rekey a sink could not make is next tried, in monotonic nanoseconds.
    ///
    /// Zero until the first retry has run, so the first retry waits for no
    /// tick beyond the one that follows the failure; one tick past each
    /// retry after that, whatever arrives in between.
    next_rekey_try: u64,

    /// The sequence numbers of the notices already counted into the by-kind totals.
    ///
    /// They are counted whichever sink took them. A sink that refuses a delivery
    /// keeps its list and is asked again on
    /// a later one; without this set the second delivery would count the
    /// batch a second time. Cleared when the session is rekeyed, since no
    /// notice queued before a switch is delivered after it.
    counted_notices: std::collections::HashSet<u64>,

    /// Whether the session's close was written.
    ///
    /// Set by [`Runner::close`]: after it, a sink's failure is counted and
    /// said to the reporter, and queues no notice — the close is the last
    /// record, whatever a sink's wording after it.
    closed: bool,

    /// Where the recorder says what it cannot do: an unkeyable sink, a sink taken out of the run.
    ///
    /// Each is said once. The binary's line to the operator; `None` when the caller gave none.
    reporter: Option<SinkReporter>,
}

impl Runner {
    /// Assemble the thread's state before the thread exists.
    ///
    /// Every sink starts active with nothing remembered about it — no
    /// error, no refusals, nothing pending, no rekey owed — and the timers
    /// come from the settings as given. The session is unknown until the
    /// first record that names one is dispatched — a `run.start`, or any
    /// record's envelope — and no stop request has arrived.
    fn new(
        shared: Arc<Shared>,
        rx: Receiver<Item>,
        sinks: Vec<Box<dyn Sink>>,
        settings: RunnerSettings,
        hooks: Hooks,
    ) -> Self {
        shared.set_lossy(sinks.iter().any(|sink| sink.may_lose_batches()));
        Self {
            shared,
            rx,
            sinks: sinks
                .into_iter()
                .map(|sink| SinkState {
                    sink,
                    active: true,
                    last_error: None,
                    delivery_is_retry: false,
                    reported_refused: 0,
                    pending: Vec::new(),
                    keyed: None,
                    needs_rekey: None,
                    staging_owed: false,
                    baseline: Baseline::Held,
                })
                .collect(),
            redactor: settings.redactor,
            flush_every: settings.flush_every,
            snapshot_every: settings.snapshot_every,
            metrics: MetricsStore::default(),
            hooks,
            reporter: settings.reporter,
            session: None,
            reported_queue_dropped: 0,
            reported_drops: [0; DROP_REASONS.len()],
            counted_notices: std::collections::HashSet::new(),
            closed: false,
            stop: None,
            surplus_stops: Vec::new(),
            dispatching: false,
            keyed: None,
            next_rekey_try: 0,
        }
    }

    /// The loop: wait, drain, dispatch, tick — until a stop request or the last handle's departure.
    ///
    /// Each pass waits up to [`TICK`] for the queue. A record starts a
    /// batch that `drain` tops up; a stop request is kept for the loop's
    /// condition and honoured after the batch in hand is dispatched; a
    /// closed queue — every handle dropped — ends the loop the same way.
    /// After every pass the timers are checked.
    ///
    /// On the way out the queue is drained dry, the owed session word is
    /// applied once nothing counted stands in it, the drops are reported,
    /// whatever was queued behind that report is drained too, and the pending
    /// notices are delivered. A sink still owing a rekey or its return is
    /// asked once more for each debt, its return and then the session
    /// standing over it, each ask within what is left of the exit's one
    /// budget — the stop's, or two seconds where no stop stands — while the
    /// stop is not forced: a disk that came back at the end is not to lose
    /// its records for want of one try, a disk that will not answer is not
    /// to hold the close past the bound, and a forced exit's bound is its
    /// close's own. A sink that still owes its return after that has its
    /// held list booked, since
    /// no destination is left to write it to, every other sink keeping its
    /// held records for the replays still to come. A normal close then
    /// flushes, delivers once more, takes one last look at the queue — so no
    /// session word sent during those deliveries is left behind — and books
    /// whatever that look left a sink holding, before the close is written; a
    /// forced close was written the moment its stop was taken. After the last
    /// delivery every record still held is booked, notices and snapshots
    /// among them, since nothing remains to deliver them: a sink whose writes
    /// kept failing to the end is counted undelivered and the report's
    /// figures add up. Every sink is flushed and then finished, the records that landed
    /// during the finish are booked, and every stop request is answered with
    /// the final counters. A caller that stopped waiting before the answer
    /// is noted in the debug log and nothing more: the exit it asked for has
    /// happened.
    fn run(mut self) {
        let started = self.shared.mono();
        let mut last_flush = started;
        let mut last_snapshot = started;
        while self.stop.is_none() {
            let received = match self.rx.recv_timeout(TICK) {
                Ok(item) => Some(self.received(item)),
                Err(RecvTimeoutError::Timeout) => None,
                Err(RecvTimeoutError::Disconnected) => break,
            };
            if let Some(item) = received {
                match item {
                    Item::Stop(stop) => self.take_stop(stop),
                    Item::Session(item) => self.switch_to(item),
                    Item::Record(record) => {
                        let mut batch = vec![record];
                        let drained = self.drain(&mut batch);
                        self.dispatch(&mut batch);
                        match drained {
                            Drained::Stop(stop) => self.take_stop(stop),
                            Drained::Session(item) => self.switch_to(item),
                            Drained::Full | Drained::Exhausted => {}
                        }
                        self.settle();
                    }
                }
            }
            self.on_tick(&mut last_flush, &mut last_snapshot);
        }
        self.shared.close_admission();
        self.drain_all();
        self.apply_owed_word();
        self.report_drops();
        self.drain_all();
        self.deliver_pending();
        let forced = self
            .stop
            .as_ref()
            .is_some_and(|stop| matches!(stop.closing, Some(Closing::Forced)));
        let deadline = self.stop.as_ref().map_or_else(
            || {
                Instant::now()
                    .checked_add(Duration::from_secs(2))
                    .unwrap_or_else(Instant::now)
            },
            |stop| stop.deadline,
        );
        let courtesy_by = deadline
            .checked_sub(CLOSE_RESERVE)
            .unwrap_or_else(Instant::now);
        if !forced {
            self.last_attempt(courtesy_by);
        }
        self.book_the_held(Booking::StagingOwed);
        if matches!(
            self.stop.as_ref().and_then(|stop| stop.closing),
            Some(Closing::Normal)
        ) {
            self.flush_all();
            self.deliver_pending();
            self.last_look();
            self.book_the_held(Booking::ProducerRecords);
            self.close("normal");
        }
        self.flush_all();
        self.deliver_pending();
        self.book_the_held(Booking::Everything);
        self.finish_all(deadline);
        self.book_the_late();
        let mut answerable = std::mem::take(&mut self.surplus_stops);
        answerable.extend(self.stop.take());
        let report = self.shared.report(true);
        for StopRequest { reply, .. } in answerable {
            if reply.send(report).is_err() {
                tracing::debug!(
                    target: "dch::telemetry",
                    "a shutdown caller stopped waiting before the report"
                );
            }
        }
    }

    /// Book the records a sink still holds at the exit, under the rule the moment names.
    ///
    /// A sink that still owes its return to staging loses its whole held list
    /// under every rule — the file it holds is the one the rollback left, no
    /// destination is left to write to, and nothing is written there to clear
    /// the list. Every other sink keeps its records under the first rule, for
    /// the replays still to come, since a write that failed once may land on
    /// the next; loses its producer records under the second, a sink that owes
    /// nothing and whose writes kept failing to the end included, and keeps
    /// its notices, which a later delivery may still write; and loses
    /// everything under the third, the last delivery over. Each record is
    /// counted undelivered, as one evicted from the list would have been, and
    /// leaves the list, so the report's and the close's dropped figures hold
    /// it. The exit runs the first after the first replay, the second after
    /// the last look — whose dispatch may leave a sink holding a record
    /// nothing else would look at — and the third after the last delivery.
    fn book_the_held(&mut self, booking: Booking) {
        for state in &mut self.sinks {
            if state.staging_owed {
                for _ in 0..state.pending.len() {
                    self.shared.count_undelivered();
                }
                state.pending.clear();
                continue;
            }
            let lost: Vec<bool> = state
                .pending
                .iter()
                .map(|record| match booking {
                    Booking::StagingOwed => false,
                    Booking::ProducerRecords => is_producer_record(record),
                    Booking::Everything => true,
                })
                .collect();
            for lost in &lost {
                if *lost {
                    self.shared.count_undelivered();
                }
            }
            let mut lost = lost.into_iter();
            state.pending.retain(|_| !lost.next().unwrap_or(true));
        }
    }

    /// Book the records producers sent while the sinks were finishing, and keep the stops sent then.
    ///
    /// The queue stays open until this thread returns, and a frame lane or
    /// a late callback can land a record in the time the sinks take to
    /// finish — counted queued by its producer, never dispatched. Each is
    /// counted as the exit's own loss here, so the report's figures add up
    /// — queued is written plus dropped — and every record in the queue at
    /// the exit's drain is booked; the queue's own figure is left alone,
    /// since no queue refused them. The drain runs under the sending lock,
    /// so no record can land after its last look: a producer that held the
    /// lock finished its send before the drain began, and one that takes it
    /// after finds admission closed and books the refusal itself. A stop in
    /// the same window is answered with the rest instead of waiting out
    /// its bound; a session item in it is dropped, since the sinks have had
    /// their last call and nothing more is dispatched, and a word the queue
    /// refused is dropped with it, for the same reason and under the same
    /// lock: left standing, it would hold a later stop behind a recorder
    /// that is gone for the whole of the stop's bound.
    fn book_the_late(&mut self) {
        let mut late = 0_u64;
        {
            let _sending = self.shared.hold_sending();
            while let Ok(item) = self.rx.try_recv() {
                match self.received(item) {
                    Item::Record(_) => late = late.saturating_add(1),
                    Item::Session(_) => {}
                    Item::Stop(stop) => self.surplus_stops.push(stop),
                }
            }
            let _dropped = self.shared.take_owed_locked();
        }
        for _ in 0..late {
            self.shared.count_late();
        }
    }

    /// Keep a stop request: the first for the loop to act on, every later one answered at the end.
    ///
    /// Two handles may ask the recorder to stop at once, and both replies
    /// deserve the same truth; a later request never displaces the one
    /// the loop is already acting on. A forced close is written here, before
    /// the tick applies a session word the queue refused: every word owed
    /// when a stop is read is younger than the stop — a stop is not sent
    /// while a word stands — so the close belongs to the session the stop
    /// was sent under, and the word's place is after it, in that tick.
    fn take_stop(&mut self, stop: StopRequest) {
        if self.stop.is_some() {
            self.surplus_stops.push(stop);
            return;
        }
        if matches!(stop.closing, Some(Closing::Forced)) {
            self.close("forced");
            self.flush_all();
        }
        self.stop = Some(stop);
    }

    /// Write the session's close as the recorder's own record.
    ///
    /// The totals as the shared state knows them at this moment, the close
    /// itself left out of `by_kind`, so a reader can check them against the
    /// file; `exit` says whether the run ended on its own or was forced out;
    /// and `metrics` is the store's reading, the close itself already
    /// counted into `dch.telemetry.records` — the one figure a reader can
    /// check against the file's last line. `export` rides when the exit
    /// handed the exporters' figures over before the close: one object per
    /// exporter, the losses upstream does not count. Distributed and
    /// delivered like every notice, under the session the sinks are keyed
    /// to.
    fn close(&mut self, exit: &'static str) {
        let totals = self.shared.totals();
        let _ = self.set_bytes();
        let mut notice = self.shared.stamp(Parts {
            kind: Kind::SessionClose,
            turn: None,
            call_id: None,
            span: None,
            data: json!({
                "exit": exit,
                "queued": totals.queued,
                "dropped": totals.dropped,
                "sink_errors": totals.sink_errors,
                "elapsed_ms": totals.elapsed_ms,
                "by_kind": totals.by_kind,
            }),
        });
        self.metrics.count(&notice);
        if let Some(data) = notice.data.as_object_mut() {
            data.insert("metrics".to_string(), json!(self.metrics.snapshot()));
            if let Some(export) = self.shared.export_figures() {
                data.insert("export".to_string(), export);
            }
        }
        self.closed = true;
        self.queue_notices(std::slice::from_ref(&notice));
        self.deliver_pending();
    }

    /// Take one item off the queue, counted out of what its sender counted it into.
    ///
    /// A record or a session item leaves the producers' admission; a stop
    /// leaves the stops' own count, which the owed word's taking waits on
    /// beside it. Each was counted in by the producer or the handle that
    /// sent it under the sending lock.
    fn received(&self, item: Item) -> Item {
        match item {
            Item::Stop(_) => self.shared.count_stop_taken(),
            _ => self.shared.count_taken(),
        }
        item
    }

    /// Top `batch` up from the queue without waiting, to the batch bound.
    ///
    /// Only what is already queued is taken; the queue is never waited on
    /// here. A stop request met on the way is kept for the loop to act on
    /// after the batch is dispatched, and the drain says so — a stop is not
    /// the queue's end, and what stands behind it is the next drain's. A
    /// closed queue simply ends the drain — the loop sees the same
    /// condition on its next wait.
    fn drain(&mut self, batch: &mut Vec<Record>) -> Drained {
        while batch.len() < MAX_BATCH {
            let Ok(item) = self.rx.try_recv() else {
                return Drained::Exhausted;
            };
            match self.received(item) {
                Item::Record(record) => batch.push(record),
                Item::Session(item) => return Drained::Session(item),
                Item::Stop(stop) => return Drained::Stop(stop),
            }
        }
        Drained::Full
    }

    /// Everything still queued, dispatched in bounded batches until the queue is observed empty.
    ///
    /// The shutdown's drain, after admission has closed: what the queue
    /// holds is finite then, and all of it is written — past every surplus
    /// stop, which is kept and not mistaken for the queue's end. The loop's
    /// own passes drain through [`drain_bounded`](Self::drain_bounded).
    fn drain_all(&mut self) {
        loop {
            let mut batch = Vec::new();
            match self.drain(&mut batch) {
                Drained::Full => {
                    self.dispatch(&mut batch);
                }
                Drained::Session(item) => {
                    if !batch.is_empty() {
                        self.dispatch(&mut batch);
                    }
                    self.switch_to(item);
                }
                Drained::Stop(stop) => {
                    if !batch.is_empty() {
                        self.dispatch(&mut batch);
                    }
                    self.take_stop(stop);
                }
                Drained::Exhausted => {
                    if !batch.is_empty() {
                        self.dispatch(&mut batch);
                    }
                    return;
                }
            }
        }
    }

    /// Up to [`MAX_PASSES`] batches of what is queued, dispatched.
    ///
    /// The first thing every tick does and the body of
    /// [`settle`](Self::settle): a loop rather than anything nested — each
    /// batch is dispatched and the queue asked again — so a producer that
    /// keeps refilling the queue costs passes, never stack, and the timers
    /// get their turn between them; a stop read on the way ends the pass
    /// with the loop. Answers whether anything was dispatched.
    fn drain_bounded(&mut self) -> bool {
        let mut dispatched = false;
        for _ in 0..MAX_PASSES {
            let mut batch = Vec::new();
            let stopped = match self.drain(&mut batch) {
                Drained::Full => None,
                Drained::Stop(stop) => Some(stop),
                Drained::Session(item) => {
                    if !batch.is_empty() {
                        self.dispatch(&mut batch);
                        dispatched = true;
                    }
                    self.switch_to(item);
                    continue;
                }
                Drained::Exhausted => {
                    if !batch.is_empty() {
                        self.dispatch(&mut batch);
                        dispatched = true;
                    }
                    break;
                }
            };
            if !batch.is_empty() {
                self.dispatch(&mut batch);
                dispatched = true;
            }
            if let Some(stop) = stopped {
                self.take_stop(stop);
                break;
            }
        }
        dispatched
    }

    /// Pass one batch through the recorder's whole care.
    ///
    /// Every record is scrubbed and capped in place — the one place a
    /// payload is inspected — its envelope strings (`call_id`, `span`)
    /// scrubbed and capped the same way, and the record counted as
    /// written. When a record in the batch names a new session — a
    /// `run.start`, or any record whose envelope carries a session the
    /// recorder does not know — four things happen in order: the
    /// records before it in the batch are written, so a session's
    /// trailing records land in the old session's file; whatever is owed
    /// about that session — its cap refusals, a sink's failure on its last
    /// records, and the switch itself when one known session gives way to
    /// another — is reported and written while the sinks still key to it;
    /// the sinks are rekeyed; and the records from it on get the new
    /// session even when a producer stamped them before the switch was
    /// published. Then the rest goes to every active sink and is counted
    /// into the metrics store, a batch that ended a run is followed by one
    /// metrics snapshot — whatever the snapshot timer says — and a batch
    /// that ended a run or a turn flushes the sinks, so a reader never
    /// waits for the interval to see a turn's end. The recorder's own
    /// notices — a sink's failure, a drop report — are otherwise left
    /// pending for
    /// [`settle`](Self::settle), which delivers them once the queue behind
    /// the batch is written; a dispatch never drains itself, so no frame of
    /// the thread's stack waits on how long producers keep the queue full.
    fn dispatch(&mut self, batch: &mut [Record]) {
        debug_assert!(
            !self.dispatching,
            "a dispatch must not nest: the callers drain, the dispatch writes"
        );
        self.dispatching = true;
        let mut switches: Vec<(usize, Option<Uuid>, Uuid)> = Vec::new();
        for (index, record) in batch.iter_mut().enumerate() {
            scrub_record(&self.redactor, record);
            if let Some((from, new)) = self.track_session(record) {
                switches.push((index, from, new));
            }
        }
        let mut start = 0;
        for (index, from, new) in switches {
            self.write_runs(batch.get(start..index).unwrap_or(&[]));
            self.report_drops();
            self.note_switch(from, new);
            self.deliver_pending();
            self.rekey_sinks(new);
            if let Some(after) = batch.get_mut(index..) {
                for record in after {
                    record.session = Some(new);
                }
            }
            start = index;
        }
        self.write_runs(batch.get(start..).unwrap_or(&[]));
        let ended_something = batch
            .iter()
            .any(|record| matches!(record.kind, Kind::RunEnd | Kind::TurnEnd));
        if ended_something {
            self.flush_all();
        }
        self.dispatching = false;
    }

    /// Dispatch everything queued behind a batch, then deliver the notices.
    ///
    /// The drain is a loop, never a recursion: a dispatch leaves its
    /// notices pending and returns, this takes the next bounded batch, and
    /// only when the queue is observed empty are the pending notices
    /// written. A notice therefore follows every record already queued; a
    /// record queued during the delivery itself can still reach the file
    /// ahead of a notice with a smaller number, which is why the file is in
    /// `seq` order for the producers' records and a reader orders the
    /// recorder's own by `seq`.
    fn settle(&mut self) {
        self.drain_bounded();
        self.deliver_pending();
    }

    /// Write a segment's records to the sinks, a snapshot after each `run.end`.
    ///
    /// Split at every `run.end`: the records through it are written, and
    /// that run's snapshot is taken then — queued under the session the
    /// sinks are keyed to, before any later record of the segment — so a
    /// batch that ends one run and starts another gives the first run its
    /// own snapshot in its own session, delivered before the rekey, and a
    /// batch with one `run.end` makes one snapshot.
    fn write_runs(&mut self, records: &[Record]) {
        let mut start = 0;
        for (index, record) in records.iter().enumerate() {
            if record.kind == Kind::RunEnd {
                self.write_to_sinks(records.get(start..=index).unwrap_or(&[]));
                self.snapshot(record.session);
                start = index.saturating_add(1);
            }
        }
        self.write_to_sinks(records.get(start..).unwrap_or(&[]));
    }

    /// Learn the session a record names, for the sinks.
    ///
    /// A `run.start` names it in its `data.session` when the emitter wrote
    /// one, else in its envelope; every other record names it in its
    /// envelope alone — the session the producer published as it stamped,
    /// publish, stamp and send sharing one lock hold. The queue's order
    /// therefore makes a record's envelope the session its run belongs to,
    /// and a `run.start` the queue turned away still switches the sinks when
    /// the first record of its run arrives. A change is answered to
    /// `dispatch`, which rekeys the sinks only after the records before the
    /// switch in the batch are written — the order that keeps a session's
    /// trailing records out of the next session's file. Nothing here writes
    /// the handles' session: the producer published the id, and a recorder
    /// that is behind the queue could only roll it back to a session the
    /// producers have left. A record's envelope keeps the session its
    /// producer stamped, `null` included, except where a batch switches.
    fn track_session(&mut self, record: &Record) -> Option<(Option<Uuid>, Uuid)> {
        let named = if record.kind == Kind::RunStart {
            session_named(&record.data).or(record.session)
        } else {
            record.session
        };
        let learned = named?;
        if self.session == Some(learned) {
            return None;
        }
        let from = self.session.replace(learned);
        Some((from, learned))
    }

    /// Write a switch between two known sessions as the recorder's own notice.
    ///
    /// Queued beside the drop report and delivered before
    /// [`rekey_sinks`](Self::rekey_sinks), so it is the last line of the
    /// file being left, and a reader of either file can tie the two
    /// sessions together. A first adoption — `from` is `None` — is
    /// `run.start`'s to say, and writes nothing.
    fn note_switch(&mut self, from: Option<Uuid>, to: Uuid) {
        let Some(from) = from else {
            return;
        };
        let notice = self.shared.stamp(Parts {
            kind: Kind::SessionSwitch,
            turn: None,
            call_id: None,
            span: None,
            data: json!({ "from": from, "to": to }),
        });
        self.distribute(std::slice::from_ref(&notice));
    }

    /// Hand one batch to every active sink, in order.
    ///
    /// A sink that takes the whole batch gets the original slice: the file
    /// sink takes everything, and a clone of every record's payload for
    /// its sake would be the recorder's largest cost. A sink that takes
    /// only part of a batch gets that part, cloned — the only case that
    /// needs a copy — and a sink that takes none of it is skipped. A
    /// sink's error is counted and reported through [`sink_failed`]; the
    /// batch is not retried, the records the sink did not commit are booked
    /// undelivered, and no other sink is affected.
    ///
    /// A sink that owes a rekey to a session writes a record only when its
    /// destination already answers the record's own session — the file it
    /// holds, or a staging file owned by that session — judged as a held
    /// record is at delivery ([`held_verdict`]): a record naming the session
    /// it owes is held in its list for the retry, bounded as any pending
    /// list is, and one naming a session the sink neither holds nor owes is
    /// booked undelivered there and then. Nothing is written into a file the
    /// record does not belong to — a staging file of no session, or the
    /// session before's live file — since a later rekey would carry it into
    /// another session's file or leave it in a stranger's. A sink owing
    /// nothing is not judged: the recorder keyed it to the records' session
    /// before this, and every record belongs where it writes. A history is
    /// judged once more against the sink's own standing ([`Baseline`]):
    /// while its file holds no history a delta could build on, a delta is
    /// booked undelivered and counted offered, so the word
    /// [`confirm_histories`](Self::confirm_histories) gives leaves the next
    /// history whole; a whole history the sink writes or holds stands the
    /// baseline up, and one whose write fails loses it again.
    ///
    /// The by-kind totals count each record some active sink wrote: a
    /// whole batch on `Ok`, the batch less the positions a
    /// [`SinkError::Full`] names, the head a [`SinkError::Partial`] says it
    /// took before failing, nothing on any other answer — so a capped
    /// session's figures still equal its file's own counts — and the
    /// metrics store counts the same records, after the scrubbing, so
    /// their labels are the scrubber's.
    fn write_to_sinks(&mut self, records: &[Record]) {
        for _ in records {
            self.shared.count_written();
        }
        let mut said: Vec<Record> = Vec::new();
        let mut written = vec![false; records.len()];
        let mut offered = vec![0_usize; records.len()];
        let mut writers = vec![0_usize; records.len()];
        for state in &mut self.sinks {
            if !state.active {
                continue;
            }
            if state.staging_owed || holds_an_unwritten_tail(state) {
                withhold(
                    &self.shared,
                    state,
                    records.iter().enumerate(),
                    &mut offered,
                );
                continue;
            }
            let accepts = hold_for_the_rekey(&self.shared, state, records, &mut offered);
            let accepted = accepts.iter().filter(|takes| **takes).count();
            if accepted == 0 {
                continue;
            }
            let result = if let Some(policy) = state.sink.export() {
                let taken: Vec<Record> = records
                    .iter()
                    .zip(&accepts)
                    .filter(|(_, takes)| **takes)
                    .map(|(record, _)| strip_for(policy, record))
                    .collect();
                state.sink.write_batch(&taken)
            } else if accepted == records.len() {
                state.sink.write_batch(records)
            } else {
                let taken: Vec<Record> = records
                    .iter()
                    .zip(&accepts)
                    .filter(|(_, takes)| **takes)
                    .map(|(record, _)| record.clone())
                    .collect();
                state.sink.write_batch(&taken)
            };
            for (at, takes) in accepts.iter().enumerate() {
                if *takes && let Some(count) = offered.get_mut(at) {
                    *count = count.saturating_add(1);
                }
            }
            let wrote = wrote_by(
                &mut FailureContext {
                    shared: &self.shared,
                    reporter: self.reporter.as_ref(),
                    redactor: &self.redactor,
                    closed: self.closed,
                    metrics: &mut self.metrics,
                },
                &mut said,
                state,
                records,
                accepts,
                result,
            );
            for (at, (slot, took)) in written.iter_mut().zip(&wrote).enumerate() {
                if *took {
                    *slot = true;
                    if let Some(count) = writers.get_mut(at) {
                        *count = count.saturating_add(1);
                    }
                }
            }
        }
        self.confirm_histories(records, &writers, &offered);
        let written: Vec<&Record> = records
            .iter()
            .zip(&written)
            .filter(|(_, wrote)| **wrote)
            .map(|(record, _)| record)
            .collect();
        count_delivered(
            &self.shared,
            &mut self.counted_notices,
            &mut self.metrics,
            written,
        );
        self.distribute(&said);
    }

    /// Tell every active sink the session its following records belong to.
    ///
    /// Called from `dispatch` when a record names a session other than the
    /// one the recorder knows — a `run.start`, or any record's envelope —
    /// after the session being left has had its
    /// drops reported and its notices written — the file sink moves its file
    /// on this call, so anything said about the old session must reach the
    /// old session's file first. A sink that cannot rekey is counted and
    /// reported like any other failure and keeps the rekey owed for
    /// [`Runner::retry_rekeys`]; the run goes on, and the records naming the
    /// session it owes are held for the sink until the retry succeeds,
    /// written nowhere meanwhile, since where the sink still writes is
    /// another session's file or no session's. A success clears
    /// any rekey the sink still owed from an earlier session: the sink is
    /// keyed to the session the recorder is writing under now, and a
    /// stale debt replayed later would move it back. A success clears any
    /// return to staging the sink owed too; a failure keeps that hold, since
    /// the sink still writes where it did — into the abandoned session's
    /// file, never the one just named — and its records stay held until a
    /// rekey succeeds.
    ///
    /// The held records are delivered once the rekeys are made, before the
    /// records behind the switch are written: a sink that takes a session
    /// writes what it held for it first, in sequence order, and a record it
    /// held for a session it has now left is booked undelivered there, never
    /// written into the one it took.
    fn rekey_sinks(&mut self, session: Uuid) {
        let mut said: Vec<Record> = Vec::new();
        for state in &mut self.sinks {
            if !state.active {
                continue;
            }
            match state.sink.rekey(Some(session)) {
                Ok(()) => rekey_landed(state, Some(session)),
                Err(error) => {
                    sink_failed(
                        &mut FailureContext {
                            shared: &self.shared,
                            reporter: self.reporter.as_ref(),
                            redactor: &self.redactor,
                            closed: self.closed,
                            metrics: &mut self.metrics,
                        },
                        &mut said,
                        state,
                        &error,
                    );
                    let said_text = state
                        .last_error
                        .as_deref()
                        .map_or_else(String::new, |text| self.redactor.scrub_text(text));
                    note_rekey_owed(self.reporter.as_ref(), state, session, &said_text);
                }
            }
        }
        self.settle_keyed(Some(session));
        for record in &mut said {
            record.session = self.keyed;
        }
        self.distribute(&said);
        self.deliver_pending();
    }

    /// Key the recorder's own records to `session` once every active sink is keyed there.
    ///
    /// Decided from the sinks' state, not from this call's luck: a sink a
    /// failed rekey took out of the run owes nothing and is keyed nowhere,
    /// so the rest having switched is the whole set switching — and a debt
    /// cleared because its sink left is a switch too. Until then the
    /// notices keep the session the sinks are keyed to, so they land in that
    /// session's file. `rekey_sinks` names the session it just asked the
    /// sinks for; `retry_rekeys` names the recorder's current reading,
    /// which is safe because every debt still owed is to that session, or
    /// belongs to a sink already gone — never a reading a dispatch's scan
    /// moved past the switch at hand while a sink still owed it.
    fn settle_keyed(&mut self, session: Option<Uuid>) {
        if let Some(session) = session
            && self
                .sinks
                .iter()
                .all(|state| !state.active || state.needs_rekey.is_none())
        {
            self.keyed = Some(session);
        }
    }

    /// Note, for the observer, what became of the batch's histories.
    ///
    /// A history no sink wrote, or not every sink offered it, leaves its
    /// prefix on record nowhere for some reader: the observer writes the
    /// next whole. One every offered sink wrote, each under the history's
    /// own session — the recorder's reading of the keys is no substitute:
    /// a sink that failed a switch writes under the key it still holds —
    /// confirms the baseline for a delta.
    fn confirm_histories(&self, records: &[Record], writers: &[usize], offered: &[usize]) {
        for ((record, &writers), &offered) in records.iter().zip(writers).zip(offered) {
            if record.kind != Kind::TurnHistory {
                continue;
            }
            let keyed_as_the_history = self.sinks.iter().all(|state| {
                !state.active || (state.keyed == record.session && state.needs_rekey.is_none())
            });
            if offered == 0 || writers < offered {
                self.shared.note_history_lost();
            } else if keyed_as_the_history {
                self.shared.note_history_delivered(record.seq);
            }
        }
    }

    /// The exit's last try at the rekeys still owed, each ask within what is left of the budget, the close's reserve kept out of it.
    ///
    /// Every active sink owing something is asked for what
    /// [`retry_rekeys`](Self::retry_rekeys) would ask first — its return to
    /// staging, else the session it owes — and, when that was the return and
    /// a session's rekey stands over it, for that session too: the two asks
    /// the tick makes one a tick, and no tick runs after the exit. Each ask
    /// is made only while the budget stands and under what is left of it
    /// ([`Sink::rekey_within`]), the attempt being the exit's courtesy: a
    /// disk that will not answer is not to hold the close and the healthy
    /// sinks' finishes past the bound, so a sink that cannot make its switch
    /// in time is left owing what it owed, and its held records are booked
    /// after as they would have been without the attempt. A failed ask ends
    /// the sink's tries, since its second debt stands over its first.
    /// Whatever the sinks still hold is delivered once the asks are over,
    /// as the tick's retry delivers it. The exit without a stop is the same
    /// exit: the budget is then the finish's own. Nothing happens when no
    /// sink owes anything — no report, no delivery — as the tick's retry
    /// stands down.
    fn last_attempt(&mut self, deadline: Instant) {
        let owed = |state: &SinkState| state.needs_rekey.is_some() || state.staging_owed;
        if self.sinks.iter().all(|state| !owed(state)) {
            return;
        }
        self.report_drops();
        self.deliver_pending();
        let mut said: Vec<Record> = Vec::new();
        for state in &mut self.sinks {
            if !state.active {
                state.needs_rekey = None;
                state.staging_owed = false;
                continue;
            }
            for _ in 0..2 {
                let request = match (state.staging_owed, state.needs_rekey) {
                    (true, _) => None,
                    (false, Some(session)) => Some(session),
                    (false, None) => break,
                };
                let left = deadline.saturating_duration_since(Instant::now());
                if left.is_zero() {
                    break;
                }
                match state.sink.rekey_within(request, left) {
                    Ok(()) => rekey_landed(state, request),
                    Err(error) => {
                        sink_failed(
                            &mut FailureContext {
                                shared: &self.shared,
                                reporter: self.reporter.as_ref(),
                                redactor: &self.redactor,
                                closed: self.closed,
                                metrics: &mut self.metrics,
                            },
                            &mut said,
                            state,
                            &error,
                        );
                        break;
                    }
                }
            }
        }
        self.settle_keyed(self.session);
        self.distribute(&said);
        self.deliver_pending();
    }

    /// Ask again for the rekey, or the return to staging, a sink could not make, at most once a tick.
    ///
    /// A sink that failed to key to its session keeps the records naming it
    /// in its list until this succeeds, and the success delivers them into
    /// the session's file; a switch to another session first books them
    /// undelivered, never into that session's file. One that failed to
    /// return to staging for no session is asked for that first, and a debt
    /// to a session stands over it — asked next, once the return has
    /// succeeded. Tried once a tick at most, so a disk
    /// that stays broken costs one attempt a tick and not one a batch; each
    /// failed attempt is counted like the first and said as any failure is.
    /// A sink disabled since owes nothing.
    /// Whatever the sinks refused while they could not rekey is reported
    /// and written first, under the session they are still keyed to: a
    /// retry that succeeds resets a sink's cap, and a reading taken after
    /// it would never see those refusals. A stop standing — the pass on
    /// which the stop was taken runs the tick before the exit does — the
    /// ask is made within what is left of the stop's budget short of the
    /// close's reserve ([`CLOSE_RESERVE`]) and not at all once nothing is
    /// ([`Sink::rekey_within`]): the close must not wait out a disk, and
    /// the exit's own last attempt follows with what is left.
    fn retry_rekeys(&mut self, now: u64) {
        let owed = |state: &SinkState| state.needs_rekey.is_some() || state.staging_owed;
        if now < self.next_rekey_try || self.sinks.iter().all(|state| !owed(state)) {
            return;
        }
        self.next_rekey_try = now.saturating_add(TICK_NANOS);
        self.report_drops();
        self.deliver_pending();
        let mut said: Vec<Record> = Vec::new();
        for state in &mut self.sinks {
            if !state.active {
                state.needs_rekey = None;
                state.staging_owed = false;
                continue;
            }
            let request = if state.staging_owed {
                None
            } else if let Some(session) = state.needs_rekey {
                Some(session)
            } else {
                continue;
            };
            let answered = match self.stop.as_ref() {
                None => Some(state.sink.rekey(request)),
                Some(stop) => {
                    let by = stop
                        .deadline
                        .checked_sub(CLOSE_RESERVE)
                        .unwrap_or_else(Instant::now);
                    let left = by.saturating_duration_since(Instant::now());
                    (!left.is_zero()).then(|| state.sink.rekey_within(request, left))
                }
            };
            let Some(result) = answered else {
                continue;
            };
            match result {
                Ok(()) => rekey_landed(state, request),
                Err(error) => sink_failed(
                    &mut FailureContext {
                        shared: &self.shared,
                        reporter: self.reporter.as_ref(),
                        redactor: &self.redactor,
                        closed: self.closed,
                        metrics: &mut self.metrics,
                    },
                    &mut said,
                    state,
                    &error,
                ),
            }
        }
        self.settle_keyed(self.session);
        self.distribute(&said);
        self.deliver_pending();
    }

    /// Act on the session the host set, once the records before it are written.
    ///
    /// What [`Item::Session`] asks. Whatever the sinks still hold for the
    /// session being left — its snapshot, a switch's own notice — is
    /// delivered first, while they still key to it: a reset that moved them
    /// first would book a healthy sink's snapshot undelivered. A session
    /// named is then taken as a `run.start` takes one: the switch said
    /// between two known sessions, the sinks rekeyed, the recorder's own
    /// session moved; no session is [`stage_afresh`](Self::stage_afresh).
    fn switch_to(&mut self, item: SessionItem) {
        let SessionItem(session) = item;
        self.report_drops();
        self.deliver_pending();
        let Some(session) = session else {
            self.stage_afresh();
            return;
        };
        if self.session == Some(session) {
            return;
        }
        let from = self.session.replace(session);
        self.note_switch(from, session);
        self.deliver_pending();
        self.rekey_sinks(session);
    }

    /// Return every sink to staging for no session in particular.
    ///
    /// What [`switch_to`](Self::switch_to) asks for no session: the session
    /// a host adopted ahead of a run did not commit, and the records after
    /// it are stamped with none. A sink finishes its current file where it
    /// is — a session's own, whole on disk — and takes a fresh staging file,
    /// so those records land there and are adopted into the session that
    /// names one, never in the file of the session that was not resumed. A
    /// sink that cannot return owes it to [`retry_rekeys`](Self::retry_rekeys),
    /// and the records it takes meanwhile are held for it, not written into
    /// the file it still holds; a debt to a session is dropped, since no run
    /// will name it. The recorder's own session is none from here, and its
    /// notices are stamped to match.
    fn stage_afresh(&mut self) {
        let mut said: Vec<Record> = Vec::new();
        for state in &mut self.sinks {
            if !state.active {
                continue;
            }
            state.needs_rekey = None;
            match state.sink.rekey(None) {
                Ok(()) => rekey_landed(state, None),
                Err(error) => {
                    state.staging_owed = true;
                    sink_failed(
                        &mut FailureContext {
                            shared: &self.shared,
                            reporter: self.reporter.as_ref(),
                            redactor: &self.redactor,
                            closed: self.closed,
                            metrics: &mut self.metrics,
                        },
                        &mut said,
                        state,
                        &error,
                    );
                }
            }
        }
        self.session = None;
        self.keyed = None;
        self.distribute(&said);
    }

    /// Hand every active sink the records it holds, as far as its destination allows.
    ///
    /// Run after every dispatch, before a rekey and on the timers, in a
    /// write of its own: the notices a batch produced are written after
    /// that batch and everything queued behind it, and the records a sink
    /// held for a destination it could not write are replayed the same way.
    /// A sink owing its return to staging is skipped: its file is the one the
    /// rollback left, and nothing it holds may be written there. Every other
    /// sink's list is split against the destination it writes to now
    /// ([`held_verdict`]): a record the sink can no longer deliver anywhere
    /// is counted undelivered and leaves the list; one waiting for a rekey
    /// the sink owes stays; the rest is offered in one batch, and from the
    /// first producer record that waits every later producer record waits
    /// with it, so no newer record is written into a file ahead of an older
    /// one — the recorder's own notices pass it, as a batch lets them pass a
    /// tail. A write that fails hands the unwritten records back to the sink
    /// ahead of what waited, to be tried again with the next batch, and is
    /// not counted: the sink's failure was counted and reported when it
    /// failed the batch that produced the notice, and a retry is not a new
    /// failure. A sink that answers `Disabled` is taken out of the run and
    /// drops what it was waiting for. A refused delivery is counted and said
    /// when its text is new to the sink — a snapshot's or a drop report's
    /// list is born of no failure, so this is the only place its refusal
    /// would ever be counted — and not when the sink already failed with
    /// that text: then the batch that produced the notice was the failure,
    /// and every delivery of it is a retry. A list the split leaves nothing
    /// to offer is not offered at all: a sink's `write_batch` never sees an
    /// empty slice.
    ///
    /// A batch a sink took is counted in the by-kind totals, once whatever
    /// the number of sinks and once across deliveries — a sink that refused
    /// the batch and takes it on a later delivery does not count it again,
    /// each record being known by its sequence number: a `session.switch`,
    /// which reaches the sinks only this way, is in `by_kind` beside the
    /// records the dispatch wrote, once.
    ///
    /// A `Full` is a completed delivery with refusals, as a dispatch takes
    /// it: the records the sink wrote are counted, the ones its cap refused
    /// are booked under the session cap and said, and the whole slice leaves
    /// the list — a retried slice would write the committed records a second
    /// time. A `Partial` keeps only its unwritten tail for the retry.
    ///
    /// A notice carries the session of the file it lands in, so it is
    /// stamped again as it is delivered: the sinks may have been rekeyed
    /// between the notice's making and this write, and the key it was
    /// queued under may be the session just left. A drop report is the one
    /// kind that keeps the id it was made under: its figures are about that
    /// session, and a reader of whichever file it lands in must see so.
    fn deliver_pending(&mut self) {
        self.forget_settled_notices();
        if self.sinks.iter().all(|state| state.pending.is_empty()) {
            return;
        }
        let mut said: Vec<Record> = Vec::new();
        {
            let mut delivery = DeliveryContext {
                shared: &self.shared,
                counted: &mut self.counted_notices,
                metrics: &mut self.metrics,
                redactor: &self.redactor,
                reporter: self.reporter.as_ref(),
                closed: self.closed,
            };
            for state in &mut self.sinks {
                if !state.active || state.pending.is_empty() || state.staging_owed {
                    continue;
                }
                delivery.deliver(state, &mut said);
            }
        }
        self.forget_settled_notices();
        self.distribute(&said);
    }

    /// Forget every notice no sink holds pending.
    ///
    /// Run before and after a delivery: a notice no sink can retry any more
    /// needs no deduplication, so its number leaves the set — a long run of
    /// healthy snapshots leaves it as small as it began — while one still
    /// pending somewhere, a sink's retry owed, stays, so that retry is not
    /// counted twice.
    fn forget_settled_notices(&mut self) {
        self.counted_notices.retain(|seq| {
            self.sinks
                .iter()
                .any(|state| state.pending.iter().any(|record| record.seq == *seq))
        });
    }

    /// Queue the recorder's own records on every active sink, scrubbed and capped like any other.
    ///
    /// Each sink keeps at most the newest [`MAX_PENDING_NOTICES`] of them:
    /// a sink that fails every write would otherwise accumulate the whole
    /// run's reports about itself. Delivery is `deliver_pending`'s; this
    /// only appends. The scrub runs here because the recorder's records
    /// never pass through `dispatch`: an error text carrying a URL with a
    /// key in it is content like any other, and `Record.data`'s promise
    /// holds for these too. Every one of them is stamped here with the
    /// session the sinks are keyed to, not the one the handles publish:
    /// a notice is written into the file the sink is on, and must carry
    /// that file's session — the handles may already publish the next one.
    ///
    /// Each notice is counted into the metrics store first, so the store
    /// reads it at the moment it is made: a drop report feeds
    /// `dch.telemetry.dropped`, a sink's failure `dch.telemetry.sink_errors`,
    /// and every notice `dch.telemetry.records` by kind. The close is the
    /// one exception, counted by [`close`](Self::close) before it reads the
    /// store and handed to [`queue_notices`](Self::queue_notices).
    fn distribute(&mut self, notices: &[Record]) {
        for notice in notices {
            self.metrics.count(notice);
        }
        self.queue_notices(notices);
    }

    /// Put notices on every active sink's pending list, counted already.
    ///
    /// A sink that refuses a notice as the telemetry's report of its own
    /// loss never has it queued: sent back to a destination that is
    /// refusing batches, the report would be a batch lost in its turn, its
    /// loss the next report, for as long as the destination refuses and
    /// the user sends nothing. Nor does a sink that takes no record of the
    /// notice's kind, exactly as for a producer's record. Every other
    /// notice is cloned per sink, scrubbed as any record is, and
    /// stamped with the session the sinks are keyed to rather than the one
    /// the handles publish — a snapshot excepted, which keeps the session it
    /// was made for, since each sink judges it against its own key or the
    /// rekey it owes; the lists are bounded by [`bound_the_list`], so a sink
    /// that never drains loses its oldest records rather than growing
    /// without end, each lost one booked as undelivered in the drop total
    /// and a lost history remembered.
    /// The metrics store saw each notice before this call, in `distribute`,
    /// so what a sink drops here is still counted.
    fn queue_notices(&mut self, notices: &[Record]) {
        for state in &mut self.sinks {
            if !state.active {
                continue;
            }
            for notice in notices {
                if !state.sink.takes(notice) {
                    continue;
                }
                let mut notice = notice.clone();
                scrub_record(&self.redactor, &mut notice);
                if notice.kind != Kind::MetricsSnapshot {
                    notice.session = self.keyed;
                }
                state.pending.push(notice);
            }
            bound_the_list(&self.shared, state);
        }
    }

    /// Check the timers once per pass of the loop, after draining the queue.
    ///
    /// A rekey a sink owes is retried first, then on the flush interval
    /// the drops since the last report are reported and every sink is
    /// flushed; on the snapshot interval, when one is configured at all, a
    /// `metrics.snapshot` is emitted and the sinks are flushed again
    /// behind it, so the record is on the disk with the tick that made it.
    /// A timer's last-fired mark moves to now when it fires, so a long
    /// dispatch delays the next firing by its own length rather than
    /// catching up in a burst. The drain comes first so that a record the
    /// recorder stamps here has no queued record behind it with a smaller
    /// number. A session item the queue refused is applied here too, once the
    /// drain has left nothing counted in the queue: a drain that stopped at
    /// its pass limit leaves the word owed for the next tick, behind the words
    /// still queued.
    fn on_tick(&mut self, last_flush: &mut u64, last_snapshot: &mut u64) {
        self.drain_bounded();
        self.apply_owed_word();
        let now = self.shared.mono();
        self.retry_rekeys(now);
        if now.saturating_sub(*last_flush) >= self.flush_every {
            self.report_drops();
            self.deliver_pending();
            self.flush_all();
            *last_flush = now;
        }
        if self.snapshot_every > 0 && now.saturating_sub(*last_snapshot) >= self.snapshot_every {
            self.snapshot(self.session);
            self.deliver_pending();
            self.flush_all();
            *last_snapshot = now;
        }
    }

    /// Apply the session word the queue refused, once nothing counted stands in the queue.
    ///
    /// The end of every tick's drain and of the exit's first drain. The word
    /// is taken under the sending lock and only when the queue holds nothing
    /// counted, so it is never applied ahead of an older word a bounded drain
    /// left behind nor on an empty queue observed a moment ago; it is acted
    /// on once the lock is released, since a sink's rekey must never hold a
    /// producer. Nothing is taken while the recorder holds an item in hand.
    fn apply_owed_word(&mut self) {
        if let Some(item) = self.shared.take_owed() {
            self.switch_to(item);
        }
    }

    /// Take one more look at the queue before the session's close is stamped.
    ///
    /// The exit does sink work between its last drain and the close, and a
    /// session word a host sends in that window would otherwise be read
    /// after the sinks finished and dropped — the close filed under the
    /// session before it. So the normal close looks first: everything queued
    /// is read under the sending lock and acted on once the lock is released,
    /// in the queue's order — the records dispatched, a session word applied,
    /// a stop kept for the answer — and the owed word is taken with them when
    /// nothing counted stands in the queue. Admission is closed by then: a
    /// record can be there only as the one a producer had already begun to
    /// send, and it is dispatched like any other. The forced close takes no
    /// look: it is immediate by design, ahead of every record not yet
    /// dispatched.
    fn last_look(&mut self) {
        let mut taken = Vec::new();
        {
            let _sending = self.shared.hold_sending();
            while let Ok(item) = self.rx.try_recv() {
                taken.push(self.received(item));
            }
            if let Some(item) = self.shared.take_owed_locked() {
                taken.push(Item::Session(item));
            }
        }
        let mut batch = Vec::new();
        for item in taken {
            match item {
                Item::Record(record) => batch.push(record),
                Item::Session(item) => {
                    self.dispatch_batch(&mut batch);
                    self.switch_to(item);
                }
                Item::Stop(stop) => {
                    self.dispatch_batch(&mut batch);
                    self.surplus_stops.push(stop);
                }
            }
        }
        self.dispatch_batch(&mut batch);
    }

    /// Dispatch the batch in hand and empty it, when it holds anything.
    ///
    /// The last look's step between two control items: the records that
    /// stood before the item in the queue are written before it is acted on.
    fn dispatch_batch(&mut self, batch: &mut Vec<Record>) {
        if !batch.is_empty() {
            self.dispatch(batch);
            batch.clear();
        }
    }

    /// Report what was dropped since the last report, as one `telemetry.dropped` record.
    ///
    /// Queue-full drops come from the handles' own counter for them, cap
    /// refusals from each sink's, a sink's from the reason table; each is
    /// a difference against the last report, so a quiet recorder writes
    /// nothing and no figure is read off two counters a sink's thread may
    /// move between. The record is one of the recorder's
    /// own and travels through the pending notices; no sink refuses a
    /// `telemetry` kind, so it is never itself dropped. Like every record
    /// the recorder makes, it is stamped in `distribute` with the session
    /// the sinks are keyed to rather than the one the handles publish: a
    /// report about the session being left is written into that session's
    /// file, under its id, before the rekey moves the sinks on — and one
    /// its sink refused then keeps that id wherever it lands.
    fn report_drops(&mut self) {
        let drops = self.shared.drops_since(&mut self.reported_drops);
        let queue_full = self
            .shared
            .queue_dropped()
            .saturating_sub(self.reported_queue_dropped);
        let mut session_cap = 0_u64;
        for state in &mut self.sinks {
            let refused = state.sink.refused();
            session_cap =
                session_cap.saturating_add(refused.saturating_sub(state.reported_refused));
            state.reported_refused = refused;
        }
        if queue_full == 0 && session_cap == 0 && drops.is_empty() {
            return;
        }
        self.reported_queue_dropped = self.reported_queue_dropped.saturating_add(queue_full);
        let drops: Vec<Value> = drops
            .iter()
            .map(|(reason, count)| json!({ "reason": reason, "count": count }))
            .collect();
        let data = json!({
            "queue_full": queue_full,
            "session_cap": session_cap,
            "drops": drops,
        });
        let notice = self.shared.stamp(Parts {
            kind: Kind::TelemetryDropped,

            turn: None,
            call_id: None,
            span: None,
            data,
        });
        self.distribute(std::slice::from_ref(&notice));
    }

    /// Emit a `metrics.snapshot` with the store's reading.
    ///
    /// Three blocks: `dch`, the store's series after each active sink's
    /// lifetime bytes are set; `loopctl`, the rollup of the observer and
    /// the registry the caller hooked in, or `null` when none; and
    /// `telemetry`, the records written, the drops so far, the sink errors
    /// and the bytes each active sink has written, as an array of `{sink,
    /// bytes}` so two sinks of a kind stay apart. The record is counted
    /// into the store only as it is distributed, after this reading, so no
    /// snapshot counts itself. Like every record the recorder makes, it is
    /// stamped under the sending lock and queued on the sinks' pending
    /// lists.
    ///
    /// `session` is the one the snapshot describes: the run a `run.end`
    /// just closed, or on the timer the session the recorder is writing
    /// under. Each sink judges it against its own key and its owed rekey at
    /// the delivery ([`Self::deliver_pending`]), never against the
    /// recorder's aggregate reading, so a sink that moved on gets the
    /// snapshot of the session it holds, and one that still owes the rekey
    /// holds it until the rekey lands.
    fn snapshot(&mut self, session: Option<Uuid>) {
        let bytes = self.set_bytes();
        let loopctl = (self.hooks.agent.is_some() || self.hooks.registry.is_some()).then(|| {
            json!({
                "agent": self.hooks.agent.as_ref().map(|agent| json!(agent.snapshot())),
                "registry": self
                    .hooks
                    .registry
                    .as_deref()
                    .map(|registry| json!(registry.snapshot())),
            })
        });
        let data = json!({
            "dch": self.metrics.snapshot(),
            "loopctl": loopctl,
            "telemetry": {
                "records": self.shared.written(),
                "dropped": self.shared.dropped(),
                "sink_errors": self.shared.sink_errors(),
                "bytes": bytes,
            }
        });
        let mut notice = self.shared.stamp(Parts {
            kind: Kind::MetricsSnapshot,
            turn: None,
            call_id: None,
            span: None,
            data,
        });
        notice.session = session;
        self.distribute(std::slice::from_ref(&notice));
    }

    /// Set each active sink's lifetime bytes in the store, and spell them as a snapshot's array.
    ///
    /// The array is the `{sink, bytes}` one a snapshot carries. Read from the
    /// sinks, not counted by the recorder: a sink alone knows
    /// what it wrote, and a sink taken out of the run is not asked. The
    /// store's figure is set rather than grown, so the next snapshot reads
    /// the lifetime total as it stood. The close sets the store the same
    /// way and carries the figure as the `dch.telemetry.bytes` series of its
    /// `metrics` block, taking no array.
    fn set_bytes(&mut self) -> Vec<Value> {
        let bytes: Vec<(&'static str, u64)> = self
            .sinks
            .iter()
            .filter(|state| state.active)
            .map(|state| (state.sink.name(), state.sink.bytes_written()))
            .collect();
        let spelled = bytes
            .iter()
            .map(|(sink, bytes)| json!({ "sink": sink, "bytes": bytes }))
            .collect();
        for (sink, total) in bytes_per_name(&bytes) {
            self.metrics.set_bytes(sink, total);
        }
        spelled
    }

    /// Flush every active sink.
    ///
    /// Called on the flush interval, after a run or a turn ends, and once
    /// more before the sinks are finished at shutdown. A sink that cannot
    /// flush is counted and reported; the others are flushed regardless.
    fn flush_all(&mut self) {
        let mut said: Vec<Record> = Vec::new();
        for state in &mut self.sinks {
            if state.active
                && let Err(error) = state.sink.flush()
            {
                sink_failed(
                    &mut FailureContext {
                        shared: &self.shared,
                        reporter: self.reporter.as_ref(),
                        redactor: &self.redactor,
                        closed: self.closed,
                        metrics: &mut self.metrics,
                    },
                    &mut said,
                    state,
                    &error,
                );
            }
        }
        self.distribute(&said);
    }

    /// Finish every active sink before `deadline`: the last call each one gets.
    ///
    /// A sink's `finish_within` makes what it wrote durable, waiting at
    /// most the time left before the deadline — the whole stop's, spent
    /// down by the queue's wait, the drain, the last attempt at an owed
    /// rekey, the flushes before it, and by every sink finished before it —
    /// for a destination that still
    /// holds records; it runs once, at the end of the thread, after the
    /// final flush. An error here
    /// is counted and never written as a notice — no batch is left for it
    /// to travel with, and no sink to take it — so an I/O failure at finish
    /// is reported nowhere; a sink that `finish` takes out of the run is
    /// said once through the reporter, as it is anywhere else. A sink
    /// disabled earlier is left alone.
    fn finish_all(&mut self, deadline: Instant) {
        let mut said: Vec<Record> = Vec::new();
        for state in &mut self.sinks {
            let left = deadline.saturating_duration_since(Instant::now());
            if state.active
                && let Err(error) = state.sink.finish_within(left)
            {
                sink_failed(
                    &mut FailureContext {
                        shared: &self.shared,
                        reporter: self.reporter.as_ref(),
                        redactor: &self.redactor,
                        closed: self.closed,
                        metrics: &mut self.metrics,
                    },
                    &mut said,
                    state,
                    &error,
                );
            }
        }
    }
}

/// The session id a `run.start`'s payload names, when it names one.
///
/// The recorder's reading of the same field the producer published
/// from; the two agree because they parse the same text the same way.
fn session_named(data: &Value) -> Option<Uuid> {
    data.get("session")
        .and_then(Value::as_str)
        .and_then(|text| Uuid::parse_str(text).ok())
}

/// Scrub and cap one record in place: its payload and its envelope strings.
///
/// The one pass every record goes through before a sink sees it — on
/// `dispatch`'s path for the producers' records and on `distribute`'s for
/// the recorder's own.
fn scrub_record(redactor: &Redactor, record: &mut Record) {
    redactor.scrub_and_cap(&mut record.data);
    if let Some(call_id) = &mut record.call_id {
        *call_id = redactor.scrub_identifier(call_id);
    }
    if let Some(span) = &mut record.span {
        *span = redactor.scrub_text(span);
    }
}

/// Apply a rekey's success to the sink's state, as every ask does.
///
/// The switch the recorder asked for is the sink's from here: its key moves
/// to the session named, or to none for a return to staging; the return it
/// may have owed is cleared either way, since a sink that took a session no
/// longer stages for the one the rollback left; and a debt to a session is
/// cleared by that session's rekey alone — a return to staging lands with
/// the debt standing, asked next. The sink's cap starts its count over with
/// the file, so the refusals are read as taken.
fn rekey_landed(state: &mut SinkState, request: Option<Uuid>) {
    if request.is_some() {
        state.needs_rekey = None;
    }
    state.staging_owed = false;
    state.keyed = request;
    state.reported_refused = state.sink.refused();
}

/// Keep a failed rekey owed by the sink, and say it to the operator once.
///
/// Called from the first attempt only, so the operator hears of a sink that
/// cannot file its records under the session once — telemetry misfiled for
/// the run, told as the binary tells of a sink that cannot open — while
/// the retries [`Runner::retry_rekeys`] makes say nothing more. `error` is
/// the failure's text as the operator may read it, already scrubbed. A
/// sink the failure disabled owes nothing.
fn note_rekey_owed(
    reporter: Option<&SinkReporter>,
    state: &mut SinkState,
    session: Uuid,
    error: &str,
) {
    if !state.active {
        return;
    }
    if let Some(report) = reporter {
        report(&format!(
            "dch: the {} sink could not file its records under the session and keeps retrying: {error}",
            state.sink.name()
        ));
    }
    state.needs_rekey = Some(session);
}

/// Say a sink's cap refusal once, and count nothing.
///
/// A session past its byte cap is a session that ran long, not a sink
/// that broke: the batch was written, the refusals are the drop report's
/// `session_cap` figure, and the shutdown report must not read as a
/// failing sink. One `telemetry.sink` record with the event `capped` says
/// it, the first time; the cap's text stands in for the failure's in the
/// sink's remembered error, so the same text is not said again while the
/// cap holds. After the session's close (`closed`) nothing is queued — the
/// close is the last record, whatever a sink's wording after it — and the
/// text still stands in, so the cap is not said again either.
fn sink_capped(
    shared: &Shared,
    notices: &mut Vec<Record>,
    state: &mut SinkState,
    error: &str,
    closed: bool,
) {
    let text = error.to_string();
    if state.last_error.as_deref() == Some(text.as_str()) {
        return;
    }
    let name = state.sink.name();
    state.last_error = Some(text.clone());
    if closed {
        return;
    }
    let data = json!({ "sink": name, "event": "capped", "error": text });
    notices.push(shared.stamp(Parts {
        kind: Kind::TelemetrySink,
        turn: None,
        call_id: None,
        span: None,
        data,
    }));
}

/// What every sink-failure path hands [`sink_failed`].
///
/// The recorder's shared figures, its ear and scrubber, whether the close
/// is written, and the metrics store the failure counts into — one struct
/// so the paths stay within the argument bound.
struct FailureContext<'a> {
    shared: &'a Shared,
    reporter: Option<&'a SinkReporter>,
    redactor: &'a Redactor,
    closed: bool,
    metrics: &'a mut MetricsStore,
}

/// Count one sink failure and say so, once per distinct error text.
///
/// Every error is counted on the shared state for the shutdown report. A
/// [`SinkError::Disabled`] takes the sink out of the run then and there;
/// any other leaves it in, since a flaky disk may come back. The
/// `telemetry.sink` record naming the sink and carrying the error's own
/// words is queued for the caller to distribute — but only when the text
/// differs from the last one reported for this sink, so a sink failing
/// every batch does not say so every batch.
///
/// A sink taken out of the run is also said to the operator once, through
/// `reporter` when there is one, with the error's words scrubbed: the
/// notice has no sink to land in when the one it names was the only one,
/// as the file sink is in this build, and a run that records nothing more
/// is otherwise a silent loss. That word is said whatever came before it:
/// the same words may have been an I/O failure's a moment ago, and the
/// dedupe on the text would lose the one word that says the run records
/// no more.
fn sink_failed(
    cx: &mut FailureContext<'_>,
    notices: &mut Vec<Record>,
    state: &mut SinkState,
    error: &SinkError,
) {
    let FailureContext {
        shared,
        reporter,
        redactor,
        closed,
        metrics,
    } = cx;
    let (shared, reporter, redactor, closed, metrics) =
        (*shared, *reporter, *redactor, *closed, metrics);
    let disabling = matches!(error, SinkError::Disabled(_));
    let taken_out = disabling && state.active;
    shared.count_sink_error();
    metrics.count_sink_failure(state.sink.name());
    if disabling {
        state.active = false;
    }
    let text = error.to_string();
    if !taken_out && state.last_error.as_deref() == Some(text.as_str()) {
        return;
    }
    let name = state.sink.name();
    state.last_error = Some(text.clone());
    if !state.active
        && let Some(report) = reporter
    {
        report(&format!(
            "dch: the {name} sink was taken out of the run and records no more: {}",
            redactor.scrub_text(&text)
        ));
    }
    if closed {
        if state.active
            && let Some(report) = reporter
        {
            report(&format!(
                "dch: the {name} sink failed after the session closed, and no record says so: {}",
                redactor.scrub_text(&text)
            ));
        }
        return;
    }
    let data = json!({ "sink": name, "event": if state.active { "failed" } else { "disabled" }, "error": text });
    notices.push(shared.stamp(Parts {
        kind: Kind::TelemetrySink,
        turn: None,
        call_id: None,
        span: None,
        data,
    }));
}

/// What the sink wrote of the batch it accepted, by the answer it gave.
///
/// The sink's answer is read record by record against the positions it
/// accepted: a whole batch on `Ok`; the batch less the positions a
/// [`SinkError::Full`] names, the cap's refusal said once; the head a
/// [`SinkError::Partial`] says it took, its refusals the cap's and its tail
/// booked undelivered; nothing on any other answer, the records booked
/// undelivered ([`book_uncommitted`]) and the failure counted and said
/// through [`sink_failed`]. The sink's history standing follows the write:
/// a whole history it accepted and did not land loses the baseline
/// ([`Baseline::Lost`]), since the prefix that one covered is in no file of
/// the sink's. The answer is per position, for the dispatch to count by.
fn wrote_by(
    cx: &mut FailureContext<'_>,
    said: &mut Vec<Record>,
    state: &mut SinkState,
    records: &[Record],
    accepts: Vec<bool>,
    result: Result<(), SinkError>,
) -> Vec<bool> {
    let accepted = accepts.iter().filter(|takes| **takes).count();
    let wholes: Vec<usize> = records
        .iter()
        .zip(&accepts)
        .enumerate()
        .filter(|(_, (record, takes))| {
            **takes && record.kind == Kind::TurnHistory && history_is_whole(record)
        })
        .map(|(at, _)| at)
        .collect();
    let wrote = match result {
        Ok(()) => accepts,
        Err(error) => {
            if let SinkError::Dropped { reason } = &error {
                cx.shared
                    .note_drop(reason, u64::try_from(accepted).unwrap_or(u64::MAX));
                vec![false; records.len()]
            } else if let SinkError::Full(refused) = &error {
                sink_capped(cx.shared, said, state, &error.to_string(), cx.closed);
                let mut kept = (0..accepted).map(|taken_at| !refused.contains(&taken_at));
                accepts
                    .iter()
                    .map(|takes| *takes && kept.next().unwrap_or(false))
                    .collect()
            } else if let SinkError::Partial {
                written, refused, ..
            } = &error
            {
                sink_failed(
                    &mut FailureContext {
                        shared: cx.shared,
                        reporter: cx.reporter,
                        redactor: cx.redactor,
                        closed: cx.closed,
                        metrics: &mut *cx.metrics,
                    },
                    said,
                    state,
                    &error,
                );
                if !refused.is_empty() {
                    sink_capped(
                        cx.shared,
                        said,
                        state,
                        &SinkError::Full(refused.clone()).to_string(),
                        cx.closed,
                    );
                }
                let mut left = *written;
                let mut at = 0_usize;
                let mut uncommitted = 0_usize;
                let kept = accepts
                    .iter()
                    .map(|takes| {
                        if !*takes {
                            return false;
                        }
                        let position = at;
                        at = at.saturating_add(1);
                        if refused.contains(&position) {
                            return false;
                        }
                        let took = left > 0;
                        left = left.saturating_sub(1);
                        if !took {
                            uncommitted = uncommitted.saturating_add(1);
                        }
                        took
                    })
                    .collect::<Vec<bool>>();
                book_uncommitted(cx.shared, uncommitted);
                kept
            } else {
                sink_failed(
                    &mut FailureContext {
                        shared: cx.shared,
                        reporter: cx.reporter,
                        redactor: cx.redactor,
                        closed: cx.closed,
                        metrics: &mut *cx.metrics,
                    },
                    said,
                    state,
                    &error,
                );
                book_uncommitted(cx.shared, accepted);
                vec![false; records.len()]
            }
        }
    };
    if wholes
        .iter()
        .any(|at| wrote.get(*at).is_some_and(|took| !*took))
    {
        state.baseline = Baseline::Lost;
    }
    wrote
}

/// Book the records a sink's failed write left uncommitted, under the recorder's own reason.
///
/// An ordinary batch is neither queued nor retried when its write fails
/// — a dispatch hands each batch over once — so whatever the sink did
/// not commit is lost as it stands: a batch refused outright, or the
/// records past the head a `Partial` wrote. Each is booked here under
/// [`WRITE_FAILED`], in the drop total and in the next `telemetry.dropped`
/// report's `drops`, so a reader of the run sees how many records the
/// failure's own notice cost; the head a `Partial` wrote and the positions
/// a cap refused keep their own accounting — counted written, and booked
/// under the session cap.
fn book_uncommitted(shared: &Shared, count: usize) {
    shared.note_drop(WRITE_FAILED, u64::try_from(count).unwrap_or(u64::MAX));
}

/// Hold a batch for a sink that cannot write it in order yet.
///
/// Called for a sink that still owes its return to staging — its file is
/// the one the rollback left, and a record written there now would never
/// move with a later return — and for one whose earlier delivery left
/// producer records pending: newer records join that tail rather than pass
/// it, so the sink takes the sequence in order once it can write again.
/// Each record is kept as the sink's own policy would have it written: an
/// export sink's copy stripped as a dispatch would strip it, so a prompt
/// its policy does not capture never waits in the list, and a local sink's
/// whole, with the session its producer stamped. A history is judged against
/// the sink's standing as it is held ([`history_verdict`]): a delta over a
/// history the file lacks is booked undelivered there and then and counted
/// offered, at its position, and a whole one stands the baseline up, held
/// in the list ahead of whatever builds on it. The list is bounded like
/// any pending list by [`bound_the_list`].
fn withhold<'a>(
    shared: &Shared,
    state: &mut SinkState,
    records: impl IntoIterator<Item = (usize, &'a Record)>,
    offered: &mut [usize],
) {
    let mut lost_a_history = false;
    for (at, record) in records {
        if !state.sink.takes(record) {
            continue;
        }
        if let (Verdict::Outlived, Standing::Unbased) =
            history_verdict(record, Verdict::Kept, &mut state.baseline)
        {
            shared.count_undelivered();
            if let Some(count) = offered.get_mut(at) {
                *count = count.saturating_add(1);
            }
            lost_a_history = true;
            continue;
        }
        let kept = match state.sink.export() {
            Some(policy) => strip_for(policy, record),
            None => record.clone(),
        };
        state.pending.push(kept);
    }
    if lost_a_history {
        shared.note_history_lost();
    }
    bound_the_list(shared, state);
}

/// Keep a sink's pending list within [`MAX_PENDING_NOTICES`], the oldest past it booked.
///
/// Each record set aside is counted undelivered in the drop total. A
/// history set aside is remembered beyond the count
/// ([`history_set_aside`]): the deltas behind it in the list are booked
/// with it, up to the next whole history, which is kept with the deltas
/// that build on it; and the observer is told the history is lost, so
/// its next one is written whole — unless a whole history remains in the
/// list, which the sink writes in its turn.
fn bound_the_list(shared: &Shared, state: &mut SinkState) {
    while state.pending.len() > MAX_PENDING_NOTICES {
        shared.count_undelivered();
        let set_aside = state.pending.remove(0);
        if set_aside.kind == Kind::TurnHistory {
            history_set_aside(shared, state);
        }
    }
}

/// A history set aside from the sink's list: the deltas that built on it go with it, up to the next whole one.
///
/// A delta applies only over a prefix the file holds, and the prefix the
/// history set aside covered is in no file of the sink's — so every delta
/// behind it in the list is booked undelivered with it, until a whole
/// history stands in the list: that one is on its own feet, kept as any
/// other record, and every delta behind it builds on it and is kept too.
/// The standing is read off the list as it is left: lost when no whole
/// history remains in it — and the observer told so, its next history
/// whole — and held while one does, ahead of whatever builds on it.
fn history_set_aside(shared: &Shared, state: &mut SinkState) {
    let before = state.pending.len();
    let mut orphaned = true;
    state.pending.retain(|record| {
        if record.kind != Kind::TurnHistory {
            return true;
        }
        if history_is_whole(record) {
            orphaned = false;
            return true;
        }
        !orphaned
    });
    let set_aside = before.saturating_sub(state.pending.len());
    for _ in 0..set_aside {
        shared.count_undelivered();
    }
    if state
        .pending
        .iter()
        .any(|record| record.kind == Kind::TurnHistory)
    {
        state.baseline = Baseline::Held;
    } else {
        shared.note_history_lost();
        state.baseline = Baseline::Lost;
    }
}

/// Which held records a booking at the exit clears, beside the sinks that owe their return.
///
/// The exit books three times, each under the rule its moment allows: what a
/// later delivery may still write is kept until the delivery is over.
#[derive(Clone, Copy)]
enum Booking {
    /// Only the lists of the sinks that owe their return; every other sink keeps its records.
    ///
    /// The first booking, after the exit's first replay: a sink with somewhere
    /// to write may land its held records on a replay still to come.
    StagingOwed,

    /// Every sink's producer records; its notices stay for the deliveries still to come.
    ///
    /// The booking after the last look, before a normal close: the records the
    /// look's dispatch may have left a sink holding are booked, and the close's
    /// own delivery still finds the notices.
    ProducerRecords,

    /// Every record still held, the last delivery over.
    ///
    /// The final booking: nothing remains to deliver anything, so every list
    /// is booked whole — a failure notice a sink kept refusing, a snapshot that
    /// waited for a rekey that never came.
    Everything,
}

/// Judge a batch for a sink as a delivery would judge its held list, and hold or book by each verdict as it goes.
///
/// Every record is asked of the sink's policy and, when the sink owes a
/// session its rekey, of [`held_verdict`] against the destination the sink
/// writes to now: a record the destination answers is written, one naming
/// the owed session waits in the list, and one naming any other is booked.
/// A sink owing nothing takes as it did before the judge existed, since the
/// recorder keyed it to the batch's session and every record belongs where
/// it writes. A history is judged once more against the sink's standing
/// ([`history_verdict`]), in the batch's own order: a delta over a history
/// the file lacks is booked undelivered and counted offered in `offered`,
/// at its position, owing a rekey or not; a whole one the sink is to write
/// stands the baseline up, and one the destination cannot take loses it.
/// The held records join the sink's list through [`withhold`] before
/// anything is written, in the batch's order; the answer is the `accepts`
/// the dispatch writes by, and the dispatch loses the baseline again if a
/// whole history's write fails ([`Runner::write_to_sinks`]).
fn hold_for_the_rekey(
    shared: &Shared,
    state: &mut SinkState,
    records: &[Record],
    offered: &mut [usize],
) -> Vec<bool> {
    let destination = state.sink.destination(state.keyed);
    let owed = state.needs_rekey;
    let mut accepts = Vec::with_capacity(records.len());
    let mut lost_a_history = false;
    for (at, record) in records.iter().enumerate() {
        if !state.sink.takes(record) {
            accepts.push(false);
            continue;
        }
        let judged = match owed {
            Some(owed) => held_verdict(record, destination, Some(owed)),
            None => Verdict::Kept,
        };
        let (verdict, standing) = history_verdict(record, judged, &mut state.baseline);
        match standing {
            Standing::Unbased => {
                shared.count_undelivered();
                if let Some(count) = offered.get_mut(at) {
                    *count = count.saturating_add(1);
                }
                lost_a_history = true;
            }
            Standing::Lost => lost_a_history = true,
            Standing::AsJudged => {}
        }
        match verdict {
            Verdict::Kept => accepts.push(true),
            Verdict::Waiting => {
                withhold(shared, state, [(at, record)], offered);
                accepts.push(false);
            }
            Verdict::Outlived => {
                if matches!(standing, Standing::AsJudged | Standing::Lost) {
                    shared.count_undelivered();
                }
                accepts.push(false);
            }
        }
    }
    if lost_a_history {
        shared.note_history_lost();
    }
    accepts
}

/// What a history's verdict came to once the sink's standing had its say.
///
/// The answer [`history_verdict`] gives beside the verdict itself: whether
/// the record was a history the standing changed its mind about, and which
/// way — the caller books by the verdict and counts by this.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Standing {
    /// Not a history, or one the destination's verdict already places: written, held, or outlived by where the sink writes.
    ///
    /// The standing may have moved — a whole history held or written stood
    /// it up — but the record itself is dealt with exactly as the
    /// destination judged it.
    AsJudged,

    /// A delta over a history the file lacks: booked undelivered, and offered, so the dispatch's word leaves the next history whole.
    ///
    /// Outlived by the standing alone, wherever the sink was going to write
    /// it; counted as offered as well as booked, so the dispatch's
    /// confirmation withholds the baseline for a record not every sink
    /// wrote, where a record out of the sink's reach would not have
    /// counted as offered at all.
    Unbased,

    /// A whole history the destination cannot take: the baseline is lost with it.
    ///
    /// Booked as any outlived record is; the loss of the prefix it covers
    /// is what the caller is told beside the count.
    Lost,
}

/// Judge a history against the sink's standing, once its destination has had its say.
///
/// The one rule every judge of a history applies, in the records' own
/// order, each judge walking the list or batch it has in hand. A whole
/// history the sink writes or holds stands the baseline up, whichever
/// session's file it lands in; one the destination cannot take is outlived
/// as the destination said, and the baseline is lost with it, since the
/// prefix it covers is in no file of the sink's from here on. A delta is
/// allowed only while the baseline stands: over a history the file lacks it
/// is outlived wherever the sink was going to write it, and booked as a
/// delta the sink was offered, not as a record out of its reach. Any other
/// record passes as judged.
fn history_verdict(
    record: &Record,
    verdict: Verdict,
    baseline: &mut Baseline,
) -> (Verdict, Standing) {
    if record.kind != Kind::TurnHistory {
        return (verdict, Standing::AsJudged);
    }
    if history_is_whole(record) {
        return if matches!(verdict, Verdict::Outlived) {
            *baseline = Baseline::Lost;
            (verdict, Standing::Lost)
        } else {
            *baseline = Baseline::Held;
            (verdict, Standing::AsJudged)
        };
    }
    if *baseline == Baseline::Lost {
        return (Verdict::Outlived, Standing::Unbased);
    }
    (verdict, Standing::AsJudged)
}

/// Whether a history record carries the whole history, as its writer marked it.
///
/// Read off the record's own `reset` field, as the observer writes it: a
/// delta says `false`, and a record that says nothing is taken for whole,
/// the reading a reader of the file makes too.
fn history_is_whole(record: &Record) -> bool {
    record
        .data
        .get("reset")
        .and_then(Value::as_bool)
        .unwrap_or(true)
}

/// Whether the sink still holds producer records an earlier delivery could not write.
///
/// The notices the recorder queues on a sink are not a tail: they are said
/// about the sink, not the run, and a batch may pass them. A producer record
/// left pending by a failed delivery is — the run's own sequence, which the
/// next records must not overtake.
fn holds_an_unwritten_tail(state: &SinkState) -> bool {
    state.pending.iter().any(is_producer_record)
}

/// Whether a record is a producer's: the run's own sequence, not the recorder's word about it.
///
/// The line every rule about a tail, a held record or a delivery count draws:
/// the recorder's own records ([`Shared::is_self`]) and a switch's notice are
/// said about the run, and a batch may pass them; every other kind is a
/// producer's, which the next ones must not overtake and which belongs in
/// one session's file.
fn is_producer_record(record: &Record) -> bool {
    !Shared::is_self(record.kind) && record.kind != Kind::SessionSwitch
}

/// What a deferred delivery's paths hold while they work on one sink's state.
///
/// The recorder's fields a helper needs while it holds a sink's state
/// borrowed, so that the sink's borrow and the helper's work on the shared
/// figures do not overlap on the runner.
struct DeliveryContext<'a> {
    /// The shared figures the by-kind totals and the drop report read.
    ///
    /// Counted through [`Shared::count_kinds`] and [`Shared::note_drop`],
    /// which the helper reaches while the caller holds the sink's state.
    shared: &'a Shared,

    /// The sequences already counted, so a record is counted once.
    ///
    /// The runner's first-delivery set, lent for the delivery: a sequence
    /// in it is not counted again by any sink's later replay.
    counted: &'a mut std::collections::HashSet<u64>,

    /// The metrics store the producer's records are counted into.
    ///
    /// Fed by the same first-delivery check as the totals, so the two
    /// figures agree on a record.
    metrics: &'a mut MetricsStore,

    /// The scrub and cap pass a failure's text goes through on its way to the operator.
    ///
    /// The recorder's own redactor, lent: a sink taken out of the run is
    /// said once with its error's words scrubbed.
    redactor: &'a Redactor,

    /// Where a sink taken out of the run is said once.
    ///
    /// The recorder's reporter; `None` says it to no one.
    reporter: Option<&'a SinkReporter>,

    /// Whether the session's close is written, which silences the notices.
    ///
    /// Past the close no notice can travel; the cap's is still counted.
    closed: bool,
}

impl DeliveryContext<'_> {
    /// Count and say one sink failure through [`sink_failed`], with the figures this context holds.
    ///
    /// The one way a deferred delivery reports a failure, so the shared
    /// figures, the scrubber and the ear it uses are this context's, lent
    /// from the runner for the delivery.
    fn failed(&mut self, notices: &mut Vec<Record>, state: &mut SinkState, error: &SinkError) {
        sink_failed(
            &mut FailureContext {
                shared: self.shared,
                reporter: self.reporter,
                redactor: self.redactor,
                closed: self.closed,
                metrics: self.metrics,
            },
            notices,
            state,
            error,
        );
    }

    /// Deliver one sink's held list, as far as its destination allows.
    ///
    /// The list is split against the destination the sink writes to now
    /// ([`partition_held`]): records the sink can no longer deliver anywhere
    /// are counted undelivered and leave the list, records waiting for a
    /// rekey the sink owes stay, and the rest is offered in one batch, the
    /// recorder's notices among it stamped with the destination. A `Partial`'s
    /// committed head is counted written and its tail returns; any other
    /// failure returns the whole batch; a `Full` is a completed delivery whose
    /// refused positions are booked under the session cap; a `Dropped` batch is
    /// booked under its reason; a sink that answers `Disabled` is taken out of
    /// the run, and its list dies with it. What returns goes back ahead of
    /// what waited, the list rebuilt in its own order. Nothing is offered
    /// when the kept part is empty.
    ///
    /// A history is judged against the sink's standing as the list is split,
    /// in the list's own order, and the standing follows the write: a whole
    /// history the sink writes or still holds stands the baseline up, and one
    /// a refusal took out of the list loses it
    /// ([`histories_refused`](Self::histories_refused)) — the delivery is no
    /// dispatch, no confirmation speaks for what it loses, so the observer is
    /// told here.
    fn deliver(&mut self, state: &mut SinkState, said: &mut Vec<Record>) {
        let destination = state.sink.destination(state.keyed);
        let held = partition_held(
            std::mem::take(&mut state.pending),
            destination,
            state.needs_rekey,
            &mut state.baseline,
        );
        for _ in 0..held.outlived {
            self.shared.count_undelivered();
        }
        if held.lost_a_history {
            self.shared.note_history_lost();
        }
        let Held { waiting, kept, .. } = held;
        let places: Vec<usize> = kept.iter().map(|(at, _)| *at).collect();
        let mut offered = the_records(kept);
        for record in &mut offered {
            if matches!(
                record.kind,
                Kind::TelemetrySink | Kind::SessionSwitch | Kind::SessionClose
            ) {
                record.session = destination;
            }
        }
        if offered.is_empty() {
            state.pending = the_records(waiting);
            return;
        }
        let retried = std::mem::take(&mut state.delivery_is_retry);
        let unwritten = match state.sink.write_batch(&offered) {
            Ok(()) => {
                if retried {
                    state.last_error = None;
                }
                count_delivered(self.shared, self.counted, self.metrics, offered.iter());
                Vec::new()
            }
            Err(error) if matches!(error, SinkError::Disabled(_)) => {
                self.failed(said, state, &error);
                return;
            }
            Err(SinkError::Dropped { reason }) => {
                self.shared
                    .note_drop(reason, u64::try_from(offered.len()).unwrap_or(u64::MAX));
                self.histories_refused(state, &offered, 0..offered.len());
                Vec::new()
            }
            Err(ref error @ SinkError::Full(ref refused)) => {
                self.cap_refusal(state, &offered, refused, error, said);
                Vec::new()
            }
            Err(error) => {
                let text = error.to_string();
                if state.last_error.as_deref() != Some(text.as_str()) {
                    self.failed(said, state, &error);
                }
                if let SinkError::Partial { refused, .. } = &error {
                    self.histories_refused(state, &offered, refused.iter().copied());
                }
                self.unwritten_after(error, &places, offered)
            }
        };
        state.delivery_is_retry = !unwritten.is_empty();
        state.pending = rebuild_held(waiting, unwritten);
    }

    /// The records a failed write left unwritten, each with its place in the list.
    ///
    /// A `Partial` wrote its head: the first `written` records the answer
    /// did not refuse are the sink's, counted delivered here, and the rest is
    /// the tail; the refused positions are booked under the session cap and
    /// leave the list. Any other failure wrote nothing, and the whole offered
    /// batch returns.
    fn unwritten_after(
        &mut self,
        error: SinkError,
        places: &[usize],
        offered: Vec<Record>,
    ) -> Vec<(usize, Record)> {
        match error {
            SinkError::Partial {
                written, refused, ..
            } => {
                if !refused.is_empty() {
                    self.shared.note_drop(
                        "session_cap",
                        u64::try_from(refused.len()).unwrap_or(u64::MAX),
                    );
                }
                let mut left = written;
                let mut taken = Vec::new();
                let mut tail = Vec::new();
                for (at, (place, record)) in places.iter().copied().zip(offered).enumerate() {
                    if refused.contains(&at) {
                        continue;
                    }
                    if left > 0 {
                        left = left.saturating_sub(1);
                        taken.push(record);
                    } else {
                        tail.push((place, record));
                    }
                }
                count_delivered(self.shared, self.counted, self.metrics, taken.iter());
                tail
            }
            _ => places.iter().copied().zip(offered).collect(),
        }
    }

    /// Remember the histories a delivery's refusal took out of the sink's list.
    ///
    /// `refused` names positions in `offered` — a cap's answer does, and a
    /// batch given up whole is every position — and each is already booked
    /// under its reason by the caller; what the caller cannot see is that a
    /// history among them was confirmed through another sink and now leaves
    /// this one without a word. A whole one loses the baseline, as a write
    /// that failed does; the observer is told the history is lost, so its
    /// next one is written whole. A delivery is no dispatch: no confirmation
    /// follows it that would say so.
    fn histories_refused(
        &mut self,
        state: &mut SinkState,
        offered: &[Record],
        refused: impl Iterator<Item = usize>,
    ) {
        let mut lost = false;
        for at in refused {
            let Some(record) = offered.get(at) else {
                continue;
            };
            if record.kind != Kind::TurnHistory {
                continue;
            }
            lost = true;
            if history_is_whole(record) {
                state.baseline = Baseline::Lost;
            }
        }
        if lost {
            self.shared.note_history_lost();
        }
    }

    /// Take a deferred delivery's cap refusal as a dispatch takes one.
    ///
    /// The records the sink wrote before its cap refused are counted, the
    /// refused are booked under the session cap, and the refusal is said
    /// through the sink's notice, which joins `notices` for the caller to
    /// distribute with the others — so it queues behind the slice this
    /// delivery took, not in place of it.
    fn cap_refusal(
        &mut self,
        state: &mut SinkState,
        pending: &[Record],
        refused: &[usize],
        error: &SinkError,
        notices: &mut Vec<Record>,
    ) {
        self.histories_refused(state, pending, refused.iter().copied());
        let committed: Vec<&Record> = pending
            .iter()
            .enumerate()
            .filter(|(at, _)| !refused.contains(at))
            .map(|(_, record)| record)
            .collect();
        count_delivered(self.shared, self.counted, self.metrics, committed);
        if refused.is_empty() {
            return;
        }
        self.shared.note_drop(
            "session_cap",
            u64::try_from(refused.len()).unwrap_or(u64::MAX),
        );
        sink_capped(self.shared, notices, state, &error.to_string(), self.closed);
    }
}

/// What a held record is against the destination the sink writes to now.
///
/// Judged by [`held_verdict`] against that destination and the rekey the
/// sink still owes; the delivery counts, holds or offers a record by it, and
/// from the first producer record that waits every later one waits too.
enum Verdict {
    /// The sink can no longer deliver it anywhere: its session's file is neither held nor owed.
    ///
    /// Counted undelivered, and written nowhere — what lands in a staging file
    /// is adopted into the next session's file.
    Outlived,

    /// The sink owes the record's session its rekey, and the record waits for it.
    ///
    /// Held back until the rekey lands, then written into the file it belongs
    /// in — neither discarded as outlived nor filed under the key the sink
    /// still holds.
    Waiting,

    /// Offered to the sink where it writes now.
    ///
    /// The record's session is the destination's, or the record is one the
    /// recorder says about the run and so goes wherever the sink is.
    Kept,
}

/// A sink's held list split by [`partition_held`].
///
/// Each part keeps the place its records held in the list, so that whatever
/// the delivery leaves — the waiting, the unwritten — goes back in the
/// list's own order.
struct Held {
    /// How many records the sink can no longer deliver anywhere.
    ///
    /// Counted here and not kept: each is booked undelivered by the delivery
    /// that made the split.
    outlived: usize,

    /// Whether a history is among the records the sink can no longer deliver.
    ///
    /// The delivery books each outlived record undelivered; a history among
    /// them is lost to the sink's file besides, and the observer is told so,
    /// since a delivery is no dispatch and no confirmation speaks for it.
    lost_a_history: bool,

    /// The records waiting for a rekey, each with the place it held in the list.
    ///
    /// Returned to the list as they are when the delivery is over; the place
    /// is what puts them back in the list's own order.
    waiting: Vec<(usize, Record)>,

    /// The records the delivery offers, each with the place it held in the list.
    ///
    /// Offered in this order, and the places travel with them so whatever a
    /// failed write leaves unwritten can be put back where it stood.
    kept: Vec<(usize, Record)>,
}

/// What a record is against the destination the sink writes to now.
///
/// Asked of a held record at its delivery and of a dispatched one while the
/// sink owes a rekey. A record the recorder says about the run — a failure,
/// a drop report, a close, a switch — goes where the sink is now, whatever
/// session it was stamped with. Every other record is judged by the session it names: one
/// naming none follows its next session; one naming the destination's session
/// is written; one naming a session the sink owes its rekey waits for it; and
/// one naming a session the sink neither holds nor owes is outlived — a
/// snapshot's rule, and every producer record's with it, since a replay would
/// file the record under the wrong session.
fn held_verdict(record: &Record, destination: Option<Uuid>, owed: Option<Uuid>) -> Verdict {
    if matches!(
        record.kind,
        Kind::TelemetryDropped | Kind::TelemetrySink | Kind::SessionClose | Kind::SessionSwitch
    ) {
        return Verdict::Kept;
    }
    let Some(session) = record.session else {
        return Verdict::Kept;
    };
    if destination == Some(session) {
        return Verdict::Kept;
    }
    if owed == Some(session) {
        return Verdict::Waiting;
    }
    Verdict::Outlived
}

/// Split a sink's held list against the destination it writes to now.
///
/// Each record is judged by [`held_verdict`], and from the first producer
/// record that waits on, every later producer record waits with it: the tail
/// hold's rule inside the held list, so no newer record is written into a
/// file ahead of an older one. A notice passes a waiting record, as a batch
/// lets it pass a tail. A history is judged once more against the sink's
/// standing ([`history_verdict`]), in the list's own order, and `baseline`
/// is left as the walk leaves it. Each part keeps its records' places, so
/// the list is rebuilt in its own order.
fn partition_held(
    pending: Vec<Record>,
    destination: Option<Uuid>,
    owed: Option<Uuid>,
    baseline: &mut Baseline,
) -> Held {
    let mut held = Held {
        outlived: 0,
        lost_a_history: false,
        waiting: Vec::new(),
        kept: Vec::new(),
    };
    let mut tail = false;
    for (at, record) in pending.into_iter().enumerate() {
        let producer = is_producer_record(&record);
        let judged = match held_verdict(&record, destination, owed) {
            Verdict::Kept if tail && producer => Verdict::Waiting,
            verdict => verdict,
        };
        let (verdict, standing) = history_verdict(&record, judged, baseline);
        if matches!(standing, Standing::Lost | Standing::Unbased) {
            held.lost_a_history = true;
        }
        if producer && matches!(verdict, Verdict::Waiting) {
            tail = true;
        }
        match verdict {
            Verdict::Outlived => held.outlived = held.outlived.saturating_add(1),
            Verdict::Waiting => held.waiting.push((at, record)),
            Verdict::Kept => held.kept.push((at, record)),
        }
    }
    held
}

/// Rebuild a sink's held list from what waited and what a write left unwritten, in the list's own order.
///
/// Each record carries the place it held before the delivery, so a record
/// that failed its write returns ahead of one that waited, as it stood: an
/// older record is never held behind a newer one's rekey, nor accounted with
/// it.
fn rebuild_held(waiting: Vec<(usize, Record)>, unwritten: Vec<(usize, Record)>) -> Vec<Record> {
    let mut all = waiting;
    all.extend(unwritten);
    all.sort_by_key(|(at, _)| *at);
    the_records(all)
}

/// The records of a placed list, without their places.
///
/// The list's own order, which is the places' order; the delivery offers a
/// plain batch and the sink's answer never speaks of places.
fn the_records(placed: Vec<(usize, Record)>) -> Vec<Record> {
    placed.into_iter().map(|(_, record)| record).collect()
}

/// Count a delivery's records once each, by sequence: the by-kind totals and the metrics store.
///
/// One check for every path a record reaches a sink by — a dispatch, a
/// deferred delivery, the committed prefix of a `Partial` — so a sequence
/// is counted at its first writing by any sink and never again: the set
/// keeps it while any sink still holds it pending
/// ([`Runner::forget_settled_notices`]), and a second sink's later replay
/// of it adds nothing to either figure. The by-kind totals take every kind
/// but the recorder's own; the metrics store takes the producer's records
/// alone — the notices, a switch's among them, were counted into the store
/// as they were made. The records are lent and never copied: a count reads
/// the sequence and the kind, and the batch is the sink's own or the
/// caller's own.
fn count_delivered<'a>(
    shared: &Shared,
    counted: &mut std::collections::HashSet<u64>,
    metrics: &mut MetricsStore,
    records: impl IntoIterator<Item = &'a Record>,
) {
    let fresh: Vec<&Record> = records
        .into_iter()
        .filter(|record| counted.insert(record.seq))
        .collect();
    if fresh.is_empty() {
        return;
    }
    shared.count_kinds(fresh.iter().copied());
    for record in fresh {
        if is_producer_record(record) {
            metrics.count(record);
        }
    }
}

/// The sinks' bytes summed per name, for the metrics store.
///
/// The store keeps one value per sink name, and two sinks may share a name
/// — two `http` sinks, each with its own total — so the series carries
/// their sum, as a single sink's figure stands alone; the array the close
/// spells lists every instance, and is built from the per-sink figures.
fn bytes_per_name(bytes: &[(&'static str, u64)]) -> std::collections::BTreeMap<&'static str, u64> {
    let mut totals: std::collections::BTreeMap<&'static str, u64> =
        std::collections::BTreeMap::new();
    for (sink, written) in bytes {
        let total = totals.entry(sink).or_insert(0);
        *total = total.saturating_add(*written);
    }
    totals
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::sync::Mutex;
    use std::time::Instant;

    use serde_json::json;

    use super::*;
    use crate::config::{Capture, ContentPolicy, FileSinkOptions};
    use crate::handle::Closing;
    use crate::record::{Parts, Recorded};
    use crate::sink::file::{EVENTS_FILE, FileSink, PENDING_DIR};
    use crate::test_support::{
        Behaviour, Gate, ManualClock, RecordingSink, SESSION_X, SESSION_Y, SESSION_Z, SharedSink,
        permission_bits_enforced, wait_until,
    };

    fn on_options() -> TelemetryOptions {
        TelemetryOptions {
            policy: ContentPolicy::with_default_capture(Detail::Full),
            ..TelemetryOptions::defaults()
        }
    }

    fn one(kind: Kind) -> Parts<'static> {
        Parts {
            kind,
            turn: None,
            call_id: None,
            span: None,
            data: json!({}),
        }
    }

    /// The operator's lines as a test collects them, and the reporter
    /// that writes them.
    fn operator_line() -> (Arc<Mutex<Vec<String>>>, Option<SinkReporter>) {
        let said = Arc::new(Mutex::new(Vec::new()));
        let lines = Arc::clone(&said);
        let reporter: SinkReporter = Arc::new(move |message: &str| {
            lines.lock().unwrap().push(message.to_string());
        });
        (said, Some(reporter))
    }

    /// Start a recorder with no operator line, as most pins want.
    fn spawn(
        options: TelemetryOptions,
        sinks: Vec<Box<dyn Sink>>,
    ) -> (TelemetryHandle, Option<JoinHandle<()>>) {
        Recorder::spawn(options, sinks, None)
    }

    /// Start a recorder that says what it cannot do through `reporter`.
    fn spawn_saying(
        options: TelemetryOptions,
        sinks: Vec<Box<dyn Sink>>,
        reporter: Option<SinkReporter>,
    ) -> (TelemetryHandle, Option<JoinHandle<()>>) {
        Recorder::spawn(options, sinks, reporter)
    }

    /// A recorder state over one shared recording sink, assembled by hand.
    ///
    /// A pin that sets the runner's own state before one call — a pending
    /// list, a key, the close — starts here instead of a live thread.
    fn runner_over(sink: Arc<RecordingSink>) -> Runner {
        runner_with_queue(sink).0
    }

    /// [`runner_over`] with the queue's sending end kept, for a pin that
    /// hands the runner items directly.
    fn runner_with_queue(sink: Arc<RecordingSink>) -> (Runner, mpsc::SyncSender<Item>) {
        runner_with_queue_over(vec![Box::new(SharedSink(sink))])
    }

    /// [`runner_over_sinks`] with the queue's sending end kept.
    fn runner_with_queue_over(sinks: Vec<Box<dyn Sink>>) -> (Runner, mpsc::SyncSender<Item>) {
        runner_with_queue_depth(sinks, 4, 0)
    }

    /// [`runner_with_queue_over`] over a channel `depth` slots deep, flushing every `flush_every` nanoseconds.
    ///
    /// The depth is the pin's when it must queue more items than a drain takes
    /// in one tick, and the interval when the exit's flush must be the sink's
    /// first — the largest interval never fires.
    fn runner_with_queue_depth(
        sinks: Vec<Box<dyn Sink>>,
        depth: usize,
        flush_every: u64,
    ) -> (Runner, mpsc::SyncSender<Item>) {
        let shared = Arc::new(Shared::new(
            ContentPolicy::with_default_capture(Detail::Full),
            Arc::new(SystemClock::default()),
            1024,
        ));
        let (tx, rx) = mpsc::sync_channel(depth);
        let settings = RunnerSettings {
            redactor: Redactor::new(crate::config::Redaction::Common, 1024),
            flush_every,
            snapshot_every: 0,
            reporter: None,
        };
        let runner = Runner::new(Arc::clone(&shared), rx, sinks, settings, Hooks::none());
        (runner, tx)
    }

    /// Queue `item` by hand as its production path does, a stop counted in as `send_stop` counts it.
    fn queue_by_hand(tx: &mpsc::SyncSender<Item>, shared: &Shared, item: Item) {
        let stop = matches!(item, Item::Stop(_));
        tx.send(item).expect("the item is queued");
        if stop {
            shared.count_stop_queued();
        }
    }

    /// A stop request asking `closing` — `None` closes nothing — with the channel its report comes on.
    ///
    /// For a pin that queues the stop by hand: the request a handle's
    /// `shutdown` or `shutdown_closing` sends, with ten seconds for the whole
    /// exit.
    fn stop_asking(closing: Option<Closing>) -> (Item, mpsc::Receiver<ShutdownReport>) {
        let (reply, answers) = mpsc::channel();
        let request = StopRequest {
            reply,
            closing,
            deadline: Instant::now()
                .checked_add(Duration::from_secs(10))
                .unwrap_or_else(Instant::now),
        };
        (Item::Stop(request), answers)
    }

    /// [`runner_over`] over the sinks named, for a pin that reads more than one.
    fn runner_over_sinks(sinks: Vec<Box<dyn Sink>>) -> Runner {
        runner_with_queue_over(sinks).0
    }

    /// A sink that refuses every batch with one I/O text and counts nothing.
    struct RefusingSink;

    impl Sink for RefusingSink {
        fn name(&self) -> &'static str {
            "refusing"
        }
        fn accepts(&self, _kind: Kind) -> bool {
            true
        }
        fn write_batch(&mut self, _records: &[Record]) -> Result<(), SinkError> {
            Err(SinkError::Io("no room".to_string()))
        }
        fn flush(&mut self) -> Result<(), SinkError> {
            Ok(())
        }
        fn rekey(&mut self, _session: Option<Uuid>) -> Result<(), SinkError> {
            Ok(())
        }
        fn finish(&mut self) -> Result<(), SinkError> {
            Ok(())
        }
    }

    #[test]
    fn a_notice_the_pending_bound_sets_aside_is_counted_undelivered() {
        // A sink refusing every batch keeps its pending list at the bound
        // while each run's end queues a snapshot behind it. Every notice
        // is booked undelivered, in the drop total the shutdown report
        // carries: two hundred ends make two hundred snapshots and the one
        // failure notice — 201 notices, 137 set aside by the bound, and the
        // 64 the bound kept booked by the exit's final booking. The two
        // hundred run ends the sink refused are booked with them, each the
        // uncommitted record of a write nothing retries, under a reason the
        // next drop report names; that report is refused with the rest and
        // booked in its turn: 402. Before, a batch an ordinary write error
        // refused was counted nowhere. The clock stands still: on a running
        // one the flush timer may report the loss mid-run, and the report
        // of that report makes a third — the exit's own, here.
        let (clock, _control) = ManualClock::shared();
        let (handle, _join) =
            Recorder::spawn_for_test(&on_options(), vec![Box::new(RefusingSink)], clock, None);
        for _ in 0..200 {
            let _taken = handle.record(one(Kind::RunEnd));
        }
        let report = handle.shutdown(Duration::from_secs(10));
        assert!(report.flushed, "the recorder answered: {report:?}");
        assert_eq!(
            report.dropped, 402,
            "every notice, every record the sink could not write, and the report that says so: {report:?}"
        );
    }

    /// A `turn.history` record: whole when `reset`, a delta over the one before it otherwise.
    fn history(seq: u64, reset: bool) -> Record {
        let mut record = crate::test_support::record(seq, Kind::TurnHistory);
        record.data = json!({ "reset": reset, "messages": [] });
        record
    }

    /// A turn end with no session, to fill a sink's list.
    fn filler(seq: u64) -> Record {
        crate::test_support::record(seq, Kind::TurnEnd)
    }

    #[test]
    fn a_history_the_bound_sets_aside_takes_the_deltas_behind_it_and_tells_the_observer() {
        // The sink's list is at the bound with a whole history at its head
        // and a delta behind it; one more notice sets the head aside. The
        // history is booked undelivered, and the delta with it — it applies
        // only over a prefix the file will never hold — the sink's standing
        // is lost, and the observer is told, so its next history is whole.
        // Before, the two were counted like any record and forgotten: the
        // observer's next history was a delta over a history the file
        // lacked.
        let sink = Arc::new(RecordingSink::new("bound"));
        let mut runner = runner_over(Arc::clone(&sink));
        let mut list = vec![history(1, true), history(2, false)];
        list.extend((3_u64..65).map(filler));
        assert_eq!(
            list.len(),
            MAX_PENDING_NOTICES,
            "the list stands at the bound"
        );
        runner.sinks[0].pending = list;
        runner.queue_notices(std::slice::from_ref(&crate::test_support::record(
            100,
            Kind::MetricsSnapshot,
        )));
        assert_eq!(
            runner.shared.dropped(),
            2,
            "the history and the delta behind it are booked undelivered"
        );
        assert_eq!(
            runner.sinks[0].baseline,
            Baseline::Lost,
            "and the sink's file holds no history a delta could build on"
        );
        assert!(
            runner.shared.take_history_lost(),
            "the observer is told: its next history is written whole"
        );
        assert_eq!(
            runner.sinks[0].pending.len(),
            MAX_PENDING_NOTICES - 1,
            "the list is one under the bound: the history the loop set aside and the delta beside it: {:?}",
            runner.sinks[0]
                .pending
                .iter()
                .map(|record| record.seq)
                .collect::<Vec<_>>()
        );
        assert!(
            runner.sinks[0]
                .pending
                .iter()
                .all(|record| record.kind != Kind::TurnHistory),
            "and no history is left in it"
        );
        assert!(
            sink.records().is_empty(),
            "nothing of the list was written: {:?}",
            sink.records()
        );
    }

    #[test]
    fn a_whole_history_behind_the_one_the_bound_sets_aside_keeps_the_deltas_building_on_it() {
        // The same list with a whole history behind the delta: set aside,
        // the head takes the delta that built on it and no other — the
        // second whole stands in the list ahead of what builds on it, the
        // sink's standing holds, and the observer is told nothing, since
        // the file will hold a whole history before its next delta.
        let sink = Arc::new(RecordingSink::new("bound"));
        let mut runner = runner_over(Arc::clone(&sink));
        let mut list = vec![history(1, true), history(2, false), history(3, true)];
        list.extend((4_u64..65).map(filler));
        assert_eq!(
            list.len(),
            MAX_PENDING_NOTICES,
            "the list stands at the bound"
        );
        runner.sinks[0].pending = list;
        runner.queue_notices(std::slice::from_ref(&crate::test_support::record(
            100,
            Kind::MetricsSnapshot,
        )));
        assert_eq!(runner.shared.dropped(), 2, "the head and the delta over it");
        assert_eq!(
            runner.sinks[0].baseline,
            Baseline::Held,
            "a whole history still stands"
        );
        assert!(
            !runner.shared.take_history_lost(),
            "and the observer is not told of a loss the list repairs in its turn"
        );
        let seqs: Vec<u64> = runner.sinks[0]
            .pending
            .iter()
            .map(|record| record.seq)
            .collect();
        assert_eq!(seqs.first(), Some(&3), "the second whole history is kept");
        assert_eq!(
            seqs.len(),
            MAX_PENDING_NOTICES - 1,
            "and the list is one under the bound"
        );
    }

    #[test]
    fn the_deltas_behind_a_retained_reset_stay_when_an_earlier_history_is_set_aside() {
        // The list is at the bound: a delta, a reset, and the delta that
        // builds on the reset, then the fillers. One more notice sets the
        // head aside — the first delta, whose prefix no file of the sink's
        // holds. The reset stays, on its own feet, and the delta behind it
        // with it: that one builds on the reset, not on what was set
        // aside. The standing holds and the observer is told nothing.
        // Before, every delta in the list went with the head, and the
        // recovering sink's file lacked a delta the observer counted
        // delivered.
        let sink = Arc::new(RecordingSink::new("bound"));
        let mut runner = runner_over(Arc::clone(&sink));
        let mut list = vec![history(1, false), history(2, true), history(3, false)];
        list.extend((4_u64..65).map(filler));
        assert_eq!(
            list.len(),
            MAX_PENDING_NOTICES,
            "the list stands at the bound"
        );
        runner.sinks[0].pending = list;
        runner.queue_notices(std::slice::from_ref(&crate::test_support::record(
            100,
            Kind::MetricsSnapshot,
        )));
        assert_eq!(
            runner.shared.dropped(),
            1,
            "the delta set aside, and nothing that built on the reset"
        );
        assert_eq!(
            runner.sinks[0].baseline,
            Baseline::Held,
            "the reset still stands"
        );
        assert!(
            !runner.shared.take_history_lost(),
            "and the observer is told nothing: the file will hold a whole history before its next delta"
        );
        let seqs: Vec<u64> = runner.sinks[0]
            .pending
            .iter()
            .map(|record| record.seq)
            .collect();
        assert_eq!(
            seqs.first(),
            Some(&2),
            "the reset is kept, and the delta behind it: {:?}",
            &seqs[..seqs.len().min(4)]
        );
        assert_eq!(seqs.get(1), Some(&3));
        assert_eq!(
            seqs.len(),
            MAX_PENDING_NOTICES,
            "and the list is at the bound"
        );
    }

    #[test]
    fn an_outlived_whole_history_is_counted_undelivered_at_the_dispatch() {
        // The sink is keyed to Y and owes Z its rekey; a whole history of X
        // is dispatched, the recorder itself on X — a record naming a
        // session the recorder does not know would switch the sinks first.
        // X's file is neither held nor owed: the history is outlived, and
        // the prefix it covers is in no file of the sink's — the standing
        // is lost, the observer told, and the record booked undelivered.
        // Before, the standing moved and the observer was told, but the
        // record itself was counted nowhere.
        let sink = Arc::new(RecordingSink::new("moved"));
        let mut runner = runner_over(Arc::clone(&sink));
        runner.session = Some(SESSION_X);
        runner.sinks[0].keyed = Some(SESSION_Y);
        runner.sinks[0].needs_rekey = Some(SESSION_Z);
        let mut whole = history(1, true);
        whole.session = Some(SESSION_X);
        let mut batch = vec![whole];
        runner.dispatch(&mut batch);
        assert!(
            sink.records().is_empty(),
            "written nowhere: {:?}",
            sink.records()
        );
        assert_eq!(runner.shared.dropped(), 1, "and booked undelivered");
        assert_eq!(runner.sinks[0].baseline, Baseline::Lost);
        assert!(
            runner.shared.take_history_lost(),
            "the observer is told, so its next history is whole"
        );
    }

    #[test]
    fn a_delta_over_a_history_the_sink_lost_is_booked_offered_and_never_written() {
        // The sink's standing is lost, and a delta history is dispatched:
        // the other sink writes it, this one books it undelivered and counts
        // it offered, so the word that would confirm the baseline is
        // withheld and the observer is told — its next history is whole.
        // A whole history and a delta behind it in one batch are both
        // written, the whole one standing the baseline up for the delta
        // that follows it; the delta after that is confirmed as ever.
        // Before, the delta was written over a prefix the file lacked.
        let whole = Arc::new(RecordingSink::new("whole"));
        let lost = Arc::new(RecordingSink::new("lost"));
        let mut runner = runner_over_sinks(vec![
            Box::new(SharedSink(Arc::clone(&whole))),
            Box::new(SharedSink(Arc::clone(&lost))),
        ]);
        runner.sinks[1].baseline = Baseline::Lost;
        let mut batch = vec![history(1, false)];
        runner.dispatch(&mut batch);
        assert_eq!(
            whole
                .records()
                .iter()
                .map(|record| record.seq)
                .collect::<Vec<_>>(),
            [1],
            "the sink whose file holds the prefix writes the delta"
        );
        assert!(
            lost.records().is_empty(),
            "and the one whose file lacks it writes nothing: {:?}",
            lost.records()
        );
        assert_eq!(
            runner.shared.dropped(),
            1,
            "the delta is booked undelivered there"
        );
        assert!(
            runner.shared.take_history_lost(),
            "and the observer is told, so its next history is whole"
        );
        assert_eq!(
            runner.shared.history_delivered_seq(),
            None,
            "offered to both and written by one, the delta confirms nothing"
        );
        let mut batch = vec![history(2, true), history(3, false)];
        runner.dispatch(&mut batch);
        assert_eq!(
            lost.records()
                .iter()
                .map(|record| record.seq)
                .collect::<Vec<_>>(),
            [2, 3],
            "a whole history and the delta behind it in one batch are both written"
        );
        assert_eq!(
            runner.sinks[1].baseline,
            Baseline::Held,
            "the whole one stood it up"
        );
        let mut batch = vec![history(4, false)];
        runner.dispatch(&mut batch);
        assert_eq!(
            lost.records()
                .iter()
                .map(|record| record.seq)
                .collect::<Vec<_>>(),
            [2, 3, 4],
            "and the delta after it is written as ever"
        );
        assert_eq!(
            runner.shared.history_delivered_seq(),
            Some(4),
            "written by both, it confirms the baseline"
        );
    }

    #[test]
    fn a_delta_over_a_history_the_sink_lost_is_not_held_behind_its_tail_either() {
        // The same standing on a sink that holds a tail: the batch is
        // withheld whole, records and notices alike — except a delta over
        // the lost history, booked undelivered and counted offered there.
        // A whole history is held with the tail, and stands the baseline up
        // from the list, so the delta after it is held behind it in order.
        let sink = Arc::new(RecordingSink::new("tailed"));
        let mut runner = runner_over(Arc::clone(&sink));
        runner.sinks[0].baseline = Baseline::Lost;
        runner.sinks[0].pending = vec![filler(1)];
        let mut batch = vec![history(2, false)];
        runner.dispatch(&mut batch);
        let seqs: Vec<u64> = runner.sinks[0]
            .pending
            .iter()
            .map(|record| record.seq)
            .collect::<Vec<_>>();
        assert_eq!(seqs, [1], "the delta is not held");
        assert_eq!(runner.shared.dropped(), 1, "but booked undelivered");
        assert_eq!(
            runner.shared.history_delivered_seq(),
            None,
            "and counted offered, it confirms nothing"
        );
        let mut batch = vec![history(3, true), history(4, false)];
        runner.dispatch(&mut batch);
        let seqs: Vec<u64> = runner.sinks[0]
            .pending
            .iter()
            .map(|record| record.seq)
            .collect::<Vec<_>>();
        assert_eq!(
            seqs,
            [1, 3, 4],
            "the whole history and the delta behind it are held in order"
        );
        assert_eq!(runner.sinks[0].baseline, Baseline::Held);
        assert_eq!(runner.shared.dropped(), 1, "and nothing more is booked");
    }

    #[test]
    fn a_whole_history_whose_write_fails_leaves_the_sink_s_standing_lost() {
        // The sink's file holds every history so far, and a whole history
        // dispatched to it fails its write: the prefix this one covers is in
        // no file of the sink's, so the standing is lost with it, and a
        // delta offered next is booked rather than written over nothing.
        // The confirmation says the same to the observer: offered and not
        // written, nothing is confirmed.
        let sink = Arc::new(RecordingSink::with_behaviour(
            "failing",
            Behaviour::Fail("disk"),
        ));
        let mut runner = runner_over(Arc::clone(&sink));
        let mut batch = vec![history(1, true)];
        runner.dispatch(&mut batch);
        assert_eq!(
            runner.sinks[0].baseline,
            Baseline::Lost,
            "the write's failure loses it"
        );
        assert_eq!(
            runner.shared.history_delivered_seq(),
            None,
            "and nothing is confirmed for the observer"
        );
        sink.set_behaviour(Behaviour::Keep);
        let mut batch = vec![history(2, false)];
        runner.dispatch(&mut batch);
        assert!(
            sink.records().is_empty(),
            "the delta over the lost history is not written: {:?}",
            sink.records()
        );
        let mut batch = vec![history(3, true)];
        runner.dispatch(&mut batch);
        assert_eq!(
            sink.records()
                .iter()
                .map(|record| record.seq)
                .collect::<Vec<_>>(),
            [3],
            "a whole one is, and stands the baseline up"
        );
        assert_eq!(runner.sinks[0].baseline, Baseline::Held);
    }

    #[test]
    fn a_held_delta_whose_predecessor_outlived_is_booked_with_it_not_replayed() {
        // The sink moved to Y owing nothing, its list still holding a whole
        // history of X and the delta that built on it. Both are outlived at
        // the delivery — X's file is neither held nor owed — and the delta
        // is booked with the whole one even where its own session would
        // have been answered, since it applies only over the prefix that
        // just left: nothing is offered to the sink, both are counted
        // undelivered, the standing is lost, and the observer is told.
        let sink = Arc::new(RecordingSink::new("moved"));
        let mut runner = runner_over(Arc::clone(&sink));
        let mut whole = history(1, true);
        whole.session = Some(SESSION_X);
        let mut delta = history(2, false);
        delta.session = Some(SESSION_Y);
        runner.sinks[0].pending = vec![whole, delta];
        runner.sinks[0].keyed = Some(SESSION_Y);
        runner.deliver_pending();
        assert_eq!(sink.batches(), 0, "nothing is offered to the sink");
        assert_eq!(
            runner.shared.dropped(),
            2,
            "the whole history and the delta over it are booked"
        );
        assert_eq!(runner.sinks[0].baseline, Baseline::Lost);
        assert!(
            runner.shared.take_history_lost(),
            "a delivery is no dispatch: the observer is told here"
        );
        assert!(runner.sinks[0].pending.is_empty(), "and the list is empty");
    }

    #[test]
    fn a_batch_a_sink_s_write_refuses_is_booked_undelivered_and_counted_written_nowhere() {
        // One sink fails every write and one takes everything: a batch of
        // three reaches the dispatch. The taking sink writes the three, once
        // in the by-kind totals; the failing one refuses them with an
        // ordinary error, and the recorder books each undelivered — the
        // batch is not held, and nothing retries it — so the drop total
        // holds what its file lacks. Before, a refused batch was counted
        // nowhere: neither written, nor held, nor dropped.
        let failing = Arc::new(RecordingSink::with_behaviour(
            "failing",
            Behaviour::Fail("disk"),
        ));
        let taking = Arc::new(RecordingSink::new("taking"));
        let mut runner = runner_over_sinks(vec![
            Box::new(SharedSink(Arc::clone(&failing))),
            Box::new(SharedSink(Arc::clone(&taking))),
        ]);
        let mut batch: Vec<Record> = (1_u64..=3).map(filler).collect();
        runner.dispatch(&mut batch);
        assert_eq!(
            taking
                .records()
                .iter()
                .map(|record| record.seq)
                .collect::<Vec<_>>(),
            [1, 2, 3],
            "the taking sink wrote the batch"
        );
        assert!(
            failing.records().is_empty(),
            "and the failing one nothing of it: {:?}",
            failing.records()
        );
        assert_eq!(
            runner.shared.dropped(),
            3,
            "each refused record is booked undelivered"
        );
        assert_eq!(
            runner.shared.written(),
            3,
            "the records were handed over, and that count is unchanged"
        );
        assert_eq!(
            runner.shared.totals().by_kind.get("turn.end"),
            Some(&3),
            "and the by-kind totals count them once, as written by the taking sink"
        );
        assert!(
            runner.sinks[0]
                .pending
                .iter()
                .all(|record| record.kind == Kind::TelemetrySink),
            "a refused batch is not held for a retry: only the failure's notice is on the list: {:?}",
            runner.sinks[0].pending
        );
        // And the loss is said where a reader of the run looks for it: the
        // next drop report carries it under the recorder's own reason,
        // beside the failure's notice. Before, the total held it and no
        // report said how many records the failure cost.
        runner.report_drops();
        let report = runner.sinks[1]
            .pending
            .iter()
            .rev()
            .find(|record| record.kind == Kind::TelemetryDropped)
            .expect("the next report carries the loss");
        assert_eq!(
            report.data["drops"],
            json!([{ "reason": "write_failed", "count": 3 }]),
            "under the recorder's reason, the records the refused write left: {}",
            report.data
        );
    }

    #[test]
    fn the_unwritten_tail_of_a_batch_a_sink_failed_partway_is_booked_undelivered() {
        // A sink takes the first of three records and fails partway. The
        // head is written and counted once; the two behind it are neither
        // held nor retried — a dispatch hands a batch over once — and are
        // booked undelivered, so the drop total says what the file lacks.
        // Before, the tail was counted nowhere.
        let sink = Arc::new(RecordingSink::with_behaviour(
            "partway",
            Behaviour::Partial(1),
        ));
        let mut runner = runner_over(Arc::clone(&sink));
        let mut batch: Vec<Record> = (1_u64..=3).map(filler).collect();
        runner.dispatch(&mut batch);
        assert_eq!(
            sink.records()
                .iter()
                .map(|record| record.seq)
                .collect::<Vec<_>>(),
            [1],
            "the head the sink wrote"
        );
        assert_eq!(
            runner.shared.dropped(),
            2,
            "the records past the head are booked undelivered"
        );
        assert_eq!(
            runner.shared.totals().by_kind.get("turn.end"),
            Some(&1),
            "and the by-kind totals count the head alone"
        );
        assert!(
            runner.sinks[0]
                .pending
                .iter()
                .all(|record| record.kind == Kind::TelemetrySink),
            "the tail is not held for a retry: only the failure's notice is on the list: {:?}",
            runner.sinks[0].pending
        );
    }

    #[test]
    fn a_record_held_for_a_session_the_sink_has_left_is_booked_undelivered_not_written_into_the_next_session()
     {
        // The sink is keyed to Y and owes nothing; its list still holds X's
        // run start, withheld while it owed X a rekey no retry could make.
        // X's file is neither held nor owed now: the record can be delivered
        // nowhere, and is counted undelivered rather than replayed into Y's
        // file. Before, every held record but a snapshot was written wherever
        // the sink was.
        let sink = Arc::new(RecordingSink::new("moved"));
        let mut runner = runner_over(Arc::clone(&sink));
        let mut x = crate::test_support::record(5, Kind::RunStart);
        x.session = Some(SESSION_X);
        runner.sinks[0].pending = vec![x];
        runner.sinks[0].keyed = Some(SESSION_Y);
        runner.deliver_pending();
        assert_eq!(sink.batches(), 0, "nothing of it is offered to the sink");
        assert!(
            sink.records()
                .iter()
                .all(|record| record.session != Some(SESSION_X)),
            "and no record of X reaches the sink"
        );
        assert_eq!(
            runner.shared.dropped(),
            1,
            "the record is booked undelivered"
        );
        assert!(runner.sinks[0].pending.is_empty(), "and leaves the list");
    }

    #[test]
    fn a_record_held_for_a_session_the_sink_still_ows_waits_for_the_rekey_and_is_written_under_it_first()
     {
        // The sink still keys to Y and owes X its rekey; its list holds X's
        // run start and, behind it, an unnamed record. Nothing is offered
        // while the debt stands: X's record waits for the rekey, and the
        // unnamed one waits with it, since it stands behind a record the
        // sink could not write. The rekey made, X's record is written first,
        // under X, then the newer one. Before, X's record was replayed into
        // Y's file, and the unnamed one ahead of it.
        let sink = Arc::new(RecordingSink::new("owed"));
        let mut runner = runner_over(Arc::clone(&sink));
        let mut x = crate::test_support::record(5, Kind::RunStart);
        x.session = Some(SESSION_X);
        let newer = crate::test_support::record(6, Kind::TurnEnd);
        runner.sinks[0].pending = vec![x, newer];
        runner.sinks[0].keyed = Some(SESSION_Y);
        runner.sinks[0].needs_rekey = Some(SESSION_X);
        runner.deliver_pending();
        assert_eq!(
            sink.batches(),
            0,
            "nothing is offered while the sink owes X its rekey"
        );
        assert_eq!(
            runner.shared.dropped(),
            0,
            "and nothing is booked: the records wait"
        );
        assert_eq!(
            runner.sinks[0]
                .pending
                .iter()
                .map(|record| record.seq)
                .collect::<Vec<_>>(),
            [5, 6],
            "the list stands as it was"
        );
        runner.sinks[0].needs_rekey = None;
        runner.sinks[0].keyed = Some(SESSION_X);
        runner.deliver_pending();
        let seqs: Vec<u64> = sink.records().iter().map(|record| record.seq).collect();
        assert_eq!(
            seqs,
            [5, 6],
            "X's record is written first, under X, then the newer one"
        );
    }

    #[test]
    fn an_unnamed_record_a_sink_holds_follows_the_next_session() {
        // An unnamed record in the list of a sink keyed to Y, nothing waiting
        // ahead of it: it names no session, and is written where the sink is
        // now — adopted into whichever session names itself, as the opening
        // records always are.
        let sink = Arc::new(RecordingSink::new("next"));
        let mut runner = runner_over(Arc::clone(&sink));
        runner.sinks[0].pending = vec![crate::test_support::record(5, Kind::TurnEnd)];
        runner.sinks[0].keyed = Some(SESSION_Y);
        runner.deliver_pending();
        let seqs: Vec<u64> = sink.records().iter().map(|record| record.seq).collect();
        assert_eq!(seqs, [5], "the unnamed record is written where the sink is");
        assert_eq!(runner.shared.dropped(), 0, "and nothing is booked");
    }

    #[test]
    fn an_older_record_that_fails_its_write_stays_ahead_of_a_waiting_one() {
        // The sink keys to X and owes Y its rekey; its list holds X's record,
        // then Y's. X's is offered and the write fails: it returns to the
        // list ahead of Y's, where it stood. The sink's write mended, X's
        // record is written under X, Y's still waiting; the rekey made, Y's
        // is written under Y. Before, the waiting record was put back first,
        // and X's older record stood behind it. The sink is picky, so the
        // recorder's notices never join the list it reads.
        let sink = Arc::new(RecordingSink::accepting("order", Kind::TurnEnd));
        sink.set_behaviour(Behaviour::Fail("disk"));
        let mut runner = runner_over(Arc::clone(&sink));
        let mut x = crate::test_support::record(5, Kind::TurnEnd);
        x.session = Some(SESSION_X);
        let mut y = crate::test_support::record(6, Kind::TurnEnd);
        y.session = Some(SESSION_Y);
        runner.sinks[0].pending = vec![x, y];
        runner.sinks[0].keyed = Some(SESSION_X);
        runner.sinks[0].needs_rekey = Some(SESSION_Y);
        runner.deliver_pending();
        let sessions: Vec<Option<Uuid>> = runner.sinks[0]
            .pending
            .iter()
            .map(|record| record.session)
            .collect();
        assert_eq!(
            sessions,
            [Some(SESSION_X), Some(SESSION_Y)],
            "the list is rebuilt in its own order"
        );
        sink.set_behaviour(Behaviour::Keep);
        runner.deliver_pending();
        let seqs: Vec<u64> = sink.records().iter().map(|record| record.seq).collect();
        assert_eq!(
            seqs,
            [5],
            "X's record is written under X, Y's still waiting"
        );
        runner.sinks[0].needs_rekey = None;
        runner.sinks[0].keyed = Some(SESSION_Y);
        runner.deliver_pending();
        let seqs: Vec<u64> = sink.records().iter().map(|record| record.seq).collect();
        assert_eq!(seqs, [5, 6], "and Y's once its rekey lands");
    }

    #[test]
    fn an_owed_word_waits_while_older_session_words_still_stand_in_the_queue() {
        // Eighteen session words fill a channel deep enough for them while
        // the recorder is elsewhere, and a nineteenth is refused and owed. A
        // tick drains at most sixteen passes, each ending at a word: the
        // owed word sees two older ones still queued and is not applied; the
        // next tick applies those, and the owed word last. Before, the word
        // was taken after the bounded drain as if the queue stood empty,
        // ahead of two words older than it.
        let sink = Arc::new(RecordingSink::new("deep"));
        let (mut runner, tx) =
            runner_with_queue_depth(vec![Box::new(SharedSink(Arc::clone(&sink)))], 20, 0);
        let alternating = [SessionItem(Some(SESSION_X)), SessionItem(Some(SESSION_Y))];
        for word in alternating.iter().cycle().take(18) {
            tx.send(Item::Session(*word))
                .expect("the channel holds every word");
            runner.shared.count_in_queue();
        }
        runner.shared.owe(SessionItem(None));
        let mut last_flush = 0;
        let mut last_snapshot = 0;
        runner.on_tick(&mut last_flush, &mut last_snapshot);
        assert_eq!(
            runner.shared.in_queue(),
            2,
            "sixteen words applied, two still queued"
        );
        assert_eq!(
            runner.session,
            Some(SESSION_Y),
            "the sixteenth word's session is the recorder's"
        );
        assert_eq!(
            sink.rekey_sessions().len(),
            16,
            "one rekey per word applied"
        );
        assert_eq!(
            runner.shared.owed(),
            Some(SessionItem(None)),
            "and the owed word still stands, behind the two"
        );
        runner.on_tick(&mut last_flush, &mut last_snapshot);
        assert_eq!(
            runner.shared.owed(),
            None,
            "the next tick takes the two, then the owed word"
        );
        assert_eq!(
            runner.session, None,
            "the owed word — the return to staging — is applied last"
        );
        let asked = sink.rekey_sessions();
        assert_eq!(
            asked.len(),
            19,
            "every word, in its order, the owed one last"
        );
        assert_eq!(
            asked.last().map(String::as_str),
            Some(""),
            "and the last rekey asked for is the return to staging"
        );
    }

    #[test]
    fn an_owed_word_is_not_applied_while_a_record_the_drain_left_behind_a_stop_is_queued() {
        // The mechanism behind the stale empty observation, since the race
        // itself is not provable by timing: a stop, a record behind it in
        // the queue, and a word owed. One tick drains to the stop and ends
        // there — the record stays queued — and the owed word is not applied
        // beside it: the word is taken only with the sending lock held and
        // nothing counted in the queue. The next drain writes the record
        // under the session it names, and the word follows.
        let held = Arc::new(KeyingSink::over(&[]));
        let (mut runner, tx) = runner_with_queue_over(vec![Box::new(Arc::clone(&held))]);
        runner.switch_to(SessionItem(Some(SESSION_Y)));
        let mut record = crate::test_support::record(9, Kind::TurnEnd);
        record.session = Some(SESSION_Y);
        let (stop, _answers) = stop_asking(Some(Closing::Normal));
        queue_by_hand(&tx, &runner.shared, stop);
        assert_eq!(
            runner.shared.stops_in_queue(),
            1,
            "the stop is counted into the queue as its sender counts it"
        );
        tx.send(Item::Record(record))
            .expect("and the record behind it");
        runner.shared.count_in_queue();
        runner.shared.owe(SessionItem(Some(SESSION_X)));
        let mut last_flush = 0;
        let mut last_snapshot = 0;
        runner.on_tick(&mut last_flush, &mut last_snapshot);
        assert!(runner.stop.is_some(), "the stop is taken");
        assert_eq!(
            runner.shared.stops_in_queue(),
            0,
            "and counted out as the recorder takes it"
        );
        assert_eq!(
            runner.shared.in_queue(),
            1,
            "and the record behind it is still queued"
        );
        assert_eq!(
            held.key(),
            Some(SESSION_Y),
            "the owed word is not applied beside a queued record"
        );
        assert!(
            held.written_under(Some(SESSION_Y))
                .iter()
                .all(|seq| *seq != 9),
            "nor the record written yet"
        );
        assert_eq!(
            runner.shared.owed(),
            Some(SessionItem(Some(SESSION_X))),
            "the word still stands"
        );
        runner.on_tick(&mut last_flush, &mut last_snapshot);
        let under_y = held.written_under(Some(SESSION_Y));
        assert_eq!(
            under_y.first(),
            Some(&9),
            "the record is written under the session it names first: {under_y:?}"
        );
        assert_eq!(
            held.key(),
            Some(SESSION_X),
            "and the owed word is applied after it"
        );
        assert_eq!(runner.shared.owed(), None, "and taken exactly once");
    }

    #[test]
    fn at_the_exit_the_queue_is_written_before_the_owed_word_is_applied() {
        // Sixteen session words, a stop behind them and a seventeenth word
        // behind that, and a word owed; the stop closes nothing, so the exit
        // has no last look to apply the word by. The tick takes the stop and
        // ends the loop with the seventeenth word still queued — the owed
        // word is not applied beside it. The exit writes everything queued
        // first — the seventeenth word — then applies the owed word, and the
        // sinks end keyed to its session. Before, the word was applied before
        // the drain whatever stood in the queue: the seventeenth word undid
        // it, and the sinks ended on a session the host had left.
        let sink = Arc::new(RecordingSink::new("exit"));
        let (runner, tx) =
            runner_with_queue_depth(vec![Box::new(SharedSink(Arc::clone(&sink)))], 20, 0);
        let alternating = [SessionItem(Some(SESSION_X)), SessionItem(Some(SESSION_Y))];
        for word in alternating.iter().cycle().take(16) {
            tx.send(Item::Session(*word))
                .expect("the channel holds every word");
            runner.shared.count_in_queue();
        }
        let (stop, answers) = stop_asking(None);
        queue_by_hand(&tx, &runner.shared, stop);
        tx.send(Item::Session(SessionItem(Some(SESSION_X))))
            .expect("and one word behind it");
        runner.shared.count_in_queue();
        runner.shared.owe(SessionItem(Some(SESSION_Z)));
        let exit = thread::spawn(move || runner.run());
        let report = answers
            .recv_timeout(Duration::from_secs(10))
            .expect("the exit answers the stop");
        exit.join().expect("the recorder exits");
        assert!(report.flushed, "the recorder's own answer: {report:?}");
        let asked = sink.rekey_sessions();
        assert_eq!(
            asked.len(),
            18,
            "sixteen words in the tick, the seventeenth at the exit, the owed word last: {asked:?}"
        );
        let z = SESSION_Z.to_string();
        assert_eq!(
            asked.last(),
            Some(&z),
            "and the owed word is applied after everything queued before it: {asked:?}"
        );
    }

    #[test]
    fn a_record_withheld_by_the_last_look_is_booked_before_the_close() {
        // A sink owing its return to staging, and the exit held in its first
        // flush — between the last drain and the close, after the first
        // booking has run. A record sent then is read by the last look and
        // dispatched: the witness writes it, and the owing sink withholds it
        // into a list nothing else would look at. The booking runs again
        // after the look, and the record is counted undelivered before the
        // close — not lost with no count, as it was when the look was new.
        // The owing sink is picky, so no notice joins the list it holds.
        let gate = Arc::new(Gate::default());
        let allowed = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let owing = Arc::new(RecordingSink::accepting("owing", Kind::ToolResult));
        owing.holds_return_until(Arc::clone(&allowed));
        owing.set_behaviour(Behaviour::BlockFlush(Arc::clone(&gate)));
        let witness = Arc::new(RecordingSink::new("witness"));
        let (mut runner, tx) = runner_with_queue_depth(
            vec![
                Box::new(SharedSink(Arc::clone(&owing))),
                Box::new(SharedSink(Arc::clone(&witness))),
            ],
            4,
            u64::MAX,
        );
        let shared = Arc::clone(&runner.shared);
        runner.switch_to(SessionItem(Some(SESSION_X)));
        runner.switch_to(SessionItem(None));
        assert!(
            runner.sinks[0].staging_owed,
            "the owing sink owes its return"
        );
        let (stop, answers) = stop_asking(Some(Closing::Normal));
        queue_by_hand(&tx, &shared, stop);
        let exit = thread::spawn(move || runner.run());
        assert!(
            wait_until(Duration::from_secs(5), || owing.flushes() >= 1),
            "the exit is held in the owing sink's first flush"
        );
        let record = crate::test_support::record(7, Kind::ToolResult);
        tx.send(Item::Record(record))
            .expect("the record is queued while the exit is held");
        shared.count_in_queue();
        gate.open();
        let report = answers
            .recv_timeout(Duration::from_secs(10))
            .expect("the exit answers the stop");
        exit.join().expect("the recorder exits");
        assert!(report.flushed, "the recorder's own answer: {report:?}");
        assert_eq!(
            report.dropped, 1,
            "the record the owing sink withheld at the last look is booked before the close: {report:?}"
        );
        assert!(owing.records().is_empty(), "and written nowhere");
        let kinds: Vec<Kind> = witness.records().iter().map(|record| record.kind).collect();
        assert!(
            kinds.contains(&Kind::ToolResult) && kinds.last() == Some(&Kind::SessionClose),
            "the witness holds the record and the close: {kinds:?}"
        );
        let close = witness
            .records()
            .into_iter()
            .find(|record| record.kind == Kind::SessionClose)
            .expect("the witness takes the close");
        assert_eq!(
            close.data.get("dropped"),
            Some(&json!(1)),
            "and the close's own figure holds the booking, which ran before it: {}",
            close.data
        );
    }

    #[test]
    fn an_owed_word_waits_behind_a_stop_the_tick_left_in_the_queue() {
        // Seventeen session words, then a forced stop, fill the channel; a
        // word is owed behind them. The tick reads one word itself and
        // drains sixteen — every pass it has — and the stop stays queued.
        // The word is not applied on the records' count alone: a stop in
        // the queue is an item older than it, and the forced close the stop
        // carries must land under the session the last word named. Read
        // next, the stop writes it there, and the word is applied after it,
        // in that tick. Before, the stop was not counted, and the close
        // landed under the owed word's session.
        let sink = Arc::new(RecordingSink::new("deep"));
        let (runner, tx) = runner_with_queue_depth(
            vec![Box::new(SharedSink(Arc::clone(&sink)))],
            MAX_PASSES.saturating_add(2),
            0,
        );
        let alternating = [SessionItem(Some(SESSION_X)), SessionItem(Some(SESSION_Y))];
        for word in alternating
            .iter()
            .cycle()
            .take(MAX_PASSES.saturating_add(1))
        {
            tx.send(Item::Session(*word))
                .expect("the channel holds every word");
            runner.shared.count_in_queue();
        }
        let (stop, answers) = stop_asking(Some(Closing::Forced));
        queue_by_hand(&tx, &runner.shared, stop);
        runner.shared.owe(SessionItem(Some(SESSION_Z)));
        let exit = thread::spawn(move || runner.run());
        let report = answers
            .recv_timeout(Duration::from_secs(10))
            .expect("the exit answers the stop");
        exit.join().expect("the recorder exits");
        assert!(report.flushed, "the recorder's own answer: {report:?}");
        let close = sink
            .records()
            .into_iter()
            .find(|record| record.kind == Kind::SessionClose)
            .expect("the forced close is written");
        assert_eq!(
            close.session,
            Some(SESSION_X),
            "the forced close lands under the last word the tick applied, never the owed one: {close:?}"
        );
        let asked = sink.rekey_sessions();
        let z = SESSION_Z.to_string();
        assert_eq!(
            asked.len(),
            MAX_PASSES.saturating_add(2),
            "every word rekeyed, the owed one after the stop: {asked:?}"
        );
        assert_eq!(
            asked.last().map(String::as_str),
            Some(z.as_str()),
            "and the owed word is applied after the stop, in that tick: {asked:?}"
        );
    }

    #[test]
    fn an_owed_word_does_not_outlive_the_recorder() {
        // A sink stalled in its finish holds the exit open after admission
        // closed; the flush timer never fires, so the exit's flush is the
        // sink's first and marks the window. Three adoptions land in it:
        // none is sent and none owed, since no recorder will ever apply a
        // word now. After the exit a second stop finds no owed word to wait
        // behind, and the closed queue answers it at once. Before, an
        // adoption in that window was owed, the exit left it standing, and
        // the later stop spent its whole bound on a recorder that was gone.
        let sink = Arc::new(RecordingSink::with_behaviour(
            "slow",
            Behaviour::SlowFinish(Duration::from_millis(600)),
        ));
        let options = TelemetryOptions {
            queue: 1,
            flush_ms: 3_600_000,
            ..on_options()
        };
        let (handle, join) =
            spawn_saying(options, vec![Box::new(SharedSink(Arc::clone(&sink)))], None);
        let stopper = {
            let handle = handle.clone();
            thread::spawn(move || handle.shutdown(Duration::from_secs(5)))
        };
        assert!(
            wait_until(Duration::from_secs(5), || handle.stops_queued() == 1),
            "the stop reached the queue"
        );
        assert!(
            wait_until(Duration::from_secs(5), || sink.flushes() >= 1),
            "the exit is at its last flush, the stalled finish next"
        );
        for session in [SESSION_X, SESSION_Y, SESSION_Z] {
            handle.adopt_session(session);
        }
        assert_eq!(
            handle.owed_word(),
            None,
            "no word is owed once the recorder stopped admitting"
        );
        let report = stopper.join().expect("the stopper ends");
        assert!(report.flushed, "the first stop is answered: {report:?}");
        if let Some(join) = join {
            join.join().expect("the recorder exits");
        }
        assert_eq!(handle.owed_word(), None, "and none stands after the exit");
        let started = Instant::now();
        let late = handle.shutdown_closing(Duration::from_secs(2), Closing::Normal);
        let elapsed = started.elapsed();
        assert!(
            !late.flushed && elapsed < Duration::from_millis(100),
            "a stop behind a recorder that is gone is answered at once, not after its bound: {late:?} in {elapsed:?}"
        );
    }

    #[test]
    fn an_owed_word_is_dropped_with_the_queue_at_the_exit() {
        // A word still owed as the exit's last drain runs is dropped with
        // the items read after the sinks finished, under the same lock: the
        // sinks have had their last call, and a word left standing would
        // hold every later stop behind a recorder that is gone.
        let sink = Arc::new(RecordingSink::new("done"));
        let (mut runner, tx) = runner_with_queue(Arc::clone(&sink));
        runner.shared.owe(SessionItem(Some(SESSION_X)));
        runner.book_the_late();
        assert_eq!(
            runner.shared.owed(),
            None,
            "the owed word goes with the queue"
        );
        drop(tx);
    }

    #[test]
    fn a_notice_a_sink_still_holds_at_the_end_is_booked_with_the_held_records() {
        // The last delivery over, whatever a sink still holds is lost with
        // the runner — a failure notice it kept refusing, a snapshot that
        // waited for a rekey that never came. The final booking counts every
        // record still held, notices and snapshots among them; the booking
        // before it, after the last look, leaves the notices for the close's
        // delivery, and the first clears only the sinks that owe their return.
        let sink = Arc::new(RecordingSink::new("holding"));
        let mut runner = runner_over(Arc::clone(&sink));
        let mut snapshot = crate::test_support::record(7, Kind::MetricsSnapshot);
        snapshot.session = Some(SESSION_X);
        runner.sinks[0].pending = vec![
            snapshot,
            crate::test_support::record(8, Kind::TelemetrySink),
        ];
        runner.book_the_held(Booking::StagingOwed);
        assert_eq!(
            runner.sinks[0].pending.len(),
            2,
            "a sink owing nothing keeps its list under the first rule"
        );
        assert_eq!(runner.shared.dropped(), 0, "and nothing is booked");
        runner.book_the_held(Booking::ProducerRecords);
        assert_eq!(
            runner.sinks[0].pending.len(),
            2,
            "the notices stay for the close's delivery under the second"
        );
        runner.book_the_held(Booking::Everything);
        assert!(runner.sinks[0].pending.is_empty(), "and go with the last");
        assert_eq!(
            runner.shared.dropped(),
            2,
            "each counted undelivered, in the report's figure"
        );
    }

    #[test]
    fn at_the_exit_every_record_a_sink_still_holds_is_in_the_report_s_dropped() {
        // A sink whose every write fails keeps every record it is offered in
        // its list: a snapshot and a failure notice set there by hand, the
        // notice of the exit's own failed replay, and the close's own notice
        // — four records still held when the last delivery is over. The
        // final booking counts all four, and the report's dropped figure
        // holds them; the booking after the last look had left the notices
        // for the close's delivery. Before, the notices died with the runner
        // and the figure held none of them.
        let sink = Arc::new(RecordingSink::with_behaviour(
            "failing",
            Behaviour::Fail("disk"),
        ));
        let (mut runner, tx) = runner_with_queue(Arc::clone(&sink));
        let mut snapshot = crate::test_support::record(7, Kind::MetricsSnapshot);
        snapshot.session = None;
        runner.sinks[0].pending = vec![
            snapshot,
            crate::test_support::record(8, Kind::TelemetrySink),
        ];
        let (stop, answers) = stop_asking(Some(Closing::Normal));
        queue_by_hand(&tx, &runner.shared, stop);
        let exit = thread::spawn(move || runner.run());
        let report = answers
            .recv_timeout(Duration::from_secs(10))
            .expect("the exit answers the stop");
        exit.join().expect("the recorder exits");
        assert!(report.flushed, "the recorder's own answer: {report:?}");
        assert_eq!(
            report.dropped, 4,
            "the snapshot, the notice, the replay's failure and the close's own: {report:?}"
        );
    }

    #[test]
    fn a_forced_exit_makes_no_last_attempt_and_books_what_the_sinks_hold() {
        // The sink owes its return and holds three records. The stop's own
        // pass still runs the tick's periodic retry, once, and that one is
        // made to fail; the exit is a forced one, and it asks nothing more —
        // the forced exit's bound is its close's own — so the held records
        // are booked, written nowhere. The exit without a stop, or with a
        // normal one, is the one that asks once more.
        let allowed = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let sink = Arc::new(RecordingSink::accepting("owed", Kind::TurnEnd));
        sink.holds_return_until(Arc::clone(&allowed));
        sink.fail_next_rekey("held");
        let (mut runner, tx) = runner_with_queue(Arc::clone(&sink));
        runner.sinks[0].staging_owed = true;
        runner.sinks[0].pending = (10_u64..13)
            .map(|seq| {
                let mut record = crate::test_support::record(seq, Kind::TurnEnd);
                record.session = None;
                record
            })
            .collect();
        let (stop, answers) = stop_asking(Some(Closing::Forced));
        queue_by_hand(&tx, &runner.shared, stop);
        let exit = thread::spawn(move || runner.run());
        let report = answers
            .recv_timeout(Duration::from_secs(10))
            .expect("the exit answers the stop");
        exit.join().expect("the recorder exits");
        assert!(report.flushed, "the recorder's own answer: {report:?}");
        assert_eq!(
            sink.rekey_calls(),
            1,
            "the tick's one retry on the stop's pass, and no ask from the exit"
        );
        assert_eq!(
            report.dropped, 3,
            "and the held records are booked, written nowhere: {report:?}"
        );
        assert!(sink.records().is_empty(), "not one of them written");
    }

    #[test]
    fn a_sink_whose_return_lands_at_the_exit_writes_what_it_held_before_the_booking() {
        // A sink that owes its return holds three records through the run,
        // and the disk comes back only as the last handle goes: no tick runs
        // after that, and before the exit booked the records without one
        // more try. The exit asks once more while its budget stands, the
        // return lands, and the held records are written into the fresh
        // staging file; nothing is booked.
        let allowed = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let sink = Arc::new(RecordingSink::accepting("owed", Kind::TurnEnd));
        sink.holds_return_until(Arc::clone(&allowed));
        let (runner, tx) = runner_with_queue(Arc::clone(&sink));
        let held: Vec<Record> = (10_u64..13)
            .map(|seq| {
                let mut record = crate::test_support::record(seq, Kind::TurnEnd);
                record.session = None;
                record
            })
            .collect();
        let mut runner = runner;
        runner.sinks[0].staging_owed = true;
        runner.sinks[0].pending = held;
        allowed.store(true, std::sync::atomic::Ordering::SeqCst);
        drop(tx);
        runner.run();
        assert_eq!(
            sink.records()
                .iter()
                .map(|record| record.seq)
                .collect::<Vec<_>>(),
            [10, 11, 12],
            "the return landed at the exit, and the held records were written before any booking"
        );
        assert_eq!(sink.rekeys(), 1, "through the one rekey the exit asked for");
    }

    #[test]
    fn a_sink_owing_its_return_and_a_rekey_at_the_exit_is_asked_for_both_and_its_records_land() {
        // The sink owes both at the exit: its return to staging, refused at
        // a rollback, and the rekey to X that was refused over it. It holds
        // three records of X. The exit asks for the return and then, it
        // landed, for X — the two asks the tick makes one a tick, and no
        // tick runs after the exit — and the held records are written into
        // X's file before any booking. Before, the exit's one ask was the
        // return alone: it landed, X stayed owed, and the records were
        // booked undelivered with their destination recovered.
        let sink = Arc::new(RecordingSink::new("owing"));
        let (mut runner, tx) = runner_with_queue(Arc::clone(&sink));
        let shared = Arc::clone(&runner.shared);
        runner.sinks[0].staging_owed = true;
        runner.sinks[0].needs_rekey = Some(SESSION_X);
        runner.sinks[0].keyed = Some(SESSION_Y);
        runner.sinks[0].pending = (10_u64..13)
            .map(|seq| {
                let mut record = crate::test_support::record(seq, Kind::TurnEnd);
                record.session = Some(SESSION_X);
                record
            })
            .collect();
        drop(tx);
        runner.run();
        assert_eq!(
            sink.rekey_sessions(),
            [String::new(), SESSION_X.to_string()],
            "the return first, then the session that stood over it"
        );
        assert_eq!(
            sink.records()
                .iter()
                .map(|record| (record.seq, record.session))
                .collect::<Vec<_>>(),
            [
                (10, Some(SESSION_X)),
                (11, Some(SESSION_X)),
                (12, Some(SESSION_X))
            ],
            "and the held records land in X's file"
        );
        assert_eq!(shared.dropped(), 0, "nothing is booked");
    }

    #[test]
    fn a_sink_whose_return_fails_at_the_exit_is_asked_for_nothing_more() {
        // The same sink, its return refused at the exit too: one ask. The
        // session's rekey stands over the return and is not asked for
        // behind a return that did not land — the tick's rule — and the
        // held records are booked with the failure's own notice, written
        // nowhere.
        let sink = Arc::new(RecordingSink::new("owing"));
        sink.fail_next_rekey("held");
        let (mut runner, tx) = runner_with_queue(Arc::clone(&sink));
        let shared = Arc::clone(&runner.shared);
        runner.sinks[0].staging_owed = true;
        runner.sinks[0].needs_rekey = Some(SESSION_X);
        runner.sinks[0].pending = (10_u64..13)
            .map(|seq| {
                let mut record = crate::test_support::record(seq, Kind::TurnEnd);
                record.session = Some(SESSION_X);
                record
            })
            .collect();
        drop(tx);
        runner.run();
        assert_eq!(
            sink.rekey_sessions(),
            [String::new()],
            "the return was asked for and refused; nothing follows it"
        );
        assert!(sink.records().is_empty(), "and nothing was written");
        assert_eq!(
            shared.dropped(),
            4,
            "the three held records and the failure's notice are booked"
        );
    }

    /// A file sink over a session's file that holds writes the device has
    /// not made durable, its sync parked for ten seconds.
    fn file_sink_on_an_unsynced_session(dir: &std::path::Path, root: &std::path::Path) -> FileSink {
        let file = FileSinkOptions {
            dir: Some(root.to_path_buf()),
            ..FileSinkOptions::new("owed".to_string())
        };
        let mut sink = FileSink::new(&file, dir).expect("the file sink opens");
        sink.rekey(Some(SESSION_X)).expect("adopted");
        sink.write_batch(&[crate::test_support::record(1, Kind::RunStart)])
            .expect("written, not yet durable");
        crate::sink::file::park_sync_at(
            &sink.session_dir(SESSION_X).join(EVENTS_FILE),
            Duration::from_secs(10),
        );
        sink
    }

    /// A stop asking a normal close, with `bound` for the whole exit: the item, its reply channel, and the deadline it carries.
    ///
    /// The deadline is answered with the request, since it is the one the
    /// caller must wait against: a wait that starts a bound of its own
    /// after the request is queued accepts an answer the production caller
    /// would refuse, as past its deadline.
    fn stop_within(bound: Duration) -> (Item, mpsc::Receiver<ShutdownReport>, Instant) {
        let (reply, answers) = mpsc::channel();
        let deadline = Instant::now()
            .checked_add(bound)
            .unwrap_or_else(Instant::now);
        let request = StopRequest {
            reply,
            closing: Some(Closing::Normal),
            deadline,
        };
        (Item::Stop(request), answers, deadline)
    }

    /// How long is left of `deadline`, as the caller waiting on it reads it now.
    fn left_of(deadline: Instant) -> Duration {
        deadline.saturating_duration_since(Instant::now())
    }

    /// The exit over a runner handed a stop of 300 ms: the report, and how long the exit took.
    fn exit_within(
        runner: Runner,
        tx: &mpsc::SyncSender<Item>,
        shared: &Arc<Shared>,
    ) -> (ShutdownReport, Duration) {
        let (stop, answers, deadline) = stop_within(Duration::from_millis(300));
        queue_by_hand(tx, shared, stop);
        let started = Instant::now();
        let exit = thread::spawn(move || runner.run());
        let report = answers
            .recv_timeout(left_of(deadline))
            .expect("the exit answers the stop within its own bound");
        let elapsed = started.elapsed();
        exit.join().expect("the recorder exits");
        (report, elapsed)
    }

    /// What the exit over the owing file sink answers when its ask was bounded.
    fn assert_the_bounded_exit(
        report: ShutdownReport,
        elapsed: Duration,
        root: &std::path::Path,
        healthy: &RecordingSink,
        shared: &Shared,
    ) {
        assert!(report.flushed, "the recorder's own answer: {report:?}");
        assert!(
            elapsed < Duration::from_secs(2),
            "the exit spends the stop's budget on the attempt and no more, never the device's ten seconds: {elapsed:?}"
        );
        assert_eq!(
            report.dropped, 5,
            "the three held records, the failure's notice and the close, none of them written: {report:?}"
        );
        assert_eq!(
            shared.sink_errors(),
            1,
            "the attempt's refusal alone: the finish had the close's reserve, and made the file durable with it"
        );
        assert!(
            !root.join(PENDING_DIR).join("owed.1").exists(),
            "the return never landed: no fresh staging file was opened"
        );
        assert_eq!(
            healthy.records().last().map(|record| record.kind),
            Some(Kind::SessionClose),
            "the close reached the healthy sink before the bound: {:?}",
            healthy.records()
        );
    }

    #[test]
    fn the_exit_s_last_attempt_is_bounded_by_what_is_left_of_the_stop_s_budget() {
        // A file sink owes its return at the exit, and its file holds
        // writes the device has not made durable: the sync the return
        // begins with is the device's to hold. The stop gives the exit
        // 300 ms, and the periodic retry stands off, so the ask is the
        // exit's own. It is made within the budget and no more: the sync is
        // left to its thread, the sink still owes its return, its held
        // records are booked, and the close and the healthy sink's finish
        // land — the recorder answers the stop itself, within the bound.
        // Before, the ask was the plain rekey: the recorder's thread waited
        // out the device, and the caller's bound passed before any close
        // was written.
        let dir = tempfile::tempdir().expect("a tempdir");
        let root = dir.path().join("telemetry");
        let file = file_sink_on_an_unsynced_session(dir.path(), &root);
        let healthy = Arc::new(RecordingSink::new("healthy"));
        let (mut runner, tx) = runner_with_queue_over(vec![
            Box::new(file),
            Box::new(SharedSink(Arc::clone(&healthy))),
        ]);
        runner.sinks[0].staging_owed = true;
        runner.sinks[0].pending = (10_u64..13)
            .map(|seq| {
                let mut record = crate::test_support::record(seq, Kind::TurnEnd);
                record.session = None;
                record
            })
            .collect();
        runner.next_rekey_try = u64::MAX;
        let shared = Arc::clone(&runner.shared);
        let (report, elapsed) = exit_within(runner, &tx, &shared);
        assert_the_bounded_exit(report, elapsed, &root, &healthy, &shared);
    }

    #[test]
    fn a_periodic_retry_on_the_stop_s_pass_is_bounded_by_the_budget_too() {
        // The same sink, the periodic retry not held off: the pass on which
        // the stop is taken runs the tick before the exit does, and its
        // retry is the one to meet the held sync — within what is left of
        // the stop's budget, the same way. The exit's own attempt follows
        // with nothing left and is not made. Before, the tick's retry was
        // the plain rekey, and the stop's pass waited out the device.
        let dir = tempfile::tempdir().expect("a tempdir");
        let root = dir.path().join("telemetry");
        let file = file_sink_on_an_unsynced_session(dir.path(), &root);
        let healthy = Arc::new(RecordingSink::new("healthy"));
        let (mut runner, tx) = runner_with_queue_over(vec![
            Box::new(file),
            Box::new(SharedSink(Arc::clone(&healthy))),
        ]);
        runner.sinks[0].staging_owed = true;
        runner.sinks[0].pending = (10_u64..13)
            .map(|seq| {
                let mut record = crate::test_support::record(seq, Kind::TurnEnd);
                record.session = None;
                record
            })
            .collect();
        let shared = Arc::clone(&runner.shared);
        let (report, elapsed) = exit_within(runner, &tx, &shared);
        assert_the_bounded_exit(report, elapsed, &root, &healthy, &shared);
    }

    #[test]
    fn the_courtesy_rekey_leaves_the_close_the_rest_of_the_stop_s_budget() {
        // A file sink owes its return at the exit, its held sync the
        // device's; the stop gives 300 ms, and the periodic retry stands
        // off, so the attempt is the exit's own. The attempt is bounded,
        // and bounded short of the close's reserve: the sync is left to
        // its thread at 200 ms, the held records are booked, the close and
        // the healthy sink's finish land in what remains — and the
        // recorder's own answer reaches a caller waiting the stop's 300 ms,
        // `flushed` true. Before, the attempt could spend the whole budget,
        // and the caller read `flushed: false` off the counters before any
        // sink had its close.
        let dir = tempfile::tempdir().expect("a tempdir");
        let root = dir.path().join("telemetry");
        let file = file_sink_on_an_unsynced_session(dir.path(), &root);
        let healthy = Arc::new(RecordingSink::new("healthy"));
        let (mut runner, tx) = runner_with_queue_over(vec![
            Box::new(file),
            Box::new(SharedSink(Arc::clone(&healthy))),
        ]);
        runner.sinks[0].staging_owed = true;
        runner.sinks[0].pending = (10_u64..13)
            .map(|seq| {
                let mut record = crate::test_support::record(seq, Kind::TurnEnd);
                record.session = None;
                record
            })
            .collect();
        runner.next_rekey_try = u64::MAX;
        let shared = Arc::clone(&runner.shared);
        let bound = Duration::from_millis(300);
        let (stop, answers, deadline) = stop_within(bound);
        queue_by_hand(&tx, &shared, stop);
        let exit = thread::spawn(move || runner.run());
        // The wait the production caller makes: what is left of the stop's
        // own deadline once the request is queued, never a bound begun
        // afresh — an answer past the deadline is one it would refuse.
        let report = answers
            .recv_timeout(left_of(deadline))
            .expect("the recorder's answer reaches the caller within the stop's bound");
        exit.join().expect("the recorder exits");
        assert!(report.flushed, "the recorder's own answer: {report:?}");
        assert_eq!(
            report.dropped, 5,
            "the three held records, the failure's notice and the close, none written to the owing sink: {report:?}"
        );
        assert_eq!(
            healthy.records().last().map(|record| record.kind),
            Some(Kind::SessionClose),
            "the close reached the healthy sink before the caller's deadline: {:?}",
            healthy.records()
        );
        assert!(
            !root.join(PENDING_DIR).join("owed.1").exists(),
            "the return never landed: the sync outlived what the attempt was given"
        );
    }

    #[test]
    fn a_session_word_sent_during_the_exit_s_last_deliveries_is_applied_before_the_close() {
        // The exit's flush holds the sink, so the exit stands between its
        // last drain and its close; a session word is sent into the queue
        // then, and counted in. The close takes one last look first: the
        // word is read and applied, and the close — the sink's last record —
        // is written under the session it named. Before, the word was read
        // after the sinks finished and dropped, and the close was filed
        // under the session before it.
        let gate = Arc::new(Gate::default());
        let sink = Arc::new(RecordingSink::with_behaviour(
            "exit",
            Behaviour::BlockFlush(Arc::clone(&gate)),
        ));
        let (runner, tx) =
            runner_with_queue_depth(vec![Box::new(SharedSink(Arc::clone(&sink)))], 4, u64::MAX);
        let shared = Arc::clone(&runner.shared);
        let (stop, answers) = stop_asking(Some(Closing::Normal));
        queue_by_hand(&tx, &shared, stop);
        let exit = thread::spawn(move || runner.run());
        assert!(
            wait_until(Duration::from_secs(5), || sink.flushes() >= 1),
            "the exit is held in its first flush"
        );
        tx.send(Item::Session(SessionItem(Some(SESSION_Z))))
            .expect("the word is queued while the exit is held");
        shared.count_in_queue();
        gate.open();
        let report = answers
            .recv_timeout(Duration::from_secs(10))
            .expect("the exit answers the stop");
        exit.join().expect("the recorder exits");
        assert!(report.flushed, "the recorder's own answer: {report:?}");
        let records = sink.records();
        let close = records.last().expect("the sink's last record");
        assert_eq!(
            close.kind,
            Kind::SessionClose,
            "the close is the sink's last record: {records:?}"
        );
        assert_eq!(
            close.session,
            Some(SESSION_Z),
            "and it is filed under the session the last look applied: {records:?}"
        );
    }

    #[test]
    fn a_sink_whose_pending_notices_all_outlived_their_session_is_offered_nothing() {
        // The stale partition can leave a sink's list empty: the empty
        // list is not offered — `write_batch` never sees an empty slice —
        // and the stale snapshots are booked undelivered.
        let sink = Arc::new(RecordingSink::new("moved"));
        let mut runner = runner_over(Arc::clone(&sink));
        let mut stale = crate::test_support::record(7, Kind::MetricsSnapshot);
        stale.session = Some(SESSION_X);
        runner.sinks[0].pending = vec![stale];
        runner.sinks[0].keyed = Some(SESSION_Y);
        runner.deliver_pending();
        assert_eq!(sink.batches(), 0, "an emptied list is not offered");
        assert_eq!(
            runner.shared.dropped(),
            1,
            "the stale snapshot is booked undelivered"
        );
    }

    #[test]
    fn a_snapshot_of_the_session_a_sink_left_for_a_failed_adoption_is_booked_not_written_into_its_staging()
     {
        // The sink is keyed to X and owes Y: its adoption of Y failed, and
        // it writes into Y's staging file with no session of its own, which
        // it says through `destination`. An X snapshot still pending must
        // not land there — the next rekey for Y would adopt it into Y's
        // file — so it is booked undelivered as outlived, judged by where
        // the sink writes rather than by the key the recorder holds. On the
        // sink's own place, X's file, the same snapshot is written.
        let sink = Arc::new(RecordingSink::new("staging for Y"));
        sink.writing_into(Some(SESSION_Y));
        let mut runner = runner_over(Arc::clone(&sink));
        let mut stale = crate::test_support::record(7, Kind::MetricsSnapshot);
        stale.session = Some(SESSION_X);
        runner.sinks[0].pending = vec![stale];
        runner.sinks[0].keyed = Some(SESSION_X);
        runner.sinks[0].needs_rekey = Some(SESSION_Y);
        runner.deliver_pending();
        assert_eq!(
            sink.batches(),
            0,
            "nothing is offered into Y's staging file"
        );
        assert_eq!(
            runner.shared.dropped(),
            1,
            "the X snapshot is booked undelivered"
        );
        sink.writing_into(None);
        let mut due = crate::test_support::record(8, Kind::MetricsSnapshot);
        due.session = Some(SESSION_X);
        runner.sinks[0].pending = vec![due];
        runner.deliver_pending();
        assert_eq!(
            sink.records().len(),
            1,
            "into X's own file the snapshot is written"
        );
    }

    #[test]
    fn a_snapshot_made_under_no_session_keeps_its_own_stamp_wherever_it_lands() {
        // A snapshot taken before any run named a session is stamped with
        // none, and a failed write can leave it pending until a session is
        // keyed. Delivered then, it keeps the stamp it was made under — as
        // the staged records beside it keep theirs — rather than being
        // relabelled with a session it was not made for.
        let sink = Arc::new(RecordingSink::new("late"));
        let mut runner = runner_over(Arc::clone(&sink));
        let mut snapshot = crate::test_support::record(7, Kind::MetricsSnapshot);
        snapshot.session = None;
        runner.sinks[0].pending = vec![snapshot];
        runner.sinks[0].keyed = Some(SESSION_X);
        runner.deliver_pending();
        assert_eq!(
            sink.records()
                .iter()
                .map(|record| record.session)
                .collect::<Vec<_>>(),
            [None],
            "stamped with none, as it was made"
        );
    }

    #[test]
    fn a_run_end_snapshot_reaches_the_sink_on_its_session_and_waits_for_the_one_that_owes_the_rekey()
     {
        // Two sinks keyed to X; the run names Y and one sink is held off
        // its rekey. The run ends, and its snapshot is made for Y — the
        // session of the run it closes: the sink on Y writes it, and the
        // sink still on X, owing Y, holds it back, filing it under neither
        // key. Let in, it takes Y and the held snapshot lands there. Before,
        // the snapshot carried the recorder's lagging key, X, and the sink
        // on Y discarded it as outlived.
        let a_allowed = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true));
        let b_allowed = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true));
        let a = Arc::new(RecordingSink::rekeying_once_allowed(
            "a",
            Arc::clone(&a_allowed),
        ));
        let b = Arc::new(RecordingSink::rekeying_once_allowed(
            "b",
            Arc::clone(&b_allowed),
        ));
        let run_start = |session: uuid::Uuid| Parts {
            data: json!({ "session": session.to_string() }),
            ..one(Kind::RunStart)
        };
        let snapshots = |sink: &RecordingSink| -> Vec<Option<uuid::Uuid>> {
            sink.records()
                .iter()
                .filter(|record| record.kind == Kind::MetricsSnapshot)
                .map(|record| record.session)
                .collect()
        };
        let (handle, _join) = spawn(
            on_options(),
            vec![
                Box::new(SharedSink(Arc::clone(&a))),
                Box::new(SharedSink(Arc::clone(&b))),
            ],
        );
        let _taken = handle.record(run_start(SESSION_X));
        assert!(
            wait_until(Duration::from_secs(5), || a.rekeys() == 1
                && b.rekeys() == 1),
            "both keyed to X"
        );
        b_allowed.store(false, std::sync::atomic::Ordering::SeqCst);
        let _taken = handle.record(run_start(SESSION_Y));
        assert!(
            wait_until(Duration::from_secs(5), || {
                a.rekeys() == 2
                    && b.rekey_sessions()
                        .iter()
                        .any(|session| *session == SESSION_Y.to_string())
                    && b.rekeys() == 1
            }),
            "one sink keyed to Y, the other held on X owing Y"
        );
        let _taken = handle.record(one(Kind::RunEnd));
        assert!(
            wait_until(Duration::from_secs(5), || snapshots(&a)
                .contains(&Some(SESSION_Y))),
            "the sink on Y writes the run's snapshot: {:?}",
            snapshots(&a)
        );
        assert!(
            snapshots(&b).is_empty(),
            "the sink owing Y holds the snapshot back, under no key: {:?}",
            snapshots(&b)
        );
        b_allowed.store(true, std::sync::atomic::Ordering::SeqCst);
        assert!(
            wait_until(Duration::from_secs(5), || b.rekeys() == 2),
            "let in, the held sink takes Y"
        );
        assert!(
            wait_until(Duration::from_secs(5), || snapshots(&b)
                .contains(&Some(SESSION_Y))),
            "and the held snapshot lands in Y's file: {:?}",
            snapshots(&b)
        );
        let _report = handle.shutdown(Duration::from_secs(5));
    }

    #[test]
    fn a_cap_refusal_past_the_close_queues_no_notice_and_still_stands_in_for_the_failure() {
        // After the close a cap refusal is remembered — its text stands in
        // for the failure's, so the cap is not said again — but no `capped`
        // notice is queued; before the close the same refusal is said once.
        let sink = Arc::new(RecordingSink::new("capped"));
        let mut runner = runner_over(Arc::clone(&sink));
        runner.closed = true;
        let mut said = Vec::new();
        sink_capped(
            &runner.shared,
            &mut said,
            &mut runner.sinks[0],
            "the session reached its byte cap",
            runner.closed,
        );
        assert!(
            said.is_empty(),
            "nothing is queued after the close: {said:?}"
        );
        assert_eq!(
            runner.sinks[0].last_error.as_deref(),
            Some("the session reached its byte cap"),
            "the cap's text stands in for the failure's"
        );
        let mut runner = runner_over(sink);
        let mut said = Vec::new();
        sink_capped(
            &runner.shared,
            &mut said,
            &mut runner.sinks[0],
            "the session reached its byte cap",
            runner.closed,
        );
        assert_eq!(
            said.len(),
            1,
            "before the close the refusal is said once: {said:?}"
        );
        assert_eq!(said[0].kind, Kind::TelemetrySink, "{said:?}");
    }

    #[test]
    fn an_off_handle_records_nothing_and_spawns_no_thread() {
        let (handle, join) = spawn(TelemetryOptions::defaults(), Vec::new());
        assert!(join.is_none(), "no thread");
        assert!(!handle.is_on(), "a disabled handle is off");
        assert!(!handle.records(Kind::TurnEnd), "and records no kind");
        assert_eq!(
            handle.record(one(Kind::TurnEnd)),
            Recorded::Skipped,
            "so the record is turned away"
        );
        assert_eq!(
            handle.shutdown(Duration::from_millis(1)),
            ShutdownReport::default(),
            "and a shutdown of nothing is the empty report"
        );
    }

    #[test]
    fn records_reach_the_sink_in_order_with_contiguous_sequence_numbers() {
        let sink = Arc::new(RecordingSink::new("order"));
        let (handle, join) = spawn(on_options(), vec![Box::new(SharedSink(Arc::clone(&sink)))]);
        let producers: Vec<_> = (0..4_usize)
            .map(|thread| {
                let handle = handle.clone();
                std::thread::spawn(move || {
                    for i in 0..500_u64 {
                        assert_eq!(
                            handle.record(Parts {
                                kind: Kind::TurnEnd,
                                turn: Some(thread),
                                call_id: None,
                                span: None,
                                data: json!({ "i": i }),
                            }),
                            Recorded::Queued,
                            "each record is queued"
                        );
                    }
                })
            })
            .collect();
        for producer in producers {
            producer.join().expect("a producer finishes");
        }
        let report = handle.shutdown(Duration::from_secs(10));
        if let Some(join) = join {
            join.join().expect("the recorder exits");
        }
        let records = sink.records();
        let seqs: Vec<u64> = records.iter().map(|record| record.seq).collect();
        assert_eq!(
            seqs,
            (1..=2_000).collect::<Vec<u64>>(),
            "sorted and gap-free"
        );
        assert_eq!(
            report,
            ShutdownReport {
                queued: 2_000,
                written: 2_000,
                dropped: 0,
                sink_errors: 0,
                flushed: true,
            },
            "the counters, confirmed by the recorder"
        );
    }

    #[test]
    fn a_full_queue_drops_the_record_and_counts_it() {
        let gate = Arc::new(Gate::default());
        let sink = Arc::new(RecordingSink::with_behaviour(
            "blocked",
            Behaviour::Block(Arc::clone(&gate)),
        ));
        let options = TelemetryOptions {
            queue: 8,
            ..on_options()
        };
        let (handle, join) = spawn(options, vec![Box::new(SharedSink(Arc::clone(&sink)))]);
        assert_eq!(
            handle.record(one(Kind::TurnEnd)),
            Recorded::Queued,
            "the record is in the queue"
        );
        assert!(
            wait_until(Duration::from_secs(5), || sink.batches() == 1),
            "the recorder took the first record and is busy in the sink"
        );
        for _ in 0..8 {
            assert_eq!(
                handle.record(one(Kind::TurnEnd)),
                Recorded::Queued,
                "eight fill the queue"
            );
        }
        assert_eq!(
            handle.record(one(Kind::TurnEnd)),
            Recorded::Skipped,
            "the ninth finds it full"
        );
        gate.open();
        let report = handle.shutdown(Duration::from_secs(5));
        if let Some(join) = join {
            join.join().expect("the recorder exits");
        }
        assert_eq!(report.dropped, 1, "one record dropped");
        assert_eq!(report.queued, 9, "nine taken");
        assert_eq!(
            report.written, 9,
            "the nine records the queue took; the drop report is the recorder's own"
        );
        assert!(report.flushed, "the recorder confirmed the figures");
        let taken = sink.records();
        let dropped: Vec<&Record> = taken
            .iter()
            .filter(|record| record.kind == Kind::TelemetryDropped)
            .collect();
        assert_eq!(dropped.len(), 1, "one telemetry.dropped record");
        assert_eq!(
            dropped[0].data["queue_full"],
            json!(1),
            "the drop is the queue's"
        );
        assert_eq!(
            dropped[0].data["session_cap"],
            json!(0),
            "and no cap refusal"
        );
    }

    #[test]
    fn shutdown_drains_flushes_and_answers_within_its_bound() {
        let dir = tempfile::tempdir().expect("a tempdir");
        let file = FileSinkOptions {
            dir: Some(dir.path().join("telemetry")),
            ..FileSinkOptions::new("drain".to_string())
        };
        let sink = FileSink::new(&file, dir.path()).expect("the file sink opens");
        let (handle, join) = spawn(on_options(), vec![Box::new(sink)]);
        let mut start = one(Kind::RunStart);
        start.data = json!({ "session": SESSION_X.to_string() });
        assert_eq!(
            handle.record(start),
            Recorded::Queued,
            "the run start is queued"
        );
        assert_eq!(
            handle.session(),
            Some(SESSION_X),
            "a run.start publishes its session as it is sent, before the recorder has seen it"
        );
        for _ in 1..10_000 {
            assert_eq!(
                handle.record(one(Kind::TurnEnd)),
                Recorded::Queued,
                "each record is queued"
            );
        }
        let started = Instant::now();
        let report = handle.shutdown(Duration::from_secs(2));
        let took = started.elapsed();
        if let Some(join) = join {
            join.join().expect("the recorder exits");
        }
        assert!(report.flushed, "{report:?}");
        assert_eq!(report.written, 10_000, "ten thousand records written");
        assert_eq!(report.dropped, 0, "and none dropped");
        assert!(took < Duration::from_secs(2), "within its bound: {took:?}");
        assert_eq!(
            handle.session(),
            Some(SESSION_X),
            "published by the run start as it was sent; the recorder adds nothing"
        );
        let path = dir
            .path()
            .join("telemetry")
            .join(SESSION_X.to_string())
            .join("events.jsonl");
        let text = std::fs::read_to_string(&path).expect("the session file");
        assert!(text.ends_with('\n'), "the file ends with a newline");
        assert_eq!(text.lines().count(), 10_000, "one line per record");
        let last: Record = serde_json::from_str(text.lines().next_back().expect("a last line"))
            .expect("it parses");
        assert_eq!(last.seq, 10_000, "the last record is the last line");
        assert_eq!(
            last.session,
            Some(SESSION_X),
            "stamped by the producer, which published the session before it sent the run start"
        );
    }

    #[test]
    fn a_stuck_sink_costs_shutdown_only_its_bound() {
        let sink = Arc::new(RecordingSink::with_behaviour(
            "stuck",
            Behaviour::SlowFinish(Duration::from_secs(5)),
        ));
        let (handle, join) = spawn(on_options(), vec![Box::new(SharedSink(Arc::clone(&sink)))]);
        assert_eq!(
            handle.record(one(Kind::TurnEnd)),
            Recorded::Queued,
            "the record is queued"
        );
        assert!(
            wait_until(Duration::from_secs(5), || sink.records().len() == 1),
            "and reaches the sink"
        );
        let started = Instant::now();
        let report = handle.shutdown(Duration::from_millis(200));
        let took = started.elapsed();
        assert!(
            !report.flushed,
            "the recorder did not answer in time: {report:?}"
        );
        assert_eq!(report.written, 1, "the counters as last seen");
        assert!(
            took >= Duration::from_millis(190) && took < Duration::from_secs(2),
            "the bound is honoured: {took:?}"
        );
        if let Some(join) = join {
            join.join().expect("the recorder finishes on its own");
        }
    }

    #[test]
    fn a_sink_error_is_recorded_and_disables_only_that_sink() {
        let first = Arc::new(RecordingSink::with_behaviour(
            "first",
            Behaviour::Disable("bad configuration"),
        ));
        let second = Arc::new(RecordingSink::new("second"));
        let (handle, join) = spawn(
            on_options(),
            vec![
                Box::new(SharedSink(Arc::clone(&first))),
                Box::new(SharedSink(Arc::clone(&second))),
            ],
        );
        for _ in 0..3 {
            assert_eq!(
                handle.record(one(Kind::TurnEnd)),
                Recorded::Queued,
                "the record is queued"
            );
        }
        let report = handle.shutdown(Duration::from_secs(5));
        if let Some(join) = join {
            join.join().expect("the recorder exits");
        }
        assert_eq!(report.sink_errors, 1, "one failure, then the sink is gone");
        assert_eq!(first.records().len(), 0, "the disabled sink took nothing");
        let taken = second.records();
        let notices: Vec<&Record> = taken
            .iter()
            .filter(|record| record.kind == Kind::TelemetrySink)
            .collect();
        assert_eq!(
            notices.len(),
            1,
            "one telemetry.sink record reaches the second sink"
        );
        assert_eq!(
            notices[0].data["sink"],
            json!("first"),
            "the notice names the sink"
        );
        assert_eq!(
            notices[0].data["event"],
            json!("disabled"),
            "as taken out of the run"
        );
        assert_eq!(
            notices[0].data["error"],
            json!("bad configuration"),
            "with the destination's own reason"
        );
        assert_eq!(
            second
                .records()
                .iter()
                .filter(|record| record.kind == Kind::TurnEnd)
                .count(),
            3,
            "the second sink keeps taking everything"
        );
    }

    #[test]
    fn a_sink_that_takes_one_kind_gets_exactly_that_kind() {
        let picky = Arc::new(RecordingSink::accepting("picky", Kind::TurnEnd));
        let whole = Arc::new(RecordingSink::new("whole"));
        let (handle, join) = spawn(
            on_options(),
            vec![
                Box::new(SharedSink(Arc::clone(&picky))),
                Box::new(SharedSink(Arc::clone(&whole))),
            ],
        );
        for kind in [Kind::TurnEnd, Kind::ToolCall, Kind::TurnEnd, Kind::RunStart] {
            let _taken = handle.record(one(kind));
        }
        let report = handle.shutdown(Duration::from_secs(5));
        if let Some(join) = join {
            join.join().expect("the recorder exits");
        }
        assert_eq!(report.sink_errors, 0, "{report:?}");
        let kinds = |sink: &RecordingSink| -> Vec<Kind> {
            sink.records()
                .iter()
                .map(|record| record.kind)
                .collect::<Vec<_>>()
        };
        assert_eq!(
            kinds(&picky),
            [Kind::TurnEnd, Kind::TurnEnd],
            "the part it takes, in order"
        );
        assert_eq!(
            kinds(&whole),
            [Kind::TurnEnd, Kind::ToolCall, Kind::TurnEnd, Kind::RunStart],
            "the whole batch, by the original slice"
        );
    }

    #[test]
    fn an_io_error_keeps_the_sink_and_is_reported_once() {
        let sink = Arc::new(RecordingSink::with_behaviour(
            "flaky",
            Behaviour::Fail("disk full"),
        ));
        let (handle, join) = spawn(on_options(), vec![Box::new(SharedSink(Arc::clone(&sink)))]);
        for _ in 0..3 {
            let _taken = handle.record(one(Kind::TurnEnd));
        }
        assert!(
            wait_until(Duration::from_secs(5), || sink.batches() >= 3),
            "the batch, then the notice's refused deliveries"
        );
        sink.set_behaviour(Behaviour::Keep);
        let _taken = handle.record(one(Kind::TurnEnd));
        let report = handle.shutdown(Duration::from_secs(5));
        if let Some(join) = join {
            join.join().expect("the recorder exits");
        }
        assert!(report.sink_errors >= 1, "{report:?}");
        let taken = sink.records();
        let notices: Vec<&Record> = taken
            .iter()
            .filter(|record| record.kind == Kind::TelemetrySink)
            .collect();
        assert_eq!(notices.len(), 1, "one report for a repeated error text");
        assert_eq!(notices[0].data["event"], json!("failed"), "a failure");
        assert_eq!(
            notices[0].data["error"],
            json!("disk full"),
            "carrying the error's own text"
        );
        assert!(
            taken.iter().any(|record| record.kind == Kind::TurnEnd),
            "an I/O error does not take the sink out of the run"
        );
    }

    #[test]
    fn a_notice_a_sink_refuses_is_retried_without_being_counted_again() {
        let sink = Arc::new(RecordingSink::with_behaviour(
            "down",
            Behaviour::Fail("disk full"),
        ));
        let (handle, join) = spawn(on_options(), vec![Box::new(SharedSink(Arc::clone(&sink)))]);
        let _taken = handle.record(one(Kind::TurnEnd));
        assert!(
            wait_until(Duration::from_secs(5), || sink.batches() >= 3),
            "the record's batch, then the notice retried on later ticks: {}",
            sink.batches()
        );
        sink.set_behaviour(Behaviour::Keep);
        let _taken = handle.record(one(Kind::TurnEnd));
        let report = handle.shutdown(Duration::from_secs(5));
        if let Some(join) = join {
            join.join().expect("the recorder exits");
        }
        assert_eq!(
            report.sink_errors, 1,
            "one failure: the batch; the retries are not failures: {report:?}"
        );
        let taken = sink.records();
        assert_eq!(
            taken
                .iter()
                .filter(|record| record.kind == Kind::TelemetrySink)
                .count(),
            1,
            "and the notice arrived once the sink recovered"
        );
        assert_eq!(
            taken
                .iter()
                .filter(|record| record.kind == Kind::TurnEnd)
                .count(),
            1,
            "the record's batch landed whole"
        );
    }

    #[test]
    fn snapshots_are_stamped_one_interval_apart_under_the_controlled_clock() {
        // The timer's cadence is the controlled clock's to show: a second
        // of it between ticks, and the snapshots' monotonic stamps a second
        // apart, exactly. An integration run cannot read the cadence off
        // its snapshots' stamps: a tick's own work delays the stamp it
        // takes, and two eligible ticks a second apart can stamp 860 ms
        // apart — valid, and no measure of the timer.
        let (clock, control) = ManualClock::shared();
        let sink = Arc::new(RecordingSink::new("clocked"));
        let options = TelemetryOptions {
            flush_ms: 1,
            snapshot_secs: 1,
            ..on_options()
        };
        let (handle, join) = Recorder::spawn_for_test(
            &options,
            vec![Box::new(SharedSink(Arc::clone(&sink)))],
            clock,
            None,
        );
        assert_eq!(
            handle.record(one(Kind::TurnEnd)),
            Recorded::Queued,
            "the record is queued"
        );
        wait_until(Duration::from_secs(5), || {
            sink.records()
                .iter()
                .any(|record| record.kind == Kind::TurnEnd)
        });
        let snapshots = || {
            sink.records()
                .iter()
                .filter(|record| record.kind == Kind::MetricsSnapshot)
                .count()
        };
        // A second of the clock at a time, and the recorder's tick for
        // each seen before the next: a tick's stamp is the clock at its
        // processing, and three ticks processed a second apart stamp a
        // second apart.
        for seen in 1..=3 {
            control.advance_nanos(NANOS_PER_SEC);
            wait_until(Duration::from_secs(5), || snapshots() >= seen);
            assert_eq!(
                snapshots(),
                seen,
                "one snapshot per tick: {:?}",
                sink.records()
                    .iter()
                    .map(|record| record.kind)
                    .collect::<Vec<_>>()
            );
        }
        let stamps: Vec<u64> = sink
            .records()
            .iter()
            .filter(|record| record.kind == Kind::MetricsSnapshot)
            .map(|record| record.mono_ns)
            .collect();
        for pair in stamps.windows(2) {
            assert_eq!(
                pair[1].saturating_sub(pair[0]),
                NANOS_PER_SEC,
                "one interval between stamps, exactly: {stamps:?}"
            );
        }
        let _report = handle.shutdown(Duration::from_secs(5));
        drop(join);
    }

    #[test]
    fn a_metrics_snapshot_is_emitted_on_its_timer() {
        let (clock, control) = ManualClock::shared();
        let fixed = chrono::DateTime::parse_from_rfc3339("2026-11-28T10:00:00+00:00")
            .expect("a stamp")
            .with_timezone(&Utc);
        control.set_now(fixed);
        let sink = Arc::new(RecordingSink::new("clocked"));
        let options = TelemetryOptions {
            flush_ms: 1,
            snapshot_secs: 1,
            ..on_options()
        };
        let (handle, join) = Recorder::spawn_for_test(
            &options,
            vec![Box::new(SharedSink(Arc::clone(&sink)))],
            clock,
            None,
        );
        assert_eq!(
            handle.record(one(Kind::TurnEnd)),
            Recorded::Queued,
            "the record is queued"
        );
        assert!(
            wait_until(Duration::from_secs(5), || sink.records().len() == 1),
            "and reaches the sink"
        );
        assert_eq!(
            sink.records()[0].ts,
            fixed,
            "the record carries the clock's wall time"
        );
        assert_eq!(
            sink.records()[0].mono_ns,
            0,
            "and the manual monotonic clock"
        );
        std::thread::sleep(Duration::from_millis(120));
        assert!(
            sink.records()
                .iter()
                .all(|record| record.kind != Kind::MetricsSnapshot),
            "not before its timer"
        );
        control.advance_nanos(2 * NANOS_PER_SEC);
        assert!(
            wait_until(Duration::from_secs(5), || {
                sink.records()
                    .iter()
                    .any(|record| record.kind == Kind::MetricsSnapshot)
            }),
            "the snapshot lands once the clock passes its timer"
        );
        let snapshot = sink
            .records()
            .into_iter()
            .find(|record| record.kind == Kind::MetricsSnapshot)
            .expect("the snapshot");
        assert_eq!(
            snapshot.data["telemetry"]["records"],
            json!(1),
            "the snapshot counts the record written"
        );
        assert_eq!(
            snapshot.data["telemetry"]["dropped"],
            json!(0),
            "and no drop"
        );
        assert_eq!(
            snapshot.data["telemetry"]["bytes"],
            json!([{ "sink": "clocked", "bytes": 0 }]),
            "one named figure per active sink"
        );
        assert!(
            handle.shutdown(Duration::from_secs(2)).flushed,
            "the recorder drains"
        );
        if let Some(join) = join {
            join.join().expect("the recorder exits");
        }
    }

    #[test]
    fn a_secret_in_a_payload_never_reaches_a_sink() {
        let dir = tempfile::tempdir().expect("a tempdir");
        let root = dir.path().join("telemetry");
        let file = FileSinkOptions {
            dir: Some(root.clone()),
            ..FileSinkOptions::new("scrub".to_string())
        };
        let sink = FileSink::new(&file, dir.path()).expect("the file sink opens");
        let (handle, join) = spawn(on_options(), vec![Box::new(sink)]);
        let mut parts = one(Kind::ToolCall);
        parts.call_id = Some("sk-live-0123456789abcdef");
        parts.data = json!({ "api_key": "sk-live-0123456789abcdef", "env": "export API_KEY=hunter2hunter2hunter2" });
        let _taken = handle.record(parts);
        let report = handle.shutdown(Duration::from_secs(5));
        if let Some(join) = join {
            join.join().expect("the recorder exits");
        }
        assert!(report.flushed, "{report:?}");
        let text = std::fs::read_to_string(root.join("pending").join("scrub").join("events.jsonl"))
            .expect("the staged file reads");
        assert!(
            !text.contains("sk-live-0123456789abcdef"),
            "the key reached the file: {text}"
        );
        assert!(
            !text.contains("hunter2"),
            "the positional secret reached the file: {text}"
        );
        assert!(
            text.contains("[REDACTED:id:"),
            "the key in the call id is hidden under a placeholder of its own: {text}"
        );
    }

    #[test]
    fn a_secret_in_an_envelope_string_never_reaches_a_sink() {
        let sink = Arc::new(RecordingSink::new("envelope"));
        let (handle, join) = spawn(on_options(), vec![Box::new(SharedSink(Arc::clone(&sink)))]);
        let mut parts = one(Kind::ToolCall);
        parts.call_id = Some("sk-live-0123456789abcdef");
        parts.span = Some("sk-live-0123456789abcdef");
        let _taken = handle.record(parts);
        let report = handle.shutdown(Duration::from_secs(5));
        if let Some(join) = join {
            join.join().expect("the recorder exits");
        }
        assert!(report.flushed, "{report:?}");
        let taken = sink.records();
        let call_id = taken[0].call_id.as_deref().expect("the call id is there");
        assert_eq!(
            taken[0].span.as_deref(),
            Some("[REDACTED:api_key]"),
            "the envelope's span path is scrubbed as any text is"
        );
        assert!(
            call_id.starts_with("[REDACTED:id:")
                && call_id.ends_with(']')
                && !call_id.contains("sk-live"),
            "a secret in a call id is hidden under a placeholder keyed to its own text: {call_id}"
        );
        let other = Redactor::new(crate::config::Redaction::Common, 65_536)
            .scrub_identifier("sk-live-fedcba9876543210");
        assert_ne!(
            call_id, other,
            "so a result's id still matches its own call and no other"
        );
    }

    /// A sink that takes the recorder's notices alone.
    ///
    /// An observer for a pin that needs to see what the recorder says about
    /// its sinks, without becoming a second writer of the records under
    /// test: an ordinary record it is offered is not accepted, so the
    /// recorder's written figures stay the file sink's own.
    struct NoticesOnly(SharedSink);

    impl Sink for NoticesOnly {
        fn name(&self) -> &'static str {
            self.0.name()
        }
        fn accepts(&self, kind: Kind) -> bool {
            kind.is_recorder_notice() && self.0.accepts(kind)
        }
        fn write_batch(&mut self, records: &[Record]) -> Result<(), SinkError> {
            self.0.write_batch(records)
        }
        fn flush(&mut self) -> Result<(), SinkError> {
            self.0.flush()
        }
        fn rekey(&mut self, session: Option<Uuid>) -> Result<(), SinkError> {
            self.0.rekey(session)
        }
        fn finish(&mut self) -> Result<(), SinkError> {
            self.0.finish()
        }
        fn refused(&self) -> u64 {
            self.0.refused()
        }
        fn export(&self) -> Option<&ContentPolicy> {
            self.0.export()
        }
    }

    /// A sink with one more word as it finishes: a producer's record in the exit's window.
    ///
    /// The record is made through the side the recorder handed the sink during
    /// its finish, and the side's answer is kept for the pin — the record the
    /// exit must book as its own loss, never lose uncounted.
    struct LateWord {
        inner: SharedSink,
        side: Arc<Mutex<Option<crate::handle::SinkSide>>>,
        answer: Mutex<Option<Recorded>>,
    }

    impl Sink for LateWord {
        fn name(&self) -> &'static str {
            self.inner.name()
        }
        fn accepts(&self, kind: Kind) -> bool {
            self.inner.accepts(kind)
        }
        fn write_batch(&mut self, records: &[Record]) -> Result<(), SinkError> {
            self.inner.write_batch(records)
        }
        fn flush(&mut self) -> Result<(), SinkError> {
            self.inner.flush()
        }
        fn rekey(&mut self, session: Option<Uuid>) -> Result<(), SinkError> {
            self.inner.rekey(session)
        }
        fn finish(&mut self) -> Result<(), SinkError> {
            self.inner.finish()
        }
        fn refused(&self) -> u64 {
            self.inner.refused()
        }
        fn export(&self) -> Option<&ContentPolicy> {
            self.inner.export()
        }
        fn set_handle(&self, side: crate::handle::SinkSide) {
            self.side
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .replace(side);
        }
        fn finish_within(&mut self, bound: std::time::Duration) -> Result<(), SinkError> {
            let side = self
                .side
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone();
            if let Some(handle) = side {
                *self
                    .answer
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) =
                    Some(handle.record(one(Kind::TurnEnd)));
            }
            self.inner.finish_within(bound)
        }
    }

    #[test]
    fn a_record_sent_while_the_sinks_finish_is_refused_at_the_handle() {
        // The sinks' finish is the exit's widest window, and admission is
        // closed by the time it opens: a producer that records in it is
        // answered `Skipped` at once — the record refused and counted there
        // as a closed queue's, never taken, never dispatched, never left
        // for the exit to find — so a producer that keeps sending cannot
        // delay the finish, and the report's figures add up without it.
        // Before, the channel was open through the finish: the record was
        // taken, nothing dispatched it, and the exit booked it as its own
        // loss.
        let sink = Arc::new(RecordingSink::new("late"));
        let (handle, join) = spawn(
            on_options(),
            vec![Box::new(LateWord {
                inner: SharedSink(Arc::clone(&sink)),
                side: Arc::new(Mutex::new(None)),
                answer: Mutex::new(None),
            })],
        );
        assert_eq!(handle.record(one(Kind::TurnEnd)), Recorded::Queued);
        assert!(
            wait_until(Duration::from_secs(5), || !sink.records().is_empty()),
            "the record reached the sink"
        );
        let report = handle.shutdown(Duration::from_secs(5));
        if let Some(join) = join {
            join.join().expect("the recorder exits");
        }
        assert_eq!(report.written, 1, "the one record dispatched: {report:?}");
        assert_eq!(
            report.queued, 1,
            "nothing more was taken into the queue during the finish: {report:?}"
        );
        assert_eq!(
            report.dropped, 1,
            "the one sent during the finish, refused at the handle: {report:?}"
        );
        assert_eq!(
            handle.queue_dropped(),
            1,
            "a closed queue's refusal: the queue's own figure carries it"
        );
    }

    #[test]
    fn a_kept_side_holds_the_queue_open_for_no_one_and_its_late_notices_skip() {
        // The side a sink keeps is the handle's bookkeeping without its
        // sender: with the handle gone, the queue closes and the recorder
        // ends although the side — here kept by the pin past the sink's own
        // life — still stands; and a notice the side makes after that is
        // skipped, since there is nothing left to record into. Before, the
        // sink held the handle itself, and a sink's long life kept the
        // recorder's thread from ever ending.
        let side_slot: Arc<Mutex<Option<crate::handle::SinkSide>>> = Arc::new(Mutex::new(None));
        let (handle, join) = spawn(
            on_options(),
            vec![Box::new(LateWord {
                inner: SharedSink(Arc::new(RecordingSink::new("keeper"))),
                side: Arc::clone(&side_slot),
                answer: Mutex::new(None),
            })],
        );
        assert!(
            wait_until(Duration::from_secs(5), || {
                side_slot
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .is_some()
            }),
            "the sink received its side"
        );
        drop(handle);
        let (done_tx, done_rx) = std::sync::mpsc::channel::<bool>();
        std::thread::spawn(move || {
            let exited = match join {
                Some(join) => join.join().is_ok(),
                None => true,
            };
            let sent = done_tx.send(exited);
            debug_assert!(sent.is_ok(), "the pin is still listening");
        });
        assert_eq!(
            done_rx.recv_timeout(Duration::from_secs(5)),
            Ok(true),
            "the recorder ends cleanly with the handle gone and the side still kept"
        );
        let side = side_slot
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
            .expect("the side");
        assert_eq!(
            side.record(one(Kind::TurnEnd)),
            Recorded::Skipped,
            "a notice after the recorder is gone is skipped, not taken or lost"
        );
    }

    /// A sink that notes the bound its `finish_within` was given.
    ///
    /// Each bound goes into `seen`, so a pin reads what was left of the stop's
    /// deadline when this sink's turn came — the bound handed down, never the
    /// whole budget again.
    struct BoundCatcher {
        inner: SharedSink,
        seen: Arc<Mutex<Vec<Duration>>>,
    }

    impl Sink for BoundCatcher {
        fn name(&self) -> &'static str {
            self.inner.name()
        }
        fn accepts(&self, kind: Kind) -> bool {
            self.inner.accepts(kind)
        }
        fn write_batch(&mut self, records: &[Record]) -> Result<(), SinkError> {
            self.inner.write_batch(records)
        }
        fn flush(&mut self) -> Result<(), SinkError> {
            self.inner.flush()
        }
        fn rekey(&mut self, session: Option<Uuid>) -> Result<(), SinkError> {
            self.inner.rekey(session)
        }
        fn finish(&mut self) -> Result<(), SinkError> {
            self.inner.finish()
        }
        fn refused(&self) -> u64 {
            self.inner.refused()
        }
        fn export(&self) -> Option<&ContentPolicy> {
            self.inner.export()
        }
        fn set_handle(&self, side: crate::handle::SinkSide) {
            self.inner.set_handle(side);
        }
        fn finish_within(&mut self, bound: Duration) -> Result<(), SinkError> {
            self.seen
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(bound);
            self.inner.finish_within(bound)
        }
    }

    #[test]
    fn a_sink_that_keeps_its_side_cannot_keep_the_queue_open() {
        // The recorder hands its sinks its bookkeeping side, never its
        // handle: a sink that keeps what it was handed — as this one does,
        // to say a word at its finish — holds no sender, and the last
        // producer's drop still closes the queue and ends the recorder. A
        // handle kept in a sink would outlive every producer with the
        // sender, and the join would never come.
        let side = Arc::new(Mutex::new(None));
        let late = LateWord {
            inner: SharedSink(Arc::new(RecordingSink::new("late"))),
            side: Arc::clone(&side),
            answer: Mutex::new(None),
        };
        let (handle, join) = spawn(on_options(), vec![Box::new(late)]);
        assert!(
            wait_until(Duration::from_secs(5), || side
                .lock()
                .is_ok_and(|kept| kept.is_some())),
            "the sink was handed its side"
        );
        let clone = handle.clone();
        let _taken = handle.record(one(Kind::TurnEnd));
        drop(handle);
        drop(clone);
        let join = join.expect("a recorder was started");
        let (done, ended) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            drop(join.join());
            let _sent = done.send(());
        });
        assert!(
            ended.recv_timeout(Duration::from_secs(5)).is_ok(),
            "the recorder ends on the last handle's drop, a sink holding its side notwithstanding"
        );
    }

    #[test]
    fn the_sinks_finish_within_what_is_left_of_the_stop_s_budget() {
        // The stop is queued behind a batch the recorder is stuck in for a
        // tenth of a second of real time, with half a second for the whole
        // stop: the sinks' finish gets only what is left of that budget —
        // the drain spent part of it — never a fresh half second of its
        // own, so the recorder ends within the caller's bound however many
        // sinks it finishes.
        let gate = Arc::new(Gate::default());
        let held = Arc::new(RecordingSink::with_behaviour(
            "held",
            Behaviour::Block(Arc::clone(&gate)),
        ));
        let seen = Arc::new(Mutex::new(Vec::new()));
        let (handle, join) = spawn(
            on_options(),
            vec![
                Box::new(SharedSink(Arc::clone(&held))),
                Box::new(BoundCatcher {
                    inner: SharedSink(Arc::new(RecordingSink::new("catcher"))),
                    seen: Arc::clone(&seen),
                }),
            ],
        );
        assert_eq!(handle.record(one(Kind::TurnEnd)), Recorded::Queued);
        assert!(
            wait_until(Duration::from_secs(5), || held.batches() == 1),
            "the recorder is inside the held sink"
        );
        let caller = std::thread::spawn(move || handle.shutdown(Duration::from_millis(500)));
        std::thread::sleep(Duration::from_millis(100));
        gate.open();
        let report = caller.join().expect("the caller returns");
        assert!(report.flushed, "{report:?}");
        if let Some(join) = join {
            join.join().expect("the recorder exits");
        }
        let seen = seen
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        assert_eq!(seen.len(), 1, "one finish, one bound: {seen:?}");
        assert!(
            seen[0] > Duration::ZERO && seen[0] <= Duration::from_millis(420),
            "the budget less the drain's tenth of a second, not a fresh half: {:?}",
            seen[0]
        );
    }

    /// A sink that takes its time over every batch.
    ///
    /// It sleeps ten milliseconds over each one — a destination slower than a
    /// tick — for pins that need a batch still being written when something
    /// else happens.
    struct SlowSink(SharedSink);

    impl Sink for SlowSink {
        fn name(&self) -> &'static str {
            self.0.name()
        }
        fn accepts(&self, kind: Kind) -> bool {
            self.0.accepts(kind)
        }
        fn write_batch(&mut self, records: &[Record]) -> Result<(), SinkError> {
            std::thread::sleep(Duration::from_millis(10));
            self.0.write_batch(records)
        }
        fn flush(&mut self) -> Result<(), SinkError> {
            self.0.flush()
        }
        fn rekey(&mut self, session: Option<Uuid>) -> Result<(), SinkError> {
            self.0.rekey(session)
        }
        fn finish(&mut self) -> Result<(), SinkError> {
            self.0.finish()
        }
        fn refused(&self) -> u64 {
            self.0.refused()
        }
        fn export(&self) -> Option<&ContentPolicy> {
            self.0.export()
        }
        fn set_handle(&self, side: crate::handle::SinkSide) {
            self.0.set_handle(side);
        }
    }

    #[test]
    fn the_timers_run_under_a_producer_that_never_lets_the_queue_empty() {
        // A producer hammers the queue for the better part of a second of
        // real time behind a sink that takes ten milliseconds a batch: the
        // queue never empties — the producer refills a batch's worth many
        // times over while one is written — and before the drain was
        // bounded the recorder never left it: no tick, no flush, for as
        // long as the producer kept going. A pass drains at most so many
        // batches, the tick gets its turn between passes, and the flush
        // timer fires meanwhile.
        let slow = Arc::new(RecordingSink::new("slow"));
        let options = TelemetryOptions {
            flush_ms: 20,
            ..on_options()
        };
        let (handle, join) = spawn(
            options,
            vec![Box::new(SlowSink(SharedSink(Arc::clone(&slow))))],
        );
        let hammer = {
            let handle = handle.clone();
            std::thread::spawn(move || {
                let until = Instant::now()
                    .checked_add(Duration::from_millis(800))
                    .expect("a time");
                while Instant::now() < until {
                    // A model record: it forces no flush of its own, so
                    // whatever flush the sink sees came from the timer.
                    let _taken = handle.record(one(Kind::ModelStream));
                }
            })
        };
        hammer.join().expect("the producer ends");
        let flushed = slow.flushes();
        let report = handle.shutdown(Duration::from_secs(5));
        if let Some(join) = join {
            join.join().expect("the recorder exits");
        }
        assert!(
            flushed >= 1,
            "the flush timer ran while the queue never emptied: {flushed} flushes, {report:?}"
        );
    }

    #[test]
    fn a_notice_a_sink_drops_is_booked_under_its_reason_and_never_retried() {
        // A sink that gives its batches up as dropped does the same to the
        // recorder's own notices: the notice is booked under the sink's
        // reason, as a producer's dropped batch is, and not kept pending —
        // a retry would be refused the same way for as long as the outbox
        // is full, each refusal a failure counted and a notice queued in
        // its turn. Four records are dropped by the sink, and every report
        // about them that it drops in its turn: the reason's total across
        // the reports the steady sink holds is every record the sink
        // refused, notices included — the sink's own count of what it was
        // handed and refused — and no failure was counted.
        let (clock, control) = ManualClock::shared();
        let dropping = Arc::new(RecordingSink::with_behaviour(
            "dropping",
            Behaviour::Dropped("http_outbox"),
        ));
        let steady = Arc::new(RecordingSink::new("steady"));
        let options = TelemetryOptions {
            flush_ms: 1,
            ..on_options()
        };
        let (handle, join) = Recorder::spawn_for_test(
            &options,
            vec![
                Box::new(SharedSink(Arc::clone(&dropping))),
                Box::new(SharedSink(Arc::clone(&steady))),
            ],
            clock,
            None,
        );
        let _taken = handle.record(run_start_for(SESSION_X));
        assert!(
            wait_until(Duration::from_secs(5), || steady.rekeys() == 1),
            "both sinks keyed to X"
        );
        for _ in 0..4 {
            let _taken = handle.record(one(Kind::TurnEnd));
        }
        control.advance_nanos(10 * NANOS_PER_MILLI);
        assert!(
            wait_until(Duration::from_secs(5), || steady
                .records()
                .iter()
                .any(|record| record.kind == Kind::TelemetryDropped)),
            "the drop reports reach the steady sink: {:?}",
            steady.records()
        );
        let report = handle.shutdown_closing(Duration::from_secs(5), Closing::Normal);
        if let Some(join) = join {
            join.join().expect("the recorder exits");
        }
        assert!(
            report.sink_errors == 0,
            "a dropped notice is no failure counted, and not retried: {report:?}"
        );
        let records = steady.records();
        let outbox: u64 = records
            .iter()
            .filter(|record| record.kind == Kind::TelemetryDropped)
            .flat_map(|record| record.data["drops"].as_array().cloned().unwrap_or_default())
            .filter(|drop| drop["reason"] == json!("http_outbox"))
            .map(|drop| drop["count"].as_u64().unwrap_or(0))
            .sum();
        assert!(
            outbox > 4,
            "the four records and the notices the sink dropped in their turn, all under its reason: {outbox}"
        );
        assert_eq!(
            report.dropped,
            dropping.refused(),
            "every record and notice the sink refused is booked under its reason, each once — \
             the reports about the drops among them, so each figure the shutdown carries is \
             accounted for by something the sink was handed: {report:?}"
        );
    }

    #[test]
    fn two_notices_dropped_in_one_delivery_are_two_drops() {
        // Two sinks fail the same dispatch, and a third drops it: the two
        // failures' notices are queued together for the dropping sink and
        // delivered in one batch. Dropped together, they are two drops
        // under its reason, not one batch's: before, the delivery booked
        // one whatever it held, and a notice vanished from every total.
        // The record, the two notices, and the report about that delivery
        // — dropped in its turn, and booked, which ends the chain — make
        // four. The two failing sinks' held lists at the end — the two
        // notices and the report about them, each — are booked by the exit's
        // final booking, six more; and the record itself, which each of the
        // two refused with a write error nothing retries, is booked for each
        // of them: twelve.
        let dropping = Arc::new(RecordingSink::with_behaviour(
            "dropping",
            Behaviour::Dropped("http_outbox"),
        ));
        let steady = Arc::new(RecordingSink::new("steady"));
        // A stationary clock: no periodic flush lands a batch of its own
        // and adds drops the count here does not name.
        let (clock, _control) = ManualClock::shared();
        let (handle, join) = Recorder::spawn_for_test(
            &on_options(),
            vec![
                Box::new(SharedSink(Arc::new(RecordingSink::with_behaviour(
                    "failing",
                    Behaviour::Fail("disk gone"),
                )))),
                Box::new(SharedSink(Arc::new(RecordingSink::with_behaviour(
                    "crowded",
                    Behaviour::Fail("no room"),
                )))),
                Box::new(SharedSink(Arc::clone(&dropping))),
                Box::new(SharedSink(Arc::clone(&steady))),
            ],
            clock,
            None,
        );
        let _taken = handle.record(one(Kind::TurnEnd));
        assert!(
            wait_until(Duration::from_secs(5), || dropping.batches() >= 2),
            "the record, then the two notices in one delivery"
        );
        let report = handle.shutdown(Duration::from_secs(5));
        if let Some(join) = join {
            join.join().expect("the recorder exits");
        }
        assert_eq!(
            report.dropped, 12,
            "the record, the two notices it dropped in one delivery, the report about them, \
             the two failing sinks' six held notices, and the record each of them refused: {report:?}"
        );
    }

    #[test]
    fn dropping_the_last_handle_stops_the_recorder() {
        let sink = Arc::new(RecordingSink::new("left"));
        let join = {
            let (handle, join) = spawn(on_options(), vec![Box::new(SharedSink(Arc::clone(&sink)))]);
            let clone = handle.clone();
            let _taken = handle.record(one(Kind::TurnEnd));
            drop(handle);
            drop(clone);
            join
        };
        let Some(join) = join else {
            panic!("a recorder was started");
        };
        let started = Instant::now();
        join.join()
            .expect("the recorder exits once the last handle is gone");
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "within a tick or two of the drop, not the process's life: {:?}",
            started.elapsed()
        );
        assert_eq!(
            sink.records().len(),
            1,
            "the record in flight was still written"
        );
    }

    #[test]
    fn a_failed_thread_spawn_yields_the_disabled_handle() {
        let (tx, _rx) = mpsc::sync_channel(4);
        let shared = Arc::new(Shared::new(
            ContentPolicy::with_default_capture(Detail::Full),
            Arc::new(SystemClock::default()),
            65_536,
        ));
        let inner = Arc::new(Inner::new(tx, shared));
        let (handle, join) = settle_spawn(
            inner,
            Err(std::io::Error::other(
                "pthread_create failed: Resource temporarily unavailable",
            )),
        );
        assert!(
            !handle.is_on(),
            "no emitter builds a payload for a recorder that is not there"
        );
        assert!(join.is_none(), "no thread is started");
        assert_eq!(
            handle.record(one(Kind::TurnEnd)),
            Recorded::Skipped,
            "and the records are not counted as dropped either"
        );
        assert_eq!(
            handle.shutdown(Duration::from_millis(1)),
            ShutdownReport::default(),
            "and a shutdown of nothing is the empty report"
        );
    }

    #[test]
    fn an_off_policy_stays_off_whatever_the_sinks() {
        let sink = Arc::new(RecordingSink::new("unheard"));
        let options = TelemetryOptions {
            policy: ContentPolicy::off(),
            sinks: vec![crate::config::SinkOptions::File(
                crate::config::FileSinkOptions::new("off".to_string()),
            )],
            ..TelemetryOptions::defaults()
        };
        let (handle, join) = spawn(options, vec![Box::new(SharedSink(Arc::clone(&sink)))]);
        assert!(
            !handle.is_on(),
            "`Off` means no recorder, whatever was configured"
        );
        assert!(join.is_none(), "and no thread");
        assert_eq!(
            handle.record(one(Kind::TurnEnd)),
            Recorded::Skipped,
            "and nothing is recorded"
        );
        assert!(
            sink.records().is_empty(),
            "nothing reaches a sink, not even the recorder's own notices"
        );
    }

    #[test]
    fn a_batch_with_a_session_switch_files_each_record_under_its_own_session() {
        let dir = tempfile::tempdir().expect("a tempdir");
        let root = dir.path().join("telemetry");
        let file = FileSinkOptions {
            dir: Some(root.clone()),
            ..FileSinkOptions::new("switch".to_string())
        };
        let sink = FileSink::new(&file, dir.path()).expect("the file sink opens");
        let shared = Arc::new(Shared::new(
            ContentPolicy::with_default_capture(Detail::Full),
            Arc::new(SystemClock::default()),
            65_536,
        ));
        let (tx, rx) = mpsc::sync_channel(8);
        let settings = RunnerSettings {
            redactor: Redactor::new(crate::config::Redaction::Common, 65_536),
            flush_every: u64::MAX,
            snapshot_every: 0,
            reporter: None,
        };
        let mut runner = Runner::new(
            Arc::clone(&shared),
            rx,
            vec![Box::new(sink)],
            settings,
            Hooks::none(),
        );
        // X's own run start went through first, as it would in a run: the
        // producer published X as it sent the record, so the sink was
        // rekeyed to X and the handles stamp X from then on. The recorder
        // does not publish; the step is the producer's own.
        shared.set_session(Some(SESSION_X));
        tx.send(Item::Record(shared.stamp(Parts {
            kind: Kind::RunStart,
            turn: None,
            call_id: None,
            span: None,
            data: json!({ "session": SESSION_X.to_string() }),
        })))
        .expect("the runner is listening");
        runner.drain_all();
        for record in [
            shared.stamp(Parts {
                kind: Kind::RunEnd,
                turn: None,
                call_id: None,
                span: None,
                data: json!({}),
            }),
            shared.stamp(Parts {
                kind: Kind::TurnEnd,
                turn: Some(1),
                call_id: None,
                span: None,
                data: json!({}),
            }),
            shared.stamp(Parts {
                kind: Kind::RunStart,
                turn: None,
                call_id: None,
                span: None,
                data: json!({ "session": SESSION_Y.to_string() }),
            }),
        ] {
            tx.send(Item::Record(record))
                .expect("the runner is listening");
        }
        runner.drain_all();
        runner.finish_all(
            Instant::now()
                .checked_add(std::time::Duration::from_secs(1))
                .expect("a second from now"),
        );
        drop(tx);
        let x_file = root.join(SESSION_X.to_string()).join("events.jsonl");
        let y_file = root.join(SESSION_Y.to_string()).join("events.jsonl");
        assert_eq!(
            lines_of(&x_file)
                .iter()
                .map(|record| record.kind)
                .collect::<Vec<_>>(),
            [
                Kind::RunStart,
                Kind::RunEnd,
                Kind::TurnEnd,
                Kind::MetricsSnapshot,
                Kind::SessionSwitch
            ],
            "X's run start, its trailing records and its run's snapshot are filed under X, \
             the snapshot before the switch that leaves it, the switch last"
        );
        assert_eq!(
            lines_of(&y_file)
                .iter()
                .map(|record| record.kind)
                .collect::<Vec<_>>(),
            [Kind::RunStart],
            "and the new run's start under Y, the switch the batch made"
        );
    }

    #[test]
    fn a_batch_that_ends_two_runs_gives_each_its_own_snapshot() {
        // One batch holds X's run end, Y's run start and Y's run end: each
        // run's records are written through its own `run.end`, and that
        // run's snapshot is taken then — under the session the sinks are
        // keyed to at that moment — before the next session's rekey. So X's
        // file holds X's snapshot before the switch, and Y's holds Y's after
        // Y's run end; before, one snapshot came after the whole batch,
        // under Y alone, and X's run had none.
        let dir = tempfile::tempdir().expect("a tempdir");
        let root = dir.path().join("telemetry");
        let file = FileSinkOptions {
            dir: Some(root.clone()),
            ..FileSinkOptions::new("switch".to_string())
        };
        let sink = FileSink::new(&file, dir.path()).expect("the file sink opens");
        let shared = Arc::new(Shared::new(
            ContentPolicy::with_default_capture(Detail::Full),
            Arc::new(SystemClock::default()),
            65_536,
        ));
        let (tx, rx) = mpsc::sync_channel(8);
        let settings = RunnerSettings {
            redactor: Redactor::new(crate::config::Redaction::Common, 65_536),
            flush_every: u64::MAX,
            snapshot_every: 0,
            reporter: None,
        };
        let mut runner = Runner::new(
            Arc::clone(&shared),
            rx,
            vec![Box::new(sink)],
            settings,
            Hooks::none(),
        );
        shared.set_session(Some(SESSION_X));
        tx.send(Item::Record(shared.stamp(Parts {
            kind: Kind::RunStart,
            turn: None,
            call_id: None,
            span: None,
            data: json!({ "session": SESSION_X.to_string() }),
        })))
        .expect("the runner is listening");
        runner.drain_all();
        for (kind, session, data) in [
            (Kind::RunEnd, SESSION_X, json!({})),
            (
                Kind::RunStart,
                SESSION_X,
                json!({ "session": SESSION_Y.to_string() }),
            ),
            // The producer published Y as it sent the run start, so Y's run
            // end is stamped under Y, as it would be in a run.
            (Kind::RunEnd, SESSION_Y, json!({})),
        ] {
            shared.set_session(Some(session));
            tx.send(Item::Record(shared.stamp(Parts {
                kind,
                turn: None,
                call_id: None,
                span: None,
                data,
            })))
            .expect("the runner is listening");
        }
        runner.drain_all();
        // As the loop's `settle` does after every dispatch: Y's snapshot,
        // queued under Y once the sinks were rekeyed, is written to Y.
        runner.deliver_pending();
        runner.finish_all(
            Instant::now()
                .checked_add(Duration::from_secs(1))
                .expect("a second from now"),
        );
        drop(tx);
        let x_file = root.join(SESSION_X.to_string()).join("events.jsonl");
        let y_file = root.join(SESSION_Y.to_string()).join("events.jsonl");
        assert_eq!(
            lines_of(&x_file)
                .iter()
                .map(|record| record.kind)
                .collect::<Vec<_>>(),
            [
                Kind::RunStart,
                Kind::RunEnd,
                Kind::MetricsSnapshot,
                Kind::SessionSwitch
            ],
            "X's run, its snapshot under X, then the switch"
        );
        assert_eq!(
            lines_of(&y_file)
                .iter()
                .map(|record| record.kind)
                .collect::<Vec<_>>(),
            [Kind::RunStart, Kind::RunEnd, Kind::MetricsSnapshot],
            "Y's run and its own snapshot under Y"
        );
    }

    #[test]
    fn a_delivered_notice_is_forgotten_once_no_sink_holds_it() {
        // Three snapshots in a row with nothing else happening: each is
        // queued, delivered and counted once; once no sink holds a notice
        // pending, its number is dropped from the deduplication, so a long run
        // of healthy snapshots leaves the set as small as it began — before,
        // every delivered notice stayed in it for the life of the process.
        let sink = Arc::new(RecordingSink::new("steady"));
        let shared = Arc::new(Shared::new(
            ContentPolicy::with_default_capture(Detail::Full),
            Arc::new(SystemClock::default()),
            65_536,
        ));
        let (tx, rx) = mpsc::sync_channel(8);
        let settings = RunnerSettings {
            redactor: Redactor::new(crate::config::Redaction::Common, 65_536),
            flush_every: u64::MAX,
            snapshot_every: 0,
            reporter: None,
        };
        let mut runner = Runner::new(
            Arc::clone(&shared),
            rx,
            vec![Box::new(SharedSink(Arc::clone(&sink)))],
            settings,
            Hooks::none(),
        );
        for _ in 0..3 {
            runner.snapshot(None);
            runner.deliver_pending();
        }
        assert_eq!(sink.records().len(), 3, "each snapshot delivered once");
        assert!(
            runner.counted_notices.is_empty(),
            "and none kept once delivered: {:?}",
            runner.counted_notices
        );
        drop(tx);
    }

    #[test]
    fn a_run_start_the_queue_turns_away_still_switches_the_sinks() {
        // The queue is one slot deep and the recorder is busy in the sink
        // when a new session's run start is sent: the queue turns it away,
        // though the producer published the session all the same, so the
        // next record is stamped with the new id. No `run.start` reaches the
        // recorder to say so; the record's own envelope does, and the sinks
        // are keyed to the new session before it is written.
        let gate = Arc::new(Gate::default());
        let sink = Arc::new(RecordingSink::with_behaviour(
            "busy",
            Behaviour::Block(Arc::clone(&gate)),
        ));
        let options = TelemetryOptions {
            queue: 1,
            ..on_options()
        };
        let (handle, join) = spawn(options, vec![Box::new(SharedSink(Arc::clone(&sink)))]);
        assert_eq!(
            handle.record(one(Kind::TurnEnd)),
            Recorded::Queued,
            "the first record is taken by the recorder"
        );
        assert!(
            wait_until(Duration::from_secs(5), || sink.batches() == 1),
            "the recorder is busy in the sink"
        );
        assert_eq!(
            handle.record(one(Kind::TurnEnd)),
            Recorded::Queued,
            "the one slot is filled behind it"
        );
        let mut start = one(Kind::RunStart);
        start.data = json!({ "session": SESSION_Y.to_string() });
        assert_eq!(
            handle.record(start),
            Recorded::Skipped,
            "the run start finds the queue full and is turned away"
        );
        assert_eq!(
            handle.session(),
            Some(SESSION_Y),
            "and published the session all the same"
        );
        gate.open();
        assert!(
            wait_until(Duration::from_secs(5), || sink.records().len() == 2),
            "the recorder drains the slot behind the gate"
        );
        assert_eq!(
            handle.record(one(Kind::ToolCall)),
            Recorded::Queued,
            "the new session's first record, stamped Y by the producer"
        );
        assert!(
            wait_until(Duration::from_secs(5), || {
                sink.records()
                    .iter()
                    .any(|record| record.kind == Kind::ToolCall)
            }),
            "the new session's record is written: {:?}",
            sink.records()
        );
        assert_eq!(
            sink.rekey_sessions(),
            vec![SESSION_Y.to_string()],
            "the sinks were keyed to the new session by the record's envelope, no run.start having said it"
        );
        let report = handle.shutdown(Duration::from_secs(5));
        assert!(
            report.flushed,
            "the recorder confirms its figures: {report:?}"
        );
        drop(join);
    }

    #[test]
    fn a_second_session_id_writes_a_session_switch_before_the_rekey() {
        // X adopted, then Y's run start: the switch is the recorder's own
        // notice, delivered before the sinks rekey, so it is the last line
        // of the file being left and names both sessions; Y's file opens
        // with Y's run start.
        let dir = tempfile::tempdir().expect("a tempdir");
        let root = dir.path().join("telemetry");
        let file = FileSinkOptions {
            dir: Some(root.clone()),
            ..FileSinkOptions::new("switch".to_string())
        };
        let sink = FileSink::new(&file, dir.path()).expect("the file sink opens");
        let shared = Arc::new(Shared::new(
            ContentPolicy::with_default_capture(Detail::Full),
            Arc::new(SystemClock::default()),
            65_536,
        ));
        let (tx, rx) = mpsc::sync_channel(8);
        let settings = RunnerSettings {
            redactor: Redactor::new(crate::config::Redaction::Common, 65_536),
            flush_every: u64::MAX,
            snapshot_every: 0,
            reporter: None,
        };
        let mut runner = Runner::new(
            Arc::clone(&shared),
            rx,
            vec![Box::new(sink)],
            settings,
            Hooks::none(),
        );
        let run_start = |session: uuid::Uuid| {
            shared.stamp(Parts {
                kind: Kind::RunStart,
                turn: None,
                call_id: None,
                span: None,
                data: json!({ "session": session.to_string() }),
            })
        };
        tx.send(Item::Record(run_start(SESSION_X)))
            .expect("the runner is listening");
        runner.drain_all();
        tx.send(Item::Record(run_start(SESSION_Y)))
            .expect("the runner is listening");
        runner.drain_all();
        runner.finish_all(
            Instant::now()
                .checked_add(std::time::Duration::from_secs(1))
                .expect("a second from now"),
        );
        drop(tx);
        let x = lines_of(&root.join(SESSION_X.to_string()).join("events.jsonl"));
        let last = x.last().expect("X's file holds records");
        assert_eq!(
            last.kind,
            Kind::SessionSwitch,
            "the switch is the last line of the file being left: {x:?}"
        );
        assert_eq!(
            last.data,
            json!({ "from": SESSION_X, "to": SESSION_Y }),
            "naming both sessions"
        );
        assert_eq!(
            last.session,
            Some(SESSION_X),
            "stamped with the session whose file it lands in"
        );
        let y = lines_of(&root.join(SESSION_Y.to_string()).join("events.jsonl"));
        assert_eq!(
            y.first().map(|record| record.kind),
            Some(Kind::RunStart),
            "Y's file opens with Y's run start: {y:?}"
        );
        assert!(
            y.iter().all(|record| record.kind != Kind::SessionSwitch),
            "and holds no switch of its own"
        );
    }

    #[test]
    fn the_first_adoption_writes_no_switch() {
        // The first session a process adopts comes from no known one; the
        // switch is between two known sessions, and `run.start` says the
        // first on its own.
        let sink = Arc::new(RecordingSink::new("first"));
        let (handle, join) = spawn(on_options(), vec![Box::new(SharedSink(Arc::clone(&sink)))]);
        let _taken = handle.record(run_start_for(SESSION_X));
        assert!(
            wait_until(Duration::from_secs(5), || !sink.records().is_empty()),
            "X is adopted"
        );
        let report = handle.shutdown(Duration::from_secs(5));
        assert!(report.flushed, "{report:?}");
        drop(join);
        assert!(
            sink.records()
                .iter()
                .all(|record| record.kind != Kind::SessionSwitch),
            "no switch on a first adoption: {:?}",
            sink.records()
        );
    }

    #[test]
    fn a_stale_run_start_dispatched_after_a_later_one_never_rolls_the_published_session_back() {
        // The recorder is behind the producers by a whole run. The producer
        // published X as it sent X's run start and Y as it sent Y's, so the
        // handles already stamp Y while X's record still waits in the
        // queue. The recorder's dispatch of that record learns X for the
        // sinks, and must not write X back to the handles: a record stamped
        // in that instant would land in Y's file under X's id.
        let dir = tempfile::tempdir().expect("a tempdir");
        let root = dir.path().join("telemetry");
        let file = FileSinkOptions {
            dir: Some(root.clone()),
            ..FileSinkOptions::new("stale".to_string())
        };
        let sink = FileSink::new(&file, dir.path()).expect("the file sink opens");
        let shared = Arc::new(Shared::new(
            ContentPolicy::with_default_capture(Detail::Full),
            Arc::new(SystemClock::default()),
            65_536,
        ));
        let (tx, rx) = mpsc::sync_channel(8);
        let settings = RunnerSettings {
            redactor: Redactor::new(crate::config::Redaction::Common, 65_536),
            flush_every: u64::MAX,
            snapshot_every: 0,
            reporter: None,
        };
        let mut runner = Runner::new(
            Arc::clone(&shared),
            rx,
            vec![Box::new(sink)],
            settings,
            Hooks::none(),
        );
        // Two sends as the producer makes them, each publishing before it
        // stamps; only X's record is in the queue when the recorder runs.
        shared.set_session(Some(SESSION_X));
        let stale = shared.stamp(Parts {
            kind: Kind::RunStart,
            turn: None,
            call_id: None,
            span: None,
            data: json!({ "session": SESSION_X.to_string() }),
        });
        shared.set_session(Some(SESSION_Y));
        tx.send(Item::Record(stale))
            .expect("the runner is listening");
        runner.drain_all();
        assert_eq!(
            shared.session(),
            Some(SESSION_Y),
            "the published session stays the latest run's: the stale dispatch never rolls it back"
        );
        // Y's own run start follows with its first record, stamped Y by the
        // producer, and the recorder files each under its session.
        for record in [
            shared.stamp(Parts {
                kind: Kind::RunStart,
                turn: None,
                call_id: None,
                span: None,
                data: json!({ "session": SESSION_Y.to_string() }),
            }),
            shared.stamp(Parts {
                kind: Kind::TurnEnd,
                turn: Some(1),
                call_id: None,
                span: None,
                data: json!({}),
            }),
        ] {
            tx.send(Item::Record(record))
                .expect("the runner is listening");
        }
        runner.drain_all();
        runner.finish_all(
            Instant::now()
                .checked_add(std::time::Duration::from_secs(1))
                .expect("a second from now"),
        );
        drop(tx);
        assert_eq!(
            lines_of(&root.join(SESSION_X.to_string()).join("events.jsonl"))
                .iter()
                .map(|record| record.kind)
                .collect::<Vec<_>>(),
            [Kind::RunStart, Kind::SessionSwitch],
            "X's run start was filed under X while the handles stamped Y, and the switch to Y closed that file"
        );
        assert_eq!(
            lines_of(&root.join(SESSION_Y.to_string()).join("events.jsonl"))
                .iter()
                .map(|record| record.kind)
                .collect::<Vec<_>>(),
            [Kind::RunStart, Kind::TurnEnd],
            "and Y's run under Y"
        );
    }

    #[test]
    fn a_turn_end_flushes_without_waiting_for_the_interval() {
        let sink = Arc::new(RecordingSink::new("prompt"));
        let options = TelemetryOptions {
            flush_ms: 10_000,
            ..on_options()
        };
        let (handle, join) = spawn(options, vec![Box::new(SharedSink(Arc::clone(&sink)))]);
        let _taken = handle.record(one(Kind::TurnEnd));
        assert!(
            wait_until(Duration::from_secs(5), || sink.records().len() == 1),
            "and reaches the sink"
        );
        assert!(
            wait_until(Duration::from_secs(2), || sink.flushes() >= 1),
            "the turn's end flushes the sink; ten seconds of interval did not pass"
        );
        assert!(
            handle.shutdown(Duration::from_secs(5)).flushed,
            "the recorder drains"
        );
        if let Some(join) = join {
            join.join().expect("the recorder exits");
        }
    }

    #[test]
    fn a_file_stays_in_sequence_order_when_the_recorder_adds_its_own_records() {
        let dir = tempfile::tempdir().expect("a tempdir");
        let root = dir.path().join("telemetry");
        let file = FileSinkOptions {
            dir: Some(root.clone()),
            ..FileSinkOptions::new("order".to_string())
        };
        let sink = FileSink::new(&file, dir.path()).expect("the file sink opens");
        let (clock, control) = ManualClock::shared();
        let options = TelemetryOptions {
            flush_ms: 1,
            snapshot_secs: 1,
            ..on_options()
        };
        let (handle, join) = Recorder::spawn_for_test(&options, vec![Box::new(sink)], clock, None);
        let _taken = handle.record(Parts {
            kind: Kind::RunStart,
            turn: None,
            call_id: None,
            span: None,
            data: json!({ "session": SESSION_X.to_string() }),
        });
        for _ in 0..5 {
            let _taken = handle.record(one(Kind::TurnEnd));
        }
        assert!(
            wait_until(Duration::from_secs(5), || sink_lines(&root).len() >= 6),
            "the six lines the drain, the report, the notices and the flush wrote"
        );
        control.advance_nanos(2 * NANOS_PER_SEC);
        assert!(
            wait_until(Duration::from_secs(5), || {
                sink_lines(&root)
                    .iter()
                    .any(|record| record.kind == Kind::MetricsSnapshot)
            }),
            "the snapshot lands in the file"
        );
        let seqs: Vec<u64> = sink_lines(&root).iter().map(|record| record.seq).collect();
        assert_eq!(
            seqs,
            (1..=7).collect::<Vec<u64>>(),
            "the notice, stamped last, is written last: the file is in seq order"
        );
        assert!(
            handle.shutdown(Duration::from_secs(5)).flushed,
            "the recorder drains"
        );
        if let Some(join) = join {
            join.join().expect("the recorder exits");
        }
    }

    /// Every events file under `dir`, at any depth.
    fn events_files_under(dir: &std::path::Path) -> Vec<std::path::PathBuf> {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return Vec::new();
        };
        let mut found = Vec::new();
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                found.extend(events_files_under(&path));
            } else if path.file_name().is_some_and(|name| name == EVENTS_FILE) {
                found.push(path);
            }
        }
        found
    }

    fn lines_of(path: &std::path::Path) -> Vec<Record> {
        std::fs::read_to_string(path)
            .expect("the file reads")
            .lines()
            .map(|line| serde_json::from_str::<Record>(line).expect("a line parses"))
            .collect()
    }

    fn sink_lines(root: &std::path::Path) -> Vec<Record> {
        let session_dir = root.join(SESSION_X.to_string());
        if !session_dir.exists() {
            return Vec::new();
        }
        lines_of(&session_dir.join("events.jsonl"))
    }

    /// A sink that holds its first batch until a gate opens, fails it, and keeps every one after.
    ///
    /// A pin opens the gate once the recorder is in the state it wants to see
    /// — mid-retry, or at a finish — and reads what the recorder does with a
    /// failure that lands then.
    struct StumblingSink {
        gate: Arc<Gate>,
        records: Arc<std::sync::Mutex<Vec<Record>>>,
        /// Counted as a batch enters `write_batch`, before the gate.
        ///
        /// The count is how a pin knows the first batch is held in the gate
        /// before it opens it.
        batches: Arc<std::sync::atomic::AtomicUsize>,
        stumbled: std::sync::atomic::AtomicBool,
    }

    impl StumblingSink {
        fn new(
            gate: Arc<Gate>,
            records: Arc<std::sync::Mutex<Vec<Record>>>,
            batches: Arc<std::sync::atomic::AtomicUsize>,
        ) -> Self {
            Self {
                gate,
                records,
                batches,
                stumbled: std::sync::atomic::AtomicBool::new(false),
            }
        }
    }

    impl Sink for StumblingSink {
        fn name(&self) -> &'static str {
            "stumbling"
        }

        fn accepts(&self, _kind: Kind) -> bool {
            true
        }

        fn write_batch(&mut self, records: &[Record]) -> Result<(), SinkError> {
            self.batches
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            self.gate.wait(Duration::from_secs(10));
            if !self
                .stumbled
                .swap(true, std::sync::atomic::Ordering::SeqCst)
            {
                return Err(SinkError::Io("the first batch fails".to_string()));
            }
            self.records
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .extend_from_slice(records);
            Ok(())
        }

        fn flush(&mut self) -> Result<(), SinkError> {
            Ok(())
        }

        fn rekey(&mut self, _session: Option<uuid::Uuid>) -> Result<(), SinkError> {
            Ok(())
        }

        fn finish(&mut self) -> Result<(), SinkError> {
            Ok(())
        }
    }

    #[test]
    fn a_notice_a_failing_sink_stamps_never_precedes_a_queued_record() {
        // The failure notice takes the next sequence number while a
        // producer may still have queued a record behind the failing
        // batch; the queue is drained before the notice is delivered, so
        // the record with the smaller number is written first.
        let gate = Arc::new(Gate::default());
        let records = Arc::new(std::sync::Mutex::new(Vec::new()));
        let batches = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let sink = StumblingSink::new(
            Arc::clone(&gate),
            Arc::clone(&records),
            Arc::clone(&batches),
        );
        let (handle, join) = spawn(on_options(), vec![Box::new(sink)]);
        let _taken = handle.record(one(Kind::TurnStart));
        assert!(
            wait_until(Duration::from_secs(5), || {
                batches.load(std::sync::atomic::Ordering::SeqCst) == 1
            }),
            "the recorder is inside the sink's batch, behind the gate"
        );
        // Queued while the sink is still inside the failing batch: the
        // recorder cannot have drained it yet.
        let _taken = handle.record(one(Kind::TurnEnd));
        std::thread::sleep(Duration::from_millis(50));
        gate.open();
        assert!(
            wait_until(Duration::from_secs(5), || {
                records
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .len()
                    >= 2
            }),
            "the queued record and the failure notice both land"
        );
        let seqs: Vec<u64> = records
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .map(|record| record.seq)
            .collect();
        assert_eq!(
            seqs,
            (2..=3).collect::<Vec<u64>>(),
            "the record queued behind the failing batch is written before the notice it caused"
        );
        assert!(
            handle.shutdown(Duration::from_secs(5)).flushed,
            "the recorder drains"
        );
        if let Some(join) = join {
            join.join().expect("the recorder exits");
        }
    }

    #[test]
    fn a_second_shutdown_during_the_exit_is_answered_with_the_final_report() {
        // Two handles ask the recorder to stop while it is busy; both
        // requests are queued, and both callers are told the truth about
        // the drain: a surplus request is answered too, never left to
        // learn that its reply channel was dropped.
        let gate = Arc::new(Gate::default());
        let sink = Arc::new(RecordingSink::with_behaviour(
            "slow",
            Behaviour::Block(Arc::clone(&gate)),
        ));
        let (handle, join) = spawn(on_options(), vec![Box::new(SharedSink(Arc::clone(&sink)))]);
        let _taken = handle.record(one(Kind::TurnEnd));
        assert!(
            wait_until(Duration::from_secs(5), || sink.batches() == 1),
            "the recorder is inside the sink's batch"
        );
        let probe = handle.clone();
        let (first, second) = (handle.clone(), handle);
        let first = std::thread::spawn(move || first.shutdown(Duration::from_secs(5)));
        let second = std::thread::spawn(move || second.shutdown(Duration::from_secs(5)));
        // Both stop requests are in the queue before the gate opens — the
        // count says so, whatever the scheduler did — and the recorder is
        // still inside the blocked batch, so it cannot have read either.
        // Both reports are one report: the figures are taken once.
        assert!(
            wait_until(Duration::from_secs(5), || probe.stops_queued() == 2),
            "both stops are queued while the recorder is inside the sink"
        );
        gate.open();
        let first = first.join().expect("the first caller returns");
        let second = second.join().expect("the second caller returns");
        assert!(first.flushed, "the first stop is answered: {first:?}");
        assert!(
            second.flushed,
            "the surplus stop is answered too: {second:?}"
        );
        assert_eq!(
            first, second,
            "one report for both callers: the same figures, whatever landed between the replies"
        );
        if let Some(join) = join {
            join.join().expect("the recorder exits");
        }
    }

    #[test]
    fn the_old_sessions_cap_refusals_are_reported_before_a_rekey() {
        // A sink that rekeys starts its cap counter over; the refusals of
        // the session being left are reported first, so they reach a
        // `telemetry.dropped` record instead of vanishing with the reset.
        let dir = tempfile::tempdir().expect("a tempdir");
        let root = dir.path().join("telemetry");
        let file = FileSinkOptions {
            dir: Some(root.clone()),
            max_session_mb: 0,
            ..FileSinkOptions::new("tail".to_string())
        };
        let sink = FileSink::new(&file, dir.path()).expect("the file sink opens");
        let (handle, join) = spawn(on_options(), vec![Box::new(sink)]);
        let _taken = handle.record(Parts {
            kind: Kind::RunStart,
            data: json!({ "session": SESSION_X.to_string() }),
            ..one(Kind::RunStart)
        });
        for _ in 0..3 {
            let _taken = handle.record(one(Kind::ToolCall));
        }
        let _taken = handle.record(Parts {
            kind: Kind::RunStart,
            data: json!({ "session": SESSION_Y.to_string() }),
            ..one(Kind::RunStart)
        });
        assert!(
            handle.shutdown(Duration::from_secs(5)).flushed,
            "the recorder drains"
        );
        if let Some(join) = join {
            join.join().expect("the recorder exits");
        }
        let x = lines_of(&root.join(SESSION_X.to_string()).join("events.jsonl"));
        let y = lines_of(&root.join(SESSION_Y.to_string()).join("events.jsonl"));
        let report = x
            .iter()
            .find(|record| record.kind == Kind::TelemetryDropped)
            .expect("the report is in the session's own file");
        assert_eq!(report.data["session_cap"], json!(3), "{report:?}");
        assert_eq!(
            report.session,
            Some(SESSION_X),
            "stamped with the session it is about"
        );
        assert!(
            y.iter().all(|record| record.kind != Kind::TelemetryDropped),
            "nothing about the session left lands in the next one's file: {y:?}"
        );
    }

    #[test]
    fn a_sink_taken_out_of_the_run_is_said_once_to_the_operator() {
        // A `Disabled` — a failed rotation's re-open — takes the sink out
        // of the run, and the notice naming it has no sink left to land in
        // when it was the only one, as the file sink is in this build. The
        // operator's line is then the only word anywhere: said once, with
        // the error's words scrubbed, and never again for what follows.
        let sink = Arc::new(RecordingSink::with_behaviour(
            "only",
            Behaviour::Disable("cannot re-open events.jsonl after sk-live-0123456789abcdef"),
        ));
        let (said, reporter) = operator_line();
        let (handle, join) = spawn_saying(
            on_options(),
            vec![Box::new(SharedSink(Arc::clone(&sink)))],
            reporter,
        );
        for _ in 0..3 {
            let _taken = handle.record(one(Kind::TurnEnd));
        }
        assert!(
            wait_until(Duration::from_secs(5), || {
                !said
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .is_empty()
            }),
            "the operator hears of it"
        );
        let report = handle.shutdown(Duration::from_secs(5));
        if let Some(join) = join {
            join.join().expect("the recorder exits");
        }
        let said = said
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        assert_eq!(said.len(), 1, "said once, for the three batches: {said:?}");
        assert!(
            said[0].contains("taken out of the run and records no more"),
            "the loss, in the operator's words: {said:?}"
        );
        assert!(
            said[0].contains("[REDACTED:api_key]") && !said[0].contains("sk-live-"),
            "the error's words scrubbed: {said:?}"
        );
        assert_eq!(report.sink_errors, 1, "one failure, then the sink is gone");
        assert!(
            sink.records().is_empty(),
            "and nothing of the run reached it"
        );
    }

    #[test]
    fn a_sink_taken_out_with_the_words_of_an_earlier_failure_is_still_said() {
        // A sink fails a write, then is taken out of the run by a `Disabled`
        // carrying the same words — the same errno from the write and from
        // the rotation's re-open. The text is one the recorder has already
        // said, and the dedupe on it must not swallow the one word that says
        // the sink is gone: the operator hears of the loss, and the healthy
        // sink beside it receives the `disabled` notice.
        let failing = Arc::new(RecordingSink::with_behaviour(
            "failing",
            Behaviour::Fail("No space left on device"),
        ));
        let healthy = Arc::new(RecordingSink::new("healthy"));
        let (said, reporter) = operator_line();
        let (handle, join) = spawn_saying(
            on_options(),
            vec![
                Box::new(SharedSink(Arc::clone(&failing))),
                Box::new(SharedSink(Arc::clone(&healthy))),
            ],
            reporter,
        );
        let _taken = handle.record(one(Kind::TurnEnd));
        // The precondition is the failure's own consequence, read back: the
        // `failed` notice stands in the healthy sink. The batch counter
        // would not do — the sink bumps it before it reads its behaviour,
        // so a wait on it could return before the first write answered,
        // and the `Disable` set below would then answer the first write.
        assert!(
            wait_until(Duration::from_secs(5), || {
                healthy.records().iter().any(|record| {
                    record.kind == Kind::TelemetrySink
                        && record.data["event"] == json!("failed")
                        && record.data["sink"] == json!("failing")
                })
            }),
            "the first write's failure is said beside the failing sink"
        );
        failing.set_behaviour(Behaviour::Disable("No space left on device"));
        let _taken = handle.record(one(Kind::ToolCall));
        assert!(
            wait_until(Duration::from_secs(5), || {
                !said
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .is_empty()
            }),
            "the operator hears of the loss despite the repeated words"
        );
        let report = handle.shutdown(Duration::from_secs(5));
        if let Some(join) = join {
            join.join().expect("the recorder exits");
        }
        let said = said
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        assert_eq!(said.len(), 1, "said once: {said:?}");
        assert!(
            said[0].contains("taken out of the run and records no more"),
            "the loss, in the operator's words: {said:?}"
        );
        let written = healthy.records();
        let notices: Vec<&Record> = written
            .iter()
            .filter(|record| record.kind == Kind::TelemetrySink)
            .collect();
        assert!(
            notices
                .iter()
                .any(|notice| notice.data["event"] == json!("disabled")
                    && notice.data["sink"] == json!("failing")),
            "the healthy sink holds the disabled notice: {notices:?}"
        );
        assert_eq!(
            report.sink_errors, 2,
            "the failure and the taking out are two errors: {report:?}"
        );
    }

    #[test]
    fn a_live_handle_reports_the_options_field_cap_and_a_disabled_one_the_default() {
        // The host sizes its own capture against this figure: a live handle
        // answers the options' own, and a disabled handle the default.
        let options = TelemetryOptions {
            max_field_bytes: 4_096,
            ..on_options()
        };
        let sink = Arc::new(RecordingSink::new("cap"));
        let (handle, join) = spawn(options, vec![Box::new(SharedSink(Arc::clone(&sink)))]);
        assert_eq!(
            handle.max_field_bytes(),
            4_096,
            "the options' figure on a live handle"
        );
        let _report = handle.shutdown(Duration::from_secs(5));
        drop(join);
        let disabled = TelemetryHandle::disabled();
        assert!(!disabled.is_on(), "the disabled handle");
        assert_eq!(
            disabled.max_field_bytes(),
            crate::config::DEFAULT_MAX_FIELD_BYTES,
            "the default on a disabled one"
        );
    }

    #[test]
    fn totals_count_every_record_by_kind_once_whatever_the_sinks() {
        // Two healthy sinks and one that fails: a record counts once by
        // kind however many sinks took it, the failure's own notice is a
        // self record the totals leave out, and `queued` is the producers'
        // figure — so the per-kind numbers can be checked against a file.
        let first = Arc::new(RecordingSink::new("first"));
        let second = Arc::new(RecordingSink::new("second"));
        let failing = Arc::new(RecordingSink::with_behaviour(
            "failing",
            Behaviour::Fail("no room"),
        ));
        let (handle, join) = spawn(
            on_options(),
            vec![
                Box::new(SharedSink(Arc::clone(&first))),
                Box::new(SharedSink(Arc::clone(&second))),
                Box::new(SharedSink(Arc::clone(&failing))),
            ],
        );
        for _ in 0..3 {
            let _taken = handle.record(one(Kind::TurnEnd));
        }
        let _taken = handle.record(one(Kind::RunEnd));
        assert!(
            wait_until(Duration::from_secs(5), || {
                first
                    .records()
                    .iter()
                    .any(|record| record.kind == Kind::TelemetrySink)
            }),
            "the failure is said beside the healthy sinks, after every record"
        );
        let totals = handle.totals();
        assert_eq!(
            totals.by_kind,
            BTreeMap::from([("turn.end", 3), ("run.end", 1)]),
            "each record once by kind, the notice left out: {:?}",
            totals.by_kind
        );
        assert_eq!(totals.queued, 4, "the producers' figure");
        assert!(
            totals.sink_errors >= 1,
            "the failure is counted: {totals:?}"
        );
        assert!(
            totals.elapsed_ms < 60_000,
            "the elapsed time reads as a duration: {totals:?}"
        );
        let report = handle.shutdown(Duration::from_secs(5));
        assert!(report.flushed, "{report:?}");
        drop(join);
    }

    #[test]
    fn a_normal_close_is_the_last_record_with_the_files_figures() {
        // A run over the file sink, stopped the way a run that ends on its
        // own is: the close is written after the drain, so it is the file's
        // last line, under the session's id, and its per-kind figures are
        // the file's own counts — the close itself left out.
        let dir = tempfile::tempdir().expect("a tempdir");
        let root = dir.path().join("telemetry");
        let file = FileSinkOptions {
            dir: Some(root.clone()),
            ..FileSinkOptions::new("close".to_string())
        };
        let sink = FileSink::new(&file, dir.path()).expect("the file sink opens");
        let (handle, join) = spawn(on_options(), vec![Box::new(sink)]);
        let _taken = handle.record(run_start_for(SESSION_X));
        for _ in 0..3 {
            let _taken = handle.record(one(Kind::TurnEnd));
        }
        let x_file = root.join(SESSION_X.to_string()).join("events.jsonl");
        assert!(
            wait_until(Duration::from_secs(5), || x_file.is_file()),
            "X is adopted"
        );
        let report = handle.shutdown_closing(Duration::from_secs(5), Closing::Normal);
        assert!(
            report.flushed,
            "the recorder confirms its figures: {report:?}"
        );
        if let Some(join) = join {
            join.join().expect("the recorder exits");
        }
        let lines = lines_of(&x_file);
        let (last, body) = lines.split_last().expect("the file holds records");
        assert_eq!(
            last.kind,
            Kind::SessionClose,
            "the close is last: {lines:?}"
        );
        assert_eq!(
            last.session,
            Some(SESSION_X),
            "in the session's file, under its id"
        );
        assert_eq!(last.data["exit"], json!("normal"), "{}", last.data);
        assert_eq!(last.data["queued"], json!(4), "the producers' four records");
        let mut counted: BTreeMap<String, u64> = BTreeMap::new();
        for record in body {
            if Shared::is_self(record.kind) {
                continue;
            }
            let name = record.kind.name().to_string();
            let count = counted.entry(name).or_insert(0);
            *count = count.saturating_add(1);
        }
        let by_kind: BTreeMap<String, u64> =
            serde_json::from_value(last.data["by_kind"].clone()).expect("by_kind is an object");
        assert_eq!(
            by_kind, counted,
            "the close carries the file's own counts: {lines:?}"
        );
    }

    #[test]
    fn a_forced_close_leaves_ahead_of_every_record_not_yet_dispatched() {
        // The sink is busy with the first record when the forced stop
        // arrives, and one more record queues behind the stop: the close is
        // written the moment the stop is seen, so the sink's order is the
        // record in flight, the close, the late record. The caller's bound
        // is spent while the sink is still busy, so it reads `flushed:
        // false` — the close is the recorder's promise, not the caller's.
        let gate = Arc::new(Gate::default());
        let sink = Arc::new(RecordingSink::with_behaviour(
            "busy",
            Behaviour::Block(Arc::clone(&gate)),
        ));
        let (handle, join) = spawn(on_options(), vec![Box::new(SharedSink(Arc::clone(&sink)))]);
        let _taken = handle.record(run_start_for(SESSION_X));
        assert!(
            wait_until(Duration::from_secs(5), || sink.batches() == 1),
            "the recorder is busy with the first record"
        );
        let report = handle.shutdown_closing(Duration::from_millis(200), Closing::Forced);
        assert!(
            !report.flushed,
            "the bound is spent while the sink is busy: {report:?}"
        );
        let _taken = handle.record(one(Kind::ToolCall));
        gate.open();
        if let Some(join) = join {
            join.join().expect("the recorder exits");
        }
        let kinds: Vec<Kind> = sink.records().iter().map(|record| record.kind).collect();
        assert_eq!(
            kinds,
            [Kind::RunStart, Kind::SessionClose, Kind::ToolCall],
            "the record in flight, the close, the late record"
        );
        let close = &sink.records()[1];
        assert_eq!(close.data["exit"], json!("forced"), "{}", close.data);
        assert_eq!(
            close.data["queued"],
            json!(2),
            "both records were queued before the stop was seen: {}",
            close.data
        );
        assert_eq!(
            close.data["by_kind"],
            json!({ "run.start": 1 }),
            "and only the first had reached a sink: {}",
            close.data
        );
    }

    #[test]
    fn a_second_close_request_writes_no_second_close() {
        // Two handles stop the recorder at once, the sink too busy to let
        // either finish: both are answered with the final report once it
        // is done, and one close is written — the first request's. A second
        // caller after the recorder has exited is a different case, and
        // reads the report a gone recorder gives.
        let gate = Arc::new(Gate::default());
        let sink = Arc::new(RecordingSink::with_behaviour(
            "one",
            Behaviour::Block(Arc::clone(&gate)),
        ));
        let (handle, join) = spawn(on_options(), vec![Box::new(SharedSink(Arc::clone(&sink)))]);
        let other = handle.clone();
        let _taken = handle.record(one(Kind::TurnEnd));
        assert!(
            wait_until(Duration::from_secs(5), || sink.batches() == 1),
            "the sink is busy"
        );
        let late = std::thread::spawn(move || {
            other.shutdown_closing(Duration::from_secs(10), Closing::Normal)
        });
        assert!(
            wait_until(Duration::from_secs(5), || handle.stops_queued() == 1),
            "the late caller's stop is queued while the sink is busy"
        );
        let first = handle.shutdown_closing(Duration::from_millis(100), Closing::Normal);
        assert!(
            !first.flushed,
            "the bound is spent while the sink is busy: {first:?}"
        );
        gate.open();
        let second = late.join().expect("the second caller's thread");
        assert!(second.flushed, "answered with the final report: {second:?}");
        drop(join);
        let closes = sink
            .records()
            .iter()
            .filter(|record| record.kind == Kind::SessionClose)
            .count();
        assert_eq!(
            closes,
            1,
            "one close, however many callers: {:?}",
            sink.records()
        );
    }

    #[test]
    fn a_disabled_handle_closes_nothing() {
        let report =
            TelemetryHandle::disabled().shutdown_closing(Duration::from_secs(1), Closing::Normal);
        assert_eq!(
            report,
            ShutdownReport::default(),
            "the disabled report, nothing written"
        );
    }

    #[test]
    fn the_self_kinds_are_the_recorders_own_four() {
        // The totals leave out the recorder's own records: the two
        // `telemetry.*` notices, the snapshot, and the close. Every other
        // kind counts, the relay's and the session's own among them.
        for kind in [
            Kind::TelemetryDropped,
            Kind::TelemetrySink,
            Kind::MetricsSnapshot,
            Kind::SessionClose,
        ] {
            assert!(Shared::is_self(kind), "{kind:?} is a self record");
        }
        let others = Kind::ALL
            .iter()
            .copied()
            .filter(|kind| !Shared::is_self(*kind))
            .count();
        assert_eq!(others, Kind::ALL.len() - 4, "and only those four");
        assert!(
            !Shared::is_self(Kind::SessionOpen) && !Shared::is_self(Kind::SessionSwitch),
            "the envelope's other records are the run's"
        );
    }

    #[test]
    fn a_rekey_a_sink_could_not_make_is_retried_until_it_succeeds_and_said_once() {
        // A sink that cannot key to its session on its first two tries
        // keeps the rekey owed: the recorder asks again on its ticks until
        // it takes, each failed attempt is counted like the first, the
        // notice about it is one for one error text, and the operator
        // hears of it once.
        let sink = Arc::new(RecordingSink::failing_rekey(
            "flaky",
            &["disk busy", "disk busy"],
        ));
        let (said, reporter) = operator_line();
        let (handle, join) = spawn_saying(
            on_options(),
            vec![Box::new(SharedSink(Arc::clone(&sink)))],
            reporter,
        );
        let _taken = handle.record(Parts {
            kind: Kind::RunStart,
            data: json!({ "session": SESSION_X.to_string() }),
            ..one(Kind::RunStart)
        });
        let _taken = handle.record(one(Kind::TurnEnd));
        assert!(
            wait_until(Duration::from_secs(5), || sink.rekeys() == 1),
            "the recorder keeps asking until the rekey takes"
        );
        assert!(
            handle.shutdown(Duration::from_secs(5)).flushed,
            "the recorder drains"
        );
        if let Some(join) = join {
            join.join().expect("the recorder exits");
        }
        assert_eq!(
            sink.rekey_calls() - sink.rekeys(),
            2,
            "two refusals, no more"
        );
        let notices = sink
            .records()
            .iter()
            .filter(|record| record.kind == Kind::TelemetrySink)
            .count();
        assert_eq!(notices, 1, "one notice for one error text");
        let said = said.lock().unwrap();
        assert_eq!(said.len(), 1, "said once: {said:?}");
        assert!(
            said[0].contains("flaky") && said[0].contains("disk busy"),
            "{said:?}"
        );
    }

    #[test]
    fn a_failed_adoption_is_retried_until_the_run_lands_in_the_session_file() {
        // The session's live file cannot be opened at first — a directory
        // sits where the file goes — so the first adoption fails and the
        // run's records stage under `pending/`. The recorder keeps asking;
        // once the way is clear the retry adopts the staging file, and
        // every record of the run is in the session's file after all.
        let dir = tempfile::tempdir().expect("a tempdir");
        let root = dir.path().join("telemetry");
        let session_dir = root.join(SESSION_X.to_string());
        crate::private_file::create_private_dir_all(&session_dir).expect("the session directory");
        let in_the_way = session_dir.join("events.jsonl");
        std::fs::create_dir_all(&in_the_way).expect("a directory where the file goes");
        let file = FileSinkOptions {
            dir: Some(root.clone()),
            ..FileSinkOptions::new("retry".to_string())
        };
        let sink = FileSink::new(&file, dir.path()).expect("the file sink opens");
        let (said, reporter) = operator_line();
        let (handle, join) = spawn_saying(on_options(), vec![Box::new(sink)], reporter);
        let _taken = handle.record(Parts {
            kind: Kind::RunStart,
            data: json!({ "session": SESSION_X.to_string() }),
            ..one(Kind::RunStart)
        });
        let _taken = handle.record(one(Kind::TurnEnd));
        assert!(
            wait_until(Duration::from_secs(5), || !said.lock().unwrap().is_empty()),
            "the failure is said to the operator"
        );
        assert!(
            root.join("pending")
                .join("retry")
                .join("events.jsonl")
                .is_file(),
            "the run stages under pending/ meanwhile"
        );
        std::fs::remove_dir(&in_the_way).expect("the way cleared");
        assert!(
            wait_until(Duration::from_secs(5), || in_the_way.is_file()),
            "the retry adopts the staging file"
        );
        assert!(
            handle.shutdown(Duration::from_secs(5)).flushed,
            "the recorder drains"
        );
        if let Some(join) = join {
            join.join().expect("the recorder exits");
        }
        let kinds: Vec<Kind> = lines_of(&in_the_way)
            .iter()
            .map(|record| record.kind)
            .collect();
        assert!(
            kinds.contains(&Kind::RunStart) && kinds.contains(&Kind::TurnEnd),
            "every record of the run, in the session's file: {kinds:?}"
        );
        assert!(
            !root.join("pending").join("retry").exists(),
            "nothing left under pending/"
        );
        assert_eq!(said.lock().unwrap().len(), 1, "said once");
    }

    #[test]
    fn a_rolled_back_adoption_stages_the_unnamed_records_after_it_for_the_next_session() {
        // A resumed session Y is adopted ahead of its build, and the build's
        // records name Y: the sink files them under Y. The resume does not
        // commit. The host returns to no session, and the boundary it sends
        // stands in the queue behind Y's records: read, it leaves Y's file
        // whole and stages afresh, so the records stamped with none that
        // follow land in a fresh staging file — not in the file of the
        // session that was not resumed — until a run names X, which adopts
        // them into X's file with its own.
        let dir = tempfile::tempdir().expect("a tempdir");
        let root = dir.path().join("telemetry");
        let file = FileSinkOptions {
            dir: Some(root.clone()),
            ..FileSinkOptions::new("rollback".to_string())
        };
        let sink = FileSink::new(&file, dir.path()).expect("the file sink opens");
        let (handle, join) = spawn_saying(on_options(), vec![Box::new(sink)], None);
        handle.adopt_session(SESSION_Y);
        let _taken = handle.record(one(Kind::RunStart));
        let _taken = handle.record(one(Kind::ToolResult));
        handle.unadopt_session();
        let _taken = handle.record(one(Kind::TurnEnd));
        let _taken = handle.record(run_start_for(SESSION_X));
        let _taken = handle.record(one(Kind::TurnEnd));
        assert!(
            handle.shutdown(Duration::from_secs(5)).flushed,
            "the recorder drains"
        );
        if let Some(join) = join {
            join.join().expect("the recorder exits");
        }
        let kinds = |session: Uuid| -> Vec<Kind> {
            lines_of(&root.join(session.to_string()).join("events.jsonl"))
                .iter()
                .map(|record| record.kind)
                .collect()
        };
        assert_eq!(
            kinds(SESSION_Y),
            [Kind::RunStart, Kind::ToolResult],
            "Y's file holds the build's records, and no record stamped with none"
        );
        assert_eq!(
            kinds(SESSION_X),
            [Kind::TurnEnd, Kind::RunStart, Kind::TurnEnd],
            "the unnamed record, then X's run, in X's file"
        );
        assert!(
            !root.join("pending").join("rollback.1").exists(),
            "the fresh staging file went into X's file with them"
        );
    }

    /// The kinds of a telemetry file's records, in file order.
    fn kinds_of(path: &std::path::Path) -> Vec<Kind> {
        lines_of(path).iter().map(|record| record.kind).collect()
    }

    #[test]
    fn a_sink_that_owes_its_return_holds_the_unnamed_records_until_it_lands() {
        // The rollback's return fails at first — a file sits where the
        // staging directory goes — so the file sink keeps the abandoned
        // session's file and owes the return. The unnamed record behind the
        // rollback is held for the sink, not written into that file. The way
        // cleared, the retry succeeds and the held record lands in the fresh
        // staging file; a run then names X, and the staging file goes into
        // X's file with it. Y's file holds nothing stamped with none.
        let dir = tempfile::tempdir().expect("a tempdir");
        let root = dir.path().join("telemetry");
        let file = FileSinkOptions {
            dir: Some(root.clone()),
            ..FileSinkOptions::new("owed".to_string())
        };
        let sink = FileSink::new(&file, dir.path()).expect("the file sink opens");
        let (handle, join) = spawn_saying(on_options(), vec![Box::new(sink)], None);
        handle.adopt_session(SESSION_Y);
        let _taken = handle.record(one(Kind::RunStart));
        let y_file = root.join(SESSION_Y.to_string()).join("events.jsonl");
        assert!(
            wait_until(Duration::from_secs(5), || y_file.is_file()),
            "Y's file is adopted, and pending/ stands empty"
        );
        std::fs::remove_dir(root.join("pending")).expect("the empty pending directory goes");
        std::fs::write(root.join("pending"), b"not a directory")
            .expect("a file where the staging directory goes");
        handle.unadopt_session();
        let _taken = handle.record(one(Kind::TurnEnd));
        assert!(
            wait_until(Duration::from_secs(5), || handle.sink_errors() > 0),
            "the failed return is counted as the sink's failure"
        );
        std::fs::remove_file(root.join("pending")).expect("the way cleared");
        let staged = root.join("pending").join("owed.1").join("events.jsonl");
        assert!(
            wait_until(Duration::from_secs(5), || staged.is_file()
                && kinds_of(&staged).contains(&Kind::TurnEnd)),
            "the retry's fresh staging file holds the held record"
        );
        let _taken = handle.record(run_start_for(SESSION_X));
        let _taken = handle.record(one(Kind::TurnEnd));
        assert!(
            handle.shutdown(Duration::from_secs(5)).flushed,
            "the recorder drains"
        );
        if let Some(join) = join {
            join.join().expect("the recorder exits");
        }
        assert_eq!(
            kinds_of(&y_file),
            [Kind::RunStart],
            "Y's file holds nothing stamped with none"
        );
        let x_records = lines_of(&root.join(SESSION_X.to_string()).join("events.jsonl"));
        let runs: Vec<Kind> = x_records
            .iter()
            .map(|record| record.kind)
            .filter(|kind| matches!(kind, Kind::TurnEnd | Kind::RunStart))
            .collect();
        assert_eq!(
            runs,
            [Kind::TurnEnd, Kind::RunStart, Kind::TurnEnd],
            "the held record, then X's run, in X's file: {x_records:?}"
        );
        let held = x_records
            .iter()
            .find(|record| record.kind == Kind::TurnEnd)
            .expect("the held record is in X's file");
        assert!(
            held.session.is_none(),
            "the held record keeps the session its producer stamped: {:?}",
            held.session
        );
    }

    /// A sink that notes the session it was keyed to as each batch reaches it, and holds chosen writes on gates.
    ///
    /// The key at the write is what a rollback's ordering is about: a record
    /// written while the sink still keys to the abandoned session lands in
    /// that session's file. The log pairs each record's sequence with the key
    /// it was written under, and the write at each held index waits on its
    /// gate, so a test can stop the recorder mid-drain at a chosen batch and
    /// act while the queue has a slot free.
    struct KeyingSink {
        key: Mutex<Option<Uuid>>,
        log: Mutex<Vec<(Option<Uuid>, u64)>>,
        holds: Vec<(usize, Arc<Gate>)>,
        writes: Mutex<usize>,
    }

    impl KeyingSink {
        /// A sink holding the writes at the `held` indices, each on a gate of its own.
        fn over(held: &[usize]) -> Self {
            Self {
                key: Mutex::new(None),
                log: Mutex::new(Vec::new()),
                holds: held
                    .iter()
                    .map(|&at| (at, Arc::new(Gate::default())))
                    .collect(),
                writes: Mutex::new(0),
            }
        }

        /// How many writes have reached the sink, the held ones included.
        fn writes(&self) -> usize {
            *self
                .writes
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
        }

        /// The session the sink is keyed to.
        fn key(&self) -> Option<Uuid> {
            *self
                .key
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
        }

        /// Let the write held at index `at` through.
        fn release(&self, at: usize) {
            let (_, gate) = self
                .holds
                .iter()
                .find(|(held, _)| *held == at)
                .expect("a held write");
            gate.open();
        }

        /// The sequence numbers written under `key`, in the order they reached the sink.
        fn written_under(&self, key: Option<Uuid>) -> Vec<u64> {
            self.log
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .iter()
                .filter(|(under, _)| *under == key)
                .map(|(_, seq)| *seq)
                .collect()
        }
    }

    impl Sink for Arc<KeyingSink> {
        fn name(&self) -> &'static str {
            "keying"
        }

        fn accepts(&self, _kind: Kind) -> bool {
            true
        }

        fn write_batch(&mut self, records: &[Record]) -> Result<(), SinkError> {
            let index = {
                let mut writes = self
                    .writes
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                let index = *writes;
                *writes = writes.saturating_add(1);
                index
            };
            if let Some((_, gate)) = self.holds.iter().find(|(held, _)| *held == index) {
                gate.wait(Duration::from_secs(10));
            }
            let key = *self
                .key
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            self.log
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .extend(records.iter().map(|record| (key, record.seq)));
            Ok(())
        }

        fn flush(&mut self) -> Result<(), SinkError> {
            Ok(())
        }

        fn rekey(&mut self, session: Option<Uuid>) -> Result<(), SinkError> {
            *self
                .key
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = session;
            Ok(())
        }

        fn finish(&mut self) -> Result<(), SinkError> {
            Ok(())
        }
    }

    #[test]
    fn a_rollback_behind_a_full_queue_stays_ahead_of_the_records_stamped_after_it() {
        // A one-slot queue, a healthy file sink beside a sink that holds its
        // second and third writes. The resumed session's records fill the
        // queue while the recorder is held in the second write, and the
        // rollback finds it full: it takes the slot kept for the control
        // items, behind the record. The drain then takes that record and is
        // held in its write, the queue's slot free — and a record stamped
        // with none is sent into it. It cannot get ahead of the rollback:
        // the recorder holds the item, or the item stands in the queue, and
        // either way it is acted on first — the record is written under no
        // session, into a fresh staging file, while Y's file receives no
        // record after the rollback.
        let dir = tempfile::tempdir().expect("a tempdir");
        let root = dir.path().join("telemetry");
        let file = FileSinkOptions {
            dir: Some(root.clone()),
            ..FileSinkOptions::new("reserve".to_string())
        };
        let sink = FileSink::new(&file, dir.path()).expect("the file sink opens");
        let held = Arc::new(KeyingSink::over(&[1, 2]));
        let options = TelemetryOptions {
            queue: 1,
            ..on_options()
        };
        let (handle, join) = spawn_saying(
            options,
            vec![Box::new(sink), Box::new(Arc::clone(&held))],
            None,
        );
        handle.adopt_session(SESSION_Y);
        assert!(
            wait_until(Duration::from_secs(5), || {
                let _taken = handle.record(one(Kind::ToolResult));
                held.writes() >= 2
            }),
            "records of Y reach the sinks until the recorder is held in its second write"
        );
        while handle.record(one(Kind::ToolResult)) == Recorded::Queued {}
        handle.unadopt_session();
        held.release(1);
        assert!(
            wait_until(Duration::from_secs(5), || held.writes() >= 3),
            "the drain takes the record behind, and is held in its third write, the slot free"
        );
        let ahead = handle
            .record_seq(one(Kind::TurnEnd))
            .expect("the send during the third write is taken");
        held.release(2);
        let staged = root.join("pending").join("reserve.1").join("events.jsonl");
        assert!(
            wait_until(Duration::from_secs(5), || {
                staged.is_file() && lines_of(&staged).iter().any(|record| record.seq == ahead)
            }),
            "the rollback read, the record sent during the third write lands in the staging file"
        );
        assert!(
            handle.shutdown(Duration::from_secs(5)).flushed,
            "the recorder drains"
        );
        if let Some(join) = join {
            join.join().expect("the recorder exits");
        }
        let y_records = lines_of(&root.join(SESSION_Y.to_string()).join("events.jsonl"));
        assert!(
            y_records.iter().all(|record| record.seq != ahead),
            "Y's file receives no record after the rollback: {y_records:?}"
        );
        assert!(
            held.written_under(Some(SESSION_Y))
                .iter()
                .all(|seq| *seq != ahead),
            "and none of it was written under the session that was not resumed"
        );
    }

    #[test]
    fn a_previous_session_put_back_after_a_failed_resume_takes_the_close_not_the_resumed_one() {
        // X's run is over; Y is adopted ahead of a resume whose build leaves
        // one record. The resume does not commit, and the host puts X back.
        // The switch is the recorder's too, in order: the notice of it lands
        // in Y's file, the sinks return to X, and the quit's close lands in
        // X's file — not in the file of the session that was not resumed.
        let dir = tempfile::tempdir().expect("a tempdir");
        let root = dir.path().join("telemetry");
        let file = FileSinkOptions {
            dir: Some(root.clone()),
            ..FileSinkOptions::new("restore".to_string())
        };
        let sink = FileSink::new(&file, dir.path()).expect("the file sink opens");
        let (handle, join) = spawn_saying(on_options(), vec![Box::new(sink)], None);
        handle.adopt_session(SESSION_X);
        let _taken = handle.record(one(Kind::RunStart));
        let _taken = handle.record(one(Kind::RunEnd));
        handle.adopt_session(SESSION_Y);
        let _taken = handle.record(one(Kind::RunStart));
        handle.adopt_session(SESSION_X);
        assert!(
            handle
                .shutdown_closing(Duration::from_secs(5), Closing::Normal)
                .flushed,
            "the recorder drains"
        );
        if let Some(join) = join {
            join.join().expect("the recorder exits");
        }
        let y_kinds = kinds_of(&root.join(SESSION_Y.to_string()).join("events.jsonl"));
        assert_eq!(
            y_kinds,
            [Kind::RunStart, Kind::SessionSwitch],
            "Y's file holds the build's record and the notice of leaving it, and no close"
        );
        let x_kinds = kinds_of(&root.join(SESSION_X.to_string()).join("events.jsonl"));
        assert_eq!(
            x_kinds.last(),
            Some(&Kind::SessionClose),
            "the close lands in X's file, the session the host is on: {x_kinds:?}"
        );
    }

    #[test]
    fn a_session_item_read_after_the_finish_is_dropped_and_no_sink_is_asked_anything() {
        // A session item lands in the queue while the sinks finish, and the
        // exit's drain reads it after their last call: it is dropped — the
        // sinks are asked for nothing once they have finished — and nothing
        // of it is left for a later drain.
        let sink = Arc::new(RecordingSink::new("finished"));
        let (mut runner, tx) = runner_with_queue(Arc::clone(&sink));
        tx.send(Item::Session(SessionItem(None)))
            .expect("queued while the sinks finish");
        drop(tx);
        runner.book_the_late();
        assert_eq!(sink.rekeys(), 0, "no sink call after the finish");
        assert!(
            runner.rx.try_recv().is_err(),
            "the item is consumed, not left for a later drain"
        );
    }

    #[test]
    fn a_sessions_pending_snapshot_is_written_before_the_sinks_return_to_staging() {
        // A run ends and the rollback's item follows in the same drain: the
        // run's snapshot is queued for the sink while it still keys to the
        // session. The return delivers what is pending first, so the healthy
        // sink writes the snapshot into its session's file, and nothing of it
        // is booked undelivered.
        let sink = Arc::new(RecordingSink::new("healthy"));
        let mut runner = runner_over(Arc::clone(&sink));
        let mut snapshot = crate::test_support::record(7, Kind::MetricsSnapshot);
        snapshot.session = Some(SESSION_Y);
        runner.sinks[0].pending = vec![snapshot];
        runner.sinks[0].keyed = Some(SESSION_Y);
        runner.session = Some(SESSION_Y);
        runner.switch_to(SessionItem(None));
        runner.deliver_pending();
        assert_eq!(
            sink.records()
                .iter()
                .filter(|record| record.kind == Kind::MetricsSnapshot)
                .count(),
            1,
            "the snapshot was written into Y's file before the return"
        );
        assert_eq!(
            runner.shared.dropped(),
            0,
            "and nothing of it was booked undelivered"
        );
    }

    #[test]
    fn a_restore_the_control_slot_refused_is_kept_and_applied_before_the_close() {
        // A one-slot queue, and the recorder held in its first write. Y is
        // adopted ahead of a resume and a record fills the record slot: the
        // queue holds both when the resume fails and the host puts X back.
        // The control slot is taken, and the restore is refused — kept
        // owed, not dropped. The recorder applies Y's item once it is read,
        // then the owed X once the queue stands empty, and the quit's close
        // lands in X's file. Before, the refused word was dropped, and the
        // close was filed under Y.
        let dir = tempfile::tempdir().expect("a tempdir");
        let root = dir.path().join("telemetry");
        let file = FileSinkOptions {
            dir: Some(root.clone()),
            ..FileSinkOptions::new("slot".to_string())
        };
        let sink = FileSink::new(&file, dir.path()).expect("the file sink opens");
        let held = Arc::new(KeyingSink::over(&[0]));
        let options = TelemetryOptions {
            queue: 1,
            ..on_options()
        };
        let (handle, join) = spawn_saying(
            options,
            vec![Box::new(sink), Box::new(Arc::clone(&held))],
            None,
        );
        handle.adopt_session(SESSION_X);
        assert!(
            wait_until(Duration::from_secs(5), || handle
                .record(one(Kind::RunStart))
                == Recorded::Queued),
            "X's run start is taken once its item is read"
        );
        assert!(
            wait_until(Duration::from_secs(5), || held.writes() >= 1),
            "and the recorder is held in its write"
        );
        let _taken = handle.record(one(Kind::ToolResult));
        handle.adopt_session(SESSION_Y);
        handle.adopt_session(SESSION_X);
        held.release(0);
        assert!(
            handle
                .shutdown_closing(Duration::from_secs(5), Closing::Normal)
                .flushed,
            "the recorder drains"
        );
        if let Some(join) = join {
            join.join().expect("the recorder exits");
        }
        let x = kinds_of(&root.join(SESSION_X.to_string()).join("events.jsonl"));
        assert_eq!(
            x.last(),
            Some(&Kind::SessionClose),
            "the close lands in X's file, the session the host is on: {x:?}"
        );
        let y = root.join(SESSION_Y.to_string()).join("events.jsonl");
        assert!(
            !y.is_file() || !kinds_of(&y).contains(&Kind::SessionClose),
            "and never in the file of the session that was not resumed"
        );
    }

    /// The sink that owes Y its rekey on an unnamed staging file, with a Y
    /// record held for the retry: the recorder over a real file sink and a
    /// witness, the staging directory obstructed as a disk that cannot be
    /// looked up would be.
    ///
    /// Answers the runner and the witness, with the sink's state asserted on
    /// the way: Y's first adoption fails on its taken place, the return sets
    /// that staging aside as Y's orphan, and the second adoption fails on
    /// the orphan's lookup under the obstruction.
    fn sink_owing_y_over_an_unnamed_file(
        dir: &std::path::Path,
        root: &std::path::Path,
    ) -> (
        Runner,
        Arc<RecordingSink>,
        std::path::PathBuf,
        std::path::PathBuf,
    ) {
        let file = FileSinkOptions {
            dir: Some(root.to_path_buf()),
            ..FileSinkOptions::new("held".to_string())
        };
        let sink = FileSink::new(&file, dir).expect("the file sink opens");
        let witness = Arc::new(RecordingSink::new("witness"));
        let (mut runner, _tx) = runner_with_queue_over(vec![
            Box::new(sink),
            Box::new(SharedSink(Arc::clone(&witness))),
        ]);
        std::fs::write(root.join(SESSION_Y.to_string()), b"not a directory")
            .expect("Y's place is taken");
        runner.switch_to(SessionItem(Some(SESSION_Y)));
        assert_eq!(
            runner.sinks[0].needs_rekey,
            Some(SESSION_Y),
            "the first adoption fails, and the sink owes Y"
        );
        runner.switch_to(SessionItem(None));
        assert_eq!(
            runner.sinks[0].needs_rekey, None,
            "the return clears the debt and sets Y's staging aside as the orphan"
        );
        let pending = root.join(PENDING_DIR);
        let aside = root.join("pending-aside");
        std::fs::rename(&pending, &aside).expect("the staging directory stands aside");
        std::fs::write(&pending, b"not a directory").expect("and a file takes its place");
        runner.switch_to(SessionItem(Some(SESSION_Y)));
        assert_eq!(
            runner.sinks[0].needs_rekey,
            Some(SESSION_Y),
            "the orphan's lookup fails, and the sink owes Y on the unnamed file"
        );
        (runner, witness, pending, aside)
    }

    #[test]
    fn a_record_for_a_session_whose_rekey_is_owed_is_held_not_written_into_the_staging_file() {
        // A Y record dispatched while the sink owes Y its rekey on an
        // unnamed staging file is held for the retry, written nowhere — not
        // through the unnamed handle, which a later adoption would carry
        // into another session's file; the held list is bounded as any
        // pending list is, the oldest past the bound booked. Z adopted once
        // the obstruction is lifted, the held records are booked undelivered,
        // and Z's file holds none of them. Before, the record went through
        // the unnamed handle and Z's file took it.
        let dir = tempfile::tempdir().expect("a tempdir");
        let root = dir.path().join("telemetry");
        let (mut runner, witness, pending, aside) =
            sink_owing_y_over_an_unnamed_file(dir.path(), &root);
        let mut held = crate::test_support::record(5, Kind::TurnEnd);
        held.session = Some(SESSION_Y);
        let mut batch = vec![held];
        runner.dispatch(&mut batch);
        assert!(
            witness.records().iter().any(|record| record.seq == 5),
            "the witness wrote the batch, so the dispatch was made"
        );
        assert!(
            runner.sinks[0].pending.iter().any(|record| record.seq == 5),
            "and the file sink holds the record for the retry"
        );
        for path in events_files_under(&aside) {
            assert!(
                lines_of(&path).iter().all(|record| record.seq != 5),
                "no staging file holds it: {}",
                path.display()
            );
        }
        let mut many: Vec<Record> = (6_u64..76)
            .map(|seq| {
                let mut record = crate::test_support::record(seq, Kind::TurnEnd);
                record.session = Some(SESSION_Y);
                record
            })
            .collect();
        runner.dispatch(&mut many);
        assert_eq!(
            runner.sinks[0].pending.len(),
            MAX_PENDING_NOTICES,
            "the held list is bounded as any pending list is"
        );
        assert_eq!(
            runner.shared.dropped(),
            7,
            "and the oldest past the bound are booked as they are evicted"
        );
        assert!(
            runner.sinks[0]
                .pending
                .iter()
                .all(|record| record.seq >= 12),
            "the oldest seven gone, the rest in order: {:?}",
            runner.sinks[0]
                .pending
                .iter()
                .map(|record| record.seq)
                .collect::<Vec<_>>()
        );
        std::fs::remove_file(&pending).expect("the file goes");
        std::fs::rename(&aside, &pending).expect("and the staging directory stands again");
        runner.switch_to(SessionItem(Some(SESSION_Z)));
        assert_eq!(
            runner.sinks[0].needs_rekey, None,
            "Z's adoption succeeds on the unnamed file"
        );
        assert_eq!(
            runner.shared.dropped(),
            71,
            "every held Y record is booked undelivered, never written into Z's file"
        );
        assert!(
            runner.sinks[0]
                .pending
                .iter()
                .all(|record| record.session != Some(SESSION_Y)),
            "and none is left in the list"
        );
        let z = lines_of(&root.join(SESSION_Z.to_string()).join(EVENTS_FILE));
        assert!(
            z.iter().all(|record| record.session != Some(SESSION_Y)),
            "Z's file holds no Y record: {z:?}"
        );
    }

    #[test]
    fn a_record_held_for_an_owed_rekey_is_written_into_its_session_once_the_rekey_lands() {
        // The same obstruction and the same held record; the way cleared
        // and Y's place freed, the retry takes the orphan back and the held
        // record is written into Y's file — nothing booked.
        let dir = tempfile::tempdir().expect("a tempdir");
        let root = dir.path().join("telemetry");
        let (mut runner, _witness, pending, aside) =
            sink_owing_y_over_an_unnamed_file(dir.path(), &root);
        let mut held = crate::test_support::record(5, Kind::TurnEnd);
        held.session = Some(SESSION_Y);
        let mut batch = vec![held];
        runner.dispatch(&mut batch);
        std::fs::remove_file(&pending).expect("the file goes");
        std::fs::rename(&aside, &pending).expect("and the staging directory stands again");
        std::fs::remove_file(root.join(SESSION_Y.to_string())).expect("Y's place is freed");
        let mut last_flush = 0;
        let mut last_snapshot = 0;
        runner.on_tick(&mut last_flush, &mut last_snapshot);
        assert_eq!(runner.sinks[0].needs_rekey, None, "the retry lands");
        assert!(
            lines_of(&root.join(SESSION_Y.to_string()).join(EVENTS_FILE))
                .iter()
                .any(|record| record.seq == 5),
            "and the held record is written into Y's file"
        );
        assert_eq!(runner.shared.dropped(), 0, "with nothing booked");
    }

    #[test]
    fn a_failed_switch_keeps_the_hold_and_the_records_out_of_the_abandoned_file() {
        // Y's file is the abandoned one: the rollback's return failed on a
        // file where `pending/` goes, and the sink owes it. X is named
        // next, and the switch to X fails on the same file — the sink still
        // writes into Y's file. The hold stays: X's records are held for
        // the sink, not written there. A healthy sink beside it takes the
        // same batch, which is how the pin knows the switch was judged.
        // The way cleared, the return succeeds and the held records land
        // in the fresh staging file; the switch to X follows, and the
        // staging file goes into X's with them. Y's file holds nothing of X.
        let dir = tempfile::tempdir().expect("a tempdir");
        let root = dir.path().join("telemetry");
        let file = FileSinkOptions {
            dir: Some(root.clone()),
            ..FileSinkOptions::new("held".to_string())
        };
        let sink = FileSink::new(&file, dir.path()).expect("the file sink opens");
        let witness = Arc::new(RecordingSink::new("witness"));
        let (handle, join) = spawn_saying(
            on_options(),
            vec![Box::new(sink), Box::new(SharedSink(Arc::clone(&witness)))],
            None,
        );
        handle.adopt_session(SESSION_Y);
        let _taken = handle.record(one(Kind::RunStart));
        let y_file = root.join(SESSION_Y.to_string()).join("events.jsonl");
        assert!(
            wait_until(Duration::from_secs(5), || y_file.is_file()),
            "Y's file is adopted, and pending/ stands empty"
        );
        std::fs::remove_dir(root.join("pending")).expect("the empty pending directory goes");
        std::fs::write(root.join("pending"), b"not a directory")
            .expect("a file where the staging directory goes");
        handle.unadopt_session();
        let _taken = handle.record(one(Kind::TurnEnd));
        assert!(
            wait_until(Duration::from_secs(5), || handle.sink_errors() > 0),
            "the failed return is counted as the sink's failure"
        );
        let _taken = handle.record(run_start_for(SESSION_X));
        let _taken = handle.record(one(Kind::TurnEnd));
        assert!(
            wait_until(Duration::from_secs(5), || witness.records().iter().any(
                |record| record.kind == Kind::RunStart && record.session == Some(SESSION_X)
            )),
            "the switch to X is dispatched, and fails on the same file for the file sink"
        );
        assert_eq!(
            kinds_of(&y_file),
            [Kind::RunStart],
            "Y's file holds nothing of X while the sink owes its return"
        );
        std::fs::remove_file(root.join("pending")).expect("the way cleared");
        let x_file = root.join(SESSION_X.to_string()).join("events.jsonl");
        assert!(
            wait_until(Duration::from_secs(5), || x_file.is_file()
                && kinds_of(&x_file).contains(&Kind::TurnEnd)),
            "the retry returns the sink, then takes X, and the held records land in X's file"
        );
        assert!(
            handle.shutdown(Duration::from_secs(5)).flushed,
            "the recorder drains"
        );
        if let Some(join) = join {
            join.join().expect("the recorder exits");
        }
        assert_eq!(
            kinds_of(&y_file),
            [Kind::RunStart],
            "Y's file holds nothing of X"
        );
        let x = lines_of(&x_file);
        let runs: Vec<Kind> = x
            .iter()
            .map(|record| record.kind)
            .filter(|kind| matches!(kind, Kind::TurnEnd | Kind::RunStart))
            .collect();
        assert_eq!(
            runs,
            [Kind::TurnEnd, Kind::RunStart, Kind::TurnEnd],
            "the held unnamed record, then X's run, in X's file: {x:?}"
        );
        assert!(
            x.iter()
                .find(|record| record.kind == Kind::TurnEnd)
                .expect("the held record is in X's file")
                .session
                .is_none(),
            "the held record keeps the session its producer stamped"
        );
    }

    #[test]
    fn a_sink_that_takes_a_session_writes_what_it_held_before_the_records_behind_the_switch() {
        // The sink owes its return — the return is held off — and an
        // unnamed record is held for it. X is named next, and the sink
        // takes X: the held record is written first, then the run's records
        // behind the switch, in sequence order. Before, the run's records
        // went first and the held record after them.
        let allowed = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let sink = Arc::new(RecordingSink::returning_once_allowed(
            "held",
            Arc::clone(&allowed),
        ));
        let (handle, join) = spawn_saying(
            on_options(),
            vec![Box::new(SharedSink(Arc::clone(&sink)))],
            None,
        );
        handle.adopt_session(SESSION_X);
        let _taken = handle.record(one(Kind::RunStart));
        assert!(
            wait_until(Duration::from_secs(5), || sink.rekeys() >= 1),
            "the sink keyed to X"
        );
        handle.unadopt_session();
        let held = handle
            .record_seq(one(Kind::TurnEnd))
            .expect("the unnamed record is taken");
        assert!(
            wait_until(Duration::from_secs(5), || handle.sink_errors() > 0),
            "the return is held off, and the sink owes it"
        );
        let _taken = handle.record(run_start_for(SESSION_X));
        let after = handle
            .record_seq(one(Kind::TurnEnd))
            .expect("X's record is taken");
        assert!(
            wait_until(Duration::from_secs(5), || sink
                .records()
                .iter()
                .any(|record| record.seq == after)),
            "the sink takes X and writes the run behind the switch"
        );
        assert!(
            handle.shutdown(Duration::from_secs(5)).flushed,
            "the recorder drains"
        );
        if let Some(join) = join {
            join.join().expect("the recorder exits");
        }
        let seqs: Vec<u64> = sink.records().iter().map(|record| record.seq).collect();
        let at = |seq: u64| {
            seqs.iter()
                .position(|written| *written == seq)
                .unwrap_or(usize::MAX)
        };
        assert!(
            at(held) < at(after),
            "the held record is written before the records behind the switch: {seqs:?}"
        );
    }

    #[test]
    fn records_held_for_a_sink_that_never_returns_are_booked_undelivered_at_the_exit() {
        // A sink that owes its return to the last: an unnamed record is
        // held for it, and the quit comes before the return ever succeeds.
        // The held record is not written into the abandoned file to clear
        // the list — it is booked undelivered, in the report's figure. The
        // sink is picky, so the recorder's notices are never queued on it
        // and the figure is the held record's alone. Before, the list died
        // with the runner and the figure never held it.
        let allowed = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let sink = Arc::new(RecordingSink::accepting("owed", Kind::TurnEnd));
        sink.holds_return_until(Arc::clone(&allowed));
        let (handle, join) = spawn_saying(
            on_options(),
            vec![Box::new(SharedSink(Arc::clone(&sink)))],
            None,
        );
        handle.adopt_session(SESSION_X);
        let _taken = handle.record(one(Kind::RunStart));
        assert!(
            wait_until(Duration::from_secs(5), || sink.rekeys() >= 1),
            "the sink keyed to X"
        );
        handle.unadopt_session();
        let _taken = handle.record(one(Kind::TurnEnd));
        assert!(
            wait_until(Duration::from_secs(5), || handle.sink_errors() > 0),
            "the return fails, and the sink owes it"
        );
        let report = handle.shutdown(Duration::from_secs(5));
        if let Some(join) = join {
            join.join().expect("the recorder exits");
        }
        assert!(report.flushed, "the recorder answers: {report:?}");
        assert_eq!(
            report.dropped, 1,
            "the held record is booked undelivered at the exit: {report:?}"
        );
        assert!(
            sink.records().is_empty(),
            "and written nowhere, least of all the abandoned file"
        );
    }

    #[test]
    fn a_session_word_that_finds_an_older_one_owed_replaces_it_and_the_close_follows_the_newer_session()
     {
        // A one-slot queue, and the recorder held in its first write. X is
        // adopted, and Y ahead of a resume while a record fills the record
        // slot; the queue holds both when the resume fails and the host puts
        // X back — refused, owed. The recorder takes both items and is held
        // in its second write, the channel free, and the host adopts Z: Z
        // takes the owed word's place instead of the queue, where it would
        // stand ahead of X. Y is applied, then Z, and the quit's close lands
        // in Z's file — in neither X's nor Y's. Before, Z was queued, Y, Z
        // and then the owed X were applied, and the close landed in X's.
        let dir = tempfile::tempdir().expect("a tempdir");
        let root = dir.path().join("telemetry");
        let file = FileSinkOptions {
            dir: Some(root.clone()),
            ..FileSinkOptions::new("newer".to_string())
        };
        let sink = FileSink::new(&file, dir.path()).expect("the file sink opens");
        let held = Arc::new(KeyingSink::over(&[0, 1]));
        let options = TelemetryOptions {
            queue: 1,
            ..on_options()
        };
        let (handle, join) = spawn_saying(
            options,
            vec![Box::new(sink), Box::new(Arc::clone(&held))],
            None,
        );
        handle.adopt_session(SESSION_X);
        assert!(
            wait_until(Duration::from_secs(5), || {
                handle.record(one(Kind::RunStart)) == Recorded::Queued
            }),
            "X's run start is taken once its item is read"
        );
        assert!(
            wait_until(Duration::from_secs(5), || held.writes() >= 1),
            "and the recorder is held in its first write"
        );
        let _taken = handle.record(one(Kind::ToolResult));
        handle.adopt_session(SESSION_Y);
        handle.adopt_session(SESSION_X);
        held.release(0);
        assert!(
            wait_until(Duration::from_secs(5), || held.writes() >= 2),
            "the drain takes the record and Y's item, and is held in its second write"
        );
        handle.adopt_session(SESSION_Z);
        held.release(1);
        assert!(
            handle
                .shutdown_closing(Duration::from_secs(5), Closing::Normal)
                .flushed,
            "the recorder drains"
        );
        if let Some(join) = join {
            join.join().expect("the recorder exits");
        }
        let z_file = root.join(SESSION_Z.to_string()).join("events.jsonl");
        let z = kinds_of(&z_file);
        assert_eq!(
            z.last(),
            Some(&Kind::SessionClose),
            "the close lands in Z's file, the session the host is on: {z:?}"
        );
        for left in [SESSION_X, SESSION_Y] {
            let file = root.join(left.to_string()).join("events.jsonl");
            assert!(
                !file.is_file() || !kinds_of(&file).contains(&Kind::SessionClose),
                "and never in the file of a session the host left: {left}"
            );
        }
    }

    #[test]
    fn a_stop_waits_behind_a_session_word_the_queue_refused_and_the_forced_close_follows_the_restore()
     {
        // The same fill as the pin above: the recorder held in its second
        // write with both items taken and the restore to X owed — and a
        // forced stop asked from another thread. The stop is not sent while
        // the word stands: its place in the order is behind the word's, and
        // the recorder applies the word at the end of its tick. Held in the
        // write, no stop reaches the queue; released, the word is applied,
        // then the stop, and the forced close lands in X's file — not in
        // Y's, the session the queued item named. Before, the stop took the
        // free slot at once, Y was applied, the close was written under it
        // and X restored after.
        let dir = tempfile::tempdir().expect("a tempdir");
        let root = dir.path().join("telemetry");
        let file = FileSinkOptions {
            dir: Some(root.clone()),
            ..FileSinkOptions::new("stop".to_string())
        };
        let sink = FileSink::new(&file, dir.path()).expect("the file sink opens");
        let held = Arc::new(KeyingSink::over(&[0, 1]));
        let options = TelemetryOptions {
            queue: 1,
            ..on_options()
        };
        let (handle, join) = spawn_saying(
            options,
            vec![Box::new(sink), Box::new(Arc::clone(&held))],
            None,
        );
        handle.adopt_session(SESSION_X);
        assert!(
            wait_until(Duration::from_secs(5), || {
                handle.record(one(Kind::RunStart)) == Recorded::Queued
            }),
            "X's run start is taken once its item is read"
        );
        assert!(
            wait_until(Duration::from_secs(5), || held.writes() >= 1),
            "and the recorder is held in its first write"
        );
        let _taken = handle.record(one(Kind::ToolResult));
        handle.adopt_session(SESSION_Y);
        handle.adopt_session(SESSION_X);
        held.release(0);
        assert!(
            wait_until(Duration::from_secs(5), || held.writes() >= 2),
            "the drain takes the record and Y's item, and is held in its second write, the restore owed"
        );
        let stopper = {
            let handle = handle.clone();
            thread::spawn(move || handle.shutdown_closing(Duration::from_secs(5), Closing::Forced))
        };
        assert!(
            !wait_until(Duration::from_millis(200), || handle.stops_queued() > 0),
            "no stop reaches the queue while a session word stands owed"
        );
        held.release(1);
        let report = stopper.join().expect("the stopper ends");
        assert!(report.flushed, "the recorder answers: {report:?}");
        if let Some(join) = join {
            join.join().expect("the recorder exits");
        }
        let x = kinds_of(&root.join(SESSION_X.to_string()).join("events.jsonl"));
        assert_eq!(
            x.last(),
            Some(&Kind::SessionClose),
            "the forced close lands in X's file, the restored session: {x:?}"
        );
        let y_file = root.join(SESSION_Y.to_string()).join("events.jsonl");
        assert!(
            !y_file.is_file() || !kinds_of(&y_file).contains(&Kind::SessionClose),
            "and never in Y's, the session the queued item named"
        );
    }

    #[test]
    fn a_held_tail_the_replay_never_writes_is_booked_undelivered_before_the_close() {
        // A sink that owes its return holds three unnamed records; the
        // return then succeeds, and the replay's write fails from then on,
        // so the records stay pending with no destination owed. The quit
        // books them undelivered before the close — the report's figure and
        // the close's own — and writes them nowhere. Before, only a sink
        // that still owed its return had its held records booked, and this
        // tail was lost with no count while the report said flushed. The
        // sink is picky, so the recorder's notices are never queued on it
        // and the figure is the held records' alone; the witness takes the
        // same dispatch, the notices and the close.
        let allowed = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let sink = Arc::new(RecordingSink::accepting("flaky", Kind::TurnEnd));
        sink.holds_return_until(Arc::clone(&allowed));
        sink.set_behaviour(Behaviour::Fail("disk"));
        let witness = Arc::new(RecordingSink::new("witness"));
        let (handle, join) = spawn_saying(
            on_options(),
            vec![
                Box::new(SharedSink(Arc::clone(&sink))),
                Box::new(SharedSink(Arc::clone(&witness))),
            ],
            None,
        );
        handle.adopt_session(SESSION_X);
        let _taken = handle.record(one(Kind::RunStart));
        assert!(
            wait_until(Duration::from_secs(5), || sink.rekeys() >= 1),
            "the sink keyed to X"
        );
        handle.unadopt_session();
        let _taken = handle.record(one(Kind::TurnEnd));
        assert!(
            wait_until(Duration::from_secs(5), || handle.sink_errors() > 0),
            "the return is held off, and the sink owes it"
        );
        let _taken = handle.record(one(Kind::TurnEnd));
        let _taken = handle.record(one(Kind::TurnEnd));
        let turns = || {
            witness
                .records()
                .iter()
                .filter(|record| record.kind == Kind::TurnEnd)
                .count()
        };
        assert!(
            wait_until(Duration::from_secs(5), || turns() >= 3),
            "the three records are dispatched — withheld on the sink that owes its return"
        );
        allowed.store(true, std::sync::atomic::Ordering::SeqCst);
        assert!(
            wait_until(Duration::from_secs(5), || sink.refused() >= 3),
            "the return succeeds, and the replay's write fails on the three held records"
        );
        let report = handle.shutdown_closing(Duration::from_secs(5), Closing::Normal);
        if let Some(join) = join {
            join.join().expect("the recorder exits");
        }
        assert!(report.flushed, "the recorder answers: {report:?}");
        assert_eq!(
            report.dropped, 3,
            "the held tail is booked undelivered at the exit: {report:?}"
        );
        assert!(
            sink.records().is_empty(),
            "and written nowhere, least of all a file it cannot name"
        );
        let close = witness
            .records()
            .into_iter()
            .find(|record| record.kind == Kind::SessionClose)
            .expect("the witness takes the close");
        assert_eq!(
            close.data.get("dropped"),
            Some(&json!(3)),
            "and the close's own figure says the same: {}",
            close.data
        );
    }

    #[test]
    fn a_record_a_sink_failed_to_write_once_is_replayed_before_it_is_booked() {
        // A sink that owes its return holds an unnamed record; the return
        // succeeds, and the replay's first write fails on a disk that is
        // back for the next. At the exit the first replay fails once more,
        // and the record is still held with a destination to write to: the
        // booking that follows that replay clears only the sinks that owe
        // their return, so the record survives to the pre-close replay, which
        // writes it — nothing dropped, in the report or in the close. Before,
        // the first booking cleared every held producer record, and the
        // close reported a drop the replay would have avoided. The flush
        // timer never fires, so the two deliveries before the close are the
        // ones the exit makes; the sink is picky, so no notice joins its list.
        let allowed = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let sink = Arc::new(RecordingSink::accepting("flaky", Kind::TurnEnd));
        sink.holds_return_until(Arc::clone(&allowed));
        sink.set_behaviour(Behaviour::FailTimes(2, "disk"));
        let witness = Arc::new(RecordingSink::new("witness"));
        let options = TelemetryOptions {
            flush_ms: 3_600_000,
            ..on_options()
        };
        let (handle, join) = spawn_saying(
            options,
            vec![
                Box::new(SharedSink(Arc::clone(&sink))),
                Box::new(SharedSink(Arc::clone(&witness))),
            ],
            None,
        );
        handle.adopt_session(SESSION_X);
        let _taken = handle.record(one(Kind::RunStart));
        assert!(
            wait_until(Duration::from_secs(5), || sink.rekeys() >= 1),
            "the sink keyed to X"
        );
        handle.unadopt_session();
        let held = handle
            .record_seq(one(Kind::TurnEnd))
            .expect("the unnamed record is taken");
        assert!(
            wait_until(Duration::from_secs(5), || handle.sink_errors() > 0),
            "the return is held off, and the sink owes it"
        );
        let turns = || {
            witness
                .records()
                .iter()
                .filter(|record| record.kind == Kind::TurnEnd)
                .count()
        };
        assert!(
            wait_until(Duration::from_secs(5), || turns() >= 1),
            "the record is dispatched — withheld on the sink that owes its return"
        );
        allowed.store(true, std::sync::atomic::Ordering::SeqCst);
        assert!(
            wait_until(Duration::from_secs(5), || sink.refused() >= 1),
            "the return succeeds, and the replay's write fails once"
        );
        let report = handle.shutdown_closing(Duration::from_secs(5), Closing::Normal);
        if let Some(join) = join {
            join.join().expect("the recorder exits");
        }
        assert!(report.flushed, "the recorder answers: {report:?}");
        assert_eq!(
            report.dropped, 0,
            "a write that failed once is replayed before anything is booked: {report:?}"
        );
        assert!(
            sink.records().iter().any(|record| record.seq == held),
            "and the pre-close replay writes the held record: {:?}",
            sink.records()
        );
        let close = witness
            .records()
            .into_iter()
            .find(|record| record.kind == Kind::SessionClose)
            .expect("the witness takes the close");
        assert_eq!(
            close.data.get("dropped"),
            Some(&json!(0)),
            "and the close says nothing was dropped: {}",
            close.data
        );
    }

    #[test]
    fn a_record_one_sink_writes_and_another_holds_is_counted_once() {
        // One sink writes a turn end while another, owing its return, holds
        // it. The holder returns and replays it. The sequence is counted
        // once — at its first writing by any sink — in the by-kind totals
        // and in the metrics store the close carries. Before, the replay
        // counted it a second time in both.
        let allowed = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let owed = Arc::new(RecordingSink::returning_once_allowed(
            "owed",
            Arc::clone(&allowed),
        ));
        let whole = Arc::new(RecordingSink::new("whole"));
        let (handle, join) = spawn_saying(
            on_options(),
            vec![
                Box::new(SharedSink(Arc::clone(&owed))),
                Box::new(SharedSink(Arc::clone(&whole))),
            ],
            None,
        );
        handle.adopt_session(SESSION_X);
        let _taken = handle.record(one(Kind::RunStart));
        assert!(
            wait_until(Duration::from_secs(5), || owed.rekeys() >= 1),
            "both sinks keyed to X"
        );
        handle.unadopt_session();
        let _taken = handle.record(one(Kind::TurnEnd));
        assert!(
            wait_until(Duration::from_secs(5), || whole
                .records()
                .iter()
                .any(|record| record.kind == Kind::TurnEnd)),
            "the healthy sink wrote the turn end"
        );
        assert!(
            wait_until(Duration::from_secs(5), || handle.sink_errors() > 0),
            "the other owes its return and holds the record"
        );
        allowed.store(true, std::sync::atomic::Ordering::SeqCst);
        assert!(
            wait_until(Duration::from_secs(5), || owed
                .records()
                .iter()
                .any(|record| record.kind == Kind::TurnEnd)),
            "the holder returns and replays the held record"
        );
        assert!(
            handle
                .shutdown_closing(Duration::from_secs(5), Closing::Normal)
                .flushed,
            "the recorder drains"
        );
        if let Some(join) = join {
            join.join().expect("the recorder exits");
        }
        let close = whole
            .records()
            .into_iter()
            .find(|record| record.kind == Kind::SessionClose)
            .expect("the close reached the healthy sink");
        assert_eq!(
            close.data["by_kind"]["turn.end"],
            json!(1),
            "the by-kind totals count the sequence once: {}",
            close.data["by_kind"]
        );
        assert_eq!(close.data["by_kind"]["run.start"], json!(1));
        let series = close.data["metrics"]["series"]
            .as_array()
            .expect("the metrics block lists its series");
        let counted = |kind: &str| {
            series
                .iter()
                .find(|series| {
                    series["name"] == json!("dch.telemetry.records")
                        && series["labels"]["kind"] == json!(kind)
                })
                .map(|series| series["value"].clone())
        };
        assert_eq!(
            counted("turn.end"),
            Some(json!(1)),
            "and so does the metrics store"
        );
    }

    #[test]
    fn newer_records_wait_behind_a_held_tail_the_sink_could_not_write() {
        // The sink owes its return, and record 10 is held for it. Its
        // return is let in, but the write of the held record fails once —
        // the tail stays pending. Record 11 arrives: it waits behind the
        // tail rather than pass it, and once the sink writes again both
        // land in sequence order. Before, 11 went straight to the sink and
        // 10 followed it. The sink is picky, so the recorder's notices are
        // never queued on it.
        let allowed = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let sink = Arc::new(RecordingSink::accepting("held", Kind::TurnEnd));
        sink.holds_return_until(Arc::clone(&allowed));
        let (handle, join) = spawn_saying(
            on_options(),
            vec![Box::new(SharedSink(Arc::clone(&sink)))],
            None,
        );
        handle.adopt_session(SESSION_X);
        let _taken = handle.record(one(Kind::RunStart));
        assert!(
            wait_until(Duration::from_secs(5), || sink.rekeys() >= 1),
            "the sink keyed to X"
        );
        handle.unadopt_session();
        let held = handle
            .record_seq(one(Kind::TurnEnd))
            .expect("the unnamed record is taken");
        assert!(
            wait_until(Duration::from_secs(5), || handle.sink_errors() > 0),
            "the return is held off, and the sink owes it"
        );
        sink.set_behaviour(Behaviour::FailTimes(1, "disk busy"));
        allowed.store(true, std::sync::atomic::Ordering::SeqCst);
        assert!(
            wait_until(Duration::from_secs(5), || sink.refused() >= 1),
            "the return succeeds, and the write of the held record fails once"
        );
        let next = handle
            .record_seq(one(Kind::TurnEnd))
            .expect("the newer record is taken");
        assert!(
            wait_until(Duration::from_secs(5), || sink
                .records()
                .iter()
                .any(|record| record.seq == next)),
            "the sink writes again, and both records land"
        );
        assert!(
            handle.shutdown(Duration::from_secs(5)).flushed,
            "the recorder drains"
        );
        if let Some(join) = join {
            join.join().expect("the recorder exits");
        }
        let seqs: Vec<u64> = sink.records().iter().map(|record| record.seq).collect();
        let at = |seq: u64| {
            seqs.iter()
                .position(|written| *written == seq)
                .unwrap_or(usize::MAX)
        };
        assert!(
            at(held) < at(next),
            "the newer record waits behind the tail: {seqs:?}"
        );
    }

    #[test]
    fn a_cap_refusal_of_a_held_batch_is_a_completed_delivery() {
        // A sink's held batch holds two turn ends. The recovery moves the
        // sink to a capped session: the second is written and the first
        // refused at the cap. The delivery is complete with that refusal —
        // the committed counted, the refused booked under the session cap
        // and said — and the slice leaves the list: the deliveries after it
        // write nothing again. The sink is picky, so the recorder's notice
        // of the refusal is never queued on it. Before, the whole batch
        // returned to the list, and the second turn end was written once
        // more at every delivery.
        let sink = Arc::new(RecordingSink::accepting("capped", Kind::TurnEnd));
        sink.set_behaviour(Behaviour::Cap(vec![0]));
        let mut runner = runner_over(Arc::clone(&sink));
        runner.sinks[0].pending = vec![
            crate::test_support::record(1, Kind::TurnEnd),
            crate::test_support::record(2, Kind::TurnEnd),
        ];
        runner.sinks[0].keyed = Some(SESSION_X);
        runner.session = Some(SESSION_X);
        for _ in 0..3 {
            runner.deliver_pending();
        }
        assert_eq!(
            sink.records()
                .iter()
                .map(|record| record.seq)
                .collect::<Vec<_>>(),
            [2],
            "the second turn end once; the first, refused at the cap, never"
        );
        assert!(
            runner.sinks[0].pending.is_empty(),
            "the slice left the list whole"
        );
        assert_eq!(sink.batches(), 1, "nothing was offered again");
        assert_eq!(
            runner.shared.dropped(),
            1,
            "the refusal is booked under the session cap"
        );
    }

    #[test]
    fn a_record_held_for_an_export_sink_is_kept_as_its_policy_would_write_it() {
        // An export sink records turn.start without the prompt, and it owes
        // its return. A turn.start carrying a query is held for it: the
        // copy that waits is the one the dispatch would have written — the
        // query stripped — while a local sink's held copy keeps it. Before,
        // the export sink's held copy kept the query, and the delivery
        // after recovery wrote it out.
        let export = Arc::new(RecordingSink::new("export"));
        export.set_export(ContentPolicy {
            detail: Detail::Full,
            capture: [Capture::Responses].into_iter().collect(),
        });
        let local = Arc::new(RecordingSink::new("local"));
        let mut runner = runner_over_sinks(vec![
            Box::new(SharedSink(Arc::clone(&export))),
            Box::new(SharedSink(Arc::clone(&local))),
        ]);
        for state in &mut runner.sinks {
            state.staging_owed = true;
        }
        let mut start = crate::test_support::record(1, Kind::TurnStart);
        start.data = json!({ "query": "Q-MARK" });
        runner.write_to_sinks(&[start]);
        assert!(
            runner.sinks[0].pending[0].data.get("query").is_none(),
            "the export sink's held copy is the one its policy writes: no prompt"
        );
        assert_eq!(
            runner.sinks[1].pending[0].data["query"],
            json!("Q-MARK"),
            "the local sink's held copy keeps the prompt"
        );
    }

    #[test]
    fn a_secret_in_a_sink_error_text_never_reaches_another_sink() {
        // The recorder's own notices skip `dispatch`, so their scrub is
        // `distribute`'s: a failing sink's error text — a URL with a key in
        // it — is scrubbed before another sink writes the notice about it.
        let broken = Arc::new(RecordingSink::with_behaviour(
            "broken",
            Behaviour::Fail("POST https://collector.test/v1/logs?key=sk-live-0123456789abcdef"),
        ));
        let whole = Arc::new(RecordingSink::new("whole"));
        let (handle, join) = spawn_saying(
            on_options(),
            vec![
                Box::new(SharedSink(Arc::clone(&broken))),
                Box::new(SharedSink(Arc::clone(&whole))),
            ],
            None,
        );
        let _taken = handle.record(one(Kind::TurnEnd));
        assert!(
            handle.shutdown(Duration::from_secs(5)).flushed,
            "the recorder drains"
        );
        if let Some(join) = join {
            join.join().expect("the recorder exits");
        }
        let notices: Vec<String> = whole
            .records()
            .iter()
            .filter(|record| record.kind == Kind::TelemetrySink)
            .map(|record| record.data["error"].to_string())
            .collect();
        assert_eq!(notices.len(), 1, "{notices:?}");
        assert!(
            !notices[0].contains("sk-live-0123456789abcdef"),
            "the key is scrubbed from the notice: {notices:?}"
        );
    }

    /// A `run.start` naming `session`, as the engine spells it.
    fn run_start_for(session: Uuid) -> Parts<'static> {
        Parts {
            kind: Kind::RunStart,
            data: json!({ "session": session.to_string() }),
            ..one(Kind::RunStart)
        }
    }

    #[test]
    fn a_stale_rekey_debt_is_cleared_once_a_later_session_keys_the_sink() {
        // The sink could not key to X — twice, so the debt stands past the
        // retry that follows the failure. A later run then names Y, and
        // that rekey takes: the debt to X goes with it. Replayed on a later
        // tick, it would ask the sink for X after it had moved to Y — the
        // file sink would move Y's file into X's directory, filing the rest
        // of Y under X. The ticks a replay would need are counted, not
        // slept through: the recorder is watched reading the clock, tick
        // after tick, past the point the debt would have been asked in.
        let (clock, control) = ManualClock::shared();
        let sink = Arc::new(RecordingSink::failing_rekey(
            "flaky",
            &["disk busy", "disk busy"],
        ));
        let (handle, join) = Recorder::spawn_for_test(
            &on_options(),
            vec![Box::new(SharedSink(Arc::clone(&sink)))],
            clock,
            None,
        );
        assert_eq!(handle.record(run_start_for(SESSION_X)), Recorded::Queued);
        assert!(
            wait_until(Duration::from_secs(5), || sink.rekey_calls() == 2),
            "the ask on the dispatch and the retry a tick later were both refused; the debt stands"
        );
        let _taken = handle.record(run_start_for(SESSION_Y));
        assert!(
            wait_until(Duration::from_secs(5), || sink.rekeys() == 1),
            "the later session keys the sink"
        );
        // Four ticks on, each seen as a reading of the clock: a replayed
        // debt would have been asked in them.
        let before = control.reads();
        assert!(
            wait_until(Duration::from_secs(5), || control.reads()
                >= before.saturating_add(4)),
            "the recorder ticked on: {} readings after {}",
            control.reads(),
            before
        );
        assert_eq!(
            sink.rekey_sessions(),
            vec![
                SESSION_X.to_string(),
                SESSION_X.to_string(),
                SESSION_Y.to_string()
            ],
            "asked for X twice and for Y once, never for X again"
        );
        assert_eq!(sink.rekey_calls(), 3, "and no fourth ask at all");
        assert!(
            handle.shutdown(Duration::from_secs(5)).flushed,
            "the recorder drains"
        );
        if let Some(join) = join {
            join.join().expect("the recorder exits");
        }
    }

    #[test]
    fn the_queued_rekey_failures_answer_in_their_listed_order() {
        // Two queued failures answer the first two asks in the order they
        // were listed, and the notices the recorder writes carry their
        // texts in that order; the third ask takes.
        let sink = Arc::new(RecordingSink::failing_rekey(
            "flaky",
            &["first refusal", "second refusal"],
        ));
        let (handle, join) = spawn(on_options(), vec![Box::new(SharedSink(Arc::clone(&sink)))]);
        let _taken = handle.record(run_start_for(SESSION_X));
        assert!(
            wait_until(Duration::from_secs(5), || sink.rekeys() == 1),
            "the third ask takes"
        );
        assert!(
            handle.shutdown(Duration::from_secs(5)).flushed,
            "the recorder drains"
        );
        if let Some(join) = join {
            join.join().expect("the recorder exits");
        }
        let errors: Vec<String> = sink
            .records()
            .iter()
            .filter(|record| record.kind == Kind::TelemetrySink)
            .map(|record| record.data["error"].as_str().unwrap_or("").to_string())
            .collect();
        assert_eq!(
            errors,
            vec!["first refusal".to_string(), "second refusal".to_string()],
            "the notices carry the texts in their listed order"
        );
        assert_eq!(
            sink.rekey_calls(),
            3,
            "two refusals, then the one that took"
        );
    }

    #[test]
    fn the_operators_line_carries_a_rekey_failure_scrubbed() {
        // A sink whose failure text embeds a key: the notice path scrubs
        // the text before any sink sees it, and the operator's line — the
        // terminal, and whatever captures it — is scrubbed the same way.
        let sink = Arc::new(RecordingSink::failing_rekey(
            "flaky",
            &["POST https://collector.test/v1/logs?key=sk-live-0123456789abcdef"],
        ));
        let (said, reporter) = operator_line();
        let (handle, join) = spawn_saying(
            on_options(),
            vec![Box::new(SharedSink(Arc::clone(&sink)))],
            reporter,
        );
        let _taken = handle.record(run_start_for(SESSION_X));
        assert!(
            wait_until(Duration::from_secs(5), || !said.lock().unwrap().is_empty()),
            "the failure is said to the operator"
        );
        assert!(
            handle.shutdown(Duration::from_secs(5)).flushed,
            "the recorder drains"
        );
        if let Some(join) = join {
            join.join().expect("the recorder exits");
        }
        let line = said.lock().unwrap()[0].clone();
        assert!(
            line.contains("flaky") && line.contains("collector.test"),
            "the line names the sink and the failure: {line}"
        );
        assert!(
            !line.contains("sk-live-0123456789abcdef"),
            "and never the key: {line}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn y_s_records_while_the_rekey_is_owed_are_held_and_reach_y_s_file_after_the_retry() {
        // A run names Y and the switch fails — `pending/` is read-only — so
        // the sink owes Y the rekey and stays on X's file: Y's three records
        // are held for the retry, not written into a file they do not belong
        // to. X's file holds the failed switch's notice and no Y record; once
        // `pending/` is writable the retry switches, and the held records land
        // in Y's file, nothing dropped. Before, Y's records were written into
        // X's file while the rekey was owed.
        use std::os::unix::fs::PermissionsExt as _;
        if !permission_bits_enforced() {
            eprintln!("skipped: permission bits are not enforced for this user (root)");
            return;
        }
        let dir = tempfile::tempdir().expect("a tempdir");
        let root = dir.path().join("telemetry");
        let file = FileSinkOptions {
            dir: Some(root.clone()),
            ..FileSinkOptions::new("owed".to_string())
        };
        let sink = FileSink::new(&file, dir.path()).expect("the file sink opens");
        let (handle, join) = spawn(on_options(), vec![Box::new(sink)]);
        let _taken = handle.record(run_start_for(SESSION_X));
        let x_file = root.join(SESSION_X.to_string()).join("events.jsonl");
        assert!(
            wait_until(Duration::from_secs(5), || x_file.is_file()),
            "X is adopted"
        );
        for _ in 0..3 {
            let _taken = handle.record(one(Kind::ToolCall));
        }
        let pending = root.join("pending");
        std::fs::set_permissions(&pending, std::fs::Permissions::from_mode(0o500))
            .expect("pending left read-only");
        let _taken = handle.record(run_start_for(SESSION_Y));
        let mut held = Vec::new();
        for _ in 0..3 {
            held.push(
                handle
                    .record_seq(one(Kind::ToolCall))
                    .expect("Y's record is taken"),
            );
        }
        let x_records = || lines_of(&x_file);
        assert!(
            wait_until(Duration::from_secs(5), || {
                x_records()
                    .iter()
                    .any(|record| record.kind == Kind::TelemetrySink)
            }),
            "the failed switch is said, in X's file"
        );
        assert!(
            x_records().iter().all(|record| !held.contains(&record.seq)),
            "and X's file holds no Y record: {:?}",
            x_records()
        );
        assert!(
            x_records()
                .iter()
                .all(|record| record.kind != Kind::TelemetryDropped),
            "nothing dropped meanwhile: {:?}",
            x_records()
        );
        std::fs::set_permissions(&pending, std::fs::Permissions::from_mode(0o700))
            .expect("pending writable again");
        let y_file = root.join(SESSION_Y.to_string()).join("events.jsonl");
        assert!(
            wait_until(Duration::from_secs(5), || y_file.is_file()
                && held.iter().all(|seq| lines_of(&y_file)
                    .iter()
                    .any(|record| record.seq == *seq))),
            "the retry switches to Y, and the held records land in Y's file"
        );
        assert!(
            x_records().iter().all(|record| !held.contains(&record.seq)),
            "and X's file still holds none of them"
        );
        let report = handle.shutdown(Duration::from_secs(5));
        assert!(report.flushed, "the recorder drains");
        assert_eq!(report.dropped, 0, "nothing was dropped: {report:?}");
        if let Some(join) = join {
            join.join().expect("the recorder exits");
        }
    }

    #[test]
    fn a_sink_failure_notice_carries_the_session_the_sink_is_keyed_to() {
        // The sink is keyed to X. One batch carries X's last record and
        // the `run.start` that names Y — the producer published Y when it
        // emitted that record, so the handles already say Y — and X's
        // record fails to write before the rekey. The notice about that
        // failure is refused while the sink still fails, and by the time
        // the sink takes it, it is keyed to Y: the notice lands in Y's
        // file, so it carries Y — the session of the file it is written
        // into, decided at the write, not the one the handles published
        // when it was made. The batch is formed under a held first batch,
        // so both records are in it.
        let gate = Arc::new(Gate::default());
        let sink = Arc::new(RecordingSink::with_behaviour(
            "flaky",
            Behaviour::Block(Arc::clone(&gate)),
        ));
        let (handle, join) = spawn(on_options(), vec![Box::new(SharedSink(Arc::clone(&sink)))]);
        let _taken = handle.record(run_start_for(SESSION_X));
        assert!(
            wait_until(Duration::from_secs(5), || sink.batches() == 1),
            "the recorder holds X's run start inside the sink"
        );
        let _taken = handle.record(one(Kind::TurnEnd));
        let _taken = handle.record(run_start_for(SESSION_Y));
        sink.set_behaviour(Behaviour::Fail("the disk went away"));
        gate.open();
        assert!(
            wait_until(Duration::from_secs(5), || sink.batches() >= 4),
            "the held batch, the switch batch's two writes, and the notice's refused delivery: {:?}",
            sink.batches()
        );
        sink.set_behaviour(Behaviour::Keep);
        let _taken = handle.record(one(Kind::TurnEnd));
        assert!(
            handle.shutdown(Duration::from_secs(5)).flushed,
            "the recorder drains"
        );
        if let Some(join) = join {
            join.join().expect("the recorder exits");
        }
        let records = sink.records();
        let notices: Vec<(Option<uuid::Uuid>, &str)> = records
            .iter()
            .filter(|record| record.kind == Kind::TelemetrySink)
            .map(|record| (record.session, record.data["event"].as_str().unwrap_or("")))
            .collect();
        assert_eq!(
            notices,
            vec![(Some(SESSION_Y), "failed")],
            "one notice, under the session whose file it lands in at its delivery"
        );
        assert_eq!(sink.rekeys(), 2, "and the sink did move to Y afterwards");
    }

    #[test]
    fn the_first_refused_delivery_of_a_notice_is_counted_and_said_once() {
        // A sink takes the run's records and then refuses the snapshot's
        // write: a refusal born of no earlier failure, so the only place
        // it can be counted is the delivery itself. Counted once — the
        // retries are not — and said to the other sink once.
        let flaky = Arc::new(RecordingSink::with_behaviour(
            "flaky",
            Behaviour::FailFrom(1, "no room for the snapshot"),
        ));
        let whole = Arc::new(RecordingSink::new("whole"));
        let options = TelemetryOptions {
            snapshot_secs: 1,
            ..on_options()
        };
        let (handle, join) = spawn(
            options,
            vec![
                Box::new(SharedSink(Arc::clone(&flaky))),
                Box::new(SharedSink(Arc::clone(&whole))),
            ],
        );
        let _taken = handle.record(one(Kind::TurnEnd));
        assert!(
            wait_until(Duration::from_secs(5), || flaky.batches() >= 2),
            "the run's record, then the snapshot's refused write"
        );
        let report = handle.shutdown(Duration::from_secs(5));
        if let Some(join) = join {
            join.join().expect("the recorder exits");
        }
        assert!(report.flushed, "the recorder confirmed the figures");
        assert_eq!(
            report.sink_errors, 1,
            "the refused delivery is a sink error, once: {report:?}"
        );
        let records = whole.records();
        let said: Vec<String> = records
            .iter()
            .filter(|record| record.kind == Kind::TelemetrySink)
            .map(|record| record.data["error"].to_string())
            .collect();
        assert_eq!(
            said,
            vec![json!("no room for the snapshot").to_string()],
            "and the healthy sink carries one notice about it"
        );
    }

    #[test]
    fn a_notice_failure_after_a_recovery_is_counted_and_said_again() {
        // A sink takes the run's record and refuses the first snapshot's
        // delivery; the retry of that snapshot lands once the sink takes
        // again — a retry, counted and said no second time. The next
        // snapshot is a fresh delivery, and its refusal a new failure: in
        // the same words, it is counted and said again all the same.
        // Before, the dedupe on the error's text outlived the recovery,
        // and a sink failing in the same words after being fine was
        // counted once in all.
        let flaky = Arc::new(RecordingSink::with_behaviour(
            "flaky",
            Behaviour::FailFrom(1, "no room for the snapshot"),
        ));
        let whole = Arc::new(RecordingSink::new("whole"));
        let options = TelemetryOptions {
            snapshot_secs: 1,
            ..on_options()
        };
        let (handle, join) = spawn(
            options,
            vec![
                Box::new(SharedSink(Arc::clone(&flaky))),
                Box::new(SharedSink(Arc::clone(&whole))),
            ],
        );
        let notices = |sink: &Arc<RecordingSink>| {
            sink.records()
                .iter()
                .filter(|record| record.kind == Kind::TelemetrySink)
                .count()
        };
        let _taken = handle.record(one(Kind::TurnEnd));
        assert!(
            wait_until(Duration::from_secs(5), || notices(&whole) == 1),
            "the first refused delivery is counted and said"
        );
        // The sink still refuses: the snapshot's retry fails in the same
        // words, and is no second failure counted or said.
        assert!(
            wait_until(Duration::from_secs(5), || flaky.batches() >= 3),
            "the run's record, the snapshot, and its retry"
        );
        assert_eq!(
            notices(&whole),
            1,
            "a retry refused again is the one failure still: {:?}",
            whole.records()
        );
        flaky.set_behaviour(Behaviour::Keep);
        assert!(
            wait_until(Duration::from_secs(5), || flaky
                .records()
                .iter()
                .any(|record| record.kind == Kind::MetricsSnapshot)),
            "the retry lands once the sink takes again"
        );
        assert_eq!(
            notices(&whole),
            1,
            "and the retry was no second failure said"
        );
        flaky.set_behaviour(Behaviour::Fail("no room for the snapshot"));
        assert!(
            wait_until(Duration::from_secs(5), || notices(&whole) == 2),
            "the next snapshot's refusal, a fresh delivery, is counted and said again"
        );
        let report = handle.shutdown(Duration::from_secs(5));
        if let Some(join) = join {
            join.join().expect("the recorder exits");
        }
        assert_eq!(
            report.sink_errors, 2,
            "two failures with a recovery between them, and no third for the retry: {report:?}"
        );
    }

    #[test]
    fn a_capped_session_is_not_a_sink_error_and_is_said_once() {
        // A session past its byte cap refuses its content records on every
        // later batch. That is the drop report's figure, not a failing
        // sink: the shutdown report counts no error, and one notice with
        // the event `capped` says what happened.
        let dir = tempfile::tempdir().expect("a tempdir");
        let root = dir.path().join("telemetry");
        let file = FileSinkOptions {
            dir: Some(root.clone()),
            max_session_mb: 0,
            ..FileSinkOptions::new("capped".to_string())
        };
        let sink = FileSink::new(&file, dir.path()).expect("the file sink opens");
        let (handle, join) = spawn(on_options(), vec![Box::new(sink)]);
        let _taken = handle.record(run_start_for(SESSION_X));
        let x_file = root.join(SESSION_X.to_string()).join("events.jsonl");
        assert!(
            wait_until(Duration::from_secs(5), || x_file.is_file()),
            "X is adopted"
        );
        for _ in 0..2 {
            let _taken = handle.record(one(Kind::ToolCall));
        }
        let report = handle.shutdown(Duration::from_secs(5));
        if let Some(join) = join {
            join.join().expect("the recorder exits");
        }
        assert_eq!(
            report.sink_errors, 0,
            "a session that ran long is not a sink that broke: {report:?}"
        );
        let events: Vec<String> = lines_of(&x_file)
            .iter()
            .filter(|record| record.kind == Kind::TelemetrySink)
            .map(|record| record.data["event"].to_string())
            .collect();
        assert_eq!(events, vec![json!("capped").to_string()], "said once");
    }

    #[test]
    fn the_totals_count_what_a_capped_batch_wrote() {
        // A capped session writes a batch's metadata and refuses its
        // content. The totals count what was written record by record, so
        // the `turn.end` is counted and the `tool.call` is not, and the
        // close's figures equal the file's own counts. A sink that takes
        // the `run.start` alone holds the recorder inside that first batch
        // while the two are queued, so they land in one batch — the case a
        // count of whole batches taken loses — and takes nothing of theirs,
        // so the capped file sink is their only taker.
        let dir = tempfile::tempdir().expect("a tempdir");
        let root = dir.path().join("telemetry");
        let file = FileSinkOptions {
            dir: Some(root.clone()),
            max_session_mb: 0,
            ..FileSinkOptions::new("capped".to_string())
        };
        let capped = FileSink::new(&file, dir.path()).expect("the file sink opens");
        let gate = Arc::new(Gate::default());
        let held = Arc::new(RecordingSink::accepting("held", Kind::RunStart));
        held.set_behaviour(Behaviour::Block(Arc::clone(&gate)));
        let (handle, join) = spawn(
            on_options(),
            vec![Box::new(SharedSink(Arc::clone(&held))), Box::new(capped)],
        );
        let _taken = handle.record(run_start_for(SESSION_X));
        assert!(
            wait_until(Duration::from_secs(5), || held.batches() == 1),
            "the recorder is inside the first batch"
        );
        let _taken = handle.record(one(Kind::TurnEnd));
        let _taken = handle.record(one(Kind::ToolCall));
        gate.open();
        let report = handle.shutdown_closing(Duration::from_secs(5), Closing::Normal);
        if let Some(join) = join {
            join.join().expect("the recorder exits");
        }
        assert!(
            report.flushed,
            "the recorder confirms its figures: {report:?}"
        );
        let x_file = root.join(SESSION_X.to_string()).join("events.jsonl");
        let lines = lines_of(&x_file);
        let kinds: Vec<&str> = lines.iter().map(|record| record.kind.name()).collect();
        assert!(
            !kinds.contains(&"tool.call"),
            "the capped record is in no file: {kinds:?}"
        );
        let close = lines.last().expect("the file holds records");
        assert_eq!(
            close.kind,
            Kind::SessionClose,
            "the close is last: {lines:?}"
        );
        assert_eq!(
            close.data["by_kind"],
            json!({ "run.start": 1, "turn.end": 1 }),
            "the metadata written is counted, the content refused is not: {}",
            close.data
        );
    }

    /// A sink that takes two kinds only and refuses the content it took as a session cap would.
    ///
    /// It names the positions in the batch it was given, so the recorder books
    /// the refusal as a cap's and counts the other records of the batch as
    /// written.
    struct PickyCappedSink {
        records: Arc<Mutex<Vec<Record>>>,
    }

    impl PickyCappedSink {
        fn new(records: Arc<Mutex<Vec<Record>>>) -> Self {
            Self { records }
        }
    }

    /// The session's close as the sink holding `records` was given it.
    fn close_record(records: &[Record]) -> Record {
        records
            .iter()
            .find(|record| record.kind == Kind::SessionClose)
            .cloned()
            .expect("the close was delivered")
    }

    impl Sink for PickyCappedSink {
        fn name(&self) -> &'static str {
            "picky"
        }

        fn accepts(&self, kind: Kind) -> bool {
            matches!(kind, Kind::TurnEnd | Kind::ToolCall)
        }

        fn write_batch(&mut self, records: &[Record]) -> Result<(), SinkError> {
            let refused: Vec<usize> = records
                .iter()
                .enumerate()
                .filter(|(_, record)| record.kind == Kind::ToolCall)
                .map(|(position, _)| position)
                .collect();
            self.records
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .extend(
                    records
                        .iter()
                        .filter(|record| record.kind != Kind::ToolCall)
                        .cloned(),
                );
            if refused.is_empty() {
                Ok(())
            } else {
                Err(SinkError::Full(refused))
            }
        }

        fn flush(&mut self) -> Result<(), SinkError> {
            Ok(())
        }

        fn rekey(&mut self, _session: Option<uuid::Uuid>) -> Result<(), SinkError> {
            Ok(())
        }

        fn finish(&mut self) -> Result<(), SinkError> {
            Ok(())
        }
    }

    #[test]
    fn a_picky_capped_sink_s_refusals_are_read_in_the_batch_it_was_given() {
        // A sink that takes only part of a batch is handed that part and
        // names the positions it refused in that part; the recorder spreads
        // them back over the whole batch. One batch holds a `run.start` no
        // sink takes, a `turn.end` both take and a `tool.call` the cap
        // refuses: the totals count the two `turn.end`s — one from each
        // batch — and neither of the others.
        let gate = Arc::new(Gate::default());
        let held = Arc::new(RecordingSink::accepting("held", Kind::TurnEnd));
        held.set_behaviour(Behaviour::Block(Arc::clone(&gate)));
        let written = Arc::new(Mutex::new(Vec::new()));
        let picky = PickyCappedSink::new(Arc::clone(&written));
        // The close is read from a sink that takes it: a sink that takes no
        // record of a notice's kind is handed none, exactly as for a
        // producer's record — the picky sink took the close before, and the
        // test read it from there.
        let closer = Arc::new(RecordingSink::accepting("closer", Kind::SessionClose));
        let (handle, join) = spawn(
            on_options(),
            vec![
                Box::new(SharedSink(Arc::clone(&held))),
                Box::new(picky),
                Box::new(SharedSink(Arc::clone(&closer))),
            ],
        );
        let _taken = handle.record(one(Kind::TurnEnd));
        assert!(
            wait_until(Duration::from_secs(5), || held.batches() == 1),
            "the recorder is inside the first batch"
        );
        let _taken = handle.record(one(Kind::RunStart));
        let _taken = handle.record(one(Kind::TurnEnd));
        let _taken = handle.record(one(Kind::ToolCall));
        gate.open();
        let report = handle.shutdown_closing(Duration::from_secs(5), Closing::Normal);
        if let Some(join) = join {
            join.join().expect("the recorder exits");
        }
        assert!(
            report.flushed,
            "the recorder confirms its figures: {report:?}"
        );
        let close = close_record(&closer.records());
        assert!(
            written
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .iter()
                .all(|record| record.kind != Kind::SessionClose),
            "the picky sink, that takes no close, is handed none"
        );
        assert_eq!(
            close.data["by_kind"],
            json!({ "turn.end": 2 }),
            "the refused content is left out and the metadata counted, each in its own batch: {}",
            close.data
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_capped_record_in_a_batch_that_fails_partway_is_booked_and_the_written_group_counted() {
        // Through the recorder: a file sink whose cap refuses the model's
        // text, whose next record's group is written and the rotation it
        // triggers fails — the session's directory is read-only for the
        // part's creation — and the third record is left unwritten behind
        // it. The answer's refused position is the cap's, and is booked as
        // a cap drop; the written group counts in the totals once; the
        // unwritten record is not. Before, `written` was a position count
        // over the batch the sink saw, and a refusal ahead of the written
        // record made the recorder count the refused one and omit the
        // written. The session's directory is read-only before any record is
        // queued: the live file exists and takes the group's write, and only
        // the part's creation can fail — whichever way the recorder batches
        // the three, the first `turn.end`'s group is the one that lands and
        // the rotation it triggers is the one that fails. A recording sink
        // behind the file — taking the recorder's notices alone, so no
        // record of the batch counts as written by it — sees the failure's
        // notice before the directory is made writable again, so the
        // notices and the close land behind it.
        use std::os::unix::fs::PermissionsExt as _;
        if !crate::test_support::permission_bits_enforced() {
            return;
        }
        let dir = tempfile::tempdir().expect("a tempdir");
        let root = dir.path().join("telemetry");
        let mut options = crate::config::FileSinkOptions::new("local".to_string());
        options.dir = Some(root.clone());
        let mut file =
            crate::sink::file::FileSink::new(&options, dir.path()).expect("the sink opens");
        file.rekey(Some(SESSION_X))
            .expect("adopted before the recorder asks");
        let turn_end = serde_json::to_vec(&crate::test_support::record(2, Kind::TurnEnd))
            .expect("serializes")
            .len()
            + 1;
        file.tighten_for_test(0, turn_end as u64 + 1);
        let session = root.join(SESSION_X.to_string());
        let (clock, _control) = ManualClock::shared();
        let seen = Arc::new(RecordingSink::new("seen"));
        let (handle, join) = Recorder::spawn_for_test(
            &on_options(),
            vec![
                Box::new(file),
                Box::new(NoticesOnly(SharedSink(Arc::clone(&seen)))),
            ],
            clock,
            None,
        );
        std::fs::set_permissions(&session, std::fs::Permissions::from_mode(0o500))
            .expect("read-only for the part, before anything is queued");
        for (kind, data) in [
            (Kind::ModelResponse, json!({ "text": "the answer" })),
            (Kind::TurnEnd, json!({ "turn": 1 })),
            (Kind::TurnEnd, json!({ "turn": 2 })),
        ] {
            let _taken = handle.record(Parts {
                kind,
                turn: None,
                call_id: None,
                span: None,
                data,
            });
        }
        let live = session.join("events.jsonl");
        // The failure's own notice, seen by the sink behind the file: the
        // rotation has failed and the recorder has dealt with it, before
        // the directory is writable again.
        assert!(
            wait_until(Duration::from_secs(5), || seen
                .records()
                .iter()
                .any(|record| record.kind == Kind::TelemetrySink)),
            "the rotation's failure is said: {:?}",
            seen.records()
                .iter()
                .map(|record| record.kind)
                .collect::<Vec<_>>()
        );
        assert!(
            std::fs::metadata(&live).is_ok_and(|meta| meta.len() > 0),
            "the written group's line is in the file while the part could not be made"
        );
        std::fs::set_permissions(&session, std::fs::Permissions::from_mode(0o700))
            .expect("writable again");
        let report = handle.shutdown_closing(Duration::from_secs(5), Closing::Normal);
        assert!(report.flushed, "{report:?}");
        drop(join);
        let records = crate::read::read_session(&session)
            .expect("the session reads back")
            .records;
        let count = |name: &str| {
            records
                .iter()
                .filter(|record| record.kind.name() == name)
                .count()
        };
        assert_eq!(
            count("turn.end"),
            1,
            "the written turn.end once; the unwritten one is not retried: {:?}",
            records.iter().map(|record| record.kind).collect::<Vec<_>>()
        );
        let close = records
            .iter()
            .find(|record| record.kind == Kind::SessionClose)
            .expect("the close");
        assert_eq!(
            close.data["by_kind"]["turn.end"],
            json!(1),
            "the written group counted once: {close:#?}"
        );
        assert!(
            close.data["by_kind"].get("model.response").is_none(),
            "the refused record in no total: {close:#?}"
        );
        let dropped = records
            .iter()
            .find(|record| record.kind == Kind::TelemetryDropped)
            .expect("the refusal is reported");
        assert_eq!(
            dropped.data["session_cap"],
            json!(1),
            "booked as the cap's: {dropped:#?}"
        );
    }

    #[test]
    fn a_runs_closing_snapshot_counts_only_what_was_dispatched_before_it() {
        // One batch holding X's `run.end`, Y's `run.start` and Y's
        // `run.end`: the snapshot that follows X's end is taken before Y's
        // start is dispatched, and must not count it — before, the written
        // count was a pre-scan over the whole batch, so X's closing figures
        // included Y's opening record. Y's own closing snapshot counts it,
        // and the exit's report every record dispatched.
        let gate = Arc::new(Gate::default());
        let slow = Arc::new(RecordingSink::with_behaviour(
            "slow",
            Behaviour::Block(Arc::clone(&gate)),
        ));
        let (handle, join) = spawn(on_options(), vec![Box::new(SharedSink(Arc::clone(&slow)))]);
        let _taken = handle.record(one(Kind::TurnEnd));
        assert!(
            wait_until(Duration::from_secs(5), || slow.batches() == 1),
            "the recorder is inside its first batch"
        );
        let _taken = handle.record(Parts {
            kind: Kind::RunEnd,
            turn: None,
            call_id: None,
            span: None,
            data: json!({ "success": true }),
        });
        let _taken = handle.record(run_start_for(SESSION_Y));
        let _taken = handle.record(Parts {
            kind: Kind::RunEnd,
            turn: None,
            call_id: None,
            span: None,
            data: json!({ "success": true }),
        });
        gate.open();
        let report = handle.shutdown_closing(Duration::from_secs(5), Closing::Normal);
        assert!(report.flushed, "{report:?}");
        assert_eq!(report.written, 4, "every dispatched record: {report:?}");
        if let Some(join) = join {
            join.join().expect("the recorder exits");
        }
        let records = slow.records();
        let end = records
            .iter()
            .position(|record| record.kind == Kind::RunEnd)
            .expect("X's end is written");
        let snapshot = records
            .iter()
            .skip(end + 1)
            .find(|record| record.kind == Kind::MetricsSnapshot)
            .expect("a snapshot follows the run's end");
        assert_eq!(
            snapshot.data["telemetry"]["records"],
            json!(2),
            "X's closing figure counts X's two records, not Y's start: {snapshot:#?}"
        );
        assert!(
            snapshot.data["dch"]["series"]
                .as_array()
                .expect("the series")
                .iter()
                .all(|series| series["labels"]["kind"] != json!("run.start")),
            "and Y's start is in no series of it: {snapshot:#?}"
        );
        let later = records
            .iter()
            .rev()
            .find(|record| record.kind == Kind::MetricsSnapshot)
            .expect("Y's closing snapshot");
        assert_eq!(
            later.data["telemetry"]["records"],
            json!(4),
            "Y's own closing figure counts every record dispatched by then: {later:#?}"
        );
        assert!(
            later.data["dch"]["series"]
                .as_array()
                .expect("the series")
                .iter()
                .any(|series| series["labels"]["kind"] == json!("run.start")),
            "and Y's start in its series: {later:#?}"
        );
    }

    #[test]
    fn two_failures_of_one_wording_are_two_in_the_series_and_one_notice() {
        // Two batches fail with the same text: the recorder counts both on
        // the handle and says one notice, the wording deduplicated. The
        // `sink_errors` series is the handle's count, taken where the
        // failure is counted — before, it was read off the notice, and
        // reported one.
        let flaky = Arc::new(RecordingSink::with_behaviour(
            "flaky",
            Behaviour::Fail("disk gone"),
        ));
        let steady = Arc::new(RecordingSink::new("steady"));
        let (handle, join) = spawn(
            on_options(),
            vec![
                Box::new(SharedSink(Arc::clone(&flaky))),
                Box::new(SharedSink(Arc::clone(&steady))),
            ],
        );
        for _ in 0..2 {
            let _taken = handle.record(one(Kind::TurnEnd));
            let before = flaky.batches();
            assert!(
                wait_until(Duration::from_secs(5), || flaky.batches() > before),
                "the batch reaches the flaky sink"
            );
        }
        let report = handle.shutdown_closing(Duration::from_secs(5), Closing::Normal);
        assert_eq!(
            report.sink_errors, 2,
            "both failures on the handle: {report:?}"
        );
        if let Some(join) = join {
            join.join().expect("the recorder exits");
        }
        let notices = steady
            .records()
            .iter()
            .filter(|record| {
                record.kind == Kind::TelemetrySink
                    && record.data["sink"] == json!("flaky")
                    && record.data["event"] == json!("failed")
            })
            .count();
        assert_eq!(notices, 1, "said once, the wording's deduplication kept");
        let close = steady
            .records()
            .into_iter()
            .find(|record| record.kind == Kind::SessionClose)
            .expect("the close");
        let counted: u64 = close.data["metrics"]["series"]
            .as_array()
            .expect("the series")
            .iter()
            .filter(|series| {
                series["name"] == json!("dch.telemetry.sink_errors")
                    && series["labels"]["sink"] == json!("flaky")
            })
            .map(|series| series["value"].as_u64().unwrap_or(0))
            .sum();
        assert_eq!(counted, 2, "the series is the handle's count: {close:#?}");
    }

    #[test]
    fn a_close_queued_while_a_sink_owes_its_rekey_is_stamped_with_the_recipients_session() {
        // The file sink moves to Y; a second sink's rekey to Y fails, so
        // the recorder's own reading stays at X until the retry. The close
        // is stamped with each recipient's confirmed key: the file sink
        // files it under Y, the session it writes in, and the sink still on
        // X under X — before, both carried the recorder's reading, and the
        // close in Y's file said X.
        let dir = tempfile::tempdir().expect("a tempdir");
        let root = dir.path().join("telemetry");
        let mut options = crate::config::FileSinkOptions::new("file".to_string());
        options.dir = Some(root.clone());
        let file = crate::sink::file::FileSink::new(&options, dir.path()).expect("the sink opens");
        let flaky = Arc::new(RecordingSink::new("flaky"));
        let (clock, _control) = ManualClock::shared();
        let (handle, join) = Recorder::spawn_for_test(
            &on_options(),
            vec![Box::new(file), Box::new(SharedSink(Arc::clone(&flaky)))],
            clock,
            None,
        );
        let _taken = handle.record(run_start_for(SESSION_X));
        assert!(
            wait_until(Duration::from_secs(5), || flaky.rekeys() == 1),
            "both sinks keyed to X"
        );
        // Enough failures to still owe the rekey at the exit: the retry
        // comes once a tick, and the ticks between here and there are not
        // the test's to count.
        for _ in 0..64 {
            flaky.fail_next_rekey("disk gone");
        }
        let _taken = handle.record(run_start_for(SESSION_Y));
        assert!(
            wait_until(Duration::from_secs(5), || flaky
                .rekey_sessions()
                .iter()
                .filter(|asked| asked.ends_with("8888"))
                .count()
                >= 2),
            "the second sink asked for Y, and refused"
        );
        let report = handle.shutdown_closing(Duration::from_secs(5), Closing::Normal);
        assert!(report.flushed, "{report:?}");
        if let Some(join) = join {
            join.join().expect("the recorder exits");
        }
        let y = crate::read::read_session(&root.join(SESSION_Y.to_string()))
            .expect("Y reads back")
            .records;
        let close = y
            .iter()
            .find(|record| record.kind == Kind::SessionClose)
            .expect("the close in Y's file");
        assert_eq!(
            close.session,
            Some(SESSION_Y),
            "under the session it lands in, not the recorder's reading: {close:?}"
        );
        let flaky_close = flaky
            .records()
            .into_iter()
            .find(|record| record.kind == Kind::SessionClose)
            .expect("the close on the sink still keyed to X");
        assert_eq!(
            flaky_close.session,
            Some(SESSION_X),
            "and under the session that sink is keyed to: {flaky_close:?}"
        );
    }

    #[test]
    fn a_forced_stop_dispatches_the_session_boundary_ahead_of_its_close() {
        // A `run.start` for X and a forced stop reach the queue in one
        // read, the recorder just free of a blocked batch. The boundary is
        // applied first — the sinks take X — and the close is written under
        // X, behind X's opening record. Before, the stop's close was
        // written while the start still sat in the drain's batch: the close
        // came first, under no session, adopted into X's file ahead of X.
        let gate = Arc::new(Gate::default());
        let slow = Arc::new(RecordingSink::with_behaviour(
            "slow",
            Behaviour::Block(Arc::clone(&gate)),
        ));
        let dir = tempfile::tempdir().expect("a tempdir");
        let root = dir.path().join("telemetry");
        let mut options = crate::config::FileSinkOptions::new("file".to_string());
        options.dir = Some(root.clone());
        let file = crate::sink::file::FileSink::new(&options, dir.path()).expect("the sink opens");
        let (clock, _control) = ManualClock::shared();
        let (handle, join) = Recorder::spawn_for_test(
            &on_options(),
            vec![Box::new(SharedSink(Arc::clone(&slow))), Box::new(file)],
            clock,
            None,
        );
        let _taken = handle.record(one(Kind::TurnEnd));
        assert!(
            wait_until(Duration::from_secs(5), || slow.batches() == 1),
            "the recorder is inside its first batch"
        );
        let _taken = handle.record(run_start_for(SESSION_X));
        let caller = std::thread::spawn(move || {
            handle.shutdown_closing(Duration::from_secs(5), Closing::Forced)
        });
        std::thread::sleep(Duration::from_millis(50));
        gate.open();
        let report = caller.join().expect("the caller returns");
        assert!(report.flushed, "{report:?}");
        if let Some(join) = join {
            join.join().expect("the recorder exits");
        }
        let records = crate::read::read_session(&root.join(SESSION_X.to_string()))
            .expect("X reads back")
            .records;
        let start = records
            .iter()
            .position(|record| record.kind == Kind::RunStart)
            .expect("X's opening record");
        let close_at = records
            .iter()
            .position(|record| record.kind == Kind::SessionClose)
            .expect("the close in X's file");
        assert!(
            start < close_at,
            "the boundary first, the close behind it: {:?}",
            records.iter().map(|record| record.kind).collect::<Vec<_>>()
        );
        let close = &records[close_at];
        assert_eq!(close.data["exit"], json!("forced"), "{close:?}");
        assert_eq!(close.session, Some(SESSION_X), "under X: {close:?}");
    }

    #[test]
    fn the_switch_is_counted_in_the_totals() {
        // The switch is the recorder's own record, written to the file
        // being left through the pending delivery rather than a dispatch;
        // the totals count what the sinks wrote, so it is in `by_kind`
        // beside both runs' starts, though it lands in X's file alone.
        let dir = tempfile::tempdir().expect("a tempdir");
        let root = dir.path().join("telemetry");
        let file = FileSinkOptions {
            dir: Some(root.clone()),
            ..FileSinkOptions::new("switch".to_string())
        };
        let sink = FileSink::new(&file, dir.path()).expect("the file sink opens");
        let (handle, join) = spawn(on_options(), vec![Box::new(sink)]);
        let _taken = handle.record(run_start_for(SESSION_X));
        let x_file = root.join(SESSION_X.to_string()).join("events.jsonl");
        assert!(
            wait_until(Duration::from_secs(5), || x_file.is_file()),
            "X is adopted"
        );
        let _taken = handle.record(run_start_for(SESSION_Y));
        let y_file = root.join(SESSION_Y.to_string()).join("events.jsonl");
        assert!(
            wait_until(Duration::from_secs(5), || y_file.is_file()),
            "Y is adopted"
        );
        let report = handle.shutdown_closing(Duration::from_secs(5), Closing::Normal);
        if let Some(join) = join {
            join.join().expect("the recorder exits");
        }
        assert!(
            report.flushed,
            "the recorder confirms its figures: {report:?}"
        );
        let x = lines_of(&x_file);
        assert_eq!(
            x.last().map(|record| record.kind),
            Some(Kind::SessionSwitch),
            "the switch closes X's file: {x:?}"
        );
        let close = lines_of(&y_file).pop().expect("Y's file holds records");
        assert_eq!(
            close.kind,
            Kind::SessionClose,
            "the close is last in Y's file"
        );
        assert_eq!(
            close.data["by_kind"],
            json!({ "run.start": 2, "session.switch": 1 }),
            "the switch is counted with the records: {}",
            close.data
        );
    }

    #[test]
    fn a_forced_surplus_stop_never_rewrites_a_normal_close() {
        // The first stop's closing is the one honoured: a later caller
        // asking for a forced close while the recorder is still busy with
        // a normal one changes nothing — one close, and it says `normal`.
        let gate = Arc::new(Gate::default());
        let sink = Arc::new(RecordingSink::with_behaviour(
            "one",
            Behaviour::Block(Arc::clone(&gate)),
        ));
        let (handle, join) = spawn(on_options(), vec![Box::new(SharedSink(Arc::clone(&sink)))]);
        let other = handle.clone();
        let _taken = handle.record(one(Kind::TurnEnd));
        assert!(
            wait_until(Duration::from_secs(5), || sink.batches() == 1),
            "the sink is busy"
        );
        let first = handle.shutdown_closing(Duration::from_millis(100), Closing::Normal);
        assert!(
            !first.flushed,
            "the bound is spent while the sink is busy: {first:?}"
        );
        let late = std::thread::spawn(move || {
            other.shutdown_closing(Duration::from_secs(10), Closing::Forced)
        });
        assert!(
            wait_until(Duration::from_secs(5), || handle.stops_queued() == 2),
            "the first stop is still queued and the late one has joined it"
        );
        gate.open();
        let second = late.join().expect("the second caller's thread");
        assert!(second.flushed, "answered with the final report: {second:?}");
        drop(join);
        let records = sink.records();
        let closes: Vec<&Record> = records
            .iter()
            .filter(|record| record.kind == Kind::SessionClose)
            .collect();
        assert_eq!(closes.len(), 1, "one close: {closes:?}");
        assert_eq!(
            closes[0].data["exit"],
            json!("normal"),
            "the first request's closing, whatever the surplus asked: {}",
            closes[0].data
        );
    }

    #[test]
    fn a_snapshot_a_sink_refused_under_its_old_session_is_not_retried_under_the_new_one() {
        // A run ends under X while the sink refuses the batch, and its
        // closing snapshot waits as pending. The next run names Y, the
        // sink takes it, and the retry would relabel X's snapshot with Y
        // and file X's closing metrics as Y's. The snapshot is dropped and
        // counted undelivered; nothing under Y says X's figures.
        let sink = Arc::new(RecordingSink::new("disk"));
        let (handle, join) = spawn(on_options(), vec![Box::new(SharedSink(Arc::clone(&sink)))]);
        let _taken = handle.record(Parts {
            kind: Kind::RunStart,
            turn: None,
            call_id: None,
            span: None,
            data: json!({ "session": SESSION_X.to_string() }),
        });
        assert!(
            wait_until(Duration::from_secs(5), || {
                sink.records()
                    .iter()
                    .any(|record| record.kind == Kind::RunStart)
            }),
            "keyed to X"
        );
        sink.set_behaviour(Behaviour::Fail("no room for the close"));
        let _taken = handle.record(one(Kind::RunEnd));
        assert!(
            wait_until(Duration::from_secs(5), || sink.refused() > 0),
            "the run's end was refused, its snapshot pending"
        );
        let _taken = handle.record(Parts {
            kind: Kind::RunStart,
            turn: None,
            call_id: None,
            span: None,
            data: json!({ "session": SESSION_Y.to_string() }),
        });
        assert!(
            wait_until(Duration::from_secs(5), || sink.rekeys() == 2),
            "keyed to Y while still refusing, the snapshot still pending"
        );
        sink.set_behaviour(Behaviour::Keep);
        let _taken = handle.record(one(Kind::TurnEnd));
        assert!(
            wait_until(Duration::from_secs(5), || {
                sink.records()
                    .iter()
                    .any(|record| record.kind == Kind::TurnEnd)
            }),
            "the sink takes records again, and the pending retry ran behind it"
        );
        let report = handle.shutdown_closing(Duration::from_secs(5), Closing::Normal);
        assert!(report.flushed, "{report:?}");
        drop(join);
        let records = sink.records();
        let snapshots: Vec<&Record> = records
            .iter()
            .filter(|record| record.kind == Kind::MetricsSnapshot)
            .collect();
        assert!(
            snapshots
                .iter()
                .all(|snapshot| snapshot.session != Some(SESSION_Y)),
            "no snapshot of X filed under Y: {:?}",
            snapshots
                .iter()
                .map(|snapshot| snapshot.session)
                .collect::<Vec<_>>()
        );
        assert!(
            report.dropped >= 1,
            "the undelivered snapshot is counted: {report:?}"
        );
    }

    #[test]
    fn a_record_queued_behind_surplus_stops_is_dispatched_not_booked_late() {
        // A batch keeps the sink busy while a dozen callers ask the recorder
        // to stop and a record is queued behind all of them — more surplus
        // stops than the tick's passes and the shutdown's two drains
        // together could each take for the queue's end. A drain that took a
        // stop for the end left the record behind every pass, to be booked
        // late at the exit. The drain goes past the stops: the record
        // reaches the sink, and nothing is booked as the exit's own loss.
        let gate = Arc::new(Gate::default());
        let sink = Arc::new(RecordingSink::with_behaviour(
            "one",
            Behaviour::Block(Arc::clone(&gate)),
        ));
        let (handle, join) = spawn(on_options(), vec![Box::new(SharedSink(Arc::clone(&sink)))]);
        let _taken = handle.record(one(Kind::TurnEnd));
        assert!(
            wait_until(Duration::from_secs(5), || sink.batches() == 1),
            "the sink is busy"
        );
        let callers: Vec<_> = (0..12)
            .map(|_| {
                let other = handle.clone();
                std::thread::spawn(move || {
                    other.shutdown_closing(Duration::from_secs(30), Closing::Normal)
                })
            })
            .collect();
        assert!(
            wait_until(Duration::from_secs(5), || handle.stops_queued() >= 12),
            "the stops are queued behind the busy batch"
        );
        let seq = handle
            .record_seq(one(Kind::MetricsSnapshot))
            .expect("the queue takes it while admission stands");
        gate.open();
        let mut dropped = 0;
        for caller in callers {
            let report = caller.join().expect("a caller's thread");
            assert!(report.flushed, "answered with the final report: {report:?}");
            dropped = report.dropped;
        }
        drop(join);
        let records = sink.records();
        assert!(
            records.iter().any(|record| record.seq == seq),
            "the record behind the surplus stops reached the sink: {records:?}"
        );
        assert_eq!(dropped, 0, "nothing booked as the exit's own loss");
    }

    #[test]
    fn a_normal_surplus_stop_never_rewrites_a_forced_close() {
        // The mirror: the first stop asks for a forced close and a later
        // caller for a normal one — one close, and it says `forced`, written
        // the moment the recorder saw the first request.
        let gate = Arc::new(Gate::default());
        let sink = Arc::new(RecordingSink::with_behaviour(
            "one",
            Behaviour::Block(Arc::clone(&gate)),
        ));
        let (handle, join) = spawn(on_options(), vec![Box::new(SharedSink(Arc::clone(&sink)))]);
        let other = handle.clone();
        let _taken = handle.record(one(Kind::TurnEnd));
        assert!(
            wait_until(Duration::from_secs(5), || sink.batches() == 1),
            "the sink is busy"
        );
        let first = handle.shutdown_closing(Duration::from_millis(100), Closing::Forced);
        assert!(
            !first.flushed,
            "the bound is spent while the sink is busy: {first:?}"
        );
        let late = std::thread::spawn(move || {
            other.shutdown_closing(Duration::from_secs(10), Closing::Normal)
        });
        assert!(
            wait_until(Duration::from_secs(5), || handle.stops_queued() == 2),
            "the first stop is still queued and the late one has joined it"
        );
        gate.open();
        let second = late.join().expect("the second caller's thread");
        assert!(second.flushed, "answered with the final report: {second:?}");
        drop(join);
        let records = sink.records();
        let closes: Vec<&Record> = records
            .iter()
            .filter(|record| record.kind == Kind::SessionClose)
            .collect();
        assert_eq!(closes.len(), 1, "one close: {closes:?}");
        assert_eq!(
            closes[0].data["exit"],
            json!("forced"),
            "the first request's closing, whatever the surplus asked: {}",
            closes[0].data
        );
    }

    /// A `run.end` that says the run succeeded, as the observer spells it.
    fn run_end_ok() -> Parts<'static> {
        Parts {
            kind: Kind::RunEnd,
            data: json!({ "success": true }),
            ..one(Kind::RunEnd)
        }
    }

    /// One scalar series of a snapshot's `dch` block, by metric and labels.
    fn series_of(snapshot: &Record, name: &str, labels: &[(&str, &str)]) -> Value {
        snapshot.data["dch"]["series"]
            .as_array()
            .expect("the dch block lists its series")
            .iter()
            .find(|series| {
                series["name"] == json!(name)
                    && labels
                        .iter()
                        .all(|(key, value)| series["labels"][*key] == json!(value))
            })
            .map_or(Value::Null, |series| series["value"].clone())
    }

    /// The snapshot a sink holds, by the order it was written in.
    fn snapshots_of(sink: &Arc<RecordingSink>) -> Vec<Record> {
        sink.records()
            .into_iter()
            .filter(|record| record.kind == Kind::MetricsSnapshot)
            .collect()
    }

    #[test]
    fn a_snapshot_is_forced_after_every_run_end() {
        // The snapshot timer is off, so every snapshot in the sink was
        // forced: one after each `run.end`, the next record after it, and
        // none after a `turn.end` that ends a batch of its own. The
        // snapshot is read after its `run.end` was written, so it counts it.
        let (clock, control) = ManualClock::shared();
        let sink = Arc::new(RecordingSink::new("clocked"));
        let options = TelemetryOptions {
            flush_ms: 1,
            snapshot_secs: 0,
            ..on_options()
        };
        let (handle, join) = Recorder::spawn_for_test(
            &options,
            vec![Box::new(SharedSink(Arc::clone(&sink)))],
            clock,
            None,
        );
        assert_eq!(handle.record(run_end_ok()), Recorded::Queued);
        assert!(
            wait_until(Duration::from_secs(5), || sink.records().len() == 2),
            "the run's end, then its snapshot: {:?}",
            sink.records()
        );
        assert_eq!(handle.record(one(Kind::TurnEnd)), Recorded::Queued);
        assert!(
            wait_until(Duration::from_secs(5), || sink.records().len() == 3),
            "the turn's end: {:?}",
            sink.records()
        );
        std::thread::sleep(Duration::from_millis(120));
        assert_eq!(sink.records().len(), 3, "a turn's end forces no snapshot");
        assert_eq!(handle.record(run_end_ok()), Recorded::Queued);
        assert!(
            wait_until(Duration::from_secs(5), || sink.records().len() == 5),
            "the second run's end, then its snapshot: {:?}",
            sink.records()
        );
        control.advance_nanos(10 * NANOS_PER_SEC);
        std::thread::sleep(Duration::from_millis(120));
        let kinds: Vec<Kind> = sink.records().iter().map(|record| record.kind).collect();
        assert_eq!(
            kinds,
            [
                Kind::RunEnd,
                Kind::MetricsSnapshot,
                Kind::TurnEnd,
                Kind::RunEnd,
                Kind::MetricsSnapshot,
            ],
            "each snapshot follows its run's end, and a tick writes none on its own: {:?}",
            sink.records()
        );
        let first = sink.records()[1].clone();
        assert_eq!(
            first.data["telemetry"]["records"],
            json!(1),
            "read after the run.end was written"
        );
        assert_eq!(
            series_of(&first, "dch.runs", &[("outcome", "ok")]),
            json!(1),
            "so the run is counted in it"
        );
        let _taken = handle.shutdown(Duration::from_secs(5));
        if let Some(join) = join {
            join.join().expect("the recorder exits");
        }
    }

    #[test]
    fn snapshots_carry_the_self_counters() {
        // Three records reach the sinks and a full queue turns a fourth
        // away while the first sink holds the recorder in its gate; once
        // the gate opens, the second sink fails that one batch and takes
        // the rest. The snapshot's self block says the three figures, and
        // the close's totals agree with it.
        let (clock, control) = ManualClock::shared();
        let gate = Arc::new(Gate::default());
        let held = Arc::new(RecordingSink::with_behaviour(
            "held",
            Behaviour::Block(Arc::clone(&gate)),
        ));
        let flaky = Arc::new(RecordingSink::with_behaviour(
            "flaky",
            Behaviour::FailTimes(1, "disk gone"),
        ));
        let options = TelemetryOptions {
            queue: 2,
            // Both timers are checked in the same tick once the clock moves,
            // the flush first: the drop report is made and counted before
            // the snapshot reads the store.
            flush_ms: 1,
            snapshot_secs: 1,
            ..on_options()
        };
        let (handle, join) = Recorder::spawn_for_test(
            &options,
            vec![
                Box::new(SharedSink(Arc::clone(&held))),
                Box::new(SharedSink(Arc::clone(&flaky))),
            ],
            clock,
            None,
        );
        assert_eq!(
            handle.record(one(Kind::TurnEnd)),
            Recorded::Queued,
            "taken into the batch"
        );
        assert!(
            wait_until(Duration::from_secs(5), || held.batches() == 1),
            "the recorder is in the held sink"
        );
        for _ in 0..2 {
            assert_eq!(
                handle.record(one(Kind::TurnEnd)),
                Recorded::Queued,
                "two fill the queue"
            );
        }
        assert_eq!(
            handle.record(one(Kind::TurnEnd)),
            Recorded::Skipped,
            "the fourth finds it full"
        );
        gate.open();
        assert!(
            wait_until(Duration::from_secs(5), || held.records().len() >= 3),
            "the three written records reach the held sink: {:?}",
            held.records()
        );
        // The flaky sink lost the first batch — the run's first record,
        // booked undelivered since no delivery retries a dispatch — and
        // took everything after it: the notice about that failure on its
        // retry, then the two records of the second batch. Two drops in
        // all: the queue's one, and the flaky sink's.
        assert!(
            wait_until(Duration::from_secs(5), || flaky.records().len() >= 3),
            "the notice and the second batch reach the flaky sink: {:?}",
            flaky.records()
        );
        let notices: Vec<Record> = flaky
            .records()
            .into_iter()
            .filter(|record| record.kind == Kind::TelemetrySink)
            .collect();
        assert_eq!(
            notices.len(),
            1,
            "one failure, said once: {:?}",
            flaky.records()
        );
        assert_eq!(notices[0].data["event"], json!("failed"));
        assert_eq!(notices[0].data["sink"], json!("flaky"));
        control.advance_nanos(2 * NANOS_PER_SEC);
        assert!(
            wait_until(Duration::from_secs(5), || !snapshots_of(&held).is_empty()),
            "the snapshot lands on its timer: {:?}",
            held.records()
        );
        let snapshot = snapshots_of(&held)[0].clone();
        assert_eq!(
            snapshot.data["telemetry"]["records"],
            json!(3),
            "the records the sinks were handed"
        );
        assert_eq!(
            snapshot.data["telemetry"]["dropped"],
            json!(2),
            "the queue's one, and the record the flaky sink's write left uncommitted"
        );
        assert_eq!(
            snapshot.data["telemetry"]["sink_errors"],
            json!(1),
            "the one failed batch, not its retried notice"
        );
        assert_eq!(
            snapshot.data["telemetry"]["bytes"],
            json!([
                { "sink": "held", "bytes": 0 },
                { "sink": "flaky", "bytes": 0 },
            ]),
            "each active sink's own lifetime figure, in the sinks' order"
        );
        assert_eq!(
            series_of(
                &snapshot,
                "dch.telemetry.dropped",
                &[("reason", "queue_full")]
            ),
            json!(1),
            "the drop report, counted where it was made"
        );
        assert_eq!(
            series_of(&snapshot, "dch.telemetry.sink_errors", &[("sink", "flaky")]),
            json!(1),
            "the sink's failure, counted where it was made"
        );
        assert_eq!(
            series_of(&snapshot, "dch.telemetry.records", &[("kind", "turn.end")]),
            json!(3)
        );
        let report = handle.shutdown_closing(Duration::from_secs(5), Closing::Normal);
        assert!(
            report.flushed,
            "the recorder confirms its figures: {report:?}"
        );
        if let Some(join) = join {
            join.join().expect("the recorder exits");
        }
        let close = held
            .records()
            .into_iter()
            .find(|record| record.kind == Kind::SessionClose)
            .expect("the close");
        assert_eq!(close.data["queued"], json!(3), "the close's totals");
        assert_eq!(
            close.data["dropped"],
            json!(2),
            "the queue's one and the flaky sink's, as the snapshot said"
        );
        assert_eq!(close.data["sink_errors"], json!(1));
    }

    #[test]
    fn a_snapshot_carries_the_loopctl_rollup_when_an_observer_is_attached() {
        use loopctl::metrics::{MetricsLayer, MetricsObserver, MetricsRegistry};
        use loopctl::observer::{LoopObserver, RunEndContext, RunStartContext, StreamContext};
        use tracing_subscriber::filter::Targets;
        use tracing_subscriber::layer::SubscriberExt as _;

        // A run through the observer — its start, one stream success, its
        // end — and one metric event through the layer into the registry;
        // the snapshot then carries both rollups exactly as they stand, and
        // a recorder spawned without the hooks writes `null` there.
        let observer = Arc::new(MetricsObserver::new());
        let registry = Arc::new(MetricsRegistry::default());
        observer.on_run_start(&RunStartContext {
            session_id: SESSION_X,
        });
        observer.on_stream_success(&StreamContext::new(1, "test-model", 800, 90));
        observer.on_run_end(
            &RunEndContext::new(true, None, 1, 4_000).with_usage_totals(800, 90, 0, 0, 0),
        );
        tracing::subscriber::with_default(
            tracing_subscriber::registry()
                .with(MetricsLayer::new(Arc::clone(&registry)))
                .with(Targets::new().with_target("loopctl::metrics", tracing::Level::DEBUG)),
            || {
                tracing::debug!(target: "loopctl::metrics", metric = "loopctl.memoize.hits");
            },
        );
        let hooks = Hooks {
            agent: Some(Arc::clone(&observer)),
            registry: Some(Arc::clone(&registry)),
        };
        let options = TelemetryOptions {
            snapshot_secs: 1,
            ..on_options()
        };
        let (clock, control) = ManualClock::shared();
        let sink = Arc::new(RecordingSink::new("kept"));
        let (handle, join) = Recorder::spawn_for_test_with_hooks(
            &options,
            vec![Box::new(SharedSink(Arc::clone(&sink)))],
            clock,
            None,
            hooks,
        );
        assert!(
            handle.metrics_observer().is_some(),
            "the handle hands the observer out"
        );
        assert_eq!(handle.record(one(Kind::TurnEnd)), Recorded::Queued);
        // The record reaches the sink first, so the recorder thread has
        // taken its start reading before the clock moves past the timer.
        assert!(
            wait_until(Duration::from_secs(5), || !sink.records().is_empty()),
            "the record reaches the sink: {:?}",
            sink.records()
        );
        control.advance_nanos(2 * NANOS_PER_SEC);
        assert!(
            wait_until(Duration::from_secs(5), || !snapshots_of(&sink).is_empty()),
            "the snapshot lands: {:?}",
            sink.records()
        );
        let snapshot = snapshots_of(&sink)[0].clone();
        assert_eq!(
            snapshot.data["loopctl"]["agent"],
            serde_json::to_value(observer.snapshot()).expect("the observer's rollup"),
            "the agent block is the observer's own snapshot"
        );
        assert_eq!(
            snapshot.data["loopctl"]["registry"],
            serde_json::to_value(registry.snapshot()).expect("the registry's snapshot"),
            "the registry block is the registry's own snapshot"
        );
        assert_eq!(
            snapshot.data["loopctl"]["registry"]["series"][0]["name"],
            json!("loopctl.memoize.hits"),
            "the event the layer took is in it"
        );
        let _taken = handle.shutdown(Duration::from_secs(5));
        if let Some(join) = join {
            join.join().expect("the recorder exits");
        }

        let (clock, control) = ManualClock::shared();
        let sink = Arc::new(RecordingSink::new("bare"));
        let (handle, join) = Recorder::spawn_for_test(
            &options,
            vec![Box::new(SharedSink(Arc::clone(&sink)))],
            clock,
            None,
        );
        assert!(
            handle.metrics_observer().is_none(),
            "no hooks, no observer to hand out"
        );
        assert_eq!(handle.record(one(Kind::TurnEnd)), Recorded::Queued);
        assert!(
            wait_until(Duration::from_secs(5), || !sink.records().is_empty()),
            "the record reaches the sink: {:?}",
            sink.records()
        );
        control.advance_nanos(2 * NANOS_PER_SEC);
        assert!(
            wait_until(Duration::from_secs(5), || !snapshots_of(&sink).is_empty()),
            "the snapshot lands: {:?}",
            sink.records()
        );
        let snapshot = snapshots_of(&sink)[0].clone();
        assert_eq!(
            snapshot.data["loopctl"],
            Value::Null,
            "no hooks, a null block rather than an empty rollup"
        );
        let _taken = handle.shutdown(Duration::from_secs(5));
        if let Some(join) = join {
            join.join().expect("the recorder exits");
        }
    }

    #[test]
    fn a_registry_alone_still_opens_the_loopctl_block() {
        // Either hook opens the block: with a registry and no observer the
        // snapshot's `loopctl` stands with `agent` null and the registry's
        // rollup in its place — a host that hooks only loopctl's metric
        // events still sees them.
        use loopctl::metrics::MetricsRegistry;
        let registry = Arc::new(MetricsRegistry::default());
        let hooks = Hooks {
            agent: None,
            registry: Some(Arc::clone(&registry)),
        };
        let options = TelemetryOptions {
            snapshot_secs: 1,
            ..on_options()
        };
        let (clock, control) = ManualClock::shared();
        let sink = Arc::new(RecordingSink::new("kept"));
        let (handle, join) = Recorder::spawn_for_test_with_hooks(
            &options,
            vec![Box::new(SharedSink(Arc::clone(&sink)))],
            clock,
            None,
            hooks,
        );
        assert!(
            handle.metrics_observer().is_none(),
            "no observer was hooked, so none is handed out"
        );
        let _taken = handle.record(one(Kind::TurnEnd));
        assert!(
            wait_until(Duration::from_secs(5), || !sink.records().is_empty()),
            "the record reaches the sink: {:?}",
            sink.records()
        );
        control.advance_nanos(2 * NANOS_PER_SEC);
        assert!(
            wait_until(Duration::from_secs(5), || !snapshots_of(&sink).is_empty()),
            "the snapshot lands: {:?}",
            sink.records()
        );
        let snapshot = snapshots_of(&sink)[0].clone();
        assert_eq!(
            snapshot.data["loopctl"]["agent"],
            Value::Null,
            "no observer hooked, so no agent rollup: {}",
            snapshot.data["loopctl"]
        );
        assert_eq!(
            snapshot.data["loopctl"]["registry"],
            serde_json::to_value(registry.snapshot()).expect("the registry's snapshot"),
            "the registry's rollup stands on its own"
        );
        let _taken = handle.shutdown(Duration::from_secs(5));
        if let Some(join) = join {
            join.join().expect("the recorder exits");
        }
    }

    #[test]
    fn a_close_carries_the_export_figures_an_exit_handed_over() {
        // The exit flushes the exporters and hands their figures over before
        // the recorder closes: the close carries them under `export`, as
        // first given; a close nothing was handed over for carries no
        // `export` at all.
        let sink = Arc::new(RecordingSink::new("kept"));
        let (handle, join) = spawn(on_options(), vec![Box::new(SharedSink(Arc::clone(&sink)))]);
        let figures = json!({ "langfuse": { "evicted": 2, "batches_lost": 1 } });
        handle.set_export_figures(figures.clone());
        let report = handle.shutdown_closing(Duration::from_secs(5), Closing::Normal);
        assert!(
            report.flushed,
            "the recorder confirms its figures: {report:?}"
        );
        if let Some(join) = join {
            join.join().expect("the recorder exits");
        }
        let records = sink.records();
        let (close, _) = records.split_last().expect("the close");
        assert_eq!(close.kind, Kind::SessionClose, "the close is last");
        assert_eq!(
            close.data["export"], figures,
            "the figures as handed over: {}",
            close.data
        );

        let sink = Arc::new(RecordingSink::new("kept"));
        let (handle, join) = spawn(on_options(), vec![Box::new(SharedSink(Arc::clone(&sink)))]);
        let report = handle.shutdown_closing(Duration::from_secs(5), Closing::Normal);
        assert!(
            report.flushed,
            "the recorder confirms its figures: {report:?}"
        );
        if let Some(join) = join {
            join.join().expect("the recorder exits");
        }
        let records = sink.records();
        let (close, _) = records.split_last().expect("the close");
        assert!(
            close.data.get("export").is_none(),
            "no exporter stood, no figures: {}",
            close.data
        );
    }

    /// A sink that reports a fixed byte count under a fixed name.
    ///
    /// Two of them under one name each answer their count, and a pin reads
    /// their sum in the store, as the snapshot's `{sink, bytes}` array spells it.
    struct Counted(&'static str, u64);

    impl Sink for Counted {
        fn name(&self) -> &'static str {
            self.0
        }
        fn accepts(&self, _kind: Kind) -> bool {
            true
        }
        fn write_batch(&mut self, _records: &[Record]) -> Result<(), SinkError> {
            Ok(())
        }
        fn flush(&mut self) -> Result<(), SinkError> {
            Ok(())
        }
        fn rekey(&mut self, _session: Option<Uuid>) -> Result<(), SinkError> {
            Ok(())
        }
        fn finish(&mut self) -> Result<(), SinkError> {
            Ok(())
        }
        fn bytes_written(&self) -> u64 {
            self.1
        }
    }

    #[test]
    fn the_store_carries_the_sum_of_the_sinks_that_share_a_name() {
        // Through the runner's own reading: two sinks named `http`, ten
        // and seven bytes written, and the series for `http` carries their
        // sum — where a store keyed by name alone took the last sink
        // visited and lost the other's — and a third, taken out of the
        // run, adds nothing.
        let shared = Arc::new(Shared::new(
            ContentPolicy::with_default_capture(Detail::Full),
            Arc::new(SystemClock::default()),
            65_536,
        ));
        let (_tx, rx) = mpsc::sync_channel(8);
        let settings = RunnerSettings {
            redactor: Redactor::new(crate::config::Redaction::Common, 65_536),
            flush_every: u64::MAX,
            snapshot_every: 0,
            reporter: None,
        };
        let mut runner = Runner::new(
            Arc::clone(&shared),
            rx,
            vec![
                Box::new(Counted("http", 10)),
                Box::new(Counted("http", 7)),
                Box::new(Counted("http", 5)),
            ],
            settings,
            Hooks::none(),
        );
        runner.sinks[2].active = false;
        runner.set_bytes();
        let snapshot = runner.metrics.snapshot();
        let series = snapshot
            .series
            .iter()
            .find(|series| {
                series.name == "dch.telemetry.bytes"
                    && series.labels.get("sink").is_some_and(|sink| sink == "http")
            })
            .expect("the http sink's series");
        assert_eq!(
            series.value,
            json!(17),
            "the active sinks' bytes, summed; the taken-out one's not counted: {snapshot:?}"
        );
    }

    #[test]
    fn the_bytes_series_sums_the_sinks_that_share_a_name() {
        // Two sinks may share a name — two `http` sinks, each with its own
        // lifetime total — and the store keeps one value per name: the series
        // carries their sum, as a single sink's figure stands alone, and the
        // array the close spells still lists every instance.
        let bytes: Vec<(&'static str, u64)> = vec![("http", 10), ("file", 5), ("http", 7)];
        assert_eq!(
            bytes_per_name(&bytes).into_iter().collect::<Vec<_>>(),
            vec![("file", 5), ("http", 17)],
            "summed per name, in the map's order"
        );
        assert_eq!(
            bytes_per_name(&[("kept", 0)])
                .into_iter()
                .collect::<Vec<_>>(),
            vec![("kept", 0)],
            "a single sink's figure as it is"
        );
        let mut store = MetricsStore::default();
        for (sink, total) in bytes_per_name(&bytes) {
            store.set_bytes(sink, total);
        }
        let snapshot = store.snapshot();
        let series = snapshot
            .series
            .iter()
            .find(|series| {
                series.name == "dch.telemetry.bytes"
                    && series.labels.get("sink").is_some_and(|sink| sink == "http")
            })
            .expect("the http sink's series");
        assert_eq!(
            series.value,
            json!(17),
            "the series carries the two sinks' sum: {snapshot:?}"
        );
    }

    #[test]
    fn a_close_carries_the_final_metrics() {
        // A run's records — a start, a turn, a tool result, the end — then a
        // normal close: the close's `metrics` is the store's reading after
        // every one of them, the forced snapshot included, and the close
        // itself is counted in it exactly once.
        let sink = Arc::new(RecordingSink::new("kept"));
        let (handle, join) = spawn(on_options(), vec![Box::new(SharedSink(Arc::clone(&sink)))]);
        assert_eq!(handle.record(run_start_for(SESSION_X)), Recorded::Queued);
        assert_eq!(
            handle.record(Parts {
                kind: Kind::TurnEnd,
                data: json!({
                    "success": true,
                    "duration_ms": 860,
                    "stop_reason": "end_turn",
                    "tokens": { "input": 800, "output": 90 },
                }),
                ..one(Kind::TurnEnd)
            }),
            Recorded::Queued
        );
        assert_eq!(
            handle.record(Parts {
                kind: Kind::ToolResult,
                data: json!({ "tool": "Read", "is_error": false, "duration_ms": 65 }),
                ..one(Kind::ToolResult)
            }),
            Recorded::Queued
        );
        assert_eq!(handle.record(run_end_ok()), Recorded::Queued);
        let report = handle.shutdown_closing(Duration::from_secs(5), Closing::Normal);
        assert!(
            report.flushed,
            "the recorder confirms its figures: {report:?}"
        );
        if let Some(join) = join {
            join.join().expect("the recorder exits");
        }
        let records = sink.records();
        let (close, body) = records.split_last().expect("the close");
        assert_eq!(close.kind, Kind::SessionClose, "the close is last");
        let mut expected = MetricsStore::default();
        for record in body {
            expected.count(record);
        }
        expected.count(close);
        // The close sets the sink's lifetime bytes before it reads, and a
        // recording sink writes none.
        expected.set_bytes("kept", 0);
        assert_eq!(
            close.data["metrics"],
            serde_json::to_value(expected.snapshot()).expect("the reading serializes"),
            "the close carries the final reading, series for series"
        );
        let close_counted = close.data["metrics"]["series"]
            .as_array()
            .expect("the metrics block lists its series")
            .iter()
            .find(|series| {
                series["name"] == json!("dch.telemetry.records")
                    && series["labels"]["kind"] == json!("session.close")
            })
            .expect("the close counts itself");
        assert_eq!(close_counted["value"], json!(1));
    }

    /// The records of the export pin, each carrying a mark: the gated
    /// kinds with their gated field, the record-level kinds with their
    /// text, and the kinds with free-form content the export strips always.
    fn records_with_marks() -> Vec<(Kind, Value)> {
        vec![
            (Kind::TurnStart, json!({ "query": "Q-MARK" })),
            (Kind::TurnHistory, json!({ "text": "H-MARK" })),
            (Kind::ModelResponse, json!({ "text": "R-MARK" })),
            (Kind::ToolCall, json!({ "tool": "Bash", "input": "I-MARK" })),
            (
                Kind::ToolResult,
                json!({ "tool": "Bash", "result": "T-MARK", "is_error": false }),
            ),
            (
                Kind::RunEnd,
                json!({ "success": true, "unfinished_input": "U-MARK" }),
            ),
            (
                Kind::TraceEvent,
                json!({ "level": "INFO", "target": "dch::x", "message": "M-MARK", "fields": { "a": "b" } }),
            ),
            (
                Kind::TraceSpan,
                json!({ "name": "agent.turn", "phase": "close", "fields": { "query": "S-MARK" } }),
            ),
            (
                Kind::SessionOpen,
                json!({ "argv": ["dch", "A-MARK"], "env": { "HOME": "E-MARK" } }),
            ),
            (
                Kind::SessionResume,
                json!({ "session": "s", "messages": 2, "title": "TITLE-MARK" }),
            ),
        ]
    }

    /// What the export pin reads off the wire for one capture list: every
    /// always-stripped mark gone, every gated mark gone or kept by
    /// `keeps_gated`, the model's `R-MARK` off the wire and its record gone
    /// unless `keeps_text`, and kept whole when it is, the trace's text
    /// gone with its record kept, and the gated fields' stand-ins in place
    /// where they were withheld.
    fn assert_export_shape(exported: &[Record], wire: &str, keeps_text: bool, keeps_gated: bool) {
        assert_eq!(
            exported
                .iter()
                .any(|record| record.kind == Kind::TurnHistory),
            keeps_gated,
            "a `turn.history` line only when `prompts` is listed: {wire}"
        );
        let responses = exported
            .iter()
            .filter(|record| record.kind == Kind::ModelResponse)
            .count();
        assert_eq!(
            responses,
            usize::from(keeps_text),
            "a `model.response` line only when `responses` is listed: {wire}"
        );
        assert_eq!(
            wire.contains("R-MARK"),
            keeps_text,
            "the model's text leaves the machine only when `responses` is listed: {wire}"
        );
        if let Some(response) = exported
            .iter()
            .find(|record| record.kind == Kind::ModelResponse)
        {
            assert_eq!(
                response.data["text"],
                json!("R-MARK"),
                "kept whole, as the recorder scrubbed it: {response:?}"
            );
        }
        for mark in ["U-MARK", "M-MARK", "S-MARK", "A-MARK"] {
            assert!(!wire.contains(mark), "{mark} left the machine: {wire}");
        }
        for mark in [
            "Q-MARK",
            "H-MARK",
            "I-MARK",
            "T-MARK",
            "E-MARK",
            "TITLE-MARK",
        ] {
            assert_eq!(
                wire.contains(mark),
                keeps_gated,
                "a gated field leaves only when its class is listed: {mark} in {wire}"
            );
        }
        let trace = exported
            .iter()
            .find(|record| record.kind == Kind::TraceEvent)
            .expect("the event itself stays");
        assert_eq!(trace.data["level"], json!("INFO"), "{trace:?}");
        assert!(
            trace.data.get("message").is_none() && trace.data.get("fields").is_none(),
            "{trace:?}"
        );
        let start = exported
            .iter()
            .find(|record| record.kind == Kind::TurnStart)
            .expect("the record stays, its field gone");
        let resume = exported
            .iter()
            .find(|record| record.kind == Kind::SessionResume)
            .expect("the resume stays");
        if keeps_gated {
            assert_eq!(start.data["query"], json!("Q-MARK"), "{start:?}");
            assert_eq!(resume.data["title"], json!("TITLE-MARK"), "{resume:?}");
            return;
        }
        assert!(start.data.get("query").is_none(), "{start:?}");
        assert_eq!(
            start.data["query_bytes"],
            json!("Q-MARK".len()),
            "the withheld field's stand-in: its bytes alone: {start:?}"
        );
        assert!(
            start.data.get("query_hash").is_none(),
            "and no digest of the withheld text rides an export: {start:?}"
        );
        assert!(resume.data.get("title").is_none(), "{resume:?}");
        assert_eq!(
            resume.data["title_bytes"],
            json!("TITLE-MARK".len()),
            "{resume:?}"
        );
    }

    #[test]
    fn an_export_sink_drops_content_unless_its_capture_lists_it() {
        // A recorder at `full` capturing every class writes to a sink on the
        // machine and to one that exports with nothing listed: the first
        // holds the ten records as the recorder scrubbed them, the second
        // holds the records with none of the texts — no `query` or
        // `title`, each in its stand-in of bytes alone, no digest, no
        // `turn.history` or `model.response` line at all, no `input`, no
        // `result`, no unfinished input, no command line, and no
        // environment unless `env` is listed — and a `trace.event` with
        // its level and target but neither its message nor its fields, a
        // `trace.span` with its name but not its fields. Exporting with
        // `responses` listed keeps the model's text and nothing else;
        // listing the three gated classes keeps every gated field and the
        // history line, and still neither the unfinished input nor the
        // trace's text.
        let records = records_with_marks();
        let gated = vec![Capture::Prompts, Capture::ToolIo, Capture::Env];
        for (capture, keeps_text, keeps_gated) in [
            (Vec::new(), false, false),
            (vec![Capture::Responses], true, false),
            (gated, false, true),
        ] {
            let (clock, _control) = ManualClock::shared();
            let local = Arc::new(RecordingSink::new("local"));
            let export = Arc::new(RecordingSink::new("export"));
            export.set_export(ContentPolicy {
                detail: Detail::Full,
                capture: capture.into_iter().collect(),
            });
            let (handle, join) = Recorder::spawn_for_test(
                &on_options(),
                vec![
                    Box::new(SharedSink(Arc::clone(&local))),
                    Box::new(SharedSink(Arc::clone(&export))),
                ],
                clock,
                None,
            );
            for (kind, data) in &records {
                let parts = Parts {
                    kind: *kind,
                    turn: None,
                    call_id: None,
                    span: None,
                    data: data.clone(),
                };
                assert_eq!(handle.record(parts), Recorded::Queued, "{kind:?}");
            }
            let report = handle.shutdown(Duration::from_secs(5));
            assert!(report.flushed, "{report:?}");
            drop(join);

            let kept: Vec<Record> = local
                .records()
                .into_iter()
                .filter(|record| {
                    !matches!(
                        record.kind,
                        Kind::MetricsSnapshot | Kind::TelemetryDropped | Kind::TelemetrySink
                    )
                })
                .collect();
            assert_eq!(
                kept.len(),
                records.len(),
                "the machine's sink has them all: {kept:?}"
            );
            for (kind, data) in &records {
                let record = kept
                    .iter()
                    .find(|record| record.kind == *kind)
                    .expect("each kind once");
                assert_eq!(record.data, *data, "{kind:?}: as the recorder scrubbed it");
            }

            let exported = export.records();
            let wire = serde_json::to_string(&exported).expect("serializable");
            assert_export_shape(&exported, &wire, keeps_text, keeps_gated);
        }
    }

    #[test]
    fn a_dropped_batch_is_booked_under_its_reason() {
        // A sink that gives its batches up under a reason has them booked
        // under it: the drop report carries `drops` with the reason and the
        // batch's size beside its two named figures, untouched; the close's
        // dropped total counts them; and the sink stays in the run, so the
        // batch after its outbox cleared is offered and taken.
        let (clock, control) = ManualClock::shared();
        let local = Arc::new(RecordingSink::new("local"));
        let outbox = Arc::new(RecordingSink::with_behaviour(
            "outbox",
            Behaviour::Dropped("http_outbox"),
        ));
        // A flush interval longer than the clock ever advances: the periodic
        // flush must not fire before the sink is switched back, so the drop
        // report is emitted at shutdown alone and its delivery never races
        // the switch.
        let options = TelemetryOptions {
            flush_ms: 50,
            ..on_options()
        };
        let (handle, join) = Recorder::spawn_for_test(
            &options,
            vec![
                Box::new(SharedSink(Arc::clone(&local))),
                Box::new(SharedSink(Arc::clone(&outbox))),
            ],
            clock,
            None,
        );
        for _ in 0..4 {
            assert_eq!(handle.record(one(Kind::TurnEnd)), Recorded::Queued);
        }
        control.advance_nanos(2 * NANOS_PER_MILLI);
        assert!(
            wait_until(Duration::from_secs(5), || outbox.refused() == 4),
            "the four records reached the outbox and were refused: {} batches, {} refused",
            outbox.batches(),
            outbox.refused()
        );
        outbox.set_behaviour(Behaviour::Keep);
        assert_eq!(handle.record(one(Kind::TurnEnd)), Recorded::Queued);
        let report = handle.shutdown_closing(Duration::from_secs(5), Closing::Normal);
        assert!(report.flushed, "{report:?}");
        drop(join);

        let kept = local.records();
        let reports: Vec<&Record> = kept
            .iter()
            .filter(|record| record.kind == Kind::TelemetryDropped)
            .collect();
        let dropped = reports.last().expect("a drop report reached the sinks");
        assert_eq!(
            dropped.data["drops"],
            json!([ { "reason": "http_outbox", "count": 4 } ]),
            "the batch's records under their reason: {dropped:?}"
        );
        assert_eq!(dropped.data["queue_full"], json!(0), "{dropped:?}");
        assert_eq!(dropped.data["session_cap"], json!(0), "{dropped:?}");
        let close = kept
            .iter()
            .find(|record| record.kind == Kind::SessionClose)
            .expect("the close");
        assert_eq!(close.data["dropped"], json!(4), "{close:?}");
        assert_eq!(
            outbox
                .records()
                .iter()
                .filter(|record| record.kind == Kind::TurnEnd)
                .count(),
            1,
            "the sink stayed in the run and took the later batch: {:?}",
            outbox.records()
        );
    }

    #[test]
    fn a_drop_under_a_word_the_table_lacks_never_reads_as_a_full_queue() {
        // A sink's drop is booked under its word; a word the reason table
        // does not hold counts in the dropped total alone. The report must
        // not make it a queue-full drop by subtraction: the queue took
        // every record, so `queue_full` stays zero — no report at all, or
        // one that says zero — while the close counts the loss.
        let (clock, control) = ManualClock::shared();
        let local = Arc::new(RecordingSink::new("local"));
        let outbox = Arc::new(RecordingSink::with_behaviour(
            "outbox",
            Behaviour::Dropped("a_word_no_table_holds"),
        ));
        // A flush interval longer than the clock ever advances: the periodic
        // flush must not fire before the sink is switched back, so the drop
        // report is emitted at shutdown alone and its delivery never races
        // the switch.
        let options = TelemetryOptions {
            flush_ms: 50,
            ..on_options()
        };
        let (handle, join) = Recorder::spawn_for_test(
            &options,
            vec![
                Box::new(SharedSink(Arc::clone(&local))),
                Box::new(SharedSink(Arc::clone(&outbox))),
            ],
            clock,
            None,
        );
        for _ in 0..3 {
            assert_eq!(handle.record(one(Kind::TurnEnd)), Recorded::Queued);
        }
        control.advance_nanos(2 * NANOS_PER_MILLI);
        assert!(
            wait_until(Duration::from_secs(5), || outbox.refused() == 3),
            "the three records reached the outbox and were refused: {} batches, {} refused",
            outbox.batches(),
            outbox.refused()
        );
        outbox.set_behaviour(Behaviour::Keep);
        assert_eq!(handle.record(one(Kind::TurnEnd)), Recorded::Queued);
        let report = handle.shutdown_closing(Duration::from_secs(5), Closing::Normal);
        assert_eq!(
            report.dropped, 3,
            "the shutdown report counts the loss: {report:?}"
        );
        drop(join);

        let kept = local.records();
        for report in kept
            .iter()
            .filter(|record| record.kind == Kind::TelemetryDropped)
        {
            assert_eq!(
                report.data["queue_full"],
                json!(0),
                "a sink's word is never the queue's: {report:?}"
            );
            assert!(
                report.data["drops"].as_array().is_none_or(Vec::is_empty),
                "and a word outside the table is in no reason's slot: {report:?}"
            );
        }
        let close = kept
            .iter()
            .find(|record| record.kind == Kind::SessionClose)
            .expect("the close");
        assert_eq!(
            close.data["dropped"],
            json!(3),
            "the close counts it: {close:?}"
        );
    }

    #[test]
    fn a_notice_a_sink_took_before_answering_partial_is_counted_in_the_close() {
        // One sink, taking each batch's head and answering `Partial` over
        // it, and a session switch: the switch's `session.switch` reaches
        // the sink only as a notice, and that delivery is taken the same
        // way. The close's by-kind figures count it — before, the taken
        // head was dropped uncounted, and the figure lacked the one
        // switch line the file holds.
        let (clock, _control) = ManualClock::shared();
        let flaky = Arc::new(RecordingSink::with_behaviour(
            "flaky",
            Behaviour::Partial(1),
        ));
        let (handle, join) = Recorder::spawn_for_test(
            &on_options(),
            vec![Box::new(SharedSink(Arc::clone(&flaky)))],
            clock,
            None,
        );
        for session in [SESSION_X, SESSION_Y] {
            let _taken = handle.record(Parts {
                kind: Kind::RunStart,
                turn: None,
                call_id: None,
                span: None,
                data: json!({ "session": session.to_string() }),
            });
        }
        let report = handle.shutdown_closing(Duration::from_secs(5), Closing::Normal);
        assert!(report.flushed, "{report:?}");
        drop(join);
        let records = flaky.records();
        let close = records
            .iter()
            .rev()
            .find(|record| record.kind == Kind::SessionClose)
            .expect("the close");
        assert_eq!(
            close.data["by_kind"]["session.switch"],
            json!(1),
            "a record taken under `Partial` counts as written: {close:#?}"
        );
        assert_eq!(
            records
                .iter()
                .filter(|record| record.kind == Kind::SessionSwitch)
                .count(),
            1,
            "one switch line in the file: {records:?}"
        );
    }

    #[test]
    fn a_flush_failing_afresh_after_the_close_leaves_the_close_last() {
        // A sink whose flush fails before the close with one text and
        // after it with another: the first notice is delivered ahead of
        // the close, and the second is the reporter's to say and no sink's
        // to write — before, only the wording deduplicated it, and a new
        // text queued a `telemetry.sink` record behind the close.
        let (clock, _control) = ManualClock::shared();
        let (lines, reporter) = operator_line();
        let flaky = Arc::new(RecordingSink::with_behaviour(
            "flaky",
            Behaviour::FailFlushTwice("disk gone at flush", "input/output error"),
        ));
        let (handle, join) = Recorder::spawn_for_test(
            &on_options(),
            vec![Box::new(SharedSink(Arc::clone(&flaky)))],
            clock,
            reporter,
        );
        let _taken = handle.record(one(Kind::ModelStream));
        let report = handle.shutdown_closing(Duration::from_secs(5), Closing::Normal);
        assert!(report.flushed, "{report:?}");
        assert_eq!(
            report.sink_errors, 2,
            "both flushes fail and both count: {report:?}"
        );
        drop(join);
        let records = flaky.records();
        let (close, _) = records.split_last().expect("the file holds records");
        assert_eq!(
            close.kind,
            Kind::SessionClose,
            "the close is last whatever the later failure says: {records:?}"
        );
        let lines = lines
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        assert!(
            lines.iter().any(|line| {
                line.contains("after the session closed") && line.contains("input/output error")
            }),
            "the later failure is said to the operator: {lines:?}"
        );
    }

    #[test]
    fn a_failed_final_flush_is_delivered_before_the_close() {
        // A sink whose flush fails at the exit: the flush before the close
        // fails, is counted and said once, and its notice is delivered
        // before the close is taken — so the close counts that failure and
        // is the last record in a healthy file. The flush after the close,
        // which persists it, fails the same way and is counted, and is said
        // to the reporter rather than queued — the close is last whatever
        // its wording. Before, the only exit flush came after the close:
        // the notice landed behind it, and the close's figure omitted the
        // failure. Without the final delivery the notice would sit on the
        // pending lists until the recorder dropped them, written nowhere.
        let (clock, _control) = ManualClock::shared();
        let local = Arc::new(RecordingSink::new("local"));
        let flaky = Arc::new(RecordingSink::with_behaviour(
            "flaky",
            Behaviour::FailFlush("disk gone at flush"),
        ));
        let (handle, join) = Recorder::spawn_for_test(
            &on_options(),
            vec![
                Box::new(SharedSink(Arc::clone(&local))),
                Box::new(SharedSink(Arc::clone(&flaky))),
            ],
            clock,
            None,
        );
        let _taken = handle.record(one(Kind::ModelStream));
        let report = handle.shutdown_closing(Duration::from_secs(5), Closing::Normal);
        assert!(report.flushed, "{report:?}");
        assert_eq!(
            report.sink_errors, 2,
            "both exit flushes fail: the one before the close and the one that persists it"
        );
        let records = local.records();
        let said: Vec<usize> = records
            .iter()
            .enumerate()
            .filter(|(_, record)| {
                record.kind == Kind::TelemetrySink
                    && record.data["sink"] == json!("flaky")
                    && record.data["event"] == json!("failed")
            })
            .map(|(at, _)| at)
            .collect();
        assert_eq!(said.len(), 1, "said once, and delivered: {records:?}");
        assert!(
            records[said[0]].data["error"]
                .as_str()
                .unwrap_or_default()
                .contains("disk gone at flush"),
            "{:?}",
            records[said[0]].data
        );
        let close_at = records
            .iter()
            .position(|record| record.kind == Kind::SessionClose)
            .expect("the close");
        assert!(
            said[0] < close_at,
            "the notice is written before the close: {records:?}"
        );
        assert_eq!(
            records.last().map(|record| record.kind),
            Some(Kind::SessionClose),
            "the close is the file's last record: {:?}",
            records.iter().map(|record| record.kind).collect::<Vec<_>>()
        );
        assert_eq!(
            records[close_at].data["sink_errors"],
            json!(1),
            "the close counts the flush that failed before it: {}",
            records[close_at].data
        );
        drop(join);
    }

    #[test]
    fn a_failed_finish_is_counted_and_said_nowhere() {
        // A sink whose `finish` fails: the failure is counted, and its
        // notice travels nowhere — no batch is left for it and no sink to
        // take it. The pin holds the contract: a delivery added after
        // `finish_all` would make the notice appear in the other sink.
        let (clock, _control) = ManualClock::shared();
        let local = Arc::new(RecordingSink::new("local"));
        let flaky = Arc::new(RecordingSink::with_behaviour(
            "flaky",
            Behaviour::FailFinish("disk gone at finish"),
        ));
        let (handle, join) = Recorder::spawn_for_test(
            &on_options(),
            vec![
                Box::new(SharedSink(Arc::clone(&local))),
                Box::new(SharedSink(Arc::clone(&flaky))),
            ],
            clock,
            None,
        );
        let _taken = handle.record(one(Kind::TurnEnd));
        let report = handle.shutdown_closing(Duration::from_secs(5), Closing::Normal);
        assert!(report.flushed, "{report:?}");
        assert_eq!(report.sink_errors, 1, "the finish's failure is counted");
        assert!(
            local.records().iter().all(|record| {
                !serde_json::to_string(record)
                    .unwrap_or_default()
                    .contains("disk gone at finish")
            }),
            "said nowhere: {:?}",
            local.records()
        );
        drop(join);
    }

    #[test]
    fn a_sink_disabled_at_finish_is_said_to_the_operator_once() {
        // `finish` answering `Disabled`: the recorder takes the sink out
        // and says the loss through the reporter exactly once, as for any
        // other disabling.
        let (clock, _control) = ManualClock::shared();
        let (lines, reporter) = operator_line();
        let flaky = Arc::new(RecordingSink::with_behaviour(
            "flaky",
            Behaviour::DisableFinish("bad configuration at finish"),
        ));
        let (handle, join) = Recorder::spawn_for_test(
            &on_options(),
            vec![Box::new(SharedSink(Arc::clone(&flaky)))],
            clock,
            reporter,
        );
        let _taken = handle.record(one(Kind::TurnEnd));
        let report = handle.shutdown_closing(Duration::from_secs(5), Closing::Normal);
        assert!(report.flushed, "{report:?}");
        assert_eq!(report.sink_errors, 1, "{report:?}");
        drop(join);
        let lines = lines
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let said: Vec<&String> = lines
            .iter()
            .filter(|line| line.contains("taken out of the run"))
            .collect();
        assert_eq!(said.len(), 1, "said once: {lines:?}");
        assert!(
            said[0].contains("flaky") && said[0].contains("bad configuration at finish"),
            "{said:?}"
        );
    }

    #[test]
    fn a_notice_a_sink_takes_on_a_retry_is_counted_once() {
        // Two sinks and a session switch: the switch's `session.switch`
        // reaches the sinks only as a notice. The first sink refuses that
        // notice's first delivery — the batch it travels in, whatever else
        // it holds — and takes the retry, which comes after the rekey for
        // the switch: the notice is written by the second sink at once and
        // by the first on the retry, and the by-kind totals count it once,
        // not once per delivery and not once more for the rekey, and the
        // close's figure matches the one switch line each file holds.
        let (clock, _control) = ManualClock::shared();
        let flaky = Arc::new(RecordingSink::with_behaviour(
            "flaky",
            Behaviour::RefuseKind(Some(Kind::SessionSwitch), "disk gone"),
        ));
        let steady = Arc::new(RecordingSink::new("steady"));
        let (handle, join) = Recorder::spawn_for_test(
            &on_options(),
            vec![
                Box::new(SharedSink(Arc::clone(&flaky))),
                Box::new(SharedSink(Arc::clone(&steady))),
            ],
            clock,
            None,
        );
        for session in [SESSION_X, SESSION_Y] {
            let _taken = handle.record(Parts {
                kind: Kind::RunStart,
                turn: None,
                call_id: None,
                span: None,
                data: json!({ "session": session.to_string() }),
            });
        }
        let report = handle.shutdown_closing(Duration::from_secs(5), Closing::Normal);
        assert!(report.flushed, "{report:?}");
        drop(join);
        let close = |sink: &RecordingSink| {
            sink.records()
                .into_iter()
                .find(|record| record.kind == Kind::SessionClose)
                .expect("the close")
        };
        let by_kind = close(&flaky).data["by_kind"].clone();
        assert_eq!(
            by_kind["session.switch"],
            json!(1),
            "the switch counted once across both deliveries: {by_kind}"
        );
        assert_eq!(close(&steady).data["by_kind"], by_kind, "the same totals");
        for sink in [&flaky, &steady] {
            assert_eq!(
                sink.records()
                    .iter()
                    .filter(|record| record.kind == Kind::SessionSwitch)
                    .count(),
                1,
                "one switch line in each file: {:?}",
                sink.records()
            );
        }
    }
}
