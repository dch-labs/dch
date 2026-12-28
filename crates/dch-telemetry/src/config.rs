//! The options the recorder and its sinks are built from, and the policy
//! that decides which records are kept.
//!
//! Plain structs with no serde: the binary that runs the recorder fills
//! them from its configuration.

use std::collections::BTreeSet;
use std::path::PathBuf;

use crate::record::Kind;

/// How much the recorder keeps: the floor under every sink's own policy.
///
/// The levels nest — each one records everything the one before it does —
/// and the order of the variants is that nesting, so the comparison
/// operators on this type are the "records at least that much" relation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Detail {
    /// Nothing: no recorder, no thread, no files.
    ///
    /// The default. A run with telemetry off pays one branch per call
    /// site and leaves nothing behind, not even an empty directory.
    Off,

    /// Run and turn boundaries, tool calls and results without their
    /// content.
    ///
    /// Permission decisions, compactions, fallbacks, budget warnings, the
    /// model's stream and usage figures, and the metrics snapshots: the
    /// level for a run that wants its shape — what started, what ended,
    /// what it cost — without its words. The capture set is not consulted
    /// here: a gated field — the turn's query, a tool call's input, a tool
    /// result's text — is withheld at this level whatever it lists, and its
    /// length or hash stands in. The relay's `trace.event` is recorded here
    /// from the `info` level up. Every kind at `Full` or `Trace` is absent
    /// here.
    Lifecycle,

    /// Lifecycle plus the turns' histories, model and tool content,
    /// coalesced deltas, the engine's span open and close, and the relayed
    /// `DEBUG` events.
    ///
    /// The level `full` names: everything `Lifecycle` records plus the
    /// history and the content the captured classes allow, with loopctl's
    /// spans and the events the relay admits from `debug` up in the same
    /// file. A `full` policy with the default capture set is what the file
    /// sink records; the `wire` class is consulted from here up alone, and
    /// lists the exact request and response bodies when it is listed.
    Full,

    /// Full, and the per-draw `tui.draw` records; nothing else is written
    /// at `trace` alone.
    ///
    /// The level is kept for the per-draw records, `tui.draw` the one kind
    /// it alone writes, and `tui.input` stays in the vocabulary with no
    /// writer. The raw stream deltas are not a record at any level: the
    /// coalesced ones are recorded at `full` when `responses` is captured.
    Trace,
}

/// A class of content a policy can capture; the default at `full` is on
/// for prompts, responses, tool I/O and the environment, off for deltas,
/// input and the wire.
///
/// A class gates either a whole record ([`Kind::content_class`]) or one
/// field of it ([`Kind::field_gate`]); an emitter asks
/// [`ContentPolicy::captures`] before it fills the content in, and from
/// `full` up alone — at `lifecycle` every gated field is withheld whatever
/// the set lists.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Capture {
    /// `turn.start.query`, `turn.history`, `session.resume`'s title, the
    /// system prompt of `model.request_shape`.
    ///
    /// On by default at `full` for the file sink. The prompt is the
    /// operator's words to the model, and the most sensitive field on the
    /// wire; the http and otlp sinks keep only the classes their own
    /// `capture` lists name, narrowed by the global policy
    /// ([`SinkOptions::policy`]), and the Langfuse sink none — so no content
    /// leaves the machine through an export sink unless the operator listed
    /// it there and the global policy captures it.
    Prompts,

    /// `model.response` and the two coalesced delta kinds: the model's text
    /// and thinking, whole or streamed.
    ///
    /// The whole record is of this class, so it is skipped unless the class
    /// is captured — a `model.text_delta` record carries up to 4 `KiB` of the
    /// model's output, exactly the content the class exists to withhold.
    Responses,

    /// `tool.call.input`, `tool.result.result`, the values of a
    /// permission prompt.
    ///
    /// On by default at `full`: a tool call's arguments and its result are
    /// what makes a tool record useful, and the caps keep a result
    /// from growing without bound. A permission prompt's field values ride
    /// this class too, so they are captured or withheld with it.
    ToolIo,

    /// The raw stream deltas, one record per delta as the provider sends
    /// them.
    ///
    /// No kind in the catalog is of this class: the catalog's two delta
    /// records are the coalesced ones, of class [`Capture::Responses`], so a
    /// configuration that lists `deltas` alone captures nothing. Off by
    /// default.
    Deltas,

    /// Which keys were pressed (`tui.input`).
    ///
    /// Key codes and modifiers, never the composed text. No site writes the
    /// record in this build — it is one of the catalog's two vocabulary rows
    /// — so a sink that lists `input` alone captures nothing. Off by default,
    /// since a session's keystrokes are its operator's own.
    Input,

    /// Hostname, argv, cwd, terminal, the full configuration.
    ///
    /// On for the file sink and off for every export sink by default: the
    /// operator's own disk may hold it, a hosted collector may not. An http
    /// sink whose `capture` lists it exports the environment's records,
    /// narrowed by the global policy.
    Env,

    /// The bytes: `model.wire_request`, `model.wire_response` and
    /// `model.wire_chunk` — the request head and body as they left the
    /// client, the response's head, and the body as it arrived.
    ///
    /// Off by default at every detail, and listed by no default: a wire body
    /// carries the prompt by definition — the request is the prompt — so
    /// the class is the operator's explicit opt-in to full bodies, whatever
    /// else the policy withholds, and it does not require `Prompts`.
    /// Credential headers and key-like query values are redacted upstream
    /// before a record is built; the rest is the recorder's scrub.
    Wire,
}

