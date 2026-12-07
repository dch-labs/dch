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

use std::ffi::{OsStr, OsString};
use std::io::{IsTerminal as _, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, RwLock};

use tracing_subscriber::Layer as _;
use tracing_subscriber::filter::EnvFilter;
use tracing_subscriber::fmt::MakeWriter;
use tracing_subscriber::layer::Layered;
use tracing_subscriber::layer::SubscriberExt as _;
use tracing_subscriber::{Registry, fmt, reload};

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

    /// Whether this invocation hosts the TUI.
    ///
    /// Decides the log's sink: a TUI on a terminal writes its log to a
    /// file, every other case to stderr, and a layer rebuilt later must
    /// make the same choice.
    tui_mode: bool,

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

    /// How many swaps the slots have taken.
    ///
    /// Counted on every successful swap, of any slot; the tests read it
    /// as `configure`'s promise when nothing was asked for — no log, no
    /// detail — which is a count of zero here.
    swaps: AtomicUsize,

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
            EnvFilter::new(level)
        } else {
            if level != LOG_OFF {
                crate::signals::report(&format!(
                    "dch: telemetry.level = {level:?} is not a log level; logging is off for this run"
                ));
            }
            return;
        };
        let (sink, ansi) = log_sink_for(
            self.tui_mode,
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
    /// reach — a terminal, an unopenable file.
    fn rebuild_log_layer_into(&self, sink: LogSink, ansi: bool, json: bool, filter: EnvFilter) {
        self.set_log_layer(log_layer_into(sink, ansi, json), filter);
    }

    /// Replace the log slot's layer, and the directive it filters by.
    ///
    /// Nothing when nothing asks for a log, and when the rebuilt layer
    /// could not be opened — the old layer goes either way, so the slot
    /// never keeps writing a layer the run has been told is off.
    fn set_log_layer(&self, layer: Option<BoxedLayer>, directive: EnvFilter) {
        if let Ok(mut current) = self.directive.write() {
            *current = directive;
        }
        match self.log.modify(move |slot| *slot = layer) {
            Ok(()) => {
                self.swaps.fetch_add(1, Ordering::Relaxed);
            }
            Err(err) => crate::signals::report(&format!("dch: log layer not loaded: {err}")),
        }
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
        let asked = log_requested(rust_log.as_deref());
        let initial = if asked {
            let (sink, ansi) = log_sink_for(tui_mode, std::io::stderr().is_terminal(), &config_dir);
            log_layer_into(sink, ansi, false)
        } else {
            None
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
            tui_mode,
            rust_log,
            config_dir,
            swaps: AtomicUsize::new(0),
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

/// The log layer for a run over `sink`, or `None` when its file cannot be
/// opened.
///
/// The layer the binary builds for the sink the mode decided — stderr, or
/// the file a TUI on a terminal picks — with colours only on a terminal
/// stderr and the filter set on the slot by the callers, since whether
/// `RUST_LOG` or the configuration's level asks for a log is decided
/// before this. `json` switches the shape of every line. A TUI on a
/// terminal whose log file cannot be opened gets no layer
/// at all: stderr is the screen there, and a line written into the
/// drawing is the one thing the file sink exists to prevent, so the run
/// loses its log and keeps its frame. A headless run cannot meet the case
/// — it never picks the file — and keeps stderr whatever the directory.
fn log_layer_into(sink: LogSink, ansi: bool, json: bool) -> Option<BoxedLayer> {
    match sink {
        LogSink::Stderr => Some(shaped(std::io::stderr, ansi, json)),
        LogSink::File(path) => match open_log_file(&path) {
            Ok(file) => Some(shaped(file_writer(file, path), ansi, json)),
            Err(err) => {
                crate::signals::report(&log_open_failure_notice(&path, &err));
                None
            }
        },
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

/// The writer over the log file: a fresh handle per write.
///
/// A handle that cannot be cloned — a process out of descriptors — gives
/// a discarding writer, not stderr: the file was chosen because stderr is
/// the screen. The first such failure is reported, once, and the run's
/// log is lost from there rather than its frame.
fn file_writer(
    file: std::fs::File,
    path: PathBuf,
) -> impl for<'writer> MakeWriter<'writer> + Send + Sync + 'static {
    let reported = std::sync::Arc::new(AtomicBool::new(false));
    move || -> Box<dyn Write> {
        match file.try_clone() {
            Ok(clone) => Box::new(clone),
            Err(err) => {
                if !reported.swap(true, Ordering::SeqCst) {
                    crate::signals::report(&format!(
                        "cannot write the log at {}: {err} — the run's log stops here, \
                         since the terminal is the screen",
                        path.display()
                    ));
                }
                Box::new(std::io::sink())
            }
        }
    }
}

/// The log layer over `writer`: JSON lines or text, coloured only as `ansi` says.
///
/// The one place the two shapes are built, so the install and a rebuild
/// build them alike; the target is left off the line in both, since the
/// directive already names it.
fn shaped<W>(writer: W, ansi: bool, json: bool) -> BoxedLayer
where
    W: for<'writer> MakeWriter<'writer> + Send + Sync + 'static,
{
    if json {
        fmt::Layer::<Layered<OtelSlot, Registry>>::default()
            .json()
            .with_target(false)
            .with_ansi(ansi)
            .with_writer(writer)
            .boxed()
    } else {
        fmt::Layer::<Layered<OtelSlot, Registry>>::default()
            .with_target(false)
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

#[cfg(test)]
mod tests {
    use super::*;

    /// A bare registry with the exporter's empty slot standing in it, the
    /// base a log layer is typed on.
    fn bare_registry() -> Layered<OtelSlot, Registry> {
        let (slot, _handle): (OtelSlot, _) = reload::Layer::new(None);
        tracing_subscriber::registry().with(slot)
    }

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
            log_layer_into(sink, ansi, false).is_none(),
            "no layer when the file cannot be opened on a terminal"
        );
        let (sink, ansi) = log_sink_for(true, true, home.path());
        assert!(
            log_layer_into(sink, ansi, false).is_some(),
            "and one when it can"
        );
        let (sink, ansi) = log_sink_for(false, true, &blocked);
        assert!(
            matches!(sink, LogSink::Stderr),
            "a headless run never picks the file"
        );
        assert!(
            log_layer_into(sink, ansi, false).is_some(),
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
        install.set_log_layer(Some(fmt::Layer::default().boxed()), EnvFilter::new("info"));
        assert_eq!(install.layer_count(), 1, "the log slot counts too");
        install.set_log_layer(None, EnvFilter::new(LOG_OFF));
        assert_eq!(install.layer_count(), 0, "an empty set empties the slot");
        assert_eq!(install.swaps(), 5, "five swaps in all");
    }
}
