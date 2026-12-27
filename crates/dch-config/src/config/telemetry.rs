//! The `[telemetry]` section: the logging level, the output shape, and
//! the flight recorder's policy and sinks.
//!
//! [`TelemetryConfig`] names what the recorder keeps, how large its
//! buffers are, and where records go; [`SinkConfig`] is one destination,
//! tagged by `type`. The two logging fields are the frontend's; the rest
//! is the recorder's. Validation lives here too: every refusal names the
//! key and the offending value.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use crate::DchConfigError;

/// The smallest queue the recorder accepts, in records.
///
/// Below it the first burst a large tool result causes overflows the
/// queue, and the drop report becomes the run's loudest record.
const QUEUE_FLOOR: usize = 64;

/// Every spelling the `level` key takes: `off`, then the five names the
/// log filter understands, each a level the log would be written at.
///
/// Lower case, as the filter spells them and as the settings screen shows
/// them; the loader's validation and the screen's setter compare a value
/// against this list whole, through [`is_log_level`].
pub const LOG_LEVEL_NAMES: [&str; 6] = ["off", "trace", "debug", "info", "warn", "error"];

/// Whether `value` is a spelling of the `level` key the loader accepts.
///
/// The one vocabulary for the key: the loader refuses any other spelling,
/// and the settings screen refuses the same set, since a value the next
/// load would reject may never be written.
#[must_use]
pub fn is_log_level(value: &str) -> bool {
    LOG_LEVEL_NAMES.contains(&value)
}

/// The smallest field cap the recorder accepts, in bytes.
///
/// A cap under it truncates the envelope's own fields — a call id, a span
/// path — before any payload.
const MAX_FIELD_BYTES_FLOOR: usize = 256;

/// Telemetry / logging settings, in the `[telemetry]` section.
///
/// `level` and `json_logs` configure logging; every other field configures
/// the recorder, each defaulting through a named function so a field's doc
/// states its default once, `validate` refuses the values whose
/// silently-substituted behaviour would contradict the contract, and a key
/// the section does not know is refused at load, so a misspelt knob never
/// quietly takes its default.
#[derive(Debug, Clone, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct TelemetryConfig {
    /// The log level when `RUST_LOG` names none.
    ///
    /// One of `trace`, `debug`, `info`, `warn`, `error`, or `off`, the
    /// default, which asks for no log and keeps the quiet contract: with
    /// the variable unset and the level at `off`, nothing is installed and
    /// nothing prints. Any other spelling is refused at load, so a misspelling
    /// is named where the file is read rather than read as `off` at the
    /// install.
    /// `RUST_LOG`, when it is set, names the filter for the run's length and
    /// this setting only changes the log's shape. The settings screen shows
    /// and edits it.
    pub level: String,

    /// Emit structured JSON logs instead of human-readable text.
    ///
    /// When true, logs are emitted as JSON records rather than formatted text.
    /// Defaults to `false` (human-readable).
    pub json_logs: bool,

    /// How much the recorder keeps.
    ///
    /// `off` records nothing and starts no thread; each level above it
    /// records everything the one before it does. Defaults to `off`.
    #[serde(default = "default_detail")]
    pub detail: DetailConfig,

    /// The content classes a record or a field may carry.
    ///
    /// Defaults to prompts, responses, tool I/O and the environment; the
    /// raw stream deltas, the keystroke class and the wire bodies are left
    /// out until asked for by name.
    #[serde(default = "default_capture")]
    pub capture: Vec<CaptureConfig>,

    /// The longest string a field may carry, in bytes.
    ///
    /// Longer ones the recorder truncates and marks so. Defaults to 65,536.
    #[serde(default = "default_max_field_bytes")]
    pub max_field_bytes: usize,

    /// The recorder's queue depth, in records.
    ///
    /// A full queue drops the record and counts it. Defaults to 65,536.
    #[serde(default = "default_queue")]
    pub queue: usize,

    /// How often a quiet recorder flushes its sinks, in milliseconds.
    ///
    /// Defaults to 200: a `SIGKILL` loses at most this much of the run.
    #[serde(default = "default_flush_ms")]
    pub flush_ms: u64,

    /// How often the recorder emits a metrics snapshot, in seconds.
    ///
    /// 30 by default, and 1 to 3600 only: there is no off switch, since a
    /// run's end always writes one snapshot of its own.
    #[serde(default = "default_snapshot_secs")]
    pub snapshot_secs: u64,

    /// Where records go, in order.
    ///
    /// Each is a `[[telemetry.sinks]]` table tagged by `type`. Defaults to
    /// empty. An empty list with `detail` other than `off`
    /// means the default file sink — a rule the binary applies when it
    /// builds the recorder, not a validation rule: the section alone
    /// does not decide it.
    #[serde(default = "default_sinks")]
    pub sinks: Vec<SinkConfig>,
}

/// How much the recorder keeps, in nesting order.
///
/// The order is the type's order, so the comparison operators are the
/// "records at least that much" relation.
#[derive(
    Debug,
    Clone,
    Copy,
    PartialEq,
    Eq,
    PartialOrd,
    Ord,
    Default,
    serde::Deserialize,
    serde::Serialize,
)]
#[serde(rename_all = "lowercase")]
pub enum DetailConfig {
    /// Nothing: no recorder, no thread, no files.
    ///
    /// The default. A run at this level pays one branch per call site and
    /// leaves nothing behind.
    #[default]
    Off,

    /// The run's shape without its words.
    ///
    /// Run and turn boundaries, tool calls and results without their
    /// content, permission decisions, compactions, fallbacks, budget
    /// warnings, the model's stream and usage figures, and the recorder's
    /// own snapshots. The capture set is not consulted here: the turn's
    /// query, a tool call's input and a tool result's text are withheld at
    /// this level whatever `capture` lists, and their lengths and hashes
    /// stand in; the relay's `trace.event` is recorded from the `info` level
    /// up. Every kind at `Full` or `Trace` is absent here.
    Lifecycle,

    /// Lifecycle plus the run's content, the engine's spans and dch's
    /// relayed events.
    ///
    /// The turns' histories, the model's responses and coalesced deltas, the
    /// tools' input and results as the captured classes allow it, loopctl's
    /// span open and close, and the events the relay admits from `debug` up:
    /// the level `full` names.
    Full,

    /// Full, and the per-draw `tui.draw` records; nothing else is written
    /// at `trace` alone.
    ///
    /// The level is kept for the per-draw records, `tui.draw` the one kind
    /// it alone writes, and `tui.input` stays in the vocabulary with no
    /// writer. The raw stream deltas are not a record at any level: the
    /// coalesced ones are recorded at `full`.
    Trace,
}

impl std::fmt::Display for DetailConfig {
    /// Spell the level as the configuration file spells it.
    ///
    /// Read through serde, so there is one spelling: the settings screen,
    /// which renders with this, shows the word the file accepts. A level
    /// serde cannot spell is a formatting error, never an empty word.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match serde_json::to_value(self) {
            Ok(serde_json::Value::String(spelled)) => f.write_str(&spelled),
            _ => Err(std::fmt::Error),
        }
    }
}

impl std::str::FromStr for DetailConfig {
    type Err = String;

    /// Read the level from the configuration file's spelling.
    ///
    /// # Errors
    ///
    /// The unknown spelling, named, when `text` is none of the four.
    fn from_str(text: &str) -> Result<Self, Self::Err> {
        serde_json::from_value(serde_json::Value::String(text.to_owned()))
            .map_err(|_| format!("unknown detail level {text:?}"))
    }
}

/// Every capture class the loader accepts, in the example's order.
///
/// The type's own list, so a test enumerating the classes need not keep a
/// second one beside it; a class added to the enum and not here fails the
/// pin that counts them.
pub const CAPTURE_CONFIG_ALL: [CaptureConfig; 7] = [
    CaptureConfig::Prompts,
    CaptureConfig::Responses,
    CaptureConfig::ToolIo,
    CaptureConfig::Deltas,
    CaptureConfig::Input,
    CaptureConfig::Env,
    CaptureConfig::Wire,
];

/// A class of content a policy can capture.
///
/// The names are the configuration file's; the order is the type's, so a
/// set of them sorts and compares as one value.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, serde::Deserialize, serde::Serialize,
)]
#[serde(rename_all = "snake_case")]
pub enum CaptureConfig {
    /// The operator's words to the model.
    ///
    /// The prompt, the turn history, and the system prompt of a request
    /// shape: the most sensitive class on the wire, and on by default.
    Prompts,

    /// The model's text and thinking, whole or streamed.
    ///
    /// What came back — the turn's response and the two coalesced delta
    /// records — on by default, for a record of a run is a record of its
    /// answers. A delta record carries up to 4 `KiB` of the model's output,
    /// so it is withheld with this class exactly as the response is.
    Responses,

    /// What a tool was asked and what it answered.
    ///
    /// A tool call's arguments, its result, and a permission prompt's field
    /// values; on by default, and capped by the recorder so a result cannot
    /// grow without bound.
    ToolIo,

    /// The raw stream deltas, one record per delta as the provider sends
    /// them.
    ///
    /// No record is of this class: the two delta records are the coalesced
    /// ones, of the `responses` class, so a sink that lists this class
    /// captures nothing on its own. Off by default.
    Deltas,

    /// Which keys were pressed.
    ///
    /// Key codes and modifiers, never the composed text. No record is of
    /// this class in this build: the `tui.input` record is in the
    /// catalog's vocabulary with no writer, so a sink that lists this class
    /// captures nothing. Off by default, since a session's keystrokes are
    /// its operator's own.
    Input,