/// The classes captured at `full` by default, before a configuration
/// narrows or widens them.
///
/// Prompts, responses, tool I/O and the environment; deltas, input and the
/// wire stay out until asked for. The set `ContentPolicy::with_default_capture`
/// starts from, and the one a `capture` key in the configuration edits.
const DEFAULT_CAPTURE: [Capture; 4] = [
    Capture::Prompts,
    Capture::Responses,
    Capture::ToolIo,
    Capture::Env,
];

/// Which records are kept: a detail floor and the content classes allowed
/// above it.
///
/// The record-level decision and the field-level one in one value:
/// `records` answers the first, `captures` the second. Every sink narrows
/// a copy of it, and nothing widens one. The binary builds it from
/// `[telemetry]`, and a disabled handle reports the `off` policy.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContentPolicy {
    /// The floor: a kind is recorded only from its minimum detail upward.
    ///
    /// Compared with [`Kind::min_detail`] under the nesting the type's order
    /// defines.
    pub detail: Detail,

    /// The classes a record or a field may carry; anything else is
    /// skipped or replaced by its stand-in.
    ///
    /// A set, so order never matters and a class is either in or out. An
    /// emitter asks [`ContentPolicy::captures`] before it fills a gated field,
    /// and a record of a class not in the set is never offered to the
    /// recorder.
    pub capture: BTreeSet<Capture>,
}

impl ContentPolicy {
    /// The policy that records nothing.
    ///
    /// `Off` with no classes: what a disabled handle reports, and the detail
    /// every export sink starts from.
    #[must_use]
    pub fn off() -> Self {
        Self {
            detail: Detail::Off,
            capture: BTreeSet::new(),
        }
    }

    /// The policy at `detail` with the default classes captured.
    ///
    /// Prompts, responses, tool I/O and the environment on; deltas, input and
    /// the wire off.
    #[must_use]
    pub fn with_default_capture(detail: Detail) -> Self {
        Self {
            detail,
            capture: DEFAULT_CAPTURE.into_iter().collect(),
        }
    }

    /// Whether a kind is recorded under this policy: the detail is at
    /// least the kind's minimum, and a record-level content class is
    /// captured.
    ///
    /// The two checks every `record` runs, in this order: the detail floor
    /// against [`Kind::min_detail`], then the record's own class, if it has
    /// one, against `capture`. Field gates are not this function's — the
    /// emitter asks `captures` per field.
    #[must_use]
    pub fn records(&self, kind: Kind) -> bool {
        self.detail >= kind.min_detail()
            && kind
                .content_class()
                .is_none_or(|class| self.captures(class))
    }

    /// Whether a class of content may be written, for the field gates and
    /// the emitters that fill them.
    ///
    /// The emitter's check, made before a payload is built: a field gated on
    /// this class is written when it answers true and replaced by its
    /// non-content stand-in otherwise, and a sink's policy may answer false
    /// where the global one answers true. The set is consulted from
    /// [`Detail::Full`] up only: below it the answer is always `false`, since
    /// `lifecycle` is the run's shape without its words and a class listed
    /// beside it gates nothing there.
    #[must_use]
    pub fn captures(&self, class: Capture) -> bool {
        self.detail >= Detail::Full && self.capture.contains(&class)
    }
}

impl Default for ContentPolicy {
    /// The policy that records nothing.
    ///
    /// `Off` with no classes, so a `TelemetryOptions` built field by field and
    /// never given a policy records nothing by design rather than by luck.
    fn default() -> Self {
        Self::off()
    }
}

/// The longest string a field may carry unless the configuration says
/// otherwise, in bytes.
///
/// The figure `TelemetryOptions::defaults` names and a disabled handle
/// reports; the capture's own ceiling is a multiple of it.
pub const DEFAULT_MAX_FIELD_BYTES: usize = 65_536;

/// How string payloads are scrubbed of secrets before any sink sees them.
///
/// Chosen in the configuration and applied on the recorder thread; the caps
/// apply either way.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Redaction {
    /// No scrubbing; the caps still apply. For a collector that scrubs
    /// downstream and wants the original bytes.
    ///
    /// The field cap is not a secrecy measure but a size one, so an
    /// oversized field is cut all the same; only the pattern set is
    /// absent, and a secret in a value stays where it is.
    Off,

    /// loopctl's common secret patterns — the same set the write guard
    /// installs — applied to every string value of every record.
    ///
    /// The default: loopctl's curated patterns and its entropy heuristic — the
    /// same pass the write guard runs over tool results — so the files and
    /// the model's view hide the same secrets.
    #[default]
    Common,
}

/// Everything the recorder needs, built by the binary from `[telemetry]`.
///
/// Plain data with no serde: the binary reads its configuration and hands this
/// over.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TelemetryOptions {
    /// The floor policy every sink narrows from.
    ///
    /// Each sink's [`SinkOptions::policy`] starts here and takes away; nothing
    /// adds.
    pub policy: ContentPolicy,

    /// The secret scrubbing applied on the recorder thread.
    ///
    /// Common by default; off only for a collector that scrubs downstream and
    /// wants the original bytes.
    pub redaction: Redaction,

    /// The longest string a field may carry; longer ones are truncated
    /// and marked.
    ///
    /// 65,536 by default. A longer string is replaced by the truncation
    /// marker, which keeps the leading bytes and a hash of the whole, so a
    /// reader can tell what was cut and find the full text where the
    /// session stores it.
    pub max_field_bytes: usize,

    /// The queue's slot count; a full queue drops and counts.
    ///
    /// 65,536 by default. A producer never waits on it.
    pub queue: usize,

    /// How often a quiet recorder flushes its sinks, in milliseconds.
    ///
    /// 200 by default: a `SIGKILL` loses at most this much of the run.
    pub flush_ms: u64,

    /// How often the recorder emits a `metrics.snapshot`, in seconds.
    ///
    /// 30 by default, the figure the configuration ships; zero switches the
    /// snapshot off here, though the configuration refuses zero, so no run
    /// of the binary reaches it.
    pub snapshot_secs: u64,

    /// The sinks, written in order.
    ///
    /// An empty list with a detail above `Off` means the default file sink,
    /// which the binary resolves before it builds these options.
    pub sinks: Vec<SinkOptions>,
}

