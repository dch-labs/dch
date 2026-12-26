//! The tracing subscriber the binary installs, and the three slots its
//! layers are loaded into once the configuration is known.
//!
//! One registry is set as the global default before the runtime exists.
//! It carries three reload slots: the exporter's, first on the bare
//! registry since the `OpenTelemetry` layer is written for it and nothing
//! else, empty until `configure` builds one from an `otlp` table; the log
//! slot, a fmt layer behind the `RUST_LOG` filter — present when the
//! variable asks for one, empty otherwise, so a run that asked for no log
//! prints none, the quiet contract kept with a subscriber present; and the
//! telemetry slot, empty until the recorder starts. The configuration is
//! read later, inside the runtime, so `configure` swaps into the slots
//! rather than adding to a second subscriber: the log layer rebuilt for
//! `json_logs` into its own slot, so a line is printed once, and the relay
//! over the recorder behind it.
//!
//! The slots exist because a layer behind a per-layer filter has to stand
//! in the registry as it is built — that is where it is given its filter
//! identity — so the filter stays on the slot and only the fmt layer inside
//! it is ever replaced.
//!
//! The log layer never writes on the thread that emits: in the TUI the
//! lines go through [`LogWriter`]'s thread, since the runtime's one thread
//! is the display's, and a log file that stalls must stall the log alone.

