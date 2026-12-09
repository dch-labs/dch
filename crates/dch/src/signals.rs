//! OS-signal to loopctl cancellation bridge for the `dch` binary.
//!
//! [`install_cancel_handler`] connects SIGINT and SIGTERM to the agent's
//! shared [`CancelSignal`]: the first interrupt asks the loop to stop at
//! its next cooperative check point, and a second interrupt within the
//! repeat window runs the force hook and exits immediately — unless the
//! host has begun finalizing the resolved run, in which case the exit is
//! recorded as pending for the host to honor once its durable writes
//! land (see [`CancelBridge::begin_finalization`]). That deferral
//! covers exactly one repeat: recording it ends the bridge task. The
//! platform handler stays installed for the runtime's lifetime, so a
//! further interrupt during the rest of finalization is captured and
//! discarded — SIGKILL is the reliable force if the wait must be cut
//! short.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use loopctl::cancel::CancelSignal;
#[cfg(any(unix, windows))]
use tokio::signal;

/// Serializes tests that deliver real process signals.
///
/// Every installed handler hears every signal, so concurrent signal tests
/// would cancel each other's runs.
#[cfg(test)]
pub(crate) static SIGNAL_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// The window after a first interrupt inside which a repeat interrupt
/// forces an immediate exit.
///
/// A UX choice, not a correctness bound: after the window elapses the
/// handler treats a fresh interrupt as a new first one.
const DOUBLE_CTRL_C_WINDOW: Duration = Duration::from_secs(2);

/// What an arriving interrupt means for the run.
///
/// Separated from the OS edge so the decision rule is testable without
/// delivering a real signal.
#[derive(Debug, PartialEq, Eq)]
enum InterruptDecision {
    /// A first interrupt, asking the loop for a cooperative stop.
    ///
    /// The bridge trips the agent's cancel signal and arms the repeat
    /// window; the loop itself stops at its next check point and reports
    /// the run as cancelled rather than failed.
    Cancel,

    /// A repeat interrupt inside the window, declining further waiting.
    ///
    /// The force hook runs first — flushing whatever durable state the
    /// host attached — and the process then exits with 130 instead of
    /// waiting out a possibly-stuck turn. The status is fixed rather
    /// than signal-derived: a forced SIGTERM reports the same 130 as a
    /// forced Ctrl-C, matching the module's one-code-per-meaning exit
    /// contract.
    Force,
}

/// Classify an interrupt by the time since the previous one.
///
/// The classification is time-based because the engine resets the cancel
/// signal at the end of every run, so the signal's own state cannot carry
/// first-vs-repeat across a process lifetime — only the handler's clock
/// can.
fn classify_interrupt(previous: Option<Instant>, now: Instant) -> InterruptDecision {
    match previous {
        Some(previous) if now.duration_since(previous) <= DOUBLE_CTRL_C_WINDOW => {
            InterruptDecision::Force
        }
        _ => InterruptDecision::Cancel,
    }
}

/// Persistent interrupt listeners, installed once for the bridge's whole
/// lifetime.
///
/// A signal that arrives while the bridge is between waits is captured
/// by the same registration the next wait reads — the listeners are
/// never recreated per wait, so no interrupt is lost to a
/// re-registration gap (the loss mode this structure exists to close).
/// One-event-per-signal is a different guarantee, and tokio's streams
/// provide it on neither platform: notifications arriving before the
/// stream is polled again coalesce into one, so a repeat landing inside
/// that gap merges with its predecessor. A human's double press is
/// spaced far beyond the gap; a script firing two kills back-to-back
/// can surface a single cooperative cancel instead of the forced exit,
/// so a reliable orchestrator force-quit belongs to SIGKILL, not to the
/// double-press hatch. A listener the platform refuses to install
/// becomes `None`, which never fires — the bridge stays alive on the
/// signals it does have.
struct InterruptListeners {
    /// The Windows Ctrl-C stream, `None` when registration failed.
    ///
    /// Created during [`install`](Self::install) — the platform's console
    /// handler registers on creation, not on first poll — so a Ctrl-C
    /// before the first wait is captured, mirroring the Unix fix.
    #[cfg(windows)]
    interrupt: Option<signal::windows::CtrlC>,

    /// The Ctrl-C stream, `None` when the platform refused the
    /// registration.
    ///
    /// A persistent stream rather than a per-wait future: a signal
    /// delivered between waits lands on this same registration and is
    /// observed by the next [`wait`](Self::wait).
    #[cfg(unix)]
    interrupt: Option<signal::unix::Signal>,

    /// The SIGTERM stream, `None` when the platform refused the
    /// registration.
    ///
    /// Present so a supervisor's graceful-shutdown request takes the same
    /// cooperative path as Ctrl-C instead of the default disposition.
    #[cfg(unix)]
    terminate: Option<signal::unix::Signal>,
}

impl InterruptListeners {
    /// Install the listeners for the bridge's whole lifetime.
    ///
    /// Registration happens here, before the bridge handle is handed to
    /// the caller, so a signal arriving immediately after installation is
    /// already captured. A platform refusal is reported to stderr and
    /// leaves that listener absent rather than failing the install.
    fn install() -> Self {
        #[cfg(unix)]
        {
            let install = |kind, name| match signal::unix::signal(kind) {
                Ok(stream) => Some(stream),
                Err(error) => {
                    report(&format!("dch: cannot install the {name} listener: {error}"));
                    None
                }
            };
            Self {
                interrupt: install(signal::unix::SignalKind::interrupt(), "SIGINT"),
                terminate: install(signal::unix::SignalKind::terminate(), "SIGTERM"),
            }
        }
        #[cfg(windows)]
        {
            let interrupt = match signal::windows::ctrl_c() {
                Ok(stream) => Some(stream),
                Err(error) => {
                    report(&format!("dch: cannot install the Ctrl-C listener: {error}"));
                    None
                }
            };
            Self { interrupt }
        }
        #[cfg(not(any(unix, windows)))]
        Self {}
    }

    /// Block until the process receives an interrupt.
    ///
    /// Waits on Ctrl-C, and additionally on SIGTERM on Unix so a
    /// supervisor's graceful-shutdown request takes the same cooperative
    /// path. The listeners persist across calls, so no interrupt is lost
    /// to a re-registration gap. The wait answers with the name of the
    /// signal that arrived, for the record of it.
    #[cfg(unix)]
    async fn wait(&mut self) -> &'static str {
        match (self.interrupt.as_mut(), self.terminate.as_mut()) {
            (Some(interrupt), Some(terminate)) => {
                tokio::select! {
                    _ = interrupt.recv() => "SIGINT",
                    _ = terminate.recv() => "SIGTERM",
                }
            }
            (Some(interrupt), None) => {
                interrupt.recv().await;
                "SIGINT"
            }
            (None, Some(terminate)) => {
                terminate.recv().await;
                "SIGTERM"
            }
            (None, None) => std::future::pending().await,
        }
    }

    /// Windows waits on the persistently registered Ctrl-C stream.
    ///
    /// The platform registers one handler for the process's life, so
    /// this arm simply awaits the shared stream — nothing is armed
    /// or disarmed here; the registration the runtime made is the
    /// whole of the platform wiring.
    #[cfg(windows)]
    async fn wait(&mut self) -> &'static str {
        match self.interrupt.as_mut() {
            Some(interrupt) => {
                interrupt.recv().await;
                "CTRL_C"
            }
            None => std::future::pending().await,
        }
    }

    /// Platforms with neither persistent pair nor console stream cannot
    /// listen; the wait parks forever and says so.
    #[cfg(not(any(unix, windows)))]
    async fn wait(&mut self) -> &'static str {
        report(
            "dch: this platform cannot listen for interrupts — the current \
             run cannot be cancelled",
        );
        std::future::pending().await
    }
}

/// The bridge's interrupt source.
///
/// Production waits on the process's real signal listeners; tests drive
/// the loop through a channel, one item per simulated interrupt, so the
/// decision sequence is deterministic without real signals.
enum InterruptSource {
    /// The process's real listeners, installed once at bridge start.
    ///
    /// Every wait reads the same registration, so interrupts delivered at
    /// any point in the bridge's life are observed in order.
    Listeners(InterruptListeners),

    /// The test stand-in, one channel item per simulated interrupt.
    ///
    /// Present only in test builds; it lets the decision loop be driven
    /// deterministically without delivering real signals to the process.
    #[cfg(test)]
    Channel(ChannelSource),
}

impl InterruptSource {
    /// Block until this source's next interrupt, and name it.
    ///
    /// Dispatches to the variant's concrete wait, which for the real
    /// listeners selects across both registered signals; the answer is the
    /// signal's own name, for the record of it. The returned future is
    /// `Send` because the bridge runs on a spawned task.
    async fn wait(&mut self) -> &'static str {
        match self {
            Self::Listeners(listeners) => listeners.wait().await,
            #[cfg(test)]
            Self::Channel(channel) => match channel.rx.recv().await {
                Some(name) => name,
                None => std::future::pending().await,
            },
        }
    }
}

/// The test interrupt source: a channel receiving one item per interrupt.
///
/// Driving the bridge through the channel makes the decision loop's
/// first-cancel-then-force sequence deterministic without delivering real
/// signals to the test process. Items classify at dequeue time, mirroring
/// OS signals processed after a busy stretch: a burst queued in advance
/// classifies back-to-back — and forces — regardless of when it was sent,
/// so a test exercising window expiry must space its sends in real time
/// or pin the classification through [`classify_interrupt`] directly.
#[cfg(test)]
struct ChannelSource {
    /// One name is received per simulated interrupt.
    ///
    /// The loop's wait resolves with the name each time the test sends
    /// across the paired sender, standing in for the OS signal stream.
    rx: tokio::sync::mpsc::UnboundedReceiver<&'static str>,
}

/// How a bridge task ended.
///
/// Distinguished so the caller treats an ordered shutdown differently from
/// a forced exit: only a forced exit terminates the process.
#[derive(Debug, PartialEq, Eq)]
enum BridgeOutcome {
    /// The run's owner stopped the bridge.
    ///
    /// An ordered shutdown: the force hook never ran, and the process
    /// carries on — the caller finalizes the run's own outcome.
    Stopped,

    /// A repeat interrupt landed inside the window and the hook ran.
    ///
    /// The caller must terminate the process with the interrupt status;
    /// everything up to the last cooperative check point is already
    /// durable at this point.
    Forced,

