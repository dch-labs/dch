//! Test doubles: a record builder, a sink that keeps what it is handed and
//! can be told to misbehave, and a clock the tests set by hand.

#[cfg(feature = "http-sink")]
use std::future::Future;
#[cfg(feature = "http-sink")]
use std::pin::Pin;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};
use loopctl::testing::MockResponse;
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

/// The third fixed session id, the one the tests name Z.
///
/// Unlike X and Y in every group, so a pin that must tell apart the session
/// a sink left, the one it was keyed to and the one it took cannot pass by
/// coincidence.
pub const SESSION_Z: Uuid = Uuid::from_u128(0x7a3c_5e1f_9b2d_4c6e_8f0a_1b3c_5d7e_9f1b);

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

    /// Give every batch up as dropped, under this reason.
    ///
    /// The recorder books the batch's records under the reason — in the
    /// dropped total and the next drop report's `drops` — and the sink
    /// stays in the run, as a sink with a full outbox does.
    Dropped(&'static str),

    /// Sleep this long in `finish`, the stuck sink.
    ///
    /// Batches and flushes run normally; only the last call stalls, which is
    /// how a test checks that `shutdown` returns within its bound while the
    /// recorder is still finishing.
    SlowFinish(Duration),

    /// Fail every `flush` with an I/O error carrying this text.
    ///
    /// Batches run normally; the flush's failure is counted and said once,
    /// and the sink stays in the run — the exit's final flush is the case
    /// the pins read it for.
    FailFlush(&'static str),

    /// Wait for the gate in every `flush`, then answer `Ok`.
    ///
    /// Batches, rekeys and finishes are not held. A sink that holds the exit
    /// in its first flush — a runner whose flush timer never fires makes the
    /// exit's flush the first — is how a pin sends into the queue between the
    /// exit's last drain and its close.
    BlockFlush(Arc<Gate>),

    /// Fail the first `flush` with the first text and every flush after it
    /// with the second.
    ///
    /// Batches run normally. Two texts are what tells a notice deduplicated
    /// on its wording from one queued afresh.
    FailFlushTwice(&'static str, &'static str),

    /// Take the first `written` records of a batch, keep them, and answer
    /// [`SinkError::Partial`] naming that count; the rest is the recorder's
    /// to retry.
    ///
    /// A batch no longer than `written` is taken whole and still answered
    /// `Partial`, the way a sink that wrote its lines and failed its sync
    /// answers: the records are on disk, the recorder is told the batch
    /// failed, and nothing is left to retry.
    Partial(usize),

    /// Take the batch less the positions named, and answer `Full` over them.
    ///
    /// The way a sink at its session cap answers: everything but the
    /// refused positions is written and kept, and the answer names the
    /// refused by their positions in the batch.
    Cap(Vec<usize>),

    /// Fail `finish` with an I/O error carrying this text.
    ///
    /// The last call's failure is counted; no notice can travel after it,
    /// which is what the pin holds.
    FailFinish(&'static str),

    /// Take the sink out of the run at `finish`, with this text.
    ///
    /// The recorder says the loss through the reporter once, as it does for
    /// any `Disabled`, and writes no more to the sink.
    DisableFinish(&'static str),

    /// Take the first `usize` writes, then fail every one with `Io` and
    /// this text.
    ///
    /// For the notice pins: a sink that takes a run's records and then
    /// refuses the recorder's own record about them.
    FailFrom(usize, &'static str),

    /// Fail this many batches with `Io` and this text, then take
    /// everything.
    ///
    /// A disk that is gone for a write and back for the next: the count
    /// drops by one at the start of each failing call, so a sink told
    /// `FailTimes(1, ..)` costs the run exactly one sink error.
    FailTimes(usize, &'static str),

    /// Refuse the first batch that holds a record of this kind with `Io`
    /// and this text, then take everything.
    ///
    /// `None` once it has fired. For the notice pins: a sink that takes a
    /// run's records and refuses the recorder's own record about them the
    /// first time it is offered, whatever batch it travels in.
    RefuseKind(Option<Kind>, &'static str),
}

/// What one call to the scripted sink decides before it acts.
///
/// Decided under the behaviour's lock and carried out without it, so a
/// `Block` never holds the lock a `set_behaviour` needs.
enum Action {
    /// Take the batch.
    ///
    /// The sink's normal path: the batch is recorded as written.
    Take,

    /// Wait for the gate, then take the batch.
    ///
    /// The batch is held until the gate opens, so a test can queue a
    /// second batch behind a busy sink.
    Wait(Arc<Gate>),

    /// Take the batch's head and answer `Partial` over it.
    ///
    /// The taken records are kept, as written, and the answer names how
    /// many were.
    Partial(usize),

    /// Take the batch less the positions named, and answer `Full` over them.
    ///
    /// The non-refused records are kept as written and the refused counted
    /// as the sink's refusals, as a cap refusal stands on a dispatch.
    Cap(Vec<usize>),

    /// Refuse the batch with an I/O error carrying the text.
    ///
    /// The recorder records the sink's error and carries on handing it
    /// batches.
    Fail(&'static str),

    /// Refuse the batch as a sink taken out of the run.
    ///
    /// The sink answers disabled, so the recorder stops handing it
    /// batches.
    Disable(&'static str),

    /// Give the batch up as dropped, under the reason.
    ///
    /// Nothing of it is recorded; the recorder books it under the reason.
    Dropped(&'static str),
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

    /// The policy the sink exports under, once a test sets it.
    ///
    /// `None` until then: a recording sink keeps its records on the machine
    /// like the file sink, and only a test of the export gate asks it to
    /// export.
    exporting: std::sync::OnceLock<crate::config::ContentPolicy>,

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

    /// The errors the next rekeys answer with, oldest first.
    ///
    /// Set by `failing_rekey`; every rekey pops one until none is left,
    /// and the ones after succeed — a sink that cannot key to its session
    /// until it can.
    rekey_failures: Mutex<Vec<&'static str>>,

    /// The flag whose word every rekey waits for, when the sink has one.
    ///
    /// Set by `rekeying_once_allowed`; while it reads `false` every rekey
    /// fails, and the recorder's retries fail with it — a sink held off a
    /// session until the test lets it, for as long as the test needs.
    rekey_allowed: OnceLock<Arc<AtomicBool>>,

    /// The flag whose word a return to no session waits for, when the sink has one.
    ///
    /// Set by `returning_once_allowed`; while it reads `false` every rekey
    /// for no session fails and the recorder holds the sink's records,
    /// while a rekey to a session succeeds as ever — a sink that cannot go
    /// back to staging until the test lets it, and takes a session meanwhile.
    return_allowed: OnceLock<Arc<AtomicBool>>,

    /// How many rekeys were asked for, and how many took.
    ///
    /// Both for the retry pins: the difference is what a failing sink cost.
    rekeys: Mutex<(u32, u32)>,

    /// The sessions the rekeys named, in the order they were asked.
    ///
    /// Every rekey appends the session it was asked for, spelled; the
    /// retry pins read it to prove a sink is never asked for a session the
    /// recorder has left.
    rekey_sessions: Mutex<Vec<String>>,

    /// The session a test has the sink say its writes land in, over the recorder's reading.
    ///
    /// `None` until `writing_into` sets one: then the sink answers that
    /// session wherever the recorder keys it, as the file sink does from the
    /// staging file of a session whose adoption failed.
    destination: Mutex<Option<Uuid>>,

    /// How many batches the sink was handed, taken or refused.
    ///
    /// Counted before the behaviour is applied, so a failed batch counts
    /// here while adding nothing to `records` — the difference between the
    /// two is what a test reads to see a sink failing.
    batches: Mutex<u64>,

    /// How many records the sink was handed and refused.
    ///
    /// Counted per refused batch, whatever the refusal — dropped, failed
    /// or disabled — so a test can wait for every record it queued to have
    /// reached a sink that takes nothing before it changes the behaviour.
    refused: Mutex<u64>,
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
            exporting: std::sync::OnceLock::new(),
            accepts_only: None,
            records: Mutex::new(Vec::new()),
            behaviour: Mutex::new(Behaviour::Keep),
            flushes: Mutex::new(0),
            batches: Mutex::new(0),
            refused: Mutex::new(0),
            rekey_failures: Mutex::new(Vec::new()),
            rekey_allowed: OnceLock::new(),
            return_allowed: OnceLock::new(),
            rekeys: Mutex::new((0, 0)),
            rekey_sessions: Mutex::new(Vec::new()),
            destination: Mutex::new(None),
        }
    }

    /// Have the sink say its writes land in `session`'s file, whatever the recorder keys it to.
    ///
    /// The file sink's answer after a failed adoption: on the named
    /// session's staging file with no session of its own. `None` restores
    /// the recorder's own reading.
    pub fn writing_into(&self, session: Option<Uuid>) {
        *self
            .destination
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = session;
    }

    /// A healthy sink called `name` whose first rekeys answer `Io` with
    /// these texts, in order, until none is left.
    ///
    /// For the recorder's retry: a sink that cannot file its records under
    /// the session until it can, each failed rekey costing one attempt.
    #[must_use]
    pub fn failing_rekey(name: &'static str, failures: &[&'static str]) -> Self {
        let sink = Self::new(name);
        *sink
            .rekey_failures
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = failures.to_vec();
        sink
    }

    /// A sink called `name` whose rekeys fail until `allowed` reads `true`.
    ///
    /// Every rekey while the flag reads `false` answers an I/O error the
    /// recorder retries; the first after it reads `true` succeeds. For a
    /// pin that must hold a sink off its session across the recorder's
    /// retries, then let it in.
    #[must_use]
    pub fn rekeying_once_allowed(name: &'static str, allowed: Arc<AtomicBool>) -> Self {
        let sink = Self::new(name);
        sink.rekey_allowed
            .set(allowed)
            .expect("a fresh sink has no flag");
        sink
    }

    /// A sink called `name` whose return to no session fails until `allowed` reads `true`.
    ///
    /// Every rekey for no session while the flag reads `false` answers an
    /// I/O error the recorder retries, and the recorder holds the sink's
    /// records meanwhile; a rekey to a session succeeds as ever. For a pin
    /// on a sink that owes its return across a later switch, then lets it
    /// in.
    #[must_use]
    pub fn returning_once_allowed(name: &'static str, allowed: Arc<AtomicBool>) -> Self {
        let sink = Self::new(name);
        sink.holds_return_until(allowed);
        sink
    }

    /// Hold this sink's return to no session off until `allowed` reads `true`.
    ///
    /// [`Self::returning_once_allowed`] over a sink built another way — a
    /// picky one, for a pin that must also refuse the recorder's notices.
    pub fn holds_return_until(&self, allowed: Arc<AtomicBool>) {
        let _set = self.return_allowed.set(allowed);
    }

    /// Fail the next rekey with an I/O error carrying `text`.
    ///
    /// Queued behind any failures the sink was built with; a sink that
    /// keyed to one session cleanly can fail the next.
    pub fn fail_next_rekey(&self, text: &'static str) {
        self.rekey_failures
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(text);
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

    /// Export under `policy`: the recorder hands this sink stripped copies.
    ///
    /// Set once, before the recorder runs; the export gate is read on
    /// every batch.
    pub fn set_export(&self, policy: crate::config::ContentPolicy) {
        let _set = self.exporting.set(policy);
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

    /// How many records the sink was handed and refused.
    ///
    /// What a test waits for before it turns a refusing sink into a taking
    /// one: once every record it queued is counted here, the next batch the
    /// sink is handed holds only what the test records from then on. A
    /// batch count cannot tell it — the recorder may hand the same records
    /// as one batch or as several, and a wait on an exact count is skipped
    /// when two arrive between two polls.
    #[must_use]
    pub fn refused(&self) -> u64 {
        *self
            .refused
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Count the records of a batch the behaviour refused.
    ///
    /// Added to the running figure [`refused`](Self::refused) reads, so a
    /// pin can wait for a refusal by its count rather than by the batch.
    fn note_refused(&self, count: usize) {
        let seen = self
            .refused()
            .saturating_add(u64::try_from(count).unwrap_or(u64::MAX));
        *self
            .refused
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = seen;
    }

    /// How many rekeys the sink was asked for.
    ///
    /// Refused or taken alike; beside [`Self::rekeys`] it is what the
    /// failing ones cost.
    #[must_use]
    pub fn rekey_calls(&self) -> u32 {
        self.rekeys
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .0
    }

    /// How many rekeys took.
    ///
    /// What a test waits for when a sink's first rekeys are made to fail.
    #[must_use]
    pub fn rekeys(&self) -> u32 {
        self.rekeys
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .1
    }

    /// The sessions the rekeys were asked for, in order.
    ///
    /// Each spelled as the recorder named it, `None` as the empty string;
    /// the retry pins read the list to prove a sink is never asked for a
    /// session the recorder has left.
    #[must_use]
    pub fn rekey_sessions(&self) -> Vec<String> {
        self.rekey_sessions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }
}

impl RecordingSink {
    /// One batch, under the current behaviour.
    ///
    /// The batch is counted first, so a test polling `batches` knows the
    /// recorder has reached this sink even when the behaviour then blocks
    /// or fails. A `Keep` or `SlowFinish` sink appends the batch; `Block`
    /// waits first; `Fail`, `FailFrom` past its take and `FailTimes` while
    /// it has counts left return without taking anything.
    fn take(&self, records: &[Record]) -> Result<(), SinkError> {
        let seen = self.batches().saturating_add(1);
        *self
            .batches
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = seen;
        let action = {
            let mut behaviour = self
                .behaviour
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            match &mut *behaviour {
                Behaviour::FailFrom(after, text)
                    if seen > u64::try_from(*after).unwrap_or(u64::MAX) =>
                {
                    Action::Fail(text)
                }
                Behaviour::FailTimes(left, text) if *left > 0 => {
                    *left = left.saturating_sub(1);
                    Action::Fail(text)
                }
                Behaviour::RefuseKind(owed, text)
                    if owed.is_some_and(|kind_of| {
                        records.iter().any(|record| record.kind == kind_of)
                    }) =>
                {
                    *owed = None;
                    Action::Fail(text)
                }
                Behaviour::Partial(written) => Action::Partial(*written),
                Behaviour::Cap(refused) => Action::Cap(refused.clone()),
                Behaviour::Keep
                | Behaviour::SlowFinish(_)
                | Behaviour::FailFlush(_)
                | Behaviour::FailFlushTwice(..)
                | Behaviour::BlockFlush(_)
                | Behaviour::FailFinish(_)
                | Behaviour::DisableFinish(_)
                | Behaviour::FailFrom(..)
                | Behaviour::FailTimes(..)
                | Behaviour::RefuseKind(..) => Action::Take,
                Behaviour::Dropped(reason) => Action::Dropped(reason),
                Behaviour::Block(gate) => Action::Wait(Arc::clone(gate)),
                Behaviour::Fail(text) => Action::Fail(text),
                Behaviour::Disable(text) => Action::Disable(text),
            }
        };
        match action {
            Action::Take => {}
            Action::Partial(written) => {
                let taken = records.len().min(written);
                self.records
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .extend_from_slice(&records[..taken]);
                return Err(SinkError::Partial {
                    written: taken,
                    refused: Vec::new(),
                    error: "the sync failed after the write".to_string(),
                });
            }
            Action::Cap(refused) => {
                let committed: Vec<&Record> = records
                    .iter()
                    .enumerate()
                    .filter(|(at, _)| !refused.contains(at))
                    .map(|(_, record)| record)
                    .collect();
                self.records
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .extend(committed.iter().map(|record| (*record).clone()));
                self.note_refused(refused.len());
                return Err(SinkError::Full(refused));
            }
            Action::Wait(gate) => gate.wait(Duration::from_secs(10)),
            Action::Fail(text) => {
                self.note_refused(records.len());
                return Err(SinkError::Io(text.to_string()));
            }
            Action::Disable(text) => {
                self.note_refused(records.len());
                return Err(SinkError::Disabled(text.to_string()));
            }
            Action::Dropped(reason) => {
                self.note_refused(records.len());
                return Err(SinkError::Dropped { reason });
            }
        }
        self.records
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .extend_from_slice(records);
        Ok(())
    }

    /// Count one flush, and answer under the current behaviour.
    ///
    /// Shared by the two `Sink` implementations. Nothing is buffered here,
    /// so there is nothing to push; `FailFlush` and `FailFlushTwice` are
    /// the behaviours that refuse, and `BlockFlush` the one that waits first.
    ///
    /// # Errors
    ///
    /// [`SinkError::Io`] under `FailFlush`, with its text, or under
    /// `FailFlushTwice`, with its first text once and its second after.
    fn flush_once(&self) -> Result<(), SinkError> {
        let seen = self.flushes().saturating_add(1);
        *self
            .flushes
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = seen;
        let behaviour = self
            .behaviour
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        match behaviour {
            Behaviour::BlockFlush(gate) => {
                gate.wait(Duration::from_secs(10));
                Ok(())
            }
            Behaviour::FailFlush(text) => Err(SinkError::Io(text.to_string())),
            Behaviour::FailFlushTwice(first, then) => Err(SinkError::Io(
                (if seen == 1 { first } else { then }).to_string(),
            )),
            _ => Ok(()),
        }
    }

    /// The last call, under the current behaviour.
    ///
    /// Only `SlowFinish` does anything here: it sleeps, which is the stuck
    /// sink a shutdown test needs. `FailFinish` and `DisableFinish` refuse
    /// the call; every other behaviour returns at once, and nothing is
    /// flushed — the sink keeps its records in memory.
    ///
    /// # Errors
    ///
    /// [`SinkError::Io`] under `FailFinish` and [`SinkError::Disabled`]
    /// under `DisableFinish`, each with its text.
    fn finish_once(&self) -> Result<(), SinkError> {
        let behaviour = self
            .behaviour
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        match behaviour {
            Behaviour::SlowFinish(delay) => {
                std::thread::sleep(delay);
                Ok(())
            }
            Behaviour::FailFinish(text) => Err(SinkError::Io(text.to_string())),
            Behaviour::DisableFinish(text) => Err(SinkError::Disabled(text.to_string())),
            _ => Ok(()),
        }
    }

    /// Answer one rekey for `session`: the oldest queued failure, the
    /// held-off refusal, or success.
    ///
    /// Every call counts as asked and notes the session; one that finds a
    /// failure queued counts as refused and answers the first text in the
    /// queue, taking it away; one that finds none but a flag reading
    /// `false`, on a sink built with `rekeying_once_allowed`, counts as
    /// refused too and answers the held-off text, leaving the flag for the
    /// recorder to retry against; and one that finds neither counts as
    /// taken.
    fn rekey_once(&self, session: Option<Uuid>) -> Result<(), SinkError> {
        self.rekey_sessions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(session.map_or_else(String::new, |id| id.to_string()));
        let mut rekeys = self
            .rekeys
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        rekeys.0 = rekeys.0.saturating_add(1);
        let mut failures = self
            .rekey_failures
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let failure = if failures.is_empty() {
            None
        } else {
            Some(failures.remove(0))
        };
        if let Some(text) = failure {
            return Err(SinkError::Io(text.to_string()));
        }
        if session.is_none()
            && self
                .return_allowed
                .get()
                .is_some_and(|allowed| !allowed.load(std::sync::atomic::Ordering::SeqCst))
        {
            return Err(SinkError::Io("return held off".to_string()));
        }
        if self
            .rekey_allowed
            .get()
            .is_some_and(|allowed| !allowed.load(std::sync::atomic::Ordering::SeqCst))
        {
            return Err(SinkError::Io("rekey held off".to_string()));
        }
        rekeys.1 = rekeys.1.saturating_add(1);
        Ok(())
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
            && self
                .exporting
                .get()
                .is_none_or(|policy| policy.records(kind))
    }

    /// The export policy a test set, or `None` for a sink on the machine.
    ///
    /// What [`Sink::export`](crate::sink::Sink::export) answers for this
    /// stand-in: set through `set_export`, and read by the recorder as it
    /// decides whether to strip a copy for the sink.
    fn export(&self) -> Option<&crate::config::ContentPolicy> {
        self.exporting.get()
    }

    /// The session `writing_into` set, else the recorder's own reading.
    ///
    /// Answered from behind the lock, since a test sets it while the
    /// recorder may be between two deliveries.
    fn destination(&self, keyed: Option<Uuid>) -> Option<Uuid> {
        self.destination
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .or(keyed)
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
    /// Nothing is buffered here, so there is nothing to push; the
    /// behaviour's refusal is the answer.
    fn flush(&mut self) -> Result<(), SinkError> {
        self.flush_once()
    }

    /// Accept any session; the queued failures answer first, and the
    /// healthy answer once they are spent.
    ///
    /// Delegates to `rekey_once`; the session itself is nothing to this
    /// sink, which has no file to move.
    fn rekey(&mut self, session: Option<Uuid>) -> Result<(), SinkError> {
        self.rekey_once(session)
    }

    /// Run the last call under the current behaviour and answer `Ok`.
    ///
    /// `SlowFinish` sleeps here; a refusal is the behaviour's.
    fn finish(&mut self) -> Result<(), SinkError> {
        self.finish_once()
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

    /// The export policy the recording sink was given, or `None`.
    ///
    /// Forwarded as the sink's own answer, so the recorder strips for a
    /// shared recording sink exactly as it would for the export sink it
    /// stands in for.
    fn export(&self) -> Option<&crate::config::ContentPolicy> {
        self.0.export()
    }

    /// The place the shared recording sink says its writes land in.
    ///
    /// Forwarded with the recorder's reading, so a sink set through
    /// `writing_into` answers the same through this wrapper.
    fn destination(&self, keyed: Option<Uuid>) -> Option<Uuid> {
        self.0.destination(keyed)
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
    /// the test reads, and the behaviour's refusal is the answer.
    fn flush(&mut self) -> Result<(), SinkError> {
        self.0.flush_once()
    }

    /// Accept any session, answering from the recording sink's queue of
    /// failures.
    ///
    /// The recorder calls it when the session changes, and again while a
    /// rekey is owed; the recording sink's counters and queue see every
    /// ask through this wrapper as they would through the sink itself, and
    /// the file sink's pins cover the path that moves a file.
    fn rekey(&mut self, session: Option<Uuid>) -> Result<(), SinkError> {
        self.0.rekey_once(session)
    }

    /// Run the last call on the shared recording sink, under its behaviour.
    ///
    /// `SlowFinish` sleeps here on the recorder thread, which is how the
    /// shutdown bound is measured from the test thread; a refusal is the
    /// behaviour's.
    fn finish(&mut self) -> Result<(), SinkError> {
        self.0.finish_once()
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

    /// How many times the clock was asked for a reading.
    ///
    /// The off-handle pin reads it: an observer that returns before it
    /// reads the clock leaves it at zero.
    reads: u64,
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

    /// How many readings the clock has given, `now` and `monotonic_nanos`
    /// alike.
    ///
    /// The off-handle pins read it: an observer that answers from its
    /// policy alone never asks the clock, so the count after a callback
    /// over an off handle is the count before it — zero, where nothing else
    /// has run. The count is never reset, so a test that moves the clock
    /// first compares against a reading of its own.
    #[must_use]
    pub fn reads(&self) -> u64 {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .reads
    }

    /// Count one reading, under the same lock as the reading itself.
    ///
    /// Both [`Clock`] methods call it while they hold the state's lock, so
    /// a reading is never given uncounted and the count never rises without
    /// one; the sum saturates rather than wrapping.
    fn count_read(state: &mut ManualState) {
        state.reads = state.reads.saturating_add(1);
    }
}

impl Clock for ManualClock {
    /// The wall clock: the test's reading when set, the real one otherwise.
    ///
    /// A test that sets the clock once and never again gets the same
    /// timestamp on every record, which is what makes a stamped line
    /// comparable byte for byte.
    fn now(&self) -> DateTime<Utc> {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        Self::count_read(&mut state);
        state.now.unwrap_or_else(Utc::now)
    }

    /// The monotonic reading, as the test advanced it; zero until then.
    ///
    /// The recorder checks its timers against this value, so the moment a
    /// test advances it past an interval is the moment that timer is due.
    fn monotonic_nanos(&self) -> u64 {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        Self::count_read(&mut state);
        state.mono
    }
}

/// Whether this process is held to permission bits: `false` under root.
///
/// A directory made read-only for its owner still takes root's writes, so
/// a pin that expects a mode to refuse one would fail for a reason the
/// code under test never caused; such a pin asks this first and skips.
/// The probe makes a directory, removes its write bit and asks to create
/// a file in it, in a temporary of its own that goes with the answer. An
/// ordinary user is refused, and the bits are enforced.
#[cfg(unix)]
pub fn permission_bits_enforced() -> bool {
    let Ok(dir) = tempfile::tempdir() else {
        return true;
    };
    permission_bits_enforced_in(dir.path())
}
/// The probe over `base`: makes `base/locked`, removes its write
/// bit and asks to create a file in it, leaving nothing behind.
///
/// An ordinary user is refused, and the bits are enforced; root is not.
/// The locked directory is opened again before it goes, since root's
/// probe file was created inside it.
///
/// # Panics
///
/// Never; a step that cannot be made answers `true`, the cautious way.
#[cfg(unix)]
pub fn permission_bits_enforced_in(base: &std::path::Path) -> bool {
    use std::os::unix::fs::PermissionsExt as _;
    let locked = base.join("locked");
    if std::fs::create_dir(&locked).is_err()
        || std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o500)).is_err()
    {
        return true;
    }
    let refused = std::fs::File::create(locked.join("probe")).is_err();
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o700)).ok();
    std::fs::remove_dir_all(&locked).ok();
    refused
}

/// Whether this process is held to permission bits: always, where there
/// are none to hold to.
///
/// The Windows answer, so a guarded pin runs there as it does for an
/// ordinary user.
#[cfg(not(unix))]
pub fn permission_bits_enforced() -> bool {
    true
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

/// A mock turn that calls the `echo` tool once, as `call_1`.
///
/// For the pins that run a real loop over the mock client: the response
/// that makes the engine dispatch one tool call, with the id the capture
/// and the observer both key on.
pub fn tool_turn() -> MockResponse {
    MockResponse {
        tool_call: Some(loopctl::testing::MockToolCall {
            id: "call_1".to_string(),
            name: "echo".to_string(),
            input: serde_json::json!({ "text": "hi" }),
        }),
        stop_reason: "tool_use".to_string(),
        ..MockResponse::default()
    }
}

/// A mock turn that answers with text and ends the run.
///
/// A mock whose only response is a tool call would be repeated forever;
/// every run over the mock client ends with one of these.
pub fn text_turn() -> MockResponse {
    MockResponse {
        text: "done".to_string(),
        tool_call: None,
        stop_reason: "end_turn".to_string(),
    }
}

/// One scripted answer of a [`ScriptedPoster`].
///
/// What one post is answered with: the status, the headers the pins need,
/// and the two waits — one on the runtime's clock, one in real time — in
/// any combination. No body: the poster reads none, so there is none to
/// script.
#[derive(Debug, Clone, Copy)]
#[cfg(feature = "http-sink")]
pub struct Scripted {
    /// The status to answer.
    ///
    /// Judged by the batcher as any destination's would be.
    pub status: u16,

    /// The `Retry-After` header to send, when scripted.
    ///
    /// `None` sends none; the batcher honours the seconds form up to its
    /// cap.
    pub retry_after: Option<&'static str>,

    /// How long to wait before answering, on the runtime's (paused) clock.
    ///
    /// The batcher's timers run on the same clock, so a pin advances time
    /// past it.
    pub after: Duration,

    /// How long to hold the runtime's thread before answering, in real
    /// time: a late answer a caller's bound can run out against.
    ///
    /// A blocking sleep inside the future, off the clock the pin controls.
    pub hold: Duration,
}

#[cfg(feature = "http-sink")]
impl Scripted {
    /// Answer `status` at once.
    ///
    /// No header and no wait of either kind.
    pub fn status(status: u16) -> Self {
        Self {
            status,
            retry_after: None,
            after: Duration::ZERO,
            hold: Duration::ZERO,
        }
    }

    /// Answer `status` after `after` of the runtime's clock.
    ///
    /// The rest as [`status`](Self::status) sets it.
    pub fn after(status: u16, after: Duration) -> Self {
        Self {
            after,
            ..Self::status(status)
        }
    }

    /// Hold the thread `hold` in real time before this answer.
    ///
    /// The answer's other fields stand as they are.
    pub fn held(mut self, hold: Duration) -> Self {
        self.hold = hold;
        self
    }

    /// Send this `Retry-After` with the answer.
    ///
    /// The header's text as the destination would spell it.
    pub fn retry_after(mut self, retry_after: &'static str) -> Self {
        self.retry_after = Some(retry_after);
        self
    }
}

/// One post as the scripted poster keeps it: the headers and the body.
///
/// Both as the batcher sent them, in the order the posts came.
#[cfg(feature = "http-sink")]
type Post = (Vec<(String, String)>, String);

/// A scripted poster: answers in the order scripted, and keeps what it was
/// asked to post.
///
/// Each post takes the next answer; a script that ran out answers `200`.
///
/// The pins' stand-in for the wire: no socket, every wait on the runtime's
/// clock, so the pins run under `tokio::time::pause`.
#[cfg(feature = "http-sink")]
pub struct ScriptedPoster {
    script: Mutex<std::collections::VecDeque<Scripted>>,
    posts: Mutex<Vec<Post>>,
    /// How many posts ran to their answer.
    ///
    /// Counted after the scripted wait, so a request the batcher cancelled
    /// on the way is asked for and never answered.
    answered: Arc<std::sync::atomic::AtomicU64>,

    /// When each post was asked for, on the runtime's clock.
    ///
    /// One instant per post, in order, taken as the poster was asked —
    /// before any wait — so the differences between them are the ladder's
    /// or the interval's.
    stamps: Mutex<Vec<tokio::time::Instant>>,
}

#[cfg(feature = "http-sink")]
impl Scripted {
    /// A plain `200`.
    ///
    /// What a script that ran out answers.
    fn status_ok() -> Self {
        Self::status(200)
    }
}

#[cfg(feature = "http-sink")]
impl ScriptedPoster {
    /// A poster answering `script` in order.
    ///
    /// Behind an `Arc`, as the batcher and the pin both hold it.
    pub fn new(script: Vec<Scripted>) -> Arc<Self> {
        Arc::new(Self {
            script: Mutex::new(script.into()),
            posts: Mutex::new(Vec::new()),
            stamps: Mutex::new(Vec::new()),
            answered: Arc::new(std::sync::atomic::AtomicU64::new(0)),
        })
    }

    /// The bodies it was asked to post, in order.
    ///
    /// One per attempt, a retried body once more.
    pub fn bodies(&self) -> Vec<String> {
        self.posts
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .map(|(_, body)| body.clone())
            .collect()
    }

    /// How many posts ran to their answer.
    ///
    /// The field's own count, under the rule its doc gives.
    pub fn answered(&self) -> u64 {
        self.answered.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// When each post was asked for, on the runtime's clock.
    ///
    /// The field's own instants, in order.
    pub fn stamps(&self) -> Vec<tokio::time::Instant> {
        self.stamps
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// The headers of the first post.
    ///
    /// The configured ones beside the content type, as the sink sent them.
    pub fn headers(&self) -> Vec<(String, String)> {
        self.posts
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .first()
            .map_or_default(|(headers, _)| headers.clone())
    }
}

#[cfg(feature = "http-sink")]
impl crate::sink::http::Poster for ScriptedPoster {
    fn post<'a>(
        &'a self,
        headers: &'a [(String, String)],
        body: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<crate::sink::http::Answer, String>> + Send + 'a>> {
        self.posts
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push((headers.to_vec(), body.to_owned()));
        self.stamps
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(tokio::time::Instant::now());
        let answered = Arc::clone(&self.answered);
        let next = self
            .script
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .pop_front()
            .unwrap_or_else(Scripted::status_ok);
        Box::pin(async move {
            if next.hold > Duration::ZERO {
                std::thread::sleep(next.hold);
            }
            tokio::time::sleep(next.after).await;
            answered.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            Ok(crate::sink::http::Answer {
                status: next.status,
                retry_after: next.retry_after.map(ToOwned::to_owned),
            })
        })
    }
}

/// One scripted answer of a [`ScriptedServer`].
///
/// The real poster's destination: a status line, headers and a body sent
/// over a socket, with or without the content length the body implies.
#[derive(Debug, Clone)]
#[cfg(feature = "http-sink")]
pub struct Serve {
    /// The status to answer.
    ///
    /// On the status line, with the server's own reason text.
    pub status: u16,

    /// The headers to send with it.
    ///
    /// After the content length, in the order given.
    pub headers: Vec<(&'static str, String)>,

    /// The body to answer.
    ///
    /// Sent whole, under the claimed length.
    pub body: &'static str,

    /// The `Content-Length` to claim, when it is not the body's own.
    ///
    /// A length past the bytes sent makes the answer's body die
    /// mid-stream: the client reads what came, then the connection's end —
    /// a refused answer whose diagnostic text cannot be read whole.
    pub claimed_length: Option<usize>,
}

#[cfg(feature = "http-sink")]
impl Serve {
    /// Answer `status` with an empty body.
    ///
    /// No header, and the body's own length.
    pub fn status(status: u16) -> Self {
        Self {
            status,
            headers: Vec::new(),
            body: "",
            claimed_length: None,
        }
    }

    /// Answer `status` with `body`.
    ///
    /// No header, and the body's own length.
    pub fn with_body(status: u16, body: &'static str) -> Self {
        Self {
            status,
            headers: Vec::new(),
            body,
            claimed_length: None,
        }
    }

    /// Claim `length` bytes while sending fewer: the body dies mid-stream.
    ///
    /// The client reads what came, then the connection's end.
    pub fn claiming_length(mut self, length: usize) -> Self {
        self.claimed_length = Some(length);
        self
    }

    /// Send this header with the answer.
    ///
    /// Added after the ones set so far.
    pub fn with_header(mut self, name: &'static str, value: &str) -> Self {
        self.headers.push((name, value.to_owned()));
        self
    }
}

/// One request a [`ScriptedServer`] took.
///
/// The request line's parts, the headers and the whole body, read before
/// the answer was sent.
#[derive(Debug, Clone)]
#[cfg(feature = "http-sink")]
pub struct Served {
    /// The method.
    ///
    /// As the request line spelled it.
    pub method: String,

    /// The path and query.
    ///
    /// The request line's target, with the query when one was sent.
    pub path: String,

    /// The headers, in the order they came.
    ///
    /// Each name and value as the line gave them, trimmed.
    pub headers: Vec<(String, String)>,

    /// The body.
    ///
    /// The bytes the content length announced, as text.
    pub body: String,
}

/// A scripted HTTP server on `127.0.0.1`, a thread per connection.
///
/// The real poster's stand-in destination: it reads one request by its
/// `Content-Length`, answers the next scripted response, and keeps the
/// request. Real time and real sockets — the one place the pins use them.
#[cfg(feature = "http-sink")]
pub struct ScriptedServer {
    port: u16,
    requests: Arc<Mutex<Vec<Served>>>,
    /// Whether the listener's thread is told to stop.
    ///
    /// Set by `Drop`; the accept loop polls it between attempts.
    stop: Arc<AtomicBool>,

    /// The listener's thread, kept so `Drop` can wait for it.
    ///
    /// Taken when the server is dropped, and joined.
    join: Option<std::thread::JoinHandle<()>>,
}

#[cfg(feature = "http-sink")]
impl ScriptedServer {
    /// Start the server answering `answers` in order, `200` once they run
    /// out.
    ///
    /// The listener's thread ends when the server is dropped, and a
    /// connection that never finishes its request costs its thread no more
    /// than the read timeout.
    pub fn start(answers: Vec<Serve>) -> Self {
        use std::io::{Read as _, Write as _};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("a listener");
        listener
            .set_nonblocking(true)
            .expect("a non-blocking listener");
        let port = listener.local_addr().expect("bound").port();
        let requests = Arc::new(Mutex::new(Vec::new()));
        let taken = Arc::clone(&requests);
        let stop = Arc::new(AtomicBool::new(false));
        let mut answers: std::collections::VecDeque<Serve> = answers.into();
        let stopping = Arc::clone(&stop);
        let join = std::thread::spawn(move || {
            while !stopping.load(std::sync::atomic::Ordering::Relaxed) {
                let Ok((stream, _)) = listener.accept() else {
                    std::thread::sleep(Duration::from_millis(5));
                    continue;
                };
                let answer = answers.pop_front().unwrap_or_else(|| Serve::status(200));
                let requests = Arc::clone(&taken);
                std::thread::spawn(move || {
                    let mut stream = stream;
                    stream
                        .set_read_timeout(Some(Duration::from_secs(10)))
                        .expect("a read timeout");
                    let mut raw = Vec::new();
                    let mut byte = [0_u8; 1];
                    let head_end = b"\r\n\r\n";
                    while !raw.windows(4).any(|window| window == head_end) {
                        let Ok(n) = stream.read(&mut byte) else {
                            return;
                        };
                        if n == 0 {
                            return;
                        }
                        raw.push(byte[0]);
                    }
                    let head = String::from_utf8_lossy(&raw).into_owned();
                    let mut lines = head.lines();
                    let request_line = lines.next().unwrap_or_default().to_owned();
                    let mut headers = Vec::new();
                    for line in lines {
                        if let Some((name, value)) = line.split_once(':') {
                            headers.push((name.trim().to_owned(), value.trim().to_owned()));
                        }
                    }
                    let length: usize = headers
                        .iter()
                        .find(|(name, _)| name.eq_ignore_ascii_case("content-length"))
                        .and_then(|(_, value)| value.parse().ok())
                        .unwrap_or(0);
                    let mut body = vec![0_u8; length];
                    if stream.read_exact(&mut body).is_err() {
                        return;
                    }
                    let mut parts = request_line.split(' ');
                    let served = Served {
                        method: parts.next().unwrap_or_default().to_owned(),
                        path: parts.next().unwrap_or_default().to_owned(),
                        headers,
                        body: String::from_utf8_lossy(&body).into_owned(),
                    };
                    requests
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .push(served);
                    let mut lines = vec![format!(
                        "HTTP/1.1 {} X\r\nContent-Length: {}",
                        answer.status,
                        answer.claimed_length.unwrap_or(answer.body.len())
                    )];
                    for (name, value) in &answer.headers {
                        lines.push(format!("{name}: {value}"));
                    }
                    let response = format!("{}\r\n\r\n{}", lines.join("\r\n"), answer.body);
                    let _written = stream.write_all(response.as_bytes());
                });
            }
        });
        Self {
            port,
            requests,
            stop,
            join: Some(join),
        }
    }

    /// The URL to post to.
    ///
    /// The listener's own host and port, with the root path.
    pub fn url(&self) -> String {
        format!("http://127.0.0.1:{}/", self.port)
    }

    /// The requests taken so far.
    ///
    /// In the order they were served; a request still being read is not
    /// among them.
    pub fn requests(&self) -> Vec<Served> {
        self.requests
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }
}

#[cfg(feature = "http-sink")]
impl Drop for ScriptedServer {
    /// Stop the listener's thread and wait for it.
    ///
    /// A connection's own thread is left to its read timeout.
    fn drop(&mut self) {
        self.stop.store(true, std::sync::atomic::Ordering::Relaxed);
        if let Some(join) = self.join.take()
            && join.join().is_err()
        {
            tracing::debug!(target: "dch::telemetry", "the scripted server's thread panicked");
        }
    }
}

#[cfg(all(test, unix))]
mod probe_tests {
    use super::{permission_bits_enforced, permission_bits_enforced_in};

    #[test]
    fn the_permission_probe_answers_alike_and_leaves_nothing_behind() {
        // Asked twice, the same answer; and pointed at a base of the pin's
        // own, the probe leaves nothing in it — read off that one path, not
        // a scan of the temporary directory, where a sibling's probe may be
        // in flight on another thread.
        let first = permission_bits_enforced();
        assert_eq!(first, permission_bits_enforced(), "the same answer twice");
        let base = tempfile::tempdir().expect("a base of the pin's own");
        assert_eq!(
            permission_bits_enforced_in(base.path()),
            first,
            "the same answer over a given base"
        );
        assert!(
            !base.path().join("locked").exists(),
            "the locked directory goes with the answer: {:?}",
            std::fs::read_dir(base.path()).map(|entries| entries.flatten().collect::<Vec<_>>())
        );
    }
}
