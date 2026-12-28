//! The flight recorder's place in the binary: the tracing subscriber with
//! its reload slot, the conversion of `[telemetry]` into the recorder's
//! options, and the one call that starts the recorder once the
//! configuration is known.
//!
//! The subscriber is installed before the runtime exists and the
//! configuration is read inside it, so the two halves meet through the
//! slot: `install` fills it with the log layer alone, and `configure`
//! replaces that with the log layer as `json_logs` asks for it and the
//! relay over the recorder — or with nothing, for a run that asked for
//! nothing. `attach` joins the observer and the tool capture to every
//! runner the two modes build.

mod attach;
mod configure;
#[cfg(test)]
pub(crate) use dch_test_support::event_capture;
mod export;
mod install;
#[cfg(feature = "telemetry-otel-logs")]
mod otel_logs;
mod session;
pub(crate) mod show;
mod shutdown;

pub(crate) use attach::{attach, wire_tap};
#[cfg(test)]
pub(crate) use configure::configured_handle;
pub(crate) use configure::{Instance, configure, refresh_redaction};
#[cfg(test)]
pub(crate) use export::fixtures;
pub(crate) use export::flush_exporters;
#[cfg(test)]
pub(crate) use install::LogGate;
pub(crate) use install::TracingInstall;
pub(crate) use install::install as install_tracing;
pub(crate) use session::Mode;
pub(crate) use shutdown::forced;

use std::sync::atomic::AtomicBool;

/// How a variable of the environment is read.
///
/// The process environment in a run; a pin's own table, so no test writes
/// the environment its siblings read on other threads. The sinks' headers
/// and keys and the exporters' proxy and header variables all come through
/// it.
pub(crate) type EnvLookup<'a> = &'a dyn Fn(&str) -> Result<String, std::env::VarError>;
use std::sync::{Arc, Mutex, PoisonError};

use dch_telemetry::{Closing, SinkReporter};

/// An install attached to no registry, for the in-process test entries.
///
/// The headless tests run the real pipeline in one process, where the
/// global subscriber is already taken and no environment may be touched;
/// a detached handle lets `configure` run its course without a layer
/// ever reaching a printer.
#[cfg(test)]
pub(crate) fn detached_install() -> TracingInstall {
    TracingInstall::detached(false, None)
}

/// A recorder handle that closes the session and shuts the recorder down
/// when it drops.
///
/// Dropping the last handle alone only closes the recorder's queue: the
/// thread drains and flushes on its own schedule, and a process that
/// exits first takes the last records with it. The guard makes the
/// drain part of the drop — at most two seconds, after which the
/// recorder is left to finish on its own — so every path out of the
/// scope that kept it lands what was recorded, and the recorder writes
/// `session.close` as its last record: every non-forced exit passes
/// through a guard drop, the TUI's and headless's normal returns, the
/// `?` that returns a construction failure once the guard exists, and a
/// panic's unwinding alike. The exits that drop nothing close through
/// [`forced`] instead: the second interrupt, which ends the process from
/// the signal bridge. Two windows still have a recorder and no handler to
/// close it — headless from `configure` until the live bridge stands,
/// while the construction handler is armed, and the TUI from `configure`
/// until `arm_interrupt_bridge`; an interrupt in either ends the process
/// with the opening records under `pending/` and no close.
pub(crate) struct Recorder {
    /// The handle the guard shuts down on drop; the mode's own clones of
    /// it record through the same recorder.
    pub(crate) handle: dch_telemetry::TelemetryHandle,

    /// The headless run's force-versus-finalize decision, when it has one.
    ///
    /// Committed by the force hook under the outcome's lock, before its
    /// marker: once the force won, the close is forced whatever order the
    /// hook's own close and this drop run in. The TUI sets no force hook
    /// and keeps `None`.
    forced: Option<Arc<AtomicBool>>,
}

impl Recorder {
    /// A guard over `handle`, closed normally on drop.
    ///
    /// The constructor the TUI uses: no force-versus-finalize decision is
    /// kept, so the drop always asks for the normal close.
    pub(crate) fn new(handle: dch_telemetry::TelemetryHandle) -> Self {
        Self {
            handle,
            forced: None,
        }
    }

    /// Close as forced on drop once `decision` reads set.
    ///
    /// The headless run's constructor: the hook's decision is read at the
    /// drop, so the close is forced whenever the force won, whatever order
    /// the hook's own close and this drop run in. The TUI sets no hook and
    /// keeps `None`.
    pub(crate) fn decided_by(mut self, decision: Arc<AtomicBool>) -> Self {
        self.forced = Some(decision);
        self
    }
}

impl Drop for Recorder {
    fn drop(&mut self) {
        let closing = if self
            .forced
            .as_ref()
            .is_some_and(|forced| forced.load(std::sync::atomic::Ordering::SeqCst))
        {
            Closing::Forced
        } else {
            Closing::Normal
        };
        let report = self
            .handle
            .shutdown_closing(std::time::Duration::from_secs(2), closing);
        if self.handle.is_on() && !report.flushed {
            crate::signals::report(
                "dch: telemetry did not finish within its bound; records or the close may be unwritten",
            );
        }
    }
}