use std::ffi::{OsStr, OsString};
use std::io::{IsTerminal as _, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{self, SyncSender, TrySendError};
use std::sync::{Arc, Mutex, RwLock};
use std::thread;
use std::time::{Duration, Instant};

use tracing::{Event, Level, Subscriber};
use tracing_subscriber::Layer as _;
use tracing_subscriber::filter::EnvFilter;
use tracing_subscriber::fmt::format::{FormatEvent, FormatFields, Writer};
use tracing_subscriber::fmt::time::{FormatTime as _, SystemTime};
use tracing_subscriber::fmt::{FmtContext, MakeWriter};
use tracing_subscriber::layer::Layered;
use tracing_subscriber::layer::SubscriberExt as _;
use tracing_subscriber::registry::LookupSpan;
use tracing_subscriber::{Registry, fmt, reload};

use super::Mode;
use super::export::SharedOtel;

/// The log layer, boxed for its slot over the registry behind the
/// exporter's slot.
///
/// Boxed because the fmt layer's type changes with `json_logs` and with
/// the writer the sink picks, and the slot must hold either shape.
pub(crate) type BoxedLayer =
    Box<dyn tracing_subscriber::Layer<Layered<OtelSlot, Registry>> + Send + Sync>;

/// The log slot: the fmt layer, or nothing.
///
/// Nothing when nothing asked for a log; the slot still stands in the
/// registry, so a layer can be put in later without touching the
/// subscriber.
type LogSlot = reload::Layer<Option<BoxedLayer>, Layered<OtelSlot, Registry>>;

/// The OTLP exporter's slot: `OpenTelemetry`'s layer, or nothing.
///
/// First in the registry, since the exporter is typed on the bare registry
/// — the `OpenTelemetry` layer is written for it and nothing else — and
/// empty until `configure` finds an `otlp` table to build it from. The
/// empty slot stands in every build, so the subscriber's shape does not
/// depend on the feature.
type OtelSlot = reload::Layer<Option<SharedOtel>, Registry>;

/// The log slot as it stands in the registry: behind the directive filter.
///
/// The filter is a shell built with the registry — that is where a
/// per-layer filter is given its identity, and one swapped in later never
/// gets one — while the directive it applies is replaced inside it.
type FilteredLog =
    tracing_subscriber::filter::Filtered<LogSlot, Directive, Layered<OtelSlot, Registry>>;

/// The registry once the exporter's and the log's slots stand in it.
///
/// The subscriber the telemetry slot is written for: a layer is typed on
/// the subscriber it is added to, and the telemetry slot is added last.
type RegistryWithLog = Layered<FilteredLog, Layered<OtelSlot, Registry>>;

/// The layers the telemetry slot holds: the relay over the recorder's
/// handle.
///
/// Typed on the registry as it stands behind the exporter's and the log
/// slots, since a layer is written for the subscriber it is added to, and
/// these are added last.
pub(crate) type ExportLayers =
    Vec<Box<dyn tracing_subscriber::Layer<RegistryWithLog> + Send + Sync>>;

/// The telemetry slot: the relay and the exporters, or nothing.
///
/// Empty until `configure` starts the recorder, since the relay needs the
/// handle the recorder gives, and left empty by a `configure` that has no
/// recorder to relay for.
type TelemetrySlot = reload::Layer<Option<ExportLayers>, RegistryWithLog>;

/// Where a run's traces are written.
///
/// The two channels a run can honestly report on, chosen by [`log_sink`]
/// from the mode the invocation runs: the answer is a decision the
/// installer obeys rather than a writer it picks apart, so the rule stays
/// testable without a terminal or a clock.
#[derive(Debug, PartialEq, Eq)]
enum LogSink {
    /// The process's own stderr, styled when it is a terminal.
    ///
    /// The ordinary channel: a headless run has no screen standing in
    /// the way, and a stderr the operator redirected is a pipe the
    /// drawing never touches.
    Stderr,

    /// A file the run appends to, beside the sessions it describes.
    ///
    /// The channel a TUI attached to a terminal has to use, because its
    /// own drawing goes to stdout, which on a terminal ordinarily names
    /// the same device as stderr: a line written to stderr lands inside
    /// the drawing. The path is the config directory's, made when the log
    /// opens.
    File(PathBuf),
}

/// The TUI's log file, written in the config directory.
///
/// A stable name an operator can point a pager at between runs, and
/// the one file `log_sink` offers when the terminal itself cannot
/// carry the traces. The config directory is where the same run's
/// `sessions/` live, so the log sits beside the records it explains.
const LOG_FILE_NAME: &str = "dch.log";

/// The level a set-but-unreadable directive falls back to.
///
/// `info`: enough to show the run's own warnings and the events it names
/// by level, little enough not to flood a redirected stderr.
const LOG_FALLBACK: &str = "info";

/// The configuration's level that asks for no log.
///
/// The default, and the quiet contract's own spelling: with `RUST_LOG`
/// unset and the level at `off`, nothing is installed and nothing prints.
const LOG_OFF: &str = "off";

/// The targets a bare `level` names.
///
/// The workspace's own crates and the engine under them. A bare level is
/// dch's knob, so it names what dch and its engine have to say; the HTTP
/// stack's frames — four thousand a second under one streamed answer — stay
/// with `RUST_LOG`, which names them when an operator wants them.
const OWN_TARGETS: [&str; 5] = ["dch", "dch_loop", "dch_tools", "dch_tui", "loopctl"];

/// The name of the thread that writes the TUI's log.
///
/// Named, so a stalled write shows where it went: `/proc/<pid>/task/*/comm`.
const LOG_THREAD_NAME: &str = "dch-log";

/// The name of the thread that says the exit's words to stderr.
///
/// Named for the same reason: a stderr that will not take the line shows
/// where the write went.
const EXIT_WORDS_THREAD_NAME: &str = "dch-exit-words";

/// The name of the thread that flushes the log beside the forced exit's close.
///
/// Named for the writer's own reason: a stalled flush shows where it went.
const LOG_FLUSH_THREAD_NAME: &str = "dch-log-flush";

/// How many lines the log writer's queue holds.
///
/// The longest line seen is eight kilobytes and a field may carry sixty-four;
/// four thousand lines are a second of the loudest burst, and past them the
/// emitter drops rather than waits.
const LOG_QUEUE_LINES: usize = 4_096;

/// How many bytes the log writer's queue may hold.
///
/// Sixteen mebibytes: the bound in lines alone would let a long stall on a
/// slow disk hold a quarter of a gigabyte of lines in memory.
const LOG_QUEUE_BYTES: usize = 16 * 1024 * 1024;

/// How long a normal exit waits for its log, its words included.
///
/// The exporters' share of the forced bound. A stalled filesystem keeps its
/// tail and the process leaves on time.
const LOG_FLUSH_BOUND: Duration = Duration::from_millis(250);

/// The part of [`LOG_FLUSH_BOUND`] the exit's words are sure of.
///
/// The lines wait for the rest of the bound; a stalled file that takes all
/// of that still leaves the words this much to land in, since an open
/// stderr takes them in well inside it — and a blocked one is left the
/// rest of the bound and no more ([`say_by`]).
const LOG_WORDS_SHARE: Duration = Duration::from_millis(50);

/// The installed subscriber's handle: the three slots, and what the log
/// slot needs to rebuild its layer.
///
/// Built once per process by [`install`], before the runtime exists, and
/// carried into the two modes so each can load its layers when its
/// configuration is known. When the global subscriber could not be set
/// — only possible where another subscriber is already in place, a test
/// process say — the handles survive over orphaned slots, and every
/// swap on them changes nothing the process prints.
pub(crate) struct TracingInstall {
    /// The log slot's handle: the fmt layer, behind the directive.
    ///
    /// Swapped at most once per run, by `configure`: whenever a log is asked
    /// for — the variable's or the configuration's — in the shape
    /// `json_logs` names.
    log: reload::Handle<Option<BoxedLayer>, Layered<OtelSlot, Registry>>,

    /// The directive the log slot filters by.
    ///
    /// `RUST_LOG`'s at install; the configuration's `level` at configure
    /// when the variable named none. Shared with the shell that stands in
    /// the registry, which reads it for every event.
    directive: Arc<RwLock<EnvFilter>>,

    /// The telemetry slot's handle: the relay over the recorder's handle.
    ///
    /// Empty until the recorder starts; `configure` fills it with the
    /// relay over the recorder's handle, or leaves it empty when no
    /// recorder runs.
    layers: reload::Handle<Option<ExportLayers>, RegistryWithLog>,

    /// The exporter's slot's handle: `OpenTelemetry`'s layer.
    ///
    /// Empty until `configure` finds an `otlp` table it can build the
    /// exporter from; emptied again by the exit's flush, which consumes
    /// the layer. Only a build that can build the exporter keeps the
    /// handle; the slot itself stands in every build.
    #[cfg(feature = "telemetry-otel")]
    otel: reload::Handle<Option<SharedOtel>, Registry>,

    /// The mode this invocation runs in.
    ///
    /// Decides the log's sink and its writer: a TUI on a terminal writes
    /// its log to a file and every TUI sink through the writer's thread,
    /// a headless run writes stderr directly, and a layer rebuilt later
    /// must make the same choice.
    mode: Mode,

    /// The `RUST_LOG` value as it stood at install.
    ///
    /// Read once, before the runtime exists, and handed to every log layer
    /// the run builds, so a rebuild filters by what the operator asked
    /// for at the start rather than by whatever the environment says
    /// later.
    rust_log: Option<OsString>,

    /// The config directory as it stood at install.
    ///
    /// The log file's parent when the sink is the file, kept for the same
    /// reason as the variable beside it: a rebuilt log layer writes where
    /// the first one did.
    config_dir: PathBuf,

    /// The writer behind the log layer standing in the slot, when one threads.
    ///
    /// Kept so the exit can flush the lines sent and say what was dropped. A
    /// rebuilt layer retires it into `retired`, keeping its counts alone: its
    /// queue closes with its old layer, and its thread drains what was sent
    /// to it and leaves on its own — nothing joins it. Empty when no layer
    /// threads: nothing asked, or a headless run writing stderr directly.
    log_writers: Mutex<Vec<LogWriter>>,

    /// The counts of the writers the rebuilds retired.
    ///
    /// All the exit needs of a retired writer: whether its lines landed, what
    /// it dropped, and the failure it kept — read under the exit's one
    /// deadline beside the current writer's, so a line queued to a layer the
    /// rebuild replaced lands too when the disk lets it.
    retired: Mutex<Vec<Arc<Progress>>>,

    /// How many swaps the slots have taken.
    ///
    /// Counted on every successful swap, of any slot; the tests read it
    /// as `configure`'s promise when nothing was asked for — no log, no
    /// detail — which is a count of zero here.
    swaps: AtomicUsize,

    /// How many times an exit flushed the log, for a pin that proves an exit's hook makes the call.
    ///
    /// Counted by [`TracingInstall::flush_log`](Self::flush_log) before it
    /// waits for anything; a pin reads it as it reads `swaps`.
    #[cfg(test)]
    log_flushes: AtomicUsize,

    /// The flushes of the log standing now, for a pin that proves a close began beside one.
    ///
    /// Raised as a flush enters and lowered as it leaves, shared with the
    /// gates a pin stands: a gate the close opens only while a flush is
    /// standing is a handshake a flush run before or after the close
    /// cannot complete — the count alone cannot tell those apart, since it
    /// reads the same after a flush has been.
    #[cfg(test)]
    flushes_active: Arc<AtomicUsize>,

    /// The pin's seam: the forced exit's flush thread is refused with this set.
    ///
    /// Set, [`Self::flush_log_beside`] answers the refusal as an OS that
    /// would not make the thread — the flush never runs — without a thread
    /// being asked for at all, which no pin could make the OS do on demand.
    #[cfg(test)]
    refuse_flush_thread: AtomicBool,

    /// The pin's seam: the exit's words worker is refused with this set, as the flush thread's is.
    ///
    /// Set, [`say_by`] answers the refusal as an OS that would not make the
    /// thread, and the words are dropped rather than said — the one answer a
    /// pin needs to read, which no pin could make the OS give on demand.
    #[cfg(test)]
    refuse_words_thread: AtomicBool,

    /// The slot layers themselves, kept alive only where no registry
    /// holds them.
    ///
    /// A handle is a weak reference to the lock its layer owns: in the
    /// process the registry keeps the layers for the run's length, and a
    /// detached handle must keep its own or every swap reports the
    /// subscriber gone.
    #[cfg(test)]
    slots: Option<Box<(OtelSlot, FilteredLog, TelemetrySlot)>>,
}

/// Install the subscriber and return its handle.
///
/// The exporter's slot and the telemetry slot start empty; the log slot
/// starts with the fmt layer behind `RUST_LOG`'s filter when the variable
/// asks for one, and empty otherwise. No layer emits for a run that asked
/// for nothing. A
/// subscriber already in place is reported once and leaves handles whose
/// slots are nobody's.
pub(crate) fn install(tui_mode: bool) -> TracingInstall {
    let (otel_slot, log_slot, telemetry_slot, installed) =
        TracingInstall::build(tui_mode, std::env::var_os("RUST_LOG"));
    try_set_global(
        tracing_subscriber::registry()
            .with(otel_slot)
            .with(log_slot)
            .with(telemetry_slot),
    );
    installed
}

impl TracingInstall {
    /// The handle without the global install, for the tests.
    ///
    /// The same slots over the same rules, attached to no registry: the
    /// tests read and replace their content without touching the
    /// process's subscriber or its environment.
    #[cfg(test)]
    pub(crate) fn detached(tui_mode: bool, rust_log: Option<&OsStr>) -> Self {
        let (otel_slot, log_slot, telemetry_slot, mut installed) =
            Self::build(tui_mode, rust_log.map(ToOwned::to_owned));
        installed.slots = Some(Box::new((otel_slot, log_slot, telemetry_slot)));
        installed
    }

    /// Rebuild the log layer as the configuration asks and swap it in.
    ///
    /// The one swap `configure` makes of the log slot. `RUST_LOG`, when it
    /// asked for a log, names the filter for the run's length and the
    /// rebuild only changes the shape, to JSON when `json_logs` says so;
    /// when the variable named nothing, the configuration's `level` may
    /// ask instead — any level but `off` installs a log at that level, the
    /// default keeping the quiet contract — `off` installs nothing and
    /// swaps nothing, and so does a level that is not one, with a line to
    /// the operator: the loader refuses such a spelling, so one that
    /// reaches here came round it, and a typo must not open a log.
    /// A rebuilt layer whose file cannot be opened replaces
    /// the old one with nothing, so the notice it reports — logging is off
    /// for this run — is as true at configure as at install. Built by the
    /// rules [`install`] built the first one with: the same sink and
    /// colours, the file reopened in append mode.
    pub(crate) fn rebuild_log_layer(&self, json: bool, level: &str) {
        let filter = if log_requested(self.rust_log.as_deref()) {
            log_filter(self.rust_log.as_deref())
        } else if dch_config::is_log_level(level) && level != LOG_OFF {
            own_filter(level)
        } else {
            if level != LOG_OFF {
                crate::signals::report(&format!(
                    "dch: telemetry.level = {level:?} is not a log level; logging is off for this run"
                ));
            }
            return;
        };
        let (sink, ansi) = log_sink_for(
            self.mode == Mode::Tui,
            std::io::stderr().is_terminal(),
            &self.config_dir,
        );
        self.rebuild_log_layer_into(sink, ansi, json, filter);
    }

    /// [`Self::rebuild_log_layer`] over a sink and a filter the caller
    /// resolved.
    ///
    /// The body apart from the two decisions the process makes from the
    /// environment, so the tests can drive the branches a cargo test cannot
    /// reach — a terminal, an unopenable file. In the TUI every sink goes
    /// through the writer's thread; a headless run writes stderr directly.
    fn rebuild_log_layer_into(&self, sink: LogSink, ansi: bool, json: bool, filter: EnvFilter) {
        let (layer, writer) = log_layer_into(sink, ansi, json, self.mode);
        self.set_log_layer(layer, writer, filter);
    }

    /// Replace the log slot's layer and its writer, and the directive it filters by.
    ///
    /// Nothing when nothing asks for a log, and when the rebuilt layer
    /// could not be opened — the old layer goes either way, so the slot
    /// never keeps writing a layer the run has been told is off. The old
    /// writer is retired here into the counts the exit's flush reads, and
    /// never joined: the old layer dropped below, the last of its emitters is
    /// gone, its queue closes, and its thread drains what was sent to it and
    /// leaves on its own, so the rebuild returns without waiting for it.
    fn set_log_layer(
        &self,
        layer: Option<BoxedLayer>,
        writer: Option<LogWriter>,
        directive: EnvFilter,
    ) {
        if let Ok(mut current) = self.directive.write() {
            *current = directive;
        }
        let mut held = self
            .log_writers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let retired = std::mem::take(&mut *held);
        self.retired
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .extend(
                retired
                    .into_iter()
                    .map(|writer| Arc::clone(&writer.queue.progress)),
            );
        if let Some(writer) = writer {
            held.push(writer);
        }
        drop(held);
        match self.log.modify(move |slot| *slot = layer) {
            Ok(()) => {
                self.swaps.fetch_add(1, Ordering::Relaxed);
            }
            Err(err) => crate::signals::report(&format!("dch: log layer not loaded: {err}")),
        }
    }

    /// Wait for the log's sent lines to land, no longer than the bound, and say what was dropped or failed.
    ///
    /// The normal exits' call, once the terminal is restored: every writer
    /// this run built is asked under the one deadline, the retired ones with
    /// the current, so a line queued to a layer the rebuild replaced lands
    /// too when the disk lets it. A run with no threaded writer — nothing
    /// asked, or a headless run — returns at once. A stalled file keeps its
    /// tail and the process leaves on time. The dropped count and a writer's
    /// failure are said here and nowhere earlier: mid-run the line would land
    /// in the drawing — and said by a worker ([`say_by`]), the shutdown
    /// caller waiting for it only until the same deadline, so a stderr under
    /// backpressure holds the exit no longer than a stalled file does. The
    /// lines wait for the bound less [`LOG_WORDS_SHARE`], which the words
    /// are sure of: a stalled file that takes its whole share still leaves
    /// them time to land.
    pub(crate) fn flush_log(&self) {
        #[cfg(test)]
        self.log_flushes.fetch_add(1, Ordering::Relaxed);
        #[cfg(test)]
        self.flushes_active.fetch_add(1, Ordering::SeqCst);
        let deadline = Instant::now()
            .checked_add(LOG_FLUSH_BOUND)
            .unwrap_or_else(Instant::now);
        let lines_by = deadline
            .checked_sub(LOG_WORDS_SHARE)
            .unwrap_or_else(Instant::now);
        let mut words: Vec<String> = Vec::new();
        {
            let held = self
                .log_writers
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            for writer in held.iter() {
                writer.queue.progress.flush_before(lines_by, &mut words);
            }
        }
        for progress in self
            .retired
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
        {
            progress.flush_before(lines_by, &mut words);
        }
        #[cfg(test)]
        let refused = self.refuse_words_thread.load(Ordering::Relaxed);
        #[cfg(not(test))]
        let refused = false;
        say_by(&words, deadline, refused);
        #[cfg(test)]
        self.flushes_active.fetch_sub(1, Ordering::SeqCst);
    }

    /// The forced exit's call: the log's flush started beside `close`, and joined within the flush's own bound.
    ///
    /// A repeated interrupt runs the force hook and the bridge leaves the
    /// process without returning to the normal exit, so the lines the run
    /// logged are still in the writer's queue when the close is made — the
    /// synchronous logger had written them as they came. The flush is the
    /// normal exit's ([`Self::flush_log`]), run on a thread of its own
    /// beside the close rather than after it: the recorder's forced close
    /// takes the forced bound, the flush takes its own — the exporters'
    /// share of that bound — and both start together, so a stalled log
    /// file costs the forced exit nothing the close's worst case does not
    /// already allow, and a healthy one lands its lines while the close is
    /// made. A thread the OS refuses is the flush not run: the close is
    /// made all the same — the forced close is the one record the exit
    /// exists to write — and the lines are left in their queue, said at
    /// `debug` and nowhere else ([`start_flush_thread`], never a panicking
    /// spawn). The scope joins the flush thread at its end, as the hook
    /// joins the close: neither outlives the caller. The terminal is
    /// restored before this runs, so the words land where the operator
    /// reads.
    pub(crate) fn flush_log_beside(&self, close: impl FnOnce()) {
        #[cfg(test)]
        let refused = self.refuse_flush_thread.load(Ordering::Relaxed);
        #[cfg(not(test))]
        let refused = false;
        std::thread::scope(|scope| {
            let flush = start_flush_thread(scope, || self.flush_log(), refused);
            close();
            match flush {
                Ok(flush) => {
                    let _flushed = flush.join();
                }
                Err(_refused) => {}
            }
        });
    }

    /// Refuse the forced exit's flush thread, as a pin asks.
    ///
    /// Read the next time the exit asks: the flush is not run, and the close
    /// is made without it.
    #[cfg(test)]
    pub(crate) fn refuse_flush_thread(&self) {
        self.refuse_flush_thread.store(true, Ordering::Relaxed);
    }

    /// The slot takes a text layer over the writer as a rebuild would build one,
    /// so a pin can stall, gate or fail the destination and read the swap's
    /// conduct.
    #[cfg(test)]
    fn set_log_layer_over(&self, writer: LogWriter, filter: EnvFilter) {
        self.set_log_layer(
            Some(shaped(writer.clone(), false, false)),
            Some(writer),
            filter,
        );
    }

    /// The quiet contract's reading: a run that asked for no log threads
    /// nothing, and a headless run writes stderr directly.
    /// The counts of the retired writers, for a pin's reading.
    #[cfg(test)]
    fn retired_progress(&self) -> Vec<Arc<Progress>> {
        self.retired
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    #[cfg(test)]
    fn log_threaded(&self) -> bool {
        self.log_writers.lock().is_ok_and(|held| !held.is_empty())
    }

    /// Replace the telemetry slot's content wholesale.
    ///
    /// Never added to: the caller hands the complete set, so a rebuilt
    /// relay takes the old one's place. An empty set empties the slot.
    pub(crate) fn set_layers(&self, layers: ExportLayers) {
        let installed = !layers.is_empty();
        match self
            .layers
            .modify(move |slot| *slot = installed.then_some(layers))
        {
            Ok(()) => {
                self.swaps.fetch_add(1, Ordering::Relaxed);
            }
            Err(err) => crate::signals::report(&format!("dch: telemetry layers not loaded: {err}")),
        }
    }

    /// Put the exporter's layer in its slot, or take it out.
    ///
    /// Set once by `configure` when an `otlp` table builds an exporter, and
    /// emptied by the exit before the flush consumes the layer.
    #[cfg(feature = "telemetry-otel")]
    pub(crate) fn set_otel(&self, layer: Option<SharedOtel>) {
        match self.otel.modify(move |slot| *slot = layer) {
            Ok(()) => {
                self.swaps.fetch_add(1, Ordering::Relaxed);
            }
            Err(err) => {
                crate::signals::report(&format!("dch: telemetry exporter not loaded: {err}"));
            }
        }
    }

    /// The exporter slot's own handle, for the exit's flush.
    ///
    /// The flush empties the slot before it consumes the layer, since the
    /// shutdown takes the one copy left; the handle is a clone of the
    /// slot's, valid as long as the registry is.
    #[cfg(feature = "telemetry-otel")]
    pub(crate) fn otel_handle(&self) -> reload::Handle<Option<SharedOtel>, Registry> {
        self.otel.clone()
    }

    /// How many swaps the slots have taken.
    ///
    /// The tests' handle on `configure`'s one promise at `off`: that it
    /// loads nothing, which is a count of zero here.
    #[cfg(test)]
    pub(crate) fn swaps(&self) -> usize {
        self.swaps.load(Ordering::Relaxed)
    }

    /// How many times an exit flushed the log.
    ///
    /// The tests' handle on the exit's one promise for the log: that its
    /// hook makes the call, which is a count of one here after an exit and
    /// of zero before — the figure `swaps` is for the layers.
    #[cfg(test)]
    pub(crate) fn log_flushes(&self) -> usize {
        self.log_flushes.load(Ordering::Relaxed)
    }

    /// Whether a flush of the log is standing now, for a pin's handshake.
    ///
    /// True from the moment a flush enters to the moment it has said its last
    /// word; the gates a pin stands read it as the close opens them.
    #[cfg(test)]
    pub(crate) fn flush_active(&self) -> bool {
        self.flushes_active.load(Ordering::SeqCst) > 0
    }

    /// How many layers the slots hold.
    ///
    /// The exporter's slot and the log slot count as one when a layer is in
    /// them, and the telemetry slot as many as it holds, so the tests can
    /// tell a rebuild from an
    /// addition.
    #[cfg(test)]
    pub(crate) fn layer_count(&self) -> usize {
        let log = self
            .log
            .with_current(|slot| usize::from(slot.is_some()))
            .unwrap_or(0);
        let layers = self
            .layers
            .with_current(|slot| slot.as_ref().map_or(0, Vec::len))
            .unwrap_or(0);
        #[cfg(feature = "telemetry-otel")]
        let otel = self
            .otel
            .with_current(|slot| usize::from(slot.is_some()))
            .unwrap_or(0);
        #[cfg(not(feature = "telemetry-otel"))]
        let otel = 0;
        log + layers + otel
    }

    /// The three slot layers — the log one behind the directive — and the
    /// handle over them.
    ///
    /// Built together because the handle's weak references must have their
    /// layers to refer to: in the process the registry keeps the layers for
    /// the run, and a test that attaches none keeps its own.
    fn build(
        tui_mode: bool,
        rust_log: Option<OsString>,
    ) -> (OtelSlot, FilteredLog, TelemetrySlot, Self) {
        let config_dir = dch_config::config_dir();
        let mode = if tui_mode { Mode::Tui } else { Mode::Headless };
        let asked = log_requested(rust_log.as_deref());
        let (initial, writer) = if asked {
            let (sink, ansi) = log_sink_for(tui_mode, std::io::stderr().is_terminal(), &config_dir);
            log_layer_into(sink, ansi, false, mode)
        } else {
            (None, None)
        };
        let (log_slot, log): (LogSlot, _) = reload::Layer::new(initial);
        let directive = Arc::new(RwLock::new(if asked {
            log_filter(rust_log.as_deref())
        } else {
            EnvFilter::new(LOG_OFF)
        }));
        let (telemetry_slot, layers): (TelemetrySlot, _) = reload::Layer::new(None);
        let (otel_slot, otel): (OtelSlot, _) = reload::Layer::new(None);
        #[cfg(not(feature = "telemetry-otel"))]
        drop(otel);
        let installed = Self {
            log,
            directive: Arc::clone(&directive),
            layers,
            #[cfg(feature = "telemetry-otel")]
            otel,
            mode,
            rust_log,
            config_dir,
            log_writers: Mutex::new(writer.into_iter().collect()),
            retired: Mutex::new(Vec::new()),
            swaps: AtomicUsize::new(0),
            #[cfg(test)]
            log_flushes: AtomicUsize::new(0),
            #[cfg(test)]
            flushes_active: Arc::new(AtomicUsize::new(0)),
            #[cfg(test)]
            refuse_flush_thread: AtomicBool::new(false),
            #[cfg(test)]
            refuse_words_thread: AtomicBool::new(false),
            #[cfg(test)]
            slots: None,
        };
        (
            otel_slot,
            log_slot.with_filter(Directive(directive)),
            telemetry_slot,
            installed,
        )
    }
}

/// The log slot's filter: a shell over a directive the run may change.
///
/// A per-layer filter is given its identity when the registry is built,
/// and one swapped in later never gets one; so this shell stands in the
/// registry from the start and the directive it applies is replaced under
/// it — `RUST_LOG`'s at install, the configuration's `level` at configure
/// when the variable named none. Every interest answer is `sometimes`,
/// never a cached `never` or `always`, since the directive may change —
/// and no level hint is given, for the same reason. The directive is still
/// asked of every callsite, and told of the spans' whole life, since a
/// directive scoped to a span — `[agent.turn]=debug` — keeps its scope by
/// callsite and by the spans entered, which it knows only by being told:
/// `enabled` and `event_enabled` are asked of it, and so are
/// `callsite_enabled` and every span callback, with the interest answer
/// replaced by `sometimes` on the way out.
pub(crate) struct Directive(
    /// The directive in force, shared with the callers that replace it.
    ///
    /// Read under the lock for every interest answer; written by the one
    /// rebuild `configure` makes of the log layer.
    Arc<RwLock<EnvFilter>>,
);

impl Directive {
    /// Run `ask` on the directive in force.
    ///
    /// `None` when the directive cannot be read.
    fn with<R>(&self, ask: impl FnOnce(&EnvFilter) -> R) -> Option<R> {
        let directive = self.0.read().ok()?;
        Some(ask(&directive))
    }
}

impl<S> tracing_subscriber::layer::Filter<S> for Directive
where
    S: tracing::Subscriber + for<'lookup> tracing_subscriber::registry::LookupSpan<'lookup>,
{
    fn enabled(
        &self,
        metadata: &tracing::Metadata<'_>,
        ctx: &tracing_subscriber::layer::Context<'_, S>,
    ) -> bool {
        self.with(|directive| tracing_subscriber::layer::Filter::enabled(directive, metadata, ctx))
            .unwrap_or(false)
    }

    fn callsite_enabled(
        &self,
        metadata: &'static tracing::Metadata<'static>,
    ) -> tracing::subscriber::Interest {
        self.with(|directive| {
            <EnvFilter as tracing_subscriber::layer::Filter<S>>::callsite_enabled(
                directive, metadata,
            );
        });
        tracing::subscriber::Interest::sometimes()
    }

    fn event_enabled(
        &self,
        event: &tracing::Event<'_>,
        ctx: &tracing_subscriber::layer::Context<'_, S>,
    ) -> bool {
        self.with(|directive| {
            tracing_subscriber::layer::Filter::event_enabled(directive, event, ctx)
        })
        .unwrap_or(true)
    }

    fn on_new_span(
        &self,
        attrs: &tracing::span::Attributes<'_>,
        id: &tracing::span::Id,
        ctx: tracing_subscriber::layer::Context<'_, S>,
    ) {
        self.with(|directive| {
            tracing_subscriber::layer::Filter::on_new_span(directive, attrs, id, ctx);
        });
    }

    fn on_record(
        &self,
        id: &tracing::span::Id,
        values: &tracing::span::Record<'_>,
        ctx: tracing_subscriber::layer::Context<'_, S>,
    ) {
        self.with(|directive| {
            tracing_subscriber::layer::Filter::on_record(directive, id, values, ctx);
        });
    }

    fn on_enter(&self, id: &tracing::span::Id, ctx: tracing_subscriber::layer::Context<'_, S>) {
        self.with(|directive| {
            tracing_subscriber::layer::Filter::on_enter(directive, id, ctx);
        });
    }

    fn on_exit(&self, id: &tracing::span::Id, ctx: tracing_subscriber::layer::Context<'_, S>) {
        self.with(|directive| {
            tracing_subscriber::layer::Filter::on_exit(directive, id, ctx);
        });
    }

    fn on_close(&self, id: tracing::span::Id, ctx: tracing_subscriber::layer::Context<'_, S>) {
        self.with(|directive| {
            tracing_subscriber::layer::Filter::on_close(directive, id, ctx);
        });
    }
}

/// Set the subscriber once, reporting a subscriber already in place.
///
/// The process's single `set_global_default`; a second subscriber can
/// only exist in a test process, and the run goes on with the first one
/// rather than failing over observability.
fn try_set_global(subscriber: impl tracing::Subscriber + Send + Sync + 'static) {
    if let Err(err) = tracing::subscriber::set_global_default(subscriber) {
        crate::signals::report(&format!("dch: tracing subscriber not installed: {err}"));
    }
}

/// The log layer for a run over `sink`, with the writer behind it when one threads; no layer when its file cannot be opened.
///
/// The layer the binary builds for the sink the mode decided — stderr, or
/// the file a TUI on a terminal picks — with colours only on a terminal
/// stderr and the filter set on the slot by the callers, since whether
/// `RUST_LOG` or the configuration's level asks for a log is decided
/// before this. `json` switches the shape of every line. In the TUI every
/// sink goes through [`LogWriter`]'s thread, since the thread that emits is
/// the display's one thread and a write that stalls must stall the log
/// alone; a headless run keeps stderr direct, where a pipe's backpressure is
/// expected and the lines must be whole when the process ends, and so hands
/// back no writer — a file is threaded whatever the mode, since a file is
/// where a stall comes from. A TUI on a terminal whose log file cannot be
/// opened gets no layer at all: stderr is the screen there, and a line
/// written into the drawing is the one thing the file sink exists to
/// prevent, so the run loses its log and keeps its frame. A headless run
/// cannot meet the case — it never picks the file — and keeps stderr
/// whatever the directory.
fn log_layer_into(
    sink: LogSink,
    ansi: bool,
    json: bool,
    mode: Mode,
) -> (Option<BoxedLayer>, Option<LogWriter>) {
    match sink {
        LogSink::Stderr if mode == Mode::Headless => {
            crate::signals::note_log_written_inline();
            (Some(shaped(std::io::stderr, ansi, json)), None)
        }
        LogSink::Stderr => {
            let writer = LogWriter::over(
                Box::new(std::io::stderr()),
                LOG_QUEUE_LINES,
                LOG_QUEUE_BYTES,
            );
            (Some(shaped(writer.clone(), ansi, json)), Some(writer))
        }
        LogSink::File(path) => match open_log_file(&path) {
            Ok(file) => {
                let writer = LogWriter::over(Box::new(file), LOG_QUEUE_LINES, LOG_QUEUE_BYTES);
                (Some(shaped(writer.clone(), ansi, json)), Some(writer))
            }
            Err(err) => {
                crate::signals::report(&log_open_failure_notice(&path, &err));
                (None, None)
            }
        },
    }
}

/// The log's writer: a thread that owns the destination, fed by the emitting thread without a wait.
///
/// The fmt layer makes a writer per event ([`LineWriter`]), which gathers
/// what the layer writes for that one event and hands it to the thread as one
/// message when it drops: a line is never sent in pieces, and two threads'
/// lines never interleave. The queue is bounded in lines and in bytes, and a
/// line that finds it full is dropped and counted — the emitter never waits
/// for the file, only for the channel's own lock. The thread owns the one
/// destination handle, so no descriptor is cloned per event. A destination
/// that fails is said once and the thread leaves; the lines sent after that
/// are discarded uncounted, since the log is already said to be off. The
/// thread is detached: the last `LogWriter` closes the queue, and the thread
/// drains what was sent before it goes — a rebuild never joins it. A thread
/// the OS refuses to start leaves a discarding writer, said once, rather than
/// stderr: the file was chosen because stderr is the screen.
#[derive(Clone)]
struct LogWriter {
    /// One `Arc` per log layer: the `MakeWriter` the layer holds, every
    /// [`LineWriter`] it lends and the install's own handle all share it, and
    /// the last one to go closes the queue.
    queue: Arc<Queue>,
}

/// Held by the writer behind the layer and by every per-event writer it
/// lends; the thread keeps a handle on the counts alone, never on the sender,
/// so the queue closes when the last emitter is gone.
struct Queue {
    /// `try_send` is the only call made on it. A writer whose thread could not
    /// start keeps `None`, and its lines go nowhere, uncounted.
    tx: Option<SyncSender<Vec<u8>>>,

    /// A line that would take the queue past it is dropped and counted,
    /// whatever the count in lines: the bound in lines alone would let a long
    /// stall hold a quarter of a gigabyte.
    bytes_cap: usize,

    /// Dropped and sent are the emitter's to move, written and finished the
    /// thread's, and the bytes both's.
    progress: Arc<Progress>,
}

/// Behind one `Arc` so the thread can keep its counts without keeping the
/// sender alive: the emitter drops, the queue closes, the thread drains and
/// leaves.
struct Progress {
    /// Taken at the send and returned when the line is written, and judged
    /// against the cap before a line is sent.
    bytes: AtomicUsize,

    /// Said once at the exit's flush, where the terminal is restored, and
    /// cleared by the saying.
    dropped: AtomicUsize,

    /// Together with the lines written, what the exit's flush waits on: the
    /// two equal once every line sent has landed.
    sent: AtomicUsize,

    /// A line the destination refused is not among them, and ends the count:
    /// the thread leaves at the first failure.
    written: AtomicUsize,

    /// Whether the thread has left, having drained or having failed.
    ///
    /// What ends the exit's wait when nothing more will be written, and what
    /// a swap never waits on.
    finished: AtomicBool,

    /// The first write failure's words, kept for the exit to say.
    ///
    /// Said by the flush, once the terminal is restored, rather than from
    /// the thread as it happens: mid-run the line would land in the
    /// drawing. Read once and cleared by the reading.
    failed: Mutex<Option<String>>,
}

impl LogWriter {
    /// A writer over `destination` on a thread of its own, holding at most `lines` lines and `bytes_cap` bytes.
    ///
    /// The thread owns the one destination handle, so no descriptor is
    /// cloned per line. A write that fails is said once through the reporter
    /// and ends the thread: the lines sent after that find the queue closed
    /// and are discarded, the log being already said to be off. The queue's
    /// close — every emitter gone — ends it too, once the lines sent have
    /// been written. A thread the OS refuses to start leaves a discarding
    /// writer, said once: the log is lost for the run, and never redirected
    /// to the screen.
    fn over(mut destination: Box<dyn Write + Send>, lines: usize, bytes_cap: usize) -> Self {
        let (tx, rx) = mpsc::sync_channel::<Vec<u8>>(lines);
        let progress = Arc::new(Progress {
            bytes: AtomicUsize::new(0),
            dropped: AtomicUsize::new(0),
            sent: AtomicUsize::new(0),
            written: AtomicUsize::new(0),
            finished: AtomicBool::new(false),
            failed: Mutex::new(None),
        });
        let threaded = Arc::clone(&progress);
        let started = thread::Builder::new()
            .name(LOG_THREAD_NAME.to_string())
            .spawn(move || {
                while let Ok(line) = rx.recv() {
                    let len = line.len();
                    let landed = destination
                        .write_all(&line)
                        .and_then(|()| destination.flush());
                    if let Err(err) = landed {
                        let mut failed = threaded
                            .failed
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        failed.get_or_insert_with(|| format!("cannot write the log: {err}"));
                        break;
                    }
                    threaded.bytes.fetch_sub(len, Ordering::Relaxed);
                    threaded.written.fetch_add(1, Ordering::Relaxed);
                }
                threaded.finished.store(true, Ordering::SeqCst);
            });
        match started {
            Ok(_detached) => Self {
                queue: Arc::new(Queue {
                    tx: Some(tx),
                    bytes_cap,
                    progress,
                }),
            },
            Err(err) => {
                crate::signals::report(&format!(
                    "cannot start the log's writer thread: {err} — the run's log is lost, \
                     since the terminal is the screen"
                ));
                Self {
                    queue: Arc::new(Queue {
                        tx: None,
                        bytes_cap,
                        progress,
                    }),
                }
            }
        }
    }

    /// The pins' reading of the three figures the exit and the swap are
    /// judged by.
    #[cfg(test)]
    fn counts(&self) -> (usize, usize, usize) {
        let progress = &self.queue.progress;
        (
            progress.dropped.load(Ordering::SeqCst),
            progress.sent.load(Ordering::SeqCst),
            progress.written.load(Ordering::SeqCst),
        )
    }
}

impl Progress {
    /// Wait for the lines sent to be written, no later than `deadline`, then gather what was dropped or failed.
    ///
    /// The thread's leaving ends the wait too, since nothing more will be
    /// written. The dropped count and the stored failure are each read once
    /// and cleared by the reading, so a later flush says only what happened
    /// since; both are handed to `words`, in that order, for the exit to
    /// say where the terminal stands restored — by a worker, off the
    /// shutdown caller's thread ([`say_by`]).
    fn flush_before(&self, deadline: Instant, words: &mut Vec<String>) {
        while self.sent.load(Ordering::SeqCst) != self.written.load(Ordering::SeqCst)
            && !self.finished.load(Ordering::SeqCst)
            && Instant::now() < deadline
        {
            thread::sleep(Duration::from_millis(1));
        }
        let dropped = self.dropped.swap(0, Ordering::SeqCst);
        if dropped > 0 {
            let plural = if dropped == 1 { "" } else { "s" };
            words.push(format!(
                "dch: {dropped} log line{plural} dropped — the log could not keep up"
            ));
        }
        if let Some(failed) = self
            .failed
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
        {
            words.push(format!(
                "{failed} — the run's log stops here, since the terminal is the screen"
            ));
        }
    }
}

/// Start the forced exit's flush thread, as the OS allows — or as a pin refuses it.
///
/// `Builder::spawn_scoped`, never `Scope::spawn`: a refused thread is an
/// answer the caller turns into a close made without the flush, where a
/// panicking spawn would skip the close the exit exists to write. The
/// pin's `refused` is that same answer without asking the OS.
///
/// # Errors
///
/// The OS's reason when it refuses the thread, with nothing started.
fn start_flush_thread<'scope, 'env>(
    scope: &'scope std::thread::Scope<'scope, 'env>,
    body: impl FnOnce() + Send + 'scope,
    refused: bool,
) -> std::io::Result<std::thread::ScopedJoinHandle<'scope, ()>> {
    if refused {
        return Err(std::io::Error::other("the pin's refused thread"));
    }
    thread::Builder::new()
        .name(LOG_FLUSH_THREAD_NAME.to_string())
        .spawn_scoped(scope, body)
}

/// Say the exit's words on a thread of their own, waiting for them no later than `deadline`.
///
/// A terminal line is a write to stderr, and a stderr under backpressure
/// — a pipe nobody drains, a terminal that will not take the line — holds
/// a write for as long as its reader stays silent. The exit has spent its
/// bound on the log's lines already; the words are the last thing it does,
/// so they are handed to a worker and the shutdown caller waits for that
/// worker only until the deadline: an open stderr takes them in well under
/// it, and a blocked one costs the exit nothing beyond the bound — the
/// worker stays on the blocked write and leaves with the process. Nothing
/// is lost by the waiting: the caller that returns has heard the words, as
/// the exit's other lines are heard in their turn. The worker writes to
/// the descriptor itself ([`crate::signals::write_stderr_directly`]), so a
/// word it is blocked on holds no lock another writer — the bridge's last
/// word, on a forced exit — would have to wait for. A thread the OS
/// refuses drops the words, said at `debug` and nowhere else: the
/// shutdown thread has a bound, and a synchronous write to a blocked
/// stream has none. A pin refuses the worker through `refused`, the same
/// answer without asking the OS.
fn say_by(words: &[String], deadline: Instant, refused: bool) {
    if words.is_empty() {
        return;
    }
    let (done, answered) = mpsc::channel::<()>();
    let carrying = words.to_vec();
    let saying = move || {
        for word in &carrying {
            crate::signals::write_stderr_directly(&format!("{word}\n"));
        }
        let _sent = done.send(());
    };
    let started = if refused {
        Err(std::io::Error::other("the pin's refused thread"))
    } else {
        thread::Builder::new()
            .name(EXIT_WORDS_THREAD_NAME.to_string())
            .spawn(saying)
    };
    match started {
        Ok(_detached) => {
            let _heard = answered.recv_timeout(deadline.saturating_duration_since(Instant::now()));
        }
        // Nothing is said of the refusal, for the same reason the words
        // are not: a diagnostic is a word too, and the stream is the one
        // that refused.
        Err(_refused) => {}
    }
}

#[cfg(test)]
impl TracingInstall {
    /// Refuse the exit's words worker, as a pin asks.
    ///
    /// Holds for every flush after it: the words are dropped, each time, and
    /// never said on the shutdown thread.
    #[cfg(test)]
    pub(crate) fn refuse_words_thread(&self) {
        self.refuse_words_thread.store(true, Ordering::Relaxed);
    }
}

impl<'a> MakeWriter<'a> for LogWriter {
    type Writer = LineWriter<'a>;

    fn make_writer(&'a self) -> Self::Writer {
        LineWriter {
            queue: &self.queue,
            line: Vec::new(),
        }
    }
}

/// The `MakeWriter`'s writer: the fmt layer writes the event into it and
/// drops it at the end of `on_event`, and the whole line goes to the queue in
/// one message, never in pieces — two threads' lines cannot interleave.
struct LineWriter<'a> {
    /// Borrowed from the writer for the event's length, so no clone of the
    /// queue is made per event.
    queue: &'a Queue,

    /// Empty until the layer's first write and sent whole at the drop; an
    /// empty line is never sent.
    line: Vec<u8>,
}

