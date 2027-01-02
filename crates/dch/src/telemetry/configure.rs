//! The conversion of `[telemetry]` into the recorder's options, and the
//! one call that starts the recorder and loads the layers once the
//! configuration is known.
//!
//! The conversion is deterministic — a configuration, the flags, what the
//! process knows about itself and the environment's header variables go
//! in, the options come out — so every rule it applies is pinned without a
//! recorder; the headers are the one reading of the environment, made
//! once at the mapping for every export sink. The call itself builds
//! the sinks the options name, spawns the recorder, and replaces the
//! subscriber's slot with the log layer as `json_logs` asks for it, the
//! relay over the recorder's handle and loopctl's metrics layer under its
//! own filter. The call ends by opening the session's envelope —
//! `session.open`, `session.config` and, on a resume, `session.resume` —
//! once the recorder stands.

#[cfg(feature = "telemetry-otel-logs")]
use opentelemetry_sdk::logs::SdkLoggerProvider;
use std::path::{Path, PathBuf};
use std::sync::Arc;
#[cfg(feature = "telemetry-otel")]
use std::sync::Mutex;

use chrono::{DateTime, Utc};
use dch_config::{
    CaptureConfig, DchConfig, DetailConfig, LangfuseTracesConfig, LogsConfig, MetricsModeConfig,
    ProtocolConfig, SinkConfig,
};
#[cfg(feature = "telemetry-otel")]
use dch_telemetry::ExportFlush;
#[cfg(feature = "telemetry-http")]
use dch_telemetry::HttpSink;
use dch_telemetry::config::{
    FileSinkOptions, HttpSinkOptions, LangfuseSinkOptions, LangfuseTraces, MetricsMode,
    OtlpSinkOptions, Protocol,
};
use dch_telemetry::{
    Capture, ContentPolicy, Detail, FileSink, Hooks, Recorder, Redaction, RelayLayer, Sink,
    SinkOptions, SinkReporter, TelemetryHandle, TelemetryOptions,
};

use super::export;
use loopctl::metrics::{MetricsLayer, MetricsObserver, MetricsRegistry};
#[cfg(feature = "telemetry-langfuse")]
use loopctl_langfuse::{
    LangfuseConfig, LangfuseGuard, LangfuseInstallError, LangfuseLayer, TraceRoute,
};

use super::EnvLookup;
use super::install::{ExportLayers, TracingInstall};
use super::session::{self, Mode};
use crate::args::Args;
use crate::resume::ResumeControl;

/// What one process knows about itself when it configures the recorder.
///
/// The pid and the start time name the staging directory the file sink
/// writes under until a session is known, so two processes never share
/// one; the config directory is where the default telemetry root lives.
pub(crate) struct Instance {
    /// The process id.
    ///
    /// Half of the staging name: two processes starting in the same
    /// millisecond still stage under different directories.
    pub pid: u32,

    /// When the process started.
    ///
    /// The other half of the staging name, in Unix milliseconds; the
    /// wall clock rather than a monotonic one, so the name reads as a
    /// time in a directory listing.
    pub started: DateTime<Utc>,

    /// The directory `.dch` resolves to for this run.
    ///
    /// Where the file sink puts its `telemetry` tree when the
    /// configuration names no directory: the default root's parent.
    pub config_dir: PathBuf,

    /// The mode the process runs in, as `session.open` names it.
    ///
    /// The TUI and headless each construct their instance with their own;
    /// the staging name does not carry it, since one process runs one mode.
    pub mode: Mode,
}

impl Instance {
    /// This process, read now.
    ///
    /// The one construction the binary makes: the pid from the OS, the
    /// start from the clock, the config directory from the home, and the
    /// mode the caller names. Read at `configure`, so a run's staging name
    /// carries the moment its recorder started rather than the moment the
    /// process launched.
    pub(crate) fn now(mode: Mode) -> Self {
        Self {
            pid: std::process::id(),
            started: Utc::now(),
            config_dir: dch_config::config_dir(),
            mode,
        }
    }

    /// The staging name: the pid and the start time in Unix milliseconds.
    ///
    /// One directory name, no separators, so the file sink can make it
    /// under `pending/` without validating a path; the sink suffixes a
    /// counter of its own for a session switch within the process.
    fn staging_name(&self) -> String {
        format!("{}-{}", self.pid, self.started.timestamp_millis())
    }
}

#[cfg(test)]
/// Build the recorder's options from the configuration and the flags.
///
/// The one place `[telemetry]` becomes [`TelemetryOptions`]: the detail
/// and the capture classes map one to one, `--telemetry` overrides the
/// detail and guarantees a file sink when the configuration lists none, a
/// detail above `off` with no sink listed means the default file sink, the
/// redaction follows `redact_secrets`, and every buffer and timer is
/// carried over as the configuration validated it.
pub(crate) fn options_from(
    config: &DchConfig,
    args: &Args,
    instance: &Instance,
) -> TelemetryOptions {
    options_from_with(config, args, instance, &process_env)
}

/// The process environment, as a run reads it.
///
/// # Errors
///
/// As [`std::env::var`]: the variable absent, or not Unicode.
fn process_env(variable: &str) -> Result<String, std::env::VarError> {
    std::env::var(variable)
}

/// The options over `lookup` for the header variables.
///
/// A run reads the process environment; a pin hands a table of its own, so
/// no two tests write and read the same variable on parallel threads.
pub(crate) fn options_from_with(
    config: &DchConfig,
    args: &Args,
    instance: &Instance,
    lookup: EnvLookup<'_>,
) -> TelemetryOptions {
    let detail = effective_detail(config, args);
    let mut options = TelemetryOptions::defaults();
    options.policy.detail = detail;
    options.policy.capture = config
        .telemetry
        .capture
        .iter()
        .copied()
        .map(capture_of)
        .collect();
    options.redaction = if config.security.redact_secrets {
        Redaction::Common
    } else {
        Redaction::Off
    };
    options.max_field_bytes = config.telemetry.max_field_bytes;
    options.queue = config.telemetry.queue;
    options.flush_ms = config.telemetry.flush_ms;
    options.snapshot_secs = config.telemetry.snapshot_secs;
    options.sinks = sinks_from(config, detail, instance, lookup);
    options
}

/// The detail in force: the flag's, else the configuration's.
///
/// The flag wins outright, not as a floor: `--telemetry=lifecycle` on a
/// configuration at `full` records at `lifecycle`, because the operator
/// asked for that run and nothing else.
fn effective_detail(config: &DchConfig, args: &Args) -> Detail {
    args.telemetry
        .map_or_else(|| detail_of(config.telemetry.detail), detail_of)
}

/// The crate's detail, from the configuration's spelling.
///
/// The configuration's spelling and the recorder's are two types, so the
/// four levels are mapped by hand here, once, where a new level on either
/// side fails to compile.
fn detail_of(detail: DetailConfig) -> Detail {
    match detail {
        DetailConfig::Off => Detail::Off,
        DetailConfig::Lifecycle => Detail::Lifecycle,
        DetailConfig::Full => Detail::Full,
        DetailConfig::Trace => Detail::Trace,
    }
}

/// The crate's capture class, from the configuration's spelling.
///
/// One arm per class, as [`detail_of`] maps the levels: an exhaustive
/// match keeps the two lists the same length.
fn capture_of(class: CaptureConfig) -> Capture {
    match class {
        CaptureConfig::Prompts => Capture::Prompts,
        CaptureConfig::Responses => Capture::Responses,
        CaptureConfig::ToolIo => Capture::ToolIo,
        CaptureConfig::Deltas => Capture::Deltas,
        CaptureConfig::Input => Capture::Input,
        CaptureConfig::Env => Capture::Env,
        CaptureConfig::Wire => Capture::Wire,
    }
}

/// The sinks the configuration lists, or the default file sink.
///
/// None listed with a detail above `off` means one file sink with every
/// option at its default — the rule the configuration's docs point at.
/// The export sinks are carried by name; which of them this build can
/// open is decided when the sinks are built, not here.
fn sinks_from(
    config: &DchConfig,
    detail: Detail,
    instance: &Instance,
    lookup: EnvLookup<'_>,
) -> Vec<SinkOptions> {
    let sinks: Vec<SinkOptions> = config
        .telemetry
        .sinks
        .iter()
        .map(|sink| sink_of(sink, instance, lookup))
        .collect();
    if sinks.is_empty() && detail > Detail::Off {
        return vec![SinkOptions::File(FileSinkOptions::new(
            instance.staging_name(),
        ))];
    }
    sinks
}

/// One configured sink, in the crate's vocabulary.
///
/// A file sink carries its four knobs across as they are; the http sink
/// carries its table across through `http_options`, which reads each
/// header's variable now; the otlp sink carries its table across as the
/// exporter's options, for the binary to build or refuse; the langfuse sink
/// carries its host and its trace route, its keys being the environment's.
fn sink_of(sink: &SinkConfig, instance: &Instance, lookup: EnvLookup<'_>) -> SinkOptions {
    match sink {
        SinkConfig::File {
            dir,
            rotate_mb,
            keep_sessions,
            max_session_mb,
        } => SinkOptions::File(FileSinkOptions {
            dir: dir.clone(),
            instance: instance.staging_name(),
            rotate_mb: *rotate_mb,
            keep_sessions: *keep_sessions,
            max_session_mb: *max_session_mb,
        }),
        SinkConfig::Http {
            url,
            headers_env,
            batch_records,
            batch_secs,
            timeout_secs,
            capture,
        } => SinkOptions::Http(http_options(
            url,
            headers_env,
            *batch_records,
            *batch_secs,
            *timeout_secs,
            capture,
            lookup,
        )),
        SinkConfig::Otlp {
            endpoint,
            protocol,
            metrics,
            service_name,
            logs,
            headers_env,
            capture,
        } => SinkOptions::Otlp(otlp_options(
            &OtlpTable {
                endpoint,
                protocol: *protocol,
                metrics: *metrics,
                service_name,
                logs: *logs == LogsConfig::On,
                headers_env,
                capture,
            },
            lookup,
        )),
        SinkConfig::Langfuse { host, traces } => SinkOptions::Langfuse(LangfuseSinkOptions {
            host: host.clone(),
            traces: match traces {
                LangfuseTracesConfig::Ingest => LangfuseTraces::Ingest,
                LangfuseTracesConfig::Otel => LangfuseTraces::Otel,
            },
        }),
    }
}

/// The http sink's options from its table, each header read from the
/// environment here and now.
///
/// The value is resolved once, at this mapping, so neither the sink nor
/// any later code reads the environment for it. A variable the environment
/// does not hold — or holds empty, or in text that is not Unicode — is
/// kept beside the resolved headers, by the header's name and the
/// variable's with the reason, for `build_sinks_with` to say and to skip the
/// sink by: a header sent empty would be a credential the collector
/// rejects. The capture list maps class by class, as [`capture_of`] spells
/// them.
fn http_options(
    url: &str,
    headers_env: &std::collections::BTreeMap<String, String>,
    batch_records: usize,
    batch_secs: u64,
    timeout_secs: u64,
    capture: &[CaptureConfig],
    lookup: EnvLookup<'_>,
) -> HttpSinkOptions {
    let mut options = HttpSinkOptions {
        url: url.to_owned(),
        batch_records,
        batch_secs,
        timeout_secs,
        ..HttpSinkOptions::default()
    };
    options.capture = capture.iter().copied().map(capture_of).collect();
    let (headers, unset_headers) = resolve_headers(headers_env, lookup);
    options.headers = headers;
    options.unset_headers = unset_headers;
    options
}

/// The headers an export sink's table resolves to.
///
/// The usable ones with their values, and the ones left unread with the
/// reason — as the builder of either sink reads them.
type ResolvedHeaders = (Vec<(String, String)>, Vec<(String, String)>);

/// Read each configured header's variable from the environment here and
/// now, for an export sink.
///
/// The one resolution for the http and the otlp sinks: a variable the
/// environment holds becomes the header's value; one it does not hold —
/// or holds empty, or in text that is not Unicode — is kept beside the
/// resolved headers by the header's name and the variable's with the
/// reason, for the builder to say and to skip the sink by.
fn resolve_headers(
    headers_env: &std::collections::BTreeMap<String, String>,
    lookup: EnvLookup<'_>,
) -> ResolvedHeaders {
    let mut headers = Vec::new();
    let mut unset = Vec::new();
    for (name, variable) in headers_env {
        let why = match lookup(variable) {
            Ok(value) if value.is_empty() => Some("is set but empty"),
            Ok(value) => {
                headers.push((name.clone(), value));
                None
            }
            Err(std::env::VarError::NotPresent) => Some("is not set"),
            Err(std::env::VarError::NotUnicode(_)) => Some("holds text that is not Unicode"),
        };
        if let Some(why) = why {
            unset.push((name.clone(), format!("{variable}, which {why}")));
        }
    }
    (headers, unset)
}

/// An OTLP table's keys as the loader read them, for [`otlp_options`].
///
/// The borrow the mapping reads: nothing is cloned here that the options do
/// not come to own, and the headers resolve through the lookup at the mapping.
struct OtlpTable<'a> {
    /// The collector's base URL.
    ///
    /// `http://localhost:4318` unless the table named one.
    endpoint: &'a str,
    /// The transport the exporter speaks.
    ///
    /// `http` or `grpc`, as the table spells it.
    protocol: ProtocolConfig,
    /// How run and subsystem metrics reach the collector.
    ///
    /// `pipeline` unless the table narrows it.
    metrics: MetricsModeConfig,
    /// The service name the resource carries.
    ///
    /// `dch` unless the table names the identity a collector groups under.
    service_name: &'a str,
    /// Whether the table also carries the host's log events.
    ///
    /// `false` unless the table asks; the binary builds the logs pipeline
    /// only when it does, and only in a build that has one.
    logs: bool,
    /// A header name to the environment variable that holds its value.
    ///
    /// Resolved here and now, through the lookup.
    headers_env: &'a std::collections::BTreeMap<String, String>,
    /// The content classes the exporter may carry.
    ///
    /// Narrowing the global policy, class by class.
    capture: &'a [CaptureConfig],
}

/// The OTLP exporter's options from its table, its headers resolved as the
/// http sink's are.
///
/// The protocol and the metrics mode map class by class; a `grpc` table
/// is carried as asked, and the builder refuses it in a build without the
/// feature that speaks it.
fn otlp_options(table: &OtlpTable<'_>, lookup: EnvLookup<'_>) -> OtlpSinkOptions {
    let OtlpTable {
        endpoint,
        protocol,
        metrics,
        service_name,
        logs,
        headers_env,
        capture,
    } = table;
    let (headers, unset_headers) = resolve_headers(headers_env, lookup);
    OtlpSinkOptions {
        endpoint: (*endpoint).to_owned(),
        protocol: match *protocol {
            ProtocolConfig::Http => Protocol::Http,
            ProtocolConfig::Grpc => Protocol::Grpc,
        },
        metrics: match *metrics {
            MetricsModeConfig::Off => MetricsMode::Off,
            MetricsModeConfig::SpanAttributes => MetricsMode::SpanAttributes,
            MetricsModeConfig::Pipeline => MetricsMode::Pipeline,
        },
        service_name: (*service_name).to_owned(),
        logs: *logs,
        headers,
        unset_headers,
        capture: capture.iter().copied().map(capture_of).collect(),
    }
}

/// Start the recorder and load the layers: the one call each mode makes
/// once its configuration is known.
///
/// The sinks the options name are built, the recorder is spawned over
/// them, and the slot is replaced with the log layer as `json_logs` asks
/// for it and, when the recorder is live, the relay over its handle. A
/// run at `off` builds no sink at all — no directory, no file — and gets
/// the disabled handle back; so does a run every sink of which was left
/// out, since a recorder over no sink would queue every admitted record
/// for nothing and give the skips' own warning no file to land in; so does
/// a run whose only export table could not be built. A sink this build
/// cannot open is skipped with one warning naming it — said
/// once the layers stand, so a standing relay takes it into the run's own
/// file — and reported to the operator too, since a sink that could not
/// open is telemetry silently off for the run. The recorder's own word to
/// the operator mid-session — a sink that cannot file its records under the
/// session — goes through `reporter`, the ear the mode chooses: the
/// terminal's line in headless, the display's notice in the TUI, whose
/// terminal is the drawing. A live recorder is spawned with loopctl's
/// metrics hooked in — one observer and one registry for the process, so
/// every snapshot carries their rollup — and the slot then holds the relay,
/// loopctl's metrics layer after it — the one listener of
/// `loopctl::metrics` — and, when an exporter was built over them, its
/// layer too, the Langfuse route's with its loss counter beside it. Once
/// the recorder stands, the session's
/// three opening records are written before the call returns —
/// `session.open`, `session.config` and, when `control` resumes a session,
/// `session.resume`.
pub(crate) fn configure(
    install: &TracingInstall,
    config: &DchConfig,
    args: &Args,
    instance: &Instance,
    reporter: SinkReporter,
    control: &ResumeControl,
) -> TelemetryHandle {
    configure_with(
        install,
        config,
        args,
        instance,
        reporter,
        control,
        &process_env,
    )
}