    /// A repeat interrupt landed while the host was finalizing.
    ///
    /// The force hook ran and the exit was recorded as pending instead
    /// of taken: the host is persisting a resolved run's durable state,
    /// and an immediate exit would void it. The host reads the pending
    /// flag after its writes land and honors the interrupt's status on
    /// its own exit path — nothing here terminates the process.
    Deferred,
}

/// Report a message to stderr without letting a broken stream take the
/// caller down.
///
/// `eprintln!` panics when the write itself fails — a closed or piped
/// fd 2 being ordinary in CI — and such a panic on a terminal path
/// strands the run without its marker or exit code. The write is the
/// caller's own: it waits for the stream, and for the process's stderr
/// lock should another writer hold it. An exit path that must not wait
/// takes [`report_within`] instead.
pub(crate) fn report(message: &str) {
    use std::io::Write as _;
    drop(writeln!(std::io::stderr(), "{message}"));
}

/// How long an exit path waits for its last word to be said.
///
/// A last word is best-effort by nature: the exit that says it is leaving,
/// and an open stderr takes a line in microseconds. Fifty milliseconds is
/// a thousand times that, and a tenth of the forced exit's own bound — a
/// stream that has not taken the line by then is not going to in time,
/// and the exit goes on without it.
pub(crate) const LAST_WORD_BOUND: Duration = Duration::from_millis(50);

/// The name of the thread that says an exit path's last word.
///
/// Named, so a stderr that will not take the line shows where the write
/// went: `/proc/<pid>/task/*/comm`.
const LAST_WORD_THREAD_NAME: &str = "dch-last-word";

/// How many last-word workers may stand at once.
///
/// A worker blocked on a full stream stays blocked until the stream drains
/// or the process leaves, and every word said meanwhile would be another
/// thread the live process keeps: four is a word for each of an exit's
/// own and the bridge's three, and a fifth is dropped rather than kept.
const LAST_WORD_WORKERS: usize = 4;

/// The last-word workers standing now, blocked or saying.
///
/// Taken by a word on its way to a worker and returned when the worker has
/// said it or failed to; a worker blocked on the stream keeps its place, which
/// is what makes the pool a bound.
static LAST_WORD_BUSY: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// The words dropped because every last-word worker stood, for a pin.
///
/// Counted only under test, and read by the pool's pin beside the standing
/// count: a word past the pool leaves no other trace, by design.
#[cfg(test)]
static LAST_WORD_DROPPED: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// The signal events a full queue refused, for a pin.
///
/// Counted only under test: admission is the bridge's to read, and a pin
/// reads it here rather than inferring it from a clock.
#[cfg(test)]
static SIGNAL_EVENTS_REFUSED: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);

/// The signal events a full queue refused, for a pin.
///
/// The count since the process began; a pin reads the difference across its
/// burst, since another test's bridge may have refused its own.
#[cfg(test)]
pub(crate) fn signal_events_refused() -> usize {
    SIGNAL_EVENTS_REFUSED.load(Ordering::SeqCst)
}

/// The pin's seam: the next last word's worker is refused with this set, as an OS that would not make it.
///
/// Taken by the next word alone, as the refusal would be: the spawn answers
/// the error an OS gives, and nothing is asked of the OS, which no pin could
/// make refuse a thread on demand.
#[cfg(test)]
static REFUSE_LAST_WORD_WORKER: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// Refuse the next last word's worker, as a pin asks.
///
/// Read once, by the next word said; the word after it is carried as ever.
#[cfg(test)]
pub(crate) fn refuse_next_last_word_worker() {
    REFUSE_LAST_WORD_WORKER.store(true, Ordering::SeqCst);
}

/// Say a message on the terminal line, best-effort, waiting for it no longer than `bound`.
///
/// For the paths that must not be held by the stream: once a forced exit
/// has begun, no write to stderr may stand between the signal and
/// `process::exit` — neither a pipe under backpressure, nor the process's
/// stderr lock held by a writer that is blocked on one, as the exit's log
/// words may be when the stream is full. The message is written by a
/// worker of its own, to the descriptor directly where the platform lets
/// it ([`write_stderr_directly`]), so it takes its place behind whatever
/// room the stream has rather than behind the lock; the caller waits for
/// it only until `bound` ([`LAST_WORD_BOUND`] is the exit's share). An
/// open stderr has the line well inside the bound; a blocked one loses
/// it, as a last word may be lost. The workers are a fixed pool
/// ([`LAST_WORD_WORKERS`]): a word that finds them all standing is
/// dropped at once, not given a thread of its own to stand on the same
/// stream. A worker the OS refuses drops the word too, and nothing here
/// falls back to the caller's own thread — not for the word, and not for
/// a diagnostic about it, which would be a word on the stream that
/// refused, said where no bound holds.
pub(crate) fn report_within(message: &str, bound: Duration) {
    let line = format!("{message}\n");
    if !take_a_last_word_worker() {
        return;
    }
    let (done, answered) = std::sync::mpsc::channel::<()>();
    let carrying = line;
    let saying = move || {
        write_stderr_directly(&carrying);
        let _sent = done.send(());
        LAST_WORD_BUSY.fetch_sub(1, Ordering::SeqCst);
    };
    #[cfg(test)]
    let refused = REFUSE_LAST_WORD_WORKER.swap(false, Ordering::SeqCst);
    #[cfg(not(test))]
    let refused = false;
    let started = if refused {
        Err(std::io::Error::other("the pin's refused thread"))
    } else {
        std::thread::Builder::new()
            .name(LAST_WORD_THREAD_NAME.to_string())
            .spawn(saying)
    };
    match started {
        Ok(_detached) => {
            let _heard = answered.recv_timeout(bound);
        }
        Err(_refused) => {
            LAST_WORD_BUSY.fetch_sub(1, Ordering::SeqCst);
        }
    }
}

/// The last-word workers standing now, for a pin.
///
/// Read by the pool's pin as the words are handed over and again once the
/// stream lets them go.
#[cfg(test)]
pub(crate) fn last_word_workers_busy() -> usize {
    LAST_WORD_BUSY.load(Ordering::SeqCst)
}

/// The words dropped because every last-word worker stood, for a pin.
///
/// The count since the process began; the pool's pin runs alone in its child,
/// so it reads its own words and nothing else's.
#[cfg(test)]
pub(crate) fn last_word_words_dropped() -> usize {
    LAST_WORD_DROPPED.load(Ordering::SeqCst)
}

/// Take a place among the last-word workers, or answer that they all stand.
///
/// One compare-and-exchange, so two words arriving together cannot take the
/// last place both; a word refused here is dropped before anything else is
/// done for it, and the pool's pin counts it under test.
fn take_a_last_word_worker() -> bool {
    let taken = LAST_WORD_BUSY.try_update(Ordering::SeqCst, Ordering::SeqCst, |busy| {
        (busy < LAST_WORD_WORKERS).then_some(busy.saturating_add(1))
    });
    if let Err(_standing) = taken {
        #[cfg(test)]
        LAST_WORD_DROPPED.fetch_add(1, Ordering::SeqCst);
    }
    taken.is_ok()
}

/// Write `line` to the process's stderr as a last word is written: to the descriptor itself, behind no lock.
///
/// The exit's words are said while another writer may be blocked on the
/// stream holding the stderr lock; a line written through that lock would
/// wait for it, and a line the stream has room for would be lost for a
/// longer one it has not. So the bytes go to descriptor 2 as the OS takes
/// them, in order, as far as the stream will have them; a write that fails
/// or is cut short ends the word, best-effort as it is. Where the platform
/// has no such direct way, the line takes the ordinary one.
pub(crate) fn write_stderr_directly(line: &str) {
    #[cfg(unix)]
    {
        let mut rest = line.as_bytes();
        while !rest.is_empty() {
            // SAFETY: a write of the remaining bytes to this process's own
            // stderr descriptor, which stays open for the process's life;
            // the slice outlives the call.
            let written = unsafe {
                libc::write(
                    libc::STDERR_FILENO,
                    rest.as_ptr().cast::<libc::c_void>(),
                    rest.len(),
                )
            };
            if written < 0 {
                // A signal in the middle of the write is the one failure
                // worth another try; anything else ends the word.
                if std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted {
                    continue;
                }
                return;
            }
            let taken = usize::try_from(written).unwrap_or(0);
            if taken == 0 {
                return;
            }
            let Some(unwritten) = rest.get(taken..) else {
                return;
            };
            if unwritten.is_empty() {
                return;
            }
            rest = unwritten;
        }
    }
    #[cfg(not(unix))]
    {
        report(line.trim_end_matches('\n'));
    }
}

/// Record an interrupt: which signal, in which phase, and whether it is
/// the one forcing the process out.
///
/// Whether the process's log is written to stderr inline, as a headless run's is.
///
/// Set by the install as it builds such a layer, read by the bridge: an
/// event the inline layer would write is a write the stream may hold, and
/// the bridge must reach the cancel or the force hook before any stream
/// holds it. Never unset — a layer built once may be rebuilt, never
/// unbuilt.
static LOG_WRITTEN_INLINE: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// Note that the process's log is written to stderr inline.
///
/// The install's call, as it builds the headless run's inline layer; the
/// bridge reads it through [`signal_arrived`].
pub(crate) fn note_log_written_inline() {
    LOG_WRITTEN_INLINE.store(true, Ordering::SeqCst);
}

/// How many signal events may wait for the saying thread.
///
/// A thread held by the stream holds one event, and the events behind it
/// wait in the queue with their dispatchers. Eight is a burst of presses far
/// past what the window's two seconds admits; past it an event is dropped
/// rather than queued, since the thread is held and the bridge has gone on.
const SIGNAL_EVENTS_BOUND: usize = 8;

/// The one thread the signal events are said from where the bridge must not say them.
///
/// A bounded sender into a thread started once: the events keep their order,
/// each said whole through the dispatcher of the thread that saw the signal,
/// and the bridge admits one without waiting — a full queue drops it, as a
/// last word is dropped past its pool. `None` when the OS refused the
/// thread, and the events are dropped.
static SIGNAL_EVENTS: std::sync::OnceLock<Option<std::sync::mpsc::SyncSender<SignalEvent>>> =
    std::sync::OnceLock::new();

/// One signal as the bridge saw it, on its way to the thread that says it.
///
/// What travels down the channel to the saying thread: the event's own three
/// facts, the dispatcher that must say them, and the way back to the bridge
/// that waits for word it was said.
struct SignalEvent {
    /// The signal's name.
    ///
    /// The kernel's own word for it, as the bridge classified it.
    signal: &'static str,