impl Write for LineWriter<'_> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.line.extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl Drop for LineWriter<'_> {
    fn drop(&mut self) {
        self.queue.send(std::mem::take(&mut self.line));
    }
}

impl Queue {
    /// Reserve `len` bytes of the queue's cap for a line about to be sent, if they are there.
    ///
    /// Taken before the send under no lock, by a compare-and-exchange loop,
    /// so two emitters cannot both pass the cap on one reading, and the
    /// thread's release after a write never meets a count the sender has not
    /// added to. Returned by the sender when the queue refuses the line, and
    /// by the thread once the line is written. A reservation past the cap is
    /// refused, and the line is dropped.
    fn reserve(&self, len: usize) -> bool {
        let bytes = &self.progress.bytes;
        let mut seen = bytes.load(Ordering::Relaxed);
        loop {
            let Some(next) = seen.checked_add(len) else {
                return false;
            };
            if next > self.bytes_cap {
                return false;
            }
            match bytes.compare_exchange_weak(seen, next, Ordering::Relaxed, Ordering::Relaxed) {
                Ok(_) => return true,
                Err(now) => seen = now,
            }
        }
    }

    /// Hand one line to the thread, or drop and count it at a full queue.
    ///
    /// Nothing is waited on but the channel's own lock. A discarding writer
    /// takes nothing, and a thread already gone is told nothing: the log was
    /// said to be off when it left.
    fn send(&self, line: Vec<u8>) {
        let Some(tx) = &self.tx else {
            return;
        };
        if line.is_empty() {
            return;
        }
        let len = line.len();
        let progress = &self.progress;
        if !self.reserve(len) {
            progress.dropped.fetch_add(1, Ordering::Relaxed);
            return;
        }
        // Counted before the send, and the count undone when the queue
        // refuses: a line the queue takes is waited for from that moment,
        // and a flush that starts between the send and a later count would
        // read the two figures equal and leave a queued line unwaited.
        progress.sent.fetch_add(1, Ordering::Relaxed);
        match tx.try_send(line) {
            Ok(()) => {}
            Err(TrySendError::Full(_)) => {
                progress.bytes.fetch_sub(len, Ordering::Relaxed);
                progress.sent.fetch_sub(1, Ordering::Relaxed);
                progress.dropped.fetch_add(1, Ordering::Relaxed);
            }
            Err(TrySendError::Disconnected(_)) => {
                progress.bytes.fetch_sub(len, Ordering::Relaxed);
                progress.sent.fetch_sub(1, Ordering::Relaxed);
            }
        }
    }
}