/// [`configure`] over `lookup` for every variable the sinks read.
///
/// The one entrance for a run, which reads the process environment, and
/// for a pin, which hands a table of its own: the headers' variables and
/// the Langfuse keys all come through it, so no test writes the
/// environment its siblings read on parallel threads.
pub(crate) fn configure_with(
    install: &TracingInstall,
    config: &DchConfig,
    args: &Args,
    instance: &Instance,
    reporter: SinkReporter,
    control: &ResumeControl,
    lookup: EnvLookup<'_>,
) -> TelemetryHandle {
    let options = options_from_with(config, args, instance, lookup);
    let mut said: Vec<(&'static str, String)> = Vec::new();
    let mut notes: Vec<String> = Vec::new();
    let (sinks, exporter, langfuse, relay_served) = if options.policy.detail == Detail::Off {
        (
            Vec::new(),
            None,
            None,
            ContentPolicy {
                detail: Detail::Off,
                capture: std::collections::BTreeSet::new(),
            },
        )
    } else {
        build_sinks_with(
            &options,
            &instance.config_dir,
            &mut said,
            lookup,
            &mut notes,
        )
    };
    let redaction = options.redaction;
    let max_field_bytes = options.max_field_bytes;
    let exporter_policy = exporter
        .clone()
        .map(|otlp| SinkOptions::Otlp(otlp).policy(&options.policy));
    #[cfg(feature = "telemetry-langfuse")]
    let langfuse_config = langfuse.map(|LangfuseOptions::Built(config)| *config);
    let mut registry: Option<Arc<MetricsRegistry>> = None;
    let mut extra_layers: ExportLayers = Vec::new();
    #[cfg(feature = "telemetry-otel-logs")]
    let mut logs: Option<opentelemetry_sdk::logs::SdkLoggerProvider> = None;
    #[cfg(all(feature = "telemetry-otel", not(feature = "telemetry-otel-logs")))]
    let mut logs: Option<()> = None;
    #[cfg(not(feature = "telemetry-otel"))]
    let logs: Option<()> = None;
    #[cfg(feature = "telemetry-langfuse")]
    let anything_to_build = exporter.is_some() || langfuse_config.is_some();
    #[cfg(not(feature = "telemetry-langfuse"))]
    let (anything_to_build, _) = (exporter.is_some(), langfuse);
    let (handle, _join, exporter_stood) = if sinks.is_empty() && !anything_to_build {
        (TelemetryHandle::disabled(), None, false)
    } else {
        let (agent, store) = metrics_hooks();
        #[cfg(feature = "telemetry-otel")]
        let hooks: MetricsHooks = (Arc::clone(&agent), Arc::clone(&store));
        #[cfg(not(feature = "telemetry-otel"))]
        let exporter_layer: Option<export::SharedOtel> = None;
        #[cfg(feature = "telemetry-otel")]
        let exporter_layer = match exporter {
            Some(otlp) => {
                let policy = SinkOptions::Otlp(otlp.clone()).policy(&options.policy);
                match export::build(&otlp, &policy, hooks.0, hooks.1, lookup) {
                    Ok(layer) => {
                        logs = logs_beside(&otlp, &policy, &mut extra_layers, &mut said, lookup);
                        Some(layer)
                    }
                    Err(text) => {
                        said.push((
                            "otlp",
                            format!("the otlp sink could not be built and is skipped: {text}"),
                        ));
                        None
                    }
                }
            }
            None => None,
        };
        #[cfg(feature = "telemetry-langfuse")]
        let langfuse_built = match langfuse_config {
            Some(config) => match langfuse_layer(config, Arc::clone(&agent)) {
                Ok(built) => Some(built),
                Err(text) => {
                    said.push((
                        "langfuse",
                        format!("the langfuse sink could not be built and is skipped: {text}"),
                    ));
                    None
                }
            },
            None => None,
        };
        #[cfg(not(feature = "telemetry-langfuse"))]
        let langfuse_built: Option<()> = None;
        if sinks.is_empty() && exporter_layer.is_none() && langfuse_built.is_none() {
            (TelemetryHandle::disabled(), None, false)
        } else {
            let hooks = Hooks {
                agent: Some(Arc::clone(&agent)),
                registry: Some(Arc::clone(&store)),
            };
            registry = Some(Arc::clone(&store));
            let (handle, join) = spawn_recorder(options, sinks, Some(reporter), hooks);
            let exporter_stood = arm_exporters(
                install,
                &handle,
                &(Arc::clone(&agent), Arc::clone(&store)),
                exporter_layer,
                langfuse_built,
                &mut extra_layers,
                logs,
            );
            (handle, join, exporter_stood)
        }
    };
    let on_spans = |class: Capture| {
        exporter_policy
            .as_ref()
            .filter(|_| exporter_stood)
            .is_some_and(|policy| policy.captures(class))
    };
    let on_relay = |class: Capture| handle.is_on() && relay_served.captures(class);
    set_prompt_switch(on_relay(Capture::Prompts) || on_spans(Capture::Prompts));
    set_content_switches(
        on_spans(Capture::Prompts) && on_spans(Capture::Responses),
        on_spans(Capture::ToolIo),
        redaction,
        max_field_bytes,
    );
    install.rebuild_log_layer(config.telemetry.json_logs, &config.telemetry.level);
    if handle.is_on() {
        let mut layers = layers_over(&handle, registry);
        layers.append(&mut extra_layers);
        install.set_layers(layers);
    }
    let resumed = match control {
        ResumeControl::Resumed(outcome) => Some(outcome.session_id),
        ResumeControl::Fresh { .. } => None,
    };
    session::open(
        &handle,
        instance.mode,
        args,
        resumed,
        Some(&instance.staging_name()),
    );
    session::config(&handle, config, args.config.config_path.as_deref());
    if let ResumeControl::Resumed(outcome) = control {
        session::resume(&handle, outcome);
    }
    for (sink, reason) in said {
        skipped(sink, &reason);
    }
    for reason in &notes {
        rotation_off(reason);
    }
    handle
}

/// The recorder's metrics hooks.
///
/// One observer and one registry, made together: every snapshot and the
/// exporter's layer must read the one pair.
type MetricsHooks = (Arc<MetricsObserver>, Arc<MetricsRegistry>);

/// Build the logs pipeline beside a trace exporter that stood, under the
/// exporter's own policy, and answer its provider.
///
/// The companion's one place: built here and only here, where
/// [`export::build`] answered `Ok`, so a table the exporter refuses — a
/// credential over cleartext, an endpoint it cannot parse — ships no logs
/// either. Whether it ships any at all is the table's `logs` key
/// ([`OtlpSinkOptions::logs`]): a plain table exports traces and metrics
/// alone, whatever the build has, and nothing is said. The layer joins the
/// extra layers and its provider is the caller's to shut down with the
/// exporter; `None` when the pipeline could not be built, which is said as
/// its own skip — a credential the logs' own environment variable states over
/// a cleartext endpoint among those refusals.
#[cfg(all(feature = "telemetry-otel", feature = "telemetry-otel-logs"))]
fn logs_beside(
    otlp: &OtlpSinkOptions,
    policy: &ContentPolicy,
    layers: &mut ExportLayers,
    said: &mut Vec<(&'static str, String)>,
    lookup: EnvLookup<'_>,
) -> Option<SdkLoggerProvider> {
    if !otlp.logs {
        return None;
    }
    match crate::telemetry::otel_logs::layers(otlp, policy, lookup) {
        Ok(built) => {
            layers.extend(built.layers);
            Some(built.provider)
        }
        Err(text) => {
            said.push((
                "otlp",
                format!("the otlp logs sink could not be built and is skipped: {text}"),
            ));
            None
        }
    }
}

/// [`logs_beside`] in a build without the logs pipeline.
///
/// Nothing stands beside the exporter, and a table that asked for the signal
/// is told it is not built here: the key is read in every build, so the
/// operator learns the feature is missing rather than wondering at a silent
/// collector. A plain table is not mentioned.
#[cfg(all(feature = "telemetry-otel", not(feature = "telemetry-otel-logs")))]
fn logs_beside(
    otlp: &OtlpSinkOptions,
    _policy: &ContentPolicy,
    _layers: &mut ExportLayers,
    said: &mut Vec<(&'static str, String)>,
    _lookup: EnvLookup<'_>,
) -> Option<()> {
    if otlp.logs {
        said.push((
            "otlp",
            "the otlp logs signal is skipped: not built in this build".to_string(),
        ));
    }
    None
}

/// Start the recorder the sinks and the exporters run on.
///
/// The one spawn, as the run's telemetry starts it; a pin makes the next
/// recorder fail to start the way the OS refusing its thread would, with
/// the disabled handle and no join.
fn spawn_recorder(
    options: TelemetryOptions,
    sinks: Vec<Box<dyn Sink>>,
    reporter: Option<SinkReporter>,
    hooks: Hooks,
) -> (TelemetryHandle, Option<std::thread::JoinHandle<()>>) {
    #[cfg(test)]
    if RECORDER_REFUSED.with(std::cell::Cell::get) {
        return (TelemetryHandle::disabled(), None);
    }
    Recorder::spawn_with_hooks(options, sinks, reporter, hooks)
}

#[cfg(test)]
thread_local! {
    /// Whether the next recorder [`spawn_recorder`] starts is refused.
    ///
    /// Set by the one pin that drives the refusal and cleared by it before
    /// it reads the switches; the thread's own, as the spawn is.
    static RECORDER_REFUSED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Fresh metrics hooks.
///
/// Made together, since every snapshot and the exporter's layer must read
/// the one pair.
fn metrics_hooks() -> MetricsHooks {
    (
        Arc::new(MetricsObserver::new()),
        Arc::new(MetricsRegistry::default()),
    )
}

/// Arm the exporters over a live handle, or shut them down unpublished
/// over a disabled one, answering whether the OTLP exporter stands.
///
/// A disabled handle — the OS refused the recorder's thread — discards a
/// flush callback handed to it, and a layer installed beside it would
/// export spans after telemetry reported itself off, with no shutdown left
/// to remove or flush it. So a disabled handle arms nothing: the exporter
/// is shut down where it was built, over its one copy, the logs provider
/// beside it, and the Langfuse guard is dropped off the runtime, which is
/// its shutdown; nothing reaches the slots or the handle. A live handle
/// arms them all, the logs provider handed to the flush that shuts the
/// exporter down. The answer is the one figure the span switches derive
/// from: a build nothing armed serves nobody, and a recorder that could not
/// start leaves them as a refused exporter does.
fn arm_exporters(
    install: &TracingInstall,
    handle: &TelemetryHandle,
    hooks: &MetricsHooks,
    exporter: Option<export::SharedOtel>,
    #[cfg(feature = "telemetry-langfuse")] langfuse: Option<LangfuseBuilt>,
    #[cfg(not(feature = "telemetry-langfuse"))] langfuse: Option<()>,
    layers: &mut ExportLayers,
    #[cfg(feature = "telemetry-otel-logs")] logs: Option<SdkLoggerProvider>,
    #[cfg(not(feature = "telemetry-otel-logs"))] logs: Option<()>,
) -> bool {
    #[cfg(not(feature = "telemetry-langfuse"))]
    let _ = langfuse;
    #[cfg(not(feature = "telemetry-otel-logs"))]
    let _ = logs;
    let (agent, registry) = hooks;
    if !handle.is_on() {
        #[cfg(feature = "telemetry-otel-logs")]
        if let Some(provider) = logs {
            tokio::task::spawn_blocking(move || {
                shut_logs(&provider, std::time::Duration::from_secs(5))
            });
        }
        #[cfg(feature = "telemetry-otel")]
        if let Some(exporter) = exporter {
            tokio::task::spawn_blocking(move || {
                if let Err(text) = exporter.shut_down() {
                    tracing::debug!(
                        target: "dch::telemetry",
                        %text,
                        "the exporter built for a recorder that could not start was not shut down cleanly"
                    );
                }
            });
        }
        #[cfg(feature = "telemetry-langfuse")]
        if let Some(LangfuseBuilt { guard, .. }) = langfuse {
            tokio::task::spawn_blocking(move || drop(guard));
        }
        return false;
    }
    #[cfg(feature = "telemetry-otel")]
    let stood = exporter.is_some();
    #[cfg(feature = "telemetry-otel")]
    if let Some(exporter) = exporter {
        arm_exporter(install, handle, agent, registry, exporter, logs);
    }
    #[cfg(not(feature = "telemetry-otel"))]
    let stood = {
        let _ = (install, exporter, agent, registry);
        false
    };
    #[cfg(feature = "telemetry-langfuse")]
    if let Some(built) = langfuse {
        arm_langfuse(handle, built, layers);
    }
    #[cfg(not(feature = "telemetry-langfuse"))]
    let _ = layers;
    stood
}

/// Put the built exporter in its slot and arm the exit's flush.
///
/// A clone of the layer stays with the flush, which empties the slot
/// before it shuts the one layer left down, once — a second flush finds
/// nothing to do. The logs provider rides with it and is shut down after
/// the exporter, within the flush's own bound ([`shut_logs`]): the global
/// subscriber is never dropped, so the layer's copy of the provider would
/// otherwise keep the batch tail from its collector until the process ends.
/// The metrics pushes — the periodic task's and the flush's final one — go
/// through [`arm_metrics_push`], one gate for both.
#[cfg(feature = "telemetry-otel")]
fn arm_exporter(
    install: &TracingInstall,
    handle: &TelemetryHandle,
    agent: &Arc<MetricsObserver>,
    registry: &Arc<MetricsRegistry>,
    exporter: export::SharedOtel,
    #[cfg(feature = "telemetry-otel-logs")] logs: Option<SdkLoggerProvider>,
    #[cfg(not(feature = "telemetry-otel-logs"))] logs: Option<()>,
) {
    let agent = Arc::clone(agent);
    let registry = Arc::clone(registry);
    let push: MetricsPush = Arc::new(move || {
        if let Err(error) = loopctl_otel::export_metrics(Some(&agent.snapshot()), &registry) {
            tracing::debug!(target: "dch::telemetry", "the metrics push failed: {error}");
        }
    });
    let flushed = Mutex::new(Some(exporter.clone()));
    let slot = install.otel_handle();
    let flush = arm_metrics_push(
        push,
        std::time::Duration::from_secs(10),
        move || {
            if slot.modify(|slot| *slot = None).is_err() {
                tracing::debug!(target: "dch::telemetry", "the exporter's slot is gone before its flush");
            }
        },
        move |bound| {
            let taken = flushed
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .take();
            let traces = taken.as_ref().map_or(Ok(()), export::SharedOtel::shut_down);
            finish_with_logs(logs.as_ref(), bound, traces)
        },
        || {},
    );
    install.set_otel(Some(exporter));
    handle.set_export_flush(flush);
}

/// The flush's last step with a logs provider beside the exporter: the
/// exporter's shutdown answered, the logs provider's within `bound`, and the
/// two results joined.
///
/// # Errors
///
/// Every failure either shutdown answered, joined with a semicolon; `Ok`
/// when neither did.
#[cfg(all(feature = "telemetry-otel", feature = "telemetry-otel-logs"))]
fn finish_with_logs(
    logs: Option<&SdkLoggerProvider>,
    bound: std::time::Duration,
    traces: Result<(), String>,
) -> Result<(), String> {
    let logs = logs.map_or(Ok(()), |provider| shut_logs(provider, bound));
    joined(traces, logs)
}

/// The flush's last step in a build without the logs pipeline: the
/// exporter's shutdown alone.
///
/// # Errors
///
/// The exporter's own failure.
#[cfg(all(feature = "telemetry-otel", not(feature = "telemetry-otel-logs")))]
fn finish_with_logs(
    _logs: Option<&()>,
    _bound: std::time::Duration,
    traces: Result<(), String>,
) -> Result<(), String> {
    traces
}

/// Shut the logs provider down within `bound`, which flushes its batch.
///
/// The exit's step for the logs pipeline, after the trace exporter's own:
/// the provider's bounded shutdown hands the batch processor what it still
/// holds, and the exit never waits past `bound` for it.
///
/// # Errors
///
/// The SDK's reason when the provider did not shut down cleanly within the
/// bound, in its words.
#[cfg(feature = "telemetry-otel-logs")]
fn shut_logs(provider: &SdkLoggerProvider, bound: std::time::Duration) -> Result<(), String> {
    provider
        .shutdown_with_timeout(bound)
        .map_err(|error| format!("the otlp logs provider did not shut down cleanly: {error}"))
}

/// Two shutdown results as one, each failure named beside the other.
///
/// Neither exporter's failure hides the other's: both are attempted whatever
/// the first answered, and the exit says them together.
///
/// # Errors
///
/// Every failure either shutdown answered, joined with a semicolon; `Ok`
/// when neither did.
#[cfg(feature = "telemetry-otel-logs")]
fn joined(traces: Result<(), String>, logs: Result<(), String>) -> Result<(), String> {
    let failed: Vec<String> = [traces.err(), logs.err()].into_iter().flatten().collect();
    if failed.is_empty() {
        Ok(())
    } else {
        Err(failed.join("; "))
    }
}

/// One push of the metrics as they stand.
///
/// The agent's snapshot recorded onto the pipeline's gauges — the whole of
/// what the periodic task and the flush's final push each do once, through
/// the gate [`arm_metrics_push`] keeps between them. Production records
/// through `loopctl_otel`; a pin's push lands its reading where the pin can
/// read the order back.
#[cfg(feature = "telemetry-otel")]
type MetricsPush = Arc<dyn Fn() + Send + Sync>;

/// What the exit's flush has done with the exporter's final operation.
///
/// Shared between every caller of the flush [`arm_metrics_push`] arms, behind
/// the one lock: the first to find it open takes the operation, a caller that
/// finds it running waits, and one that finds it done answers the stored
/// result. The operation runs exactly once however many exits race.
#[cfg(feature = "telemetry-otel")]
enum Flush {
    /// Nothing has run yet.
    ///
    /// The state at arming: the caller that finds it claims the operation by
    /// moving it to [`Flush::Running`] under the lock, and owns every step
    /// from the slot's clearing to the shutdown.
    Open,

    /// A caller is running the operation.
    ///
    /// The slot's clearing, the final push, and the shutdown are in flight on
    /// another thread; a caller that finds this waits on the condvar and runs
    /// nothing itself, so the shutdown never overtakes the push it follows.
    Running,

    /// The operation settled, with the shutdown's result.
    ///
    /// Stored once by the caller that ran it, and answered by every later
    /// caller as it stands: a second flush neither pushes nor shuts down,
    /// and reports what the one that did found.
    Done(Result<(), String>),
}

/// Arm the exporter's metrics pushes: a periodic task and the exit's final push, through one gate.
///
/// Both pushes write the same gauges and the final push's reading is the
/// newer one, so the two are serialized through one mutex. The periodic
/// task takes the gate for every push and stands down when it finds the
/// stopped flag under it; the flush sets the flag under the same gate
/// before its own push, so a periodic push already running completes
/// first and the final reading lands after it, and one that has not
/// started finds the flag and skips — the collector's last reading is
/// always the final push's, never a tick-old one that finished late.
///
/// The operation is one owner's: the first flush to arrive claims it under
/// the settled state's lock and runs its three steps in order — the periodic
/// task's abort and `before_final`, the slot's clearing; the final push
/// under the gate; `finish`, the exporter's shutdown — with that lock
/// released for the whole of it, so a second flush arriving meanwhile finds
/// the operation running and waits on the condvar until it settles. The
/// second answers the first's result and runs nothing itself: the shutdown
/// never runs over a push its caller did not make, and never before the
/// push it follows has landed. The settled state's lock is held only to
/// claim and to store, and the gate is never held across `finish`. A later
/// flush finds the operation done and answers its result. Should the
/// owner's operation panic, the state is settled with a failure before the
/// unwind resumes, so no waiter is left blocked on a thread that is gone. A
/// panic in the final push still gets the shutdown attempted once — the
/// exporter's slot was already cleared and the shutdown callback alone
/// holds the exporter — before the failure is published and the owner's own
/// panic resumed; a shutdown that panics in turn is logged and not retried.
/// `finish` is handed the bound the exit gave its flush, for the shutdowns
/// that take one — the logs provider's. `waiting` runs under the settled
/// state's lock, the moment before a caller parks on the condvar — a seam a
/// test uses to know the caller is in the wait path — and does nothing in
/// production.
#[cfg(feature = "telemetry-otel")]
fn arm_metrics_push(
    push: MetricsPush,
    every: std::time::Duration,
    before_final: impl Fn() + Send + Sync + 'static,
    finish: impl Fn(std::time::Duration) -> Result<(), String> + Send + Sync + 'static,
    waiting: impl Fn() + Send + Sync + 'static,
) -> ExportFlush {
    let stopped = Arc::new(Mutex::new(false));
    let periodic = tokio::runtime::Handle::try_current().ok().map(|runtime| {
        let stopped = Arc::clone(&stopped);
        let push = Arc::clone(&push);
        runtime.spawn(async move {
            let mut tick = tokio::time::interval(every);
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                tick.tick().await;
                let stand_down = {
                    let stopped = stopped
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    if *stopped {
                        true
                    } else {
                        push();
                        false
                    }
                };
                if stand_down {
                    return;
                }
            }
        })
    });
    let periodic = Mutex::new(periodic.map(|task| task.abort_handle()));
    let flush = Arc::new((Mutex::new(Flush::Open), std::sync::Condvar::new()));
    Arc::new(move |bound| {
        {
            let (settled, settled_signal) = &*flush;
            let mut state = settled
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            loop {
                match &*state {
                    Flush::Done(result) => return result.clone(),
                    Flush::Running => {
                        waiting();
                        state = settled_signal
                            .wait(state)
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                    }
                    Flush::Open => {
                        *state = Flush::Running;
                        break;
                    }
                }
            }
        }
        let pushed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            if let Some(abort) = periodic
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .take()
            {
                abort.abort();
            }
            before_final();
            {
                let mut stopped = stopped
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                *stopped = true;
                push();
            }
        }));
        let result = match pushed {
            Ok(()) => {
                match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| finish(bound))) {
                    Ok(result) => result,
                    Err(payload) => {
                        settle_flush(&flush, Err(FLUSH_PANICKED.to_string()));
                        std::panic::resume_unwind(payload)
                    }
                }
            }
            Err(payload) => {
                // The push panicked with the exporter already out of its
                // slot: the shutdown is attempted once, and its own panic
                // is logged rather than retried, since the owner's is the
                // panic to resume — after the waiters have their answer.
                if std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| finish(bound))).is_err()
                {
                    tracing::warn!(
                        target: "dch::telemetry",
                        "the exporter's shutdown panicked after its final push did"
                    );
                }
                settle_flush(&flush, Err(FLUSH_PANICKED.to_string()));
                std::panic::resume_unwind(payload)
            }
        };
        settle_flush(&flush, result.clone());
        result
    })
}

/// What a waiter answers when the owner's operation panicked before it settled.
///
/// The failure the state is settled with before the owner's unwind resumes:
/// the shutdown never ran to its own answer, so there is no exporter result
/// to pass on, and the wording names what happened rather than guessing at
/// a cause. Every later caller of the flush finds the same text.
#[cfg(feature = "telemetry-otel")]
const FLUSH_PANICKED: &str = "the exporter's final operation panicked before it settled";

/// Store the operation's outcome for every caller, and wake the ones waiting on it.
///
/// The one write that ends the flush: the state goes to `Done` under the
/// lock the waiters read it under, and every waiter is woken, so a caller
/// that arrived during the operation and the one that ran it read the same
/// answer. Called with the shutdown's result, or with the panic's failure
/// when the owner unwound before it settled.
#[cfg(feature = "telemetry-otel")]
fn settle_flush(flush: &Arc<(Mutex<Flush>, std::sync::Condvar)>, result: Result<(), String>) {
    let (settled, settled_signal) = &**flush;
    *settled
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = Flush::Done(result);
    settled_signal.notify_all();
}

/// The Langfuse exporter as `configure` built it.
///
/// The layer for the subscriber's list and the guard for the handle, as
/// the install answers them.
#[cfg(feature = "telemetry-langfuse")]
struct LangfuseBuilt {
    /// The layer the subscriber's list takes.
    ///
    /// The native route's, behind its own gate once armed.
    layer: LangfuseLayer,

    /// The guard the exit flushes and drops off the runtime.
    ///
    /// Kept on the handle's slot for the exit to take.
    guard: LangfuseGuard,
}

/// The Langfuse exporter's configuration from `lookup` and the table's
/// `host`.
///
/// The keys are read here and now, as the exporter's own `from_env` would
/// read them — non-empty or missing — so they never enter dch's options,
/// and a missing one is the variable's name, never a value. The host is the
/// table's when it names one; omitted, `LANGFUSE_HOST` from the environment;
/// neither, the exporter's own default — the order Langfuse's SDK reads
/// them in, the file the operator's deliberate choice when it speaks. Read
/// through the lookup rather than `from_env` itself so a pin hands a table of its own
/// and no test writes the process environment its siblings read.
///
/// # Errors
///
/// A key the lookup does not hold, as its variable's name.
#[cfg(feature = "telemetry-langfuse")]
fn langfuse_config_of(host: Option<&str>, lookup: EnvLookup<'_>) -> Result<LangfuseConfig, String> {
    let mut config = LangfuseConfig::default();
    let key = |variable: &str| {
        lookup(variable)
            .ok()
            .filter(|key| !key.is_empty())
            .ok_or_else(|| format!("{variable} is not set: the langfuse sink is off"))
    };
    config.public_key = key("LANGFUSE_PUBLIC_KEY")?;
    config.secret_key = key("LANGFUSE_SECRET_KEY")?;
    let host = host
        .map(str::to_owned)
        .or_else(|| lookup("LANGFUSE_HOST").ok().filter(|host| !host.is_empty()));
    if let Some(host) = host {
        dch_config::require_secure_url(&host, "the langfuse sink's host")
            .map_err(|refusal| refusal.to_string())?;
        host.clone_into(&mut config.host);
    }
    Ok(config)
}

/// The exporter's route for the sink's `traces` knob.
///
/// `otel` hands the run's trace to the OTLP exporter and leaves the sink
/// the scores, posted one request each under the trace's `OpenTelemetry` id;
/// `ingest` is the batched envelopes as they always went. The mapping is
/// total — the table's loader refuses any other spelling — and a run whose
/// span carries no `OpenTelemetry` context falls back to the ingest route
/// inside the exporter.
#[cfg(feature = "telemetry-langfuse")]
fn langfuse_trace_route(traces: LangfuseTraces) -> TraceRoute {
    match traces {
        LangfuseTraces::Ingest => TraceRoute::Ingest,
        LangfuseTraces::Otel => TraceRoute::OpenTelemetry,
    }
}

/// Set the process-wide prompt switch from what the destinations built serve.
///
/// Set once the layers stand, before they are installed, so no span the run
/// records is read under the policy alone. The switch gates the request
/// shape's system prompt and the turn span's `query`, which reach a file or
/// http sink's records through the relay and an exporter's spans alike, so
/// it is on when a sink or an exporter built serves prompts under the
/// session's policy — the sink's relay only beside a recorder that runs to
/// carry its records — and off otherwise. A refused or missing exporter, a
/// recorder that could not start, or no sink serving prompts leaves it off,
/// since a `tracing` span is every subscriber's to read — a `DEBUG` or JSON
/// log among them — and a switch left on for a destination that never stood
/// would publish the prompt to whatever subscriber is enabled.
fn set_prompt_switch(prompt: bool) {
    #[cfg(test)]
    let _switch = crate::telemetry::test_support::lock_prompt_switch();
    loopctl::tracing_spans::set_prompt_capture(prompt);
}

/// Set the process-wide content switches, with the recorder's cap and its redaction pass.
///
/// The same discipline as [`set_prompt_switch`], and for the same reason: a
/// `tracing` span is every subscriber's to read — a `DEBUG` or JSON log
/// among them, not the exporter's alone — so a record made here cannot be
/// taken back per sink. The two switches gate `input.value` and
/// `output.value` on the spans, which the exporters forward and no record
/// reads — a file's turn content arrives through the recorder's own hooks —
/// so they follow the exporters built, each under its own policy with its
/// detail included — a table listing a class under `lifecycle` serves none,
/// as [`ContentPolicy::captures`] reads it — and nothing else; a missing or
/// refused exporter leaves both off. Upstream
/// puts a turn's input and reply under one switch and a tool call's
/// arguments and result under another.
/// The tool's is tool I/O's alone. The turn's serves two classes from one
/// switch, so it is on only when the exporters serve the prompt and the
/// reply both: with one alone the other would ride the shared span to every
/// subscriber. The scrub is the recorder's own pass, so a span field leaves
/// scrubbed as the file's is, and the cut is the switch's own, once, at the
/// recorder's `max_field_bytes` — a character-boundary cut with a marker
/// naming the full size; the pass itself caps nothing, or a field past the
/// cap would carry two markers, one inside the other. A session with
/// redaction off installs no pass, and the engine's text is recorded as it
/// stood.
fn set_content_switches(turn: bool, tool: bool, redaction: Redaction, max_field_bytes: usize) {
    #[cfg(test)]
    let _switch = crate::telemetry::test_support::lock_prompt_switch();
    loopctl::tracing_spans::set_turn_content_capture(turn);
    loopctl::tracing_spans::set_tool_content_capture(tool);
    loopctl::tracing_spans::set_content_max_bytes(max_field_bytes);
    set_content_redactor(content_redactor(redaction));
}

/// Install `pass` as the content redaction, for the spans and the logs alike.
///
/// The one write behind both setters: the span content path reads it where
/// the exporters format a field, and the logs pipeline, behind its feature,
/// scrubs every text it carries under the same pass — so a flip reaches
/// every record the run exports and no path keeps scrubbing by a setting
/// the others have left.
fn set_content_redactor(pass: Option<loopctl::tracing_spans::ContentRedactor>) {
    #[cfg(feature = "telemetry-otel-logs")]
    crate::telemetry::otel_logs::set_redaction(pass.clone());
    loopctl::tracing_spans::set_content_redactor(pass);
}

/// The span content path's redaction pass, or none when redaction is off.
///
/// The recorder's own pass with no cap of its own: `usize::MAX` leaves
/// every text under it, so the pass scrubs and the switch cuts. `None`
/// installs no pass, and the engine's text is recorded as it stood.
fn content_redactor(redaction: Redaction) -> Option<loopctl::tracing_spans::ContentRedactor> {
    (redaction != Redaction::Off).then(|| {
        let redactor = dch_telemetry::redact::Redactor::new(redaction, usize::MAX);
        Arc::new(move |text: &str| redactor.scrub_text(text))
            as loopctl::tracing_spans::ContentRedactor
    })
}

/// Set the span content switches again for a session whose redaction changed.
///
/// Called by the driver's commit seam when the committed config's
/// `redact_secrets` differs from the one before it — a `/set
/// redact_secrets` rebuilds the runner, and the switches set at configure
/// time would otherwise stand for the rest of the process: spans exported
/// after a flip to on would carry the secrets the recorder now scrubs, and
/// a flip to off would keep scrubbing what the user asked to see. The
/// redactor and the cap are set from the handle's own figures; the capture
/// switches are not touched, so an exporter's narrowing of them stands.
/// The file recorder is not reached: its sinks took their redaction when
/// they were built, and follow the launch value for the process's life. A
/// disabled handle configured no switches, so none are touched.
pub(crate) fn refresh_redaction(handle: &TelemetryHandle, redact: bool) {
    if !handle.is_on() {
        return;
    }
    let redaction = if redact {
        Redaction::Common
    } else {
        Redaction::Off
    };
    // The redactor and the cap alone: the capture switches stay as the
    // sinks left them. An exporter narrows them when it is built — a
    // sink whose `capture` list excludes a class turns that class's
    // switch off — and resetting them from the recorder's global policy
    // would turn the class back on, exporting content the sink excluded;
    // scrubbing does not undo an exclusion.
    loopctl::tracing_spans::set_content_max_bytes(handle.max_field_bytes());
    set_content_redactor(content_redactor(redaction));
}