/// The terminal's line, for a run whose terminal is the operator's own.
///
/// Headless never picks a log file and writes stderr as it finds it, so
/// the recorder's word to the operator goes there as every other line does.
pub(crate) fn terminal_line() -> SinkReporter {
    Arc::new(crate::signals::report)
}

/// The display's notice, for the recorder's word to the operator in the TUI.
///
/// The recorder thread speaks mid-session — the first time a sink cannot
/// file its records under the session — when the display is drawing, and a
/// line written to the terminal then lands inside the drawing. The TUI hands
/// the recorder [`Self::reporter`] at `configure`, before its own channel
/// exists; every line said before [`Self::open`] is held and delivered then,
/// and the recorder thread never touches the terminal.
#[derive(Clone, Default)]
pub(crate) struct OperatorNotices(
    /// The one channel every clone shares.
    ///
    /// A single `Arc` behind the mutex, so the guard's clone and the
    /// reporter's see the same lane and the same held lines.
    Arc<Mutex<NoticeSlot>>,
);

/// The display's notice lane: one line in, posted to the screen.
///
/// The TUI's `post_session_notice` over its session channel, the one way
/// to the operator while the terminal is the drawing.
type Lane = Box<dyn Fn(&str) + Send + Sync>;

/// The channel's state: where a line goes once the display's lane exists,
/// where the held lines go if it never does, and the lines said before it
/// did, oldest first.
struct NoticeSlot {
    /// Where a line goes once the display's lane exists.
    ///
    /// `None` until [`OperatorNotices::open`] installs the lane; a line that
    /// arrives before then is held rather than said.
    post: Option<Lane>,

    /// Where the held lines go when the channel dies unopened.
    ///
    /// The terminal's line, which is safe exactly while no lane was opened:
    /// the display opens its lane before it draws, so a channel that dies
    /// without one died before there was a drawing to corrupt.
    fallback: Lane,

    /// The lines said before the lane existed, oldest first.
    ///
    /// Delivered in that order the moment the lane opens, so a word the
    /// recorder said early reaches the operator after all.
    held: Vec<String>,
}

impl Default for NoticeSlot {
    /// A channel that falls back to the terminal's line.
    ///
    /// Held lines wait for a lane to open; a channel that dies before one
    /// does says them through the terminal's own line, which is safe
    /// exactly then — the display opens its lane before it draws, so a
    /// channel that died without one left no drawing to corrupt.
    fn default() -> Self {
        Self {
            post: None,
            fallback: Box::new(crate::signals::report),
            held: Vec::new(),
        }
    }
}

impl Drop for NoticeSlot {
    /// Say the held lines the lane never came for.
    ///
    /// The setup between `configure` and the lane's opening has fallible
    /// steps; a line the recorder said in that window would otherwise die
    /// with the channel, and the operator would never hear of a sink that
    /// failed before the display existed.
    fn drop(&mut self) {
        if self.post.is_none() {
            for line in &self.held {
                (self.fallback)(line);
            }
        }
    }
}

impl OperatorNotices {
    /// The recorder's reporter over this channel.
    ///
    /// The `SinkReporter` a mode hands `configure` in place of the
    /// terminal's line: every word the recorder says arrives through
    /// [`Self::deliver`], posted when the lane stands and held until it does.
    pub(crate) fn reporter(&self) -> SinkReporter {
        let slot = Arc::clone(&self.0);
        Arc::new(move |message| {
            let mut slot = slot.lock().unwrap_or_else(PoisonError::into_inner);
            Self::deliver(&mut slot, message);
        })
    }

    /// Route the notices to `post`, the display's notice lane, and deliver
    /// every line held before it existed, oldest first.
    pub(crate) fn open(&self, post: impl Fn(&str) + Send + Sync + 'static) {
        let mut slot = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        slot.post = Some(Box::new(post));
        let held = std::mem::take(&mut slot.held);
        for message in &held {
            Self::deliver(&mut slot, message);
        }
    }

    /// One line to the display's lane when there is one, and held until
    /// there is.
    fn deliver(slot: &mut NoticeSlot, message: &str) {
        match &slot.post {
            Some(post) => post(message),
            None => slot.held.push(message.to_owned()),
        }
    }
}

/// What the tests of the telemetry modules share.
///
/// The capture a test reads `tracing` output through, and the two
/// fixtures that keep captures honest when the binary's tests run at once:
/// a lock over the tests that capture, and a global default for the
/// process that answers every callsite `sometimes`.
#[cfg(test)]
pub(crate) mod test_support {
    /// Held across a test that captures `tracing` output through a
    /// thread-local default subscriber.
    ///
    /// Creating a dispatcher rebuilds the process-wide callsite cache over
    /// every dispatcher still alive, and a subscriber with a level ceiling
    /// answers `never` to the callsites above it: two capture tests with
    /// different ceilings running at once would turn each other's events
    /// off. One at a time, each rebuild sees its own subscriber alone.
    pub(crate) static CAPTURE_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    /// The lock every redirect of the process's stderr takes, held for the redirect's whole life.
    ///
    /// Two seams redirect the one descriptor — into a file, into a blocked
    /// pipe — and the guard of each must stand against the other's: the
    /// lock is the module's, not the helper's, so two guards can never
    /// capture each other's redirect, nor restore one over the other out
    /// of order and leave stderr pointed at a test's file.
    #[cfg(unix)]
    static STDERR_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    /// Serializes the tests that write or read loopctl's process-wide
    /// prompt switch.
    ///
    /// Every `configure` sets the switch from its policy — a file sink
    /// alone, telemetry off, all of them — and an exporter's build sets it
    /// too; a test reading the switch between two builds would otherwise
    /// read another test's. Reentrant, since a test holds it across a
    /// configuration whose test wrapper takes it too.
    /// The prompt switch's lock for tests: the writers take it in turn,
    /// and a test that reads the switch between two of them holds it across
    /// both. Reentrant on the holding thread, since the writers take it
    /// under a pin that holds it across its reads. Taken at the switch's
    /// every write — the configuration's and the exporter's build's — and
    /// by the pins that read it between two.
    #[cfg(test)]
    pub(crate) fn lock_prompt_switch() -> prompt_switch::SwitchGuard {
        prompt_switch::SwitchLock::lock()
    }

