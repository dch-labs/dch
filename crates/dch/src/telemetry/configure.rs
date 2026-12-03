//! The conversion of `[telemetry]` into the recorder's options, and the
//! one call that starts the recorder and loads the layers once the
//! configuration is known.
//!
//! The conversion is pure — a configuration, the flags and what the
//! process knows about itself go in, the options come out — so every
//! rule it applies is pinned without a recorder. The call itself builds
//! the sinks the options name, spawns the recorder, and replaces the
//! subscriber's slot with the log layer as `json_logs` asks for it, the
//! relay over the recorder's handle and loopctl's metrics layer under its
//! own filter. The call ends by opening the session's envelope —
//! `session.open`, `session.config` and, on a resume, `session.resume` —
//! once the recorder stands.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use chrono::{DateTime, Utc};
use dch_config::{CaptureConfig, DchConfig, DetailConfig, SinkConfig};
#[cfg(feature = "telemetry-http")]
use dch_telemetry::HttpSink;
use dch_telemetry::config::{
    FileSinkOptions, HttpSinkOptions, LangfuseSinkOptions, OtlpSinkOptions,
};
use dch_telemetry::{
    Capture, Detail, FileSink, Hooks, Recorder, Redaction, RelayLayer, Sink, SinkOptions,
    SinkReporter, TelemetryHandle, TelemetryOptions,
};
use loopctl::metrics::{MetricsLayer, MetricsObserver, MetricsRegistry};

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
    options.sinks = sinks_from(config, detail, instance);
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
    }
}

/// The sinks the configuration lists, or the default file sink.
///
/// None listed with a detail above `off` means one file sink with every
/// option at its default — the rule the configuration's docs point at.
/// The export sinks are carried by name; which of them this build can
/// open is decided when the sinks are built, not here.
fn sinks_from(config: &DchConfig, detail: Detail, instance: &Instance) -> Vec<SinkOptions> {
    let sinks: Vec<SinkOptions> = config
        .telemetry
        .sinks
        .iter()
        .map(|sink| sink_of(sink, instance))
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
/// header's variable now; the two other export sinks convert to their
/// default options, since the binary skips them as unsupported when the
/// sinks are built.
fn sink_of(sink: &SinkConfig, instance: &Instance) -> SinkOptions {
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
        )),
        SinkConfig::Otlp { .. } => SinkOptions::Otlp(OtlpSinkOptions::default()),
        SinkConfig::Langfuse { .. } => SinkOptions::Langfuse(LangfuseSinkOptions::default()),
    }
}