/// Build the Langfuse layer over `agent`, behind the native route's filter.
///
/// The layer variant of the install — the flusher spawns on the current
/// runtime, and no global is set — with the recorder's observer as its
/// metrics source, so the `agent.run` close stamps the run's scores. The
/// filter admits the engine's span tree at `DEBUG` and dch's own events at
/// `INFO` under the `dch::` prefix, and no content target: the native route
/// records spans only, and the one span field that could carry words is
/// suppressed upstream.
///
/// # Errors
///
/// The install's own reason, in upstream's words: no runtime on this
/// thread for the flusher to spawn on.
#[cfg(feature = "telemetry-langfuse")]
fn langfuse_layer(
    config: LangfuseConfig,
    agent: Arc<MetricsObserver>,
) -> Result<LangfuseBuilt, String> {
    let (layer, guard) = loopctl_langfuse::install(config)
        .map_err(|error: LangfuseInstallError| error.to_string())?;
    let layer = layer.with_metrics_source(Arc::new(move || Some(agent.snapshot())));
    Ok(LangfuseBuilt { layer, guard })
}

/// The Langfuse route's own filter.
///
/// The engine's span tree and dch's own lifecycle events, no content
/// target; built from nothing but these, so no sink's capture list widens
/// it.
#[cfg(feature = "telemetry-langfuse")]
fn langfuse_admission() -> tracing_subscriber::filter::Targets {
    tracing_subscriber::filter::Targets::new()
        .with_target("loopctl::engine", tracing::Level::DEBUG)
        .with_target("dch::", tracing::Level::INFO)
}

/// What the Langfuse ingest drops without counting: a batch a 4xx refuses,
/// or one whose retries run out.
///
/// Upstream says both on `loopctl::langfuse` at `WARN`, in words that hold
/// "dropped", and counts only evictions; this layer counts the two, so the
/// close can carry the figure. Its own gate, read before any field is
/// formatted, as the relay reads its own.
#[cfg(feature = "telemetry-langfuse")]
struct LangfuseLosses(
    /// The handle the count is noted through.
    ///
    /// A clone; a disabled handle counts nothing.
    TelemetryHandle,
);

#[cfg(feature = "telemetry-langfuse")]
impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for LangfuseLosses {
    fn on_event(
        &self,
        event: &tracing::Event<'_>,
        _ctx: tracing_subscriber::layer::Context<'_, S>,
    ) {
        let metadata = event.metadata();
        if metadata.target() != "loopctl::langfuse" || *metadata.level() != tracing::Level::WARN {
            return;
        }
        let mut dropped = false;
        event.record(
            &mut |field: &tracing::field::Field, value: &dyn std::fmt::Debug| {
                if field.name() == "message" && format!("{value:?}").contains("dropped") {
                    dropped = true;
                }
            },
        );
        if dropped {
            self.0.note_langfuse_loss();
        }
    }
}

/// The Langfuse layer behind its own gate.
///
/// The `Targets` asked of every span and event before the layer sees it.
/// The gate is this newtype's own and not a per-layer filter: a filtered
/// layer in a reload slot has no identity, and panics at its first event —
/// the `OTel` wrapper's lesson, learned twice.
#[cfg(feature = "telemetry-langfuse")]
struct LangfuseRoute {
    /// The exporter's layer, handed only what the gate admits.
    ///
    /// The native route's own: it sees a span or an event only after the
    /// gate admitted its metadata.
    layer: LangfuseLayer,

    /// The gate in front of it: the targets and levels that reach the layer.
    ///
    /// The `Targets` asked of every span and event first, since a filtered
    /// layer in the reload slot has no identity.
    admits: tracing_subscriber::filter::Targets,
}

#[cfg(feature = "telemetry-langfuse")]
impl LangfuseRoute {
    /// Whether the gate admits `metadata`'s target at its level.
    ///
    /// The `Targets`'s own answer, asked of every span and event before the
    /// layer sees it.
    fn admits(&self, metadata: &tracing::Metadata<'_>) -> bool {
        self.admits
            .would_enable(metadata.target(), metadata.level())
    }

    /// Whether the gate admits the span `id` names.
    ///
    /// Asked of the registry's own record of the span; a span it does not
    /// know is admitted, as the `OTel` gate reads it.
    fn admits_span<S>(
        &self,
        id: &tracing::span::Id,
        ctx: &tracing_subscriber::layer::Context<'_, S>,
    ) -> bool
    where
        S: tracing::Subscriber + for<'a> tracing_subscriber::registry::LookupSpan<'a>,
    {
        ctx.metadata(id)
            .is_none_or(|metadata| self.admits(metadata))
    }
}

#[cfg(feature = "telemetry-langfuse")]
impl<S> tracing_subscriber::Layer<S> for LangfuseRoute
where
    S: tracing::Subscriber + for<'a> tracing_subscriber::registry::LookupSpan<'a>,
{
    fn on_new_span(
        &self,
        attrs: &tracing::span::Attributes<'_>,
        id: &tracing::span::Id,
        ctx: tracing_subscriber::layer::Context<'_, S>,
    ) {
        if self.admits(attrs.metadata()) {
            self.layer.on_new_span(attrs, id, ctx);
        }
    }

    fn on_record(
        &self,
        id: &tracing::span::Id,
        values: &tracing::span::Record<'_>,
        ctx: tracing_subscriber::layer::Context<'_, S>,
    ) {
        if self.admits_span(id, &ctx) {
            self.layer.on_record(id, values, ctx);
        }
    }

    fn on_event(&self, event: &tracing::Event<'_>, ctx: tracing_subscriber::layer::Context<'_, S>) {
        if self.admits(event.metadata()) {
            self.layer.on_event(event, ctx);
        }
    }

    fn on_enter(&self, id: &tracing::span::Id, ctx: tracing_subscriber::layer::Context<'_, S>) {
        if self.admits_span(id, &ctx) {
            self.layer.on_enter(id, ctx);
        }
    }

    fn on_exit(&self, id: &tracing::span::Id, ctx: tracing_subscriber::layer::Context<'_, S>) {
        if self.admits_span(id, &ctx) {
            self.layer.on_exit(id, ctx);
        }
    }

    fn on_close(&self, id: tracing::span::Id, ctx: tracing_subscriber::layer::Context<'_, S>) {
        if self.admits_span(&id, &ctx) {
            self.layer.on_close(id, ctx);
        }
    }

    fn on_follows_from(
        &self,
        span: &tracing::span::Id,
        follows: &tracing::span::Id,
        ctx: tracing_subscriber::layer::Context<'_, S>,
    ) {
        if self.admits_span(span, &ctx) {
            self.layer.on_follows_from(span, follows, ctx);
        }
    }
}

/// Arm the Langfuse route for the run.
///
/// The built layer goes in the layer list behind its own gate with the loss
/// counter beside it, and the guard on the handle for the exit.
#[cfg(feature = "telemetry-langfuse")]
fn arm_langfuse(handle: &TelemetryHandle, built: LangfuseBuilt, layers: &mut ExportLayers) {
    let LangfuseBuilt { layer, guard } = built;
    layers.push(Box::new(LangfuseRoute {
        layer,
        admits: langfuse_admission(),
    }));
    layers.push(Box::new(LangfuseLosses(handle.clone())));
    handle.set_export_guard(Box::new(guard));
}

/// The telemetry slot's layers over a live handle: the relay, and loopctl's
/// metrics layer when a registry stands behind it.
///
/// The relay first and the metrics layer after it. Neither carries a
/// per-layer filter: the slot holds its layers as a boxed list inside a
/// reload slot, and `tracing` gives a filtered layer its id only when it
/// is composed with `.with()` — in the list it has none and panics at its
/// first event. Each layer does its own gate instead, before any field is
/// formatted: the relay drops what it does not admit in `on_event`, and
/// the metrics layer returns at once for any target but `loopctl::metrics`,
/// which the relay never admits. The registry is the one the recorder's
/// hooks hold, so what the layer stores is what a snapshot carries.
fn layers_over(handle: &TelemetryHandle, registry: Option<Arc<MetricsRegistry>>) -> ExportLayers {
    let mut layers: ExportLayers = vec![Box::new(RelayLayer::new(handle.clone()))];
    if let Some(registry) = registry {
        layers.push(Box::new(MetricsLayer::new(registry)));
    }
    layers
}

/// The sinks built and opened, in the options' order, with every sink
/// left out said into `said`, and the OTLP table handed back for the
/// exporter.
///
/// A file sink that cannot open its file is skipped — a telemetry tree
/// that cannot be made must not fail the run. The http sink is skipped
/// when one of its headers names a variable the environment does not hold,
/// saying the variable and never the header; built under the
/// `telemetry-http` feature otherwise, and skipped as unsupported without
/// it. The otlp sink is not a sink but the exporter's own table: handed
/// back as its options once past its refusals — a second table is ignored,
/// an unset header skips it, `grpc` needs the feature that speaks it, and
/// a build without `telemetry-otel` skips it as unsupported. The Langfuse
/// sink is built under `telemetry-langfuse` from the environment's two keys
/// and the table's host, and skipped as unsupported without the feature;
/// each left out leaves its name and its reason with the caller, to be said
/// once the layers stand.
/// Build the Langfuse sink's table from `langfuse`, its keys read through `lookup`.
///
/// The config from the host and the environment, with its trace route set
/// by the sink's `traces`, under the `telemetry-langfuse` feature; a build
/// without it says the sink is not built and never comes here.
///
/// # Errors
///
/// A key or host the configuration did not hold, in the install's words,
/// for the run to say.
#[cfg(feature = "telemetry-langfuse")]
fn langfuse_sink_built(
    langfuse: &LangfuseSinkOptions,
    lookup: EnvLookup<'_>,
) -> Result<LangfuseOptions, String> {
    let mut config = langfuse_config_of(langfuse.host.as_deref(), lookup)
        .map_err(|text| format!("the langfuse sink is skipped: {text}"))?;
    config.trace_route = langfuse_trace_route(langfuse.traces);
    Ok(LangfuseOptions::Built(Box::new(config)))
}

/// The sinks that stand, the exporter and the Langfuse table to build, and the content the sinks serve.
///
/// The shape `build_sinks_with` answers and `configure_with` takes apart:
/// the relay's content is the last, for the prompt switch to be set from
/// once the layers stand.
type SinksBuilt = (
    Vec<Box<dyn Sink>>,
    Option<OtlpSinkOptions>,
    Option<LangfuseOptions>,
    ContentPolicy,
);