    /// The phase it arrived in.
    ///
    /// The run, a finalization, or the construction — where the bridge stood.
    phase: &'static str,

    /// Whether it is the forcing one.
    ///
    /// The repeat inside the window, which the hook's exit answers.
    forced: bool,

    /// The dispatcher of the thread that saw it, so the event is recorded and logged as that thread's would be.
    ///
    /// A clone of the bridge thread's default, entered by the saying thread
    /// for the length of the one event: the relay lifts it into the recorder's
    /// queue as the bridge's own emission would have.
    dispatch: tracing::Dispatch,

    /// Told once the event has been said, for the bridge that waits for it before it acts.
    ///
    /// Sent after the emission returns, whether the stream took the line or
    /// held it for the bound; never sent when the saying thread never runs.
    said: std::sync::mpsc::Sender<()>,
}

/// A `tracing` event the telemetry relay lifts into `process.signal`. It
/// goes out before the bridge acts — the cancel, or the hook and the exit —
/// so the record is queued ahead of whatever the action writes; on a forced
/// exit the close still leads it in the file, by the close's own rule.
///
/// Said on the bridge's own thread unless that write could be held by the
/// stream: where the process's log is written to stderr inline and the
/// directive lets this event through, the formatter would write it there
/// and then, and a full pipe would hold the bridge before the cancel or
/// the hook. There the event is handed to the one thread ([`SIGNAL_EVENTS`])
/// that says it through the bridge thread's dispatcher, and the bridge
/// waits for word that it was said before it acts — no longer than
/// [`LAST_WORD_BOUND`], since the stream that holds the event must not
/// hold the bridge with it. Where the stream takes the line the record is
/// queued ahead of the action as ever; where it does not, the event may be
/// lost, as the exit's own words may be, and the bridge reaches the action.
fn signal_arrived(signal: &'static str, phase: &'static str, forced: bool) {
    if log_written_inline() && tracing::enabled!(target: "dch::signal", tracing::Level::INFO) {
        say_signal_from_the_thread(signal, phase, forced);
        return;
    }
    say_signal(signal, phase, forced);
}

/// Whether the process's log is written to stderr inline.
///
/// Read before each signal event: with the flag unset the event is the
/// bridge's own write, queued ahead of the action as it always was.
fn log_written_inline() -> bool {
    LOG_WRITTEN_INLINE.load(Ordering::SeqCst)
}

/// The signal event itself: the structured record the relay lifts, and the log line where the directive names it.
///
/// The one spelling, on whichever thread says it; its order among the
/// action's records is the saying thread's business.
fn say_signal(signal: &'static str, phase: &'static str, forced: bool) {
    tracing::info!(
        target: "dch::signal",
        kind = "process.signal",
        signal,
        phase,
        forced,
    );
}

/// Hand the signal event to the thread that says it, where the bridge's own thread must not, and wait for word that it was said.
///
/// Admitted without waiting: an event past the queue's bound is dropped at
/// once, and no word is waited for it.
/// The wait is the event's own bound: a stream that takes the line has the
/// word back in microseconds, and the bridge acts with the record queued
/// ahead of it; a stream that holds the line keeps the saying thread, and the
/// bridge acts once the bound is spent — the record may then be lost, as the
/// exit's words may be, rather than the action.
fn say_signal_from_the_thread(signal: &'static str, phase: &'static str, forced: bool) {
    let sender = SIGNAL_EVENTS.get_or_init(|| {
        let (tx, rx) = std::sync::mpsc::sync_channel::<SignalEvent>(SIGNAL_EVENTS_BOUND);
        let started = std::thread::Builder::new()
            .name(SIGNAL_EVENT_THREAD_NAME.to_string())
            .spawn(move || {
                for event in rx {
                    tracing::dispatcher::with_default(&event.dispatch, || {
                        say_signal(event.signal, event.phase, event.forced);
                    });
                    let _said = event.said.send(());
                }
            });
        started.ok().map(|_detached| tx)
    });
    let (said, said_on) = std::sync::mpsc::channel::<()>();
    let Some(sender) = sender else {
        return;
    };
    let event = SignalEvent {
        signal,
        phase,
        forced,
        dispatch: tracing::dispatcher::get_default(tracing::Dispatch::clone),
        said,
    };
    if sender.try_send(event).is_err() {
        #[cfg(test)]
        SIGNAL_EVENTS_REFUSED.fetch_add(1, Ordering::SeqCst);
        return;
    }
    let _heard = said_on.recv_timeout(LAST_WORD_BOUND);
}

/// The name of the thread that says the signal events the bridge must not say itself.
///
/// Named like the log's and the last words', so a stream that holds an event
/// shows where the write went.
const SIGNAL_EVENT_THREAD_NAME: &str = "dch-signal-event";

/// Run a host hook so its panic cannot void the terminal action.
///
/// The hook writes durable state on the way out; whatever it leaves
/// undone, the caller still performs the exit the interrupt promised.
fn run_hook_guarded(hook: impl Fn()) {
    drop(std::panic::catch_unwind(std::panic::AssertUnwindSafe(hook)));
}

/// The interrupt-bridge decision loop, parameterized over the interrupt
/// source so tests can drive it without OS signals.
///
/// Runs until a repeat interrupt lands inside the window — the first
/// interrupt cooperatively cancels through `fire` and arms the window with
/// the listener still attached, the window's expiry re-arms a fresh
/// first-interrupt, and a repeat inside the window runs `on_force` and
/// yields [`BridgeOutcome::Forced`] — or until the stop signal fires,
/// which yields [`BridgeOutcome::Stopped`]. The selects are biased with
/// the stop request first, so a buffered interrupt — even a repeat that
/// would force — cannot preempt an ordered shutdown and override the
/// outcome the host has already finalized; among the rest, a ready
/// interrupt outranks the window's expiry, so a repeat landing as the
/// window closes still forces instead of being downgraded to a fresh
/// cancellation. The cancel trips before its
/// notice is written, and a panicking hook is contained — a broken
/// stderr or a failing hook cannot strand the run without either
/// exit path. A repeat that lands while `finalizing` is armed never
/// exits the process: the hook still runs, the repeat is recorded in
/// `pending_force`, and the loop yields [`BridgeOutcome::Deferred`]
/// for the host to honor once its durable writes have landed.
async fn bridge_loop(
    source: &mut InterruptSource,
    stop: &mut tokio::sync::watch::Receiver<bool>,
    fire: impl Fn(),
    on_force: impl Fn() + Send + 'static,
    finalizing: &AtomicBool,
    pending_force: &AtomicBool,
) -> BridgeOutcome {
    let mut previous: Option<Instant> = None;
    loop {
        let name = if let Some(then) = previous {
            let window = tokio::time::sleep(
                then.checked_add(DOUBLE_CTRL_C_WINDOW)
                    .map_or(DOUBLE_CTRL_C_WINDOW, |deadline| {
                        deadline.saturating_duration_since(Instant::now())
                    }),
            );
            tokio::select! {
                biased;

                _ = stop.changed() => return BridgeOutcome::Stopped,
                name = source.wait() => name,
                () = window => {
                    previous = None;
                    continue;
                }
            }
        } else {
            tokio::select! {
                biased;

                _ = stop.changed() => return BridgeOutcome::Stopped,
                name = source.wait() => name,
            }
        };
        let now = Instant::now();
        let phase = if finalizing.load(Ordering::SeqCst) {
            "finalize"
        } else {
            "run"
        };
        match classify_interrupt(previous, now) {
            InterruptDecision::Cancel => {
                signal_arrived(name, phase, false);
                fire();
                // Every word the bridge says is a last word: a blocked
                // stream here would hold the loop before the repeat that
                // forces the exit could ever be read.
                report_within(
                    "dch: interrupt received — cancelling the current turn \
                     (repeat the interrupt to quit immediately)",
                    LAST_WORD_BOUND,
                );
                previous = Some(now);
            }
            InterruptDecision::Force => {
                signal_arrived(name, phase, true);
                // The hook runs on the blocking pool, and the loop awaits
                // it: its telemetry shutdown waits on the HTTP batcher, a
                // task of this runtime, which could never answer while the
                // hook held the only thread that polls it — a healthy
                // collector lost its tail to that. The runtime polls on.
                let hooked = tokio::task::spawn_blocking(move || run_hook_guarded(on_force)).await;
                // The words on the way out wait for nothing: the hook may
                // have left a writer blocked on a full stderr, holding the
                // stream's lock, and nothing said from here to the exit may
                // wait for it — or for the stream — past its bound.
                if hooked.is_err() {
                    report_within(
                        "dch: the forced-exit hook never ran: the blocking pool was gone",
                        LAST_WORD_BOUND,
                    );
                }
                if finalizing.load(Ordering::SeqCst) {
                    report_within(
                        "dch: second interrupt received — exit deferred \
                         until the run's transcript is saved",
                        LAST_WORD_BOUND,
                    );
                    pending_force.store(true, Ordering::SeqCst);
                    return BridgeOutcome::Deferred;
                }
                report_within(
                    "dch: second interrupt received — forcing exit (130)",
                    LAST_WORD_BOUND,
                );
                return BridgeOutcome::Forced;
            }
        }
    }
}

/// Install the SIGINT/SIGTERM bridge to the agent's shared
/// [`CancelSignal`].
///
/// Spawns one background task on the current tokio runtime and returns
/// immediately. The first interrupt cancels the in-flight turn
/// cooperatively — the loop stops at its next check point and `run`
/// returns `LoopError::Cancelled`, which the host maps to exit code 130. A
/// second interrupt within [`DOUBLE_CTRL_C_WINDOW`] runs `on_force` — a
/// host hook for durable state, such as the done-file marker — and exits
/// the process with 130; the hook runs contained, so its panic cannot
/// void the exit. Once the host calls [`CancelBridge::begin_finalization`]
/// the second interrupt no longer exits the process: the hook still runs,
/// the exit is recorded as pending, and the host honors it after
/// persisting its durable state. The listener stays armed across the window, so the
/// repeat is never lost to a re-registration gap — though a repeat
/// arriving before the previous interrupt is consumed can coalesce with
/// it (see `InterruptListeners`); once the window elapses, a fresh
/// interrupt starts a new cooperative cancellation.
///
/// Call once, after constructing the runner and before awaiting its run,
/// so an early interrupt cannot be missed, and stop the returned bridge
/// when the run ends — its window state dies with it, so a later run in
/// the same process never inherits an older bridge's state. Install the
/// successor bridge before stopping this one to stay interruptible
/// across the handoff on every platform; on Unix the OS handler
/// additionally stays registered for the runtime's lifetime (the
/// stray-signal test pins the gap's capture-and-discard), while on
/// Windows persistence across a dropped Ctrl-C stream is unverified.
/// The signature carries only the signal
/// and a hook — not the runner — so any mode can install the same
/// bridge against its own runner's signal; a session that swaps
/// runners mid-life installs [`install_live_cancel_handler`]
/// instead, against the shared cell the swap rewrites.
///
/// `finalizing` is the caller's own flag, the one
/// [`CancelBridge::begin_finalization`] sets: a hook that must know
/// whether a repeat's exit will be deferred reads the same flag the loop
/// does — a telemetry close leaves a finalizing run to its guard, since
/// the process is not leaving yet.
pub fn install_cancel_handler(
    cancel: Arc<CancelSignal>,
    finalizing: Arc<AtomicBool>,
    on_force: impl Fn() + Send + 'static,
) -> CancelBridge {
    spawn_bridge(move || cancel.cancel(), on_force, finalizing)
}