impl TelemetryOptions {
    /// The defaults with the recorder off and no sink: the binary layers
    /// its configuration over these.
    ///
    /// The figures: a 65,536-slot queue, a 200 ms flush, a 65,536-byte field
    /// cap, a snapshot every 30 seconds, the common scrubbing, and nothing
    /// recorded. A table that names a sink or a detail above `off` is what
    /// turns any of it on.
    #[must_use]
    pub fn defaults() -> Self {
        Self {
            policy: ContentPolicy::off(),
            redaction: Redaction::Common,
            max_field_bytes: DEFAULT_MAX_FIELD_BYTES,
            queue: 65_536,
            flush_ms: 200,
            snapshot_secs: 30,
            sinks: Vec::new(),
        }
    }
}

impl Default for TelemetryOptions {
    /// The defaults with the recorder off and no sink.
    ///
    /// What a configuration that says nothing about telemetry gets: the
    /// binary layers a `[telemetry]` table over these, and nothing is
    /// attached to the runner until a sink or a detail says otherwise.
    fn default() -> Self {
        Self::defaults()
    }
}

/// One sink's configuration, in the vocabulary of the `[[telemetry.sinks]]`
/// tables the binary reads.
///
/// One variant per `type` the `[[telemetry.sinks]]` table accepts. The
/// binary resolves a table into one of these; the file variant has a sink
/// behind it in every build, the http variant has one under the
/// `http-sink` feature, the otlp variant narrows the policy to its own
/// `capture` list as the http one does, and the Langfuse variant keeps no
/// class: its native route is metadata only.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SinkOptions {
    /// The local JSONL file, one directory per session.
    ///
    /// Private to the operator, staged until the session's id is known.
    File(FileSinkOptions),

    /// The HTTP export: records batched and posted to a URL.
    ///
    /// A table of type `http` resolves to this. Under the `http-sink`
    /// feature the binary builds the sink from it; without the feature the
    /// binary reports the sink as unsupported and skips it.
    Http(HttpSinkOptions),

    /// The OTLP export: the run as a trace over OTLP.
    ///
    /// A table of type `otlp` resolves to this, and the binary builds the
    /// exporter from it under the `telemetry-otel` feature, or skips it
    /// with a notice in a build without: nothing of it reaches a `Sink`.
    Otlp(OtlpSinkOptions),

    /// The Langfuse export: the run's scores in Langfuse's own model, over
    /// the batch-ingest API or — with the `otlp` sink carrying the trace —
    /// the scores API.
    ///
    /// A table of type `langfuse` resolves to this, and the binary builds
    /// the exporter from it under the `telemetry-langfuse` feature with both
    /// keys in the environment, or skips it with a notice otherwise.
    Langfuse(LangfuseSinkOptions),
}

impl SinkOptions {
    /// The policy this sink records under.
    ///
    /// The file sink keeps the global policy as is — it is the operator's
    /// own disk. The http and otlp sinks keep the global detail and capture
    /// the classes their own lists name, intersected with the global set —
    /// which can only narrow: the detail is the global one's, so a class is
    /// captured from `Full` up only, and a class the global policy does not
    /// capture never reaches the record, however the sink's list names it.
    /// The Langfuse sink captures none of the classes, since its route
    /// carries metadata only: no content leaves the machine through it
    /// whatever the global policy says.
    #[must_use]
    pub fn policy(&self, global: &ContentPolicy) -> ContentPolicy {
        match self {
            Self::File(_) => global.clone(),
            Self::Http(http) => ContentPolicy {
                detail: global.detail,
                capture: http
                    .capture
                    .intersection(&global.capture)
                    .copied()
                    .collect(),
            },
            Self::Otlp(otlp) => ContentPolicy {
                detail: global.detail,
                capture: otlp
                    .capture
                    .intersection(&global.capture)
                    .copied()
                    .collect(),
            },
            Self::Langfuse(_) => ContentPolicy {
                detail: global.detail,
                capture: BTreeSet::new(),
            },
        }
    }
}