/// The sink for a run's log, with the colours it may use.
///
/// The pair every caller of [`log_layer_into`] resolves first: the sink
/// from the mode and the terminal, and colours only where stderr is a
/// terminal — the one case a file never has.
fn log_sink_for(
    tui_mode: bool,
    stderr_is_terminal: bool,
    config_dir: &std::path::Path,
) -> (LogSink, bool) {
    let sink = log_sink(tui_mode, stderr_is_terminal, config_dir);
    let ansi = matches!(sink, LogSink::Stderr) && stderr_is_terminal;
    (sink, ansi)
}

/// The text shape's line: the stock one's, without the spans around the event.
///
/// The stock text formatter writes every span the event sits in, fields
/// included, before the event — and a span's fields are the content path,
/// where the engine's `query`, `input.value` and a tool call's arguments
/// ride for the exporter under the host's switches — so a log that admits
/// the engine at `DEBUG` would print what only a destination built to serve
/// it was given. This one writes the stock line's rest and nothing of the
/// scope: the timestamp dimmed and the level coloured as the stock line
/// has them under ANSI, then the event's own fields through the layer's
/// field formatter, and the newline. The directive keeps judging an event
/// by the spans it is in, and a scoped one still finds them.
struct EventLine;

impl<S, N> FormatEvent<S, N> for EventLine
where
    S: Subscriber + for<'a> LookupSpan<'a>,
    N: for<'a> FormatFields<'a> + 'static,
{
    fn format_event(
        &self,
        ctx: &FmtContext<'_, S, N>,
        mut writer: Writer<'_>,
        event: &Event<'_>,
    ) -> std::fmt::Result {
        let mut timestamp = String::new();
        SystemTime.format_time(&mut Writer::new(&mut timestamp))?;
        let level = format!("{:>5}", event.metadata().level().as_str());
        if writer.has_ansi_escapes() {
            let colour = match *event.metadata().level() {
                Level::TRACE => "35",
                Level::DEBUG => "34",
                Level::INFO => "32",
                Level::WARN => "33",
                Level::ERROR => "31",
            };
            write!(
                writer,
                "{} {} ",
                styled(&timestamp, "2"),
                styled(&level, colour)
            )?;
        } else {
            write!(writer, "{timestamp} {level} ")?;
        }
        ctx.format_fields(writer.by_ref(), event)?;
        writeln!(writer)
    }
}

/// `text` under one SGR code, reset after it.
///
/// The escape the stock line gives its dimmed timestamp (`2`) and its
/// coloured level (`31` to `35`), written directly: the stock styling is
/// the formatter's private `Style`, and no crate here carries another.
fn styled(text: &str, code: &str) -> String {
    format!("\x1b[{code}m{text}\x1b[0m")
}

/// The log layer over `writer`: JSON lines or text, coloured only as `ansi` says.
///
/// The one place the two shapes are built, so the install and a rebuild
/// build them alike; the target is left off the line in both, since the
/// directive already names it. No span reaches a line in either: a span's
/// fields are the content path — the engine's `query`, `input.value` and a
/// tool call's arguments ride them for the exporter under the host's
/// switches — so the JSON formatter is built with its defaults' current
/// span and span list off, and the text shape is [`EventLine`]'s.
fn shaped<W>(writer: W, ansi: bool, json: bool) -> BoxedLayer
where
    W: for<'writer> MakeWriter<'writer> + Send + Sync + 'static,
{
    if json {
        fmt::Layer::<Layered<OtelSlot, Registry>>::default()
            .json()
            .with_current_span(false)
            .with_span_list(false)
            .with_target(false)
            .with_ansi(ansi)
            .with_writer(writer)
            .boxed()
    } else {
        fmt::Layer::<Layered<OtelSlot, Registry>>::default()
            .event_format(EventLine)
            .with_ansi(ansi)
            .with_writer(writer)
            .boxed()
    }
}

/// Choose where the traces go, from the mode this invocation runs.
///
/// The TUI owns the terminal: it draws on the alternate screen over
/// the same device stderr names when both are the terminal, so a
/// frame-lane line written there lands inside the drawing and corrupts it. A TUI attached to
/// a terminal therefore sends its traces to `dch.log` in the config
/// directory, beside `sessions/`. Every other case keeps stderr,
/// which is the honest channel: a headless run has no screen to
/// corrupt, and a redirected stderr is a pipe the drawing never
/// touches.
fn log_sink(tui_mode: bool, stderr_is_terminal: bool, config_dir: &std::path::Path) -> LogSink {
    if tui_mode && stderr_is_terminal {
        LogSink::File(config_dir.join(LOG_FILE_NAME))
    } else {
        LogSink::Stderr
    }
}

/// Open the log file for appending, making its directory when needed.
///
/// Both are private to the operator on Unix — the directory at `0o700`
/// where the call makes it, the file at `0o600` — because the lines the
/// file gathers can carry a session's own words, and the default creation
/// mask would leave a world-readable log beside the sessions it describes.
/// A file that already exists with broader bits is tightened by the open,
/// so an earlier, looser creation does not outlive the run that notices
/// it. A directory that already exists keeps its mode: the one the log
/// sits in holds the configuration and the sessions too and is the
/// operator's to share, and a chmod there could fail where the directory
/// is not the user's own. The file's rule is the telemetry crate's, shared
/// with the recorder's own files; the directory's is the binary's own.
///
/// # Errors
///
/// The OS error behind a directory that cannot be made, a file that
/// cannot be opened, or permissions that cannot be set. It reaches the
/// caller on purpose, and the caller drops the layer and reports that
/// logging is off for the run rather than falling back to stderr — the
/// file was chosen because stderr is the screen.
fn open_log_file(path: &std::path::Path) -> std::io::Result<std::fs::File> {
    if let Some(parent) = path.parent() {
        make_log_directory(parent)?;
    }
    dch_telemetry::private_file::open_append_private(path)
}

/// Make the log's directory when it is missing, owner-only on Unix, and
/// leave a directory that exists as it is.
///
/// # Errors
///
/// The OS error behind a directory that cannot be made.
fn make_log_directory(path: &std::path::Path) -> std::io::Result<()> {
    let mut builder = std::fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt as _;
        builder.mode(0o700);
    }
    builder.recursive(true).create(path)
}

/// Whether `RUST_LOG` asks for a log at all.
///
/// Unset and set-but-empty both mean silence: an exported empty
/// `RUST_LOG=` is the shell's way of saying "no logging", and opening
/// the log file for it would break the quiet contract every ordinary
/// run keeps.
fn log_requested(rust_log: Option<&OsStr>) -> bool {
    rust_log.is_some_and(|value| !value.is_empty())
}

/// The filter `RUST_LOG` names, `info` standing in when it names none.
///
/// A directive that fails to parse — a mistyped target, a stray
/// bracket — costs the run the *fine-grained* selection, not the
/// logging the variable was set to ask for: the fallback keeps `info`
/// rather than answering a request for observability with silence.
fn log_filter(rust_log: Option<&OsStr>) -> EnvFilter {
    let directive = rust_log
        .filter(|value| !value.is_empty())
        .and_then(|value| value.to_str())
        .unwrap_or(LOG_FALLBACK);
    EnvFilter::try_new(directive).unwrap_or_else(|_| EnvFilter::new(LOG_FALLBACK))
}

