//! The recorder thread: the queue's one consumer.
//!
//! It drains whatever is queued in batches, scrubs and caps each record,
//! learns the session from `run.start`, writes to every sink that takes
//! the kind, flushes on the interval, emits a metrics snapshot on its own,
//! and reports drops and sink errors as records of its own. Nothing a
//! sink does can block a producer — producers only ever `try_send` — and
//! nothing that fails here propagates: it is counted, and reported.

use std::sync::Arc;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender, TryRecvError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::config::{Detail, TelemetryOptions};
use crate::handle::{Inner, Shared, TelemetryHandle};
use crate::record::{Kind, Parts, Record};
use crate::redact::Redactor;
use crate::sink::{Sink, SinkError};

/// How long one wait on the queue lasts when nothing arrives; every
/// timer is checked once per tick.
///
/// The granularity of everything timed: a batch is dispatched as soon
/// as it arrives, since the wait ends on the first record, and the
/// flush and snapshot intervals are noticed within one tick of their
/// due time.
const TICK: Duration = Duration::from_millis(50);

/// The most one batch hands a sink.
///
/// A larger queue is drained in several batches; the shutdown drain keeps the
/// bound too.
const MAX_BATCH: usize = 1_024;

/// The recorder thread's name.
///
/// What `ps` and a debugger show.
const THREAD_NAME: &str = "dch-telemetry";

/// The most of the recorder's own records a sink may have waiting: a sink
/// that fails every write keeps the newest of what was said about it, and
/// no more.
///
/// Sixty-four is far more than a healthy run ever queues and small
/// enough that a dead sink's backlog costs nothing; the oldest go first,
/// since the newest reports say the most about now.
const MAX_PENDING_NOTICES: usize = 64;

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

    /// The records the queue delivered to the sinks; the recorder's own
    /// notices are not counted.
    ///
    /// Counted as records leave the queue for the sinks, whichever sinks take
    /// them; a record every sink refuses is still written, in this sense,
    /// because the recorder did its part.
    pub written: u64,

    /// The records a full or closed queue turned away.
    ///
    /// A gap in the sequence, and the sum of the drop reports.
    pub dropped: u64,

    /// The sink errors counted during the run.
    ///
    /// Flushes and finishes included.
    pub sink_errors: u64,

    /// Whether the recorder itself confirmed these numbers; `false` when
    /// it did not answer `shutdown` in time.
    ///
    /// True only when the recorder itself answered the stop request with
    /// these numbers; `false` means the handle read its counters while
    /// the recorder was still finishing — a stuck sink, usually — and the
    /// figures are as good as the last moment the recorder updated them.
    pub flushed: bool,
}

/// What travels down the queue: a record, or the request to stop.
///
/// One channel, so the stop request takes its place behind the records already
/// queued, and the drain is simply everything that precedes it.
pub(crate) enum Item {
    /// One record, stamped by its producer.
    ///
    /// Complete except for the scrubbing and capping the recorder does.
    Record(Record),

    /// Stop, drain, finish, and answer here.
    ///
    /// The reply carries the shutdown report.
    Stop(Sender<ShutdownReport>),
}

/// Starts the recorder.
///
/// A unit struct: everything it does is in [`Recorder::spawn`].
pub struct Recorder;