    /// Hostname, argv, cwd, terminal, the full configuration.
    ///
    /// On by default for the file sink, whose disk is the operator's own;
    /// an export sink's policy keeps none of the content classes unless its
    /// own `capture` lists them.
    Env,

    /// The exact request and response bodies, as they left and arrived.
    ///
    /// Off by default at every detail, and listed by no default: a wire
    /// body carries the prompt by definition, so the class is the
    /// operator's explicit opt-in to full bodies — a wire session is large,
    /// and the caps to raise are `max_field_bytes` and `max_session_mb`.
    Wire,
}

/// One `[[telemetry.sinks]]` entry: a destination, tagged by `type`.
///
/// A `file` sink writes under the operator's own disk. An `http` sink, an
/// `otlp` sink and a `langfuse` sink are built in the binary's default
/// build — its `telemetry-http`, `telemetry-otel` and `telemetry-langfuse`
/// features — and skipped with a notice in a build without them; the
/// Langfuse sink's keys are read from the environment at startup, never
/// from the file. A key a sink table does not know is refused at load, as
/// in the section.
#[derive(Debug, Clone, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
#[serde(tag = "type", rename_all = "lowercase", deny_unknown_fields)]
pub enum SinkConfig {
    /// One JSONL file per session under a telemetry directory.
    ///
    /// Private to the operator's own disk, and at most one per
    /// configuration: two would write every record twice.
    File {
        /// The telemetry directory, as an absolute path.
        ///
        /// A relative one is refused, and `~` is not expanded, so a home
        /// directory must be spelled out. Unset means `<config dir>/telemetry`.
        ///
        /// The directory is the recorder's own: the retention prunes the
        /// session directories under it, so it must be one no other tool
        /// fills — a directory of another tool's that happens to be named
        /// like a session is left alone, but the root is no place to share.
        #[serde(default)]
        dir: Option<PathBuf>,

        /// The size a file is rotated at, in mebibytes.
        ///
        /// 64 by default: large enough that a typical session stays in one
        /// file, small enough that one part opens quickly. Where the
        /// telemetry directory's file system cannot publish a rotated part
        /// — it has no hard links — rotation stays off for the run and the
        /// start says so: the session file grows past this size, and
        /// nothing is lost.
        #[serde(default = "default_rotate_mb")]
        rotate_mb: u64,

        /// How many session directories the retention keeps.
        ///
        /// 50 by default, the newest by modification time; the live session is
        /// spared whatever its age, and a staging directory under `pending/`
        /// that nothing has written to for a day is removed.
        #[serde(default = "default_keep_sessions")]
        keep_sessions: usize,

        /// A session's byte cap, in mebibytes, past which content stops.
        ///
        /// 256 by default; once the session's file has grown past it,
        /// content-bearing records are refused and counted while metadata keeps
        /// flowing, so the session's shape survives even when its bulk does not.
        /// A resumed session's earlier bytes count against it.
        #[serde(default = "default_max_session_mb")]
        max_session_mb: u64,
    },

    /// Records batched and posted to a URL.
    ///
    /// Built in the binary's default build — its `telemetry-http` feature —
    /// and skipped with a notice in a build without it. Its keys are
    /// validated at load: the scheme, the figures' ranges, the header
    /// mapping.
    Http {
        /// The endpoint, with an `http://` or `https://` scheme.
        ///
        /// The scheme is checked at load; whether the collector answers is
        /// found at the first post.
        url: String,

        /// A header name to the environment variable that holds its value.
        ///
        /// Checked at load for an empty side. The value itself never enters
        /// the configuration or any file, so a token is never written down;
        /// a name or a value HTTP cannot carry skips the sink when it is
        /// built, named by the header alone.
        #[serde(default)]
        headers_env: BTreeMap<String, String>,

        /// Records per batch.
        ///
        /// 500 by default; checked at load to be between 1 and 10000.
        #[serde(default = "default_batch_records")]
        batch_records: usize,

        /// Seconds between batches.
        ///
        /// 5 by default; checked at load to be between 1 and 300.
        #[serde(default = "default_batch_secs")]
        batch_secs: u64,

        /// Seconds a request may take.
        ///
        /// 10 by default; checked at load to be between 1 and 120.
        #[serde(default = "default_timeout_secs")]
        timeout_secs: u64,

        /// The content classes the sink exports, narrowing the global
        /// policy.
        ///
        /// A class leaves only when the global `capture` lists it too; an
        /// empty list is metadata only.
        #[serde(default)]
        capture: Vec<CaptureConfig>,
    },

    /// The run as a trace and as metrics over OTLP.
    ///
    /// Built in the binary's default build, its `telemetry-otel` feature,
    /// and skipped with a notice in a build without it. A `grpc` transport
    /// additionally needs the `telemetry-otel-grpc` feature. A table that
    /// configures a header is refused until the exporter can carry one: the
    /// notice says so at startup.
    Otlp {
        /// The collector's base URL.
        ///
        /// With an `http://` or `https://` scheme, checked at load;
        /// `http://localhost:4318` by default.
        #[serde(default = "default_otlp_endpoint")]
        endpoint: String,

        /// The transport to the collector.
        ///
        /// `http` by default; `grpc` is accepted at load and built only in
        /// a build with the `telemetry-otel-grpc` feature, refused with a
        /// notice in one without.
        #[serde(default = "default_protocol")]
        protocol: ProtocolConfig,

        /// How run and subsystem metrics reach the collector.
        ///
        /// One of [`MetricsModeConfig`]'s three settings, `pipeline` by
        /// default.
        #[serde(default = "default_metrics_mode")]
        metrics: MetricsModeConfig,

        /// The service name the resource carries.
        ///
        /// The identity a collector groups the run's traces under, so a
        /// dashboard can be saved against it; `dch` by default.
        #[serde(default = "default_service_name")]
        service_name: String,

        /// Whether the table also carries the host's log events, as a second
        /// OTLP signal beside its traces.
        ///
        /// `off` by default: the table exports spans and metrics alone, and a
        /// build with the `telemetry-otel-logs` feature adds nothing to it
        /// unasked. `on` sends the admitted `tracing` events as OTLP logs to
        /// the same collector, under the same endpoint, headers and transport
        /// checks; a build without the feature skips the signal with a notice.
        #[serde(default)]
        logs: LogsConfig,

        /// A header name to the environment variable that holds its value.
        ///
        /// Checked at load as the HTTP sink's is, for an empty side.
        #[serde(default)]
        headers_env: BTreeMap<String, String>,

        /// The content classes the exporter may carry.
        ///
        /// Narrowing the global policy: a class leaves only when the global
        /// `capture` lists it too and the detail is `full`. Empty is
        /// metadata only.
        ///
        /// The list also narrows the process-wide prompt switch, which every
        /// emitter that shares a `tracing` event with the plain log reads:
        /// with `prompts` left out here, the request shape's system prompt
        /// and the engine's turn-span `query` are withheld for every sink of
        /// the run, the local file's records included.
        #[serde(default)]
        capture: Vec<CaptureConfig>,
    },

    /// The run as a Langfuse trace, with its scores: over the batch-ingest
    /// API, or — at `traces = "otel"` — carried by the `otlp` sink, with
    /// this sink posting the scores to the scores API.
    ///
    /// Built in the binary's default build, its `telemetry-langfuse`
    /// feature, and skipped with a notice in a build without it. The keys
    /// never enter the file: `LANGFUSE_PUBLIC_KEY` and `LANGFUSE_SECRET_KEY`
    /// are read from the environment at startup, and a missing one skips
    /// the sink with a notice naming the variable. The batch-ingest API is
    /// deprecated in Langfuse's documentation in favour of OTLP; the
    /// `otlp` sink is the forward path, and this one stays for what only
    /// the native route gives — the session and its scores in Langfuse's
    /// own model.
    Langfuse {
        /// The Langfuse host, with an `http://` or `https://` scheme, when
        /// the table names one.
        ///
        /// A host named here wins over everything. Omitted, the sink takes
        /// `LANGFUSE_HOST` from the environment, and then the public cloud
        /// host — the order Langfuse's own SDK reads them in.
        #[serde(default)]
        host: Option<String>,

        /// Which route carries a run's trace: `ingest`, the default, or
        /// `otel`.
        ///
        /// `otel` hands the trace to the `otlp` sink — pointed at the
        /// instance's `/api/public/otel`, its headers carrying the Basic
        /// auth pair and `x-langfuse-ingestion-version: 4` — and leaves
        /// this sink the scores, each posted to the scores API under the
        /// trace's `OpenTelemetry` id. The route a v4 instance in its default
        /// `events_only` write mode is served whole on; without an `otlp`
        /// sink beside it every run falls back to `ingest`.
        #[serde(default)]
        traces: LangfuseTracesConfig,
    },
}

/// The `langfuse` sink's `traces` knob: which route carries a run's trace.
///
/// `ingest` is the default and `otel` is accepted at load; the binary maps
/// each onto the exporter's own route, and any other spelling is refused
/// at load, as a misspelt value anywhere in the section is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "lowercase")]
pub enum LangfuseTracesConfig {
    /// This build's own envelopes over the batch-ingest API, the default.
    ///
    /// The sink speaks to Langfuse directly and carries the whole trace
    /// itself, scores included.
    #[default]
    Ingest,

    /// The `otlp` sink carries the trace.
    ///
    /// The `langfuse` sink sends the scores and nothing else, posted
    /// under the trace the `otlp` sink exported.
    Otel,
}