/// The file sink's configuration.
///
/// What the binary resolves from a `[[telemetry.sinks]]` table of type `file`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileSinkOptions {
    /// The telemetry directory; `None` means `<config dir>/telemetry`,
    /// which the binary resolves before it builds the sink.
    ///
    /// An absolute path from the configuration; `None` defers to the config
    /// directory, which the binary passes to the sink, and the sink joins
    /// `telemetry` onto it when it opens. The sink makes the directory
    /// private to the operator: created at `0o700`, and tightened to it when
    /// found with broader bits — the telemetry tree is dch's own.
    pub dir: Option<PathBuf>,

    /// The staging name a session is written under until its id is known:
    /// the pid and the start time.
    ///
    /// Chosen by the binary so two processes staging at once cannot share a
    /// directory; the file sink suffixes it with a counter for each session
    /// switch within the same process.
    pub instance: String,

    /// The size a file is rotated at, in mebibytes.
    ///
    /// 64 by default. The parts are numbered `events.NNNN.jsonl`, and the
    /// reader concatenates them in that order. Zero where the sink found the
    /// root cannot publish a part, which never rotates.
    pub rotate_mb: u64,

    /// How many session directories the retention keeps.
    ///
    /// 50 by default, the newest by modification time; the live session is
    /// spared whatever its age, and a staging directory under `pending/`
    /// that nothing has written to for a day is removed.
    pub keep_sessions: usize,

    /// The byte cap of one session, in mebibytes, after which content
    /// records are refused and counted.
    ///
    /// 256 by default. Once the session's file has grown past it,
    /// content-bearing records are refused and counted in the drop report
    /// while metadata keeps flowing, so the session's shape survives even
    /// when its bulk does not.
    pub max_session_mb: u64,
}

impl FileSinkOptions {
    /// The defaults, under a staging name of the caller's choosing.
    ///
    /// A `64 MiB` rotation, 50 sessions kept, a `256 MiB` cap per session, and
    /// the default directory; the staging name is the caller's because only it
    /// knows the pid and the start time.
    #[must_use]
    pub fn new(instance: String) -> Self {
        Self {
            dir: None,
            instance,
            rotate_mb: 64,
            keep_sessions: 50,
            max_session_mb: 256,
        }
    }
}

/// The HTTP export's configuration.
///
/// What the binary resolves from a `[[telemetry.sinks]]` table of type
/// `http`: the endpoint, the headers with their values read from the
/// environment, the batch and timeout figures, and the content classes the
/// sink captures.
#[derive(Clone, PartialEq, Eq)]
pub struct HttpSinkOptions {
    /// The endpoint the batches are posted to, over `http` or `https`.
    ///
    /// As configured; the sink parses it when it builds its client, and a
    /// URL that does not parse makes the sink unbuildable there.
    pub url: String,

    /// The configured headers with their values, resolved by the binary
    /// from the environment.
    ///
    /// Resolved before the sink is built, so the sink never reads the
    /// environment, and the hand-written [`Debug`] prints a header by
    /// name alone. Checked when the sink is built for a name or a value
    /// HTTP can carry: one it cannot skips the sink, named by the header
    /// alone.
    pub headers: Vec<(String, String)>,

    /// The configured headers whose variable the environment did not hold
    /// in a usable form.
    ///
    /// Each as the header's name and the variable's, with the reason it was
    /// not read — not set, set but empty, or not Unicode; the binary says
    /// them and skips the sink, since a header sent empty is worse than
    /// none.
    pub unset_headers: Vec<(String, String)>,

    /// Records per batch.
    ///
    /// 500 by default; a batch is posted once it holds this many records or
    /// once `batch_secs` has passed since its first.
    pub batch_records: usize,

    /// The longest a batch waits for its size, in seconds.
    ///
    /// 5 by default, counted from the batch's first record.
    pub batch_secs: u64,

    /// The bound on one request, in seconds.
    ///
    /// 10 by default; a request that outlives it is a transport error and
    /// goes through the retry ladder.
    pub timeout_secs: u64,

    /// The content classes the sink captures.
    ///
    /// Narrowing the global policy's: the sink records under the global
    /// detail, and a class listed here that the global policy does not
    /// capture still never reaches the wire, since the emitters withhold
    /// the field. `wire` is a valid name here as anywhere: a collector may
    /// ask for the exact request and response bodies, prompts included, and
    /// no default lists them.
    pub capture: BTreeSet<Capture>,
}

impl Default for HttpSinkOptions {
    fn default() -> Self {
        Self {
            url: String::new(),
            headers: Vec::new(),
            unset_headers: Vec::new(),
            batch_records: 500,
            batch_secs: 5,
            timeout_secs: 10,
            capture: BTreeSet::new(),
        }
    }
}

/// An endpoint as the `Debug` of an export sink's options shows it: the
/// query and any user information masked, the rest as configured.
///
/// A query can carry a token and so can the `user:password@` before the
/// host; neither belongs in a panic message or a test's assertion output.
/// Slashes before the authority — a scheme-relative `//host/`, or a run of
/// them a parser walks past — are skipped before the authority is read, so
/// a scheme-less endpoint's credentials are masked as a schemed one's. A
/// scheme is recognised at the start alone: a `://` further in — a path
/// carrying another endpoint, as a collector's redirect path can — is not
/// a scheme delimiter, and the authority before it is masked as any
/// scheme-less endpoint's.
fn masked_endpoint(endpoint: &str) -> String {
    let (before_query, query) = endpoint.split_once('?').unwrap_or((endpoint, ""));
    let tail = if query.is_empty() { "" } else { "?<query>" };
    let (scheme, rest) = before_query
        .split_once("://")
        .filter(|(scheme, _)| is_scheme(scheme))
        .map_or((String::new(), before_query), |(scheme, rest)| {
            (format!("{scheme}://"), rest)
        });
    let rest = rest.trim_start_matches('/');
    let end = rest.find(['/', '#']).unwrap_or(rest.len());
    let (authority, path) = rest.split_at(end);
    let shown = match authority.rsplit_once('@') {
        Some((_, host)) => format!("<userinfo>@{host}"),
        None => authority.to_owned(),
    };
    format!("{scheme}{shown}{path}{tail}")
}