/// The filter the configuration's bare `level` names: dch's own crates and the engine, at that level.
///
/// Every target of [`OWN_TARGETS`] at the level, and nothing else: the HTTP
/// stack's frames are `RUST_LOG`'s to ask for, and a bare level must not
/// open a log that four thousand of them a second fill.
fn own_filter(level: &str) -> EnvFilter {
    let directive = OWN_TARGETS
        .iter()
        .map(|target| format!("{target}={level}"))
        .collect::<Vec<_>>()
        .join(",");
    EnvFilter::new(directive)
}

/// The word about a TUI's log file that could not be opened.
///
/// Names the path that failed, the reason, and what the run does about
/// it — the three facts that decide whether to fix permissions or accept
/// a run without a log. Kept apart from the branch that prints it so the
/// wording has a shape a test can hold.
fn log_open_failure_notice(path: &std::path::Path, err: &std::io::Error) -> String {
    format!(
        "cannot log to {}: {err} — logging is off for this run, since the terminal is \
         the screen",
        path.display()
    )
}

/// A pin's gate on the log: lines queued behind a destination that holds them until the gate opens.
///
/// For a pin that proves an exit's call flushes the log — the forced exit's,
/// whose hook a pin runs whole: the lines are queued behind the gate, the
/// close's own path opens it, and only a flush that waited for them has them
/// landed by the time the hook returns; a hook that does not flush is back
/// with the lines still at the gate. No per-line delay: the gate alone is
/// the proof, and a delay would be a budget the hook may honestly miss.
#[cfg(test)]
#[derive(Clone)]
pub(crate) struct LogGate {
    /// The gate the destination waits for.
    release: Arc<tests::Release>,

    /// The writer, for the count of lines that landed.
    writer: LogWriter,

    /// The script, for whether the writer's thread has a line in hand.
    script: Arc<tests::Script>,

    /// The install's count of flushes standing, for the close's handshake.
    ///
    /// Shared with the install, so a gate sees a flush enter and leave as the
    /// flush itself does.
    active: Arc<AtomicUsize>,

    /// Whether the gate's opening found a flush standing, for the pin's assertion.
    ///
    /// Written once, by the opening, and read by the pin after the hook has
    /// returned: a close that opened the gate without a flush standing cannot
    /// say so afterwards.
    flush_seen: Arc<AtomicBool>,
}

#[cfg(test)]
impl TracingInstall {
    /// Stand a log in the slot whose `lines` wait at a gate until [`LogGate::open`], the writer's thread holding the first when it answers.
    ///
    /// The layer over it is the slot's, as a rebuild would build it, and
    /// the lines are emitted before the call returns; the call then waits,
    /// bounded, until the writer's thread has taken its first line to the
    /// gate, so the pin holds a log already waiting and knows it — a
    /// readiness read once could race the thread on its way in.
    pub(crate) fn gate_log(&self, lines: usize) -> LogGate {
        let release = Arc::new(tests::Release::new());
        let script = tests::Script::gated(Arc::clone(&release));
        let writer = tests::over(&script);
        self.set_log_layer_over(writer.clone(), EnvFilter::new("info"));
        let _took = tests::emit(&writer, lines);
        assert!(
            tests::wait_until(Duration::from_secs(5), || script.entered()),
            "the writer's thread has its first line at the gate"
        );
        LogGate {
            release,
            writer,
            script,
            active: Arc::clone(&self.flushes_active),
            flush_seen: Arc::new(AtomicBool::new(false)),
        }
    }
}

#[cfg(test)]
impl LogGate {
    /// Open the gate: the lines may land.
    pub(crate) fn open(&self) {
        self.release.open();
    }

    /// Open the gate once a flush of the log is standing, waiting for one no longer than the flush's own bound.
    ///
    /// The close's handshake with a flush beside it: the flush is standing
    /// while it waits at this gate, so the close finds it and opens the
    /// gate under it, and the lines land before either returns. A flush
    /// run whole before the close has already gone, and one run after it
    /// has not begun: neither is standing when the close looks, and the
    /// gate opens at the bound's end with nothing found. Whether one stood
    /// is kept for [`Self::flush_seen`].
    pub(crate) fn open_once_a_flush_waits(&self) {
        let seen = tests::wait_until(LOG_FLUSH_BOUND, || self.active.load(Ordering::SeqCst) > 0);
        self.flush_seen.store(seen, Ordering::SeqCst);
        self.release.open();
    }

    /// Whether the gate's opening found a flush standing.
    ///
    /// `false` until the gate has been opened by the handshake, and after an
    /// opening that found none.
    pub(crate) fn flush_seen(&self) -> bool {
        self.flush_seen.load(Ordering::SeqCst)
    }

    /// How many lines have landed.
    pub(crate) fn written(&self) -> usize {
        self.writer.counts().2
    }