/// The OTLP sink's transport.
///
/// HTTP is the default and gRPC is accepted at load; the binary builds the
/// one the table names where its feature stands, and refuses `grpc` with a
/// notice where it does not.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "lowercase")]
pub enum ProtocolConfig {
    /// OTLP over HTTP, the default.
    ///
    /// The spelling a table gets when it names no protocol.
    #[default]
    Http,

    /// OTLP over gRPC.
    ///
    /// Accepted at load like `http`; built only in a build with the
    /// `telemetry-otel-grpc` feature, and refused with a notice in one
    /// without it.
    Grpc,
}

/// The `otlp` sink's `logs` knob: whether the table also carries the host's
/// log events.
///
/// `off` is the default and `on` is accepted at load; the binary builds the
/// logs pipeline only for `on`, and only in a build with the
/// `telemetry-otel-logs` feature, refusing it with a notice in one without.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "lowercase")]
pub enum LogsConfig {
    /// Spans and metrics alone, the default.
    ///
    /// The spelling a table gets when it names no `logs`.
    #[default]
    Off,

    /// The host's log events as a second OTLP signal.
    ///
    /// Admitted as the traces are, to the same collector and under the same
    /// transport checks.
    On,
}

/// How run and subsystem metrics reach the collector.
///
/// Three settings with one default; each names a little less export
/// traffic for a little less detail.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum MetricsModeConfig {
    /// No metrics export.
    ///
    /// The trace alone, the counters staying in the process.
    Off,

    /// The metrics stamped onto spans instead of a metric pipeline.
    ///
    /// The numbers ride the spans the trace already carries.
    SpanAttributes,

    /// A metric pipeline beside the stamping, the default.
    ///
    /// Counters, gauges and histograms on their own schedule, and the
    /// rollup on the spans too.
    #[default]
    Pipeline,
}

fn default_detail() -> DetailConfig {
    DetailConfig::Off
}

fn default_capture() -> Vec<CaptureConfig> {
    vec![
        CaptureConfig::Prompts,
        CaptureConfig::Responses,
        CaptureConfig::ToolIo,
        CaptureConfig::Env,
    ]
}

fn default_max_field_bytes() -> usize {
    65_536
}

fn default_queue() -> usize {
    65_536
}

fn default_flush_ms() -> u64 {
    200
}

fn default_snapshot_secs() -> u64 {
    30
}

fn default_sinks() -> Vec<SinkConfig> {
    Vec::new()
}

fn default_rotate_mb() -> u64 {
    64
}

fn default_keep_sessions() -> usize {
    50
}

fn default_max_session_mb() -> u64 {
    256
}

fn default_batch_records() -> usize {
    500
}

fn default_batch_secs() -> u64 {
    5
}

fn default_timeout_secs() -> u64 {
    10
}

fn default_otlp_endpoint() -> String {
    "http://localhost:4318".to_string()
}

fn default_protocol() -> ProtocolConfig {
    ProtocolConfig::Http
}

fn default_metrics_mode() -> MetricsModeConfig {
    MetricsModeConfig::Pipeline
}

fn default_service_name() -> String {
    "dch".to_string()
}

impl Default for TelemetryConfig {
    /// The section as a file that omits it gets it: logging off and
    /// human-readable when on, the recorder off, and every recorder figure
    /// at its named default.
    ///
    /// Each field's default comes from the same function serde reads it
    /// from, so a section that names some keys and omits others agrees with
    /// one that names none.
    fn default() -> Self {
        Self {
            level: "off".to_string(),
            json_logs: false,
            detail: default_detail(),
            capture: default_capture(),
            max_field_bytes: default_max_field_bytes(),
            queue: default_queue(),
            flush_ms: default_flush_ms(),
            snapshot_secs: default_snapshot_secs(),
            sinks: default_sinks(),
        }
    }
}

impl TelemetryConfig {
    /// Refuse the values that would silently contradict the contract.
    ///
    /// A value the loader would otherwise substitute silently — a floor
    /// under a buffer, a timer out of its range — is named here instead.
    /// Runs from the configuration's own validation after the runner's
    /// checks, so every route a file takes to reach the recorder passes
    /// through it. Each message names the key and the
    /// offending value, then the reason in one clause.
    ///
    /// # Errors
    ///
    /// [`DchConfigError::Invalid`] for a `level` that is neither `off` nor
    /// a log level, for a buffer below its floor or a timer outside its
    /// range, for two file sinks, a file sink whose directory is not
    /// absolute or whose sizes are at zero, for an export sink whose
    /// address has no URL scheme, and for an empty name or value in any
    /// `headers_env`.
    pub fn validate(&self) -> Result<(), DchConfigError> {
        self.validate_level()?;
        self.validate_buffers()?;
        self.validate_sinks()
    }

    /// The log level, by name.
    ///
    /// `off` or one of the five level names, by [`is_log_level`]. The one
    /// key a misspelling of which would not fail a run but change it — the
    /// install reads a level it does not know as `off` — so it is refused
    /// here, by name, where the file is read.
    ///
    /// # Errors
    ///
    /// [`DchConfigError::Invalid`] naming the level and the spellings taken.
    fn validate_level(&self) -> Result<(), DchConfigError> {
        if is_log_level(&self.level) {
            return Ok(());
        }
        Err(DchConfigError::Invalid(format!(
            "level = {:?} is not a log level: one of trace, debug, info, warn, error, or off \
             — any other spelling would be read as a default level nobody asked for",
            self.level
        )))
    }

    /// The recorder's own sizes and timers.
    ///
    /// # Errors
    ///
    /// [`DchConfigError::Invalid`] naming the buffer or timer at fault.
    fn validate_buffers(&self) -> Result<(), DchConfigError> {
        if self.queue < QUEUE_FLOOR {
            return Err(DchConfigError::Invalid(format!(
                "queue = {} is below the {QUEUE_FLOOR}-record floor: a smaller queue drops \
                 records at the first burst a large tool result causes, and the drop report \
                 becomes the run's loudest record",
                self.queue
            )));
        }
        if !(10..=60_000).contains(&self.flush_ms) {
            return Err(DchConfigError::Invalid(format!(
                "flush_ms = {} must be between 10 and 60000: a shorter interval flushes \
                 before a batch gathers, a longer one leaves a kill more than a minute \
                 of records to lose",
                self.flush_ms
            )));
        }
        if !(1..=3_600).contains(&self.snapshot_secs) {
            return Err(DchConfigError::Invalid(format!(
                "snapshot_secs = {} must be between 1 and 3600: a shorter interval makes \
                 the snapshot the noisiest record of a quiet run, a longer one never fires \
                 in a session",
                self.snapshot_secs
            )));
        }
        if self.max_field_bytes < MAX_FIELD_BYTES_FLOOR {
            return Err(DchConfigError::Invalid(format!(
                "max_field_bytes = {} is below the {MAX_FIELD_BYTES_FLOOR}-byte floor: a cap \
                 that small truncates the envelope's own fields before any payload",
                self.max_field_bytes
            )));
        }
        Ok(())
    }

    /// Every sink, each by its type.
    ///
    /// # Errors
    ///
    /// [`DchConfigError::Invalid`] for a second file sink, a file sink
    /// directory that is not absolute, a size a file sink cannot work
    /// with, an export address without a URL scheme, a batching or
    /// timeout figure outside its range, or an empty `headers_env` entry.
    fn validate_sinks(&self) -> Result<(), DchConfigError> {
        let mut file_sinks = 0_usize;
        for sink in &self.sinks {
            match sink {
                SinkConfig::File {
                    dir,
                    rotate_mb,
                    keep_sessions,
                    max_session_mb,
                } => {
                    file_sinks = file_sinks.saturating_add(1);
                    if file_sinks > 1 {
                        return Err(DchConfigError::Invalid(format!(
                            "telemetry.sinks lists {file_sinks} file sinks; at most one: a \
                             second would write every record twice"
                        )));
                    }
                    require_absolute_dir(dir.as_deref())?;
                    validate_file_sizes(*rotate_mb, *keep_sessions, *max_session_mb)?;
                }
                SinkConfig::Http {
                    url,
                    headers_env,
                    batch_records,
                    batch_secs,
                    timeout_secs,
                    ..
                } => validate_http_sink(
                    url,
                    headers_env,
                    *batch_records,
                    *batch_secs,
                    *timeout_secs,
                )?,
                SinkConfig::Otlp {
                    endpoint,
                    headers_env,
                    ..
                } => {
                    require_url_scheme(endpoint, "the otlp sink's endpoint")?;
                    validate_headers_env(headers_env)?;
                }
                SinkConfig::Langfuse { host, .. } => {
                    if let Some(host) = host {
                        require_url_scheme(host, "the langfuse sink's host")?;
                    }
                }
            }
        }
        Ok(())
    }
}

/// A file sink's directory, when it names one.
///
/// # Errors
///
/// [`DchConfigError::Invalid`] for a path that is not absolute: a
/// relative directory would follow the launch directory, and a `~` is
/// not expanded.
fn require_absolute_dir(dir: Option<&Path>) -> Result<(), DchConfigError> {
    let Some(dir) = dir else {
        return Ok(());
    };
    if dir.is_absolute() {
        return Ok(());
    }
    Err(DchConfigError::Invalid(format!(
        "dir = \"{}\" is not an absolute path: a relative directory would follow the \
         launch directory, and `~` is not expanded",
        dir.display()
    )))
}