/// Whether `text` is a URI scheme.
///
/// A letter, then letters, digits, `+`, `-` and `.` alone — so a path
/// segment carrying a colon and slashes never reads as one.
fn is_scheme(text: &str) -> bool {
    let mut chars = text.chars();
    chars
        .next()
        .is_some_and(|first| first.is_ascii_alphabetic())
        && chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'))
}

impl std::fmt::Debug for HttpSinkOptions {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let url = masked_endpoint(&self.url);
        let headers: Vec<String> = self
            .headers
            .iter()
            .map(|(name, _)| format!("{name}: <set>"))
            .collect();
        f.debug_struct("HttpSinkOptions")
            .field("url", &url)
            .field("headers", &headers)
            .field("unset_headers", &self.unset_headers)
            .field("batch_records", &self.batch_records)
            .field("batch_secs", &self.batch_secs)
            .field("timeout_secs", &self.timeout_secs)
            .field("capture", &self.capture)
            .finish()
    }
}

/// The OTLP export's configuration.
///
/// What the binary resolves from a `[[telemetry.sinks]]` table of type
/// `otlp`: where the collector listens, over which protocol, whether the
/// metrics pipeline exports, the service name the resource carries, the
/// headers with their values resolved from the environment, and the
/// content classes the exporter may carry. The exporter is a layer on the
/// subscriber rather than a sink, so the binary reads these when it builds
/// the layer and nothing of them reaches a `Sink`.
#[derive(Clone, PartialEq, Eq, Default)]
pub struct OtlpSinkOptions {
    /// The collector's base endpoint, as configured.
    ///
    /// The exporter posts traces to `{endpoint}/v1/traces` and metrics to
    /// `{endpoint}/v1/metrics`; an `https://` endpoint is carried over
    /// rustls, the one TLS stack the binary ships.
    pub endpoint: String,

    /// The wire protocol the exporter speaks.
    ///
    /// `http` by default; `grpc` only in a build with the feature that
    /// speaks it, and refused with a notice in one without.
    pub protocol: Protocol,

    /// Whether, and how, the metrics pipeline exports.
    ///
    /// `pipeline` by default, the table's own default; the exporter's
    /// build maps it onto the `OpenTelemetry` layer's metrics mode.
    pub metrics: MetricsMode,

    /// The service name the resource carries.
    ///
    /// Every span and metric of the process is attributed to it in the
    /// collector; `dch` unless the table names another.
    pub service_name: String,

    /// Whether the table also carries the host's log events as a second
    /// OTLP signal.
    ///
    /// The table's `logs` key, `false` by default: the binary builds the logs
    /// pipeline only when it is set, and only in a build that has one.
    pub logs: bool,

    /// The configured headers with their values, resolved by the binary
    /// from the environment.
    ///
    /// Resolved as the http sink's and never printed by the `Debug`; the
    /// exporter puts them on every export request, so a collector behind
    /// authentication takes the credential it expects.
    pub headers: Vec<(String, String)>,

    /// The configured headers whose variable the environment did not hold
    /// in a usable form, each with the reason.
    ///
    /// As the http sink's, the reason said when the sink is refused.
    pub unset_headers: Vec<(String, String)>,

    /// The content classes the exporter may carry, narrowing the global
    /// policy.
    ///
    /// The classes whose spans the layer admits on `dch::content`, and the
    /// one that decides the prompt switch: a class the global policy does
    /// not capture never reaches the exporter, however it is listed here.
    pub capture: BTreeSet<Capture>,
}

impl std::fmt::Debug for LangfuseSinkOptions {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LangfuseSinkOptions")
            .field(
                "host",
                &self.host.as_deref().map_or(String::new(), masked_endpoint),
            )
            .field("traces", &self.traces)
            .finish()
    }
}

impl std::fmt::Debug for OtlpSinkOptions {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let headers: Vec<String> = self
            .headers
            .iter()
            .map(|(name, _)| format!("{name}: <set>"))
            .collect();
        f.debug_struct("OtlpSinkOptions")
            .field("endpoint", &masked_endpoint(&self.endpoint))
            .field("protocol", &self.protocol)
            .field("metrics", &self.metrics)
            .field("service_name", &self.service_name)
            .field("logs", &self.logs)
            .field("headers", &headers)
            .field("unset_headers", &self.unset_headers)
            .field("capture", &self.capture)
            .finish()
    }
}

/// The wire protocol the OTLP exporter speaks.
///
/// The table's `protocol` key, as the binary maps it; the exporter is built
/// over it and the lock's exporter client follows.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Protocol {
    /// OTLP over HTTP, protobuf bodies.
    ///
    /// `http` in a table, and the spelling a table gets when it names no
    /// protocol.
    #[default]
    Http,

    /// OTLP over gRPC.
    ///
    /// `grpc` in a table, and built only under the binary's
    /// `telemetry-otel-grpc` feature; a build without it skips the sink
    /// with a notice naming the feature.
    Grpc,
}

/// Whether, and how, the OTLP metrics pipeline exports.
///
/// The table's `metrics` key, as the binary maps it onto the layer's own
/// mode. The plain struct defaults to `Off`; the table's own default is
/// `pipeline`, so a table that names no `metrics` key gets the pipeline.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum MetricsMode {
    /// No meter and no metrics export.
    ///
    /// The trace alone; the counters stay in the process.
    #[default]
    Off,

    /// The loopctl metrics as attributes on the spans, and no pipeline.
    ///
    /// The numbers ride the spans the trace already carries.
    SpanAttributes,

    /// The metrics pipeline.
    ///
    /// A meter on the exporter's own metrics exporter, read on its clock;
    /// loopctl's series and the recorder's own ride it through the
    /// recorder's snapshots, each one exporting what moved since the last.
    Pipeline,
}