#[cfg(test)]
fn build_sinks(
    options: &TelemetryOptions,
    config_dir: &Path,
    said: &mut Vec<(&'static str, String)>,
) -> SinksBuilt {
    build_sinks_with(options, config_dir, said, &process_env, &mut Vec::new())
}

/// Build the configuration's sinks with every variable read through
/// `lookup`.
///
/// As a run builds them, except that the header variables and the Langfuse
/// keys come from `lookup` instead of the process environment — the shape
/// `configure_with` hands a pin. A file sink that opened with its rotation
/// off leaves the reason in `notes`, for the caller to say once the layers
/// stand; it stays in the run, so the reason is not a skip. The last of the
/// answer is the content the sinks built serve — the file sink's the global
/// policy's, the http sink's its own list's — for the prompt switch to be set
/// from once the layers stand, since the request shape reaches their records
/// through the relay only while that switch is on.
fn build_sinks_with(
    options: &TelemetryOptions,
    config_dir: &Path,
    said: &mut Vec<(&'static str, String)>,
    lookup: EnvLookup<'_>,
    notes: &mut Vec<String>,
) -> SinksBuilt {
    #[cfg(not(feature = "telemetry-langfuse"))]
    let _ = lookup;
    let mut sinks: Vec<Box<dyn Sink>> = Vec::new();
    let mut relay_served = ContentPolicy {
        detail: options.policy.detail,
        capture: std::collections::BTreeSet::new(),
    };
    #[cfg(feature = "telemetry-langfuse")]
    let mut langfuse_table: Option<LangfuseOptions> = None;
    #[cfg(not(feature = "telemetry-langfuse"))]
    let langfuse_table: Option<LangfuseOptions> = None;
    #[cfg(feature = "telemetry-otel")]
    let mut exporter: Option<OtlpSinkOptions> = None;
    #[cfg(not(feature = "telemetry-otel"))]
    let exporter: Option<OtlpSinkOptions> = None;
    for option in &options.sinks {
        match option {
            SinkOptions::File(file) => match FileSink::new(file, config_dir) {
                Ok(sink) => {
                    if let Some(reason) = sink.rotation_off_reason() {
                        notes.push(reason.to_owned());
                    }
                    relay_served
                        .capture
                        .extend(options.policy.capture.iter().copied());
                    sinks.push(Box::new(sink));
                }
                Err(err) => said.push((
                    "file",
                    format!("the file sink could not be opened and is skipped: {err}"),
                )),
            },
            SinkOptions::Http(http) => {
                if let Some(refusal) = export::credential_transport_refusal(
                    &http.url,
                    "the http sink's url",
                    http.headers.iter().map(|(name, _)| name.as_str()),
                    |name| lookup(name).ok().map(std::ffi::OsString::from),
                ) {
                    said.push((
                        "http",
                        format!("the http sink could not be built and is skipped: {refusal}"),
                    ));
                } else if http.unset_headers.is_empty() {
                    #[cfg(feature = "telemetry-http")]
                    {
                        let policy = SinkOptions::Http(http.clone()).policy(&options.policy);
                        match HttpSink::spawn(http, policy.clone()) {
                            Ok(sink) => {
                                relay_served.capture.extend(policy.capture.iter().copied());
                                sinks.push(Box::new(sink));
                            }
                            Err(err) => said.push((
                                "http",
                                format!("the http sink could not be started and is skipped: {err}"),
                            )),
                        }
                    }
                    #[cfg(not(feature = "telemetry-http"))]
                    said.push((
                        "http",
                        "this sink is not built in this build and is skipped".to_string(),
                    ));
                } else {
                    let variables: Vec<String> = http
                        .unset_headers
                        .iter()
                        .map(|(name, unread)| format!("header {name} reads the variable {unread}"))
                        .collect();
                    said.push((
                        "http",
                        format!("the http sink is skipped: {}", variables.join("; ")),
                    ));
                }
            }
            SinkOptions::Otlp(otlp) => {
                if exporter.is_some() {
                    said.push((
                        "otlp",
                        "a second otlp sink is ignored: one exporter a process".to_string(),
                    ));
                    continue;
                }
                if !otlp.unset_headers.is_empty() {
                    let headers: Vec<String> = otlp
                        .unset_headers
                        .iter()
                        .map(|(name, unread)| format!("header {name} reads the variable {unread}"))
                        .collect();
                    said.push((
                        "otlp",
                        format!(
                            "the otlp sink is skipped: a header the environment did not hold would post without its credential, and this table configures {}",
                            headers.join("; ")
                        ),
                    ));
                    continue;
                }
                #[cfg(not(feature = "telemetry-otel"))]
                said.push((
                    "otlp",
                    "this sink is not built in this build and is skipped".to_string(),
                ));
                #[cfg(feature = "telemetry-otel")]
                {
                    if otlp.protocol == Protocol::Grpc && !cfg!(feature = "telemetry-otel-grpc") {
                        said.push((
                            "otlp",
                            "protocol = \"grpc\" needs the `telemetry-otel-grpc` feature; the otlp sink is skipped"
                                .to_string(),
                        ));
                        continue;
                    }
                    exporter = Some(otlp.clone());
                }
            }
            SinkOptions::Langfuse(langfuse) => {
                if langfuse_table.is_some() {
                    said.push((
                        "langfuse",
                        "a second langfuse sink is ignored: one flusher a process".to_string(),
                    ));
                    continue;
                }
                #[cfg(not(feature = "telemetry-langfuse"))]
                {
                    let _ = langfuse;
                    said.push((
                        "langfuse",
                        "this sink is not built in this build and is skipped".to_string(),
                    ));
                }
                #[cfg(feature = "telemetry-langfuse")]
                match langfuse_sink_built(langfuse, lookup) {
                    Ok(built) => langfuse_table = Some(built),
                    Err(text) => said.push(("langfuse", text)),
                }
            }
        }
    }
    (sinks, exporter, langfuse_table, relay_served)
}

/// The Langfuse table as `build_sinks_with` hands it back: the exporter's
/// configuration, read from the environment.
///
/// A build without the `telemetry-langfuse` feature never builds the
/// exporter, so the variant stands under the feature alone and the type is
/// empty without it.
enum LangfuseOptions {
    /// The exporter's configuration, ready to build.
    ///
    /// The keys read from the environment and the host set from the table,
    /// behind the box because the configuration is a wide struct the table
    /// carries by option.
    #[cfg(feature = "telemetry-langfuse")]
    Built(Box<LangfuseConfig>),
}

/// Say one skipped sink: a warning a standing relay lifts into the run's
/// file, and a line to the operator.
///
/// On the `dch::telemetry` target with `kind = "telemetry.sink"`, so a
/// relay that stands takes it as a record of the run that asked for the
/// sink, and the log names it when `RUST_LOG` is set. The operator's line
/// goes through [`crate::signals::report`], which reaches the terminal
/// before the TUI opens whatever the log was asked for — said here, at
/// configure time, before any drawing exists; the recorder's own mid-session
/// word goes through the reporter the mode hands [`configure`]. One of each
/// per sink, never one per record: the configuration is read once.
fn skipped(sink: &'static str, reason: &str) {
    tracing::warn!(
        target: "dch::telemetry",
        kind = "telemetry.sink",
        sink,
        reason,
        "a configured sink is skipped"
    );
    crate::signals::report(&format!("dch: the {sink} sink: {reason}"));
}

/// Say the file sink's rotation is off for this run.
///
/// One `telemetry.sink` record with the event `rotation_off`, said once the
/// layers stand so a standing relay takes it into the run's own file, and
/// one line to the operator: the sink stays in the run, so this is a notice
/// and not a skip, and its session file grows past `rotate_mb` rather than
/// losing every record past it.
fn rotation_off(reason: &str) {
    tracing::warn!(
        target: "dch::telemetry",
        kind = "telemetry.sink",
        sink = "file",
        event = "rotation_off",
        reason,
        "the file sink's rotation is off for this run"
    );
    crate::signals::report(&format!(
        "dch: the file sink: rotation is off for this run: {reason}"
    ));
}

/// A handle configured from `section` under `dir`, the way a run configures one.
///
/// For the pins that read the span content path after a commit: the same
/// `configure_with` the run calls, over a detached install and no
/// environment, under the prompt switch's lock.
#[cfg(test)]
pub(crate) fn configured_handle(dir: &std::path::Path, section: &str) -> TelemetryHandle {
    let _switch = crate::telemetry::test_support::lock_prompt_switch();
    let install = TracingInstall::detached(false, None);
    let config = DchConfig::from_toml_str(section).expect("the fixture parses");
    let instance = Instance {
        pid: 42,
        started: chrono::DateTime::from_timestamp_millis(1_700_000_000_000).expect("a time"),
        config_dir: dir.to_path_buf(),
        mode: Mode::Headless,
    };
    let args = <Args as clap::Parser>::try_parse_from(["dch"]).expect("no flags parse");
    let control = ResumeControl::Fresh {
        session_id: None,
        warn: None,
    };
    tracing::subscriber::with_default(tracing_subscriber::registry(), || {
        configure_with(
            &install,
            &config,
            &args,
            &instance,
            crate::telemetry::terminal_line(),
            &control,
            &|_| Err(std::env::VarError::NotPresent),
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser as _;
    use dch_telemetry::{ContentPolicy, Kind};

    use crate::telemetry::test_support::{
        Buffer, CAPTURE_LOCK, ensure_benign_global, permission_bits_enforced,
    };

    /// A configuration with the given `[telemetry]` tables appended.
    fn config_with(section: &str) -> DchConfig {
        DchConfig::from_toml_str(section).expect("the configuration parses")
    }

    /// Flags parsed from the given words after the program name.
    fn flags(words: &[&str]) -> Args {
        let mut all = vec!["dch"];
        all.extend_from_slice(words);
        Args::try_parse_from(all).expect("the flags parse")
    }

    /// An instance under a temporary config directory.
    fn instance_under(dir: &Path) -> Instance {
        Instance {
            pid: 42,
            started: DateTime::from_timestamp_millis(1_700_000_000_000).expect("a time"),
            config_dir: dir.to_path_buf(),
            mode: Mode::Headless,
        }
    }

    /// A run that resumed nothing.
    fn fresh() -> ResumeControl {
        ResumeControl::Fresh {
            session_id: None,
            warn: None,
        }
    }

    /// The one file sink in `options`, or a panic naming what was there.
    fn only_file(options: &TelemetryOptions) -> FileSinkOptions {
        let [SinkOptions::File(file)] = options.sinks.as_slice() else {
            panic!("one file sink expected: {:?}", options.sinks);
        };
        file.clone()
    }

    #[test]
    fn every_capture_class_maps_from_its_config_name() {
        // `capture_of`'s arms map by identity, the wire's included: each
        // configured class lands on the crate's class of the same name. The
        // match is total, so an arm pointing at the wrong class would compile
        // and pass every other pin — this one reads the mapped set itself.
        let dir = tempfile::tempdir().expect("a config dir");
        let instance = instance_under(dir.path());
        let config = config_with("[telemetry]\ndetail = \"full\"\ncapture = [\"wire\"]\n");
        let options = options_from(&config, &flags(&[]), &instance);
        assert_eq!(options.policy.detail, Detail::Full);
        assert_eq!(
            options.policy.capture.iter().copied().collect::<Vec<_>>(),
            vec![Capture::Wire],
            "the wire class alone, as configured"
        );
        assert!(options.policy.captures(Capture::Wire));
        let config = config_with(
            "[telemetry]\ndetail = \"full\"\ncapture = [\"prompts\", \"responses\", \"tool_io\", \"deltas\", \"input\", \"env\", \"wire\"]\n",
        );
        let options = options_from(&config, &flags(&[]), &instance);
        assert_eq!(
            options.policy.capture.iter().copied().collect::<Vec<_>>(),
            vec![
                Capture::Prompts,
                Capture::Responses,
                Capture::ToolIo,
                Capture::Deltas,
                Capture::Input,
                Capture::Env,
                Capture::Wire,
            ],
            "every class, each under its own name, in the set's order"
        );
    }

    #[test]
    fn the_flag_overrides_the_config_and_adds_the_file_sink() {
        let dir = tempfile::tempdir().expect("a config dir");
        let instance = instance_under(dir.path());
        let config = config_with("[telemetry]\ndetail = \"off\"\n");
        let options = options_from(&config, &flags(&["--telemetry"]), &instance);
        assert_eq!(options.policy.detail, Detail::Full, "the flag's level");
        let file = only_file(&options);
        assert_eq!(
            file,
            FileSinkOptions::new(instance.staging_name()),
            "the one file sink over the instance's staging name"
        );
        assert_eq!(options.queue, 65_536, "the queue as configured");
        assert_eq!(options.flush_ms, 200, "the flush interval as configured");
        assert_eq!(
            options.snapshot_secs, 30,
            "the snapshot interval as configured"
        );
    }

    #[test]
    fn the_flag_names_its_level() {
        let dir = tempfile::tempdir().expect("a config dir");
        let instance = instance_under(dir.path());
        let config = config_with("[telemetry]\ndetail = \"full\"\n");
        let options = options_from(&config, &flags(&["--telemetry=lifecycle"]), &instance);
        assert_eq!(
            options.policy.detail,
            Detail::Lifecycle,
            "the flag wins over the configuration"
        );
    }

    #[test]
    fn no_sinks_and_off_build_a_disabled_handle() {
        let dir = tempfile::tempdir().expect("a config dir");
        let instance = instance_under(dir.path());
        let config = config_with("[telemetry]\ndetail = \"off\"\n");
        let options = options_from(&config, &flags(&[]), &instance);
        assert!(options.sinks.is_empty(), "no sink at off");
        let install = TracingInstall::detached(false, None);
        let handle = configure(
            &install,
            &config,
            &flags(&[]),
            &instance,
            crate::telemetry::terminal_line(),
            &fresh(),
        );
        assert!(!handle.is_on(), "the disabled handle");
        assert_eq!(install.swaps(), 0, "no layer is set");
        assert_eq!(install.layer_count(), 0, "and no layer in the slot");
    }

    #[test]
    fn sinks_without_a_detail_mean_the_file_sink() {
        let dir = tempfile::tempdir().expect("a config dir");
        let instance = instance_under(dir.path());
        let config = config_with("[telemetry]\ndetail = \"lifecycle\"\n");
        let options = options_from(&config, &flags(&[]), &instance);
        let file = only_file(&options);
        assert_eq!(file.dir, None, "the default directory");
        assert_eq!(file.rotate_mb, 64, "the rotation size's default");
        assert_eq!(file.keep_sessions, 50, "the retention count's default");
        assert_eq!(file.max_session_mb, 256, "the cap's default");

        let config = config_with(
            "[telemetry]\ndetail = \"lifecycle\"\n[[telemetry.sinks]]\ntype = \"file\"\ndir = \"/tmp/dch-telemetry\"\nrotate_mb = 8\n",
        );
        let options = options_from(&config, &flags(&[]), &instance);
        let file = only_file(&options);
        assert_eq!(
            file.dir.as_deref(),
            Some(Path::new("/tmp/dch-telemetry")),
            "the configured directory is carried"
        );
        assert_eq!(file.rotate_mb, 8, "the configured size is carried");
    }

    #[test]
    fn redaction_follows_redact_secrets() {
        let dir = tempfile::tempdir().expect("a config dir");
        let instance = instance_under(dir.path());
        let config = config_with("[telemetry]\ndetail = \"full\"\n");
        assert_eq!(
            options_from(&config, &flags(&[]), &instance).redaction,
            Redaction::Common,
            "on by default"
        );
        let config =
            config_with("[telemetry]\ndetail = \"full\"\n[security]\nredact_secrets = false\n");
        assert_eq!(
            options_from(&config, &flags(&[]), &instance).redaction,
            Redaction::Off,
            "`[security] redact_secrets = false` turns the recorder's scrubbing off too"
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_file_sink_with_its_rotation_off_is_said_once_to_the_operator_and_the_record() {
        // One line on the terminal and one `telemetry.sink` record naming
        // the file sink and the event `rotation_off` — a notice, since the
        // sink stays in the run, and not a skip.
        let _capture = CAPTURE_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        ensure_benign_global();
        let buffer = Buffer::default();
        let capture = tracing_subscriber::fmt()
            .with_max_level(tracing::Level::WARN)
            .with_ansi(false)
            .with_writer(buffer.clone())
            .finish();
        let dir = tempfile::tempdir().expect("a place for the terminal line");
        let line = dir.path().join("stderr");
        let stderr = crate::telemetry::test_support::stderr_to(&line);
        tracing::subscriber::with_default(capture, || {
            rotation_off("the directory's file system does not carry the link");
        });
        drop(stderr);
        let text = std::fs::read_to_string(&line).expect("the terminal line's file");
        assert!(
            text.contains(
                "dch: the file sink: rotation is off for this run: the directory's file system does not carry the link"
            ),
            "said on the terminal: {text}"
        );
        let logged = buffer.text();
        assert!(logged.contains("kind=\"telemetry.sink\""), "{logged}");
        assert!(logged.contains("event=\"rotation_off\""), "{logged}");
        assert!(logged.contains("sink=\"file\""), "{logged}");
    }

    #[cfg(not(feature = "telemetry-http"))]
    #[test]
    fn an_export_sink_this_build_lacks_is_skipped_with_one_warning_and_nothing_runs() {
        let dir = tempfile::tempdir().expect("a config dir");
        let instance = instance_under(dir.path());
        let config = config_with(
            "[telemetry]\ndetail = \"full\"\n[[telemetry.sinks]]\ntype = \"http\"\nurl = \"https://logs.example/x\"\n",
        );
        let options = options_from(&config, &flags(&[]), &instance);
        assert!(
            matches!(options.sinks.as_slice(), [SinkOptions::Http(_)]),
            "the conversion carries it; the build decides"
        );
        let _capture = CAPTURE_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        ensure_benign_global();

        let buffer = Buffer::default();
        let capture = tracing_subscriber::fmt()
            .with_max_level(tracing::Level::WARN)
            .with_ansi(false)
            .with_writer(buffer.clone())
            .finish();
        let install = TracingInstall::detached(false, None);
        let handle = tracing::subscriber::with_default(capture, || {
            configure(
                &install,
                &config,
                &flags(&[]),
                &instance,
                crate::telemetry::terminal_line(),
                &fresh(),
            )
        });
        let text = buffer.text();
        let warnings: Vec<&str> = text
            .lines()
            .filter(|line| line.contains("kind=\"telemetry.sink\""))
            .collect();
        assert_eq!(warnings.len(), 1, "exactly one warning: {text}");
        assert!(warnings[0].contains("sink=\"http\""), "{text}");
        assert!(
            warnings[0].contains("not built in this build"),
            "and the reason is the build's, not a runtime's absence: {text}"
        );
        assert!(
            !handle.is_on(),
            "no recorder over no sink: nothing is stamped and queued for nothing"
        );
        assert_eq!(install.layer_count(), 0, "and no relay without a recorder");
        assert!(
            !dir.path().join("telemetry").exists(),
            "no file sink was built for an http-only configuration"
        );
    }

    #[test]
    fn a_configured_sink_at_off_builds_nothing() {
        // `off` means no recorder, no thread, no files — a sink the
        // configuration lists notwithstanding: the tree is never made.
        let dir = tempfile::tempdir().expect("a config dir");
        let instance = instance_under(dir.path());
        let config =
            config_with("[telemetry]\ndetail = \"off\"\n[[telemetry.sinks]]\ntype = \"file\"\n");
        let install = TracingInstall::detached(false, None);
        let handle = configure(
            &install,
            &config,
            &flags(&[]),
            &instance,
            crate::telemetry::terminal_line(),
            &fresh(),
        );
        assert!(!handle.is_on(), "the disabled handle");
        assert_eq!(install.swaps(), 0, "no layer is set");
        assert!(
            !dir.path().join("telemetry").exists(),
            "not even an empty directory is left behind"
        );
    }

    #[test]
    fn json_logs_swaps_the_log_layer_in_place() {
        // With a log requested, `json_logs = true` rebuilds the log layer
        // in the JSON shape at configure — one swap into the log slot —
        // whatever the detail, since the log is the operator's own ask.
        let dir = tempfile::tempdir().expect("a config dir");
        let instance = instance_under(dir.path());
        let install = TracingInstall::detached(false, Some(std::ffi::OsStr::new("dch=info")));
        let config = config_with("[telemetry]\ndetail = \"off\"\njson_logs = true\n");
        let handle = configure(
            &install,
            &config,
            &flags(&[]),
            &instance,
            crate::telemetry::terminal_line(),
            &fresh(),
        );
        assert!(!handle.is_on(), "off is off");
        assert_eq!(install.swaps(), 1, "the log layer alone was swapped");
        assert_eq!(install.layer_count(), 1, "and the log slot holds one layer");

        let plain = config_with("[telemetry]\ndetail = \"off\"\n");
        let install = TracingInstall::detached(false, Some(std::ffi::OsStr::new("dch=info")));
        let _ = configure(
            &install,
            &plain,
            &flags(&[]),
            &instance,
            crate::telemetry::terminal_line(),
            &fresh(),
        );
        assert_eq!(
            install.swaps(),
            1,
            "rebuilt in the text shape just the same"
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_runtime_redaction_refresh_leaves_the_capture_switches_as_the_sinks_left_them() {
        let _switch = crate::telemetry::test_support::lock_prompt_switch();
        let dir = tempfile::tempdir().expect("a config dir");
        let instance = instance_under(dir.path());
        let config = config_with(
            "[telemetry]\ndetail = \"full\"\ncapture = [\"prompts\", \"responses\", \"tool_io\"]\n\
             [[telemetry.sinks]]\ntype = \"file\"\n[security]\nredact_secrets = false\n",
        );
        let (handle, _install, _) =
            configured_with_warnings(&config, &instance, &|_| Err(std::env::VarError::NotPresent));
        assert!(
            !loopctl::tracing_spans::turn_content_capture()
                && !loopctl::tracing_spans::tool_content_capture(),
            "the fixture: a file sink alone turns neither on"
        );
        loopctl::tracing_spans::set_turn_content_capture(true);
        loopctl::tracing_spans::set_tool_content_capture(true);
        refresh_redaction(&handle, true);
        assert!(
            loopctl::tracing_spans::turn_content_capture()
                && loopctl::tracing_spans::tool_content_capture(),
            "the refresh leaves the capture switches as the exporters left them, and takes \
             nothing from the policy"
        );
        let cap = loopctl::tracing_spans::content_max_bytes();
        refresh_redaction(&handle, false);
        assert_eq!(
            loopctl::tracing_spans::content_max_bytes(),
            handle.max_field_bytes(),
            "the cap follows the handle: {cap} before"
        );
        assert!(
            loopctl::tracing_spans::turn_content_capture()
                && loopctl::tracing_spans::tool_content_capture(),
            "and the switches still stand"
        );
        loopctl::tracing_spans::set_turn_content_capture(false);
        loopctl::tracing_spans::set_tool_content_capture(false);
    }

    #[cfg(unix)]
    #[test]
    fn a_runtime_redaction_refresh_moves_the_span_content_path() {
        use crate::telemetry::test_support::{Recorded, record_turn_input_through};
        // A session configured with redaction off installs no pass; the
        // refresh for a `/set redact_secrets true` installs one, and a turn
        // input recorded afterwards reaches the span scrubbed — the same
        // pass the recorder's file would apply. A refresh back to off
        // takes the pass out again, and the text is recorded verbatim.
        let _switch = crate::telemetry::test_support::lock_prompt_switch();
        let dir = tempfile::tempdir().expect("a config dir");
        let instance = instance_under(dir.path());
        let config = config_with(
            "[telemetry]\ndetail = \"full\"\ncapture = [\"prompts\", \"responses\", \"tool_io\"]\n\
             [[telemetry.sinks]]\ntype = \"file\"\n[security]\nredact_secrets = false\n",
        );
        let (handle, _install, _) =
            configured_with_warnings(&config, &instance, &|_| Err(std::env::VarError::NotPresent));
        let recorded = Recorded::default();
        loopctl::tracing_spans::set_turn_content_capture(true);
        let secret = "api_key=abcdefghijklmnop\nport = 8080\n";
        let seen = record_turn_input_through(&recorded, secret);
        assert!(
            seen.contains("abcdefghijklmnop"),
            "redaction off records the turn's input verbatim: {seen:?}"
        );
        refresh_redaction(&handle, true);
        let seen = record_turn_input_through(&recorded, secret);
        assert!(
            !seen.contains("abcdefghijklmnop"),
            "the refresh scrubs the span content path: {seen:?}"
        );
        assert!(
            seen.contains("port = 8080"),
            "and leaves the rest of the text as it stood: {seen:?}"
        );
        refresh_redaction(&handle, false);
        let seen = record_turn_input_through(&recorded, secret);
        assert!(
            seen.contains("abcdefghijklmnop"),
            "a refresh back to off records verbatim again: {seen:?}"
        );
        loopctl::tracing_spans::set_turn_content_capture(false);
    }

    #[cfg(unix)]
    #[test]
    fn the_prompt_switch_follows_the_sinks_and_the_exporters_built() {
        fn no_env(_: &str) -> Result<String, std::env::VarError> {
            Err(std::env::VarError::NotPresent)
        }
        let _environment = CAPTURE_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let _switch = crate::telemetry::test_support::lock_prompt_switch();
        loopctl::tracing_spans::set_prompt_capture(true);
        let dir = tempfile::tempdir().expect("a config dir");
        let instance = instance_under(dir.path());
        let file = config_with(
            "[telemetry]\ndetail = \"full\"\ncapture = [\"prompts\"]\n[[telemetry.sinks]]\ntype = \"file\"\n",
        );
        let _ = configured_with_warnings(&file, &instance, &no_env);
        assert!(
            loopctl::tracing_spans::prompt_capture(),
            "a file sink capturing prompts takes the request shape's system prompt through \
             the relay: the switch is on for it, file sink alone"
        );
        let file_without = config_with(
            "[telemetry]\ndetail = \"full\"\ncapture = [\"tool_io\"]\n[[telemetry.sinks]]\ntype = \"file\"\n",
        );
        let _ = configured_with_warnings(&file_without, &instance, &no_env);
        assert!(
            !loopctl::tracing_spans::prompt_capture(),
            "a session that captures no prompts turns the switch off, file sink alone"
        );
        #[cfg(feature = "telemetry-otel")]
        {
            let metadata = config_with(concat!(
                "[telemetry]\ndetail = \"full\"\n",
                "[[telemetry.sinks]]\ntype = \"otlp\"\nendpoint = \"http://127.0.0.1:1\"\ncapture = []\n",
            ));
            let (handle, _, _) = configured_with_warnings(&metadata, &instance, &no_env);
            assert!(
                handle.is_on(),
                "the exporter builds on the loopback endpoint"
            );
            assert!(
                !loopctl::tracing_spans::prompt_capture(),
                "and an exporter built for metadata alone serves no prompt"
            );
            let prompts = config_with(concat!(
                "[telemetry]\ndetail = \"full\"\n",
                "[[telemetry.sinks]]\ntype = \"otlp\"\nendpoint = \"http://127.0.0.1:1\"\ncapture = [\"prompts\"]\n",
            ));
            let _ = configured_with_warnings(&prompts, &instance, &no_env);
            assert!(
                loopctl::tracing_spans::prompt_capture(),
                "one that captures them turns it on"
            );
            let lifecycle = config_with(concat!(
                "[telemetry]\ndetail = \"lifecycle\"\n",
                "[[telemetry.sinks]]\ntype = \"otlp\"\nendpoint = \"http://127.0.0.1:1\"\ncapture = [\"prompts\"]\n",
            ));
            let (handle, _, _) = configured_with_warnings(&lifecycle, &instance, &no_env);
            assert!(
                handle.is_on(),
                "the exporter stands at lifecycle for its metadata"
            );
            assert!(
                !loopctl::tracing_spans::prompt_capture(),
                "and a lifecycle run serves no prompt it lists"
            );
        }
        let off = config_with("[telemetry]\ndetail = \"off\"\n");
        let (handle, _, _) = configured_with_warnings(&off, &instance, &no_env);
        assert!(!handle.is_on(), "a run with telemetry off builds nothing");
        assert!(
            !loopctl::tracing_spans::prompt_capture(),
            "and leaves nothing on the log"
        );
        loopctl::tracing_spans::set_prompt_capture(false);
    }

    #[cfg(all(unix, feature = "telemetry-http"))]
    #[tokio::test]
    async fn the_prompt_switch_follows_an_http_sink_standing() {
        fn no_env(_: &str) -> Result<String, std::env::VarError> {
            Err(std::env::VarError::NotPresent)
        }
        let _environment = CAPTURE_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let _switch = crate::telemetry::test_support::lock_prompt_switch();
        let dir = tempfile::tempdir().expect("a config dir");
        let instance = instance_under(dir.path());
        let http = config_with(concat!(
            "[telemetry]\ndetail = \"full\"\n",
            "[[telemetry.sinks]]\ntype = \"http\"\nurl = \"http://127.0.0.1:1/\"\ncapture = [\"prompts\"]\n",
        ));
        let _ = configured_with_warnings(&http, &instance, &no_env);
        assert!(
            loopctl::tracing_spans::prompt_capture(),
            "an http sink capturing prompts takes the request shape's system prompt through \
             the relay: the switch is on for it, http sink alone"
        );
        let narrowed = config_with(concat!(
            "[telemetry]\ndetail = \"full\"\ncapture = [\"prompts\", \"responses\"]\n",
            "[[telemetry.sinks]]\ntype = \"http\"\nurl = \"http://127.0.0.1:1/\"\ncapture = [\"tool_io\"]\n",
        ));
        let _ = configured_with_warnings(&narrowed, &instance, &no_env);
        assert!(
            !loopctl::tracing_spans::prompt_capture(),
            "an http sink whose own list serves no prompt leaves the switch off, whatever the \
             session captures"
        );
        let refused = config_with(
            "[telemetry]\ndetail = \"full\"\n[[telemetry.sinks]]\ntype = \"http\"\nurl = \"http://127.0.0.1:1/\"\ncapture = [\"prompts\"]\n[telemetry.sinks.headers_env]\nX-Test = \"DCH_TEST_HTTP_TOKEN\"\n",
        );
        let (_, _, said) = configured_with_warnings(&refused, &instance, &|variable: &str| {
            (variable == "DCH_TEST_HTTP_TOKEN")
                .then(|| "a\nb".to_string())
                .ok_or(std::env::VarError::NotPresent)
        });
        assert!(
            said.contains("a value HTTP cannot take"),
            "the sink with a header HTTP cannot take is refused at its start: {said}"
        );
        assert!(
            !loopctl::tracing_spans::prompt_capture(),
            "and a refused http sink serves nothing: the switch stays off"
        );
        loopctl::tracing_spans::set_prompt_capture(false);
    }

    #[cfg(unix)]
    #[test]
    fn the_content_switches_follow_the_exporters_built_whatever_the_sinks() {
        fn no_env(_: &str) -> Result<String, std::env::VarError> {
            Err(std::env::VarError::NotPresent)
        }
        let _environment = CAPTURE_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let _switch = crate::telemetry::test_support::lock_prompt_switch();
        let dir = tempfile::tempdir().expect("a config dir");
        let instance = instance_under(dir.path());
        let file = config_with(
            "[telemetry]\ndetail = \"full\"\ncapture = [\"prompts\", \"responses\", \"tool_io\"]\n\
             [[telemetry.sinks]]\ntype = \"file\"\n",
        );
        let _ = configured_with_warnings(&file, &instance, &no_env);
        assert!(
            !loopctl::tracing_spans::turn_content_capture()
                && !loopctl::tracing_spans::tool_content_capture(),
            "a file sink alone turns neither on: its records carry the content through the \
             recorder's hooks, and the span is left for the exporters"
        );
        #[cfg(feature = "telemetry-otel")]
        {
            let exporter = |detail: &str, capture: &str| {
                config_with(&format!(
                    "[telemetry]\ndetail = \"{detail}\"\n[[telemetry.sinks]]\ntype = \"otlp\"\nendpoint = \"http://127.0.0.1:1\"\ncapture = [{capture}]\n"
                ))
            };
            let switches_after = |detail: &str, capture: &str| -> (bool, bool) {
                let (handle, _, _) =
                    configured_with_warnings(&exporter(detail, capture), &instance, &no_env);
                assert!(
                    handle.is_on(),
                    "the exporter builds on the loopback endpoint"
                );
                (
                    loopctl::tracing_spans::turn_content_capture(),
                    loopctl::tracing_spans::tool_content_capture(),
                )
            };
            assert_eq!(
                switches_after("full", ""),
                (false, false),
                "an exporter capturing no class"
            );
            assert_eq!(
                switches_after("full", "\"tool_io\""),
                (false, true),
                "tool I/O alone: the tool's on, the turn's off"
            );
            assert_eq!(
                switches_after("full", "\"responses\""),
                (false, false),
                "the reply alone leaves the turn's off, the prompt's class with it"
            );
            assert_eq!(
                switches_after("full", "\"prompts\""),
                (false, false),
                "and the prompt alone"
            );
            assert_eq!(
                switches_after("full", "\"prompts\", \"responses\""),
                (true, false),
                "the prompt and the reply together turn the turn's on, and only the turn's"
            );
            assert_eq!(
                switches_after("lifecycle", "\"prompts\", \"responses\", \"tool_io\""),
                (false, false),
                "a lifecycle run lists every class and serves none on the spans: the exporter \
                 stands for its metadata alone"
            );
            assert_eq!(
                switches_after("full", "\"prompts\", \"responses\", \"tool_io\""),
                (true, true),
                "the same table at full turns both on"
            );
        }
        let off = config_with(
            "[telemetry]\ndetail = \"off\"\n[[telemetry.sinks]]\ntype = \"otlp\"\nendpoint = \"http://127.0.0.1:1\"\ncapture = [\"prompts\", \"responses\", \"tool_io\"]\n",
        );
        let (handle, _, _) = configured_with_warnings(&off, &instance, &no_env);
        assert!(!handle.is_on(), "a run with telemetry off builds nothing");
        assert!(
            !loopctl::tracing_spans::turn_content_capture()
                && !loopctl::tracing_spans::tool_content_capture(),
            "and leaves both off, the table's list notwithstanding"
        );
        loopctl::tracing_spans::set_turn_content_capture(false);
        loopctl::tracing_spans::set_tool_content_capture(false);
    }

    #[cfg(unix)]
    #[test]
    fn the_content_cap_is_the_recorder_s_own() {
        // `max_field_bytes` is one figure for the file and the wire: the
        // recorder's cap is the switch's, whatever the sinks, and follows the
        // configuration each time it changes. The scrub beside it is
        // installed only when the recorder scrubs, and that is proven where
        // it can be seen — on the wire, by the integration pin
        // `a_captured_secret_is_scrubbed_before_it_leaves`.
        let _switch = crate::telemetry::test_support::lock_prompt_switch();
        let dir = tempfile::tempdir().expect("a config dir");
        let instance = instance_under(dir.path());
        let configured = |section: &str| {
            let config = config_with(section);
            let _ = configured_with_warnings(&config, &instance, &|_| {
                Err(std::env::VarError::NotPresent)
            });
        };
        configured(
            "[telemetry]\ndetail = \"full\"\nmax_field_bytes = 512\n[[telemetry.sinks]]\ntype = \"file\"\n",
        );
        assert_eq!(
            loopctl::tracing_spans::content_max_bytes(),
            512,
            "the cap is the recorder's own figure"
        );
        configured("[telemetry]\ndetail = \"off\"\nmax_field_bytes = 4096\n");
        assert_eq!(
            loopctl::tracing_spans::content_max_bytes(),
            4096,
            "and follows the configuration, a telemetry-off run included"
        );
    }

    #[cfg(unix)]
    #[test]
    fn the_recorder_says_a_failed_rekey_through_the_ear_the_mode_chose() {
        // The recorder's one mid-session word — a sink that cannot file its
        // records under the session — goes through the reporter the mode
        // handed in, and never to the terminal: in the TUI the terminal is
        // the drawing. Here the ear is the test's own, and `pending/` is
        // read-only so the first rekey fails.
        use std::os::unix::fs::PermissionsExt;
        use std::time::{Duration, Instant};
        if !permission_bits_enforced() {
            eprintln!("skipped: permission bits are not enforced for this user (root)");
            return;
        }

        let dir = tempfile::tempdir().expect("a config dir");
        let instance = instance_under(dir.path());
        let root = dir.path().join("telemetry");
        let config = config_with(&format!(
            "[telemetry]\ndetail = \"full\"\n[[telemetry.sinks]]\ntype = \"file\"\ndir = {}\n",
            toml::Value::String(root.display().to_string())
        ));
        let said = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let ear = std::sync::Arc::clone(&said);
        let reporter: SinkReporter = std::sync::Arc::new(move |message: &str| {
            ear.lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(message.to_owned());
        });
        let install = TracingInstall::detached(false, None);
        let handle = configure(
            &install,
            &config,
            &flags(&[]),
            &instance,
            reporter,
            &fresh(),
        );
        assert!(handle.is_on(), "the recorder runs over the file sink");
        let pending = root.join("pending");
        std::fs::set_permissions(&pending, std::fs::Permissions::from_mode(0o500))
            .expect("pending left read-only");
        let session = uuid::Uuid::new_v4();
        assert_eq!(
            handle.record(dch_telemetry::Parts {
                kind: dch_telemetry::Kind::RunStart,
                turn: None,
                call_id: None,
                span: None,
                data: serde_json::json!({ "session": session.to_string() }),
            }),
            dch_telemetry::record::Recorded::Queued,
            "the run start is queued"
        );
        let deadline = Instant::now() + Duration::from_secs(5);
        while said
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_empty()
            && Instant::now() < deadline
        {
            std::thread::sleep(Duration::from_millis(5));
        }
        std::fs::set_permissions(&pending, std::fs::Permissions::from_mode(0o700))
            .expect("pending writable again, so the retry adopts");
        let report = handle.shutdown(Duration::from_secs(2));
        assert!(
            report.flushed,
            "the recorder answers its shutdown: {report:?}"
        );
        let said = said
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        assert_eq!(said.len(), 1, "said once: {said:?}");
        assert!(
            said[0].contains("could not file its records under the session"),
            "the failed rekey's word, through the mode's ear: {said:?}"
        );
    }

    #[test]
    fn a_file_sink_that_cannot_open_is_reported_and_nothing_runs() {
        // A file sink whose directory cannot be made is skipped with one
        // warning and one line to the operator; with no sink left, nothing
        // runs: the disabled handle, and no relay.
        let dir = tempfile::tempdir().expect("a config dir");
        let instance = instance_under(dir.path());
        let blocked = dir.path().join("blocked");
        std::fs::write(&blocked, b"not a directory").expect("a file where the sink wants a tree");
        let config = config_with(&format!(
            "[telemetry]\ndetail = \"full\"\n[[telemetry.sinks]]\ntype = \"file\"\ndir = {}\n",
            toml::Value::String(blocked.join("telemetry").display().to_string())
        ));
        let _capture = CAPTURE_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        ensure_benign_global();
        let buffer = Buffer::default();
        let capture = tracing_subscriber::fmt()
            .with_max_level(tracing::Level::WARN)
            .with_ansi(false)
            .with_writer(buffer.clone())
            .finish();
        let install = TracingInstall::detached(false, None);
        let handle = tracing::subscriber::with_default(capture, || {
            configure(
                &install,
                &config,
                &flags(&[]),
                &instance,
                crate::telemetry::terminal_line(),
                &fresh(),
            )
        });
        let text = buffer.text();
        assert!(
            text.contains("kind=\"telemetry.sink\"") && text.contains("sink=\"file\""),
            "one warning names the file sink: {text}"
        );
        assert!(!handle.is_on(), "nothing runs");
        assert_eq!(install.layer_count(), 0, "no relay without a recorder");
    }

    /// A run that resumed a session with one restored message.
    fn resumed() -> ResumeControl {
        ResumeControl::Resumed(Box::new(crate::resume::ResumeOutcome {
            session_id: uuid::Uuid::parse_str("00000000-0000-0000-0000-000000000002")
                .expect("a uuid"),
            model: "test-model".to_string(),
            messages: vec![dch_tui::TuiMessage::User {
                text: "earlier".to_string(),
                timestamp: Utc::now(),
                steered: false,
                unsent: false,
            }],
            machine: Some(Vec::new()),
            tokens: crate::session::SessionTokens::default(),
            machine_compactions: 0,
            title: None,
            naming_subject: None,
            permission_mode: None,
            overlay: dch_config::SessionOverlay::new(),
            history: Vec::new(),
            defaults_hash: None,
            saved_at: chrono::Utc::now(),
        }))
    }

    /// The records `configure` staged for `instance`, read back once the
    /// guard's drop has written the close.
    fn staged_records(
        dir: &Path,
        instance: &Instance,
        handle: TelemetryHandle,
    ) -> Vec<serde_json::Value> {
        drop(crate::telemetry::Recorder::new(handle));
        let path = dir
            .join("telemetry")
            .join("pending")
            .join(instance.staging_name())
            .join("events.jsonl");
        let text = std::fs::read_to_string(&path).expect("the staged file reads");
        text.lines()
            .map(|line| serde_json::from_str(line).expect("a record per line"))
            .collect()
    }

    #[test]
    fn a_resumed_control_opens_configures_then_resumes_in_that_order() {
        // The envelope as every doc lists it: the session opens, the
        // configuration is written, and the resume the control carries
        // follows — with the resumed id already in the open record, since
        // the open names what it continued. The guard's drop closes last.
        let dir = tempfile::tempdir().expect("a config dir");
        let instance = instance_under(dir.path());
        let config = config_with("[telemetry]\ndetail = \"full\"\n");
        let install = TracingInstall::detached(false, None);
        let control = resumed();
        let ResumeControl::Resumed(outcome) = &control else {
            panic!("a resumed control: {control:?}");
        };
        let resumed_id = outcome.session_id;
        let handle = configure(
            &install,
            &config,
            &flags(&[]),
            &instance,
            crate::telemetry::terminal_line(),
            &control,
        );
        assert!(handle.is_on(), "a live recorder");
        let records = staged_records(dir.path(), &instance, handle);
        let kinds: Vec<&str> = records
            .iter()
            .map(|record| record["kind"].as_str().expect("a kind"))
            .collect();
        assert_eq!(
            kinds,
            [
                "session.open",
                "session.config",
                "session.resume",
                "session.close"
            ],
            "the envelope in order, then the guard's close: {kinds:?}"
        );
        assert_eq!(
            records[0]["data"]["mode"],
            serde_json::json!("headless"),
            "the instance's mode: {}",
            records[0]
        );
        assert_eq!(
            records[0]["data"]["resumed"],
            serde_json::json!(resumed_id),
            "the open names the session continued: {}",
            records[0]
        );
        assert_eq!(
            records[1]["data"]["path"],
            serde_json::Value::Null,
            "no configuration file named by the flags: {}",
            records[1]
        );
        assert_eq!(
            records[2]["data"]["session"],
            serde_json::json!(resumed_id),
            "the resume record names it too: {}",
            records[2]
        );
    }

    #[test]
    fn a_fresh_control_opens_and_configures_with_no_resume() {
        // A run that resumed nothing writes no resume record, and its open
        // says so: `resumed` is null.
        let dir = tempfile::tempdir().expect("a config dir");
        let instance = instance_under(dir.path());
        let config = config_with("[telemetry]\ndetail = \"full\"\n");
        let install = TracingInstall::detached(false, None);
        let handle = configure(
            &install,
            &config,
            &flags(&[]),
            &instance,
            crate::telemetry::terminal_line(),
            &fresh(),
        );
        assert!(handle.is_on(), "a live recorder");
        let records = staged_records(dir.path(), &instance, handle);
        let kinds: Vec<&str> = records
            .iter()
            .map(|record| record["kind"].as_str().expect("a kind"))
            .collect();
        assert_eq!(
            kinds,
            ["session.open", "session.config", "session.close"],
            "no resume record for a fresh run: {kinds:?}"
        );
        assert_eq!(
            records[0]["data"]["resumed"],
            serde_json::Value::Null,
            "nothing resumed: {}",
            records[0]
        );
    }

    #[test]
    fn an_off_run_leaves_the_metrics_slot_empty() {
        // At `off` nothing is swapped into the slot, metrics layer
        // included; a live run swaps the relay and loopctl's metrics layer,
        // two layers, and its handle hands loopctl's observer out.
        let dir = tempfile::tempdir().expect("a config dir");
        let instance = instance_under(dir.path());
        let off = config_with("[telemetry]\ndetail = \"off\"\n");
        let install = TracingInstall::detached(false, None);
        let handle = configure(
            &install,
            &off,
            &flags(&[]),
            &instance,
            crate::telemetry::terminal_line(),
            &fresh(),
        );
        assert!(!handle.is_on(), "the disabled handle at off");
        assert_eq!(install.swaps(), 0, "no layer is set at off");
        assert_eq!(install.layer_count(), 0, "and the slot holds nothing");

        let on = config_with("[telemetry]\ndetail = \"full\"\n");
        let handle = configure(
            &install,
            &on,
            &flags(&[]),
            &instance,
            crate::telemetry::terminal_line(),
            &fresh(),
        );
        assert!(handle.is_on(), "a live recorder over the file sink");
        assert!(handle.metrics_observer().is_some(), "hooked in");
        assert_eq!(install.swaps(), 1, "one swap for the live run");
        assert_eq!(
            install.layer_count(),
            2,
            "the relay and loopctl's metrics layer"
        );
        let records = staged_records(dir.path(), &instance, handle);
        assert!(
            records
                .iter()
                .any(|record| record["kind"] == "session.close"),
            "the run closes: {records:?}"
        );
    }

    /// A sink that keeps every record it is handed, for a pin to read.
    #[derive(Clone, Default)]
    struct KeepingSink(Arc<std::sync::Mutex<Vec<dch_telemetry::Record>>>);

    impl Sink for KeepingSink {
        fn name(&self) -> &'static str {
            "keeping"
        }

        fn accepts(&self, _kind: dch_telemetry::Kind) -> bool {
            true
        }

        fn write_batch(
            &mut self,
            records: &[dch_telemetry::Record],
        ) -> Result<(), dch_telemetry::SinkError> {
            self.0
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .extend_from_slice(records);
            Ok(())
        }

        fn flush(&mut self) -> Result<(), dch_telemetry::SinkError> {
            Ok(())
        }

        fn rekey(&mut self, _session: Option<uuid::Uuid>) -> Result<(), dch_telemetry::SinkError> {
            Ok(())
        }

        fn finish(&mut self) -> Result<(), dch_telemetry::SinkError> {
            Ok(())
        }
    }

    #[test]
    fn the_metrics_layer_is_the_only_listener_of_loopctl_metrics() {
        use dch_telemetry::Kind;
        use tracing_subscriber::layer::SubscriberExt as _;

        // The slot's shape over one recorder, as `layers_over` builds it:
        // a boxed list of the relay and loopctl's metrics layer, neither
        // filtered, each gating itself. A metric event on
        // `loopctl::metrics` naming a metric loopctl's catalog does not know
        // reaches the metrics layer — which counts the name as drift — and
        // no record; a `dch::*` event beside it reaches the relay alone.
        let _capture = CAPTURE_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        ensure_benign_global();

        let kept = KeepingSink::default();
        let options = TelemetryOptions {
            policy: dch_telemetry::ContentPolicy::with_default_capture(Detail::Full),
            snapshot_secs: 0,
            ..TelemetryOptions::defaults()
        };
        let (handle, _join) = Recorder::spawn(options, vec![Box::new(kept.clone())], None);
        let registry = Arc::new(MetricsRegistry::default());
        let layers: Vec<
            Box<dyn tracing_subscriber::Layer<tracing_subscriber::Registry> + Send + Sync>,
        > = vec![
            Box::new(RelayLayer::new(handle.clone())),
            Box::new(MetricsLayer::new(Arc::clone(&registry))),
        ];
        tracing::subscriber::with_default(tracing_subscriber::registry().with(layers), || {
            tracing::debug!(
                target: "loopctl::metrics",
                metric = "loopctl.no.such.metric"
            );
            tracing::debug!(target: "dch::x", "the second event");
        });
        let report = handle.shutdown_closing(
            std::time::Duration::from_secs(5),
            dch_telemetry::Closing::Normal,
        );
        assert!(report.flushed, "the recorder drained: {report:?}");
        let records = kept
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let lifted: Vec<&dch_telemetry::Record> = records
            .iter()
            .filter(|record| record.kind == Kind::TraceEvent)
            .collect();
        assert_eq!(
            lifted.len(),
            1,
            "the relay lifted the dch::x event alone: {records:?}"
        );
        assert_eq!(lifted[0].data["target"], serde_json::json!("dch::x"));
        assert_eq!(
            registry.snapshot().unknown_metric,
            1,
            "the metrics layer heard its event and refused the name as drift"
        );
        assert!(
            records
                .iter()
                .all(|record| record.data.get("target")
                    != Some(&serde_json::json!("loopctl::metrics"))),
            "no metric event reached a record: {records:?}"
        );
    }

    #[test]
    fn headers_come_from_the_environment_only() {
        // The variable's value is read once, at the mapping, and lands in
        // the header under its configured name; with the variable unset no
        // header is built empty, no sink stands, and the one notice names
        // the variable and never a value.
        let dir = tempfile::tempdir().expect("a config dir");
        let instance = instance_under(dir.path());
        let config = config_with(
            "[telemetry]\ndetail = \"full\"\n[[telemetry.sinks]]\ntype = \"http\"\nurl = \"https://logs.example/x\"\
             \n[telemetry.sinks.headers_env]\nX-Test = \"DCH_TEST_HTTP_TOKEN\"\n",
        );
        // The variable is read from a table of the pin's own, never the
        // process environment: a test that wrote it would race every
        // sibling reading the environment on another thread, and no lock
        // reaches the native code that reads it.
        let held = |variable: &str| {
            (variable == "DCH_TEST_HTTP_TOKEN")
                .then(|| "t0k".to_owned())
                .ok_or(std::env::VarError::NotPresent)
        };
        let options = options_from_with(&config, &flags(&[]), &instance, &held);
        let [SinkOptions::Http(http)] = options.sinks.as_slice() else {
            panic!("one http sink: {:?}", options.sinks)
        };
        assert_eq!(
            http.headers,
            vec![("X-Test".to_owned(), "t0k".to_owned())],
            "the header carries the variable's value"
        );
        assert!(http.unset_headers.is_empty(), "{http:?}");

        let absent = |_: &str| Err(std::env::VarError::NotPresent);
        let options = options_from_with(&config, &flags(&[]), &instance, &absent);
        let [SinkOptions::Http(http)] = options.sinks.as_slice() else {
            panic!("one http sink: {:?}", options.sinks)
        };
        assert!(http.headers.is_empty(), "never an empty header: {http:?}");
        assert_eq!(
            http.unset_headers,
            vec![(
                "X-Test".to_owned(),
                "DCH_TEST_HTTP_TOKEN, which is not set".to_owned()
            )]
        );
        let mut said = Vec::new();
        let (sinks, _, _, _) = build_sinks(&options, dir.path(), &mut said);
        assert!(sinks.is_empty(), "no http sink is built");
        assert_eq!(said.len(), 1, "one notice: {said:?}");
        assert_eq!(said[0].0, "http");
        assert!(
            said[0].1.contains("DCH_TEST_HTTP_TOKEN") && !said[0].1.contains("t0k"),
            "naming the variable, never a value: {}",
            said[0].1
        );
    }

    #[test]
    fn an_empty_environment_variable_is_an_unset_header() {
        // A variable exported with no value — `export TOKEN=` in a shell, a
        // line with nothing after the `=` — reads as `Ok("")`, and a header
        // built from it would go to the collector empty, the credential it
        // rejects. It is an unset header instead: no header is built, no
        // sink stands, and the one notice says the variable is set but
        // empty, never a value.
        let dir = tempfile::tempdir().expect("a config dir");
        let instance = instance_under(dir.path());
        let config = config_with(
            "[telemetry]\ndetail = \"full\"\n[[telemetry.sinks]]\ntype = \"http\"\nurl = \"https://logs.example/x\"\n[telemetry.sinks.headers_env]\nX-Test = \"DCH_TEST_HTTP_TOKEN\"\n",
        );
        // Read from the pin's own table: an exported variable with nothing
        // after the `=` is `Ok("")` to the reader.
        let exported_empty = |variable: &str| {
            (variable == "DCH_TEST_HTTP_TOKEN")
                .then(String::new)
                .ok_or(std::env::VarError::NotPresent)
        };
        let options = options_from_with(&config, &flags(&[]), &instance, &exported_empty);
        let [SinkOptions::Http(http)] = options.sinks.as_slice() else {
            panic!("one http sink: {:?}", options.sinks)
        };
        assert!(http.headers.is_empty(), "never an empty header: {http:?}");
        assert_eq!(
            http.unset_headers,
            vec![(
                "X-Test".to_owned(),
                "DCH_TEST_HTTP_TOKEN, which is set but empty".to_owned()
            )],
            "{http:?}"
        );
        let mut said = Vec::new();
        let (sinks, _, _, _) = build_sinks(&options, dir.path(), &mut said);
        assert!(sinks.is_empty(), "no http sink is built");
        assert_eq!(said.len(), 1, "one notice: {said:?}");
        assert!(
            said[0]
                .1
                .contains("DCH_TEST_HTTP_TOKEN, which is set but empty"),
            "the reason in the sink's own words: {}",
            said[0].1
        );
    }

    #[test]
    fn a_sink_capture_narrows_the_global_policy() {
        // A sink listing `responses` captures that class under a `full`
        // global policy and no other; under `lifecycle` it captures nothing,
        // since a class is captured from `full` up only. The sink's list
        // narrows the global policy and never widens it.
        let mut http = HttpSinkOptions::default();
        http.capture.insert(Capture::Responses);
        let sink = SinkOptions::Http(http);
        let policy = sink.policy(&ContentPolicy::with_default_capture(Detail::Full));
        assert!(policy.captures(Capture::Responses), "the listed class");
        assert!(
            !policy.captures(Capture::Prompts),
            "a class the global captures and the sink does not list"
        );
        assert_eq!(policy.detail, Detail::Full, "the global detail");
        assert!(
            policy.records(Kind::ModelResponse) && !policy.records(Kind::TurnHistory),
            "the records the class gates follow the list"
        );
        let policy = sink.policy(&ContentPolicy::with_default_capture(Detail::Lifecycle));
        assert!(
            !policy.captures(Capture::Responses),
            "the global detail gates the class: a sink cannot widen"
        );
        assert_eq!(policy.detail, Detail::Lifecycle);
        assert!(
            !policy.records(Kind::ModelResponse),
            "and so the record is not offered"
        );
    }

    #[test]
    fn the_options_debug_never_shows_a_header_value() {
        // A header's value is a token the operator read from the
        // environment, and a URL's query can carry one too: the Debug shows
        // the header by name as `<set>` and the query as `<query>`, and
        // neither value anywhere.
        let http = HttpSinkOptions {
            url: "https://logs.example/x?token=q1".to_owned(),
            headers: vec![("Authorization".to_owned(), "s3cr3t".to_owned())],
            ..HttpSinkOptions::default()
        };
        let text = format!("{http:?}");
        assert!(
            !text.contains("s3cr3t") && !text.contains("q1"),
            "no value printed: {text}"
        );
        assert!(
            text.contains("Authorization: <set>") && text.contains("?<query>"),
            "the name and the masked query: {text}"
        );
    }

    #[tokio::test]
    #[cfg(feature = "telemetry-http")]
    async fn with_the_feature_the_http_sink_is_built_from_the_config() {
        // An http table resolves to a sink built on the test's runtime:
        // one sink, named `http`, and nothing said.
        let dir = tempfile::tempdir().expect("a config dir");
        let instance = instance_under(dir.path());
        let config = config_with(
            "[telemetry]\ndetail = \"full\"\n[[telemetry.sinks]]\ntype = \"http\"\nurl = \"http://127.0.0.1:1/\"\n",
        );
        let options = options_from(&config, &flags(&[]), &instance);
        let mut said = Vec::new();
        let (sinks, _, _, _) = build_sinks(&options, dir.path(), &mut said);
        assert_eq!(sinks.len(), 1, "one sink built: {said:?}");
        assert_eq!(sinks[0].name(), "http");
        assert!(said.is_empty(), "nothing said: {said:?}");
    }

    #[cfg(feature = "telemetry-otel")]
    #[test]
    fn the_otlp_filter_admits_the_span_tree_only_as_the_capture_allows() {
        // The gate is a `Targets` read per metadata: dch's lifecycle events
        // at `INFO` and never its debug ones, the engine's tree and the
        // compactor's at `DEBUG` and never at `TRACE`, and the content
        // target at no level — until the sink captures a content class,
        // when that one target is admitted at `DEBUG` and nothing else
        // changes.
        let plain = export::admission(false);
        assert!(
            plain.would_enable("dch::signal", &tracing::Level::INFO),
            "lifecycle events, under the dch:: prefix"
        );
        assert!(
            !plain.would_enable("dch", &tracing::Level::INFO),
            "the bare target is nobody's: the directive is dch::"
        );
        assert!(
            !plain.would_enable("dch_tools::output", &tracing::Level::WARN)
                && !plain.would_enable("dch_permissions::memory", &tracing::Level::WARN)
                && !plain.would_enable("dchloop", &tracing::Level::INFO),
            "a directive is a string prefix: dch bare would reach the sibling crates, whose \
             warnings carry the operator's paths and patterns"
        );
        assert!(
            plain.would_enable("dch::guard", &tracing::Level::WARN),
            "under dch, louder"
        );
        assert!(
            !plain.would_enable("dch", &tracing::Level::DEBUG),
            "no debug of dch's own"
        );
        assert!(
            plain.would_enable("loopctl::engine", &tracing::Level::DEBUG),
            "the span tree"
        );
        assert!(
            !plain.would_enable("loopctl::engine", &tracing::Level::TRACE),
            "and no trace"
        );
        assert!(plain.would_enable("loopctl::compact", &tracing::Level::DEBUG));
        assert!(plain.would_enable("loopctl::provider::forensics", &tracing::Level::DEBUG));
        assert!(
            !plain.would_enable("dch::content", &tracing::Level::DEBUG),
            "no content"
        );
        assert!(
            !plain.would_enable("dch::content", &tracing::Level::INFO)
                && !plain.would_enable("dch::content", &tracing::Level::ERROR),
            "and none at the levels the dch prefix would admit: the target is off, not merely under DEBUG"
        );
        assert!(
            !plain.would_enable("loopctl::metrics", &tracing::Level::DEBUG),
            "no metric events"
        );
        assert!(
            !plain.would_enable("dch::telemetry", &tracing::Level::WARN),
            "the telemetry's own warnings, with their paths, stay home"
        );
        assert!(
            plain.would_enable("dch::telemetry", &tracing::Level::ERROR),
            "its errors go"
        );
        let content = export::admission(true);
        assert!(
            content.would_enable("dch::content", &tracing::Level::DEBUG),
            "the content spans"
        );
        assert!(
            !content.would_enable("dch", &tracing::Level::DEBUG),
            "dch's own debug still not"
        );
        assert!(
            content.would_enable("loopctl::engine", &tracing::Level::DEBUG),
            "the rest unchanged"
        );
    }

    #[cfg(feature = "telemetry-otel")]
    #[test]
    fn a_refused_exporter_leaves_the_span_content_off_whatever_the_policy_captures() {
        let _environment = CAPTURE_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let _switch = crate::telemetry::test_support::lock_prompt_switch();
        let dir = tempfile::tempdir().expect("a config dir");
        let instance = instance_under(dir.path());
        let lookup = |name: &str| match name {
            "DCH_TEST_OTLP_TOKEN" => Ok("Basic cHJpdmF0ZQ==".to_string()),
            _ => Err(std::env::VarError::NotPresent),
        };
        let switches = || {
            (
                loopctl::tracing_spans::prompt_capture(),
                loopctl::tracing_spans::turn_content_capture(),
                loopctl::tracing_spans::tool_content_capture(),
            )
        };
        loopctl::tracing_spans::set_prompt_capture(true);
        loopctl::tracing_spans::set_turn_content_capture(true);
        loopctl::tracing_spans::set_tool_content_capture(true);

        let refused = config_with(concat!(
            "[telemetry]\ndetail = \"full\"\njson_logs = true\n",
            "[[telemetry.sinks]]\ntype = \"otlp\"\nendpoint = \"http://collector.example:4318\"\n",
            "capture = [\"prompts\", \"responses\", \"tool_io\"]\n",
            "headers_env = { Authorization = \"DCH_TEST_OTLP_TOKEN\" }\n",
        ));
        let (handle, _, text) = configured_with_warnings(&refused, &instance, &lookup);
        assert!(!handle.is_on(), "no recorder over a sink that is not there");
        assert!(
            text.contains("could not be built and is skipped"),
            "the exporter was refused: {text}"
        );
        assert_eq!(
            switches(),
            (false, false, false),
            "the policy captures every class and nothing stands to take them: every switch \
             off, and no JSON log or DEBUG tree reads the request shape's system prompt or \
             the turn's input and reply or a tool call's arguments and result off the shared \
             span"
        );

        let beside_file = config_with(concat!(
            "[telemetry]\ndetail = \"full\"\njson_logs = true\n",
            "[[telemetry.sinks]]\ntype = \"otlp\"\nendpoint = \"http://collector.example:4318\"\n",
            "capture = [\"prompts\", \"responses\", \"tool_io\"]\n",
            "headers_env = { Authorization = \"DCH_TEST_OTLP_TOKEN\" }\n",
            "[[telemetry.sinks]]\ntype = \"file\"\n",
        ));
        let (handle, _, _) = configured_with_warnings(&beside_file, &instance, &lookup);
        assert!(handle.is_on(), "the file sink stands");
        assert_eq!(
            switches(),
            (true, false, false),
            "the file's records take the request shape's system prompt through the relay, so \
             the prompt switch is on for them; the turn's and the tool's content, which only \
             exporters forward, stay off with the refused exporter"
        );

        let tool_only = config_with(concat!(
            "[telemetry]\ndetail = \"full\"\n",
            "[[telemetry.sinks]]\ntype = \"otlp\"\nendpoint = \"http://127.0.0.1:1\"\n",
            "capture = [\"tool_io\"]\n",
        ));
        let (handle, _, _) = configured_with_warnings(&tool_only, &instance, &lookup);
        assert!(
            handle.is_on(),
            "the exporter builds on the loopback endpoint"
        );
        assert_eq!(
            switches(),
            (false, false, true),
            "the built exporter's own policy decides: tool I/O alone, the tool's on"
        );

        let off =
            config_with("[telemetry]\ndetail = \"off\"\n[[telemetry.sinks]]\ntype = \"file\"\n");
        let (handle, _, _) = configured_with_warnings(&off, &instance, &lookup);
        assert!(!handle.is_on() && switches() == (false, false, false));

        loopctl::tracing_spans::set_prompt_capture(false);
        loopctl::tracing_spans::set_turn_content_capture(false);
        loopctl::tracing_spans::set_tool_content_capture(false);
    }

    #[test]
    #[cfg(feature = "telemetry-otel")]
    fn a_periodic_push_held_through_the_flush_leaves_the_final_reading_last() {
        // The periodic push takes its reading and parks before it lands,
        // and the flush arrives meanwhile with a newer reading. Through the
        // one gate the flush waits: the parked push lands first and the
        // final reading lands after it, and the loop, finding the flag at
        // its next tick, stands down — nothing follows the shutdown. A
        // flush that ran beside the parked push would finish first, and
        // the older reading would land last in the collector, over the
        // final one. The push is scripted and the period is short: the
        // pin reads the order the pushes landed in, not a collector. The
        // runtime is a multi-thread one the pin enters and never blocks:
        // the periodic task runs on its workers while the pin waits.
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_time()
            .build()
            .expect("the pin's runtime");
        let _entered = runtime.enter();
        let reading = Arc::new(std::sync::atomic::AtomicU64::new(1));
        let landed = Arc::new(Mutex::new(Vec::<String>::new()));
        let first_call = std::sync::atomic::AtomicBool::new(true);
        let (parked_tx, parked_rx) = std::sync::mpsc::channel::<()>();
        let (go_tx, go_rx) = std::sync::mpsc::channel::<()>();
        let go_rx = Mutex::new(Some(go_rx));
        let push: MetricsPush = {
            let reading = Arc::clone(&reading);
            let landed = Arc::clone(&landed);
            Arc::new(move || {
                let seen = reading.load(std::sync::atomic::Ordering::SeqCst);
                if first_call.swap(false, std::sync::atomic::Ordering::SeqCst) {
                    let _ = parked_tx.send(());
                    let release = go_rx
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .take();
                    if let Some(release) = release {
                        let _ = release.recv_timeout(std::time::Duration::from_secs(10));
                    }
                }
                landed
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .push(format!("push {seen}"));
            })
        };
        let shut = Arc::clone(&landed);
        let shut_once = Mutex::new(false);
        let flush = arm_metrics_push(
            push,
            std::time::Duration::from_millis(20),
            || {},
            move |_bound| {
                let mut shut_once = shut_once
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if std::mem::replace(&mut *shut_once, true) {
                    return Ok(());
                }
                shut.lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .push("shut down".to_string());
                Ok(())
            },
            || {},
        );
        parked_rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("the periodic push is running, parked on its first reading");
        reading.store(2, std::sync::atomic::Ordering::SeqCst);

        let flush_again = Arc::clone(&flush);
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = done_tx.send(flush(std::time::Duration::from_secs(5)));
        });
        // A flush that waits on the gate cannot finish while the periodic
        // push holds it; one that pushes beside it finishes here. The waits
        // are the std thread's, not the runtime's: a worker parked in the
        // sync push keeps the runtime's own timers from turning.
        let beside = done_rx.recv_timeout(std::time::Duration::from_millis(300));
        go_tx.send(()).expect("the parked push is still listening");
        let outcome = match beside {
            Ok(answered) => answered,
            Err(_) => done_rx
                .recv_timeout(std::time::Duration::from_secs(5))
                .expect("the flush answers once the gate is let go"),
        };
        outcome.expect("the flush answers Ok");
        std::thread::sleep(std::time::Duration::from_millis(80));

        assert_eq!(
            *landed
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
            vec![
                "push 1".to_string(),
                "push 2".to_string(),
                "shut down".to_string()
            ],
            "the parked push lands first, the final reading after it, and the loop stands down"
        );
        flush_again(std::time::Duration::from_secs(5)).expect("a second flush answers Ok");
        assert_eq!(
            landed
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .len(),
            3,
            "and pushes nothing and shuts nothing down a second time"
        );
    }

    #[test]
    #[cfg(feature = "telemetry-otel")]
    fn a_second_flush_waits_for_the_first_s_operation_and_answers_its_result() {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_time()
            .build()
            .expect("the pin's runtime");
        let _entered = runtime.enter();
        let landed = Arc::new(Mutex::new(Vec::<String>::new()));
        let park_final = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (landed_tx, landed_rx) = std::sync::mpsc::channel::<()>();
        let (parked_tx, parked_rx) = std::sync::mpsc::channel::<()>();
        let (go_tx, go_rx) = std::sync::mpsc::channel::<()>();
        let go_rx = Mutex::new(Some(go_rx));
        let push: MetricsPush = {
            let landed = Arc::clone(&landed);
            let park_final = Arc::clone(&park_final);
            Arc::new(move || {
                if park_final.swap(false, std::sync::atomic::Ordering::SeqCst) {
                    let _ = parked_tx.send(());
                    let release = go_rx
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .take();
                    if let Some(release) = release {
                        let _ = release.recv_timeout(std::time::Duration::from_secs(10));
                    }
                    landed
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .push("final push".to_string());
                } else {
                    let _ = landed_tx.send(());
                    landed
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .push("periodic push".to_string());
                }
            })
        };
        let shut = Arc::clone(&landed);
        let shut_once = Mutex::new(false);
        let flush = arm_metrics_push(
            push,
            std::time::Duration::from_secs(10),
            || {},
            move |_bound| {
                let mut shut_once = shut_once
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if std::mem::replace(&mut *shut_once, true) {
                    return Ok(());
                }
                shut.lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .push("shut down".to_string());
                Err("the exporter's shutdown refused".to_string())
            },
            || {},
        );
        landed_rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("the periodic task's first push lands");
        park_final.store(true, std::sync::atomic::Ordering::SeqCst);

        let first_flush = Arc::clone(&flush);
        let (first_tx, first_rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = first_tx.send(first_flush(std::time::Duration::from_secs(5)));
        });
        parked_rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("the first flush is parked inside its final push");
        let returned = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let second_flush = Arc::clone(&flush);
        let second_returned = Arc::clone(&returned);
        let (second_tx, second_rx) = std::sync::mpsc::channel();
        let (started_tx, started_rx) = std::sync::mpsc::channel::<()>();
        std::thread::spawn(move || {
            let _ = started_tx.send(());
            let answer = second_flush(std::time::Duration::from_secs(5));
            second_returned.store(true, std::sync::atomic::Ordering::SeqCst);
            let _ = second_tx.send(answer);
        });
        started_rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("the second caller has arrived at the flush");
        std::thread::sleep(std::time::Duration::from_millis(300));
        assert!(
            !returned.load(std::sync::atomic::Ordering::SeqCst),
            "the second flush, arrived, waits while the first is parked in its push"
        );

        go_tx.send(()).expect("the parked push is still listening");
        let second = second_rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("the second answers once the first's operation settles");
        let first = first_rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("the first answers its own operation");
        assert_eq!(
            first,
            Err("the exporter's shutdown refused".to_string()),
            "the first flush answers its own shutdown's refusal"
        );
        assert_eq!(
            second, first,
            "and the second answers that very result — a waiter that answered Ok would not"
        );
        assert_eq!(
            *landed
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
            vec![
                "periodic push".to_string(),
                "final push".to_string(),
                "shut down".to_string()
            ],
            "the final push lands, then the shutdown, once"
        );
    }

    #[test]
    #[cfg(feature = "telemetry-otel")]
    fn an_owner_panicking_in_its_final_push_releases_the_waiter_with_its_failure() {
        // The owner parks inside its final push; the second caller reaches
        // the condition-variable wait path — the hook under the settled
        // lock says so, and the owner's settle cannot pass that lock until
        // the caller is truly parked — and only then is the owner released
        // to panic. The waiter is woken by the settle's notify alone.
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_time()
            .build()
            .expect("the pin's runtime");
        let _entered = runtime.enter();
        let (landed_tx, landed_rx) = std::sync::mpsc::channel::<()>();
        let (parked_tx, parked_rx) = std::sync::mpsc::channel::<()>();
        let park_final = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let released = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let push: MetricsPush = {
            let park_final = Arc::clone(&park_final);
            let released = Arc::clone(&released);
            Arc::new(move || {
                if park_final.swap(false, std::sync::atomic::Ordering::SeqCst) {
                    let _ = parked_tx.send(());
                    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
                    while !released.load(std::sync::atomic::Ordering::SeqCst) {
                        assert!(
                            std::time::Instant::now() < deadline,
                            "the test releases the parked owner"
                        );
                        std::thread::sleep(std::time::Duration::from_millis(1));
                    }
                    panic!("the scripted final push panics");
                }
                let _ = landed_tx.send(());
            })
        };
        let (waiting_tx, waiting_rx) = std::sync::mpsc::channel::<()>();
        let flush = arm_metrics_push(
            push,
            std::time::Duration::from_secs(10),
            || {},
            |_bound| Ok(()),
            move || {
                let _ = waiting_tx.send(());
            },
        );
        landed_rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("the periodic task's first push lands");
        park_final.store(true, std::sync::atomic::Ordering::SeqCst);

        let owner = Arc::clone(&flush);
        let (owner_tx, owner_rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = owner_tx.send(owner(std::time::Duration::from_secs(5)));
        });
        parked_rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("the owner is parked inside its final push");
        let waiter = Arc::clone(&flush);
        let (waiter_tx, waiter_rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = waiter_tx.send(waiter(std::time::Duration::from_secs(5)));
        });
        waiting_rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("the second caller reached the condition-variable wait path");
        released.store(true, std::sync::atomic::Ordering::SeqCst);
        let answer = waiter_rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("the waiter is woken by the settle's notify once the owner unwinds");
        assert_eq!(
            answer,
            Err("the exporter's final operation panicked before it settled".to_string()),
            "and answers the failure, not a hang and not Ok"
        );
        assert!(
            owner_rx
                .recv_timeout(std::time::Duration::from_secs(5))
                .is_err(),
            "the owner's own thread never answered: the panic resumed its course"
        );
        assert_eq!(
            flush(std::time::Duration::from_secs(5)),
            Err("the exporter's final operation panicked before it settled".to_string()),
            "and a later caller finds the operation settled with that failure"
        );
    }

    #[test]
    #[cfg(feature = "telemetry-otel")]
    fn a_panicking_final_push_still_gets_its_shutdown_attempted_once() {
        for shutdown_panics in [false, true] {
            let park_final = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let push: MetricsPush = {
                let park_final = Arc::clone(&park_final);
                Arc::new(move || {
                    assert!(
                        !park_final.swap(false, std::sync::atomic::Ordering::SeqCst),
                        "the scripted final push panics"
                    );
                })
            };
            let shutdowns = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let finish = {
                let shutdowns = Arc::clone(&shutdowns);
                move |_bound| {
                    shutdowns.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    assert!(!shutdown_panics, "the scripted shutdown panics in turn");
                    Ok(())
                }
            };
            let flush = arm_metrics_push(
                push,
                std::time::Duration::from_secs(10),
                || {},
                finish,
                || {},
            );
            park_final.store(true, std::sync::atomic::Ordering::SeqCst);
            let owner = Arc::clone(&flush);
            let (owner_tx, owner_rx) = std::sync::mpsc::channel();
            std::thread::spawn(move || {
                let _ = owner_tx.send(owner(std::time::Duration::from_secs(5)));
            });
            assert!(
                owner_rx
                    .recv_timeout(std::time::Duration::from_secs(5))
                    .is_err(),
                "the owner's own thread never answered: its panic resumed its course"
            );
            assert_eq!(
                shutdowns.load(std::sync::atomic::Ordering::SeqCst),
                1,
                "the shutdown was attempted once, {shutdown_panics} = it panicked in turn"
            );
            assert_eq!(
                flush(std::time::Duration::from_secs(5)),
                Err("the exporter's final operation panicked before it settled".to_string()),
                "a later caller finds the failure, and attempts no second shutdown"
            );
            assert_eq!(
                shutdowns.load(std::sync::atomic::Ordering::SeqCst),
                1,
                "still once: a panicking shutdown is not retried, and a settled flush restarts nothing"
            );
        }
    }

    #[cfg(feature = "telemetry-otel")]
    #[tokio::test]
    async fn a_recorder_that_could_not_start_leaves_the_span_switches_off_whatever_the_exporter_built()
     {
        // The exporter is built from its table, and the recorder's thread
        // is refused: nothing is armed, and the span switches take nothing
        // from a build that serves nobody — the turn's and the tool's
        // content, and the prompt, stay off the spans a `DEBUG` log could
        // read, as they do for a refused exporter.
        fn no_env(_: &str) -> Result<String, std::env::VarError> {
            Err(std::env::VarError::NotPresent)
        }
        let _environment = CAPTURE_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let _switch = crate::telemetry::test_support::lock_prompt_switch();
        loopctl::tracing_spans::set_prompt_capture(true);
        loopctl::tracing_spans::set_turn_content_capture(true);
        loopctl::tracing_spans::set_tool_content_capture(true);
        let dir = tempfile::tempdir().expect("a config dir");
        let instance = instance_under(dir.path());
        let config = config_with(concat!(
            "[telemetry]\ndetail = \"full\"\n",
            "[[telemetry.sinks]]\ntype = \"otlp\"\nendpoint = \"http://127.0.0.1:1\"\ncapture = [\"prompts\", \"responses\", \"tool_io\"]\n",
        ));
        RECORDER_REFUSED.with(|refused| refused.set(true));
        let configured = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let (handle, _, _) = configured_with_warnings(&config, &instance, &no_env);
            handle
        }));
        RECORDER_REFUSED.with(|refused| refused.set(false));
        let handle = configured.unwrap_or_else(|payload| std::panic::resume_unwind(payload));
        assert!(
            !handle.is_on(),
            "the recorder's refusal leaves the handle disabled"
        );
        assert!(
            !loopctl::tracing_spans::prompt_capture()
                && !loopctl::tracing_spans::turn_content_capture()
                && !loopctl::tracing_spans::tool_content_capture(),
            "and the switches off, whatever the exporter built"
        );
        loopctl::tracing_spans::set_prompt_capture(false);
    }

    #[test]
    fn a_recorder_that_could_not_start_leaves_the_prompt_switch_off_whatever_a_file_sink_captures()
    {
        // The exporter's half of the gap was closed first; this is the
        // relay's: a file sink capturing prompts is built as a sink before
        // the recorder's start is known, and the switch followed it. With
        // the recorder refused there is no relay to read the switch, so it
        // stays off, as for a refused exporter; the same sink with the
        // recorder running turns it on, as now.
        fn no_env(_: &str) -> Result<String, std::env::VarError> {
            Err(std::env::VarError::NotPresent)
        }
        let _environment = CAPTURE_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let _switch = crate::telemetry::test_support::lock_prompt_switch();
        loopctl::tracing_spans::set_prompt_capture(true);
        let dir = tempfile::tempdir().expect("a config dir");
        let instance = instance_under(dir.path());
        let config = config_with(
            "[telemetry]\ndetail = \"full\"\ncapture = [\"prompts\"]\n[[telemetry.sinks]]\ntype = \"file\"\n",
        );
        RECORDER_REFUSED.with(|refused| refused.set(true));
        let configured = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let (handle, _, _) = configured_with_warnings(&config, &instance, &no_env);
            handle
        }));
        RECORDER_REFUSED.with(|refused| refused.set(false));
        let handle = configured.unwrap_or_else(|payload| std::panic::resume_unwind(payload));
        assert!(
            !handle.is_on(),
            "the recorder's refusal leaves the handle disabled"
        );
        assert!(
            !loopctl::tracing_spans::prompt_capture(),
            "and the prompt switch off: no relay runs to read it"
        );
        let _ = configured_with_warnings(&config, &instance, &no_env);
        assert!(
            loopctl::tracing_spans::prompt_capture(),
            "the same file sink with the recorder running turns it on"
        );
        loopctl::tracing_spans::set_prompt_capture(false);
    }

    #[tokio::test]
    #[cfg(feature = "telemetry-otel")]
    async fn a_disabled_handle_arms_nothing_and_shuts_the_exporter_down_unpublished() {
        let _capture = CAPTURE_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        // The OS refuses the recorder's thread: the handle is the disabled
        // one, and the exporter built for it is shut down where it was
        // built — unpublished, its slot empty, no flush armed — rather than
        // installed beside a recorder that would never flush or remove it.
        let dir = tempfile::tempdir().expect("a config dir");
        let instance = instance_under(dir.path());
        let config = config_with(
            "[telemetry]\ndetail = \"full\"\n[[telemetry.sinks]]\ntype = \"otlp\"\nendpoint = \"http://127.0.0.1:1\"\n",
        );
        let options = options_from(&config, &flags(&[]), &instance);
        let mut said = Vec::new();
        let (_sinks, otlp, _, _) = build_sinks(&options, dir.path(), &mut said);
        let otlp = otlp.expect("the otlp table is the exporter's");
        let policy = SinkOptions::Otlp(otlp.clone()).policy(&options.policy);
        let (agent, store) = metrics_hooks();
        let exporter = export::build(
            &otlp,
            &policy,
            Arc::clone(&agent),
            Arc::clone(&store),
            &no_env,
        )
        .expect("the exporter builds");
        let install = TracingInstall::detached(false, None);
        let mut layers = ExportLayers::new();
        let stood = arm_exporters(
            &install,
            &TelemetryHandle::disabled(),
            &(agent, store),
            Some(exporter),
            None,
            &mut layers,
            None,
        );
        assert!(
            !stood,
            "and the answer says so: a build nothing armed stands nothing"
        );
        let holds = install
            .otel_handle()
            .with_current(Option::is_some)
            .unwrap_or(false);
        assert!(!holds, "the slot holds nothing over a disabled handle");
        assert!(layers.is_empty(), "and no layer beside it");
        assert_eq!(install.layer_count(), 0, "nothing swapped in");
    }

    #[tokio::test]
    #[cfg(feature = "telemetry-otel")]
    async fn with_the_feature_the_otlp_table_builds_the_exporter_from_the_config() {
        // An otlp table resolves to no sink and one exporter's options:
        // the layer is built over the recorder's hooks when `configure`
        // runs, lands in its slot, and arms the exit's flush.
        let dir = tempfile::tempdir().expect("a config dir");
        let instance = instance_under(dir.path());
        let config = config_with(
            "[telemetry]\ndetail = \"full\"\n[[telemetry.sinks]]\ntype = \"file\"\n\
             \n[[telemetry.sinks]]\ntype = \"otlp\"\nendpoint = \"http://127.0.0.1:1\"\nlogs = \"on\"\n",
        );
        let options = options_from(&config, &flags(&[]), &instance);
        let mut said = Vec::new();
        let (sinks, exporter, _, _) = build_sinks(&options, dir.path(), &mut said);
        assert_eq!(sinks.len(), 1, "the file sink alone: {said:?}");
        let exporter = exporter.expect("the otlp table is the exporter's");
        assert_eq!(exporter.endpoint, "http://127.0.0.1:1");
        assert_eq!(exporter.protocol, Protocol::Http);
        assert_eq!(
            exporter.metrics,
            MetricsMode::Pipeline,
            "the table's default"
        );
        assert_eq!(exporter.service_name, "dch");
        assert!(said.is_empty(), "nothing said: {said:?}");

        let _environment = CAPTURE_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let install = TracingInstall::detached(false, None);
        let handle = configure(
            &install,
            &config,
            &flags(&[]),
            &instance,
            crate::telemetry::terminal_line(),
            &fresh(),
        );
        assert_eq!(
            install.layer_count(),
            3 + usize::from(cfg!(feature = "telemetry-otel-logs")),
            "the exporter, the relay, the metrics layer and, the table having asked, the logs bridge beside them"
        );
        assert!(handle.export_flush().is_some(), "the exit's flush is armed");
        let _report = handle.shutdown(std::time::Duration::from_secs(5));
        let flushed = handle.export_flush().expect("still armed");
        let started = std::time::Instant::now();
        let _ = flushed(std::time::Duration::from_secs(5));
        assert_eq!(
            install.layer_count(),
            2 + usize::from(cfg!(feature = "telemetry-otel-logs")),
            "the flush took the exporter out of its slot; the relay, the metrics layer and the logs bridge stand"
        );
        assert!(
            started.elapsed() < std::time::Duration::from_secs(5),
            "a refused collector answers at once: {:?}",
            started.elapsed()
        );
    }

    #[cfg(feature = "telemetry-otel")]
    #[test]
    fn an_otlp_table_alone_keeps_a_recorder_for_the_exporter() {
        // An otlp table and no other sink: the exporter stands, and a
        // recorder runs over no sink for its sake — the snapshots the
        // metrics pipeline rides are the recorder's — with the relay and
        // the metrics layer beside the exporter in the subscriber, the
        // metrics hooks made and the flush armed. That the layer and the
        // recorder read the one pair of hooks shows at the collector once
        // the pipeline exports; nothing here can see it.
        let dir = tempfile::tempdir().expect("a config dir");
        let instance = instance_under(dir.path());
        let config = config_with(
            "[telemetry]\ndetail = \"full\"\n[[telemetry.sinks]]\ntype = \"otlp\"\nendpoint = \"http://127.0.0.1:1\"\nlogs = \"on\"\n",
        );
        let _environment = CAPTURE_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let install = TracingInstall::detached(false, None);
        let handle = configure(
            &install,
            &config,
            &flags(&[]),
            &instance,
            crate::telemetry::terminal_line(),
            &fresh(),
        );
        assert!(handle.is_on(), "a recorder stands, over no sink");
        assert!(
            handle.metrics_observer().is_some() && handle.export_flush().is_some(),
            "with the hooks the layer was built over, and the flush armed"
        );
        assert_eq!(
            install.layer_count(),
            3 + usize::from(cfg!(feature = "telemetry-otel-logs")),
            "the exporter, the relay, the metrics layer and, the table having asked, the logs bridge beside them"
        );
        let report = handle.shutdown(std::time::Duration::from_secs(5));
        assert_eq!(
            report.written, report.queued,
            "written in the recorder's sense — it did its part, no sink standing: {report:?}"
        );
        let _ = handle
            .export_flush()
            .map(|flush| flush(std::time::Duration::from_secs(5)));
    }

    #[cfg(feature = "telemetry-otel")]
    #[test]
    fn an_unbuildable_exporter_leaves_the_run_with_the_sinks_it_has() {
        // An otlp table whose exporter cannot be built, and no other sink:
        // nothing stands to record for — no recorder over no sink, no relay,
        // no exporter in its slot — and the handle is the disabled one. With
        // a file sink beside the table, the run keeps that sink alone.
        let dir = tempfile::tempdir().expect("a config dir");
        let instance = instance_under(dir.path());
        let config = config_with(
            "[telemetry]\ndetail = \"full\"\n[[telemetry.sinks]]\ntype = \"otlp\"\nendpoint = \"http://[broken\"\n",
        );
        let _environment = CAPTURE_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let install = TracingInstall::detached(false, None);
        let handle = configure(
            &install,
            &config,
            &flags(&[]),
            &instance,
            crate::telemetry::terminal_line(),
            &fresh(),
        );
        assert!(
            !handle.is_on(),
            "no recorder over nothing: the disabled handle"
        );
        assert!(handle.export_flush().is_none(), "and no flush armed");
        assert_eq!(install.layer_count(), 0, "no exporter, no relay");

        let config = config_with(&format!(
            "[telemetry]\ndetail = \"full\"\n[[telemetry.sinks]]\ntype = \"otlp\"\nendpoint = \"http://[broken\"\n\
             \n[[telemetry.sinks]]\ntype = \"file\"\ndir = {}\n",
            toml::Value::String(dir.path().join("place").display().to_string())
        ));
        let handle = configure(
            &install,
            &config,
            &flags(&[]),
            &instance,
            crate::telemetry::terminal_line(),
            &fresh(),
        );
        assert!(
            handle.is_on(),
            "the file sink alone keeps the run recording"
        );
        assert!(handle.export_flush().is_none(), "and still no exporter");
        assert_eq!(
            install.layer_count(),
            2,
            "the relay and the metrics layer, no exporter"
        );
        let _report = handle.shutdown(std::time::Duration::from_secs(5));
    }

    #[test]
    #[cfg(not(feature = "telemetry-otel"))]
    fn without_the_feature_the_otlp_table_is_the_skipped_sink_warning() {
        // Without the feature the table is the skip it always was: said
        // with the build's reason, no sink and no exporter.
        let dir = tempfile::tempdir().expect("a config dir");
        let instance = instance_under(dir.path());
        let config = config_with(
            "[telemetry]\ndetail = \"full\"\n[[telemetry.sinks]]\ntype = \"otlp\"\nendpoint = \"http://127.0.0.1:1\"\n",
        );
        let options = options_from(&config, &flags(&[]), &instance);
        let mut said = Vec::new();
        let (sinks, exporter, _, _) = build_sinks(&options, dir.path(), &mut said);
        assert!(sinks.is_empty(), "no sink");
        assert!(exporter.is_none(), "no exporter");
        assert_eq!(said.len(), 1, "one line said: {said:?}");
        assert_eq!(said[0].0, "otlp");
        assert!(
            said[0].1.contains("not built in this build"),
            "{}",
            said[0].1
        );
    }

    #[cfg(all(feature = "telemetry-otel", not(feature = "telemetry-otel-grpc")))]
    #[test]
    fn a_grpc_table_without_its_feature_is_refused_at_install() {
        // `protocol = "grpc"` in a build without `telemetry-otel-grpc`: one
        // line naming the feature, no exporter. Runs in the default build
        // only, where that feature is off.
        let dir = tempfile::tempdir().expect("a config dir");
        let instance = instance_under(dir.path());
        let config = config_with(
            "[telemetry]\ndetail = \"full\"\n[[telemetry.sinks]]\ntype = \"otlp\"\nendpoint = \"http://127.0.0.1:1\"\nprotocol = \"grpc\"\n",
        );
        let options = options_from(&config, &flags(&[]), &instance);
        let mut said = Vec::new();
        let (sinks, exporter, _, _) = build_sinks(&options, dir.path(), &mut said);
        assert!(
            sinks.is_empty() && exporter.is_none(),
            "nothing built: {exporter:?}"
        );
        assert_eq!(said.len(), 1, "one line said: {said:?}");
        assert_eq!(said[0].0, "otlp");
        assert!(
            said[0].1.contains("telemetry-otel-grpc"),
            "names the feature: {}",
            said[0].1
        );
    }

    #[cfg(feature = "telemetry-otel")]
    #[test]
    fn a_second_otlp_table_is_refused_with_a_warning() {
        // Two otlp tables: the first is the exporter's, the second is
        // ignored with one line — the `OpenTelemetry` providers are one a
        // process.
        let dir = tempfile::tempdir().expect("a config dir");
        let instance = instance_under(dir.path());
        let config = config_with(
            "[telemetry]\ndetail = \"full\"\n[[telemetry.sinks]]\ntype = \"otlp\"\nendpoint = \"http://127.0.0.1:1\"\n\
             \n[[telemetry.sinks]]\ntype = \"otlp\"\nendpoint = \"http://127.0.0.1:2\"\n",
        );
        let options = options_from(&config, &flags(&[]), &instance);
        let mut said = Vec::new();
        let (sinks, exporter, _, _) = build_sinks(&options, dir.path(), &mut said);
        assert!(sinks.is_empty(), "no sink");
        assert_eq!(
            exporter.map(|otlp| otlp.endpoint),
            Some("http://127.0.0.1:1".to_owned()),
            "the first table's"
        );
        assert_eq!(said.len(), 1, "one line said: {said:?}");
        assert_eq!(said[0].0, "otlp");
        assert!(said[0].1.contains("second otlp sink"), "{}", said[0].1);
    }

    #[cfg(feature = "telemetry-otel")]
    #[test]
    fn an_otlp_header_resolves_onto_the_exporter_and_an_unset_one_skips_it() {
        // The one header resolution serves both export sinks: a variable
        // the environment does not hold skips the exporter, saying the
        // variable and never a value.
        let dir = tempfile::tempdir().expect("a config dir");
        let instance = instance_under(dir.path());
        let config = config_with(
            "[telemetry]\ndetail = \"full\"\n[[telemetry.sinks]]\ntype = \"otlp\"\nendpoint = \"http://127.0.0.1:1\"\n\
             [telemetry.sinks.headers_env]\nX-Test = \"DCH_TEST_OTLP_TOKEN\"\n",
        );
        let absent = |_: &str| Err(std::env::VarError::NotPresent);
        let options = options_from_with(&config, &flags(&[]), &instance, &absent);
        let mut said = Vec::new();
        let (sinks, exporter, _, _) = build_sinks(&options, dir.path(), &mut said);
        assert!(sinks.is_empty() && exporter.is_none(), "nothing built");
        assert_eq!(said.len(), 1, "one line said: {said:?}");
        assert_eq!(said[0].0, "otlp");
        assert!(
            said[0].1.contains("DCH_TEST_OTLP_TOKEN, which is not set"),
            "{}",
            said[0].1
        );

        // A header the environment holds rides the exporter now: the
        // bridge carries configured headers on every export request, so a
        // collector behind authentication gets the credential it expects.
        // The variable is read from the pin's own table, never written to
        // the process environment its siblings read.
        let held = |variable: &str| {
            (variable == "DCH_TEST_OTLP_TOKEN")
                .then(|| "t0k".to_owned())
                .ok_or(std::env::VarError::NotPresent)
        };
        let options = options_from_with(&config, &flags(&[]), &instance, &held);
        let mut said = Vec::new();
        let (sinks, exporter, _, _) = build_sinks(&options, dir.path(), &mut said);
        assert!(sinks.is_empty(), "the exporter is not a sink");
        assert!(
            exporter.is_some(),
            "the resolved header rides the exporter: {said:?}"
        );
        assert!(
            said.iter().all(|(_, line)| !line.contains("X-Test")),
            "no refusal names the header once it resolves: {said:?}"
        );
    }

    #[test]
    #[cfg(not(feature = "telemetry-http"))]
    fn without_the_feature_the_http_sink_is_the_skipped_sink_warning() {
        // Without the feature the same table is the skip it always was:
        // said with the build's reason, and no sink.
        let dir = tempfile::tempdir().expect("a config dir");
        let instance = instance_under(dir.path());
        let config = config_with(
            "[telemetry]\ndetail = \"full\"\n[[telemetry.sinks]]\ntype = \"http\"\nurl = \"http://127.0.0.1:1/\"\n",
        );
        let options = options_from(&config, &flags(&[]), &instance);
        let mut said = Vec::new();
        let (sinks, _, _, _) = build_sinks(&options, dir.path(), &mut said);
        assert!(sinks.is_empty(), "no sink");
        assert_eq!(said.len(), 1, "one line said: {said:?}");
        assert_eq!(said[0].0, "http");
        assert!(
            said[0].1.contains("not built in this build"),
            "{}",
            said[0].1
        );
    }

    fn no_env(_: &str) -> Result<String, std::env::VarError> {
        Err(std::env::VarError::NotPresent)
    }

    #[cfg(feature = "telemetry-langfuse")]
    #[cfg(feature = "telemetry-otel")]
    #[test]
    fn a_credentialed_cleartext_endpoint_refuses_the_otlp_exporter_by_name() {
        // The loader passed the table on its scheme alone; the exporter's
        // build reads the resolved header, finds a credential riding it, and
        // refuses the cleartext endpoint with the transport rule's words —
        // naming the setting, never the endpoint or the credential. The
        // same endpoint without a credential header builds as before, and
        // its exporter is shut down after, its worker with it.
        let _environment = CAPTURE_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let _switch = crate::telemetry::test_support::lock_prompt_switch();
        let full = ContentPolicy::with_default_capture(Detail::Full);
        let narrowed = |otlp: &OtlpSinkOptions| SinkOptions::Otlp(otlp.clone()).policy(&full);
        let mut options = OtlpSinkOptions {
            endpoint: "http://collector.example:4318?token=private-value".to_owned(),
            service_name: "dch".to_owned(),
            ..OtlpSinkOptions::default()
        };
        let exporter = export::build(
            &options,
            &narrowed(&options),
            Arc::new(MetricsObserver::new()),
            Arc::new(MetricsRegistry::default()),
            &no_env,
        )
        .expect("a credential-free cleartext endpoint builds on its scheme alone");
        let _ = exporter.shut_down();
        options.headers = vec![(
            "Authorization".to_string(),
            "Basic cHJpdmF0ZQ==".to_string(),
        )];
        let refusal = export::build(
            &options,
            &narrowed(&options),
            Arc::new(MetricsObserver::new()),
            Arc::new(MetricsRegistry::default()),
            &no_env,
        )
        .err()
        .expect("a credentialed cleartext endpoint is refused at the build");
        assert!(
            refusal.contains("the otlp sink's endpoint must be an https:// URL naming a host"),
            "in the transport rule's words: {refusal}"
        );
        assert!(
            !refusal.contains("collector.example")
                && !refusal.contains("private-value")
                && !refusal.contains("cHJpdmF0ZQ"),
            "naming neither the endpoint nor the credential: {refusal}"
        );
    }

    #[cfg(all(feature = "telemetry-otel", feature = "telemetry-otel-logs"))]
    #[test]
    fn a_refused_exporter_builds_no_logs_pipeline_beside_the_file_sink() {
        let _environment = CAPTURE_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let _switch = crate::telemetry::test_support::lock_prompt_switch();
        let dir = tempfile::tempdir().expect("a config dir");
        let instance = instance_under(dir.path());
        let lookup = |name: &str| match name {
            "DCH_TEST_OTLP_TOKEN" => Ok("Basic cHJpdmF0ZQ==".to_string()),
            _ => Err(std::env::VarError::NotPresent),
        };
        let config = config_with(concat!(
            "[telemetry]\ndetail = \"full\"\n",
            "[[telemetry.sinks]]\ntype = \"otlp\"\nendpoint = \"http://collector.example:4318\"\n",
            "logs = \"on\"\n",
            "headers_env = { Authorization = \"DCH_TEST_OTLP_TOKEN\" }\n",
            "[[telemetry.sinks]]\ntype = \"file\"\n",
        ));
        let (handle, install, text) = configured_with_warnings(&config, &instance, &lookup);
        assert!(handle.is_on(), "the file sink keeps the recorder on");
        assert!(
            text.contains("the otlp sink could not be built and is skipped"),
            "the exporter was refused: {text}"
        );
        assert!(
            !text.contains("otlp logs sink"),
            "and the logs pipeline was never attempted: {text}"
        );
        assert_eq!(
            install.layer_count(),
            2,
            "the relay and the metrics layer: no exporter, and no logs layer beside the file sink"
        );
        let _report = handle.shutdown(std::time::Duration::from_secs(5));
    }

    #[cfg(all(feature = "telemetry-otel", feature = "telemetry-otel-logs"))]
    #[tokio::test]
    async fn the_armed_flush_shuts_the_logs_provider_down_after_the_exporter() {
        use crate::telemetry::otel_logs::test_support::{Recording, say, slow};
        let _environment = CAPTURE_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let _switch = crate::telemetry::test_support::lock_prompt_switch();
        let dir = tempfile::tempdir().expect("a config dir");
        let instance = instance_under(dir.path());
        let config = config_with(
            "[telemetry]\ndetail = \"full\"\n[[telemetry.sinks]]\ntype = \"otlp\"\nendpoint = \"http://127.0.0.1:1\"\n",
        );
        let options = options_from(&config, &flags(&[]), &instance);
        let mut said = Vec::new();
        let (_sinks, otlp, _, _) = build_sinks(&options, dir.path(), &mut said);
        let otlp = otlp.expect("the otlp table is the exporter's");
        let policy = SinkOptions::Otlp(otlp.clone()).policy(&options.policy);
        let (agent, store) = metrics_hooks();
        let exporter = export::build(
            &otlp,
            &policy,
            Arc::clone(&agent),
            Arc::clone(&store),
            &no_env,
        )
        .expect("the exporter builds");
        let file =
            config_with("[telemetry]\ndetail = \"full\"\n[[telemetry.sinks]]\ntype = \"file\"\n");
        let (handle, _install, _) = configured_with_warnings(&file, &instance, &no_env);
        assert!(handle.is_on(), "a live handle over the file sink");

        let recording = Recording(Arc::new(std::sync::Mutex::new(Vec::new())));
        let built = slow(recording.clone(), false);
        let provider = built.provider.clone();
        let install = TracingInstall::detached(false, None);
        let mut layers = ExportLayers::new();
        let stood = arm_exporters(
            &install,
            &handle,
            &(Arc::clone(&agent), Arc::clone(&store)),
            Some(exporter),
            None,
            &mut layers,
            Some(built.provider),
        );
        assert!(stood, "the exporter stands");
        say(
            &provider,
            false,
            || tracing::info!(target: "dch::session", "opened"),
        );
        assert!(
            recording
                .0
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .is_empty(),
            "the batch waits for its interval"
        );
        let flush = handle.export_flush().expect("the flush is armed");
        let started = std::time::Instant::now();
        // The trace exporter's flush fails against the unreachable collector; the logs shutdown is not named.
        let answered = flush(std::time::Duration::from_secs(5));
        assert!(
            !format!("{answered:?}").contains("otlp logs provider"),
            "the logs provider shut down cleanly beside the trace exporter's refusal: {answered:?}"
        );
        assert!(
            started.elapsed() < std::time::Duration::from_secs(5),
            "within the bound: {:?}",
            started.elapsed()
        );
        let delivered = recording
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        assert_eq!(
            delivered.len(),
            1,
            "the tail went with the flush: {delivered:?}"
        );
        assert_eq!(delivered[0].body, "opened");
        assert_eq!(
            flush(std::time::Duration::from_secs(5)),
            answered,
            "a second flush answers the first's result and runs nothing"
        );
        assert_eq!(
            recording
                .0
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .len(),
            1,
            "still one record: nothing ran twice"
        );
        let _report = handle.shutdown(std::time::Duration::from_secs(5));

        let recording = Recording(Arc::new(std::sync::Mutex::new(Vec::new())));
        let built = slow(recording.clone(), false);
        let provider = built.provider.clone();
        say(
            &provider,
            false,
            || tracing::info!(target: "dch::session", "left unpublished"),
        );
        let stood = arm_exporters(
            &install,
            &TelemetryHandle::disabled(),
            &(agent, store),
            None,
            None,
            &mut layers,
            Some(built.provider),
        );
        assert!(!stood, "nothing armed over a disabled handle");
        let delivered = |recording: &Recording| {
            recording
                .0
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone()
        };
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while delivered(&recording).is_empty() && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        let delivered = delivered(&recording);
        assert_eq!(
            delivered.len(),
            1,
            "shut down where it was built: the tail went out: {delivered:?}"
        );
        assert_eq!(delivered[0].body, "left unpublished");
        assert!(
            provider
                .shutdown_with_timeout(std::time::Duration::from_secs(1))
                .is_err(),
            "once: the provider is already shut down"
        );
    }

    #[cfg(feature = "telemetry-otel-logs")]
    #[test]
    fn the_logs_scrub_under_the_pass_the_span_content_path_takes() {
        use crate::telemetry::otel_logs::test_support::{Recording, kept, say, slow};
        let _environment = CAPTURE_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let _switch = crate::telemetry::test_support::lock_prompt_switch();
        let dir = tempfile::tempdir().expect("a config dir");
        let instance = instance_under(dir.path());
        let config =
            config_with("[telemetry]\ndetail = \"full\"\n[[telemetry.sinks]]\ntype = \"file\"\n");
        let (handle, _install, _) = configured_with_warnings(&config, &instance, &no_env);
        assert!(handle.is_on(), "a live handle over the file sink");

        let recording = Recording(Arc::new(std::sync::Mutex::new(Vec::new())));
        let built = slow(recording.clone(), true);
        refresh_redaction(&handle, true);
        say(
            &built.provider,
            true,
            || tracing::info!(target: "dch::content", token = "sk-live-abcdef0123456789", "the turn sk-live-abcdef0123456789"),
        );
        let delivered = kept(&built.provider, &recording);
        assert_eq!(delivered.len(), 1, "admitted: {delivered:?}");
        assert_eq!(delivered[0].body, "the turn [REDACTED:api_key]");
        assert_eq!(
            delivered[0].attributes,
            vec![("token".to_owned(), "[REDACTED:api_key]".to_owned())]
        );

        let recording = Recording(Arc::new(std::sync::Mutex::new(Vec::new())));
        let built = slow(recording.clone(), true);
        refresh_redaction(&handle, false);
        say(
            &built.provider,
            true,
            || tracing::info!(target: "dch::content", "the turn sk-live-abcdef0123456789"),
        );
        let delivered = kept(&built.provider, &recording);
        assert_eq!(
            delivered[0].body, "the turn sk-live-abcdef0123456789",
            "a flip back: as recorded"
        );
        let _report = handle.shutdown(std::time::Duration::from_secs(5));
    }

    #[test]
    fn a_bypass_list_naming_the_loopback_host_lets_a_credentialed_exporter_build() {
        // Behind a proxy, a credentialed loopback endpoint builds only when
        // the bypass list names the host — then the connection is direct and
        // nothing stands between; a list naming another host, or none,
        // leaves the proxy between and the endpoint refused.
        let headers = [(
            "Authorization".to_string(),
            "Basic cHJpdmF0ZQ==".to_string(),
        )];
        let endpoint = "http://localhost:3100/api/public/otel";
        let behind = |no_proxy: Option<&'static str>| {
            move |name: &str| match name {
                "HTTP_PROXY" => Some(std::ffi::OsString::from("http://proxy.example:3128")),
                "NO_PROXY" => no_proxy.map(std::ffi::OsString::from),
                _ => None,
            }
        };
        let names = || headers.iter().map(|(name, _)| name.as_str());
        assert_eq!(
            export::credential_transport_refusal(
                endpoint,
                "the otlp sink's endpoint",
                names(),
                behind(Some("localhost"))
            ),
            None,
            "the list names the host: the connection is direct"
        );
        let refusal = export::credential_transport_refusal(
            endpoint,
            "the otlp sink's endpoint",
            names(),
            behind(Some("example.com")),
        )
        .expect("a proxy the connection would use stands between");
        assert!(
            refusal.contains("cleartext to a loopback host is refused while a proxy is configured"),
            "{refusal}"
        );
        assert_eq!(
            export::credential_transport_refusal(
                endpoint,
                "the otlp sink's endpoint",
                ["x-tenant"],
                behind(None),
            ),
            None,
            "a header set without a credential keeps the scheme check alone"
        );
    }

    #[test]
    fn a_credentialed_cleartext_url_skips_the_http_sink_with_the_transport_wording() {
        // The http sink's resolved headers carry a credential to a cleartext
        // URL: the sink is skipped with one notice in the transport rule's
        // words, naming neither the URL nor the credential, and no recorder
        // stands over it.
        let dir = tempfile::tempdir().expect("a config dir");
        let instance = instance_under(dir.path());
        let config = dch_config::DchConfig::from_toml_str(concat!(
            "[[telemetry.sinks]]\ntype = \"http\"\nurl = \"http://collector.example/x?token=private-value\"\n",
            "headers_env = { Authorization = \"DCH_TEST_HTTP_TOKEN\" }\n"
        ))
        .expect("the table loads on its scheme alone");
        let lookup = |name: &str| match name {
            "DCH_TEST_HTTP_TOKEN" => Ok("Basic cHJpdmF0ZQ==".to_string()),
            _ => Err(std::env::VarError::NotPresent),
        };
        let options = options_from_with(&config, &flags(&[]), &instance, &lookup);
        let mut said = Vec::new();
        let (sinks, exporter, langfuse, _) =
            build_sinks_with(&options, dir.path(), &mut said, &lookup, &mut Vec::new());
        assert!(
            sinks.is_empty() && exporter.is_none() && langfuse.is_none(),
            "nothing stands: {said:?}"
        );
        assert_eq!(said.len(), 1, "one notice: {said:?}");
        assert_eq!(said[0].0, "http");
        assert!(
            said[0]
                .1
                .contains("the http sink's url must be an https:// URL naming a host"),
            "in the transport rule's words: {}",
            said[0].1
        );
        assert!(
            !said[0].1.contains("collector.example")
                && !said[0].1.contains("private-value")
                && !said[0].1.contains("cHJpdmF0ZQ"),
            "naming neither the URL nor the credential: {}",
            said[0].1
        );
    }

    fn keys(
        public: Option<&str>,
        secret: Option<&str>,
    ) -> impl Fn(&str) -> Result<String, std::env::VarError> {
        move |variable| {
            match variable {
                "LANGFUSE_PUBLIC_KEY" => public,
                "LANGFUSE_SECRET_KEY" => secret,
                _ => None,
            }
            .map(str::to_owned)
            .ok_or(std::env::VarError::NotPresent)
        }
    }

    /// A configuration with one `langfuse` table at an unreachable host, so
    /// a built exporter never leaves the machine.
    fn a_langfuse_table() -> DchConfig {
        config_with(
            "[telemetry]\ndetail = \"full\"\n[[telemetry.sinks]]\ntype = \"langfuse\"\nhost = \"https://127.0.0.1:1\"\n",
        )
    }

    /// `configure` for `config` under a detached install, with the warnings
    /// it says captured: the handle, the install, and the captured text.
    fn configured_with_warnings(
        config: &DchConfig,
        instance: &Instance,
        lookup: EnvLookup<'_>,
    ) -> (TelemetryHandle, TracingInstall, String) {
        let _switch = crate::telemetry::test_support::lock_prompt_switch();
        ensure_benign_global();
        let buffer = Buffer::default();
        let capture = tracing_subscriber::fmt()
            .with_max_level(tracing::Level::WARN)
            .with_ansi(false)
            .with_writer(buffer.clone())
            .finish();
        let install = TracingInstall::detached(false, None);
        let handle = tracing::subscriber::with_default(capture, || {
            configure_with(
                &install,
                config,
                &flags(&[]),
                instance,
                crate::telemetry::terminal_line(),
                &fresh(),
                lookup,
            )
        });
        (handle, install, buffer.text())
    }

    #[cfg(feature = "telemetry-otel")]
    #[test]
    fn a_credential_the_environment_states_for_the_traces_refuses_a_cleartext_endpoint() {
        let full = ContentPolicy::with_default_capture(Detail::Full);
        let options = OtlpSinkOptions {
            endpoint: "http://collector.example:4318".to_owned(),
            service_name: "dch".to_owned(),
            ..OtlpSinkOptions::default()
        };
        let narrowed = SinkOptions::Otlp(options.clone()).policy(&full);
        let build = |lookup: super::EnvLookup<'_>| {
            export::build(
                &options,
                &narrowed,
                Arc::new(MetricsObserver::new()),
                Arc::new(MetricsRegistry::default()),
                lookup,
            )
        };
        let stating = |name: &'static str, value: &'static str| {
            move |variable: &str| {
                if variable == name {
                    Ok(value.to_string())
                } else {
                    Err(std::env::VarError::NotPresent)
                }
            }
        };
        let transport = "the otlp sink's endpoint must be an https:// URL naming a host";
        let refusal = build(&stating(
            "OTEL_EXPORTER_OTLP_TRACES_HEADERS",
            "Authorization=Bearer the-pin-s-token,x-tenant=acme",
        ))
        .err()
        .expect("the traces' own variable is refused");
        assert!(
            refusal.contains(transport) && !refusal.contains("the-pin-s-token"),
            "in the transport rule's words, naming neither the endpoint nor the credential: {refusal}"
        );
        let refusal = build(&stating(
            "OTEL_EXPORTER_OTLP_HEADERS",
            "authorization=Bearer the-pin-s-token",
        ))
        .err()
        .expect("the common variable is refused too");
        assert!(refusal.contains(transport), "{refusal}");
        let _ = build(&stating(
            "OTEL_EXPORTER_OTLP_LOGS_HEADERS",
            "Authorization=Bearer the-pin-s-token",
        ))
        .expect("the logs' variable is not the trace exporter's")
        .shut_down();
        let both = |variable: &str| match variable {
            "OTEL_EXPORTER_OTLP_TRACES_HEADERS" => Ok("x-tenant=acme".to_string()),
            "OTEL_EXPORTER_OTLP_HEADERS" => Ok("Authorization=Bearer the-pin-s-token".to_string()),
            _ => Err(std::env::VarError::NotPresent),
        };
        let _ = build(&both)
            .expect("the signal's own variable stands alone: the common one is read only when it is unset")
            .shut_down();
        let _ = build(&stating(
            "OTEL_EXPORTER_OTLP_TRACES_HEADERS",
            "Authorization=, x-tenant=acme",
        ))
        .expect("an entry with an empty value is dropped, as the exporter drops it")
        .shut_down();
        assert_eq!(
            export::environment_header_names(
                "OTEL_EXPORTER_OTLP_TRACES_HEADERS",
                &stating("OTEL_EXPORTER_OTLP_TRACES_HEADERS", " a = b , ,c=d,e="),
            ),
            ["a", "c"],
            "the names as the SDK reads them: pairs split on commas, both sides trimmed, empties dropped"
        );
    }

    #[cfg(all(feature = "telemetry-otel", feature = "telemetry-otel-logs"))]
    #[test]
    fn a_credential_the_environment_states_for_the_logs_refuses_the_logs_pipeline_alone() {
        let _environment = CAPTURE_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let _switch = crate::telemetry::test_support::lock_prompt_switch();
        let dir = tempfile::tempdir().expect("a config dir");
        let instance = instance_under(dir.path());
        let config = config_with(
            "[telemetry]\ndetail = \"full\"\n[[telemetry.sinks]]\ntype = \"otlp\"\nendpoint = \"http://collector.example:4318\"\nlogs = \"on\"\n",
        );
        let lookup = |variable: &str| {
            if variable == "OTEL_EXPORTER_OTLP_LOGS_HEADERS" {
                Ok("Authorization=Bearer the-pin-s-token".to_string())
            } else {
                Err(std::env::VarError::NotPresent)
            }
        };
        let (handle, install, text) = configured_with_warnings(&config, &instance, &lookup);
        assert!(handle.is_on(), "a recorder stands for the exporter");
        assert!(
            !text.contains("the otlp sink could not be built"),
            "the trace exporter stands: the logs' variable is not its: {text}"
        );
        assert!(
            text.contains("the otlp logs sink could not be built and is skipped")
                && text.contains(
                    "the otlp logs sink's endpoint must be an https:// URL naming a host"
                )
                && !text.contains("the-pin-s-token"),
            "and the logs pipeline is refused by the transport rule, naming neither the endpoint nor the credential: {text}"
        );
        assert_eq!(
            install.layer_count(),
            3,
            "the exporter, the relay and the metrics layer: no logs layer over the cleartext endpoint"
        );
        let _report = handle.shutdown(std::time::Duration::from_secs(5));
        let _ = handle
            .export_flush()
            .map(|flush| flush(std::time::Duration::from_secs(5)));
    }

    #[cfg(all(feature = "telemetry-otel", feature = "telemetry-otel-logs"))]
    #[test]
    fn a_plain_otlp_table_carries_no_logs_signal_in_the_logs_enabled_build() {
        let _environment = CAPTURE_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let _switch = crate::telemetry::test_support::lock_prompt_switch();
        let dir = tempfile::tempdir().expect("a config dir");
        let instance = instance_under(dir.path());
        let config = config_with(
            "[telemetry]\ndetail = \"full\"\n[[telemetry.sinks]]\ntype = \"otlp\"\nendpoint = \"http://127.0.0.1:1\"\n",
        );
        let (handle, install, text) = configured_with_warnings(&config, &instance, &no_env);
        assert!(handle.is_on(), "the exporter stands");
        assert_eq!(
            install.layer_count(),
            3,
            "the exporter, the relay and the metrics layer: the logs signal is the table's to ask for"
        );
        assert!(
            !text.contains("logs"),
            "and nothing of logs is said: {text}"
        );
        let _report = handle.shutdown(std::time::Duration::from_secs(5));
        let _ = handle
            .export_flush()
            .map(|flush| flush(std::time::Duration::from_secs(5)));
    }

    #[cfg(all(feature = "telemetry-otel", not(feature = "telemetry-otel-logs")))]
    #[test]
    fn a_table_asking_for_logs_is_told_the_signal_is_not_built_in_this_build() {
        let _environment = CAPTURE_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let _switch = crate::telemetry::test_support::lock_prompt_switch();
        let dir = tempfile::tempdir().expect("a config dir");
        let instance = instance_under(dir.path());
        let config = config_with(
            "[telemetry]\ndetail = \"full\"\n[[telemetry.sinks]]\ntype = \"otlp\"\nendpoint = \"http://127.0.0.1:1\"\nlogs = \"on\"\n",
        );
        let (handle, _install, text) = configured_with_warnings(&config, &instance, &no_env);
        assert!(handle.is_on(), "the exporter stands");
        assert!(
            text.contains("the otlp logs signal is skipped: not built in this build"),
            "the table asked for a signal this build has not: {text}"
        );
        let _report = handle.shutdown(std::time::Duration::from_secs(5));
    }

    /// Events a recording layer saw, as target and level.
    #[cfg(feature = "telemetry-langfuse")]
    type Seen = Vec<(&'static str, tracing::Level)>;

    /// A layer that records every event it is shown.
    #[cfg(feature = "telemetry-langfuse")]
    struct Show(Arc<std::sync::Mutex<Seen>>);

    #[cfg(feature = "telemetry-langfuse")]
    impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for Show {
        fn on_event(
            &self,
            event: &tracing::Event<'_>,
            _ctx: tracing_subscriber::layer::Context<'_, S>,
        ) {
            self.0
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push((event.metadata().target(), *event.metadata().level()));
        }
    }

    #[cfg(feature = "telemetry-langfuse")]
    #[test]
    fn an_unset_key_skips_the_langfuse_sink_and_names_the_variable() {
        // One key set to a marker and the other unset: the sink is skipped
        // with one notice naming the unset variable and never the marker's
        // value, and no recorder stands over a sink that is off. The
        // reverse with only the secret set.
        let marker = "pk-lf-marker-7f3a";
        let dir = tempfile::tempdir().expect("a config dir");
        let instance = instance_under(dir.path());
        let config = a_langfuse_table();
        let options = options_from(&config, &flags(&[]), &instance);
        let _capture = CAPTURE_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for (public, secret, unset) in [
            (Some(marker), None, "LANGFUSE_SECRET_KEY"),
            (None, Some(marker), "LANGFUSE_PUBLIC_KEY"),
        ] {
            let lookup = keys(public, secret);
            let mut said = Vec::new();
            let (sinks, exporter, langfuse, _) =
                build_sinks_with(&options, dir.path(), &mut said, &lookup, &mut Vec::new());
            assert!(
                sinks.is_empty() && exporter.is_none() && langfuse.is_none(),
                "nothing stands: {said:?}"
            );
            assert_eq!(said.len(), 1, "one notice: {said:?}");
            assert_eq!(said[0].0, "langfuse");
            assert!(
                said[0].1.contains(unset) && !said[0].1.contains(marker),
                "naming the variable left unset, never a value: {}",
                said[0].1
            );
            let (handle, install, text) = configured_with_warnings(&config, &instance, &lookup);
            assert!(!handle.is_on(), "no recorder over a sink that is off");
            assert_eq!(install.layer_count(), 0, "and no layer without the sink");
            let warnings: Vec<&str> = text
                .lines()
                .filter(|line| line.contains("kind=\"telemetry.sink\""))
                .collect();
            assert_eq!(warnings.len(), 1, "said once: {text}");
            assert!(
                warnings[0].contains(unset) && !warnings[0].contains(marker),
                "the warning names the variable, never a value: {text}"
            );
        }
    }

    #[cfg(feature = "telemetry-langfuse")]
    #[test]
    fn the_langfuse_filter_admits_the_span_tree_and_content_only_from_otlp() {
        // The native route's admission: the engine's span tree at DEBUG and
        // INFO, never at TRACE; dch's own events at INFO, so a content event
        // at DEBUG is not admitted whatever an otlp sink's capture list says
        // — the filter is built from the targets alone — and at WARN it is,
        // by the `dch` prefix, where the layer records no event and no dch
        // span; another crate's events not at all.
        use tracing_subscriber::layer::SubscriberExt as _;
        let _capture = CAPTURE_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        ensure_benign_global();
        let seen: Arc<std::sync::Mutex<Seen>> = Arc::default();
        let capture = tracing_subscriber::registry()
            .with(Show(Arc::clone(&seen)))
            .with(langfuse_admission());
        tracing::subscriber::with_default(capture, || {
            tracing::debug!(target: "loopctl::engine", "a span tree node");
            tracing::info!(target: "loopctl::engine", "a span tree node");
            tracing::trace!(target: "loopctl::engine", "a span tree node");
            tracing::debug!(target: "dch::content", "the prompt");
            tracing::info!(target: "dch::session", "a lifecycle event");
            tracing::warn!(target: "dch::content", "a content event at WARN");
            tracing::info!(target: "other::crate", "someone else's event");
        });
        let seen = seen
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        assert_eq!(
            seen,
            vec![
                ("loopctl::engine", tracing::Level::DEBUG),
                ("loopctl::engine", tracing::Level::INFO),
                ("dch::session", tracing::Level::INFO),
                ("dch::content", tracing::Level::WARN),
            ],
            "the admission as the targets say"
        );
    }

    #[cfg(feature = "telemetry-langfuse")]
    #[test]
    fn a_langfuse_exporter_that_cannot_be_built_leaves_the_run_disabled() {
        // Both keys set and no runtime current — a plain test thread, as a
        // host without tokio would be: the install refuses, the sink is
        // skipped with one notice in upstream's words, and no recorder
        // stands over a sink that is not there: the disabled handle, no
        // layer, nothing armed.
        let dir = tempfile::tempdir().expect("a config dir");
        let instance = instance_under(dir.path());
        let config = a_langfuse_table();
        let _capture = CAPTURE_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let lookup = keys(Some("pk-lf-noruntime"), Some("sk-lf-noruntime"));
        let (handle, install, text) = configured_with_warnings(&config, &instance, &lookup);
        assert!(!handle.is_on(), "no recorder over a sink that is not there");
        assert_eq!(install.layer_count(), 0, "and no layer");
        assert!(
            handle.export_flush().is_none() && handle.take_export_guard().is_none(),
            "nothing armed: no flush, no guard"
        );
        let warnings: Vec<&str> = text
            .lines()
            .filter(|line| line.contains("kind=\"telemetry.sink\""))
            .collect();
        assert_eq!(warnings.len(), 1, "said once: {text}");
        assert!(
            warnings[0].contains("sink=\"langfuse\"")
                && warnings[0].contains("could not be built and is skipped")
                && warnings[0].contains("no tokio runtime"),
            "the install's refusal, in upstream's words: {text}"
        );
    }

    #[cfg(feature = "telemetry-langfuse")]
    #[tokio::test]
    async fn a_second_langfuse_sink_is_refused_with_a_warning() {
        // Two langfuse tables with both keys set: the first is built — one
        // flusher a process — and the second is ignored with one notice
        // saying so; the subscriber holds the one layer beside the relay and
        // the metrics layer, over a recorder the exporter alone stands for.
        let dir = tempfile::tempdir().expect("a config dir");
        let instance = instance_under(dir.path());
        let config = config_with(
            "[telemetry]\ndetail = \"full\"\n[[telemetry.sinks]]\ntype = \"langfuse\"\nhost = \"https://127.0.0.1:1\"\n\
             \n[[telemetry.sinks]]\ntype = \"langfuse\"\nhost = \"https://127.0.0.1:2\"\n",
        );
        let options = options_from(&config, &flags(&[]), &instance);
        let (handle, install) = {
            let _capture = CAPTURE_LOCK
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let lookup = keys(Some("pk-lf-second"), Some("sk-lf-second"));
            let mut said = Vec::new();
            let (sinks, exporter, langfuse, _) =
                build_sinks_with(&options, dir.path(), &mut said, &lookup, &mut Vec::new());
            assert!(
                sinks.is_empty() && exporter.is_none() && langfuse.is_some(),
                "the first table is the exporter's: {said:?}"
            );
            assert_eq!(said.len(), 1, "one notice: {said:?}");
            assert_eq!(
                said[0],
                (
                    "langfuse",
                    "a second langfuse sink is ignored: one flusher a process".to_string()
                ),
                "the second table, said"
            );
            let (handle, install, text) = configured_with_warnings(&config, &instance, &lookup);
            assert!(
                text.contains("a second langfuse sink is ignored"),
                "said once at startup: {text}"
            );
            (handle, install)
        };
        assert!(handle.is_on(), "a recorder stands for the exporter");
        assert_eq!(
            install.layer_count(),
            4,
            "the langfuse layer, its loss counter, the relay and the metrics layer"
        );
        export::flush_exporters(&handle, std::time::Duration::from_secs(2)).await;
        let _report = handle.shutdown(std::time::Duration::from_secs(5));
    }

    #[cfg(feature = "telemetry-langfuse")]
    #[test]
    fn the_langfuse_route_follows_the_table_s_traces_knob() {
        // `traces = "otel"` resolves to the exporter's `OpenTelemetry`
        // route and a table without the knob to its ingest route. The knob
        // is read once, where the table becomes options, and moves nothing
        // else about the sink.
        let dir = tempfile::tempdir().expect("a config dir");
        let instance = instance_under(dir.path());
        let route_of = |config: &DchConfig| {
            let options = options_from(config, &flags(&[]), &instance);
            match options.sinks.first() {
                Some(SinkOptions::Langfuse(options)) => {
                    (options.host.clone(), langfuse_trace_route(options.traces))
                }
                other => panic!("the langfuse sink stands first: {other:?}"),
            }
        };
        let (host, route) = route_of(&a_langfuse_table());
        assert_eq!(host.as_deref(), Some("https://127.0.0.1:1"));
        assert_eq!(
            route,
            TraceRoute::Ingest,
            "a table without `traces` takes the ingest route"
        );
        let carrying = config_with(
            "[telemetry]\ndetail = \"full\"\n[[telemetry.sinks]]\ntype = \"langfuse\"\n\
             host = \"https://127.0.0.1:1\"\ntraces = \"otel\"\n",
        );
        let (host, route) = route_of(&carrying);
        assert_eq!(
            host.as_deref(),
            Some("https://127.0.0.1:1"),
            "the knob moves nothing else"
        );
        assert_eq!(
            route,
            TraceRoute::OpenTelemetry,
            "traces = \"otel\" is the OpenTelemetry route"
        );
    }

    #[cfg(feature = "telemetry-langfuse")]
    #[test]
    fn a_langfuse_host_is_judged_wherever_it_comes_from() {
        fn with_host(host: &'static str) -> impl Fn(&str) -> Result<String, std::env::VarError> {
            let lookup = keys(Some("pk-lf-host-marker"), Some("sk-lf-host-marker"));
            move |variable| match variable {
                "LANGFUSE_HOST" => Ok(host.to_string()),
                other => lookup(other),
            }
        }
        for host in ["https://127.0.0.1:3000", "https://cloud.langfuse.com"] {
            let built = langfuse_config_of(None, &with_host(host)).expect("both keys set");
            assert_eq!(built.host, host, "{host} carries the keys safely");
        }
        for (host, needle) in [
            ("http://langfuse.example.com", "langfuse.example"),
            ("https://:3000", ":3000"),
            ("http://[::1", "::1"),
        ] {
            let refusal = langfuse_config_of(None, &with_host(host))
                .expect_err("cleartext, hostless or malformed is refused");
            assert!(
                refusal.contains("the langfuse sink's host must be an https:// URL naming a host")
                    && !refusal.contains(needle),
                "the rule named, the host never echoed: {refusal}"
            );
        }
        let loopback = "http://127.0.0.1:3000";
        assert_eq!(
            langfuse_config_of(Some(loopback), &with_host("https://cloud.langfuse.com")).is_ok(),
            dch_config::require_secure_url(loopback, "the langfuse sink's host").is_ok(),
            "a cleartext loopback host follows the proxy answer, the table's and the environment's \
             alike"
        );
        let lookup = keys(Some("pk-lf-host-marker"), Some("sk-lf-host-marker"));
        assert!(
            langfuse_config_of(Some("http://127.0.0.1:1"), &lookup).is_err()
                || dch_config::require_secure_url("http://127.0.0.1:1", "the langfuse sink's host")
                    .is_ok(),
            "and a refused table host is refused for the rule's reason alone"
        );
    }

    #[cfg(feature = "telemetry-langfuse")]
    #[test]
    fn a_langfuse_table_s_cleartext_remote_host_skips_the_sink_and_names_the_transport() {
        let dir = tempfile::tempdir().expect("a config dir");
        let instance = instance_under(dir.path());
        let config = config_with(
            "[telemetry]\ndetail = \"full\"\n[[telemetry.sinks]]\ntype = \"langfuse\"\nhost = \"http://langfuse.example.com\"\n",
        );
        let _capture = CAPTURE_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let lookup = keys(Some("pk-lf-transport"), Some("sk-lf-transport"));
        let (handle, install, text) = configured_with_warnings(&config, &instance, &lookup);
        assert!(
            !handle.is_on(),
            "no recorder over a sink the transport rule refused"
        );
        assert_eq!(install.layer_count(), 0, "and no layer");
        let warnings: Vec<&str> = text
            .lines()
            .filter(|line| line.contains("kind=\"telemetry.sink\""))
            .collect();
        assert_eq!(warnings.len(), 1, "said once: {text}");
        assert!(
            warnings[0].contains("sink=\"langfuse\"")
                && warnings[0].contains("is skipped")
                && warnings[0].contains("must be an https:// URL naming a host")
                && !warnings[0].contains("langfuse.example"),
            "the transport refusal, the host never echoed: {text}"
        );
    }

    #[cfg(feature = "telemetry-langfuse")]
    #[test]
    fn an_omitted_langfuse_host_takes_the_environment_s_then_the_exporter_s_default() {
        // The order Langfuse's own SDK reads them in: the table's host when
        // it names one, else LANGFUSE_HOST, else the exporter's default.
        // Before, the read was dead — the table's defaulted host always won —
        // and the reference promised the opposite.
        let lookup = keys(Some("pk-lf-host-marker"), Some("sk-lf-host-marker"));
        let with_host = |variable: &str| match variable {
            "LANGFUSE_HOST" => Ok("https://127.0.0.1:9".to_string()),
            other => lookup(other),
        };
        let from_environment = langfuse_config_of(None, &with_host).expect("both keys set");
        assert_eq!(
            from_environment.host, "https://127.0.0.1:9",
            "an omitted host takes LANGFUSE_HOST"
        );
        let blank = |variable: &str| match variable {
            "LANGFUSE_HOST" => Ok(String::new()),
            other => lookup(other),
        };
        let neither = langfuse_config_of(None, &lookup).expect("both keys set");
        assert_eq!(
            neither.host,
            LangfuseConfig::default().host,
            "with neither, the exporter's own default"
        );
        let empty = langfuse_config_of(None, &blank).expect("both keys set");
        assert_eq!(
            empty.host,
            LangfuseConfig::default().host,
            "an empty LANGFUSE_HOST is no host"
        );
    }

    #[cfg(feature = "telemetry-langfuse")]
    #[test]
    fn the_keys_never_print() {
        // The options carry the host alone, and the exporter's own
        // configuration prints neither key: a `Debug` of either holds the
        // markers nowhere. The host is the table's when it names one,
        // whatever the lookup says for `LANGFUSE_HOST`.
        let public = "pk-lf-print-marker-5d1e";
        let secret = "sk-lf-print-marker-8b0c";
        let dir = tempfile::tempdir().expect("a config dir");
        let instance = instance_under(dir.path());
        let config = a_langfuse_table();
        let options = options_from(&config, &flags(&[]), &instance);
        let printed = format!("{options:?}");
        assert!(
            printed.contains("https://127.0.0.1:1"),
            "the host prints: {printed}"
        );
        let lookup = keys(Some(public), Some(secret));
        let with_host = move |variable: &str| match variable {
            "LANGFUSE_HOST" => Ok("https://127.0.0.1:9".to_string()),
            other => lookup(other),
        };
        let config =
            langfuse_config_of(Some("https://127.0.0.1:1"), &with_host).expect("both keys set");
        assert_eq!(
            config.host, "https://127.0.0.1:1",
            "the table's host, as given, over `LANGFUSE_HOST`"
        );
        let printed = format!("{config:?}");
        assert!(
            !printed.contains(public) && !printed.contains(secret),
            "neither key prints: {printed}"
        );
        let printed = format!("{:?}", loopctl_langfuse::LangfuseConfig::from_env());
        assert!(
            !printed.contains(public) && !printed.contains(secret),
            "nor from the environment: {printed}"
        );
    }

    #[cfg(feature = "telemetry-langfuse")]
    #[tokio::test]
    async fn with_the_feature_the_langfuse_sink_is_built_from_the_config() {
        // Both keys set: the table builds the exporter over the recorder's
        // hooks, nothing said; its layer rides the layer list beside the
        // relay and the metrics layer, over a recorder the exporter alone
        // stands for; the guard rides the handle's slot, and the exit's
        // flush answers the close's figures — idle, nothing lost — and
        // takes the guard out for its drop off the runtime.
        let dir = tempfile::tempdir().expect("a config dir");
        let instance = instance_under(dir.path());
        let config = a_langfuse_table();
        let options = options_from(&config, &flags(&[]), &instance);
        let (handle, install) = {
            let _capture = CAPTURE_LOCK
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let lookup = keys(Some("pk-lf-built"), Some("sk-lf-built"));
            let mut said = Vec::new();
            let (sinks, exporter, langfuse, _) =
                build_sinks_with(&options, dir.path(), &mut said, &lookup, &mut Vec::new());
            assert!(
                sinks.is_empty() && exporter.is_none() && langfuse.is_some() && said.is_empty(),
                "built, nothing said: {said:?}"
            );
            let (handle, install, text) = configured_with_warnings(&config, &instance, &lookup);
            assert!(
                !text.contains("telemetry.sink"),
                "no sink is skipped, none is said: {text}"
            );
            (handle, install)
        };
        assert!(handle.is_on(), "a recorder stands for the exporter");
        assert_eq!(
            install.layer_count(),
            4,
            "the langfuse layer, its loss counter, the relay and the metrics layer"
        );
        assert!(
            handle.langfuse_losses() == 0 && handle.export_figures().is_none(),
            "nothing lost, and no figures before the flush"
        );
        export::flush_exporters(&handle, std::time::Duration::from_secs(2)).await;
        assert_eq!(
            handle.export_figures(),
            Some(serde_json::json!({
                "langfuse": { "evicted": 0, "batches_lost": 0 }
            })),
            "the figures the close will carry"
        );
        assert!(
            handle.take_export_guard().is_none(),
            "the guard left the slot for its drop off the runtime"
        );
        let _report = handle.shutdown(std::time::Duration::from_secs(5));
    }

    #[cfg(not(feature = "telemetry-langfuse"))]
    #[test]
    fn without_the_feature_the_langfuse_sink_is_the_skipped_sink_warning() {
        // One langfuse table in a build without the feature: the table is
        // skipped with one notice saying so, and nothing stands.
        let dir = tempfile::tempdir().expect("a config dir");
        let instance = instance_under(dir.path());
        let config = a_langfuse_table();
        let options = options_from(&config, &flags(&[]), &instance);
        let mut said = Vec::new();
        let (sinks, exporter, langfuse, _) = build_sinks(&options, dir.path(), &mut said);
        assert!(
            sinks.is_empty() && exporter.is_none() && langfuse.is_none(),
            "nothing is built"
        );
        assert_eq!(
            said,
            vec![(
                "langfuse",
                "this sink is not built in this build and is skipped".to_string()
            )],
            "one notice, saying the build lacks it"
        );
    }
}