/// A file sink's three sizes.
///
/// # Errors
///
/// [`DchConfigError::Invalid`] naming a size at zero or below: each
/// would make the sink rotate after every record, delete every session,
/// or refuse every content record.
fn validate_file_sizes(
    rotate_mb: u64,
    keep_sessions: usize,
    max_session_mb: u64,
) -> Result<(), DchConfigError> {
    if rotate_mb == 0 {
        return Err(DchConfigError::Invalid(
            "rotate_mb = 0 is below the 1-mebibyte floor: a zero size would rotate the \
             file after every record"
                .to_string(),
        ));
    }
    if keep_sessions == 0 {
        return Err(DchConfigError::Invalid(
            "keep_sessions = 0 would delete every session at the first rekey: the \
             retention keeps the newest sessions by this count"
                .to_string(),
        ));
    }
    if max_session_mb == 0 {
        return Err(DchConfigError::Invalid(
            "max_session_mb = 0 would refuse every content record: the cap is what a \
             session may write before its content stops"
                .to_string(),
        ));
    }
    Ok(())
}

/// The HTTP sink's address, batching and timeout.
///
/// # Errors
///
/// [`DchConfigError::Invalid`] for a URL without a scheme, a batching or
/// timeout figure outside its range, or an empty `headers_env` entry.
fn validate_http_sink(
    url: &str,
    headers_env: &BTreeMap<String, String>,
    batch_records: usize,
    batch_secs: u64,
    timeout_secs: u64,
) -> Result<(), DchConfigError> {
    require_url_scheme(url, "the http sink's url")?;
    if !(1..=10_000).contains(&batch_records) {
        return Err(DchConfigError::Invalid(format!(
            "batch_records = {batch_records} must be between 1 and 10000: a larger batch \
             would be a request no collector accepts, a smaller one a request per record"
        )));
    }
    if !(1..=300).contains(&batch_secs) {
        return Err(DchConfigError::Invalid(format!(
            "batch_secs = {batch_secs} must be between 1 and 300: a longer wait leaves \
             records in memory through a crash, a shorter one is the interval above"
        )));
    }
    if !(1..=120).contains(&timeout_secs) {
        return Err(DchConfigError::Invalid(format!(
            "timeout_secs = {timeout_secs} must be between 1 and 120: the sink must give \
             up on a collector before the next batch is due"
        )));
    }
    validate_headers_env(headers_env)
}

/// Whether `address` carries an `http://` or `https://` scheme.
///
/// A bare host is refused by name, as `what` says: the sink's own word
/// for its address.
///
/// # Errors
///
/// [`DchConfigError::Invalid`] naming the setting otherwise — never the
/// address, which may carry a credential in its userinfo or its query and
/// reaches the terminal through the error's text unscrubbed.
fn require_url_scheme(address: &str, what: &str) -> Result<(), DchConfigError> {
    if address.starts_with("http://") || address.starts_with("https://") {
        return Ok(());
    }
    Err(DchConfigError::Invalid(format!(
        "{what} must start with http:// or https://"
    )))
}

/// Require `https://` for `address`, or `http://` on a loopback host with no proxy configured.
///
/// For an address a credential travels to — the Langfuse sink sends its
/// public and secret keys to its host on every route — cleartext reaches
/// only the operator's own machine, and only when nothing stands between:
/// the sink's client is the exporter's own and honors the environment's
/// proxies, so an `http://` loopback host behind a configured forward proxy
/// would hand the keys to that proxy in the clear, and nothing on this side
/// can make the client connect directly. With no proxy variable in the
/// environment the connection is direct by construction, and the loopback
/// exception holds; with one, the host must be `https://`, which a proxy
/// carries encrypted — unless the bypass list names the host, in which case
/// the client connects directly and nothing stands between. The address is
/// parsed the way the client will parse
/// it, so a scheme prefix alone proves nothing: a URL without a host, or
/// malformed — an unclosed `IPv6` bracket — is refused by name, as `what`
/// says, never echoed. Applied where the sink's host is validated wherever
/// it comes from — the table, `LANGFUSE_HOST`, or the exporter's build for
/// an endpoint a credential rides. The proxy question is read from the
/// environment here and nowhere else in the rule, for the address's own
/// host (`proxy_configured_for_with`); `require_secure_url_with` is the same
/// rule with the answer supplied, and [`require_secure_url_from`] the same
/// rule with the environment read through a lookup the caller names.
///
/// # Errors
///
/// [`DchConfigError::Invalid`] naming the setting otherwise — never the
/// address, which may carry a credential in its userinfo or its query and
/// reaches the terminal through the error's text unscrubbed.
pub fn require_secure_url(address: &str, what: &str) -> Result<(), DchConfigError> {
    require_secure_url_from(address, what, |name| std::env::var_os(name))
}

/// [`require_secure_url`] with the environment read through a lookup the caller names.
///
/// The rule apart from its one read of the process environment, so a test
/// can answer the proxy variables and the bypass list for a host without
/// touching the process it shares: the proxy question is asked for the
/// address's own host, and an address the parser cannot read is refused as
/// the rule refuses it.
///
/// # Errors
///
/// As [`require_secure_url`].
pub fn require_secure_url_from(
    address: &str,
    what: &str,
    lookup: impl Fn(&str) -> Option<std::ffi::OsString>,
) -> Result<(), DchConfigError> {
    let Some(host) = url::Url::parse(address).ok().and_then(|parsed| {
        parsed
            .host_str()
            .filter(|host| !host.is_empty())
            .map(str::to_owned)
    }) else {
        return require_secure_url_with(address, what, false);
    };
    require_secure_url_with(address, what, proxy_configured_for_with(&host, lookup))
}

/// [`require_secure_url`] with the proxy question answered by the caller.
///
/// The rule apart from its one reading of the environment, so a test can
/// judge both answers without touching the process's variables.
///
/// # Errors
///
/// As [`require_secure_url`].
pub fn require_secure_url_with(
    address: &str,
    what: &str,
    proxy_configured: bool,
) -> Result<(), DchConfigError> {
    let refusal =
        || DchConfigError::Invalid(format!("{what} must be an https:// URL naming a host"));
    let parsed = url::Url::parse(address).map_err(|_| refusal())?;
    let Some(host) = parsed.host_str().filter(|host| !host.is_empty()) else {
        return Err(refusal());
    };
    match parsed.scheme() {
        "https" => Ok(()),
        "http" if is_loopback_host(host) && !proxy_configured => Ok(()),
        "http" if is_loopback_host(host) => Err(DchConfigError::Invalid(format!(
            "{what} must be https:// — cleartext to a loopback host is refused while a proxy is \
             configured in the environment"
        ))),
        _ => Err(refusal()),
    }
}

/// Whether the environment names a proxy the sink's client would honor.
///
/// The six variables `reqwest` reads for its environment proxy — any of
/// them set to anything stands between the client and its host — and
/// nothing else: the one `reqwest` this workspace links is built without
/// its system-proxy support, every declaration of it naming
/// `default-features = false`, so no proxy configured in a platform's own
/// settings reaches the client behind this list's back. Should that ever
/// change, a system proxy on macOS or Windows would stand between the
/// client and its host with none of these variables set, and the list
/// would have to grow or the cleartext loopback exception go.
/// Whether a proxy stands between the client and `host`, read through a lookup the caller names.
///
/// The rule apart from its one read of the process environment, so a test
/// can answer for a variable the test never sets on the process it shares:
/// any of the six names set to a non-empty value stands between the client
/// and its host — an empty value names no proxy — unless the bypass list
/// names that host, which leaves the connection direct.
fn proxy_configured_for_with(
    host: &str,
    lookup: impl Fn(&str) -> Option<std::ffi::OsString>,
) -> bool {
    proxy_configured_from(|name| lookup(name)) && !no_proxy_bypasses(host, lookup)
}

/// Whether a proxy variable stands between the client and any host at all.
///
/// Any of the six names set to a non-empty value; the bypass list is not
/// consulted here, since it is read for one host at a time by
/// [`proxy_configured_for_with`].
fn proxy_configured_from(lookup: impl Fn(&str) -> Option<std::ffi::OsString>) -> bool {
    [
        "HTTP_PROXY",
        "http_proxy",
        "HTTPS_PROXY",
        "https_proxy",
        "ALL_PROXY",
        "all_proxy",
    ]
    .iter()
    .any(|name| lookup(name).is_some_and(|value| !value.is_empty()))
}

/// Whether `host`, as the URL parser spells it, names the operator's own machine.
///
/// `localhost` by spelling, `127.0.0.0/8` and `::1` by the address's own
/// answer; the parser hands `IPv6` hosts bracketed, and the brackets are not
/// the name.
fn is_loopback_host(host: &str) -> bool {
    let unbracketed = host
        .strip_prefix('[')
        .and_then(|rest| rest.strip_suffix(']'))
        .unwrap_or(host);
    unbracketed.eq_ignore_ascii_case("localhost")
        || unbracketed
            .parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_loopback())
}

/// Whether the environment's bypass list names `host`.
///
/// `NO_PROXY`, either case, as the exporter's client reads it: comma-separated
/// entries, each filed as an address — an IP, or a network in CIDR spelling —
/// or, whatever else it spells, as a domain. A host that is an IP literal is
/// matched against the addresses alone, where `*` never arrives: the client
/// sends `127.0.0.1` and `::1` through the proxy under `NO_PROXY=*`, and the
/// rule must call no connection direct that the client would not. A hostname
/// is matched as the client's domain matcher does — `*`, the entry itself, a
/// leading-dot entry naming the domain and its subdomains, and a plain
/// entry's subdomains — so the rule and the client part on no host.
fn no_proxy_bypasses(host: &str, lookup: impl Fn(&str) -> Option<std::ffi::OsString>) -> bool {
    let Some(list) = lookup("NO_PROXY").or_else(|| lookup("no_proxy")) else {
        return false;
    };
    let host = host.trim_start_matches('[').trim_end_matches(']');
    let list = list.to_string_lossy();
    let entries: Vec<&str> = list
        .split(',')
        .map(str::trim)
        .filter(|entry| !entry.is_empty())
        .collect();
    match host.parse::<std::net::IpAddr>() {
        Ok(ip) => entries.iter().any(|entry| address_entry_covers(entry, ip)),
        Err(_) => entries.iter().any(|entry| domain_entry_names(entry, host)),
    }
}