/// Which route carries a run's trace to Langfuse.
///
/// The `langfuse` sink's `traces` knob, resolved: the batch-ingest API
/// through this build's own envelopes, or the `otlp` sink pointed at the
/// instance's OTLP endpoint, with this sink sending the scores alone.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum LangfuseTraces {
    /// This build's own trace and observation envelopes over the
    /// batch-ingest API.
    ///
    /// The spelling a table gets when it names no `traces`; the route
    /// every Langfuse v3 instance, and a v4 instance in `legacy` or
    /// `dual` write mode, takes as it stands.
    #[default]
    Ingest,

    /// The `otlp` sink carries the trace; this sink sends the scores.
    ///
    /// The run's trace is the one the OTLP exporter ingests, and the
    /// scores name its `OpenTelemetry` trace id, each one request to the
    /// scores API — the batch accepts a score naming such a trace and
    /// never stores it. The route a v4 instance in its default
    /// `events_only` write mode is served whole on.
    Otel,
}

/// The Langfuse export's configuration.
///
/// What the binary resolves from a `[[telemetry.sinks]]` table of type
/// `langfuse`: where the instance listens, and which route carries the
/// trace. The keys are the environment's
/// (`LANGFUSE_PUBLIC_KEY`, `LANGFUSE_SECRET_KEY`) and are read by the
/// exporter's own configuration at build time, so they never enter these
/// options; the sink has no `capture` list, since the native route carries
/// metadata only.
#[derive(Clone, PartialEq, Eq, Default)]
pub struct LangfuseSinkOptions {
    /// The instance's base URL as the table gives it.
    ///
    /// `None` when the table omitted it: the exporter then takes
    /// `LANGFUSE_HOST` from the environment and then its own default. The
    /// options print the table's word alone, never a key.
    pub host: Option<String>,

    /// Which route carries a run's trace, as the table's `traces` gives it.
    ///
    /// `Ingest` when the table omits the key.
    pub traces: LangfuseTraces,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detail_orders_off_below_lifecycle_below_full_below_trace() {
        let chain = [Detail::Off, Detail::Lifecycle, Detail::Full, Detail::Trace];
        for pair in chain.windows(2) {
            assert!(pair[0] < pair[1], "{:?} < {:?}", pair[0], pair[1]);
        }
        for detail in chain {
            let policy = ContentPolicy::with_default_capture(detail);
            for kind in Kind::ALL.iter().copied() {
                let expected = detail >= kind.min_detail();
                assert_eq!(
                    policy.records(kind),
                    expected
                        && kind
                            .content_class()
                            .is_none_or(|class| policy.captures(class)),
                    "{kind:?} at {detail:?}"
                );
            }
        }
    }

    #[test]
    fn a_class_is_captured_only_from_full_up() {
        // The set is consulted from `full` up: at `lifecycle` every class
        // answers false however it is listed, so a gated field is withheld
        // there whatever the configuration says.
        for class in [
            Capture::Prompts,
            Capture::Responses,
            Capture::ToolIo,
            Capture::Deltas,
            Capture::Input,
            Capture::Env,
            Capture::Wire,
        ] {
            let listed = ContentPolicy {
                detail: Detail::Lifecycle,
                capture: [class].into_iter().collect(),
            };
            assert!(
                !listed.captures(class),
                "{class:?}: listed, and still not captured at lifecycle"
            );
            let full = ContentPolicy {
                detail: Detail::Full,
                capture: [class].into_iter().collect(),
            };
            assert!(
                full.captures(class),
                "{class:?}: listed and captured at full"
            );
            let unlisted = ContentPolicy {
                detail: Detail::Full,
                capture: BTreeSet::new(),
            };
            assert!(
                !unlisted.captures(class),
                "{class:?}: not listed, not captured at full"
            );
        }
    }

    #[test]
    fn the_default_capture_set_is_prompts_responses_tool_io_and_env() {
        // The safety-relevant core of `full`: the operator's words, the
        // model's answers, tool I/O and the environment are captured, and
        // the raw deltas and the keystrokes are not, until asked for by name.
        let policy = ContentPolicy::with_default_capture(Detail::Full);
        let captured: Vec<Capture> = policy.capture.iter().copied().collect();
        assert_eq!(
            captured,
            vec![
                Capture::Prompts,
                Capture::Responses,
                Capture::ToolIo,
                Capture::Env
            ],
            "exactly these four, in the set's order"
        );
        assert!(
            !policy.captures(Capture::Deltas),
            "the raw deltas are not captured by default"
        );
        assert!(!policy.captures(Capture::Input), "nor the keystrokes");
        assert!(
            !policy.captures(Capture::Wire),
            "nor the wire bodies, at any detail until listed"
        );
    }

    #[test]
    fn the_wire_class_is_the_operators_opt_in_and_needs_no_other() {
        // Listed at `full`, the wire bodies are captured — and the class
        // stands alone: a policy listing only `wire` captures it while the
        // prompt class stays withheld, since a wire body is the prompt by
        // definition and the operator asked for it by name.
        let wire_only = ContentPolicy {
            detail: Detail::Full,
            capture: [Capture::Wire].into_iter().collect(),
        };
        assert!(wire_only.captures(Capture::Wire), "listed, and at full");
        assert!(
            !wire_only.captures(Capture::Prompts),
            "the wire class does not turn the prompt class on"
        );
        let mut listed = ContentPolicy::with_default_capture(Detail::Full);
        listed.capture.insert(Capture::Wire);
        assert!(
            listed.captures(Capture::Wire),
            "a default set plus the class"
        );
    }