/// The http sink's options from its table, each header read from the
/// environment here and now.
///
/// The value is resolved once, at this mapping, so neither the sink nor
/// any later code reads the environment for it. A variable the environment
/// does not hold — or holds empty, or in text that is not Unicode — is
/// kept beside the resolved headers, by the header's name and the
/// variable's with the reason, for [`build_sinks`] to say and to skip the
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
) -> HttpSinkOptions {
    let mut options = HttpSinkOptions {
        url: url.to_owned(),
        batch_records,
        batch_secs,
        timeout_secs,
        ..HttpSinkOptions::default()
    };
    options.capture = capture.iter().copied().map(capture_of).collect();
    for (name, variable) in headers_env {
        let unset = match std::env::var(variable) {
            Ok(value) if value.is_empty() => Some("is set but empty"),
            Ok(value) => {
                options.headers.push((name.clone(), value));
                None
            }
            Err(std::env::VarError::NotPresent) => Some("is not set"),
            Err(std::env::VarError::NotUnicode(_)) => Some("holds text that is not Unicode"),
        };
        if let Some(why) = unset {
            options
                .unset_headers
                .push((name.clone(), format!("{variable}, which {why}")));
        }
    }
    options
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
/// for nothing and give the skips' own warning no file to land in. A sink
/// this build cannot open is skipped with one warning naming it — said
/// once the layers stand, so a standing relay takes it into the run's own
/// file — and reported to the operator too, since a sink that could not
/// open is telemetry silently off for the run. The recorder's own word to
/// the operator mid-session — a sink that cannot file its records under the
/// session — goes through `reporter`, the ear the mode chooses: the
/// terminal's line in headless, the display's notice in the TUI, whose
/// terminal is the drawing. A live recorder is spawned with loopctl's
/// metrics hooked in — one observer and one registry for the process, so
/// every snapshot carries their rollup — and the slot then holds the relay
/// and, after it, loopctl's metrics layer, the one
/// listener of `loopctl::metrics`. Once the recorder stands, the session's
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
    let options = options_from(config, args, instance);
    let mut said: Vec<(&'static str, String)> = Vec::new();
    let sinks = if options.policy.detail == Detail::Off {
        Vec::new()
    } else {
        build_sinks(&options, &instance.config_dir, &mut said)
    };
    let mut registry: Option<Arc<MetricsRegistry>> = None;
    let (handle, _join) = if sinks.is_empty() {
        (TelemetryHandle::disabled(), None)
    } else {
        let store = Arc::new(MetricsRegistry::default());
        let hooks = Hooks {
            agent: Some(Arc::new(MetricsObserver::new())),
            registry: Some(Arc::clone(&store)),
        };
        registry = Some(store);
        Recorder::spawn_with_hooks(options, sinks, Some(reporter), hooks)
    };
    install.rebuild_log_layer(config.telemetry.json_logs, &config.telemetry.level);
    if handle.is_on() {
        install.set_layers(layers_over(&handle, registry));
    }
    let resumed = match control {
        ResumeControl::Resumed(outcome) => Some(outcome.session_id),
        ResumeControl::Fresh { .. } => None,
    };
    session::open(&handle, instance.mode, args, resumed);
    session::config(&handle, config, args.config.config_path.as_deref());
    if let ResumeControl::Resumed(outcome) = control {
        session::resume(&handle, outcome);
    }
    for (sink, reason) in said {
        skipped(sink, &reason);
    }
    handle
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
/// left out said into `said`.
///
/// A file sink that cannot open its file is skipped — a telemetry tree
/// that cannot be made must not fail the run. The http sink is skipped
/// when one of its headers names a variable the environment does not hold,
/// saying the variable and never the header; built under the
/// `telemetry-http` feature otherwise, and skipped as unsupported without
/// it. The two other export sinks are skipped as unsupported in every
/// build; each leaves its name and its reason with the caller, to be said
/// once the layers stand.
fn build_sinks(
    options: &TelemetryOptions,
    config_dir: &Path,
    said: &mut Vec<(&'static str, String)>,
) -> Vec<Box<dyn Sink>> {
    let mut sinks: Vec<Box<dyn Sink>> = Vec::new();
    for option in &options.sinks {
        match option {
            SinkOptions::File(file) => match FileSink::new(file, config_dir) {
                Ok(sink) => sinks.push(Box::new(sink)),
                Err(err) => said.push((
                    "file",
                    format!("the file sink could not be opened and is skipped: {err}"),
                )),
            },
            SinkOptions::Http(http) => {
                if http.unset_headers.is_empty() {
                    #[cfg(feature = "telemetry-http")]
                    {
                        let policy = SinkOptions::Http(http.clone()).policy(&options.policy);
                        match HttpSink::spawn(http, policy) {
                            Ok(sink) => sinks.push(Box::new(sink)),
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
            SinkOptions::Otlp(_) => said.push((
                "otlp",
                "this sink is not built in this build and is skipped".to_string(),
            )),
            SinkOptions::Langfuse(_) => said.push((
                "langfuse",
                "this sink is not built in this build and is skipped".to_string(),
            )),
        }
    }
    sinks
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

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser as _;
    use dch_telemetry::{ContentPolicy, Kind};

    use crate::telemetry::test_support::{Buffer, CAPTURE_LOCK, ensure_benign_global};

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
    fn the_recorder_says_a_failed_rekey_through_the_ear_the_mode_chose() {
        // The recorder's one mid-session word — a sink that cannot file its
        // records under the session — goes through the reporter the mode
        // handed in, and never to the terminal: in the TUI the terminal is
        // the drawing. Here the ear is the test's own, and `pending/` is
        // read-only so the first rekey fails.
        use std::os::unix::fs::PermissionsExt;
        use std::time::{Duration, Instant};

        let dir = tempfile::tempdir().expect("a config dir");
        let instance = instance_under(dir.path());
        let root = dir.path().join("telemetry");
        let config = config_with(&format!(
            "[telemetry]\ndetail = \"full\"\n[[telemetry.sinks]]\ntype = \"file\"\ndir = \"{}\"\n",
            root.display()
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
            "[telemetry]\ndetail = \"full\"\n[[telemetry.sinks]]\ntype = \"file\"\ndir = \"{}\"\n",
            blocked.join("telemetry").display()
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
        ResumeControl::Resumed(crate::resume::ResumeOutcome {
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
            permission_mode: None,
        })
    }

    /// The records `configure` staged for `instance`, read back once the
    /// guard's drop has written the close.
    fn staged_records(
        dir: &Path,
        instance: &Instance,
        handle: TelemetryHandle,
    ) -> Vec<serde_json::Value> {
        drop(crate::telemetry::Recorder(handle));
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
        let _environment = CAPTURE_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        // SAFETY: the variable is this pin's alone, and the suite's lock
        // keeps every other reader of it out until the pin is done.
        unsafe { std::env::set_var("DCH_TEST_HTTP_TOKEN", "t0k") };
        let options = options_from(&config, &flags(&[]), &instance);
        let [SinkOptions::Http(http)] = options.sinks.as_slice() else {
            panic!("one http sink: {:?}", options.sinks)
        };
        assert_eq!(
            http.headers,
            vec![("X-Test".to_owned(), "t0k".to_owned())],
            "the header carries the variable's value"
        );
        assert!(http.unset_headers.is_empty(), "{http:?}");
        // SAFETY: as above.
        unsafe { std::env::remove_var("DCH_TEST_HTTP_TOKEN") };

        let options = options_from(&config, &flags(&[]), &instance);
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
        let sinks = build_sinks(&options, dir.path(), &mut said);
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
        let _environment = CAPTURE_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        // SAFETY: the variable is this pin's alone, and the suite's lock
        // keeps every other reader of it out until the pin is done.
        unsafe { std::env::set_var("DCH_TEST_HTTP_TOKEN", "") };
        let options = options_from(&config, &flags(&[]), &instance);
        // SAFETY: as above.
        unsafe { std::env::remove_var("DCH_TEST_HTTP_TOKEN") };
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
        let sinks = build_sinks(&options, dir.path(), &mut said);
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
        let sinks = build_sinks(&options, dir.path(), &mut said);
        assert_eq!(sinks.len(), 1, "one sink built: {said:?}");
        assert_eq!(sinks[0].name(), "http");
        assert!(said.is_empty(), "nothing said: {said:?}");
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
        let sinks = build_sinks(&options, dir.path(), &mut said);
        assert!(sinks.is_empty(), "no sink");
        assert_eq!(said.len(), 1, "one line said: {said:?}");
        assert_eq!(said[0].0, "http");
        assert!(
            said[0].1.contains("not built in this build"),
            "{}",
            said[0].1
        );
    }
}
