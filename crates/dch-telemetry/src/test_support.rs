//! Test doubles: a record builder, a sink that keeps what it is handed and
//! can be told to misbehave, and a clock the tests set by hand.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};
use uuid::Uuid;

use crate::record::{Kind, Parts, Record};
use crate::recorder::Clock;
use crate::sink::{Sink, SinkError};

/// A record of `kind` numbered `seq`, stamped from the epoch plus `seq`
/// milliseconds on both clocks, with no session.
///
/// The stamps are a function of the sequence number alone, so a test can
/// predict a record's `ts`, `ts_us` and `mono_ns` from `seq`, and no two
/// records within `chrono`'s range share a timestamp. The payload is an
/// empty object; a test that needs content sets `data` after the call. A
/// `seq` past the range `chrono` can represent stamps the epoch instead,
/// since no later instant exists to saturate at.
#[must_use]
pub fn record(seq: u64, kind: Kind) -> Record {
    let millis = i64::try_from(seq).unwrap_or(i64::MAX);
    let ts = DateTime::<Utc>::UNIX_EPOCH
        .checked_add_signed(chrono::TimeDelta::milliseconds(millis))
        .unwrap_or(DateTime::<Utc>::UNIX_EPOCH);
    Record::stamped(
        Parts {
            kind,
            turn: None,
            call_id: None,
            span: None,
            data: serde_json::json!({}),
        },
        seq,
        ts,
        seq.saturating_mul(1_000_000),
        None,
    )
}

/// The first of two fixed session ids, the one the tests name X.
///
/// Fixed so a test can spell the directory a session's file lands in
/// without reading the id back from the record first.
pub const SESSION_X: Uuid = Uuid::from_u128(0x9827_6523_dbf9_4f9a_be98_4a8e_9b8b_75c0);
/// The second fixed session id, the one the tests name Y.
///
/// Deliberately unlike X in every group, so a test that confuses the two
/// cannot pass by coincidence.
pub const SESSION_Y: Uuid = Uuid::from_u128(0x1111_2222_3333_4444_5555_6666_7777_8888);

/// A gate a test opens from another thread.
///
/// A blocking sink waits on it, so a test can hold the recorder busy
/// while it fills the queue — the one way to make a full queue
/// deterministic. Opened once, it stays open; every waiter then returns
/// at once, and a `wait` after the opening never blocks.
#[derive(Debug, Default)]
pub struct Gate {
    /// Whether the gate has been opened.
    ///
    /// Read under the mutex the condvar waits on, so a `wait` cannot miss a
    /// concurrent `open` between checking the flag and sleeping.
    open: Mutex<bool>,
    /// What waiters sleep on until `open` wakes them.
    ///
    /// Paired with the mutex on the flag, as a condvar must be: the wait
    /// releases the lock while asleep and takes it back before checking the
    /// flag again.
    released: std::sync::Condvar,
}

impl Gate {
    /// Let everything waiting on the gate through, and everything that
    /// waits from now on.
    ///
    /// The flag is set under the lock before the wake-up, so no waiter can
    /// observe the notification without also observing the flag.
    pub fn open(&self) {
        *self
            .open
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = true;
        self.released.notify_all();
    }

    /// Block until the gate opens, or `limit` passes — whichever is first.
    ///
    /// The limit is the test's safety net rather than a feature: a gate that
    /// is never opened must not hang the recorder thread forever. A gate
    /// already open returns without waiting, so a sink may block on it in
    /// every batch and run freely once the test is done.
    pub fn wait(&self, limit: Duration) {
        let open = self
            .open
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if *open {
            return;
        }
        let waited = self
            .released
            .wait_timeout_while(open, limit, |open| !*open)
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        drop(waited);
    }
}

/// What the scripted sink does on its next calls.
///
/// Changed between calls with `set_behaviour`, so one test can watch a
/// sink fail, recover, and take records again. Each variant is read at
/// the start of a call, never in the middle of one.
#[derive(Debug, Clone)]
pub enum Behaviour {
    /// Take everything, as a healthy sink does.
    ///
    /// Flushes and finishes return at once.
    Keep,

    /// Wait for the gate in every `write_batch`, then take everything.
    ///
    /// Flushes and finishes are not held, so a test can shut the recorder
    /// down while the gate is still closed — the batch in progress is the
    /// one that waits.
    Block(Arc<Gate>),