/// Whether `entry` is an address entry covering `ip`.
///
/// The address itself by name, or a network in CIDR spelling whose prefix
/// covers it; an entry spelling anything else names no address, whatever the
/// client would make of it as a domain.
fn address_entry_covers(entry: &str, ip: std::net::IpAddr) -> bool {
    if entry
        .parse::<std::net::IpAddr>()
        .is_ok_and(|address| address == ip)
    {
        return true;
    }
    let Some((network, prefix)) = entry.split_once('/') else {
        return false;
    };
    let Ok(prefix) = prefix.parse::<u32>() else {
        return false;
    };
    match (network.parse::<std::net::IpAddr>(), ip) {
        (Ok(std::net::IpAddr::V4(network)), std::net::IpAddr::V4(ip)) => {
            network_covers(u32::from(network).into(), u32::from(ip).into(), prefix, 32)
        }
        (Ok(std::net::IpAddr::V6(network)), std::net::IpAddr::V6(ip)) => {
            network_covers(network.into(), ip.into(), prefix, 128)
        }
        _ => false,
    }
}

/// Whether the `bits`-wide network `network`/`prefix` covers `ip`.
///
/// Both addresses are the network's own width — 32 for `IPv4`, 128 for `IPv6` —
/// and the prefix's mask is applied to each before they are compared; a
/// prefix past the width names no network, and a zero prefix is every
/// address of the family.
fn network_covers(network: u128, ip: u128, prefix: u32, bits: u32) -> bool {
    if prefix > bits {
        return false;
    }
    let full = u128::MAX >> 128u32.saturating_sub(bits);
    let mask = match prefix {
        0 => 0,
        prefix if prefix == bits => full,
        prefix => full ^ (full >> prefix),
    };
    network & mask == ip & mask
}

/// Whether `entry` is a domain entry naming `host`, as the client's matcher spells it.
///
/// The client's own rules, read in its matcher: `*` names every hostname,
/// an entry names the host itself, a leading-dot entry names the domain and
/// its subdomains, and a plain entry names its subdomains as well — the
/// suffix must end a label, so `internal` names `collector.internal` and
/// never `internal.example`. Case never matters on either side.
fn domain_entry_names(entry: &str, host: &str) -> bool {
    let host = host.to_ascii_lowercase();
    let entry = entry.to_ascii_lowercase();
    if entry == "*" || entry == host || entry.strip_prefix('.').is_some_and(|domain| domain == host)
    {
        return true;
    }
    let at = host.len().saturating_sub(entry.len());
    host.get(at..).is_some_and(|tail| tail == entry)
        && (entry.starts_with('.') || host.as_bytes().get(at.saturating_sub(1)) == Some(&b'.'))
}

/// Whether a header's name is one a credential rides.
///
/// `Authorization` in any spelling — the Langfuse Basic credential the
/// `traces = "otel"` recipe hands the OTLP sink rides it — and the
/// `api-key` spellings collectors take beside it. Judged by name alone,
/// before any value is read: the exporter's builder reads it once a value
/// rides the header and judges the endpoint by the rule a credential's host
/// is ([`require_secure_url`]); a header set naming none of them keeps the
/// scheme check the loader made, since nothing authenticated rides it.
#[must_use]
pub fn is_credential_header(name: &str) -> bool {
    [
        "authorization",
        "proxy-authorization",
        "x-api-key",
        "api-key",
    ]
    .iter()
    .any(|credential| name.eq_ignore_ascii_case(credential))
}