/// Install the SIGINT/SIGTERM bridge against a swapped signal cell.
///
/// The TUI session's live cancel signal sits in a shared cell the
/// driver rewrites at every runner rebuild (`/model`, `/resume`, a
/// cross-provider switch); locking the cell at each interrupt means
/// the cooperative stop always reaches the runner in flight, never
/// the startup runner's dead handle a fixed bridge would keep
/// cancelling. The force hook and the stop discipline are the fixed
/// bridge's own.
pub fn install_live_cancel_handler(
    shared: Arc<std::sync::Mutex<Arc<CancelSignal>>>,
    on_force: impl Fn() + Send + 'static,
) -> CancelBridge {
    spawn_bridge(
        move || {
            shared
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .cancel();
        },
        on_force,
        std::sync::Arc::new(AtomicBool::new(false)),
    )
}

/// Spawn the bridge task around its cancel fire and its force hook.
///
/// The two installers' shared body: the source is installed, the loop
/// runs to its outcome, and a forced outcome exits the process with
/// the interrupt status. What differs between the installers is only
/// the fire — which signal a cooperative stop trips. The finalizing flag
/// is the caller's, shared with its hook; the live installer's is its own,
/// since a TUI session never finalizes a run through this bridge.
fn spawn_bridge(
    fire: impl Fn() + Send + 'static,
    on_force: impl Fn() + Send + 'static,
    finalizing: std::sync::Arc<AtomicBool>,
) -> CancelBridge {
    let (stop, mut stop_rx) = tokio::sync::watch::channel(false);
    let pending_force = std::sync::Arc::new(AtomicBool::new(false));
    let loop_finalizing = std::sync::Arc::clone(&finalizing);
    let loop_pending_force = std::sync::Arc::clone(&pending_force);
    let mut source = InterruptSource::Listeners(InterruptListeners::install());
    let task = tokio::spawn(async move {
        let outcome = bridge_loop(
            &mut source,
            &mut stop_rx,
            fire,
            on_force,
            &loop_finalizing,
            &loop_pending_force,
        )
        .await;
        if outcome == BridgeOutcome::Forced {
            std::process::exit(130);
        }
    });
    CancelBridge {
        stop,
        task,
        finalizing,
        pending_force,
    }
}

/// Install a construction-phase interrupt handler.
///
/// Before the runner exists there is nothing to cancel cooperatively, so
/// any SIGINT or SIGTERM during construction runs `on_interrupt` — a host
/// hook for durable state, such as the done-file marker — and exits the
/// process with 130; the hook runs contained, so its panic cannot void
/// the exit. Listeners are registered before this function
/// returns, closing the default-disposition window an unaided spawn would
/// have.
///
/// Stop the returned bridge once the full bridge is installed; the two
/// may briefly overlap, where an interrupt fails closed through the
/// construction hook.
pub fn install_construction_handler(on_interrupt: impl Fn() + Send + 'static) -> CancelBridge {
    let (stop, mut stop_rx) = tokio::sync::watch::channel(false);
    let mut source = InterruptSource::Listeners(InterruptListeners::install());
    let task = tokio::spawn(async move {
        if construction_loop(&mut source, &mut stop_rx, on_interrupt).await {
            std::process::exit(130);
        }
    });
    CancelBridge {
        stop,
        task,
        finalizing: std::sync::Arc::new(AtomicBool::new(false)),
        pending_force: std::sync::Arc::new(AtomicBool::new(false)),
    }
}

/// The construction bridge's single decision step, parameterized over the
/// interrupt source so tests can drive it without OS signals.
///
/// One wait, two exits: an interrupt runs `on_interrupt` and reports that
/// the caller must exit with the interrupt status; a stop request ends
/// the wait and reports an orderly shutdown instead.
/// [`install_construction_handler`] keeps the process exit out of this
/// loop, so the test stand-in never terminates the test process.
async fn construction_loop(
    source: &mut InterruptSource,
    stop: &mut tokio::sync::watch::Receiver<bool>,
    on_interrupt: impl Fn(),
) -> bool {
    tokio::select! {
        _ = stop.changed() => false,
        name = source.wait() => {
            report("dch: interrupt received during startup — exiting (130)");
            signal_arrived(name, "construction", true);
            run_hook_guarded(on_interrupt);
            true
        }
    }
}

/// A handle over the interrupt bridge installed for one run.
///
/// Stopping the bridge ends its task and drops its listener streams,
/// and the window state dies with it. On Unix, the OS-level handler
/// installed on first registration stays installed for the
/// signal-enabled runtime's lifetime, so a signal arriving in a
/// stop→reinstall gap is captured and discarded rather than allowed to
/// kill by the default disposition — pinned by the stray-signal test;
/// on Windows the console handler's persistence across a dropped
/// Ctrl-C stream is not verified here. A host that must stay
/// interruptible across the gap installs the next bridge before
/// stopping this one — the one handoff that holds on every platform.
/// Awaiting [`stop`](Self::stop) waits out the task so a late forced
/// exit can never race the run's own finalization.
#[derive(Debug)]
pub struct CancelBridge {
    /// Signals the bridge task to stop.
    ///
    /// The task selects on this channel beside its interrupt waits; when
    /// this handle drops the channel closes, ending any still-pending
    /// wait the same way.
    stop: tokio::sync::watch::Sender<bool>,

    /// The bridge task itself.
    ///
    /// Awaited by [`stop`](Self::stop) so the run's finalization happens
    /// only after the bridge is quiescent — a forced exit skips the wait
    /// because the process is already terminating.
    task: tokio::task::JoinHandle<()>,

    /// Whether the host has begun finalizing the resolved run.
    ///
    /// Shared with the bridge task, which reads it when classifying a
    /// repeat interrupt: once set, a `Force` decision runs the hook and
    /// records the pending exit instead of terminating the process over
    /// the host's durable writes.
    finalizing: std::sync::Arc<AtomicBool>,

    /// Whether a repeat interrupt landed during finalization.
    ///
    /// Set by the bridge task when a `Force` decision defers; read by the
    /// host after its writes land, as [`stop`](Self::stop) answers it once
    /// the task has finished, to honor the interrupt's exit status on its
    /// own return path. Read before that, it can still be `false` while the
    /// task sits in its force hook, about to set it.
    pending_force: std::sync::Arc<AtomicBool>,
}

impl CancelBridge {
    /// Stop the bridge, wait for its task to finish, and answer whether a
    /// repeat interrupt landed during finalization.
    ///
    /// The status is read after the task is joined, so a force the task was
    /// recording as it finished — its hook awaited while the host read the
    /// flag — is in the answer: before, the host read the flag first and
    /// the task set it after, and a deferred forced exit returned the run's
    /// own code instead of 130.
    ///
    /// Only a forced exit skips the wait — by definition the process is
    /// already terminating. A failed send just means the task is already
    /// gone. An abnormal task end — a panic inside the force hook is the
    /// realistic case, leaving the process alive with the force path
    /// dead — is logged to stderr rather than propagated, so a failed
    /// forced shutdown is at least observable during teardown.
    pub async fn stop(self) -> bool {
        self.stop.send(true).ok();
        if let Err(err) = self.task.await {
            report(&format!(
                "dch: the signal bridge task ended abnormally: {err}"
            ));
        }
        self.pending_force.load(Ordering::SeqCst)
    }

    /// Arm finalization: repeat interrupts defer from this point.
    ///
    /// The host calls this once its resolved outcome is durable and only
    /// bookkeeping remains — the title settle and the transcript save in
    /// the headless path. A repeat interrupt after this call runs the
    /// force hook and records a pending exit instead of terminating the
    /// process, so the host's remaining writes cannot be voided; the
    /// host honors the pending exit when they have landed. The armed
    /// state survives exactly one repeat: recording the deferred force
    /// ends the bridge task and with it the bridge's own listeners,
    /// while the platform handler remains installed — a third
    /// interrupt is captured and discarded rather than terminating
    /// the process, and SIGKILL is the reliable force if finalization
    /// hangs.
    pub fn begin_finalization(&self) {
        self.finalizing.store(true, Ordering::SeqCst);
    }
}