    #[test]
    fn span_records_are_recorded_from_full_not_lifecycle() {
        // The nesting the Detail docs state: `lifecycle` is the run's shape
        // without the engine's own span open and close; those join at `full`.
        assert!(
            !ContentPolicy::with_default_capture(Detail::Lifecycle).records(Kind::TraceSpan),
            "no span records at lifecycle"
        );
        assert!(
            ContentPolicy::with_default_capture(Detail::Full).records(Kind::TraceSpan),
            "span records from full"
        );
    }

    #[test]
    fn a_masked_endpoint_hides_the_query_and_the_whole_userinfo() {
        // The query goes whole; the userinfo goes whole, up to the last
        // `@` — a password may hold an unencoded one, and a split at the
        // first would print the rest of the credential as the host. An
        // endpoint with neither, or with an empty query, prints as it is.
        assert_eq!(masked_endpoint("https://h/x?t=1"), "https://h/x?<query>");
        assert_eq!(
            masked_endpoint("https://u:p@h/x?t=1"),
            "https://<userinfo>@h/x?<query>"
        );
        assert_eq!(
            masked_endpoint("https://admin:p@ss@collector.example/x"),
            "https://<userinfo>@collector.example/x",
            "the last @ separates the host"
        );
        assert_eq!(
            masked_endpoint("https://h/p@x"),
            "https://h/p@x",
            "no userinfo, an @ in the path"
        );
        assert_eq!(masked_endpoint("http://h:4318"), "http://h:4318");
        assert_eq!(
            masked_endpoint("//u:p@h/x"),
            "<userinfo>@h/x",
            "a scheme-relative endpoint's userinfo, masked as a schemed one's"
        );
        assert_eq!(
            masked_endpoint("//user:private@collector/redirect/https://example"),
            "<userinfo>@collector/redirect/https://example",
            "a `://` in the path is no scheme: the authority before it is masked"
        );
        assert_eq!(
            masked_endpoint("http://h:4318?"),
            "http://h:4318",
            "an empty query is no secret, and prints as none"
        );
        assert_eq!(
            masked_endpoint("h:4318"),
            "h:4318",
            "no scheme and no userinfo: nothing to mask"
        );
        assert_eq!(
            masked_endpoint("//user:example@collector/path"),
            "<userinfo>@collector/path",
            "a scheme-relative endpoint's credentials are masked as a schemed one's"
        );
        assert_eq!(
            masked_endpoint("https:///u:p@h/x"),
            "https://<userinfo>@h/x",
            "extra slashes before the authority still find it"
        );
        assert_eq!(
            masked_endpoint("u:p@h/x?t=1"),
            "<userinfo>@h/x?<query>",
            "a scheme-less value still carries its userinfo, and it is masked"
        );
        assert_eq!(
            masked_endpoint("h/x@y"),
            "h/x@y",
            "an at sign past the authority is path, not userinfo"
        );
        assert_eq!(
            masked_endpoint("https:///u:p@h/x?t=1"),
            "https://<userinfo>@h/x?<query>",
            "extra slashes before the authority hide nothing"
        );
    }

    #[test]
    fn the_otlp_options_debug_shows_no_value() {
        // As the http sink's: a header by name as `<set>`, the endpoint's
        // query and userinfo masked, and neither value anywhere.
        let otlp = OtlpSinkOptions {
            endpoint: "https://admin:p@ss@collector.example/x?token=q1".to_owned(),
            headers: vec![("Authorization".to_owned(), "s3cr3t".to_owned())],
            ..OtlpSinkOptions::default()
        };
        let text = format!("{otlp:?}");
        assert!(
            !text.contains("s3cr3t") && !text.contains("q1") && !text.contains("p@ss"),
            "no value printed: {text}"
        );
        assert!(
            text.contains("Authorization: <set>")
                && text.contains("<userinfo>@collector.example/x?<query>"),
            "the names and the masks: {text}"
        );
    }

    #[test]
    fn the_langfuse_options_debug_shows_no_value() {
        // As the otlp sink's: the host's query and userinfo masked, and
        // neither value anywhere — the table admits a host that carries
        // both, so the `Debug` is where they would otherwise print.
        let langfuse = LangfuseSinkOptions {
            host: Some("https://admin:p@ss@self.example/?key=q1".to_owned()),
            ..LangfuseSinkOptions::default()
        };
        let text = format!("{langfuse:?}");
        assert!(
            !text.contains("q1") && !text.contains("p@ss"),
            "no value printed: {text}"
        );
        assert!(
            text.contains("host: \"https://<userinfo>@self.example/?<query>\""),
            "the mask in the host's place: {text}"
        );
        let omitted = LangfuseSinkOptions {
            host: None,
            ..LangfuseSinkOptions::default()
        };
        let text = format!("{omitted:?}");
        assert!(
            text.contains("host: \"\""),
            "an omitted host prints empty: {text}"
        );
    }