impl Recorder {
    /// Start the recorder thread behind a handle, or return the disabled
    /// handle when there is nothing to do.
    ///
    /// `Detail::Off` means no recorder whatever the sinks: the policy
    /// records no kind, so there is nothing for a thread to write, and the
    /// disabled handle is returned with no join handle. Anything else
    /// starts one thread, named `dch-telemetry`, over the system clock,
    /// and the sinks move into it.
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
    ) -> (TelemetryHandle, Option<JoinHandle<()>>) {
        Self::spawn_with_clock(options, sinks, Arc::new(SystemClock::default()))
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
        let shared = Arc::new(Shared::new(policy, clock));
        let (tx, rx) = mpsc::sync_channel(queue.max(1));
        let inner = Arc::new(Inner::new(tx, Arc::clone(&shared)));
        let settings = RunnerSettings {
            redactor: Redactor::new(redaction, max_field_bytes),
            flush_every: flush_ms.saturating_mul(NANOS_PER_MILLI),
            snapshot_every: snapshot_secs.saturating_mul(NANOS_PER_SEC),
        };
        let runner = Runner::new(Arc::clone(&shared), rx, sinks, settings);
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
    /// rather than moved.
    #[cfg(test)]
    pub(crate) fn spawn_for_test(
        options: &TelemetryOptions,
        sinks: Vec<Box<dyn Sink>>,
        clock: SharedClock,
    ) -> (TelemetryHandle, Option<JoinHandle<()>>) {
        Self::spawn_with_clock(options.clone(), sinks, clock)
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

/// What the thread takes from the options, as the shared state takes the
/// rest.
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

    /// The snapshot interval in nanoseconds; zero switches it off.
    ///
    /// Checked once per tick against the monotonic clock, after the flush.
    snapshot_every: u64,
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

    /// The last error text reported for this sink, so a repeated failure
    /// is reported once.
    ///
    /// The error's `Display` text, compared as a string: the same failure
    /// twice is reported once, a different one is reported again. Never
    /// cleared — a sink that recovers and fails the same way later has
    /// failed the same way.
    last_error: Option<String>,

    /// The refusals already counted in a drop report.
    ///
    /// The next report counts the difference.
    reported_refused: u64,

    /// The recorder's own records waiting for this sink to take them.
    ///
    /// Notices wait here until a write takes them; a failed write hands
    /// the whole list back, and a disabled sink drops it. Bounded by
    /// [`MAX_PENDING_NOTICES`].
    pending: Vec<Record>,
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

    /// The session learned from the last `run.start`.
    ///
    /// A change rekeys every sink.
    session: Option<Uuid>,

    /// The drops already counted in a report.
    ///
    /// The next report counts the difference.
    reported_dropped: u64,

    /// The stop request, once received.
    ///
    /// Kept until the drain is done, then answered.
    stop: Option<Sender<ShutdownReport>>,

    /// Every stop request that arrived after the one being acted on.
    ///
    /// Each carries its own reply channel; they are answered with the
    /// final report once the recorder has finished, so a second caller
    /// is told the truth about the drain rather than losing its answer to
    /// an overwritten sender.
    surplus_stops: Vec<Sender<ShutdownReport>>,

    /// Whether a dispatch is on the stack.
    ///
    /// The invariant that keeps the drain a loop: a dispatch writes and
    /// returns, and never drains or delivers — the callers do. Checked
    /// under `debug_assert`, so a regression that re-enters the drain
    /// fails the suite in a debug build rather than the process in the
    /// field, where a deep enough nesting would overflow the stack.
    dispatching: bool,
}

impl Runner {
    /// Assemble the thread's state before the thread exists.
    ///
    /// Every sink starts active with nothing remembered about it — no
    /// error, no refusals, nothing pending — and the timers come from the
    /// settings as given. The session is unknown until the first
    /// `run.start` is dispatched, and no stop request has arrived.
    fn new(
        shared: Arc<Shared>,
        rx: Receiver<Item>,
        sinks: Vec<Box<dyn Sink>>,
        settings: RunnerSettings,
    ) -> Self {
        Self {
            shared,
            rx,
            sinks: sinks
                .into_iter()
                .map(|sink| SinkState {
                    sink,
                    active: true,
                    last_error: None,
                    reported_refused: 0,
                    pending: Vec::new(),
                })
                .collect(),
            redactor: settings.redactor,
            flush_every: settings.flush_every,
            snapshot_every: settings.snapshot_every,
            session: None,
            reported_dropped: 0,
            stop: None,
            surplus_stops: Vec::new(),
            dispatching: false,
        }
    }

    /// The loop: wait, drain, dispatch, tick — until a stop request or
    /// the last handle's departure.
    ///
    /// Each pass waits up to [`TICK`] for the queue. A record starts a
    /// batch that `drain` tops up; a stop request is kept for the loop's
    /// condition and honoured after the batch in hand is dispatched; a
    /// closed queue — every handle dropped — ends the loop the same way.
    /// After every pass the timers are checked.
    ///
    /// On the way out the queue is drained dry, the drops are reported,
    /// whatever was queued behind that report is drained too, the pending
    /// notices are delivered, every sink is flushed and then finished, and
    /// every stop request is answered with the final counters. A caller
    /// that stopped waiting before the answer is noted in the debug log
    /// and nothing more: the exit it asked for has happened.
    fn run(mut self) {
        let started = self.shared.mono();
        let mut last_flush = started;
        let mut last_snapshot = started;
        while self.stop.is_none() {
            match self.rx.recv_timeout(TICK) {
                Ok(Item::Stop(stop)) => self.take_stop(stop),
                Ok(Item::Record(record)) => {
                    let mut batch = vec![record];
                    self.drain(&mut batch);
                    self.dispatch(&mut batch);
                    self.settle();
                }
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => break,
            }
            self.on_tick(&mut last_flush, &mut last_snapshot);
        }
        self.drain_all();
        self.report_drops();
        self.drain_all();
        self.deliver_pending();
        self.flush_all();
        self.finish_all();
        let mut answerable = std::mem::take(&mut self.surplus_stops);
        answerable.extend(self.stop.take());
        for stop in answerable {
            if stop.send(self.shared.report(true)).is_err() {
                tracing::debug!(
                    target: "dch::telemetry",
                    "a shutdown caller stopped waiting before the report"
                );
            }
        }
    }

    /// Keep a stop request: the first one for the loop to act on, every
    /// later one to be answered with the final report once it has.
    ///
    /// Two handles may ask the recorder to stop at once, and both replies
    /// deserve the same truth; a later request never displaces the one
    /// the loop is already acting on.
    fn take_stop(&mut self, stop: Sender<ShutdownReport>) {
        if self.stop.is_some() {
            self.surplus_stops.push(stop);
        } else {
            self.stop = Some(stop);
        }
    }

    /// Top `batch` up from the queue without waiting, to the batch bound.
    ///
    /// Only what is already queued is taken; the queue is never waited on
    /// here. A stop request met on the way is kept for the loop to act on
    /// after the batch is dispatched, and a closed queue simply ends the
    /// drain — the loop sees the same condition on its next wait.
    fn drain(&mut self, batch: &mut Vec<Record>) {
        while batch.len() < MAX_BATCH {
            match self.rx.try_recv() {
                Ok(Item::Record(record)) => batch.push(record),
                Ok(Item::Stop(stop)) => self.take_stop(stop),
                Err(TryRecvError::Empty | TryRecvError::Disconnected) => return,
            }
        }
    }

    /// Everything still queued, dispatched in bounded batches.
    ///
    /// Everything queued, dispatched in bounded batches, until the queue
    /// is observed empty: the shutdown drain, the first thing every tick
    /// does, and the body of [`settle`](Self::settle).
    ///
    /// A loop rather than anything nested — each batch is dispatched and
    /// the queue asked again — so a producer that keeps refilling the
    /// queue costs iterations, never stack.
    fn drain_all(&mut self) {
        loop {
            let mut batch = Vec::new();
            self.drain(&mut batch);
            if batch.is_empty() {
                return;
            }
            self.dispatch(&mut batch);
        }
    }

    /// Pass one batch through the recorder's whole care.
    ///
    /// Every record is scrubbed and capped in place — the one place a
    /// payload is inspected — its envelope strings (`call_id`, `span`)
    /// scrubbed and capped the same way, and the record counted as
    /// written. When a `run.start`
    /// in the batch names a new session, three things happen in order:
    /// the records before it in the batch are written, so a session's
    /// trailing records land in the old session's file; the sinks are
    /// rekeyed; and the records from it on get the new session even when
    /// a producer stamped them before the switch was published. Then the
    /// rest goes to every active sink, and a batch that ended a run or a
    /// turn flushes the sinks, so a reader never waits for the interval
    /// to see a turn's end. The recorder's own notices — a sink's failure,
    /// a drop report — are left pending for [`settle`](Self::settle), which
    /// delivers them once the queue behind the batch is written; a
    /// dispatch never drains or delivers itself, so no frame of the
    /// thread's stack waits on how long producers keep the queue full.
    fn dispatch(&mut self, batch: &mut [Record]) {
        debug_assert!(
            !self.dispatching,
            "a dispatch must not nest: the callers drain, the dispatch writes"
        );
        self.dispatching = true;
        let mut switches: Vec<(usize, Uuid)> = Vec::new();
        for (index, record) in batch.iter_mut().enumerate() {
            self.redactor.scrub_and_cap(&mut record.data);
            if let Some(call_id) = &mut record.call_id {
                *call_id = self.redactor.scrub_text(call_id);
            }
            if let Some(span) = &mut record.span {
                *span = self.redactor.scrub_text(span);
            }
            if let Some(new) = self.track_session(record) {
                switches.push((index, new));
            }
            self.shared.count_written();
        }
        let mut start = 0;
        for (index, new) in switches {
            self.write_to_sinks(batch.get(start..index).unwrap_or(&[]));
            self.rekey_sinks(new);
            if let Some(after) = batch.get_mut(index..) {
                for record in after {
                    record.session = Some(new);
                }
            }
            start = index;
        }
        self.write_to_sinks(batch.get(start..).unwrap_or(&[]));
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
    /// written — after every record with a smaller sequence number than
    /// theirs, so the file stays in `seq` order.
    fn settle(&mut self) {
        self.drain_all();
        self.deliver_pending();
    }

    /// Learn the session a `run.start` names, and stamp it forward.
    ///
    /// The id is read from the record's `data.session` when the emitter
    /// wrote one, else from the envelope's own `session`. A change is
    /// published to the handles and answered to `dispatch`, which rekeys
    /// the sinks only after the records before the switch in the batch
    /// are written — the order that keeps a session's trailing records
    /// out of the next session's file. A record whose envelope has no
    /// session, because it was stamped before the id was known, gets the
    /// current one, so it lands in the same file as the rest of its run.
    fn track_session(&mut self, record: &mut Record) -> Option<Uuid> {
        let mut learned_now = None;
        if record.kind == Kind::RunStart {
            let learned = session_named(&record.data).or(record.session);
            if let Some(session) = learned
                && self.session != Some(session)
            {
                self.session = Some(session);
                self.shared.set_session(Some(session));
                learned_now = Some(session);
            }
        }
        if record.session.is_none() {
            record.session = self.session;
        }
        learned_now
    }

    /// Hand one batch to every active sink, in order.
    ///
    /// A sink that takes the whole batch gets the original slice: the file
    /// sink takes everything, and a clone of every record's payload for
    /// its sake would be the recorder's largest cost. A sink that takes
    /// only part of a batch gets that part, cloned — the only case that
    /// needs a copy — and a sink that takes none of it is skipped. A
    /// sink's error is counted and reported through [`sink_failed`]; the
    /// batch is not retried, and no other sink is affected.
    fn write_to_sinks(&mut self, records: &[Record]) {
        let mut said: Vec<Record> = Vec::new();
        for state in &mut self.sinks {
            if !state.active {
                continue;
            }
            let accepted = records
                .iter()
                .filter(|record| state.sink.accepts(record.kind))
                .count();
            if accepted == 0 {
                continue;
            }
            let result = if accepted == records.len() {
                state.sink.write_batch(records)
            } else {
                let taken: Vec<Record> = records
                    .iter()
                    .filter(|record| state.sink.accepts(record.kind))
                    .cloned()
                    .collect();
                state.sink.write_batch(&taken)
            };
            if let Err(error) = result {
                sink_failed(&self.shared, &mut said, state, &error);
            }
        }
        self.distribute(&said);
    }

    /// Tell every active sink the session its following records belong to.
    ///
    /// Called when a `run.start` names a session other than the one the
    /// recorder knows; the file sink moves its staged file into the
    /// session's directory on this call. The session being left has its
    /// cap refusals reported first, since a sink that rekeys starts its
    /// counter over and a difference taken after that would never see
    /// them. A sink that cannot rekey is counted and reported like any
    /// other failure, and the run goes on.
    fn rekey_sinks(&mut self, session: Uuid) {
        self.report_drops();
        let mut said: Vec<Record> = Vec::new();
        for state in &mut self.sinks {
            if state.active
                && let Err(error) = state.sink.rekey(Some(session))
            {
                sink_failed(&self.shared, &mut said, state, &error);
            } else if state.active {
                state.reported_refused = state.sink.refused();
            }
        }
        self.distribute(&said);
    }

    /// Hand every active sink the recorder's own records waiting for it.
    ///
    /// Run after every dispatch and on the timers, so a notice is written
    /// with the batch that follows it rather than in a write of its own.
    /// A write that fails hands the notices back to the sink, to be tried
    /// again with the next batch, and is not counted: the sink's failure
    /// was counted and reported when it failed the batch that produced
    /// the notice, and a retry is not a new failure. A sink that answers
    /// `Disabled` is taken out of the run and drops what it was waiting
    /// for.
    fn deliver_pending(&mut self) {
        if self.sinks.iter().all(|state| state.pending.is_empty()) {
            return;
        }
        let mut said: Vec<Record> = Vec::new();
        for state in &mut self.sinks {
            if !state.active || state.pending.is_empty() {
                continue;
            }
            let pending = std::mem::take(&mut state.pending);
            match state.sink.write_batch(&pending) {
                Ok(()) => {}
                Err(error) if matches!(error, SinkError::Disabled(_)) => {
                    sink_failed(&self.shared, &mut said, state, &error);
                }
                Err(_) => state.pending = pending,
            }
        }
        self.distribute(&said);
    }

    /// Queue the recorder's own records on every active sink.
    ///
    /// Each sink keeps at most the newest [`MAX_PENDING_NOTICES`] of them:
    /// a sink that fails every write would otherwise accumulate the whole
    /// run's reports about itself. Delivery is `deliver_pending`'s; this
    /// only appends.
    fn distribute(&mut self, notices: &[Record]) {
        for state in &mut self.sinks {
            if !state.active {
                continue;
            }
            for record in notices {
                state.pending.push(record.clone());
            }
            while state.pending.len() > MAX_PENDING_NOTICES {
                state.pending.remove(0);
            }
        }
    }

    /// Check the timers once per pass of the loop, after draining the
    /// queue.
    ///
    /// On the flush interval the drops since the last report are reported
    /// and every sink is flushed; on the snapshot interval, when one is
    /// configured at all, a `metrics.snapshot` is emitted and the sinks
    /// are flushed again behind it, so the record is on the disk with the
    /// tick that made it. A timer's
    /// last-fired mark moves to now when it fires, so a long dispatch
    /// delays the next firing by its own length rather than catching up
    /// in a burst. The drain comes first so that a record the recorder
    /// stamps here has no queued record behind it with a smaller number.
    fn on_tick(&mut self, last_flush: &mut u64, last_snapshot: &mut u64) {
        self.drain_all();
        let now = self.shared.mono();
        if now.saturating_sub(*last_flush) >= self.flush_every {
            self.report_drops();
            self.deliver_pending();
            self.flush_all();
            *last_flush = now;
        }
        if self.snapshot_every > 0 && now.saturating_sub(*last_snapshot) >= self.snapshot_every {
            self.snapshot();
            self.deliver_pending();
            self.flush_all();
            *last_snapshot = now;
        }
    }

    /// Report what was dropped since the last report, as one
    /// `telemetry.dropped` record.
    ///
    /// Queue-full drops come from the handles' counter, cap refusals from
    /// each sink's; both are differences against the last report, so a
    /// quiet recorder writes nothing. The record is one of the recorder's
    /// own and travels through the pending notices; no sink refuses a
    /// `telemetry` kind, so it is never itself dropped.
    fn report_drops(&mut self) {
        let total = self.shared.dropped();
        let queue_full = total.saturating_sub(self.reported_dropped);
        let mut session_cap = 0_u64;
        for state in &mut self.sinks {
            let refused = state.sink.refused();
            session_cap =
                session_cap.saturating_add(refused.saturating_sub(state.reported_refused));
            state.reported_refused = refused;
        }
        if queue_full == 0 && session_cap == 0 {
            return;
        }
        self.reported_dropped = total;
        let data = json!({ "queue_full": queue_full, "session_cap": session_cap });
        let notice = self.shared.stamp(Parts {
            kind: Kind::TelemetryDropped,
            turn: None,
            call_id: None,
            span: None,
            data,
        });
        self.distribute(std::slice::from_ref(&notice));
    }

    /// Emit a `metrics.snapshot` with the recorder's own figures.
    ///
    /// `data.telemetry` carries the records written, the drops so far, and
    /// the bytes each active sink has written, as an array of `{sink,
    /// bytes}` so two sinks of a kind stay apart. Like every record the
    /// recorder makes, it is stamped under the sending lock and queued on
    /// the sinks' pending lists.
    fn snapshot(&mut self) {
        let bytes: Vec<Value> = self
            .sinks
            .iter()
            .filter(|state| state.active)
            .map(|state| {
                json!({
                    "sink": state.sink.name(),
                    "bytes": state.sink.bytes_written(),
                })
            })
            .collect();
        let data = json!({
            "telemetry": {
                "records": self.shared.written(),
                "dropped": self.shared.dropped(),
                "bytes": bytes,
            }
        });
        let notice = self.shared.stamp(Parts {
            kind: Kind::MetricsSnapshot,
            turn: None,
            call_id: None,
            span: None,
            data,
        });
        self.distribute(std::slice::from_ref(&notice));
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
                sink_failed(&self.shared, &mut said, state, &error);
            }
        }
        self.distribute(&said);
    }

    /// Finish every active sink: the last call each one gets.
    ///
    /// A sink's `finish` makes what it wrote durable; it runs once, at the
    /// end of the thread, after the final flush. An error here is counted
    /// but reported nowhere — the notice would have no batch to travel
    /// with and no sink left to take it. A sink disabled earlier is left
    /// alone.
    fn finish_all(&mut self) {
        let mut said: Vec<Record> = Vec::new();
        for state in &mut self.sinks {
            if state.active
                && let Err(error) = state.sink.finish()
            {
                sink_failed(&self.shared, &mut said, state, &error);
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

/// Count one sink failure and say so, once per distinct error text.
///
/// Every error is counted on the shared state for the shutdown report. A
/// [`SinkError::Disabled`] takes the sink out of the run then and there;
/// any other leaves it in, since a flaky disk may come back. The
/// `telemetry.sink` record naming the sink and carrying the error's own
/// words is queued for the caller to distribute — but only when the text
/// differs from the last one reported for this sink, so a sink failing
/// every batch does not say so every batch.
fn sink_failed(
    shared: &Shared,
    notices: &mut Vec<Record>,
    state: &mut SinkState,
    error: &SinkError,
) {
    shared.count_sink_error();
    if matches!(error, SinkError::Disabled(_)) {
        state.active = false;
    }
    let text = error.to_string();
    if state.last_error.as_deref() == Some(text.as_str()) {
        return;
    }
    let name = state.sink.name();
    state.last_error = Some(text.clone());
    let data = json!({ "sink": name, "event": if state.active { "failed" } else { "disabled" }, "error": text });
    notices.push(shared.stamp(Parts {
        kind: Kind::TelemetrySink,
        turn: None,
        call_id: None,
        span: None,
        data,
    }));
}

#[cfg(test)]
mod tests {
    use std::time::Instant;

    use serde_json::json;

    use super::*;
    use crate::config::{ContentPolicy, FileSinkOptions};
    use crate::record::{Parts, Recorded};
    use crate::sink::file::FileSink;
    use crate::test_support::{
        Behaviour, Gate, ManualClock, RecordingSink, SESSION_X, SESSION_Y, SharedSink, wait_until,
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

    #[test]
    fn an_off_handle_records_nothing_and_spawns_no_thread() {
        let (handle, join) = Recorder::spawn(TelemetryOptions::defaults(), Vec::new());
        assert!(join.is_none(), "no thread");
        assert!(!handle.is_on());
        assert!(!handle.records(Kind::TurnEnd));
        assert_eq!(handle.record(one(Kind::TurnEnd)), Recorded::Skipped);
        assert_eq!(
            handle.shutdown(Duration::from_millis(1)),
            ShutdownReport::default()
        );
    }

    #[test]
    fn records_reach_the_sink_in_order_with_contiguous_sequence_numbers() {
        let sink = Arc::new(RecordingSink::new("order"));
        let (handle, join) =
            Recorder::spawn(on_options(), vec![Box::new(SharedSink(Arc::clone(&sink)))]);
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
                            Recorded::Queued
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
            }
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
        let (handle, join) =
            Recorder::spawn(options, vec![Box::new(SharedSink(Arc::clone(&sink)))]);
        assert_eq!(handle.record(one(Kind::TurnEnd)), Recorded::Queued);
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
        assert_eq!(report.dropped, 1);
        assert_eq!(report.queued, 9);
        assert_eq!(
            report.written, 9,
            "the nine records the queue took; the drop report is the recorder's own"
        );
        assert!(report.flushed);
        let taken = sink.records();
        let dropped: Vec<&Record> = taken
            .iter()
            .filter(|record| record.kind == Kind::TelemetryDropped)
            .collect();
        assert_eq!(dropped.len(), 1, "one telemetry.dropped record");
        assert_eq!(dropped[0].data["queue_full"], json!(1));
        assert_eq!(dropped[0].data["session_cap"], json!(0));
    }

    #[test]
    fn shutdown_drains_flushes_and_answers_within_its_bound() {
        let dir = tempfile::tempdir().expect("a tempdir");
        let file = FileSinkOptions {
            dir: Some(dir.path().join("telemetry")),
            ..FileSinkOptions::new("drain".to_string())
        };
        let sink = FileSink::new(&file, dir.path()).expect("the file sink opens");
        let (handle, join) = Recorder::spawn(on_options(), vec![Box::new(sink)]);
        let mut start = one(Kind::RunStart);
        start.data = json!({ "session": SESSION_X.to_string() });
        assert_eq!(handle.record(start), Recorded::Queued);
        assert_eq!(
            handle.session(),
            Some(SESSION_X),
            "a run.start publishes its session as it is sent, before the recorder has seen it"
        );
        for _ in 1..10_000 {
            assert_eq!(handle.record(one(Kind::TurnEnd)), Recorded::Queued);
        }
        let started = Instant::now();
        let report = handle.shutdown(Duration::from_secs(2));
        let took = started.elapsed();
        if let Some(join) = join {
            join.join().expect("the recorder exits");
        }
        assert!(report.flushed, "{report:?}");
        assert_eq!(report.written, 10_000);
        assert_eq!(report.dropped, 0);
        assert!(took < Duration::from_secs(2), "within its bound: {took:?}");
        assert_eq!(
            handle.session(),
            Some(SESSION_X),
            "learned from the run start"
        );
        let path = dir
            .path()
            .join("telemetry")
            .join(SESSION_X.to_string())
            .join("events.jsonl");
        let text = std::fs::read_to_string(&path).expect("the session file");
        assert!(text.ends_with('\n'), "the file ends with a newline");
        assert_eq!(text.lines().count(), 10_000);
        let last: Record = serde_json::from_str(text.lines().next_back().expect("a last line"))
            .expect("it parses");
        assert_eq!(last.seq, 10_000);
        assert_eq!(
            last.session,
            Some(SESSION_X),
            "stamped before the session was known, filled in by the recorder"
        );
    }

    #[test]
    fn a_stuck_sink_costs_shutdown_only_its_bound() {
        let sink = Arc::new(RecordingSink::with_behaviour(
            "stuck",
            Behaviour::SlowFinish(Duration::from_secs(5)),
        ));
        let (handle, join) =
            Recorder::spawn(on_options(), vec![Box::new(SharedSink(Arc::clone(&sink)))]);
        assert_eq!(handle.record(one(Kind::TurnEnd)), Recorded::Queued);
        assert!(wait_until(Duration::from_secs(5), || sink.records().len() == 1));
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
        let (handle, join) = Recorder::spawn(
            on_options(),
            vec![
                Box::new(SharedSink(Arc::clone(&first))),
                Box::new(SharedSink(Arc::clone(&second))),
            ],
        );
        for _ in 0..3 {
            assert_eq!(handle.record(one(Kind::TurnEnd)), Recorded::Queued);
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
        assert_eq!(notices[0].data["sink"], json!("first"));
        assert_eq!(notices[0].data["event"], json!("disabled"));
        assert_eq!(notices[0].data["error"], json!("bad configuration"));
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
        let (handle, join) = Recorder::spawn(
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
        assert_eq!(
            picky.batches(),
            whole.batches(),
            "both sinks see the same batches"
        );
    }

    #[test]
    fn an_io_error_keeps_the_sink_and_is_reported_once() {
        let sink = Arc::new(RecordingSink::with_behaviour(
            "flaky",
            Behaviour::Fail("disk full"),
        ));
        let (handle, join) =
            Recorder::spawn(on_options(), vec![Box::new(SharedSink(Arc::clone(&sink)))]);
        for _ in 0..3 {
            let _taken = handle.record(one(Kind::TurnEnd));
        }
        assert!(wait_until(Duration::from_secs(5), || sink.batches() >= 3));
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
        assert_eq!(notices[0].data["event"], json!("failed"));
        assert_eq!(notices[0].data["error"], json!("disk full"));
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
        let (handle, join) =
            Recorder::spawn(on_options(), vec![Box::new(SharedSink(Arc::clone(&sink)))]);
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
            1
        );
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
        );
        assert_eq!(handle.record(one(Kind::TurnEnd)), Recorded::Queued);
        assert!(wait_until(Duration::from_secs(5), || sink.records().len() == 1));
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
        assert!(wait_until(Duration::from_secs(5), || {
            sink.records()
                .iter()
                .any(|record| record.kind == Kind::MetricsSnapshot)
        }));
        let snapshot = sink
            .records()
            .into_iter()
            .find(|record| record.kind == Kind::MetricsSnapshot)
            .expect("the snapshot");
        assert_eq!(snapshot.data["telemetry"]["records"], json!(1));
        assert_eq!(snapshot.data["telemetry"]["dropped"], json!(0));
        assert_eq!(
            snapshot.data["telemetry"]["bytes"],
            json!([{ "sink": "clocked", "bytes": 0 }]),
            "one named figure per active sink"
        );
        assert!(handle.shutdown(Duration::from_secs(2)).flushed);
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
        let (handle, join) = Recorder::spawn(on_options(), vec![Box::new(sink)]);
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
            text.contains("[REDACTED:api_key]"),
            "the key is hidden by its prefix: {text}"
        );
    }

    #[test]
    fn a_secret_in_an_envelope_string_never_reaches_a_sink() {
        let sink = Arc::new(RecordingSink::new("envelope"));
        let (handle, join) =
            Recorder::spawn(on_options(), vec![Box::new(SharedSink(Arc::clone(&sink)))]);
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
            "the envelope's span path is scrubbed like the call id"
        );
        assert_eq!(
            call_id, "[REDACTED:api_key]",
            "a secret in an envelope string is hidden before any sink sees it"
        );
    }

    #[test]
    fn dropping_the_last_handle_stops_the_recorder() {
        let sink = Arc::new(RecordingSink::new("left"));
        let join = {
            let (handle, join) =
                Recorder::spawn(on_options(), vec![Box::new(SharedSink(Arc::clone(&sink)))]);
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
        assert!(join.is_none());
        assert_eq!(
            handle.record(one(Kind::TurnEnd)),
            Recorded::Skipped,
            "and the records are not counted as dropped either"
        );
        assert_eq!(
            handle.shutdown(Duration::from_millis(1)),
            ShutdownReport::default()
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
        let (handle, join) =
            Recorder::spawn(options, vec![Box::new(SharedSink(Arc::clone(&sink)))]);
        assert!(
            !handle.is_on(),
            "`Off` means no recorder, whatever was configured"
        );
        assert!(join.is_none(), "and no thread");
        assert_eq!(handle.record(one(Kind::TurnEnd)), Recorded::Skipped);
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
        ));
        let (tx, rx) = mpsc::sync_channel(8);
        let settings = RunnerSettings {
            redactor: Redactor::new(crate::config::Redaction::Common, 65_536),
            flush_every: u64::MAX,
            snapshot_every: 0,
        };
        let mut runner = Runner::new(Arc::clone(&shared), rx, vec![Box::new(sink)], settings);
        // X's own run start went through first, as it would in a run, so
        // the sink was rekeyed to X and the handles stamp X from then on.
        tx.send(Item::Record(shared.stamp(Parts {
            kind: Kind::RunStart,
            turn: None,
            call_id: None,
            span: None,
            data: json!({ "session": SESSION_X.to_string() }),
        })))
        .expect("the runner is listening");
        runner.drain_all();
        assert_eq!(shared.session(), Some(SESSION_X));
        // One batch, exactly as a fast producer would queue it behind a
        // busy recorder: X's run end, the switch to Y, and a record the
        // producer stamped before the switch was published.
        for record in [
            shared.stamp(Parts {
                kind: Kind::RunEnd,
                turn: None,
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
        runner.finish_all();
        drop(tx);
        let x_file = root.join(SESSION_X.to_string()).join("events.jsonl");
        let y_file = root.join(SESSION_Y.to_string()).join("events.jsonl");
        assert_eq!(
            lines_of(&x_file)
                .iter()
                .map(|record| record.kind)
                .collect::<Vec<_>>(),
            [Kind::RunStart, Kind::RunEnd],
            "X's run start and its trailing record are filed under X"
        );
        let y_records = lines_of(&y_file);
        assert_eq!(
            y_records
                .iter()
                .map(|record| record.kind)
                .collect::<Vec<_>>(),
            [Kind::RunStart, Kind::TurnEnd],
            "and the new run's records under Y"
        );
        assert_eq!(
            y_records
                .iter()
                .map(|record| record.session)
                .collect::<Vec<_>>(),
            [Some(SESSION_Y), Some(SESSION_Y)],
            "the stale id the producer stamped is corrected to the learned session"
        );
    }

    #[test]
    fn a_turn_end_flushes_without_waiting_for_the_interval() {
        let sink = Arc::new(RecordingSink::new("prompt"));
        let options = TelemetryOptions {
            flush_ms: 10_000,
            ..on_options()
        };
        let (handle, join) =
            Recorder::spawn(options, vec![Box::new(SharedSink(Arc::clone(&sink)))]);
        let _taken = handle.record(one(Kind::TurnEnd));
        assert!(wait_until(Duration::from_secs(5), || sink.records().len() == 1));
        assert!(
            wait_until(Duration::from_secs(2), || sink.flushes() >= 1),
            "the turn's end flushes the sink; ten seconds of interval did not pass"
        );
        assert!(handle.shutdown(Duration::from_secs(5)).flushed);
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
        let (handle, join) = Recorder::spawn_for_test(&options, vec![Box::new(sink)], clock);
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
        assert!(wait_until(Duration::from_secs(5), || sink_lines(&root)
            .len()
            >= 6));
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
        assert!(handle.shutdown(Duration::from_secs(5)).flushed);
        if let Some(join) = join {
            join.join().expect("the recorder exits");
        }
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

    /// A sink that holds its first batch until a gate opens, fails that
    /// batch, and keeps every one after it.
    struct StumblingSink {
        gate: Arc<Gate>,
        records: Arc<std::sync::Mutex<Vec<Record>>>,
        /// Counted as a batch enters `write_batch`, before the gate.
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
        let (handle, join) = Recorder::spawn(on_options(), vec![Box::new(sink)]);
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
        assert!(handle.shutdown(Duration::from_secs(5)).flushed);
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
        let (handle, join) =
            Recorder::spawn(on_options(), vec![Box::new(SharedSink(Arc::clone(&sink)))]);
        let _taken = handle.record(one(Kind::TurnEnd));
        assert!(
            wait_until(Duration::from_secs(5), || sink.batches() == 1),
            "the recorder is inside the sink's batch"
        );
        let (first, second) = (handle.clone(), handle);
        let first = std::thread::spawn(move || first.shutdown(Duration::from_secs(5)));
        let second = std::thread::spawn(move || second.shutdown(Duration::from_secs(5)));
        // Both stop requests are sent before the gate opens: the recorder
        // is still inside the blocked batch and cannot have read either.
        std::thread::sleep(Duration::from_millis(100));
        gate.open();
        let first = first.join().expect("the first caller returns");
        let second = second.join().expect("the second caller returns");
        assert!(first.flushed, "the first stop is answered: {first:?}");
        assert!(
            second.flushed,
            "the surplus stop is answered too: {second:?}"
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
        let (handle, join) = Recorder::spawn(on_options(), vec![Box::new(sink)]);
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
        assert!(handle.shutdown(Duration::from_secs(5)).flushed);
        if let Some(join) = join {
            join.join().expect("the recorder exits");
        }
        let report = lines_of(&root.join(SESSION_Y.to_string()).join("events.jsonl"));
        let caps: Vec<u64> = report
            .iter()
            .filter(|record| record.kind == Kind::TelemetryDropped)
            .map(|record| record.data["session_cap"].as_u64().expect("a figure"))
            .collect();
        assert!(
            caps.contains(&3),
            "the three refusals of the session being left are reported: {report:?}"
        );
    }
}