/// Refuse to run a real-signal test without a verified listener.
///
/// `InterruptListeners::install` tolerates a refused registration; a
/// kill with no listener installed takes the default disposition and
/// terminates the whole test binary, so each real-signal test first
/// proves this environment registers listeners at all — a registration
/// that succeeds here succeeds for the test's own install
/// microseconds later.
///
/// # Panics
///
/// When either listener fails to register — the calling test refuses
/// to run rather than default-kill the whole binary.
#[cfg(all(test, unix))]
pub(crate) fn assert_listeners_install() {
    let listeners = InterruptListeners::install();
    assert!(
        listeners.interrupt.is_some() && listeners.terminate.is_some(),
        "signal listeners refused to install — a real-signal kill would \
         terminate the whole test binary"
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    use crate::telemetry::test_support::in_a_child_process;

    #[test]
    fn a_first_interrupt_classifies_as_cancel() {
        let now = Instant::now();
        assert_eq!(
            classify_interrupt(None, now),
            InterruptDecision::Cancel,
            "no previous interrupt means this is a first one"
        );
    }

    #[test]
    fn an_interrupt_inside_the_window_classifies_as_force() {
        let now = Instant::now();
        let previous = now.checked_sub(Duration::from_millis(500)).unwrap_or(now);
        assert_eq!(
            classify_interrupt(Some(previous), now),
            InterruptDecision::Force,
            "a repeat inside the window forces"
        );
    }

    #[test]
    fn an_interrupt_after_the_window_classifies_as_cancel() {
        let now = Instant::now();
        let previous = now.checked_sub(Duration::from_secs(3)).unwrap_or(now);
        assert_eq!(
            classify_interrupt(Some(previous), now),
            InterruptDecision::Cancel,
            "past the window an interrupt starts a fresh cancellation"
        );
    }

    #[test]
    fn the_coalescing_window_is_two_seconds() {
        assert_eq!(
            DOUBLE_CTRL_C_WINDOW,
            Duration::from_secs(2),
            "the window is a deliberate, single-point tunable"
        );
    }

    /// The plumbing a channel-driven `bridge_loop` test exercises.
    ///
    /// Assembled by [`spawn_bridge_loop`]; each field is one handle the
    /// tests drive or observe, so a test body holds only its
    /// distinguishing steps.
    struct BridgeHarness {
        /// Sender standing in for the OS signal stream.
        ///
        /// One queued item models one delivered interrupt; sending is
        /// the test's only way to advance the loop.
        interrupts: tokio::sync::mpsc::UnboundedSender<&'static str>,

        /// The shared cancel signal the first interrupt trips.
        ///
        /// Observed through [`until_cancelled`] to confirm the
        /// cooperative leg before a test exercises the repeat.
        cancel: Arc<CancelSignal>,

        /// Whether the force hook has run.
        ///
        /// Set inside the hook closure itself, so an assertion on it
        /// proves the loop ran the hook before returning.
        hook_fired: Arc<std::sync::atomic::AtomicBool>,

        /// Stop sender for the loop's watch channel.
        ///
        /// Dropping it ends the loop the same way a stop request does,
        /// so a test that never stops must keep the harness alive.
        stop: tokio::sync::watch::Sender<bool>,

        /// Handle to the spawned loop.
        ///
        /// Awaiting it yields the loop's [`BridgeOutcome`], which every
        /// test asserts on.
        bridge: tokio::task::JoinHandle<BridgeOutcome>,

        /// The finalization latch shared with the loop.
        ///
        /// Stored by the harness so a test arms finalization exactly the
        /// way a host does, through the same shared flag the production
        /// handle exposes.
        finalizing: std::sync::Arc<AtomicBool>,

        /// The pending-exit latch shared with the loop.
        ///
        /// Read by a test after a deferred repeat to prove the loop
        /// recorded the exit it declined to take.
        pending_force: std::sync::Arc<AtomicBool>,
    }

    /// Spawn a `bridge_loop` driven by a channel interrupt source.
    ///
    /// Each test body is left with only its distinguishing steps — the
    /// channel pair, cancel signal, hook-flag plumbing, watch channel, and
    /// task spawn live here.
    fn spawn_bridge_loop() -> BridgeHarness {
        let (interrupts, received) = tokio::sync::mpsc::unbounded_channel::<&'static str>();
        let cancel = Arc::new(CancelSignal::new());
        let hook_cancel = Arc::clone(&cancel);
        let hook_fired = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let hook_flag = Arc::clone(&hook_fired);
        let mut source = InterruptSource::Channel(ChannelSource { rx: received });
        let (stop, mut stop_rx) = tokio::sync::watch::channel(false);
        let finalizing = std::sync::Arc::new(AtomicBool::new(false));
        let pending_force = std::sync::Arc::new(AtomicBool::new(false));
        let loop_finalizing = std::sync::Arc::clone(&finalizing);
        let loop_pending_force = std::sync::Arc::clone(&pending_force);
        let bridge = tokio::spawn(async move {
            bridge_loop(
                &mut source,
                &mut stop_rx,
                move || hook_cancel.cancel(),
                move || {
                    hook_flag.store(true, std::sync::atomic::Ordering::SeqCst);
                },
                &loop_finalizing,
                &loop_pending_force,
            )
            .await
        });
        BridgeHarness {
            interrupts,
            cancel,
            hook_fired,
            stop,
            bridge,
            finalizing,
            pending_force,
        }
    }

    /// Wait, bounded, for the first interrupt's cooperative cancel.
    ///
    /// Yielding lets the bridge task process the sent interrupt on the
    /// same runtime; the timeout keeps a stalled schedule from failing the
    /// test where a fixed sleep would have to guess the task's pace.
    async fn until_cancelled(cancel: &Arc<CancelSignal>) {
        tokio::time::timeout(Duration::from_secs(5), async {
            while !cancel.is_cancelled() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("the first interrupt must cooperatively cancel");
    }

    #[tokio::test]
    async fn a_dropped_channel_sender_parks_the_source_instead_of_interrupting() {
        let (interrupts, received) = tokio::sync::mpsc::unbounded_channel::<&'static str>();
        let mut source = InterruptSource::Channel(ChannelSource { rx: received });
        drop(interrupts);
        let decided = tokio::time::timeout(Duration::from_millis(150), source.wait()).await;
        assert!(
            decided.is_err(),
            "a closed source must park like a never-firing listener, not resolve"
        );
    }

    #[tokio::test]
    async fn a_repeat_interrupt_inside_the_window_runs_the_force_hook() {
        let harness = spawn_bridge_loop();

        // Both interrupts are queued before any waiting: the bridge
        // classifies them back-to-back, so the repeat lands inside the
        // window no matter how the scheduler interleaves the tasks.
        let _sent = harness.interrupts.send("SIGINT");
        let _sent = harness.interrupts.send("SIGINT");
        until_cancelled(&harness.cancel).await;

        let outcome = tokio::time::timeout(Duration::from_secs(5), harness.bridge)
            .await
            .expect("the bridge must decide within the test timeout")
            .unwrap();
        assert_eq!(
            outcome,
            BridgeOutcome::Forced,
            "a repeat inside the window forces"
        );
        assert!(
            harness.hook_fired.load(std::sync::atomic::Ordering::SeqCst),
            "the repeat inside the window must run the force hook before returning"
        );
    }

    #[tokio::test]
    async fn a_repeat_interrupt_during_finalization_defers_the_exit() {
        // The finalization contract: the outcome is durable, only
        // bookkeeping remains, and a repeat interrupt must not terminate
        // the process over it. The loop records the pending exit instead
        // — the hook still runs, the outcome defers, and the host reads
        // the latch to honor the interrupt once its writes land.
        let harness = spawn_bridge_loop();
        harness.finalizing.store(true, Ordering::SeqCst);

        // Both interrupts queued before any waiting: the repeat lands
        // inside the window no matter how the scheduler interleaves.
        let _sent = harness.interrupts.send("SIGINT");
        let _sent = harness.interrupts.send("SIGINT");
        until_cancelled(&harness.cancel).await;

        let outcome = tokio::time::timeout(Duration::from_secs(5), harness.bridge)
            .await
            .expect("the bridge must decide within the test timeout")
            .unwrap();
        assert_eq!(
            outcome,
            BridgeOutcome::Deferred,
            "a repeat during finalization defers instead of forcing"
        );
        assert!(
            harness.hook_fired.load(std::sync::atomic::Ordering::SeqCst),
            "the force hook still runs before the deferral records"
        );
        assert!(
            harness
                .pending_force
                .load(std::sync::atomic::Ordering::SeqCst),
            "the deferred exit is recorded for the host to honor"
        );
    }

    #[tokio::test]
    async fn a_panicking_force_hook_still_yields_the_forced_outcome() {
        let (interrupts, received) = tokio::sync::mpsc::unbounded_channel::<&'static str>();
        let cancel = Arc::new(CancelSignal::new());
        let mut source = InterruptSource::Channel(ChannelSource { rx: received });
        let (_keep_open, mut stop_rx) = tokio::sync::watch::channel(false);
        let finalizing = AtomicBool::new(false);
        let pending_force = AtomicBool::new(false);
        let bridge = tokio::spawn(async move {
            bridge_loop(
                &mut source,
                &mut stop_rx,
                move || cancel.cancel(),
                || {
                    panic!("the durable-state hook failed");
                },
                &finalizing,
                &pending_force,
            )
            .await
        });
        let _sent = interrupts.send("SIGINT");
        let _sent = interrupts.send("SIGINT");
        let outcome = tokio::time::timeout(Duration::from_secs(5), bridge)
            .await
            .expect("the bridge must decide within the test timeout")
            .unwrap();
        assert_eq!(
            outcome,
            BridgeOutcome::Forced,
            "a panicking hook must not void the forced exit"
        );
    }

    #[tokio::test]
    async fn a_panicking_construction_hook_still_reports_the_interrupt() {
        let (interrupts, received) = tokio::sync::mpsc::unbounded_channel::<&'static str>();
        let mut source = InterruptSource::Channel(ChannelSource { rx: received });
        let (_keep_open, mut stop_rx) = tokio::sync::watch::channel(false);
        let _sent = interrupts.send("SIGINT");
        let interrupted =
            construction_loop(&mut source, &mut stop_rx, || panic!("the hook failed")).await;
        assert!(
            interrupted,
            "a panicking hook must not void the startup exit"
        );
    }

    #[tokio::test]
    async fn a_stop_request_stops_the_bridge_without_forcing() {
        let harness = spawn_bridge_loop();

        let _sent = harness.interrupts.send("SIGINT");
        until_cancelled(&harness.cancel).await;

        harness.stop.send(true).ok();
        let outcome = tokio::time::timeout(Duration::from_secs(5), harness.bridge)
            .await
            .expect("the bridge must stop within the test timeout")
            .unwrap();
        assert_eq!(
            outcome,
            BridgeOutcome::Stopped,
            "a stop request must end the loop as an orderly stop"
        );
        assert!(
            !harness.hook_fired.load(std::sync::atomic::Ordering::SeqCst),
            "an orderly stop must not fire the force hook"
        );
    }

    #[tokio::test]
    async fn a_pending_stop_outranks_a_buffered_repeat_interrupt() {
        let harness = spawn_bridge_loop();

        // Both interrupts are queued before the stop, so when the task is
        // first polled the repeat is ready to force and the stop is ready
        // to end the loop — the stop must win, or an interrupt landing
        // during the host's finalization would exit(130) over the outcome
        // the host just recorded.
        let _sent = harness.interrupts.send("SIGINT");
        let _sent = harness.interrupts.send("SIGINT");
        harness.stop.send(true).ok();

        let outcome = tokio::time::timeout(Duration::from_secs(5), harness.bridge)
            .await
            .expect("the bridge must decide within the test timeout")
            .unwrap();
        assert_eq!(
            outcome,
            BridgeOutcome::Stopped,
            "a pending stop outranks a buffered repeat that would force"
        );
        assert!(
            !harness.hook_fired.load(std::sync::atomic::Ordering::SeqCst),
            "the buffered repeat must not run the force hook once the stop \
             is pending"
        );
    }

    #[tokio::test]
    async fn a_stop_request_ends_the_construction_loop_without_running_the_hook() {
        let (_interrupts, received) = tokio::sync::mpsc::unbounded_channel::<&'static str>();
        let mut source = InterruptSource::Channel(ChannelSource { rx: received });
        let (stop, mut stop_rx) = tokio::sync::watch::channel(false);
        let hook_fired = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let hook_flag = Arc::clone(&hook_fired);
        let run = tokio::spawn(async move {
            construction_loop(&mut source, &mut stop_rx, move || {
                hook_flag.store(true, std::sync::atomic::Ordering::SeqCst);
            })
            .await
        });

        stop.send(true).ok();
        let interrupted = tokio::time::timeout(Duration::from_secs(5), run)
            .await
            .expect("the loop must end within the test timeout")
            .unwrap();
        assert!(
            !interrupted,
            "a stop request is an orderly end, not an interrupt"
        );
        assert!(
            !hook_fired.load(std::sync::atomic::Ordering::SeqCst),
            "an orderly stop must not run the interrupt hook"
        );
    }

    #[tokio::test]
    async fn an_interrupt_runs_the_construction_hook_and_reports_the_exit() {
        let (interrupts, received) = tokio::sync::mpsc::unbounded_channel::<&'static str>();
        let mut source = InterruptSource::Channel(ChannelSource { rx: received });
        let (_stop, mut stop_rx) = tokio::sync::watch::channel(false);
        let hook_fired = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let hook_flag = Arc::clone(&hook_fired);
        let run = tokio::spawn(async move {
            construction_loop(&mut source, &mut stop_rx, move || {
                hook_flag.store(true, std::sync::atomic::Ordering::SeqCst);
            })
            .await
        });

        let _sent = interrupts.send("SIGINT");
        let interrupted = tokio::time::timeout(Duration::from_secs(5), run)
            .await
            .expect("the loop must end within the test timeout")
            .unwrap();
        assert!(
            interrupted,
            "an interrupt must be reported so the caller exits with the interrupt status"
        );
        assert!(
            hook_fired.load(std::sync::atomic::Ordering::SeqCst),
            "the hook must run before the caller exits"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn a_signal_during_startup_is_captured_by_the_installed_bridge() {
        let _signal_lock = SIGNAL_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        assert_listeners_install();
        let cancel = Arc::new(CancelSignal::new());
        let hook_cancel = Arc::clone(&cancel);
        let hook_fired = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let hook_flag = Arc::clone(&hook_fired);
        let bridge = install_cancel_handler(
            Arc::clone(&cancel),
            Arc::new(AtomicBool::new(false)),
            move || {
                hook_cancel.cancel();
                hook_flag.store(true, std::sync::atomic::Ordering::SeqCst);
            },
        );

        unsafe { libc::kill(libc::getpid(), libc::SIGINT) };
        let cancelled = tokio::time::timeout(Duration::from_secs(5), cancel.notified()).await;
        assert!(
            cancelled.is_ok(),
            "a signal arriving immediately after installation must be captured"
        );
        bridge.stop().await;
        assert!(
            !hook_fired.load(std::sync::atomic::Ordering::SeqCst),
            "a single interrupt cooperatively cancels and must not force"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn a_live_bridge_cancels_the_signal_the_cell_holds_now() {
        // The rebuild seam's bridge half: the TUI session's signal sits
        // in a shared cell a runner rebuild swaps, and the interrupt
        // must cancel the signal the cell holds at that moment — a
        // bridge bound to the startup signal would keep tripping a
        // dead handle after the first /model switch.
        let _signal_lock = SIGNAL_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        assert_listeners_install();
        let cell: Arc<std::sync::Mutex<Arc<CancelSignal>>> =
            Arc::new(std::sync::Mutex::new(Arc::new(CancelSignal::new())));
        let startup = Arc::new(CancelSignal::new());
        *cell
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Arc::clone(&startup);
        let bridge = install_live_cancel_handler(Arc::clone(&cell), || {});
        // The rebuild: the cell now holds the rebuilt runner's signal.
        let rebuilt = Arc::new(CancelSignal::new());
        *cell
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Arc::clone(&rebuilt);

        unsafe { libc::kill(libc::getpid(), libc::SIGINT) };
        let cancelled = tokio::time::timeout(Duration::from_secs(5), rebuilt.notified()).await;
        assert!(
            cancelled.is_ok(),
            "the interrupt cancels the swapped signal the cell holds now"
        );
        bridge.stop().await;
        assert!(
            !startup.is_cancelled(),
            "the startup signal the cell no longer names stays untouched"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn a_stray_interrupt_after_the_bridge_stops_cannot_default_kill() {
        let _signal_lock = SIGNAL_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        assert_listeners_install();
        let bridge = install_cancel_handler(
            Arc::new(CancelSignal::new()),
            Arc::new(AtomicBool::new(false)),
            || {},
        );
        bridge.stop().await;
        // The registration outlives the bridge: the platform handler is
        // never uninstalled once installed, so a signal arriving after
        // the listeners are gone is captured and discarded rather than
        // reverting to the default disposition. This test's survival —
        // and the harness's — is the assertion.
        unsafe { libc::kill(libc::getpid(), libc::SIGINT) };
        tokio::time::sleep(Duration::from_millis(100)).await;
    }

    #[cfg(unix)]
    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn consecutive_signals_are_all_delivered_by_the_persistent_listener() {
        let _signal_lock = SIGNAL_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        assert_listeners_install();
        let mut listeners = InterruptListeners::install();

        unsafe { libc::kill(libc::getpid(), libc::SIGINT) };
        let first = tokio::time::timeout(Duration::from_secs(5), listeners.wait()).await;
        assert!(first.is_ok(), "the first signal must arrive");

        // A repeat delivered immediately after the first wait returns: with
        // per-wait listeners this was the lost-signal window.
        unsafe { libc::kill(libc::getpid(), libc::SIGINT) };
        let second = tokio::time::timeout(Duration::from_secs(5), listeners.wait()).await;
        assert!(
            second.is_ok(),
            "a signal arriving right after a wait returns must not be lost"
        );
    }

    /// Drive the bridge through its first interrupt, and wait for its notice to be said.
    ///
    /// The first leg of the forced path, run before a pin holds the stream:
    /// the bridge is driven to its cancel and its word is waited for where
    /// the pin redirected stderr, so what follows measures the repeat and
    /// the hook alone.
    #[cfg(unix)]
    async fn interrupted_bridge(said: &std::path::Path) -> BridgeHarness {
        let harness = spawn_bridge_loop();
        let _sent = harness.interrupts.send("SIGINT");
        until_cancelled(&harness.cancel).await;
        let word = std::path::Path::new(said);
        tokio::time::timeout(Duration::from_secs(5), async {
            while !std::fs::read_to_string(word)
                .unwrap_or_default()
                .contains("repeat the interrupt")
            {
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
        })
        .await
        .expect("the first interrupt's notice is said");
        harness
    }

    /// Drive the bridge to its forced outcome, and answer the outcome with how long the repeat took.
    #[cfg(unix)]
    async fn forced_outcome(harness: BridgeHarness) -> (BridgeOutcome, Duration) {
        let started = Instant::now();
        let _sent = harness.interrupts.send("SIGINT");
        let outcome = tokio::time::timeout(Duration::from_secs(5), harness.bridge)
            .await
            .expect("the bridge must decide within the test timeout")
            .unwrap();
        (outcome, started.elapsed())
    }

    #[cfg(unix)]
    #[test]
    fn the_bridge_s_last_word_is_said_past_a_writer_holding_the_stderr_lock() {
        in_a_child_process(
            concat!(
                module_path!(),
                "::the_bridge_s_last_word_is_said_past_a_writer_holding_the_stderr_lock"
            ),
            the_bridge_s_last_word_body,
        );
    }

    /// Another thread holds the stderr lock until the bridge has answered.
    ///
    /// The first interrupt is behind us when the holder takes the lock —
    /// the exit's words worker, blocked on a full pipe — and it lets go
    /// only when told, after the outcome and the word are read; a check
    /// that never gets there releases it at its own bound, so a regression
    /// fails the pin rather than parking the holder for good. Stderr is a
    /// file with all the room in the world. The repeat is sent: the hook
    /// runs, the last word goes to a worker that writes to the descriptor
    /// itself and is waited for only its bound, and the outcome is Forced
    /// in well under the lock's hold. The word is in the file: delivered
    /// past the lock, a best effort the stream allows. Before, the last
    /// word took the lock itself, and the forced exit waited out every
    /// writer blocked ahead of it.
    #[cfg(unix)]
    fn the_bridge_s_last_word_body() {
        crate::telemetry::test_support::current_thread_runtime().block_on(async {
            let dir = tempfile::tempdir().expect("a tempdir");
            let said = dir.path().join("stderr");
            let stderr = crate::telemetry::test_support::stderr_to(&said);
            let harness = interrupted_bridge(&said).await;
            let (release, released) = std::sync::mpsc::channel::<()>();
            let (told, is_locked) = std::sync::mpsc::channel::<()>();
            let holder = std::thread::spawn(move || {
                let held = std::io::stderr().lock();
                let _sent = told.send(());
                let _released = released.recv_timeout(Duration::from_secs(10));
                drop(held);
            });
            is_locked
                .recv_timeout(Duration::from_secs(5))
                .expect("the stderr lock is held by another thread");
            let (outcome, took) = forced_outcome(harness).await;
            drop(stderr);
            let text = std::fs::read_to_string(&said).expect("the terminal line's file");
            let _sent = release.send(());
            holder.join().expect("the holder ends");
            assert_eq!(outcome, BridgeOutcome::Forced, "{outcome:?}");
            assert!(
                took < Duration::from_millis(200),
                "the last word cost the exit its bound and no more, never the lock's hold: {took:?}"
            );
            assert!(
                text.contains("forcing exit (130)"),
                "and the word was delivered, past the lock: {text:?}"
            );
        });
    }

    #[cfg(unix)]
    #[test]
    fn the_bridge_reaches_its_forced_outcome_on_a_stderr_nobody_drains() {
        in_a_child_process(
            concat!(
                module_path!(),
                "::the_bridge_reaches_its_forced_outcome_on_a_stderr_nobody_drains"
            ),
            the_bridge_on_a_blocked_stream_body,
        );
    }

    /// Stderr is a pipe nobody reads and nothing more fits into, from
    /// before the first interrupt: both of the bridge's words are lost to
    /// it, each worker left on its blocked write, and neither holds the
    /// bridge — the cancel, the repeat, the hook and the outcome all come
    /// within their bounds, and the exit the operator forced is reached.
    /// Before, the first word blocked the loop itself, and the repeat that
    /// forces the exit could never be read.
    #[cfg(unix)]
    fn the_bridge_on_a_blocked_stream_body() {
        crate::telemetry::test_support::current_thread_runtime().block_on(async {
            let blocked = crate::telemetry::test_support::stderr_blocked();
            let harness = spawn_bridge_loop();
            let started = Instant::now();
            let _sent = harness.interrupts.send("SIGINT");
            until_cancelled(&harness.cancel).await;
            let _sent = harness.interrupts.send("SIGINT");
            let outcome = tokio::time::timeout(Duration::from_secs(5), harness.bridge)
                .await
                .expect("the bridge must decide within the test timeout")
                .unwrap();
            let took = started.elapsed();
            drop(blocked);
            assert_eq!(outcome, BridgeOutcome::Forced, "{outcome:?}");
            assert!(
                took < Duration::from_secs(1),
                "two lost words cost the bridge two bounds and no more: {took:?}"
            );
        });
    }

    #[cfg(unix)]
    #[test]
    fn the_bridge_s_own_event_never_waits_on_the_inline_stream() {
        in_a_child_process(
            concat!(
                module_path!(),
                "::the_bridge_s_own_event_never_waits_on_the_inline_stream"
            ),
            the_bridge_s_own_event_body,
        );
    }

    /// The process's log is written to stderr inline, as a headless run's
    /// is, and the directive lets the signal events through. Twice over.
    /// With a capture as the inline layer's destination, the bridge's
    /// event is handed to the one thread that says it through the bridge
    /// thread's own dispatcher: both `process.signal` records are made, the
    /// structured event kept whole. With a pipe nobody reads as that
    /// destination, the bridge gives each event its bound to be said, the
    /// worker left on the blocked write, and reaches its forced outcome
    /// within its bounds — the stream holds the event, not the bridge.
    /// Before, the event was the bridge's own synchronous write, and a
    /// full pipe held the loop before the cancel or the hook.
    #[cfg(unix)]
    fn the_bridge_s_own_event_body() {
        use tracing_subscriber::Layer as _;
        use tracing_subscriber::layer::SubscriberExt as _;
        note_log_written_inline();
        let runtime = crate::telemetry::test_support::current_thread_runtime();
        runtime.block_on(async {
            let (recorder, guard) = crate::telemetry::event_capture::capture();
            let harness = spawn_bridge_loop();
            let _sent = harness.interrupts.send("SIGINT");
            until_cancelled(&harness.cancel).await;
            let _sent = harness.interrupts.send("SIGINT");
            let outcome = tokio::time::timeout(Duration::from_secs(5), harness.bridge)
                .await
                .expect("the bridge must decide within the test timeout")
                .unwrap();
            assert_eq!(outcome, BridgeOutcome::Forced, "{outcome:?}");
            tokio::time::timeout(Duration::from_secs(5), async {
                while recorder.of_kind("process.signal").len() < 2 {
                    tokio::time::sleep(Duration::from_millis(2)).await;
                }
            })
            .await
            .expect("both signal events are made, from the thread that says them");
            drop(guard);
        });
        let inline = tracing_subscriber::registry().with(
            tracing_subscriber::fmt::layer()
                .with_writer(std::io::stderr)
                .with_filter(tracing_subscriber::filter::LevelFilter::INFO),
        );
        let _inline_on_this_thread = tracing::subscriber::set_default(inline);
        runtime.block_on(async {
            let blocked = crate::telemetry::test_support::stderr_blocked();
            let harness = spawn_bridge_loop();
            let started = Instant::now();
            let _sent = harness.interrupts.send("SIGINT");
            until_cancelled(&harness.cancel).await;
            let _sent = harness.interrupts.send("SIGINT");
            let outcome = tokio::time::timeout(Duration::from_secs(5), harness.bridge)
                .await
                .expect("the bridge must decide within the test timeout")
                .unwrap();
            let took = started.elapsed();
            drop(blocked);
            assert_eq!(outcome, BridgeOutcome::Forced, "{outcome:?}");
            assert!(
                took < Duration::from_secs(1),
                "the event cost the bridge nothing it waited for: {took:?}"
            );
        });
    }

    #[cfg(unix)]
    #[test]
    fn a_refused_last_word_is_dropped_without_a_word_about_it() {
        in_a_child_process(
            concat!(
                module_path!(),
                "::a_refused_last_word_is_dropped_without_a_word_about_it"
            ),
            the_refused_last_word_body,
        );
    }

    /// The log is written inline, as a headless run's is, and its destination
    /// is a stream that would hold any line for as long as it likes. The
    /// worker that would say the last word is refused. The word is dropped
    /// and nothing is written about it — not a diagnostic, which would be
    /// a line on the same stream from the caller's own thread, where no
    /// bound holds it: the destination is never entered, and the call
    /// returns at once. Before, the refusal was logged inline.
    #[cfg(unix)]
    fn the_refused_last_word_body() {
        use tracing_subscriber::Layer as _;
        use tracing_subscriber::layer::SubscriberExt as _;
        struct Blocking {
            entered: Arc<std::sync::atomic::AtomicBool>,
            release: std::sync::Condvar,
            open: std::sync::Mutex<bool>,
        }
        impl std::io::Write for Blocking {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                self.entered.store(true, Ordering::SeqCst);
                let open = self
                    .open
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if !*open {
                    drop(
                        self.release
                            .wait_timeout_while(open, Duration::from_secs(10), |open| !*open)
                            .unwrap_or_else(std::sync::PoisonError::into_inner),
                    );
                }
                Ok(buf.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let entered = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let making = {
            let entered = Arc::clone(&entered);
            move || Blocking {
                entered: Arc::clone(&entered),
                release: std::sync::Condvar::new(),
                open: std::sync::Mutex::new(false),
            }
        };
        let inline = tracing_subscriber::registry().with(
            tracing_subscriber::fmt::layer()
                .with_writer(making)
                .with_filter(tracing_subscriber::filter::LevelFilter::DEBUG),
        );
        let _inline_on_this_thread = tracing::subscriber::set_default(inline);
        refuse_next_last_word_worker();
        let started = Instant::now();
        report_within("a word no worker will carry", Duration::from_millis(10));
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "the refusal is answered at once: {:?}",
            started.elapsed()
        );
        assert!(
            !entered.load(Ordering::SeqCst),
            "and nothing was written to the stream about it"
        );
    }

    /// An inline log's destination that holds every line it is given until released.
    ///
    /// Each line marks the thread's arrival, waits on the one release, and is
    /// then kept in order: a pin sees what reached the stream and when, and
    /// lets the thread go when it chooses.
    #[cfg(unix)]
    #[derive(Clone)]
    struct Holding {
        lines: Arc<std::sync::Mutex<Vec<String>>>,
        entered: Arc<std::sync::atomic::AtomicBool>,
        release: Arc<(std::sync::Mutex<bool>, std::sync::Condvar)>,
    }

    #[cfg(unix)]
    impl Holding {
        fn new() -> Self {
            Self {
                lines: Arc::new(std::sync::Mutex::new(Vec::new())),
                entered: Arc::new(std::sync::atomic::AtomicBool::new(false)),
                release: Arc::new((std::sync::Mutex::new(false), std::sync::Condvar::new())),
            }
        }

        fn entered(&self) -> bool {
            self.entered.load(Ordering::SeqCst)
        }

        fn wait_entered(&self) {
            let deadline = Instant::now() + Duration::from_secs(5);
            while !self.entered() && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(2));
            }
            assert!(
                self.entered(),
                "the line reached the stream, which holds the thread"
            );
        }

        fn lines(&self) -> Vec<String> {
            self.lines
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone()
        }

        fn release(&self) {
            let (lock, woken) = &*self.release;
            *lock
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = true;
            woken.notify_all();
        }

        fn lines_once(&self, count: usize) -> Vec<String> {
            let deadline = Instant::now() + Duration::from_secs(5);
            while self.lines().len() < count && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(5));
            }
            self.lines()
        }
    }

    #[cfg(unix)]
    struct HeldLine(Holding);

    #[cfg(unix)]
    impl std::io::Write for HeldLine {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.entered.store(true, Ordering::SeqCst);
            let (lock, woken) = &*self.0.release;
            let mut open = lock
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            while !*open {
                open = woken
                    .wait_timeout_while(open, Duration::from_secs(10), |open| !*open)
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .0;
            }
            self.0
                .lines
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(String::from_utf8_lossy(buf).into_owned());
            Ok(buf.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[cfg(unix)]
    impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for Holding {
        type Writer = HeldLine;

        fn make_writer(&'a self) -> Self::Writer {
            HeldLine(self.clone())
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_signal_event_past_the_queue_s_bound_is_dropped() {
        in_a_child_process(
            concat!(
                module_path!(),
                "::a_signal_event_past_the_queue_s_bound_is_dropped"
            ),
            the_signal_event_queue_body,
        );
    }

    /// The log is written inline, and its destination holds the first line
    /// it is given: the thread that says the signal events is kept on it.
    /// Two more events than the queue's bound arrive. The first is in the
    /// thread's hand, the next as many as the bound takes wait behind it,
    /// each given its bound to be said, and the last is dropped at once —
    /// no word is waited for an event the queue would not take. Released,
    /// the thread says the bound and one, in order, and the dropped one is
    /// nowhere. Before, every event queued behind a thread that might never
    /// come back.
    #[cfg(unix)]
    fn the_signal_event_queue_body() {
        const PRESS: [&str; 10] = [
            "press-0", "press-1", "press-2", "press-3", "press-4", "press-5", "press-6", "press-7",
            "press-8", "press-9",
        ];
        use tracing_subscriber::Layer as _;
        use tracing_subscriber::layer::SubscriberExt as _;
        note_log_written_inline();
        let holding = Holding::new();
        let inline = tracing_subscriber::registry().with(
            tracing_subscriber::fmt::layer()
                .with_writer(holding.clone())
                .with_ansi(false)
                .with_filter(tracing_subscriber::filter::LevelFilter::INFO),
        );
        let inline_on_this_thread = tracing::subscriber::set_default(inline);
        let admitted = SIGNAL_EVENTS_BOUND.saturating_add(1);
        let refused_before = signal_events_refused();
        signal_arrived("SIGINT", PRESS[0], false);
        holding.wait_entered();
        for phase in PRESS.iter().take(PRESS.len().saturating_add(1)).skip(1) {
            signal_arrived("SIGINT", phase, false);
        }
        assert_eq!(
            signal_events_refused().saturating_sub(refused_before),
            1,
            "admission refused one submission: the queue's bound and one past it"
        );
        drop(inline_on_this_thread);
        holding.release();
        let lines = holding.lines_once(admitted);
        assert_eq!(
            lines.len(),
            admitted,
            "the thread's one and the bound's worth: {lines:?}"
        );
        for (at, phase) in PRESS.iter().enumerate().take(admitted) {
            assert!(
                lines
                    .get(at)
                    .is_some_and(|line| line.contains(&format!("phase=\"{phase}\""))),
                "the submissions in their order, {phase} at {at}: {lines:?}"
            );
        }
        assert!(
            lines.iter().all(|line| !line.contains("press-9")),
            "and the refused one nowhere: {lines:?}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_signal_event_is_given_its_bound_to_be_said_before_the_bridge_acts() {
        in_a_child_process(
            concat!(
                module_path!(),
                "::a_signal_event_is_given_its_bound_to_be_said_before_the_bridge_acts"
            ),
            the_signal_event_s_bound_body,
        );
    }

    /// The log is written inline, and its destination holds the first line
    /// it is given for as long as the pin likes: the thread that says the
    /// signal events is kept on it. A second event arrives while the first
    /// is still held. The bridge gives it its bound to be said — fifty
    /// milliseconds, no more — and goes on, though neither has been said
    /// yet; the stream holds the events, not the bridge. Released, the
    /// thread says both, in order, and the one said second is the forcing
    /// one. Before this bound, the bridge's own write was what the stream
    /// held.
    #[cfg(unix)]
    fn the_signal_event_s_bound_body() {
        use tracing_subscriber::Layer as _;
        use tracing_subscriber::layer::SubscriberExt as _;
        note_log_written_inline();
        let holding = Holding::new();
        let inline = tracing_subscriber::registry().with(
            tracing_subscriber::fmt::layer()
                .with_writer(holding.clone())
                .with_ansi(false)
                .with_filter(tracing_subscriber::filter::LevelFilter::INFO),
        );
        let held_on_this_thread = tracing::subscriber::set_default(inline);
        signal_arrived("SIGINT", "run", false);
        holding.wait_entered();
        let started = Instant::now();
        signal_arrived("SIGINT", "run", true);
        let waited = started.elapsed();
        assert!(
            waited >= Duration::from_millis(40) && waited < Duration::from_secs(2),
            "the second event was given its bound to be said, and no more: {waited:?}"
        );
        assert!(
            holding.lines().is_empty(),
            "and neither had been said while the stream held them"
        );
        drop(held_on_this_thread);
        holding.release();
        let lines = holding.lines_once(2);
        assert_eq!(lines.len(), 2, "released, both are said: {lines:?}");
        assert!(
            lines[0].contains("forced=false") && lines[1].contains("forced=true"),
            "in the order they arrived: {lines:?}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn the_last_words_are_said_by_a_fixed_pool_and_dropped_when_it_stands_full() {
        in_a_child_process(
            concat!(
                module_path!(),
                "::the_last_words_are_said_by_a_fixed_pool_and_dropped_when_it_stands_full"
            ),
            the_last_word_pool_body,
        );
    }

    /// Stderr is a pipe nobody reads, so every last word's worker stays on
    /// its write. Ten words are handed over: the first four each take a
    /// worker and are waited for their bound; the other six find the pool
    /// standing and are dropped at once, each call returning without a
    /// thread of its own. Before, every word was another thread the live
    /// process kept, one for each interrupt on a full stream.
    #[cfg(unix)]
    fn the_last_word_pool_body() {
        let blocked = crate::telemetry::test_support::stderr_blocked();
        let started = Instant::now();
        for _ in 0..10 {
            report_within("a word the stream will not take", Duration::from_millis(10));
        }
        let took = started.elapsed();
        assert_eq!(
            last_word_workers_busy(),
            4,
            "the pool is standing full at its four, and no more"
        );
        assert_eq!(
            last_word_words_dropped(),
            6,
            "the six words past the pool were dropped"
        );
        assert!(
            took >= Duration::from_millis(40) && took < Duration::from_secs(1),
            "four waits of the bound, and the six drops cost nothing: {took:?}"
        );
        drop(blocked);
        let deadline = Instant::now() + Duration::from_secs(5);
        while last_word_workers_busy() > 0 && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(
            last_word_workers_busy(),
            0,
            "the pipe gone, the workers' writes fail and they leave"
        );
    }

    /// The signal events the capture holds once `count` of them are made, waiting no longer than the test's patience.
    ///
    /// Read in every case alike: another test may have noted an inline log
    /// for the process, and the bridge then says its events from its own
    /// thread, through this thread's dispatcher, a moment after the outcome
    /// — a capture read at once could be one event short of the truth.
    async fn signal_events(
        recorder: &Arc<dch_test_support::event_capture::Recorder>,
        count: usize,
    ) -> Vec<dch_test_support::event_capture::Captured> {
        tokio::time::timeout(Duration::from_secs(5), async {
            while recorder.of_kind("process.signal").len() < count {
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
        })
        .await
        .expect("the signal events are made");
        recorder.of_kind("process.signal")
    }

    #[tokio::test]
    async fn each_signal_is_recorded_with_its_name_and_phase() {
        // Every interrupt the bridge classifies is one `process.signal`
        // naming the signal, the phase it arrived in, and whether it is the
        // forcing one: the first press cancels in the run, the repeat forces
        // in the run, under a finalization both the cancel and the deferred
        // force are recorded in the finalization, and the construction
        // loop's one interrupt forces during construction.
        let (recorder, _guard) = crate::telemetry::event_capture::capture();
        let harness = spawn_bridge_loop();
        let _sent = harness.interrupts.send("SIGINT");
        let _sent = harness.interrupts.send("SIGINT");
        until_cancelled(&harness.cancel).await;
        let outcome = tokio::time::timeout(Duration::from_secs(5), harness.bridge)
            .await
            .expect("the bridge must decide within the test timeout")
            .unwrap();
        assert_eq!(outcome, BridgeOutcome::Forced, "{outcome:?}");
        let events = signal_events(&recorder, 2).await;
        assert_eq!(events.len(), 2, "one per press: {events:?}");
        assert_eq!(events[0].target(), "dch::signal", "{events:?}");
        assert_eq!(events[0].field("signal"), Some("SIGINT"), "{events:?}");
        assert_eq!(events[0].field("phase"), Some("run"), "{events:?}");
        assert_eq!(events[0].field("forced"), Some("false"), "{events:?}");
        assert_eq!(events[1].field("phase"), Some("run"), "{events:?}");
        assert_eq!(events[1].field("forced"), Some("true"), "{events:?}");

        let (recorder, _guard) = crate::telemetry::event_capture::capture();
        let harness = spawn_bridge_loop();
        harness.finalizing.store(true, Ordering::SeqCst);
        let _sent = harness.interrupts.send("SIGTERM");
        until_cancelled(&harness.cancel).await;
        let _sent = harness.interrupts.send("SIGTERM");
        let outcome = tokio::time::timeout(Duration::from_secs(5), harness.bridge)
            .await
            .expect("the bridge must decide within the test timeout")
            .unwrap();
        assert_eq!(outcome, BridgeOutcome::Deferred, "{outcome:?}");
        let events = signal_events(&recorder, 2).await;
        assert_eq!(
            events.len(),
            2,
            "the cancel, then the deferred force: {events:?}"
        );
        assert_eq!(events[0].field("signal"), Some("SIGTERM"), "{events:?}");
        assert_eq!(
            events[0].field("phase"),
            Some("finalize"),
            "the cooperative interrupt arrived under finalization too: {events:?}"
        );
        assert_eq!(events[0].field("forced"), Some("false"), "{events:?}");
        assert_eq!(events[1].field("phase"), Some("finalize"), "{events:?}");
        assert_eq!(events[1].field("forced"), Some("true"), "{events:?}");

        let (recorder, _guard) = crate::telemetry::event_capture::capture();
        let (interrupts, received) = tokio::sync::mpsc::unbounded_channel::<&'static str>();
        let (_stop, mut stop_rx) = tokio::sync::watch::channel(false);
        let mut source = InterruptSource::Channel(ChannelSource { rx: received });
        let forced =
            tokio::spawn(async move { construction_loop(&mut source, &mut stop_rx, || {}).await });
        let _sent = interrupts.send("SIGINT");
        assert!(forced.await.expect("the loop ends"), "construction forces");
        let events = signal_events(&recorder, 1).await;
        assert_eq!(events.len(), 1, "{events:?}");
        assert_eq!(events[0].field("phase"), Some("construction"), "{events:?}");
        assert_eq!(events[0].field("forced"), Some("true"), "{events:?}");
    }

    #[tokio::test]
    async fn a_stopped_bridge_answers_whether_a_force_was_recorded_once_its_task_has_finished() {
        // The host reads the deferred force after the bridge's task is
        // joined: a force the task records as it finishes — after `stop`
        // asked it to, while `stop` is waiting on it — is in the answer.
        // Before, the host read the flag before the join, and the task set
        // it after — a deferred forced exit returned the run's own code
        // instead of 130. The flag starts clear in both cases, so the
        // answer is the task's doing and not the fixture's.
        let bridge = |force_while_waiting: bool| {
            let pending_force = std::sync::Arc::new(AtomicBool::new(false));
            let recorded = std::sync::Arc::clone(&pending_force);
            let (stop, mut asked) = tokio::sync::watch::channel(false);
            let task = tokio::spawn(async move {
                while !*asked.borrow_and_update() {
                    if asked.changed().await.is_err() {
                        return;
                    }
                }
                if force_while_waiting {
                    recorded.store(true, Ordering::SeqCst);
                }
            });
            CancelBridge {
                stop,
                task,
                finalizing: std::sync::Arc::new(AtomicBool::new(true)),
                pending_force,
            }
        };
        assert!(
            !bridge(false).stop().await,
            "no repeat interrupt: the run's own exit"
        );
        assert!(
            bridge(true).stop().await,
            "a force recorded while stop waited: the run exits 130 after its writes"
        );
    }
}