    #[test]
    fn a_sink_capture_list_never_widens_the_global_policy() {
        // The narrowing rule, enforced: a class the global policy withholds
        // stays withheld for an http or otlp sink that lists it, whatever
        // the detail — the sink's list is intersected with the global set,
        // so the sink cannot turn on prompt capture the operator turned
        // off (the OTLP list feeds the process-wide prompt switch). A class
        // both lists name still passes.
        let mut global = ContentPolicy::with_default_capture(Detail::Full);
        global.capture.remove(&Capture::Prompts);
        let mut listed = HttpSinkOptions::default();
        listed.capture.insert(Capture::Prompts);
        listed.capture.insert(Capture::Responses);
        let http = SinkOptions::Http(listed).policy(&global);
        assert_eq!(http.detail, Detail::Full, "the detail is the global one's");
        assert!(
            !http.captures(Capture::Prompts),
            "the sink lists prompts; the global policy withholds them: they stay withheld"
        );
        assert!(
            http.captures(Capture::Responses),
            "a class both lists name passes"
        );
        let mut listed = OtlpSinkOptions::default();
        listed.capture.insert(Capture::Prompts);
        let otlp = SinkOptions::Otlp(listed).policy(&global);
        assert!(
            !otlp.captures(Capture::Prompts),
            "the otlp list, which feeds the prompt switch, cannot widen the global policy either"
        );
        assert!(
            otlp.capture.is_empty(),
            "and holds only what the global set admits: {:?}",
            otlp.capture
        );
    }

    #[test]
    fn the_otlp_sink_narrows_the_global_policy_to_its_own_list() {
        // The otlp arm keeps the classes its list names under the global
        // detail, and nothing else; at `lifecycle`, which captures no
        // class, the list captures nothing however long it is — the rule
        // the exporter's content decisions are read through.
        let mut otlp = OtlpSinkOptions::default();
        otlp.capture.insert(Capture::Responses);
        otlp.capture.insert(Capture::Env);
        let policy = SinkOptions::Otlp(otlp.clone())
            .policy(&ContentPolicy::with_default_capture(Detail::Full));
        assert_eq!(policy.detail, Detail::Full, "the global detail");
        assert!(policy.captures(Capture::Responses) && policy.captures(Capture::Env));
        assert!(
            !policy.captures(Capture::Prompts) && !policy.captures(Capture::ToolIo),
            "and no class the list leaves out"
        );
        otlp.capture.insert(Capture::Prompts);
        let policy =
            SinkOptions::Otlp(otlp).policy(&ContentPolicy::with_default_capture(Detail::Lifecycle));
        assert!(
            !policy.captures(Capture::Prompts) && !policy.captures(Capture::Responses),
            "nothing widens past the global detail: the exporter reads this policy"
        );
    }

    #[test]
    fn an_export_sink_keeps_the_detail_and_only_its_own_capture_list() {
        let global = ContentPolicy::with_default_capture(Detail::Full);
        assert_eq!(
            SinkOptions::File(FileSinkOptions::new("x".to_string())).policy(&global),
            global,
            "the file sink keeps the global policy as is"
        );
        for sink in [
            SinkOptions::Http(HttpSinkOptions::default()),
            SinkOptions::Otlp(OtlpSinkOptions::default()),
            SinkOptions::Langfuse(LangfuseSinkOptions::default()),
        ] {
            let policy = sink.policy(&global);
            assert_eq!(policy.detail, Detail::Full, "the detail travels");
            assert!(
                policy.capture.is_empty(),
                "and a list-less export sink keeps no class"
            );
            assert!(
                !policy.records(Kind::TurnHistory),
                "a prompts record stays home"
            );
            assert!(!policy.captures(Capture::Env), "the environment stays home");
            assert!(policy.records(Kind::TurnEnd), "metadata still goes");
        }
    }

    #[test]
    fn coalesced_deltas_are_recorded_at_full_by_default() {
        // A delta record is model output, so it is a `responses` record of
        // `full` detail: captured with the class, which the default set has,
        // and refused without it — and content the session cap can refuse.
        let policy = ContentPolicy::with_default_capture(Detail::Full);
        assert!(
            policy.records(Kind::ModelTextDelta),
            "the coalesced form is a `full` record, and `responses` is captured by default"
        );
        assert!(
            policy.records(Kind::ModelThinkingDelta),
            "the thinking deltas likewise"
        );
        assert_eq!(
            Kind::ModelTextDelta.content_class(),
            Some(Capture::Responses),
            "of the responses class"
        );
        assert_eq!(
            Kind::ModelThinkingDelta.content_class(),
            Some(Capture::Responses),
            "the thinking deltas are of the responses class"
        );
        assert!(
            Kind::ModelTextDelta.is_content_bearing(),
            "so the session cap can refuse it"
        );
        let without = ContentPolicy {
            detail: Detail::Full,
            capture: [Capture::Prompts, Capture::ToolIo, Capture::Env]
                .into_iter()
                .collect(),
        };
        assert!(
            !without.records(Kind::ModelTextDelta),
            "none without `responses`"
        );
        assert!(
            without.records(Kind::ModelStream),
            "the stream's metadata beside it still flows"
        );
        let lifecycle = ContentPolicy::with_default_capture(Detail::Lifecycle);
        assert!(
            !lifecycle.records(Kind::ModelTextDelta),
            "and not a `lifecycle` one"
        );
    }

    #[test]
    fn a_record_level_class_is_skipped_unless_captured() {
        let mut policy = ContentPolicy {
            detail: Detail::Full,
            capture: [Capture::Responses, Capture::ToolIo, Capture::Env]
                .into_iter()
                .collect(),
        };
        assert!(!policy.records(Kind::TurnHistory), "prompts not captured");
        policy.capture.insert(Capture::Prompts);
        assert!(
            policy.records(Kind::TurnHistory),
            "and recorded once prompts are"
        );
        assert!(
            policy.records(Kind::TurnEnd),
            "an ungated record needs no class"
        );
    }
}