    /// Fail every batch with an I/O error carrying this text.
    ///
    /// The sink stays in the run, as a real sink does after an I/O error, so
    /// the test can `set_behaviour` it back to `Keep` and watch it recover.
    Fail(&'static str),

    /// Fail every batch with `Disabled`, carrying this text.
    ///
    /// The recorder takes the sink out of the run on the first failure, so
    /// later batches never reach it; the text is what the `telemetry.sink`
    /// record carries.
    Disable(&'static str),

    /// Sleep this long in `finish`, the stuck sink.
    ///
    /// Batches and flushes run normally; only the last call stalls, which is
    /// how a test checks that `shutdown` returns within its bound while the
    /// recorder is still finishing.
    SlowFinish(Duration),
}

/// A sink that keeps every record it is handed and can be told to
/// misbehave.
///
/// Every counter and the record list sit behind mutexes, so a test reads
/// them while the recorder thread writes — through a clone of the
/// `Arc` the recorder was given, since the recorder owns the sink
/// itself. Nothing here blocks the recorder except on a `Block`
/// behaviour or a `SlowFinish`.
#[derive(Debug)]
pub struct RecordingSink {
    /// The name the sink reports in records and snapshots.
    ///
    /// Chosen by the test; two sinks in one test are told apart by it.
    name: &'static str,
    /// The one kind this sink takes, when it is picky; `None` takes all.
    ///
    /// Set by `accepting` before the sink is shared, and read on the
    /// recorder thread from then on, which is why it is not behind a
    /// mutex.
    accepts_only: Option<Kind>,
    /// Every record the sink took, in the order it was handed them.
    ///
    /// A failed batch adds nothing; a batch refused by the session cap never
    /// reaches the sink at all. Cloned out by `records`, since the test
    /// reads it while the recorder may still be writing.
    records: Mutex<Vec<Record>>,
    /// What the sink does on its next call.
    ///
    /// Read at the start of every call and changeable between calls through
    /// a shared handle, which is why it is the one setting behind a lock.
    behaviour: Mutex<Behaviour>,
    /// How many times the sink was flushed.
    ///
    /// Counted on every `flush`, so a test can tell the flush interval from
    /// the one flush before `finish`.
    flushes: Mutex<u64>,
    /// How many batches the sink was handed, taken or refused.
    ///
    /// Counted before the behaviour is applied, so a failed batch counts
    /// here while adding nothing to `records` — the difference between the
    /// two is what a test reads to see a sink failing.
    batches: Mutex<u64>,
}

impl RecordingSink {
    /// A healthy sink called `name`: it takes everything and never fails.
    ///
    /// The starting point for the other constructors, and what a test uses
    /// when it only needs to see what the recorder wrote.
    #[must_use]
    pub fn new(name: &'static str) -> Self {
        Self {
            name,
            accepts_only: None,
            records: Mutex::new(Vec::new()),
            behaviour: Mutex::new(Behaviour::Keep),
            flushes: Mutex::new(0),
            batches: Mutex::new(0),
        }
    }

    /// A healthy sink called `name` that takes records of `kind` only.
    ///
    /// For the partial-batch path of the recorder's dispatch: a sink that
    /// takes some of a batch is handed a clone of that part, and this is
    /// the sink that proves it.
    #[must_use]
    pub fn accepting(name: &'static str, kind: Kind) -> Self {
        let mut sink = Self::new(name);
        sink.accepts_only = Some(kind);
        sink
    }

    /// A sink called `name` that behaves as `behaviour` from the start.
    ///
    /// For a sink that must fail or stall on its very first call, before
    /// the test has had a chance to `set_behaviour`.
    #[must_use]
    pub fn with_behaviour(name: &'static str, behaviour: Behaviour) -> Self {
        let sink = Self::new(name);
        *sink
            .behaviour
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = behaviour;
        sink
    }

    /// Change what the sink does from its next call on.
    ///
    /// Safe from the test thread while the recorder runs: the behaviour is
    /// read under its lock at the start of each call, so a change lands
    /// between calls and never inside one.
    pub fn set_behaviour(&self, behaviour: Behaviour) {
        *self
            .behaviour
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = behaviour;
    }

    /// Everything the sink was handed and took, in order.
    ///
    /// A clone, taken under the lock, so the test reads a consistent
    /// snapshot while the recorder thread may still be appending.
    #[must_use]
    pub fn records(&self) -> Vec<Record> {
        self.records
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// How many times the sink was flushed.
    ///
    /// Counted on every `flush`, before `finish` adds its own, so a test can
    /// tell the interval flushes from the final one.
    #[must_use]
    pub fn flushes(&self) -> u64 {
        *self
            .flushes
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// How many batches the sink was handed.
    ///
    /// Counted whether taken or refused, which is how a test waits for the
    /// recorder to be busy inside a batch: the count rises before the
    /// behaviour runs.
    #[must_use]
    pub fn batches(&self) -> u64 {
        *self
            .batches
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

impl RecordingSink {
    /// One batch, under the current behaviour.
    ///
    /// The batch is counted first, so a test polling `batches` knows the
    /// recorder has reached this sink even when the behaviour then blocks
    /// or fails. A `Keep` or `SlowFinish` sink appends the batch; `Block`
    /// waits first; `Fail` and `Disable` return without taking anything.
    fn take(&self, records: &[Record]) -> Result<(), SinkError> {
        let seen = self.batches().saturating_add(1);
        *self
            .batches
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = seen;
        let behaviour = self
            .behaviour
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        match behaviour {
            Behaviour::Keep | Behaviour::SlowFinish(_) => {}
            Behaviour::Block(gate) => gate.wait(Duration::from_secs(10)),
            Behaviour::Fail(text) => return Err(SinkError::Io(text.to_string())),
            Behaviour::Disable(text) => return Err(SinkError::Disabled(text.to_string())),
        }
        self.records
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .extend_from_slice(records);
        Ok(())
    }

    /// Count one flush.
    ///
    /// Shared by the two `Sink` implementations, which both answer `Ok`.
    fn flush_once(&self) {
        let seen = self.flushes().saturating_add(1);
        *self
            .flushes
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = seen;
    }

    /// The last call, under the current behaviour.
    ///
    /// Only `SlowFinish` does anything here: it sleeps, which is the stuck
    /// sink a shutdown test needs. Every behaviour otherwise returns at
    /// once, and nothing is flushed — the sink keeps its records in
    /// memory.
    fn finish_once(&self) {
        let behaviour = self
            .behaviour
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        if let Behaviour::SlowFinish(delay) = behaviour {
            std::thread::sleep(delay);
        }
    }
}

impl Sink for RecordingSink {
    /// The name the test gave the sink.
    ///
    /// Returned as the `'static str` it was, so the recorder can put it in a
    /// record without borrowing from the sink.
    fn name(&self) -> &'static str {
        self.name
    }

    /// Whether this sink is picky, and `kind` is what it takes.
    ///
    /// A sink built with `accepting` answers for one kind only; every other
    /// sink takes everything.
    fn accepts(&self, kind: Kind) -> bool {
        self.accepts_only.is_none_or(|only| only == kind)
    }

    /// Take one batch under the current behaviour.
    ///
    /// Delegates to `take`; the `&mut self` is the trait's, and the sink
    /// keeps its state behind locks so the shared handle can read it.
    fn write_batch(&mut self, records: &[Record]) -> Result<(), SinkError> {
        self.take(records)
    }

    /// Count the flush and answer `Ok`.
    ///
    /// Nothing is buffered here, so there is nothing to push.
    fn flush(&mut self) -> Result<(), SinkError> {
        self.flush_once();
        Ok(())
    }

    /// Accept any session and do nothing.
    ///
    /// This sink has no file to move; a test that needs the rekey path
    /// exercised uses the file sink.
    fn rekey(&mut self, _session: Option<Uuid>) -> Result<(), SinkError> {
        Ok(())
    }

    /// Run the last call under the current behaviour and answer `Ok`.
    ///
    /// `SlowFinish` sleeps here; nothing else happens.
    fn finish(&mut self) -> Result<(), SinkError> {
        self.finish_once();
        Ok(())
    }
}

/// A `RecordingSink` the recorder owns while the test keeps its own
/// handle on the same sink.
///
/// The recorder takes `Box<dyn Sink>` by value, and a test needs to
/// read the sink afterwards; the `Arc` inside lets both hold it. Every
/// method delegates to the shared recording sink, so a test sees the
/// same counters whichever `Sink` the recorder was handed.
#[derive(Debug)]
pub struct SharedSink(pub Arc<RecordingSink>);

impl Sink for SharedSink {
    /// The name of the shared recording sink.
    ///
    /// The recorder writes it into records, so the delegation keeps the
    /// test's chosen name visible in what the recorder says.
    fn name(&self) -> &'static str {
        self.0.name()
    }

    /// Whether the shared recording sink takes `kind`.
    ///
    /// Answers for the pickiness `accepting` set, so the recorder's
    /// partial-batch path is driven through this wrapper just as it would
    /// be through the sink itself.
    fn accepts(&self, kind: Kind) -> bool {
        self.0.accepts(kind)
    }

    /// Hand the batch to the shared recording sink, under its behaviour.
    ///
    /// The recorder owns this wrapper; the recording sink behind the `Arc`
    /// is the one that keeps the records and counts the batch, so the
    /// test's handle sees every batch the recorder wrote.
    fn write_batch(&mut self, records: &[Record]) -> Result<(), SinkError> {
        self.0.take(records)
    }

    /// Count the flush on the shared recording sink.
    ///
    /// Nothing is buffered, so there is nothing to push; the count is what
    /// the test reads.
    fn flush(&mut self) -> Result<(), SinkError> {
        self.0.flush_once();
        Ok(())
    }

    /// Accept any session and do nothing, as the recording sink does.
    ///
    /// The recorder calls it on every `run.start`; the recording sink has
    /// no file to move, and the file sink's pins cover the path that does.
    fn rekey(&mut self, _session: Option<Uuid>) -> Result<(), SinkError> {
        Ok(())
    }

    /// Run the last call on the shared recording sink, under its behaviour.
    ///
    /// `SlowFinish` sleeps here on the recorder thread, which is how the
    /// shutdown bound is measured from the test thread.
    fn finish(&mut self) -> Result<(), SinkError> {
        self.0.finish_once();
        Ok(())
    }
}

/// A clock the tests set by hand: the wall clock is whatever it was last
/// moved to, the monotonic clock likewise.
///
/// [`ManualClock::shared`] hands back the clock as the recorder takes it
/// and a control handle over the same state; the control is what a test
/// moves. The state sits behind an `Arc` so both can hold it. The clock
/// never moves on its own, so a test that advances it decides exactly
/// when the recorder's timers are due.
#[derive(Debug, Default)]
pub struct ManualClock {
    /// The clock's two readings, shared between the clock and its control.
    ///
    /// Behind an `Arc` because `shared` clones it into the clock the
    /// recorder takes; behind a mutex because the recorder reads it while
    /// the test writes it.
    state: Arc<Mutex<ManualState>>,
}

/// What the manual clock reads: a wall time, once set, and a monotonic
/// count that starts at zero.
///
/// Both are plain values the control overwrites or advances; nothing
/// here moves on its own.
#[derive(Debug, Default)]
struct ManualState {
    /// The wall clock, once `set_now` has set it.
    ///
    /// `None` until then, in which case the clock reads the real one — so a
    /// test that never sets it sees real timestamps, and one that does sees
    /// only its own.
    now: Option<DateTime<Utc>>,
    /// The monotonic reading, advanced only by `advance_nanos`.
    ///
    /// Zero until advanced, which makes the first timer check fall due
    /// exactly when a test advances past the interval.
    mono: u64,
}

impl ManualClock {
    /// The clock as the recorder takes it, and a handle to move it.
    ///
    /// Two `ManualClock` values over one state: the first goes behind the
    /// recorder's `Arc<dyn Clock>`, the second stays with the test. The
    /// unsized conversion is spelled on the local's type, since `Arc::clone`
    /// cannot infer it from the argument.
    #[must_use]
    pub fn shared() -> (crate::recorder::SharedClock, Self) {
        let control = Self::default();
        let shared: crate::recorder::SharedClock = Arc::new(Self {
            state: Arc::clone(&control.state),
        });
        (shared, control)
    }

    /// Set the wall clock; every record stamped afterwards carries `now`.
    ///
    /// A second call moves it again. Unset, the clock reads the real one.
    pub fn set_now(&self, now: DateTime<Utc>) {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .now = Some(now);
    }

    /// Advance the monotonic clock by `nanos`.
    ///
    /// The recorder's timers are checked once per tick against this reading,
    /// so a test that advances past the flush interval sees a flush on the
    /// recorder's next pass — within a tick, in real time. The sum
    /// saturates rather than wrapping.
    pub fn advance_nanos(&self, nanos: u64) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.mono = state.mono.saturating_add(nanos);
    }
}

impl Clock for ManualClock {
    /// The wall clock: the test's reading when set, the real one otherwise.
    ///
    /// A test that sets the clock once and never again gets the same
    /// timestamp on every record, which is what makes a stamped line
    /// comparable byte for byte.
    fn now(&self) -> DateTime<Utc> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .now
            .unwrap_or_else(Utc::now)
    }

    /// The monotonic reading, as the test advanced it; zero until then.
    ///
    /// The recorder checks its timers against this value, so the moment a
    /// test advances it past an interval is the moment that timer is due.
    fn monotonic_nanos(&self) -> u64 {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .mono
    }
}

/// Block until `condition` holds or `limit` passes; return whether it
/// held.
///
/// The recorder runs on its own thread, so a test that needs it to have
/// reached a point polls for it rather than sleeping a guessed time.
/// The poll is every 2 ms — fine-grained enough for the recorder's 50 ms
/// tick, coarse enough not to spin — and the limit is what turns a
/// never-met condition into a failed assertion instead of a hung test.
pub fn wait_until(limit: Duration, mut condition: impl FnMut() -> bool) -> bool {
    let started = Instant::now();
    while !condition() {
        if started.elapsed() >= limit {
            return false;
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    true
}