    /// A layer that keeps every value recorded on a span, by field name.
    ///
    /// The content-path pins' reader: a span's recorded fields are the
    /// redacted, cut text as the collector would see it, so a test that
    /// records through a turn span and reads back what landed here reads
    /// the switches' work itself.
    #[cfg(test)]
    #[derive(Clone, Default)]
    pub(crate) struct Recorded(pub(crate) std::sync::Arc<std::sync::Mutex<Vec<(String, String)>>>);

    #[cfg(test)]
    impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for Recorded {
        fn on_record(
            &self,
            _id: &tracing::span::Id,
            values: &tracing::span::Record<'_>,
            _ctx: tracing_subscriber::layer::Context<'_, S>,
        ) {
            struct Keep<'a>(&'a Recorded);
            impl tracing::field::Visit for Keep<'_> {
                fn record_debug(
                    &mut self,
                    field: &tracing::field::Field,
                    value: &dyn std::fmt::Debug,
                ) {
                    self.0
                        .0
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .push((field.name().to_string(), format!("{value:?}")));
                }
            }
            values.record(&mut Keep(self));
        }
    }

    /// Record `text` as a turn's input on a fresh turn span, and answer what the layer saw.
    ///
    /// The span content path end to end, short of a collector: the engine's
    /// own `turn_span` and `record_turn_input`, under a subscriber holding
    /// `recorded`, with the answer the last `input.value` that landed.
    #[cfg(test)]
    pub(crate) fn record_turn_input_through(recorded: &Recorded, text: &str) -> String {
        use tracing_subscriber::prelude::*;
        let subscriber = tracing_subscriber::registry().with(recorded.clone());
        tracing::subscriber::with_default(subscriber, || {
            let span = loopctl::tracing_spans::turn_span(
                &loopctl::observer::TurnStartContext {
                    turn: 0,
                    query: String::new(),
                },
                uuid::Uuid::nil(),
            );
            let _entered = span.enter();
            loopctl::tracing_spans::record_turn_input(text);
        });
        recorded
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .filter(|(name, _)| name == "input.value")
            .map(|(_, value)| value.clone())
            .next_back()
            .expect("the turn's input was recorded on the span")
    }

    // How many guards this thread holds: the lock is taken at the first and
    // released at the last.
    #[cfg(test)]
    thread_local! {
        static SWITCH_HELD: std::cell::RefCell<usize> = const { std::cell::RefCell::new(0) };
    }

    #[cfg(test)]
    mod prompt_switch {
        /// The lock itself.
        ///
        /// Taken by the first guard on a thread, released by its last.
        static HELD: std::sync::Mutex<()> = std::sync::Mutex::new(());

        /// A lock reentrant on its holding thread.
        ///
        /// Counted per thread: the first guard takes [`HELD`], the last
        /// releases it, and the guards between hold nothing.
        pub(crate) struct SwitchLock;

        impl SwitchLock {
            /// Take the switch's lock, or count one more holder on this
            /// thread if it is already taken here.
            pub(crate) fn lock() -> SwitchGuard {
                super::SWITCH_HELD.with_borrow_mut(|held| {
                    if *held == 0 {
                        let guard = HELD
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        HELD_SLOT.with_borrow_mut(|slot| *slot = Some(guard));
                    }
                    *held = held.saturating_add(1);
                });
                SwitchGuard
            }
        }

        /// A hold on the switch's lock.
        ///
        /// The lock is released when the last guard on the thread drops.
        #[derive(Debug)]
        pub(crate) struct SwitchGuard;

        impl Drop for SwitchGuard {
            fn drop(&mut self) {
                super::SWITCH_HELD.with_borrow_mut(|held| {
                    *held = held.saturating_sub(1);
                    if *held == 0 {
                        HELD_SLOT.with_borrow_mut(Option::take);
                    }
                });
            }
        }

        thread_local! {
            static HELD_SLOT: std::cell::RefCell<Option<std::sync::MutexGuard<'static, ()>>> =
                const { std::cell::RefCell::new(None) };
        }
    }

    /// The test process's global default: a subscriber that answers
    /// `sometimes` to every callsite and records nothing.
    ///
    /// A thread with no default of its own dispatches against the global
    /// one, and so does the rebuild of the process-wide callsite cache that
    /// a layer reload triggers on such a thread. The library's own global
    /// answers `never` to everything, which caches the callsites of a test
    /// capturing on another thread as off for the rest of the process; this
    /// one leaves every event to the default of the thread it fires on.
    #[derive(Debug, Default)]
    pub(crate) struct BenignGlobal;

    impl tracing::Subscriber for BenignGlobal {
        fn register_callsite(
            &self,
            _metadata: &'static tracing::Metadata<'static>,
        ) -> tracing::subscriber::Interest {
            tracing::subscriber::Interest::sometimes()
        }

        fn enabled(&self, _metadata: &tracing::Metadata<'_>) -> bool {
            false
        }

        fn new_span(&self, _attributes: &tracing::span::Attributes<'_>) -> tracing::span::Id {
            tracing::span::Id::from_u64(0xDEAD)
        }

        fn record(&self, _id: &tracing::span::Id, _values: &tracing::span::Record<'_>) {}

        fn record_follows_from(&self, _id: &tracing::span::Id, _follows: &tracing::span::Id) {}

        fn event(&self, _event: &tracing::Event<'_>) {}

        fn enter(&self, _id: &tracing::span::Id) {}

        fn exit(&self, _id: &tracing::span::Id) {}
    }

    /// Stderr redirected to a file of the pin's choosing, for as long as
    /// the guard stands.
    ///
    /// The terminal line is a bare write to the process's stderr, so a
    /// pin that reads what an exit said, or wants none of it in the suite's
    /// output, redirects the descriptor itself. The guard holds the one
    /// lock every redirect takes for its whole lifetime — create to
    /// restore — so two overlapping guards cannot capture each other's
    /// redirect and restore one over the real stderr.
    #[cfg(unix)]
    pub(crate) struct StderrTo {
        /// The lock every redirect holds.
        ///
        /// Never read, only held: the guard's drop releases it, which is
        /// what keeps two redirects from capturing each other. The
        /// underscore says so where the used-underscore lint would refuse
        /// the shorthand that binds the field under a prefixed name.
        _serializes: std::sync::MutexGuard<'static, ()>,

        /// The descriptor stderr had before the redirect.
        ///
        /// Restored by the guard's drop and closed with it; `-1` never reaches
        /// it, since the constructor panics on a failed duplicate before the
        /// guard exists.
        saved: i32,

        /// The read end of the pipe a blocked stderr writes into, for as long as the guard stands.
        ///
        /// `None` for a redirect into a file. Held open so the pipe never
        /// answers a writer with end-of-file, and closed by the guard's drop
        /// — after the restore — so a write still blocked on the full pipe
        /// fails then instead of waiting for a reader that will not come.
        held_read: Option<std::fs::File>,
    }

    #[cfg(unix)]
    impl Drop for StderrTo {
        fn drop(&mut self) {
            // SAFETY: dup2 on the process's own stderr descriptor is the
            // documented restore path; a failure leaves the file in place,
            // which costs test-output tidiness, never correctness.
            unsafe {
                if libc::dup2(self.saved, libc::STDERR_FILENO) == -1 {
                    std::fs::write("/dev/null", []).ok();
                }
                libc::close(self.saved);
            }
            // The read end goes after the restore.
            drop(self.held_read.take());
        }
    }

    /// Redirect the process's stderr into `path` until the guard drops.
    ///
    /// # Panics
    ///
    /// When the sink cannot open, or the descriptor cannot be duplicated or
    /// redirected; the guard is built before the second step, so a failed
    /// redirect unwinds through its drop, which restores the real stderr
    /// and closes what the first saved.
    #[cfg(unix)]
    pub(crate) fn stderr_to(path: &std::path::Path) -> StderrTo {
        use std::os::fd::AsRawFd as _;
        let serializes = STDERR_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let sink = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .open(path)
            .expect("the stderr sink opens");
        // SAFETY: dup on this process's own stderr descriptor; the saved
        // descriptor is valid from here to the guard's drop.
        let saved = unsafe { libc::dup(libc::STDERR_FILENO) };
        assert!(saved != -1, "stderr duplicates for the restore");
        let guard = StderrTo {
            _serializes: serializes,
            saved,
            held_read: None,
        };
        // SAFETY: dup2 on this process's own descriptors, both valid, under
        // the lock every other guard also takes; the save is behind the
        // guard, so a failed redirect restores the real stderr on unwind.
        let redirected = unsafe { libc::dup2(sink.as_raw_fd(), libc::STDERR_FILENO) };
        assert!(redirected != -1, "stderr redirects to the sink");
        guard
    }

    /// Redirect the process's stderr into a pipe nobody reads and nothing more fits into, until the guard drops.
    ///
    /// A stderr under backpressure, as a pipe whose reader stays silent is:
    /// the pipe is filled to its capacity before the redirect, so the next
    /// write to the descriptor blocks for as long as the guard stands. A
    /// pin that holds it asks how a word said to such a stream bounds the
    /// caller that waits for it. The guard's drop restores the real stderr
    /// and then closes the pipe's read end, so a write still blocked on the
    /// full pipe fails rather than waits.
    ///
    /// # Panics
    ///
    /// When the pipe cannot be made, filled, duplicated or redirected; the
    /// save is behind the guard, so a failed redirect restores the real
    /// stderr on unwind.
    #[cfg(unix)]
    pub(crate) fn stderr_blocked() -> StderrTo {
        use std::os::fd::AsRawFd as _;
        use std::os::fd::FromRawFd as _;
        let serializes = STDERR_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut fds = [0_i32; 2];
        // SAFETY: a fresh two-slot array is what `pipe` fills, on this
        // process's own descriptors.
        let made = unsafe { libc::pipe(fds.as_mut_ptr()) };
        assert!(made == 0, "a pipe for the blocked stderr");
        // Owned from here, before anything fallible: a failure below
        // unwinds through the files' drops, and neither end is leaked.
        // SAFETY: both ends `pipe` made above are owned by nothing else,
        // are open, and are closed by the files' own drops.
        let (read_end, write_end) = unsafe {
            (
                std::fs::File::from_raw_fd(fds[0]),
                std::fs::File::from_raw_fd(fds[1]),
            )
        };
        // SAFETY: `fcntl` on the pipe's own write end, made above and not
        // yet shared with anything; the flags read are the flags restored.
        let flags = unsafe { libc::fcntl(write_end.as_raw_fd(), libc::F_GETFL) };
        assert!(flags != -1, "the write end's flags read");
        let set = unsafe {
            libc::fcntl(
                write_end.as_raw_fd(),
                libc::F_SETFL,
                flags | libc::O_NONBLOCK,
            )
        };
        assert!(set == 0, "the write end made nonblocking to fill the pipe");
        let chunk = [0_u8; 4096];
        loop {
            // SAFETY: a write of the chunk's bytes to the pipe's own write
            // end, nonblocking: it answers `-1` once the pipe is full.
            let written = unsafe {
                libc::write(
                    write_end.as_raw_fd(),
                    chunk.as_ptr().cast::<libc::c_void>(),
                    chunk.len(),
                )
            };
            if written < 0 {
                break;
            }
        }
        // SAFETY: the flags read above, restored on the same descriptor.
        let restored = unsafe { libc::fcntl(write_end.as_raw_fd(), libc::F_SETFL, flags) };
        assert!(
            restored == 0,
            "the write end blocking again: the next write waits"
        );
        // SAFETY: dup on this process's own stderr descriptor; the saved
        // descriptor is valid from here to the guard's drop.
        let saved = unsafe { libc::dup(libc::STDERR_FILENO) };
        assert!(saved != -1, "stderr duplicates for the restore");
        let guard = StderrTo {
            _serializes: serializes,
            saved,
            held_read: Some(read_end),
        };
        // SAFETY: dup2 on this process's own descriptors, both valid, under
        // the lock every other guard also takes; the save is behind the
        // guard, so a failed redirect restores the real stderr on unwind.
        let redirected = unsafe { libc::dup2(write_end.as_raw_fd(), libc::STDERR_FILENO) };
        assert!(redirected != -1, "stderr redirects to the full pipe");
        // The write end's first number is not needed beside fd 2, which
        // holds the same open file from here; its drop closes that alone.
        drop(write_end);
        guard
    }

    /// How long a parent waits for a child running a check a stream may hold.
    ///
    /// A healthy child is back in a second or two — its own bounds are
    /// milliseconds — and the load a shared runner puts on a start is the
    /// rest; a child still running at thirty seconds is one a regression has
    /// left on the stream, and the parent ends it rather than the suite.
    #[cfg(unix)]
    const CHILD_BOUND: std::time::Duration = std::time::Duration::from_secs(30);

    /// The environment by which a child recognises the check it is to run.
    ///
    /// Set by the parent alone, on the child it starts, to that one check's
    /// name; any other process has it unset.
    #[cfg(unix)]
    const CHILD_MARK: &str = "DCH_TEST_CHILD";

    /// Run a check that a stream may hold in a child process, under the parent's deadline.
    ///
    /// A check that redirects stderr into a pipe nobody reads has one way
    /// to fail when a regression puts a synchronous write back on the path
    /// it guards: the write never returns, the test never reaches its
    /// assertions, and the suite hangs with it — a hang, not a failure. So
    /// the check has two shapes. In the parent it starts this test binary
    /// again on `named` alone, with [`CHILD_MARK`] set to `named`, waits
    /// for the child no longer than [`CHILD_BOUND`], fails on a child that
    /// did not succeed, and ends one still running — a regression fails the
    /// suite in bounded time. In the child, recognised by the mark, `body`
    /// runs as the test itself. The child's streams are its own, too: a
    /// worker it leaves blocked on its pipe cannot write into the next
    /// test's capture, whose exact output would read an extra line.
    ///
    /// `named` is the check's name as `module_path!` spells it, crate and
    /// all; the child is asked for the test by the name the harness lists
    /// it under, which leaves the crate out. And the parent takes the
    /// child's own word that one test ran: a filter that matches nothing
    /// exits cleanly, and a check nobody ran must not read as a pass.
    ///
    /// # Panics
    ///
    /// In the parent, when the child cannot be started or looked over, when
    /// it fails, when it ran anything but the one test, or when it outlives
    /// the bound.
    #[cfg(unix)]
    pub(crate) fn in_a_child_process(named: &'static str, body: fn()) {
        if std::env::var_os(CHILD_MARK).as_deref() == Some(std::ffi::OsStr::new(named)) {
            body();
            return;
        }
        let exe = std::env::current_exe().expect("the test binary's own path");
        let listed = named.split_once("::").map_or(named, |(_crate, rest)| rest);
        let out_file = tempfile::NamedTempFile::new().expect("a capture file");
        let err_file = tempfile::NamedTempFile::new().expect("a capture file");
        let mut child = std::process::Command::new(exe)
            .args(["--exact", listed, "--nocapture", "--test-threads=1"])
            .env(CHILD_MARK, named)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::from(
                out_file.as_file().try_clone().expect("cloned"),
            ))
            .stderr(std::process::Stdio::from(
                err_file.as_file().try_clone().expect("cloned"),
            ))
            .spawn()
            .expect("the child starts its check");
        let deadline = std::time::Instant::now() + CHILD_BOUND;
        let outcome = loop {
            match child.try_wait() {
                Ok(Some(status)) => break status,
                Ok(None) if std::time::Instant::now() < deadline => {
                    std::thread::sleep(std::time::Duration::from_millis(20));
                }
                Ok(None) => {
                    let _killed = child.kill();
                    let _reaped = child.wait();
                    panic!(
                        "the child did not finish within {CHILD_BOUND:?}: a write its stream \
                         held never returned — the synchronous path is back"
                    );
                }
                Err(error) => panic!("the child could not be looked over: {error}"),
            }
        };
        let mut said = std::fs::read_to_string(out_file.path()).unwrap_or_default();
        said.push_str(&std::fs::read_to_string(err_file.path()).unwrap_or_default());
        assert!(
            outcome.success() && said.contains("1 passed"),
            "the child's check did not pass, or did not run the one test: {outcome}; it said: {said}"
        );
    }

    /// A current-thread runtime, as `#[tokio::test]` builds one, for a check's body that awaits.
    ///
    /// The bridge's pins await a task they spawn; under a current-thread
    /// runtime it runs on the awaiting thread, where a thread-local capture
    /// or a redirected stderr is in force.
    #[cfg(unix)]
    pub(crate) fn current_thread_runtime() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("the current-thread runtime builds")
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
    pub(crate) fn permission_bits_enforced() -> bool {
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
    pub(crate) fn permission_bits_enforced_in(base: &std::path::Path) -> bool {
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
    pub(crate) fn permission_bits_enforced() -> bool {
        true
    }

    /// Installs [`BenignGlobal`] as the process's global default, once.
    ///
    /// A test that captures through a thread-local default calls this under
    /// [`CAPTURE_LOCK`], before it installs its own; a later call finds the
    /// global already set and leaves it.
    pub(crate) fn ensure_benign_global() {
        static ONCE: std::sync::Once = std::sync::Once::new();
        ONCE.call_once(|| {
            tracing::subscriber::set_global_default(BenignGlobal).ok();
        });
    }

    /// A shared string the fmt subscriber can write into, read after.
    ///
    /// The capture of one test: a fmt layer built over a clone writes its
    /// lines into the one string behind the `Arc`, and the test reads the
    /// string back once the code under test has returned. Each test builds
    /// its own, so no test reads another's lines.
    #[derive(Clone, Default)]
    pub(crate) struct Buffer(
        /// The lines written so far, behind the lock that every write and
        /// every read takes in turn.
        std::sync::Arc<std::sync::Mutex<String>>,
    );

    impl Buffer {
        /// What was written, for the assertions.
        ///
        /// A clone of the whole string, taken under the lock, so the test
        /// reads what the layer wrote and never half a line.
        pub(crate) fn text(&self) -> String {
            self.0.lock().expect("the buffer").clone()
        }
    }

    impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for Buffer {
        type Writer = BufferWriter<'a>;

        fn make_writer(&'a self) -> Self::Writer {
            BufferWriter(self.0.lock().expect("the buffer"))
        }
    }

    /// One write into the shared buffer, under the lock for its length.
    ///
    /// The `MakeWriter`'s writer: a `MutexGuard` over the string that
    /// implements `Write` by appending, so whatever the fmt layer writes
    /// for one event lands whole and in order.
    pub(crate) struct BufferWriter<'a>(
        /// The lock over the shared string, held until the writer drops.
        ///
        /// Held for the writer's whole life, which is one event's writes:
        /// nothing else writes or reads the string meanwhile.
        std::sync::MutexGuard<'a, String>,
    );

    impl std::io::Write for BufferWriter<'_> {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.push_str(&String::from_utf8_lossy(buf));
            Ok(buf.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::Recorder;
    use std::time::Duration;

    /// A sink whose finish outlasts any bound it is given.
    struct SlowFinish(Duration);

    impl dch_telemetry::sink::Sink for SlowFinish {
        fn name(&self) -> &'static str {
            "slow"
        }

        fn accepts(&self, _kind: dch_telemetry::Kind) -> bool {
            true
        }

        fn write_batch(
            &mut self,
            _records: &[dch_telemetry::Record],
        ) -> Result<(), dch_telemetry::sink::SinkError> {
            Ok(())
        }

        fn flush(&mut self) -> Result<(), dch_telemetry::sink::SinkError> {
            Ok(())
        }

        fn rekey(
            &mut self,
            _session: Option<uuid::Uuid>,
        ) -> Result<(), dch_telemetry::sink::SinkError> {
            Ok(())
        }

        fn finish(&mut self) -> Result<(), dch_telemetry::sink::SinkError> {
            Ok(())
        }

        fn finish_within(
            &mut self,
            _bound: Duration,
        ) -> Result<(), dch_telemetry::sink::SinkError> {
            std::thread::sleep(self.0);
            Ok(())
        }
    }

    #[cfg(unix)]
    #[test]
    fn the_permission_probe_leaves_nothing_in_the_base_it_is_given() {
        // Pointed at a base of the pin's own, the probe leaves nothing in
        // it — read off that one path, not a scan of the temporary
        // directory, where a sibling's probe may be in flight.
        let base = tempfile::tempdir().expect("a base of the pin's own");
        let first = crate::telemetry::test_support::permission_bits_enforced_in(base.path());
        assert_eq!(
            crate::telemetry::test_support::permission_bits_enforced_in(base.path()),
            first,
            "the same answer twice"
        );
        assert!(
            !base.path().join("locked").exists(),
            "the locked directory goes with the answer"
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_guard_dropped_over_a_recorder_that_missed_its_bound_says_so_on_the_terminal_line() {
        // A sink whose finish outlasts the guard's two seconds: the shutdown
        // times out with the close unwritten, and the drop says so on the
        // terminal line — the guard drops after the terminal is restored, on
        // every path — where a discarded report would have ended the exit in
        // silence with records unwritten. The wait is the guard's bound,
        // never the sink's.
        let dir = tempfile::tempdir().expect("a config dir");
        let said = dir.path().join("stderr");
        let options = dch_telemetry::TelemetryOptions {
            policy: dch_telemetry::ContentPolicy::with_default_capture(dch_telemetry::Detail::Full),
            flush_ms: 60_000,
            snapshot_secs: 0,
            ..dch_telemetry::TelemetryOptions::defaults()
        };
        let (handle, _join) = dch_telemetry::Recorder::spawn(
            options,
            vec![Box::new(SlowFinish(Duration::from_secs(6)))],
            None,
        );
        let stderr = crate::telemetry::test_support::stderr_to(&said);
        let started = std::time::Instant::now();
        drop(Recorder::new(handle));
        drop(stderr);
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "the guard's bound ends the wait, not the sink's: {:?}",
            started.elapsed()
        );
        let text = std::fs::read_to_string(&said).expect("the terminal line's file");
        assert!(
            text.contains("telemetry did not finish within its bound"),
            "said on the terminal line: {text}"
        );
    }

    #[test]
    fn dropping_the_guard_drains_what_was_queued_behind_a_long_flush() {
        // The guard's whole contract: a record no turn or run end would
        // flush, queued behind an interval no session would outlive, is
        // written when the guard drops, and the recorder is stopped — not
        // left for the process exit to kill with the record still in hand.
        let dir = tempfile::tempdir().expect("a config dir");
        let mut file = dch_telemetry::config::FileSinkOptions::new("guard".to_string());
        file.dir = Some(dir.path().join("telemetry"));
        let sink = dch_telemetry::FileSink::new(&file, dir.path()).expect("the file sink opens");
        let options = dch_telemetry::TelemetryOptions {
            policy: dch_telemetry::ContentPolicy::with_default_capture(dch_telemetry::Detail::Full),
            flush_ms: 60_000,
            snapshot_secs: 0,
            ..dch_telemetry::TelemetryOptions::defaults()
        };
        let (handle, _join) = dch_telemetry::Recorder::spawn(options, vec![Box::new(sink)], None);
        let _taken = handle.record(dch_telemetry::Parts {
            kind: dch_telemetry::Kind::ToolCall,
            turn: None,
            call_id: None,
            span: None,
            data: serde_json::json!({}),
        });
        // The relay's clone, held by the subscriber's slot for the process's
        // life: with it alive, dropping the guard closes nothing, and only
        // the shutdown it sends drains the queue.
        let relays_clone = handle.clone();
        std::thread::sleep(std::time::Duration::from_millis(100));
        let guard = Recorder::new(handle);
        drop(guard);
        let written = everything_under(dir.path());
        drop(relays_clone);
        assert!(
            written.contains("\"tool.call\""),
            "the queued record landed on the guard's drop: {written:?}"
        );
    }

    #[test]
    fn the_guard_closes_the_session_on_drop() {
        // The guard's other half: dropping it stops the recorder with the
        // session's close, so the file's last line is `session.close` under
        // `exit: normal`, after the records the run queued, carrying the
        // file's own counts — and the recorder is gone, nothing left for the
        // process exit to kill. The run never started here, so the file is
        // the staged one.
        let dir = tempfile::tempdir().expect("a config dir");
        let mut file = dch_telemetry::config::FileSinkOptions::new("guard".to_string());
        file.dir = Some(dir.path().join("telemetry"));
        let sink = dch_telemetry::FileSink::new(&file, dir.path()).expect("the file sink opens");
        let options = dch_telemetry::TelemetryOptions {
            policy: dch_telemetry::ContentPolicy::with_default_capture(dch_telemetry::Detail::Full),
            flush_ms: 60_000,
            snapshot_secs: 0,
            ..dch_telemetry::TelemetryOptions::defaults()
        };
        let (handle, _join) = dch_telemetry::Recorder::spawn(options, vec![Box::new(sink)], None);
        let _taken = handle.record(dch_telemetry::Parts {
            kind: dch_telemetry::Kind::ToolCall,
            turn: None,
            call_id: None,
            span: None,
            data: serde_json::json!({}),
        });
        std::thread::sleep(std::time::Duration::from_millis(100));
        drop(Recorder::new(handle));
        let written = everything_under(dir.path());
        let records: Vec<dch_telemetry::Record> = written
            .lines()
            .map(|line| serde_json::from_str(line).expect("a record per line"))
            .collect();
        let close = records.last().expect("the file holds records");
        assert_eq!(
            close.kind,
            dch_telemetry::Kind::SessionClose,
            "the close is the last line: {written:?}"
        );
        assert_eq!(
            close.data["exit"],
            serde_json::json!("normal"),
            "a guard's drop is a normal exit: {}",
            close.data
        );
        assert_eq!(
            close.data["by_kind"],
            serde_json::json!({ "tool.call": 1 }),
            "carrying the file's own counts: {}",
            close.data
        );
        assert!(
            records
                .iter()
                .any(|record| record.kind == dch_telemetry::Kind::ToolCall),
            "after the record the run queued: {written:?}"
        );
    }

    /// Every byte under `dir`, files and files alone, concatenated.
    fn everything_under(dir: &std::path::Path) -> String {
        let mut out = String::new();
        let mut pending = vec![dir.to_path_buf()];
        while let Some(next) = pending.pop() {
            for entry in std::fs::read_dir(&next)
                .expect("a readable directory")
                .flatten()
            {
                let path = entry.path();
                if path.is_dir() {
                    pending.push(path);
                } else if path.extension().is_some_and(|ext| ext == "jsonl") {
                    out.push_str(&std::fs::read_to_string(&path).expect("the file reads"));
                }
            }
        }
        out
    }

    /// A lane that keeps what it is given.
    fn lane() -> (
        std::sync::Arc<std::sync::Mutex<Vec<String>>>,
        impl Fn(&str) + Send + Sync + 'static,
    ) {
        let lines = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let kept = std::sync::Arc::clone(&lines);
        let post = move |text: &str| {
            kept.lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(text.to_owned());
        };
        (lines, post)
    }

    /// A channel whose fallback keeps what it is given, for the pins.
    fn channel_with_fallback() -> (
        super::OperatorNotices,
        std::sync::Arc<std::sync::Mutex<Vec<String>>>,
    ) {
        let kept = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let sink = std::sync::Arc::clone(&kept);
        let slot = std::sync::Mutex::new(super::NoticeSlot {
            post: None,
            fallback: Box::new(move |text: &str| {
                sink.lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .push(text.to_owned());
            }),
            held: Vec::new(),
        });
        (super::OperatorNotices(std::sync::Arc::new(slot)), kept)
    }

    #[test]
    fn an_operator_notice_held_when_the_channel_dies_unopened_reaches_the_terminal() {
        // The setup between `configure` and the lane's opening has
        // fallible steps; a line said in that window is held, and when the
        // channel dies without a lane it is said to the terminal — the one
        // place it can go with no drawing to corrupt — oldest first.
        let (notices, terminal) = channel_with_fallback();
        notices.reporter()("dch: said during setup");
        notices.reporter()("dch: said later in setup");
        assert!(
            terminal
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .is_empty(),
            "held, not said, while the channel lives"
        );
        drop(notices);
        assert_eq!(
            *terminal
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
            ["dch: said during setup", "dch: said later in setup"],
            "said to the terminal when the channel dies unopened, oldest first"
        );
    }

    #[test]
    fn an_operator_notice_after_the_lane_opened_never_reaches_the_terminal() {
        // Once the lane is open the terminal is the drawing: a channel that
        // dies afterwards says nothing there, and nothing is held.
        let (notices, terminal) = channel_with_fallback();
        let (lines, post) = lane();
        notices.open(post);
        notices.reporter()("dch: said to the display");
        drop(notices);
        assert!(
            terminal
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .is_empty(),
            "nothing to the terminal once the lane was opened"
        );
        assert_eq!(
            *lines
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
            ["dch: said to the display"],
            "the display's lane had it"
        );
    }

    #[test]
    fn an_operator_notice_before_the_display_exists_is_held_and_said_once_it_does() {
        // The recorder speaks before the TUI has a channel, as it can at
        // the first run start: the line is held, not written to the
        // terminal, and delivered in order the moment the lane opens.
        let notices = super::OperatorNotices::default();
        let reporter = notices.reporter();
        reporter("dch: the first word");
        reporter("dch: the second word");
        let (lines, post) = lane();
        notices.open(post);
        assert_eq!(
            *lines
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
            ["dch: the first word", "dch: the second word"],
            "held until the lane exists, then in order"
        );
        reporter("dch: the third word");
        assert_eq!(
            lines
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .len(),
            3,
            "and straight through from then on"
        );
    }

    #[test]
    fn operator_notices_route_every_clone_to_the_one_lane() {
        // The guard and the reporter each hold their own clone of the
        // channel; the lane one opens is the lane every clone speaks to.
        let notices = super::OperatorNotices::default();
        let reporter = notices.reporter();
        let other = std::clone::Clone::clone(&notices);
        let (lines, post) = lane();
        other.open(post);
        reporter("dch: through the clone");
        assert_eq!(
            lines
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .as_slice(),
            ["dch: through the clone"],
            "one lane for every clone"
        );
    }
}