/// Every `headers_env` entry of a sink, neither side empty.
///
/// A header name mapped to the environment variable that holds its value;
/// an empty name or an empty variable name is a mapping nothing can use.
///
/// # Errors
///
/// [`DchConfigError::Invalid`] naming the empty side.
fn validate_headers_env(headers_env: &BTreeMap<String, String>) -> Result<(), DchConfigError> {
    for (name, value) in headers_env {
        if name.is_empty() || value.is_empty() {
            return Err(DchConfigError::Invalid(format!(
                "headers_env maps a header name to an environment variable name; \
                 {name:?} = {value:?} is empty"
            )));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::DchConfig;

    fn load(section: &str) -> Result<DchConfig, crate::DchConfigError> {
        DchConfig::from_toml_str(section)
    }

    /// The refusal's message with the error's `invalid config: ` prefix
    /// taken off, so a pin asserts on the message body the table names.
    fn refusal(section: &str) -> String {
        let text = load(section)
            .expect_err("the section is refused")
            .to_string();
        text.strip_prefix("invalid config: ")
            .unwrap_or(&text)
            .to_string()
    }

    /// A `[telemetry]` section naming one sink of every type, with the
    /// knobs off their defaults.
    const FOUR_SINKS: &str = r#"
[telemetry]
detail = "full"
capture = ["prompts", "tool_io"]

[[telemetry.sinks]]
type = "file"
dir = "/home/you/.dch/telemetry"

[[telemetry.sinks]]
type = "http"
url = "https://logs.example.internal/dch/v1/events"
headers_env = { Authorization = "DCH_TELEMETRY_TOKEN" }

[[telemetry.sinks]]
type = "otlp"
protocol = "grpc"
metrics = "span_attributes"
service_name = "my-agent"

[[telemetry.sinks]]
type = "langfuse"
host = "https://us.cloud.langfuse.com"
"#;

    #[test]
    fn a_telemetry_section_with_each_sink_type_parses() {
        let config = load(FOUR_SINKS).expect("every sink type parses");
        let telemetry = &config.telemetry;
        assert_eq!(
            telemetry.detail,
            DetailConfig::Full,
            "the detail is carried"
        );
        assert_eq!(
            telemetry.capture,
            vec![CaptureConfig::Prompts, CaptureConfig::ToolIo],
            "the classes as listed"
        );
        let SinkConfig::File {
            dir,
            rotate_mb,
            keep_sessions,
            max_session_mb,
        } = &telemetry.sinks[0]
        else {
            panic!("the first sink is the file sink");
        };
        assert_eq!(
            dir.as_deref(),
            Some(std::path::Path::new("/home/you/.dch/telemetry")),
            "the directory as given"
        );
        assert_eq!(
            (*rotate_mb, *keep_sessions, *max_session_mb),
            (64, 50, 256),
            "the file sink's defaults"
        );
        let SinkConfig::Http {
            url,
            headers_env,
            batch_records,
            batch_secs,
            timeout_secs,
            capture,
        } = &telemetry.sinks[1]
        else {
            panic!("the second sink is the http sink");
        };
        assert_eq!(
            url, "https://logs.example.internal/dch/v1/events",
            "the endpoint as given"
        );
        assert_eq!(
            headers_env.get("Authorization").map(String::as_str),
            Some("DCH_TELEMETRY_TOKEN"),
            "the header mapped to the environment variable's name"
        );
        assert_eq!(
            (*batch_records, *batch_secs, *timeout_secs),
            (500, 5, 10),
            "the HTTP sink's defaults"
        );
        assert_eq!(capture.len(), 0, "metadata only by default");
        let SinkConfig::Otlp {
            endpoint,
            protocol,
            metrics,
            service_name,
            ..
        } = &telemetry.sinks[2]
        else {
            panic!("the third sink is the otlp sink");
        };
        assert_eq!(
            endpoint, "http://localhost:4318",
            "the OTLP endpoint's default"
        );
        assert_eq!(*protocol, ProtocolConfig::Grpc, "the protocol as given");
        assert_eq!(
            *metrics,
            MetricsModeConfig::SpanAttributes,
            "the metrics mode as given"
        );
        assert_eq!(service_name, "my-agent", "the service name as given");
        let SinkConfig::Langfuse { host, .. } = &telemetry.sinks[3] else {
            panic!("the fourth sink is the langfuse sink");
        };
        assert_eq!(
            host.as_deref(),
            Some("https://us.cloud.langfuse.com"),
            "the host as given"
        );
    }

    #[test]
    fn a_langfuse_sink_may_omit_its_host() {
        // The host is the table's when it names one; omitted, the binary
        // takes LANGFUSE_HOST and then the exporter's own default, so a
        // table without a host is a valid table.
        let config =
            load("[telemetry]\ndetail = \"full\"\n[[telemetry.sinks]]\ntype = \"langfuse\"\n")
                .expect("a langfuse table without a host parses");
        let SinkConfig::Langfuse { host, .. } = &config.telemetry.sinks[0] else {
            panic!("the first sink is the langfuse sink");
        };
        assert_eq!(host.as_deref(), None, "no host in the table, none here");
        config.validate().expect("a table without a host validates");
    }

    #[test]
    fn a_section_without_a_detail_loads_off_by_its_own_default() {
        // Every recorder figure defaults through a named function its doc
        // can point at, the detail among them: a table that names other
        // keys and not it loads `off` the same way an omitted section does.
        let config =
            load("[telemetry]\nlevel = \"info\"\n").expect("a table without a detail loads");
        assert_eq!(
            config.telemetry.detail,
            DetailConfig::Off,
            "the detail's own default, as the section's doc says"
        );
    }

    #[test]
    fn the_default_section_is_off_with_no_sinks() {
        let config = load("[telemetry]\n").expect("an empty section parses");
        assert_eq!(
            config.telemetry,
            TelemetryConfig::default(),
            "an omitted section is the default one"
        );
        assert_eq!(
            config.telemetry.detail,
            DetailConfig::Off,
            "and so asks for no recorder"
        );
        assert_eq!(
            config.telemetry.capture,
            vec![
                CaptureConfig::Prompts,
                CaptureConfig::Responses,
                CaptureConfig::ToolIo,
                CaptureConfig::Env
            ],
            "the four default classes"
        );
        assert_eq!(config.telemetry.sinks.len(), 0, "no sink by default");
        assert_eq!(
            config.telemetry.max_field_bytes, 65_536,
            "the field cap's default"
        );
        assert_eq!(config.telemetry.queue, 65_536, "the queue's default");
        assert_eq!(
            config.telemetry.flush_ms, 200,
            "the flush interval's default"
        );
        assert_eq!(
            config.telemetry.snapshot_secs, 30,
            "the snapshot interval's default"
        );
        assert_eq!(config.telemetry.level, "off", "the default asks for no log");
        assert!(!config.telemetry.json_logs, "and for plain logs");
    }

    #[test]
    fn a_level_that_is_not_a_log_level_is_refused_by_name() {
        // `infoo` would otherwise reach the install, which reads a level
        // it does not know as `off`: a typo must not quietly turn logging
        // off, and must be named at load. The six names the key documents
        // all load.
        assert_eq!(
            refusal("[telemetry]\nlevel = \"infoo\"\n"),
            "level = \"infoo\" is not a log level: one of trace, debug, info, warn, error, \
             or off — any other spelling would be read as a default level nobody asked for",
            "and the refusal names the spellings taken"
        );
        for level in ["off", "trace", "debug", "info", "warn", "error"] {
            load(&format!("[telemetry]\nlevel = \"{level}\"\n")).expect("a level by name loads");
        }
    }

    #[test]
    fn an_unknown_sink_type_is_refused_by_name() {
        let err = load("[[telemetry.sinks]]\ntype = \"files\"\n")
            .expect_err("an unknown sink type is a parse error")
            .to_string();
        assert!(err.contains("files"), "the refusal names the value: {err}");
    }

    #[test]
    fn an_unknown_capture_class_is_refused_by_name() {
        let err = load("[telemetry]\ncapture = [\"prompts\", \"everything\"]\n")
            .expect_err("an unknown class is a parse error")
            .to_string();
        assert!(
            err.contains("everything"),
            "the refusal names the value: {err}"
        );
    }

    #[test]
    fn the_langfuse_traces_knob_takes_its_two_spellings_and_refuses_a_third() {
        // `ingest` is the default and `otel` the carried route; any other
        // value is refused by name, as a misspelt enum anywhere in the
        // section is.
        let default =
            load("[[telemetry.sinks]]\ntype = \"langfuse\"\n").expect("a langfuse table loads");
        match default.telemetry.sinks.first() {
            Some(SinkConfig::Langfuse { traces, .. }) => assert_eq!(
                *traces,
                LangfuseTracesConfig::Ingest,
                "a table without the knob takes the ingest route"
            ),
            other => panic!("the langfuse table stands first: {other:?}"),
        }
        let carrying = load("[[telemetry.sinks]]\ntype = \"langfuse\"\ntraces = \"otel\"\n")
            .expect("the carried route loads");
        match carrying.telemetry.sinks.first() {
            Some(SinkConfig::Langfuse { traces, host, .. }) => {
                assert_eq!(*traces, LangfuseTracesConfig::Otel);
                assert_eq!(
                    host.as_deref(),
                    None,
                    "the knob stands without a host; LANGFUSE_HOST is the exporter's to read"
                );
            }
            other => panic!("the langfuse table stands first: {other:?}"),
        }
        let err = load("[[telemetry.sinks]]\ntype = \"langfuse\"\ntraces = \"otlp\"\n")
            .expect_err("a misspelt route is a parse error")
            .to_string();
        assert!(err.contains("otlp"), "the refusal names the value: {err}");
    }

    #[test]
    fn the_wire_class_parses_by_name_and_no_default_lists_it() {
        // `wire` is a class name like the others, listed by none of the
        // defaults: an explicit list is the only way the bodies are
        // captured.
        let config = load("[telemetry]\ncapture = [\"wire\"]\n").expect("the class parses");
        assert_eq!(
            config.telemetry.capture,
            vec![CaptureConfig::Wire],
            "exactly the listed class"
        );
        let default = load("[telemetry]\n").expect("the default parses");
        assert!(
            !default.telemetry.capture.contains(&CaptureConfig::Wire),
            "and no default lists it: {:?}",
            default.telemetry.capture
        );
    }

    #[test]
    fn a_queue_below_the_floor_is_refused_by_name() {
        let message = refusal("[telemetry]\nqueue = 8\n");
        assert!(
            message.starts_with("queue = 8 is below the 64-record floor"),
            "{message}"
        );
        load("[telemetry]\nqueue = 64\n").expect("the floor itself is admitted");
    }

    #[test]
    fn a_flush_interval_outside_its_range_is_refused_by_name() {
        for value in [1_u64, 60_001] {
            let message = refusal(&format!("[telemetry]\nflush_ms = {value}\n"));
            assert!(
                message.starts_with(&format!("flush_ms = {value} must be between 10 and 60000")),
                "{message}"
            );
        }
        load("[telemetry]\nflush_ms = 10\n").expect("the low end is admitted");
        load("[telemetry]\nflush_ms = 60000\n").expect("the high end is admitted");
    }

    #[test]
    fn a_snapshot_interval_outside_its_range_is_refused_by_name() {
        for value in [0_u64, 3_601] {
            let message = refusal(&format!("[telemetry]\nsnapshot_secs = {value}\n"));
            assert!(
                message.starts_with(&format!(
                    "snapshot_secs = {value} must be between 1 and 3600"
                )),
                "{message}"
            );
        }
    }

    #[test]
    fn a_field_cap_below_its_floor_is_refused_by_name() {
        let message = refusal("[telemetry]\nmax_field_bytes = 255\n");
        assert!(
            message.starts_with("max_field_bytes = 255 is below the 256-byte floor"),
            "{message}"
        );
    }

    #[test]
    fn the_sinks_save_and_reload_as_the_same_section() {
        // The save path renders the tagged sink tables as TOML and the
        // loader reads them back; a non-empty list goes through both here,
        // since a default configuration's round trip renders an empty one
        // and would never notice a tag lost on the way out.
        let config = load(FOUR_SINKS).expect("every sink type parses");
        let text = config.to_toml_string().expect("the configuration saves");
        assert!(
            text.contains("[[telemetry.sinks]]") && text.contains("type = \"file\""),
            "the sinks render as tagged tables: {text}"
        );
        let reloaded = load(&text).expect("the saved text loads back");
        assert_eq!(
            reloaded.telemetry, config.telemetry,
            "the section survives the round trip unchanged"
        );
    }

    #[test]
    fn a_relative_file_sink_directory_is_refused() {
        let message = refusal("[[telemetry.sinks]]\ntype = \"file\"\ndir = \"telemetry\"\n");
        assert!(
            message.starts_with("dir = \"telemetry\" is not an absolute path"),
            "{message}"
        );
        refusal("[[telemetry.sinks]]\ntype = \"file\"\ndir = \"~/.dch/telemetry\"\n");
        load("[[telemetry.sinks]]\ntype = \"file\"\ndir = \"/tmp/dch-telemetry\"\n")
            .expect("an absolute directory is admitted");
    }

    #[test]
    fn an_http_sink_without_a_url_scheme_is_refused_without_naming_the_address() {
        // The refusal names the setting, never the address: a scheme-less
        // value can carry a credential in its userinfo or its query, and
        // the error's text reaches the terminal unscrubbed.
        let message = refusal(concat!(
            "[[telemetry.sinks]]\ntype = \"http\"\n",
            "url = \"collector.example/x?token=private-value\"\n",
        ));
        assert!(
            message.starts_with("the http sink's url must start with http:// or https://"),
            "{message}"
        );
        assert!(
            !message.contains("collector.example") && !message.contains("private-value"),
            "the address is nowhere in the refusal: {message}"
        );
        load("[[telemetry.sinks]]\ntype = \"http\"\nurl = \"https://logs.example/x\"\n")
            .expect("an https url is admitted");
    }

    #[test]
    fn an_otlp_endpoint_and_a_langfuse_host_need_their_schemes() {
        let message =
            refusal("[[telemetry.sinks]]\ntype = \"otlp\"\nendpoint = \"collector:4318\"\n");
        assert!(
            message.starts_with("the otlp sink's endpoint must start with http:// or https://"),
            "{message}"
        );
        let message =
            refusal("[[telemetry.sinks]]\ntype = \"langfuse\"\nhost = \"cloud.langfuse.com\"\n");
        assert!(
            message.starts_with("the langfuse sink's host must start with http:// or https://"),
            "{message}"
        );
    }

    #[test]
    fn a_credentialed_export_table_loads_on_its_scheme_alone() {
        // The loader judges an export table's scheme alone, whatever header
        // its `headers_env` maps: a table whose variable is unset, or whose
        // exporter will not start, is dormant, and refusing it here would
        // refuse a launch that builds no exporter. The transport a
        // credential's endpoint must satisfy is judged where the exporter is
        // built, once a value rides the header.
        load(concat!(
            "[[telemetry.sinks]]\ntype = \"otlp\"\nendpoint = \"http://collector.example:4318\"\n",
            "headers_env = { Authorization = \"DCH_OTLP_TOKEN\" }\n"
        ))
        .expect(
            "a credentialed cleartext OTLP table loads; its exporter's build judges the transport",
        );
        load(concat!(
            "[[telemetry.sinks]]\ntype = \"http\"\nurl = \"http://collector.example/x\"\n",
            "headers_env = { Authorization = \"DCH_TELEMETRY_TOKEN\" }\n"
        ))
        .expect("a credentialed cleartext HTTP table loads the same way");
        let message = refusal(concat!(
            "[[telemetry.sinks]]\ntype = \"otlp\"\nendpoint = \"collector:4318\"\n",
            "headers_env = { Authorization = \"DCH_OTLP_TOKEN\" }\n"
        ));
        assert!(
            message.starts_with("the otlp sink's endpoint must start with http:// or https://"),
            "the scheme check alone: {message}"
        );
    }

    #[test]
    fn a_bypass_list_naming_the_host_leaves_the_loopback_connection_direct() {
        // A proxy variable set stands between the client and every host
        // unless the bypass list names the host: `localhost`, the loopback
        // literal, or `*` leave the connection direct and the cleartext
        // loopback exception holds; a list naming another host, or none,
        // leaves the proxy between, and the exception is refused.
        let env = |proxy: &'static str, no_proxy: Option<&'static str>| {
            let no_proxy = no_proxy.map(std::ffi::OsString::from);
            move |name: &str| match name {
                "HTTP_PROXY" => Some(std::ffi::OsString::from(proxy)),
                "NO_PROXY" => no_proxy.clone(),
                _ => None,
            }
        };
        let endpoint = "http://localhost:3100/api/public/otel";
        for no_proxy in [Some("localhost"), Some("*"), Some("example.com, localhost")] {
            assert!(
                require_secure_url_from(
                    endpoint,
                    "the otlp sink's endpoint",
                    env("http://proxy.example:3128", no_proxy)
                )
                .is_ok(),
                "NO_PROXY={no_proxy:?}: the list names the host, the connection is direct"
            );
        }
        assert!(
            require_secure_url_from(
                "http://127.0.0.1:3100/api/public/otel",
                "the otlp sink's endpoint",
                env("http://proxy.example:3128", Some("127.0.0.1"))
            )
            .is_ok(),
            "the loopback literal is named plainly"
        );
        for no_proxy in [None, Some("example.com")] {
            let refusal = require_secure_url_from(
                endpoint,
                "the otlp sink's endpoint",
                env("http://proxy.example:3128", no_proxy),
            )
            .expect_err("a proxy the connection would use stands between");
            assert_eq!(
                refusal.to_string(),
                "invalid config: the otlp sink's endpoint must be https:// — cleartext to a loopback \
                 host is refused while a proxy is configured in the environment",
                "NO_PROXY={no_proxy:?}"
            );
        }
        assert!(
            require_secure_url_from(
                endpoint,
                "the otlp sink's endpoint",
                env("", Some("example.com"))
            )
            .is_ok(),
            "no proxy set, the list is not consulted and the connection is direct"
        );
        let refusal =
            require_secure_url_from("http://[::1", "the otlp sink's endpoint", env("", None))
                .expect_err("a malformed address is refused by name");
        assert_eq!(
            refusal.to_string(),
            "invalid config: the otlp sink's endpoint must be an https:// URL naming a host"
        );
    }

    #[test]
    fn a_star_in_the_bypass_list_reaches_hostnames_alone_as_the_client_files_it() {
        let env = |no_proxy: &'static str| {
            move |name: &str| match name {
                "HTTP_PROXY" => Some(std::ffi::OsString::from("http://proxy.example:3128")),
                "NO_PROXY" => Some(std::ffi::OsString::from(no_proxy)),
                _ => None,
            }
        };
        for endpoint in [
            "http://127.0.0.1:3100/api/public/otel",
            "http://[::1]:3100/api/public/otel",
        ] {
            let refusal = require_secure_url_from(endpoint, "the otlp sink's endpoint", env("*"))
                .expect_err("the client sends an IP literal through the proxy under NO_PROXY=*");
            assert!(
                refusal.to_string().contains(
                    "cleartext to a loopback host is refused while a proxy is configured"
                ),
                "{endpoint}: {refusal}"
            );
        }
        assert!(
            require_secure_url_from(
                "http://localhost:3100/api/public/otel",
                "the otlp sink's endpoint",
                env("*")
            )
            .is_ok(),
            "a hostname is filed under `*` and goes direct"
        );
        for (endpoint, list) in [
            ("http://127.0.0.1:3100/api/public/otel", "127.0.0.1"),
            ("http://127.12.34.56:3100/api/public/otel", "127.0.0.0/8"),
            ("http://[::1]:3100/api/public/otel", "::1"),
        ] {
            assert!(
                require_secure_url_from(endpoint, "the otlp sink's endpoint", env(list)).is_ok(),
                "NO_PROXY={list}: the address is named for {endpoint}"
            );
        }
        let refusal = require_secure_url_from(
            "http://[::1]:3100/api/public/otel",
            "the otlp sink's endpoint",
            env("127.0.0.0/8"),
        )
        .expect_err("a network of the other family names no address");
        assert!(refusal.to_string().contains("cleartext to a loopback host"));
        for (entry, host) in [
            ("internal", "collector.internal"),
            (".internal", "collector.internal"),
            (".internal", "internal"),
            ("LOCALHOST", "localhost"),
        ] {
            assert!(
                domain_entry_names(entry, host),
                "NO_PROXY={entry} names {host}, as the client's matcher does"
            );
        }
        assert!(
            !domain_entry_names("internal", "internal.example")
                && !domain_entry_names("*.internal", "collector.internal")
                && !domain_entry_names("127.0.0.0/8", "127.0.0.1"),
            "a superdomain, a wildcard spelling and an address entry name no hostname"
        );
        assert!(
            address_entry_covers("10.0.0.0/8", "10.1.2.3".parse().expect("an address"))
                && !address_entry_covers("10.0.0.0/8", "127.0.0.1".parse().expect("an address"))
                && !address_entry_covers("::1", "127.0.0.1".parse().expect("an address")),
            "a network covers its addresses alone, by family"
        );
    }

    #[test]
    fn the_credential_headers_are_judged_by_their_name_in_any_spelling() {
        for header in [
            "Authorization",
            "authorization",
            "Proxy-Authorization",
            "X-Api-Key",
            "api-key",
        ] {
            assert!(is_credential_header(header), "{header}");
        }
        for header in [
            "x-tenant",
            "X-Test-Credential",
            "x-langfuse-ingestion-version",
        ] {
            assert!(!is_credential_header(header), "{header}");
        }
    }

    #[test]
    fn a_langfuse_table_host_loads_on_its_scheme_alone_whatever_its_transport() {
        for host in [
            "http://langfuse.example.com",
            "http://localhost:3000",
            "https://cloud.langfuse.com",
            "https://",
        ] {
            let loaded = load(&format!(
                "[[telemetry.sinks]]\ntype = \"langfuse\"\nhost = \"{host}\"\n"
            ))
            .expect("a dormant table never stops the launch on its transport");
            let SinkConfig::Langfuse { host: stated, .. } = &loaded.telemetry.sinks[0] else {
                panic!("the first sink is the langfuse sink");
            };
            assert_eq!(stated.as_deref(), Some(host));
        }
        let message =
            refusal("[[telemetry.sinks]]\ntype = \"langfuse\"\nhost = \"cloud.langfuse.com\"\n");
        assert!(
            message.starts_with("the langfuse sink's host must start with http:// or https://"),
            "{message}"
        );
    }

    #[test]
    fn a_langfuse_host_is_parsed_before_it_is_judged() {
        for host in [
            "https://cloud.langfuse.com",
            "https://127.0.0.1:3000",
            "https://[::1]:3000",
            "https://user:pass@cloud.langfuse.com/api",
        ] {
            assert!(
                require_secure_url_with(host, "the langfuse sink's host", true).is_ok(),
                "{host} carries the keys safely, proxy or not"
            );
        }
        for host in [
            "http://cloud.langfuse.com",
            "https://",
            "http://[::1",
            "cloud.langfuse.com",
            "ftp://cloud.langfuse.com",
        ] {
            let refusal = require_secure_url_with(host, "the langfuse sink's host", false)
                .expect_err("cleartext to a stranger, hostless or malformed is refused");
            assert_eq!(
                refusal.to_string(),
                "invalid config: the langfuse sink's host must be an https:// URL naming a host",
                "{host}: the rule named, the host never echoed"
            );
        }
    }

    #[test]
    fn a_cleartext_loopback_host_is_direct_only_while_no_proxy_stands_between() {
        for host in [
            "http://localhost:3000",
            "http://127.0.0.1:3000",
            "http://127.12.34.56",
            "http://[::1]:3000",
            "http://user:pass@localhost:3000/api",
        ] {
            assert!(
                require_secure_url_with(host, "the langfuse sink's host", false).is_ok(),
                "{host} is direct with no proxy"
            );
            let refusal = require_secure_url_with(host, "the langfuse sink's host", true)
                .expect_err("a proxy stands between");
            assert_eq!(
                refusal.to_string(),
                "invalid config: the langfuse sink's host must be https:// — cleartext to a \
                 loopback host is refused while a proxy is configured in the environment",
                "{host}: named, never echoed"
            );
        }
        for host in [
            "http://10.0.0.5:3000",
            "http://0.0.0.0:3000",
            "http://localhost.evil.example",
        ] {
            assert!(
                require_secure_url_with(host, "the langfuse sink's host", false).is_err(),
                "{host} is not the operator's own machine, proxy or not"
            );
        }
    }

    #[test]
    fn a_configured_proxy_is_read_by_name_and_only_by_a_non_empty_value() {
        // The environment the rule reads, answered through a lookup the
        // test owns: each of the six names stands between the client and
        // its host on its own, an empty value names no proxy, `NO_PROXY`
        // is no proxy, and a variable the list does not name is nothing —
        // the list is the whole of what reqwest consults in this build.
        let stands_between = |set: &[&str]| {
            proxy_configured_from(|name| {
                set.contains(&name)
                    .then(|| std::ffi::OsString::from("http://proxy.invalid:3128"))
            })
        };
        for name in [
            "HTTP_PROXY",
            "http_proxy",
            "HTTPS_PROXY",
            "https_proxy",
            "ALL_PROXY",
            "all_proxy",
        ] {
            assert!(
                stands_between(&[name]),
                "{name} set to an address stands between the client and its host"
            );
        }
        assert!(
            !stands_between(&[]),
            "with none of them set the client connects to its host directly"
        );
        assert!(
            !proxy_configured_from(|name| (name == "HTTPS_PROXY").then(std::ffi::OsString::new)),
            "an empty value names no proxy"
        );
        assert!(
            !stands_between(&["NO_PROXY", "no_proxy"]),
            "a bypass for some hosts is not a proxy"
        );
        assert!(
            !stands_between(&["FTP_PROXY", "ftp_proxy", "RSYNC_PROXY"]),
            "and a variable the list does not name is nothing to this client"
        );
        let refusal = require_secure_url_with(
            "http://127.0.0.1:3000",
            "the langfuse sink's host",
            stands_between(&["all_proxy"]),
        )
        .expect_err("a proxy read by its name refuses the cleartext loopback");
        assert!(
            refusal
                .to_string()
                .contains("while a proxy is configured in the environment"),
            "and the rule answers it as the environment's answer: {refusal}"
        );
    }

    #[test]
    fn a_second_file_sink_is_refused() {
        let message = refusal(
            "[[telemetry.sinks]]\ntype = \"file\"\n\n[[telemetry.sinks]]\ntype = \"file\"\n",
        );
        assert!(
            message.starts_with("telemetry.sinks lists 2 file sinks; at most one"),
            "{message}"
        );
        load("[[telemetry.sinks]]\ntype = \"file\"\n").expect("one file sink is fine");
    }

    #[test]
    fn a_file_sink_size_at_zero_is_refused_by_name() {
        for (key, text) in [
            (
                "rotate_mb",
                "[[telemetry.sinks]]\ntype = \"file\"\nrotate_mb = 0\n",
            ),
            (
                "keep_sessions",
                "[[telemetry.sinks]]\ntype = \"file\"\nkeep_sessions = 0\n",
            ),
            (
                "max_session_mb",
                "[[telemetry.sinks]]\ntype = \"file\"\nmax_session_mb = 0\n",
            ),
        ] {
            let message = refusal(text);
            assert!(
                message.starts_with(&format!("{key} = 0")),
                "{key}: {message}"
            );
        }
    }

    #[test]
    fn an_http_sink_s_figures_are_bounded_by_name() {
        for (key, value, text) in [
            (
                "batch_records",
                "0",
                "[[telemetry.sinks]]\ntype = \"http\"\nurl = \"https://x/\"\nbatch_records = 0\n",
            ),
            (
                "batch_records",
                "10001",
                "[[telemetry.sinks]]\ntype = \"http\"\nurl = \"https://x/\"\nbatch_records = 10001\n",
            ),
            (
                "batch_secs",
                "0",
                "[[telemetry.sinks]]\ntype = \"http\"\nurl = \"https://x/\"\nbatch_secs = 0\n",
            ),
            (
                "batch_secs",
                "301",
                "[[telemetry.sinks]]\ntype = \"http\"\nurl = \"https://x/\"\nbatch_secs = 301\n",
            ),
            (
                "timeout_secs",
                "0",
                "[[telemetry.sinks]]\ntype = \"http\"\nurl = \"https://x/\"\ntimeout_secs = 0\n",
            ),
            (
                "timeout_secs",
                "121",
                "[[telemetry.sinks]]\ntype = \"http\"\nurl = \"https://x/\"\ntimeout_secs = 121\n",
            ),
        ] {
            let message = refusal(text);
            assert!(
                message.starts_with(&format!("{key} = {value}")),
                "{key}: {message}"
            );
        }
    }

    #[test]
    fn an_empty_header_mapping_is_refused_by_name() {
        for text in [
            "[[telemetry.sinks]]\ntype = \"http\"\nurl = \"https://x/\"\nheaders_env = { Authorization = \"\" }\n",
            "[[telemetry.sinks]]\ntype = \"otlp\"\nheaders_env = { \"\" = \"DCH_TOKEN\" }\n",
        ] {
            let message = refusal(text);
            assert!(
                message
                    .starts_with("headers_env maps a header name to an environment variable name"),
                "{message}"
            );
            assert!(
                message.ends_with("is empty"),
                "and names the empty side: {message}"
            );
        }
    }

    #[test]
    fn the_otlp_table_s_logs_signal_is_opt_in() {
        let plain =
            load("[[telemetry.sinks]]\ntype = \"otlp\"\n").expect("a plain otlp table loads");
        let SinkConfig::Otlp { logs, .. } = &plain.telemetry.sinks[0] else {
            panic!("the sink is the otlp sink");
        };
        assert_eq!(
            *logs,
            LogsConfig::Off,
            "a plain table carries no logs signal"
        );
        let asked = load("[[telemetry.sinks]]\ntype = \"otlp\"\nlogs = \"on\"\n")
            .expect("a table asking for logs loads");
        let SinkConfig::Otlp { logs, .. } = &asked.telemetry.sinks[0] else {
            panic!("the sink is the otlp sink");
        };
        assert_eq!(*logs, LogsConfig::On, "the key reads as the file spells it");
        assert!(
            load("[[telemetry.sinks]]\ntype = \"otlp\"\nlogs = true\n").is_err(),
            "a bool is not the spelling: the section holds its one"
        );
    }

    #[test]
    fn a_grpc_protocol_parses() {
        let config = load("[[telemetry.sinks]]\ntype = \"otlp\"\nprotocol = \"grpc\"\n")
            .expect("grpc parses and validates here");
        let SinkConfig::Otlp { protocol, .. } = &config.telemetry.sinks[0] else {
            panic!("the sink is the otlp sink");
        };
        assert_eq!(*protocol, ProtocolConfig::Grpc, "the protocol as given");
    }

    #[test]
    fn the_detail_level_spells_as_the_file_does() {
        for (word, level) in [
            ("off", DetailConfig::Off),
            ("lifecycle", DetailConfig::Lifecycle),
            ("full", DetailConfig::Full),
            ("trace", DetailConfig::Trace),
        ] {
            assert_eq!(
                level.to_string(),
                word,
                "each level spells as the file does"
            );
            assert_eq!(
                word.parse::<DetailConfig>(),
                Ok(level),
                "and reads back from that spelling"
            );
        }
        assert!(
            "everything".parse::<DetailConfig>().is_err(),
            "an unknown spelling is refused"
        );
        assert_eq!(
            serde_json::to_value(DetailConfig::Full).expect("serializes"),
            serde_json::json!("full"),
            "the Display spelling is the serde spelling"
        );
    }

    #[test]
    fn the_section_holds_exactly_one_bool() {
        let config = load(
            "[[telemetry.sinks]]\ntype = \"file\"\n[[telemetry.sinks]]\ntype = \"http\"\nurl = \"https://x/\"\n\
             [[telemetry.sinks]]\ntype = \"otlp\"\n[[telemetry.sinks]]\ntype = \"langfuse\"\n",
        )
        .expect("one sink of each type");
        let sample = serde_json::to_value(&config.telemetry).expect("serializes");
        let mut bools = Vec::new();
        boolean_paths(&sample, String::new(), &mut bools);
        assert_eq!(
            bools,
            vec!["json_logs".to_string()],
            "a bool anywhere in the section, the sink tables included"
        );
    }

    #[test]
    fn an_unknown_key_in_the_section_or_in_a_sink_is_refused() {
        let message = load("[telemetry]\ndetal = \"full\"\n")
            .expect_err("a misspelt key is refused")
            .to_string();
        assert!(message.contains("detal"), "the key is named: {message}");
        let message =
            load("[[telemetry.sinks]]\ntype = \"http\"\nurl = \"https://x/\"\ntimeout_sec = 5\n")
                .expect_err("a misspelt sink key is refused")
                .to_string();
        assert!(
            message.contains("timeout_sec"),
            "the sink key is named: {message}"
        );
    }

    /// Every boolean leaf under `value`, by dotted path.
    ///
    /// Descends through tables and arrays alike, so a bool nested in a sink
    /// table is collected under its qualified path.
    fn boolean_paths(value: &serde_json::Value, path: String, out: &mut Vec<String>) {
        match value {
            serde_json::Value::Bool(_) => out.push(path),
            serde_json::Value::Object(table) => {
                for (key, inner) in table {
                    let inner_path = if path.is_empty() {
                        key.clone()
                    } else {
                        format!("{path}.{key}")
                    };
                    boolean_paths(inner, inner_path, out);
                }
            }
            serde_json::Value::Array(entries) => {
                for (index, inner) in entries.iter().enumerate() {
                    boolean_paths(inner, format!("{path}[{index}]"), out);
                }
            }
            _ => {}
        }
    }
}