    /// Whether the writer's thread has a line in hand.
    pub(crate) fn held(&self) -> bool {
        self.script.entered()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A bare registry with the exporter's empty slot standing in it, the
    /// base a log layer is typed on.
    fn bare_registry() -> Layered<OtelSlot, Registry> {
        let (slot, _handle): (OtelSlot, _) = reload::Layer::new(None);
        tracing_subscriber::registry().with(slot)
    }

    #[cfg(unix)]
    use crate::telemetry::test_support::in_a_child_process;
    use crate::telemetry::test_support::{Buffer, CAPTURE_LOCK, ensure_benign_global};

    #[test]
    fn the_tui_writes_its_log_beside_the_sessions() {
        // The TUI draws on the alternate screen over the very
        // descriptor stderr shares, so its traces go to the config
        // directory — the one `sessions/` lives in — rather than into
        // the drawing they would corrupt.
        let config = std::path::Path::new("/home/operator/.dch");
        let sink = log_sink(true, true, config);
        assert!(
            matches!(sink, LogSink::File(_)),
            "a TUI on a terminal must not write into its own frame"
        );
        if let LogSink::File(path) = sink {
            assert_eq!(
                path.parent(),
                Some(config),
                "the log lands beside the sessions it describes"
            );
            assert_eq!(
                path.file_name().and_then(std::ffi::OsStr::to_str),
                Some("dch.log"),
                "the TUI's log file is `dch.log`"
            );
        }
    }

    #[test]
    fn a_headless_run_logs_to_stderr() {
        // No screen stands between the traces and the operator: the
        // single-run mode keeps the ordinary channel.
        let config = std::path::Path::new("/home/operator/.dch");
        assert_eq!(
            log_sink(false, true, config),
            LogSink::Stderr,
            "a headless run on a terminal logs to stderr"
        );
    }

    #[test]
    fn a_redirected_stderr_stays_the_log_channel() {
        // A TUI whose stderr is a pipe has no drawing on that
        // descriptor, so the file only hides the log the operator
        // pointed elsewhere.
        let config = std::path::Path::new("/home/operator/.dch");
        assert_eq!(
            log_sink(true, false, config),
            LogSink::Stderr,
            "a TUI on a redirected stderr logs to stderr too"
        );
    }

    #[cfg(unix)]
    #[test]
    fn the_log_leaves_a_config_directory_it_did_not_make_as_it_found_it() {
        // The config directory holds the configuration and the sessions
        // too, and may be a shared one: opening the log in it makes the
        // directory only when it is missing, and never chmods one that
        // exists — where the directory is not the user's own, that chmod
        // would fail and cost the run its log.
        use std::os::unix::fs::PermissionsExt as _;
        let home = tempfile::TempDir::new().expect("a temporary config home");
        let config_dir = home.path().join(".dch");
        std::fs::create_dir(&config_dir).expect("the config directory exists");
        std::fs::set_permissions(&config_dir, std::fs::Permissions::from_mode(0o755))
            .expect("shared with the group");
        let path = config_dir.join("dch.log");
        drop(open_log_file(&path).expect("the log opens in the directory as it is"));
        assert_eq!(
            std::fs::metadata(&config_dir)
                .expect("the directory")
                .permissions()
                .mode()
                & 0o777,
            0o755,
            "an existing directory keeps its mode"
        );
        assert_eq!(
            std::fs::metadata(&path)
                .expect("the log")
                .permissions()
                .mode()
                & 0o777,
            0o600,
            "the file is the log's own, and owner-only"
        );
    }

    #[test]
    fn the_log_file_makes_its_directory_and_keeps_appending() {
        // The file the TUI is promised: a config directory that does
        // not exist yet is no reason to lose the log, and a second
        // open adds to the first rather than starting over.
        use std::io::Write as _;
        let home = tempfile::TempDir::new().expect("a temporary config home");
        let path = home.path().join(".dch").join("dch.log");
        writeln!(
            open_log_file(&path).expect("the log opens, making its directory"),
            "first"
        )
        .expect("the log takes a line");
        writeln!(open_log_file(&path).expect("the log opens again"), "second")
            .expect("the log takes a second line");
        assert_eq!(
            std::fs::read_to_string(&path).expect("the log is readable"),
            "first\nsecond\n",
            "the log appends across opens instead of truncating"
        );
    }

    #[cfg(unix)]
    #[test]
    fn the_log_file_and_its_directory_stay_private_to_the_operator() {
        // The lines the file gathers can carry a session's own words:
        // both it and the directory made for it are owner-only, and a
        // file left broader by an earlier, looser creation is
        // tightened by the open rather than outliving it.
        use std::os::unix::fs::PermissionsExt as _;
        let home = tempfile::TempDir::new().expect("a temporary config home");
        let path = home.path().join(".dch").join("dch.log");
        drop(open_log_file(&path).expect("the log opens, making its directory"));
        let dir = std::fs::metadata(path.parent().expect("the directory"))
            .expect("the directory is made");
        assert_eq!(
            dir.permissions().mode() & 0o777,
            0o700,
            "the directory the log is made in is owner-only"
        );
        assert_eq!(
            std::fs::metadata(&path)
                .expect("the log is made")
                .permissions()
                .mode()
                & 0o777,
            0o600,
            "the log file is owner-only"
        );
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644))
            .expect("the permissions widen for the setup");
        drop(open_log_file(&path).expect("the log opens again"));
        assert_eq!(
            std::fs::metadata(&path)
                .expect("the log remains")
                .permissions()
                .mode()
                & 0o777,
            0o600,
            "broader bits from before the open do not outlive it"
        );
    }

    #[test]
    fn logging_wakes_only_for_a_named_directive() {
        // The gate guards the quiet contract: an installed log layer
        // means a log file opened and appended to under every later
        // TUI keystroke, so a stray `RUST_LOG=` in an operator's
        // environment must not turn that on by accident.
        assert!(!log_requested(None), "unset stays silent");
        assert!(
            !log_requested(Some(OsStr::new(""))),
            "an exported empty RUST_LOG means no logging, not the fallback"
        );
        assert!(
            log_requested(Some(OsStr::new("info"))),
            "a named directive wakes the machinery"
        );
    }

    #[test]
    fn an_unreadable_rust_log_keeps_info_rather_than_silence() {
        // A run explicitly asked to be observable does not go quiet
        // because the directive was mistyped: the unparsable case
        // keeps the fallback level.
        let named = |text: &str| format!("{:?}", log_filter(Some(OsStr::new(text))));
        let info = named("info");
        assert_eq!(format!("{:?}", log_filter(None)), info, "unset falls back");
        assert_eq!(named(""), info, "empty falls back");
        assert_eq!(
            named("dch["),
            info,
            "an unparsable directive keeps info rather than answering \
             the request with silence"
        );
        assert_ne!(named("debug"), info, "a named level is not the fallback");
    }

    #[test]
    fn the_log_open_failure_word_names_the_path_the_reason_and_the_channel() {
        // It is printed before any subscriber exists, so nothing else
        // carries these facts: which file could not be opened, why, and
        // where the traces are going instead of there.
        let err = std::io::Error::new(std::io::ErrorKind::PermissionDenied, "permission denied");
        let notice =
            log_open_failure_notice(std::path::Path::new("/home/user/.config/dch/dch.log"), &err);
        assert!(
            notice.contains("/home/user/.config/dch/dch.log"),
            "the path that failed is named: {notice}"
        );
        assert!(notice.contains("permission denied"), "the reason: {notice}");
        assert!(
            notice.contains("logging is off for this run"),
            "what becomes of the run's log: {notice}"
        );
        assert!(!notice.contains("stderr"), "and never the screen: {notice}");
    }

    #[test]
    fn an_unasked_install_carries_no_layer() {
        // The quiet contract with a subscriber present: no RUST_LOG, no
        // layer in any slot, and nothing a rebuild can wake while the
        // configuration's level stays at `off`.
        let install = TracingInstall::detached(false, None);
        assert_eq!(
            install.layer_count(),
            0,
            "no layer for a run that asked for none"
        );
        install.rebuild_log_layer(true, LOG_OFF);
        assert_eq!(install.layer_count(), 0, "json_logs alone wakes nothing");
        assert_eq!(install.swaps(), 0, "and nothing was swapped for nothing");
    }

    #[test]
    fn an_asked_install_carries_the_log_layer_alone() {
        let install = TracingInstall::detached(false, Some(OsStr::new("dch=info")));
        assert_eq!(install.layer_count(), 1, "the log layer, and only it");
        assert_eq!(install.swaps(), 0, "nothing has been swapped yet");
        install.rebuild_log_layer(true, LOG_OFF);
        assert_eq!(install.layer_count(), 1, "rebuilt in place, not added");
        assert_eq!(install.swaps(), 1, "once");
    }

    #[test]
    fn a_level_in_the_configuration_installs_a_log_the_variable_did_not() {
        // `level` is the configuration's own ask for a log: with RUST_LOG
        // unset, any level but the default installs a log at that level —
        // one swap into the empty slot — while `off` keeps the quiet
        // contract. The variable, when set, wins over the level.
        let install = TracingInstall::detached(false, None);
        install.rebuild_log_layer(false, "debug");
        assert_eq!(install.layer_count(), 1, "a log at the configured level");
        assert_eq!(install.swaps(), 1, "one swap, for the configured level");

        let install = TracingInstall::detached(false, Some(OsStr::new("warn")));
        install.rebuild_log_layer(false, "debug");
        assert_eq!(
            install.swaps(),
            1,
            "the variable's filter stands; the shape is rebuilt"
        );
    }

    #[test]
    fn the_rebuild_takes_exactly_the_loader_s_level_vocabulary() {
        // One list for the key: every name the loader accepts opens a log at
        // the rebuild, `off` alone installs nothing and says nothing, and a
        // spelling the loader refuses is refused here too — a second list
        // kept beside the loader's could drift from it one day.
        let _capture = CAPTURE_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for level in dch_config::LOG_LEVEL_NAMES {
            let install = TracingInstall::detached(false, None);
            install.rebuild_log_layer(false, level);
            if level == LOG_OFF {
                assert_eq!(install.swaps(), 0, "`off` installs nothing");
            } else {
                assert_eq!(install.swaps(), 1, "a log at {level}");
            }
        }
        let install = TracingInstall::detached(false, None);
        install.rebuild_log_layer(false, "verbose");
        assert_eq!(install.swaps(), 0, "not a level the loader knows");
    }

    #[test]
    fn a_level_that_is_not_one_installs_no_log() {
        // The loader refuses a misspelt level; one that reaches the rebuild
        // all the same — the settings screen's, a hand-edited file's —
        // must not be taken for a target name and open a log: nothing is
        // installed, and the operator is told on stderr.
        let install = TracingInstall::detached(false, None);
        install.rebuild_log_layer(false, "infoo");
        assert_eq!(
            install.swaps(),
            0,
            "nothing installed for a level that is not one"
        );
        assert_eq!(
            install.layer_count(),
            0,
            "nothing installed for a level that is not one"
        );
    }

    #[test]
    fn a_rebuilt_log_layer_that_cannot_open_takes_the_old_one_away() {
        // A log was opened at install; the rebuild's open fails — the
        // file replaced by a directory, a process out of descriptors —
        // and the slot is emptied rather than left writing through the
        // old handle, so the notice's word, logging is off for this run,
        // is true.
        let home = tempfile::TempDir::new().expect("a temporary home");
        let blocked = home.path().join("config");
        std::fs::write(&blocked, b"a file where the log wants a directory").expect("the block");
        let install = TracingInstall::detached(false, Some(OsStr::new("dch=info")));
        assert_eq!(install.layer_count(), 1, "a layer from the install");
        install.rebuild_log_layer_into(
            LogSink::File(blocked.join("dch.log")),
            false,
            true,
            EnvFilter::new("info"),
        );
        assert_eq!(
            install.layer_count(),
            0,
            "the old layer is gone, not left behind"
        );
    }

    #[test]
    fn the_log_layer_in_the_json_shape_writes_one_object_a_line_without_a_target() {
        // The shape `json_logs` asks for: every line one JSON object with
        // the timestamp, the level and the message, and no target field —
        // the text shape's suppression carried over.
        let _capture = CAPTURE_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        ensure_benign_global();
        let buffer = Buffer::default();
        let layer = shaped(buffer.clone(), false, true);
        tracing::subscriber::with_default(bare_registry().with(layer), || {
            tracing::info!(target: "dch::guard", "a line");
            tracing::warn!(target: "dch::guard", count = 2, "another");
        });
        let lines: Vec<serde_json::Value> = buffer
            .text()
            .lines()
            .map(|line| serde_json::from_str(line).expect("a JSON object a line"))
            .collect();
        assert_eq!(lines.len(), 2, "one object per event");
        for line in &lines {
            assert!(line["timestamp"].is_string(), "{line:?}");
            assert!(line["level"].is_string(), "{line:?}");
            assert!(line["fields"]["message"].is_string(), "{line:?}");
            assert!(line.get("target").is_none(), "no target field: {line:?}");
        }
        assert_eq!(
            lines[1]["fields"]["count"],
            serde_json::json!(2),
            "the second event's field"
        );
    }

    #[test]
    fn the_log_layers_print_no_span_fields_in_either_shape() {
        // A span's fields are the content path: the engine's `query` and
        // `input.value` ride the turn span for the exporter under the host's
        // switches, and a subscriber that lists a span's context reads them
        // wherever it admits the span. The JSON formatter's defaults put the
        // current span and the whole span list, fields included, on every
        // line; dch's log layers are built to print neither, and the text
        // shape prints the event alone — so a `DEBUG` log of the engine
        // carries the event's fields and none of the spans around it.
        let _capture = CAPTURE_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        ensure_benign_global();
        let words = "the operator's words";
        let turn = || {
            let span = tracing::info_span!(
                target: "loopctl::engine",
                "agent.turn",
                query = words,
                input = words
            );
            let _entered = span.enter();
            tracing::info!(target: "loopctl::engine", phase = "start", "a turn event");
        };
        let buffer = Buffer::default();
        let layer = shaped(buffer.clone(), false, true);
        tracing::subscriber::with_default(bare_registry().with(layer), turn);
        let text = buffer.text();
        let line: serde_json::Value =
            serde_json::from_str(text.trim()).expect("a JSON object a line: {text}");
        assert_eq!(
            line["fields"]["phase"],
            serde_json::json!("start"),
            "{line}"
        );
        assert!(line["fields"]["message"].is_string(), "{line}");
        assert!(
            line.get("span").is_none() && line.get("spans").is_none(),
            "no span context on the line: {line}"
        );
        assert!(!text.contains(words), "and no span field on it: {text}");

        let buffer = Buffer::default();
        let layer = shaped(buffer.clone(), false, false);
        tracing::subscriber::with_default(bare_registry().with(layer), turn);
        let text = buffer.text();
        assert!(text.contains("a turn event"), "the event prints: {text}");
        assert!(
            text.contains(" INFO a turn event"),
            "the stock line's shape, span for span: {text}"
        );
        assert!(!text.contains(words), "and no span field with it: {text}");
        assert!(!text.contains("agent.turn"), "nor a span's name: {text}");

        let buffer = Buffer::default();
        let layer = shaped(buffer.clone(), true, false);
        tracing::subscriber::with_default(bare_registry().with(layer), turn);
        let text = buffer.text();
        assert!(
            text.contains("a turn event"),
            "coloured, the event still prints: {text:?}"
        );
        assert!(
            !text.contains(words),
            "and still no span field with it: {text:?}"
        );
    }

    #[test]
    fn the_log_layer_in_the_text_shape_prints_plain_lines_without_a_target() {
        // The text shape: no JSON braces, no target prefix, the message
        // as written — what the golden over `RUST_LOG` output holds.
        let _capture = CAPTURE_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        ensure_benign_global();
        let buffer = Buffer::default();
        let layer = shaped(buffer.clone(), false, false);
        tracing::subscriber::with_default(
            bare_registry().with(layer),
            || tracing::info!(target: "dch::guard", "plain words"),
        );
        let text = buffer.text();
        assert!(text.contains("plain words"), "{text}");
        assert!(!text.contains("dch::guard"), "no target: {text}");
        assert!(!text.starts_with('{'), "not JSON: {text}");
    }

    #[test]
    fn a_span_directive_judges_events_by_the_span_they_are_in() {
        // `RUST_LOG=[agent.turn]=debug`: an event inside a span named
        // `agent.turn` is logged at DEBUG, one outside it is not. The shell
        // hands the directive the span's life — its creation and its entry
        // — and not the event's metadata alone; before, only `enabled` was
        // asked, the directive never learned the span was entered, and the
        // event inside it went unlogged as the one outside.
        let _capture = CAPTURE_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        ensure_benign_global();
        let buffer = Buffer::default();
        let directive = EnvFilter::try_new("[agent.turn]=debug").expect("a directive");
        let layer = shaped(buffer.clone(), false, false)
            .with_filter(Directive(Arc::new(RwLock::new(directive))));
        tracing::subscriber::with_default(bare_registry().with(layer), || {
            tracing::debug!(target: "dch::guard", "outside the span");
            let span = tracing::info_span!(target: "agent.turn", "agent.turn");
            let _entered = span.enter();
            tracing::debug!(target: "dch::guard", "inside the span");
        });
        let text = buffer.text();
        assert!(
            text.contains("inside the span"),
            "the span's scope holds: {text}"
        );
        assert!(!text.contains("outside the span"), "and only there: {text}");
    }

    #[test]
    fn a_tui_log_file_that_cannot_open_logs_nothing_rather_than_into_the_screen() {
        // The TUI's log file is chosen because stderr is the screen; when
        // the file cannot be opened, the layer is dropped and the run is
        // told — never redirected into the drawing.
        let home = tempfile::TempDir::new().expect("a temporary home");
        let blocked = home.path().join("config");
        std::fs::write(&blocked, b"a file where the log wants a directory").expect("the block");
        let (sink, ansi) = log_sink_for(true, true, &blocked);
        assert!(
            matches!(sink, LogSink::File(_)),
            "a TUI on a terminal picks the file"
        );
        assert!(
            log_layer_into(sink, ansi, false, Mode::Tui).0.is_none(),
            "no layer when the file cannot be opened on a terminal"
        );
        let (sink, ansi) = log_sink_for(true, true, home.path());
        assert!(
            log_layer_into(sink, ansi, false, Mode::Tui).0.is_some(),
            "and one when it can"
        );
        let (sink, ansi) = log_sink_for(false, true, &blocked);
        assert!(
            matches!(sink, LogSink::Stderr),
            "a headless run never picks the file"
        );
        assert!(
            log_layer_into(sink, ansi, false, Mode::Headless)
                .0
                .is_some(),
            "every sink but an unopenable file yields a layer"
        );
    }

    #[test]
    fn the_slots_are_replaced_wholesale() {
        let install = TracingInstall::detached(false, None);
        install.set_layers(vec![fmt::Layer::default().with_target(false).boxed()]);
        assert_eq!(
            install.layer_count(),
            1,
            "the layer `set_layers` just put is in place"
        );
        install.set_layers(vec![
            fmt::Layer::default().boxed(),
            fmt::Layer::default().boxed(),
        ]);
        assert_eq!(install.layer_count(), 2, "replaced, not added to");
        install.set_layers(Vec::new());
        assert_eq!(install.layer_count(), 0, "an empty set empties the slot");
        install.set_log_layer(
            Some(fmt::Layer::default().boxed()),
            None,
            EnvFilter::new("info"),
        );
        assert_eq!(install.layer_count(), 1, "the log slot counts too");
        install.set_log_layer(None, None, EnvFilter::new(LOG_OFF));
        assert_eq!(install.layer_count(), 0, "an empty set empties the slot");
        assert_eq!(install.swaps(), 5, "five swaps in all");
    }

    /// Block until `condition` holds, no longer than `limit`; `false` at the limit.
    pub(super) fn wait_until(limit: Duration, mut condition: impl FnMut() -> bool) -> bool {
        let deadline = Instant::now() + limit;
        while !condition() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(2));
        }
        condition()
    }

    /// A gate the test opens from its own thread.
    pub(super) struct Release(Mutex<bool>, std::sync::Condvar);

    impl Release {
        /// A gate still shut.
        pub(super) fn new() -> Self {
            Release(Mutex::new(false), std::sync::Condvar::new())
        }

        /// Open the gate: a waiting line goes on.
        pub(super) fn open(&self) {
            *self
                .0
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = true;
            self.1.notify_all();
        }

        fn wait(&self) {
            let open = self
                .0
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if *open {
                return;
            }
            drop(
                self.1
                    .wait_timeout_while(open, Duration::from_secs(10), |open| !*open)
                    .unwrap_or_else(std::sync::PoisonError::into_inner),
            );
        }
    }

    /// What the scripted destination does with each line it is handed.
    pub(super) struct Script {
        /// The lines written, one entry per message.
        lines: Mutex<Vec<String>>,

        /// Whether a line has reached the destination.
        entered: AtomicBool,

        /// How many lines still take a moment to write, and how long.
        stall: Mutex<Option<(usize, Duration)>>,

        /// The gate every line waits for, when there is one.
        gate: Option<Arc<Release>>,

        /// Whether every write fails.
        fail: bool,
    }

    impl Script {
        /// A script whose every line waits at `release` before it lands.
        pub(super) fn gated(release: Arc<Release>) -> Arc<Script> {
            Arc::new(Script {
                lines: Mutex::new(Vec::new()),
                entered: AtomicBool::new(false),
                stall: Mutex::new(None),
                gate: Some(release),
                fail: false,
            })
        }

        /// Whether a line has reached the destination.
        pub(super) fn entered(&self) -> bool {
            self.entered.load(Ordering::SeqCst)
        }
    }

    /// The log writer's destination as a test scripts it.
    struct Scripted(Arc<Script>);

    impl Write for Scripted {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            if self.0.fail {
                return Err(std::io::Error::other("the disk is gone"));
            }
            self.0.entered.store(true, Ordering::SeqCst);
            let mut stall = self
                .0
                .stall
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some((left, per)) = *stall
                && left > 0
            {
                *stall = Some((left.saturating_sub(1), per));
                drop(stall);
                thread::sleep(per);
            }
            if let Some(gate) = &self.0.gate {
                gate.wait();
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

    /// A script that writes at once and keeps every line.
    fn plain() -> Arc<Script> {
        Arc::new(Script {
            lines: Mutex::new(Vec::new()),
            entered: AtomicBool::new(false),
            stall: Mutex::new(None),
            gate: None,
            fail: false,
        })
    }

    /// A writer over `script` with the run's own bounds.
    pub(super) fn over(script: &Arc<Script>) -> LogWriter {
        LogWriter::over(
            Box::new(Scripted(Arc::clone(script))),
            LOG_QUEUE_LINES,
            LOG_QUEUE_BYTES,
        )
    }

    /// Emit `count` lines through a layer over `writer` on the calling thread; how long it took.
    pub(super) fn emit(writer: &LogWriter, count: usize) -> Duration {
        let layer = shaped(writer.clone(), false, false);
        let started = Instant::now();
        tracing::subscriber::with_default(bare_registry().with(layer), || {
            for _ in 0..count {
                tracing::info!(target: "dch::guard", "a line");
            }
        });
        started.elapsed()
    }

    #[test]
    fn a_stalled_log_destination_does_not_delay_the_emitter() {
        // The destination takes 300 ms over each of its first ten lines. A
        // hundred events from the emitting thread return in well under one
        // such write: the emitter hands each line to the thread and goes on,
        // and the thread waits out the disk alone. Before, the line was
        // written on the emitter's own thread — the display's one thread in
        // the TUI — and a hundred events took the disk's three seconds.
        let _capture = CAPTURE_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        ensure_benign_global();
        let stalled = Arc::new(Script {
            lines: Mutex::new(Vec::new()),
            entered: AtomicBool::new(false),
            stall: Mutex::new(Some((10, Duration::from_millis(300)))),
            gate: None,
            fail: false,
        });
        let writer = over(&stalled);
        let elapsed = emit(&writer, 100);
        assert!(
            elapsed < Duration::from_millis(100),
            "a stalled destination is the thread's wait, never the emitter's: {elapsed:?}"
        );
        let (dropped, sent, _) = writer.counts();
        assert_eq!(
            (dropped, sent),
            (0, 100),
            "every line handed over, none dropped at a queue this deep"
        );
        assert!(
            wait_until(Duration::from_secs(10), || writer.counts().2 == 100),
            "the thread writes every line in the end: {:?}",
            writer.counts()
        );
        let lines = stalled
            .lines
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        assert_eq!(lines.len(), 100, "one message a line");
        assert!(
            lines.iter().all(|line| line.ends_with('\n')),
            "and every one whole: {:?}",
            lines.first()
        );
    }

    #[test]
    fn a_full_log_queue_drops_and_counts_and_still_does_not_wait() {
        // A queue eight lines deep, and the thread held inside its first
        // write by a gate: one line in its hand, eight queued. A hundred
        // events behind it, ninety-two dropped and counted, each emit still
        // microseconds. The exit's flush returns within its bound and says
        // the count once; the gate opened, the nine land. Before, a full
        // queue waited for the file.
        let _capture = CAPTURE_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        ensure_benign_global();
        let release = Arc::new(Release(Mutex::new(false), std::sync::Condvar::new()));
        let script = Arc::new(Script {
            lines: Mutex::new(Vec::new()),
            entered: AtomicBool::new(false),
            stall: Mutex::new(None),
            gate: Some(Arc::clone(&release)),
            fail: false,
        });
        let writer = LogWriter::over(Box::new(Scripted(Arc::clone(&script))), 8, LOG_QUEUE_BYTES);
        let install = TracingInstall::detached(true, None);
        install.set_log_layer_over(writer.clone(), EnvFilter::new("info"));
        let _first = emit(&writer, 1);
        assert!(
            wait_until(Duration::from_secs(5), || script
                .entered
                .load(Ordering::SeqCst)),
            "the thread has its first line in hand, held at the gate"
        );
        let releaser = {
            let release = Arc::clone(&release);
            thread::spawn(move || {
                thread::sleep(Duration::from_secs(2));
                release.open();
            })
        };
        let elapsed = emit(&writer, 100);
        assert!(
            elapsed < Duration::from_millis(100),
            "a full queue drops the line and the emitter goes on: {elapsed:?}"
        );
        assert_eq!(
            writer.counts(),
            (92, 9, 0),
            "one in the thread's hand, eight queued behind it, the other ninety-two dropped"
        );
        // The capture of the terminal line is a Unix seam; the count is
        // cleared by the saying on every platform, and read there. The clock
        // starts once the capture is held: the redirect takes a lock every
        // capture in the process shares, and a sibling test holding it is
        // not the flush's time.
        #[cfg(unix)]
        let captured = {
            let dir = tempfile::tempdir().expect("a tempdir");
            let said = dir.path().join("stderr");
            let stderr = crate::telemetry::test_support::stderr_to(&said);
            (stderr, said, dir)
        };
        let started = Instant::now();
        install.flush_log();
        let flush_took = started.elapsed();
        assert!(
            flush_took < Duration::from_secs(1),
            "the flush returns within its bound while the file is held: {flush_took:?}"
        );
        #[cfg(unix)]
        {
            let (stderr, said, _dir) = captured;
            drop(stderr);
            let text = std::fs::read_to_string(&said).expect("the terminal line's file");
            assert_eq!(
                text.matches("92 log lines dropped").count(),
                1,
                "the dropped count is said once, at the flush: {text}"
            );
        }
        assert_eq!(
            writer.counts().0,
            0,
            "and cleared, so a later flush says only what was dropped since"
        );
        releaser.join().expect("the releaser ends");
        assert!(
            wait_until(Duration::from_secs(10), || writer.counts().2 == 9),
            "the gate opened, the nine queued lines land: {:?}",
            writer.counts()
        );
    }

    #[test]
    fn one_message_per_event_whole() {
        // The layer writes an event in pieces — the message, then the
        // newline. The per-event writer gathers them and sends one message
        // when the event is over, so a line never travels in halves and two
        // threads' lines cannot interleave.
        let script = plain();
        let writer = over(&script);
        {
            let mut line = writer.make_writer();
            line.write_all(b"half ").expect("the first piece");
            line.write_all(b"a line\n").expect("the second piece");
        }
        assert!(
            wait_until(Duration::from_secs(5), || writer.counts().2 == 1),
            "one message reached the thread: {:?}",
            writer.counts()
        );
        let lines = script
            .lines
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        assert_eq!(
            *lines,
            ["half a line\n"],
            "the two pieces as one whole line"
        );
    }

    #[cfg(unix)]
    #[test]
    fn the_exit_flush_is_bounded() {
        // Fifty lines and the gate open: the flush waits for every one, and
        // they land. The gate closed: the flush returns within its bound and
        // the thread is left to finish on its own — the process leaves on
        // time, and a stalled file keeps its tail. Before, a flush could
        // wait for the file as long as the file took.
        let _capture = CAPTURE_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        ensure_benign_global();
        let open = plain();
        let writer = over(&open);
        let install = TracingInstall::detached(true, None);
        install.set_log_layer_over(writer.clone(), EnvFilter::new("info"));
        let _took = emit(&writer, 50);
        let started = Instant::now();
        install.flush_log();
        assert!(
            wait_until(Duration::from_secs(5), || writer.counts().2 == 50),
            "an open destination lands every line: {:?}",
            writer.counts()
        );
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "and the flush is back long before a bound would matter: {:?}",
            started.elapsed()
        );

        let release = Arc::new(Release(Mutex::new(false), std::sync::Condvar::new()));
        let held = Arc::new(Script {
            lines: Mutex::new(Vec::new()),
            entered: AtomicBool::new(false),
            stall: Mutex::new(None),
            gate: Some(Arc::clone(&release)),
            fail: false,
        });
        let writer = over(&held);
        install.set_log_layer_over(writer.clone(), EnvFilter::new("info"));
        let _took = emit(&writer, 50);
        let releaser = {
            let release = Arc::clone(&release);
            thread::spawn(move || {
                thread::sleep(Duration::from_secs(2));
                release.open();
            })
        };
        let started = Instant::now();
        install.flush_log();
        let flush_took = started.elapsed();
        assert!(
            flush_took < Duration::from_secs(1) && flush_took >= Duration::from_millis(200),
            "the flush gives the file its bound and no more: {flush_took:?}"
        );
        assert!(
            writer.counts().2 < 50,
            "the tail is the thread's to finish: {:?}",
            writer.counts()
        );
        releaser.join().expect("the releaser ends");
        assert!(
            wait_until(Duration::from_secs(10), || writer.counts().2 == 50),
            "and it does, once the file lets it: {:?}",
            writer.counts()
        );
    }

    #[test]
    fn the_exit_s_flush_waits_for_a_retired_writer_too() {
        // The startup writer is retired by a rebuild, five lines still
        // queued to it behind a gate; the replacement has nothing pending.
        // The exit's flush waits under its one deadline for the retired
        // writer as for the current one: the gate closed, it spends the
        // bound on it; opened, the five land before the flush returns.
        // Before, the retired writer was dropped from the flush, and the
        // exit returned at once whatever it still held.
        let _capture = CAPTURE_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        ensure_benign_global();
        let install = TracingInstall::detached(true, None);
        let release = Arc::new(Release(Mutex::new(false), std::sync::Condvar::new()));
        let retired_script = Arc::new(Script {
            lines: Mutex::new(Vec::new()),
            entered: AtomicBool::new(false),
            stall: Mutex::new(None),
            gate: Some(Arc::clone(&release)),
            fail: false,
        });
        let retired = over(&retired_script);
        install.set_log_layer_over(retired.clone(), EnvFilter::new("info"));
        let _took = emit(&retired, 5);
        install.set_log_layer_over(over(&plain()), EnvFilter::new("info"));
        let started = Instant::now();
        install.flush_log();
        let waited = started.elapsed();
        assert!(
            waited >= Duration::from_millis(200),
            "the exit waits for the retired writer's lines under its bound: {waited:?}"
        );
        assert_eq!(
            retired.counts().2,
            0,
            "the gate held them: {:?}",
            retired.counts()
        );
        release.open();
        assert!(
            wait_until(Duration::from_secs(5), || retired.counts().2 == 5),
            "and the retired writer's thread lands them once it opens: {:?}",
            retired.counts()
        );
    }

    #[test]
    fn the_forced_exit_s_close_is_made_though_no_thread_would_flush_the_log() {
        // The OS refuses the thread the forced exit would flush its log
        // on. The close is made all the same — it is the one record the
        // exit exists to write — the flush is not run, and the call
        // returns at once: no panic on the way, which would have skipped
        // the close, and no wait for a flush that never began.
        let _capture = CAPTURE_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        ensure_benign_global();
        let install = TracingInstall::detached(true, None);
        let log = install.gate_log(4);
        install.refuse_flush_thread();
        let closed = Arc::new(AtomicBool::new(false));
        let made = Arc::clone(&closed);
        let started = Instant::now();
        install.flush_log_beside(move || made.store(true, Ordering::SeqCst));
        assert!(
            closed.load(Ordering::SeqCst),
            "the close was made without the flush"
        );
        assert_eq!(install.log_flushes(), 0, "and no flush was run");
        assert_eq!(
            log.written(),
            0,
            "the lines are still at their gate: nobody waited for them"
        );
        assert!(
            started.elapsed() < Duration::from_millis(100),
            "and the call returns at once: {:?}",
            started.elapsed()
        );
        log.open();
        assert!(
            wait_until(Duration::from_secs(5), || log.written() == 4),
            "the writer's thread lands them once the gate opens: {:?}",
            log.written()
        );
    }

    #[cfg(unix)]
    #[test]
    fn the_exit_s_words_are_dropped_rather_than_said_on_the_shutdown_thread() {
        in_a_child_process(
            concat!(
                module_path!(),
                "::the_exit_s_words_are_dropped_rather_than_said_on_the_shutdown_thread"
            ),
            the_dropped_words_body,
        );
    }

    /// The check itself, run in the child [`in_a_child_process`] starts.
    #[cfg(unix)]
    fn the_dropped_words_body() {
        // The log's destination failed and the exit has its words to say;
        // the OS refuses the worker that would say them, and stderr is a
        // pipe nobody reads. The words are dropped, not said on the
        // shutdown thread: the flush returns within its bound, where a
        // synchronous write to that pipe would have held the exit for as
        // long as its reader stayed silent.
        let _capture = CAPTURE_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        ensure_benign_global();
        let install = TracingInstall::detached(true, None);
        let script = Arc::new(Script {
            lines: Mutex::new(Vec::new()),
            entered: AtomicBool::new(false),
            stall: Mutex::new(None),
            gate: None,
            fail: true,
        });
        let writer = over(&script);
        install.set_log_layer_over(writer.clone(), EnvFilter::new("info"));
        let _took = emit(&writer, 10);
        assert!(
            wait_until(Duration::from_secs(5), || writer
                .queue
                .progress
                .finished
                .load(Ordering::SeqCst)),
            "the thread leaves at the first failure, its words kept for the exit"
        );
        install.refuse_words_thread();
        let blocked = crate::telemetry::test_support::stderr_blocked();
        let started = Instant::now();
        install.flush_log();
        let waited = started.elapsed();
        drop(blocked);
        assert!(
            waited < Duration::from_millis(200),
            "no worker, no wait on the stream: the flush is back as soon as the lines' share is spent: {waited:?}"
        );
        assert_eq!(
            writer
                .queue
                .progress
                .failed
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .as_deref(),
            None,
            "and the words left the flush either way, dropped with a word at debug"
        );
    }

    #[test]
    fn the_forced_exit_s_log_flush_runs_beside_the_close_and_within_its_bound() {
        // Five lines are queued behind a gate the close alone opens, and
        // the forced exit's call is made. The close first waits, bounded,
        // for a flush of the log to be standing — raised as it enters,
        // lowered as it leaves — and only then opens the gate: a flush
        // beside the close is standing while it waits at the gate, and
        // completes the handshake; one run after the close is not standing
        // while the close waits, and one run whole before it has already
        // gone — neither completes it, where the count alone could not
        // tell the first from the last. Beside, the lines land before the
        // call returns, in a few milliseconds. The second call finds a
        // gate nobody opens: it returns within the flush's bound, the
        // lines left to the writer's thread. Before, the forced exit took
        // no flush at all, and the lines were still in the queue when the
        // process left.
        let _capture = CAPTURE_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        ensure_benign_global();
        let install = TracingInstall::detached(true, None);
        let release = Arc::new(Release(Mutex::new(false), std::sync::Condvar::new()));
        let opened = Arc::new(Script {
            lines: Mutex::new(Vec::new()),
            entered: AtomicBool::new(false),
            stall: Mutex::new(None),
            gate: Some(Arc::clone(&release)),
            fail: false,
        });
        let writer = over(&opened);
        install.set_log_layer_over(writer.clone(), EnvFilter::new("info"));
        let _took = emit(&writer, 5);
        let gate = Arc::clone(&release);
        let shook = Arc::new(AtomicBool::new(false));
        let seen = Arc::clone(&shook);
        let started = Instant::now();
        install.flush_log_beside(|| {
            // The lines' share of the bound is the longest a flush beside
            // the close could take to begin.
            seen.store(
                wait_until(
                    LOG_FLUSH_BOUND
                        .checked_sub(LOG_WORDS_SHARE)
                        .unwrap_or(LOG_FLUSH_BOUND),
                    || install.flush_active(),
                ),
                Ordering::SeqCst,
            );
            gate.open();
        });
        let beside = started.elapsed();
        assert!(
            shook.load(Ordering::SeqCst),
            "the flush had started before the close opened the gate: a flush run after the close cannot say so"
        );
        assert_eq!(
            opened
                .lines
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .len(),
            5,
            "the lines landed before the call returned: the close opened the gate the flush was waiting on"
        );
        assert!(
            beside < Duration::from_millis(100),
            "a flush beside the close is done as soon as the close lets it be, not after its share of the bound: {beside:?}"
        );

        let install = TracingInstall::detached(true, None);
        let held = Arc::new(Script {
            lines: Mutex::new(Vec::new()),
            entered: AtomicBool::new(false),
            stall: Mutex::new(None),
            gate: Some(Arc::new(Release(
                Mutex::new(false),
                std::sync::Condvar::new(),
            ))),
            fail: false,
        });
        let writer = over(&held);
        install.set_log_layer_over(writer.clone(), EnvFilter::new("info"));
        let _took = emit(&writer, 5);
        let started = Instant::now();
        install.flush_log_beside(|| {});
        let bounded = started.elapsed();
        assert!(
            bounded
                >= LOG_FLUSH_BOUND
                    .checked_sub(LOG_WORDS_SHARE)
                    .expect("the words' share is within the bound")
                && bounded < Duration::from_secs(1),
            "a gate nobody opens is given the lines' share of the bound and no more: {bounded:?}"
        );
        assert_eq!(
            writer.counts().2,
            0,
            "and the lines are the thread's to finish: {:?}",
            writer.counts()
        );
    }

    #[test]
    fn a_retired_writer_s_thread_leaves_once_its_layer_is_gone() {
        // The startup writer takes three lines, and a rebuild retires it:
        // the install keeps its counts alone, the old layer goes, and with
        // the last emitter gone the queue closes — the thread drains the
        // three and leaves, nothing parked for the rest of the run. Before,
        // the install kept the writer itself, its sender held the queue
        // open, and the thread sat waiting for the run to end.
        let _capture = CAPTURE_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        ensure_benign_global();
        let install = TracingInstall::detached(true, None);
        let script = plain();
        let writer = over(&script);
        install.set_log_layer_over(writer.clone(), EnvFilter::new("info"));
        let _took = emit(&writer, 3);
        drop(writer);
        install.set_log_layer_over(over(&plain()), EnvFilter::new("info"));
        let retired = install.retired_progress();
        assert_eq!(retired.len(), 1, "one writer retired by one rebuild");
        assert!(
            wait_until(Duration::from_secs(5), || {
                retired[0].finished.load(Ordering::SeqCst)
            }),
            "its queue closed with its layer, and its thread left: {:?}",
            (
                retired[0].sent.load(Ordering::SeqCst),
                retired[0].written.load(Ordering::SeqCst)
            )
        );
        assert_eq!(
            retired[0].written.load(Ordering::SeqCst),
            3,
            "after draining what was sent to it"
        );
        assert_eq!(
            script
                .lines
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .len(),
            3
        );
    }

    #[test]
    fn a_rebuild_does_not_wait_for_the_old_writer() {
        // The old writer stands in the slot, its destination stalls over
        // its lines, and twenty stand queued behind the one in its hand. The
        // rebuild swaps a new writer in and returns at once: the old thread
        // drains what was sent to it and leaves on its own, never joined.
        // Before, a swap could wait for the old file.
        let _capture = CAPTURE_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        ensure_benign_global();
        let install = TracingInstall::detached(true, None);
        let old_script = Arc::new(Script {
            lines: Mutex::new(Vec::new()),
            entered: AtomicBool::new(false),
            stall: Mutex::new(Some((10, Duration::from_millis(300)))),
            gate: None,
            fail: false,
        });
        let old = over(&old_script);
        install.set_log_layer_over(old.clone(), EnvFilter::new("info"));
        let _took = emit(&old, 20);
        assert!(
            wait_until(Duration::from_secs(5), || old_script
                .entered
                .load(Ordering::SeqCst)),
            "the old thread is inside its stalled destination"
        );
        let started = Instant::now();
        let new = over(&plain());
        install.set_log_layer_over(new, EnvFilter::new("info"));
        let swap_took = started.elapsed();
        assert!(
            swap_took < Duration::from_millis(50),
            "the swap returns without waiting for the old thread: {swap_took:?}"
        );
        assert_eq!(install.swaps(), 2, "the rebuild over the first swap");
        assert!(
            wait_until(Duration::from_secs(10), || old.counts().2 == 20),
            "the old thread drains its queue on its own: {:?}",
            old.counts()
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_failing_log_destination_is_said_once_and_the_log_stops() {
        // The destination fails every write. The emitter is never held by
        // it; the thread keeps the failure's words, leaves, and the lines
        // sent after that are discarded uncounted, since the log is off. The
        // words are said once at the exit's flush, where the terminal stands
        // restored — never from the thread while the run goes on, where they
        // would land in the drawing. Before, the error was the thread's
        // panic.
        let _capture = CAPTURE_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        ensure_benign_global();
        let dir = tempfile::tempdir().expect("a tempdir");
        let said = dir.path().join("stderr");
        let stderr = crate::telemetry::test_support::stderr_to(&said);
        let script = Arc::new(Script {
            lines: Mutex::new(Vec::new()),
            entered: AtomicBool::new(false),
            stall: Mutex::new(None),
            gate: None,
            fail: true,
        });
        let writer = over(&script);
        let install = TracingInstall::detached(true, None);
        install.set_log_layer_over(writer.clone(), EnvFilter::new("info"));
        let elapsed = emit(&writer, 100);
        assert!(
            elapsed < Duration::from_secs(1),
            "the emitter is not held by a failing destination: {elapsed:?}"
        );
        assert!(
            wait_until(Duration::from_secs(5), || writer
                .queue
                .progress
                .finished
                .load(Ordering::SeqCst)),
            "the thread leaves at the first failure"
        );
        drop(stderr);
        let mid_run = std::fs::read_to_string(&said).expect("the terminal line's file");
        assert!(
            !mid_run.contains("the run's log stops here"),
            "nothing is said while the run goes on — the line would land in the drawing: {mid_run}"
        );
        let said = dir.path().join("at-the-exit");
        let stderr = crate::telemetry::test_support::stderr_to(&said);
        install.flush_log();
        drop(stderr);
        let text = std::fs::read_to_string(&said).expect("the terminal line's file");
        assert_eq!(
            text.matches("the run's log stops here").count(),
            1,
            "the failure is said once, at the exit's flush, before it returns: {text}"
        );
        assert_eq!(
            writer.counts().2,
            0,
            "and nothing was written: {:?}",
            writer.counts()
        );
        assert_eq!(
            writer.counts().0,
            0,
            "the lines after the failure are discarded, not counted as dropped: {:?}",
            writer.counts()
        );
    }

    #[cfg(unix)]
    #[test]
    fn the_exit_s_words_on_a_stderr_nobody_drains_hold_the_shutdown_no_longer_than_its_bound() {
        in_a_child_process(
            concat!(
                module_path!(),
                "::the_exit_s_words_on_a_stderr_nobody_drains_hold_the_shutdown_no_longer_than_its_bound"
            ),
            the_bounded_words_body,
        );
    }

    /// The check itself, run in the child [`in_a_child_process`] starts.
    #[cfg(unix)]
    fn the_bounded_words_body() {
        // The log's destination failed, and the exit has its words to say;
        // stderr is a pipe nobody reads and nothing more fits into. The
        // words go to a worker, and the shutdown caller waits for it only
        // until the flush's own deadline: the flush returns within its bound
        // — having given the words that bound to land in, since an open
        // stderr takes them in well inside it — while the worker stays on
        // the blocked write. Before, the words were the caller's own
        // synchronous write, and a stderr under backpressure held the exit
        // for as long as its reader stayed silent.
        let _capture = CAPTURE_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        ensure_benign_global();
        let install = TracingInstall::detached(true, None);
        let script = Arc::new(Script {
            lines: Mutex::new(Vec::new()),
            entered: AtomicBool::new(false),
            stall: Mutex::new(None),
            gate: None,
            fail: true,
        });
        let writer = over(&script);
        install.set_log_layer_over(writer.clone(), EnvFilter::new("info"));
        let _took = emit(&writer, 10);
        assert!(
            wait_until(Duration::from_secs(5), || writer
                .queue
                .progress
                .finished
                .load(Ordering::SeqCst)),
            "the thread leaves at the first failure, its words kept for the exit"
        );
        let blocked = crate::telemetry::test_support::stderr_blocked();
        let started = Instant::now();
        install.flush_log();
        let waited = started.elapsed();
        assert!(
            waited >= Duration::from_millis(200) && waited < Duration::from_secs(1),
            "the caller gives the words its bound and no more, never the reader's silence: {waited:?}"
        );
        assert_eq!(
            writer
                .queue
                .progress
                .failed
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .as_deref(),
            None,
            "and the words left with the worker, not kept for a later flush"
        );
        drop(blocked);
        // An open stderr takes the words before the flush returns: the
        // caller that returns has heard them.
        let dir = tempfile::tempdir().expect("a tempdir");
        let said = dir.path().join("at-the-exit");
        let stderr = crate::telemetry::test_support::stderr_to(&said);
        let writer = over(&script);
        install.set_log_layer_over(writer.clone(), EnvFilter::new("info"));
        let _took = emit(&writer, 10);
        assert!(
            wait_until(Duration::from_secs(5), || writer
                .queue
                .progress
                .finished
                .load(Ordering::SeqCst)),
            "the second writer fails and keeps its words"
        );
        let started = Instant::now();
        install.flush_log();
        let heard = started.elapsed();
        drop(stderr);
        assert!(
            heard < Duration::from_millis(200),
            "an open stderr is heard from well inside the bound: {heard:?}"
        );
        let text = std::fs::read_to_string(&said).expect("the terminal line's file");
        assert_eq!(
            text.matches("the run's log stops here").count(),
            1,
            "the second writer's words, said before the flush returned: {text}"
        );
    }

    #[test]
    fn nothing_asked_nothing_threaded() {
        // The quiet contract: a run that asked for no log has no writer
        // thread behind its slot, before and after a `configure` at `off`.
        // A level in the configuration threads the TUI's writer — stderr is
        // the screen there, whichever sink it picked — while a headless run
        // writes stderr directly and threads nothing.
        let install = TracingInstall::detached(true, None);
        assert!(
            !install.log_threaded(),
            "no writer thread for a run that asked for none"
        );
        install.rebuild_log_layer(true, LOG_OFF);
        assert!(!install.log_threaded(), "`off` alone wakes nothing");
        assert_eq!(install.swaps(), 0, "and swaps nothing");
        install.rebuild_log_layer(false, "debug");
        assert!(
            install.log_threaded(),
            "a level in the configuration threads the TUI's writer"
        );
        assert_eq!(install.swaps(), 1, "one swap, for the configured level");
        let headless = TracingInstall::detached(false, None);
        headless.rebuild_log_layer(false, "debug");
        assert!(
            !headless.log_threaded(),
            "a headless run writes stderr directly and threads nothing"
        );
    }

    #[test]
    fn a_bare_level_names_the_workspace_and_the_engine_alone() {
        // `level = "debug"` with `RUST_LOG` unset: dch's own crates and the
        // engine log at debug, and the HTTP stack's frames do not — they
        // are `RUST_LOG`'s to ask for. Before, the bare level named every
        // target in the process, and the frames filled the file.
        let _capture = CAPTURE_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        ensure_benign_global();
        let buffer = Buffer::default();
        let layer = shaped(buffer.clone(), false, false)
            .with_filter(Directive(Arc::new(RwLock::new(own_filter("debug")))));
        tracing::subscriber::with_default(bare_registry().with(layer), || {
            tracing::debug!(target: "dch::guard", "a line from dch");
            tracing::debug!(target: "dch_loop::runner", "a line from dch_loop");
            tracing::debug!(target: "dch_tools::bash", "a line from dch_tools");
            tracing::debug!(target: "dch_tui::app", "a line from dch_tui");
            tracing::debug!(target: "loopctl::engine", "a line from loopctl");
            tracing::debug!(target: "h2", "a line from h2");
            tracing::debug!(target: "hyper", "a line from hyper");
            tracing::debug!(target: "rustls", "a line from rustls");
            tracing::debug!(target: "reqwest", "a line from reqwest");
        });
        let text = buffer.text();
        for own in OWN_TARGETS {
            assert!(
                text.contains(&format!("a line from {own}\n")),
                "{own} logs at the bare level: {text}"
            );
        }
        for other in ["h2", "hyper", "rustls", "reqwest"] {
            assert!(
                !text.contains(&format!("a line from {other}\n")),
                "and the HTTP stack does not: {text}"
            );
        }
    }

    #[test]
    fn the_level_document_names_what_a_bare_level_scopes_to() {
        // The knob's document says what a bare level names — every target
        // of the rule and where the HTTP stack's frames are left — so the
        // rule and its document cannot drift apart.
        let sample =
            std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/../../example.config"))
                .expect("example.config is readable");
        let telemetry = sample
            .split("[telemetry]")
            .nth(1)
            .expect("the telemetry table");
        let level = telemetry
            .split("# json_logs")
            .next()
            .expect("the level's paragraph");
        for target in OWN_TARGETS {
            assert!(
                level.contains(target),
                "the document names `{target}`: {level}"
            );
        }
        assert!(
            level.contains("RUST_LOG"),
            "and where the HTTP stack's frames are left: {level}"
        );
    }
}
