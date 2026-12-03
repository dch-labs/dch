//! The OTLP exporter: `OpenTelemetry`'s layer in a slot of its own, gated
//! per target before any field is formatted, and the flush the exits run.
//!
//! The layer is the subscriber's, not a sink's: it reads the span tree and
//! the events the engine and dch emit, and posts them to the collector on
//! the runtime's clock. The recorder's own records never ride it, and the
//! exporter never blocks a producer.

use std::time::Duration;

use dch_telemetry::TelemetryHandle;
use tracing_subscriber::Registry;
use tracing_subscriber::layer::Layer;

#[cfg(feature = "telemetry-otel")]
use dch_telemetry::config::ContentPolicy;
#[cfg(feature = "telemetry-otel")]
use dch_telemetry::{Capture, OtlpSinkOptions, Protocol};
#[cfg(feature = "telemetry-otel")]
use loopctl::metrics::{MetricsObserver, MetricsRegistry};
#[cfg(feature = "telemetry-otel")]
use loopctl_otel::{OtelConfig, OtelMetricsMode, OtelTracingLayer};
#[cfg(feature = "telemetry-otel")]
use std::sync::Arc;
#[cfg(feature = "telemetry-otel")]
use tracing_subscriber::filter::Targets;

/// The exporter's layer behind an `Arc`, with the gate in front of it.
///
/// Two things the `OpenTelemetry` layer itself is not. `Clone`, so the exit's
/// flush holds a copy beside the subscriber's. And gated: the layer
/// forwards every field of every span and event it is handed, so what
/// reaches the collector is decided here, per target and level, before any
/// field is formatted — dch's lifecycle events at `INFO`, loopctl's engine
/// tree at `DEBUG` with the prompt switched off upstream, and the content
/// target only when the sink captures a content class. The gate is this
/// newtype's own and not a per-layer filter: a filtered layer in a reload
/// slot has no identity, and panics at its first event.
///
/// Without the `telemetry-otel` feature the type stands empty and does
/// nothing, so the subscriber's shape is the same in every build.
#[derive(Clone)]
pub(crate) struct SharedOtel {
    #[cfg(feature = "telemetry-otel")]
    layer: Arc<OtelTracingLayer>,
    #[cfg(feature = "telemetry-otel")]
    admits: Targets,
}

#[cfg(feature = "telemetry-otel")]
impl SharedOtel {
    /// Whether the gate admits `metadata`'s target at its level.
    ///
    /// The `Targets`'s own answer, asked of every span and event before
    /// the layer sees it.
    fn admits(&self, metadata: &tracing::Metadata<'_>) -> bool {
        self.admits
            .would_enable(metadata.target(), metadata.level())
    }

    /// Flush what the exporter holds and stop its providers.
    ///
    /// The subscriber's copy must be gone first, since the shutdown
    /// consumes the one layer; a copy still held is the error, and the
    /// providers stay as they are.
    ///
    /// # Errors
    ///
    /// A copy of the layer still held elsewhere, or the provider's own
    /// flush or shutdown failing, in the SDK's words.
    pub(crate) fn shut_down(self) -> Result<(), String> {
        let Ok(layer) = Arc::try_unwrap(self.layer) else {
            return Err("the exporter's layer is still in the subscriber".to_string());
        };
        layer.shutdown().map_err(|error| error.to_string())
    }
}

/// Build the exporter for `otlp` over the recorder's metrics hooks, under
/// `policy`.
///
/// `policy` is the sink's own — the global one narrowed to the table's
/// `capture` list — and every content decision is read from it: the prompt
/// switch and the content target's admission follow `captures`, so a class
/// the global policy withholds, by its `capture` set or its `detail`, never
/// turns either on however the table lists it.
///
/// The prompt switch is set once the layer stands: the layer reads nothing
/// of it, but every span it forwards from here on is recorded under it, so
/// the tree at `DEBUG` travels without the prompt unless the sink captures
/// `prompts` — and a table the exporter cannot be built from leaves the
/// switch where it was, since nothing stands to export under it. A
/// collector that cannot be reached is not the builder's to know: the
/// exporter posts on its own clock, and a post that fails is lost there,
/// with no retry of it — the only refusals here are a configuration the
/// exporter cannot be built from.
///
/// # Errors
///
/// The exporter's own reason, in the SDK's words, when the layer cannot be
/// built from the configuration — an endpoint it cannot parse, a client it
/// cannot start.
#[cfg(feature = "telemetry-otel")]
pub(crate) fn build(
    otlp: &OtlpSinkOptions,
    policy: &ContentPolicy,
    agent: Arc<MetricsObserver>,
    registry: Arc<MetricsRegistry>,
) -> Result<SharedOtel, String> {
    let metrics = match otlp.metrics {
        dch_telemetry::MetricsMode::Off => None,
        dch_telemetry::MetricsMode::SpanAttributes => Some(OtelMetricsMode::SpanAttributes),
        dch_telemetry::MetricsMode::Pipeline => Some(OtelMetricsMode::Pipeline),
    };
    let config = OtelConfig {
        endpoint: otlp.endpoint.clone(),
        use_grpc: otlp.protocol == Protocol::Grpc,
        service_name: otlp.service_name.clone(),
        sample_ratio: 1.0,
        metrics,
        observer: Some(agent),
        registry: Some(registry),
    };
    let layer = loopctl_otel::otel_layer(&config).map_err(|error| error.to_string())?;
    loopctl::tracing_spans::set_prompt_capture(policy.captures(Capture::Prompts));
    let content = [Capture::Prompts, Capture::Responses, Capture::ToolIo]
        .into_iter()
        .any(|class| policy.captures(class));
    Ok(SharedOtel {
        layer: Arc::new(layer),
        admits: admission(content),
    })
}

/// What the gate admits.
///
/// dch's own events at `INFO` — the lifecycle events, whose fields are
/// names and numbers — save the telemetry's own, admitted at `ERROR` alone
/// since its warnings carry the operator's paths; the engine's span tree,
/// the provider's forensics and the compactor at `DEBUG`; and the content
/// target only when `content` is set, since nothing on it is metadata.
///
/// A directive admits every target that begins with its text — a plain
/// string prefix, not a module path — so the dch directive is spelled
/// `dch::`: `dch` bare would reach into the sibling crates, whose
/// `dch_tools::output` warnings carry the operator's temporary paths and
/// whose `dch_permissions::memory` warnings carry permission patterns.
/// Under the prefix, `dch::telemetry` and `dch::content` need their own
/// line to stand apart from `dch::`'s `INFO`.
#[cfg(feature = "telemetry-otel")]
pub(crate) fn admission(content: bool) -> Targets {
    let targets = Targets::new()
        .with_target("dch::", tracing::Level::INFO)
        .with_target("dch::telemetry", tracing::Level::ERROR)
        .with_target("loopctl::engine", tracing::Level::DEBUG)
        .with_target("loopctl::provider::forensics", tracing::Level::DEBUG)
        .with_target("loopctl::compact", tracing::Level::DEBUG);
    if content {
        targets.with_target("dch::content", tracing::Level::DEBUG)
    } else {
        targets
    }
}

#[cfg(feature = "telemetry-otel")]
impl Layer<Registry> for SharedOtel {
    fn on_new_span(
        &self,
        attrs: &tracing::span::Attributes<'_>,
        id: &tracing::span::Id,
        ctx: tracing_subscriber::layer::Context<'_, Registry>,
    ) {
        if self.admits(attrs.metadata()) {
            self.layer.on_new_span(attrs, id, ctx);
        }
    }

    fn on_record(
        &self,
        id: &tracing::span::Id,
        values: &tracing::span::Record<'_>,
        ctx: tracing_subscriber::layer::Context<'_, Registry>,
    ) {
        if ctx
            .metadata(id)
            .is_none_or(|metadata| self.admits(metadata))
        {
            self.layer.on_record(id, values, ctx);
        }
    }

    fn on_event(
        &self,
        event: &tracing::Event<'_>,
        ctx: tracing_subscriber::layer::Context<'_, Registry>,
    ) {
        if self.admits(event.metadata()) {
            self.layer.on_event(event, ctx);
        }
    }

    fn on_enter(
        &self,
        id: &tracing::span::Id,
        ctx: tracing_subscriber::layer::Context<'_, Registry>,
    ) {
        self.layer.on_enter(id, ctx);
    }

    fn on_exit(
        &self,
        id: &tracing::span::Id,
        ctx: tracing_subscriber::layer::Context<'_, Registry>,
    ) {
        self.layer.on_exit(id, ctx);
    }

    fn on_close(
        &self,
        id: tracing::span::Id,
        ctx: tracing_subscriber::layer::Context<'_, Registry>,
    ) {
        self.layer.on_close(id, ctx);
    }

    fn on_follows_from(
        &self,
        span: &tracing::span::Id,
        follows: &tracing::span::Id,
        ctx: tracing_subscriber::layer::Context<'_, Registry>,
    ) {
        self.layer.on_follows_from(span, follows, ctx);
    }
}

#[cfg(not(feature = "telemetry-otel"))]
impl Layer<Registry> for SharedOtel {}

/// Flush the exporters a recorder stands behind, within `bound`, from an
/// exit that cannot await.
///
/// The forced exit's: the flush runs on a thread of its own and is given
/// the bound, and a flush still running when the bound is spent is left to
/// finish or to end with the process — its tail may be lost, which the
/// forced close says of everything it drains. A failure is said through
/// the handle when a sink is left to take it, as the awaiting flush does.
pub(crate) fn flush_exporters_sync(handle: &TelemetryHandle, bound: Duration) {
    let Some(flush) = handle.export_flush() else {
        return;
    };
    let worker = std::thread::spawn(move || flush(bound));
    let started = std::time::Instant::now();
    while !worker.is_finished() && started.elapsed() < bound {
        std::thread::sleep(Duration::from_millis(5));
    }
    if worker.is_finished()
        && let Ok(Err(failed)) = worker.join()
    {
        let _recorded = handle.record(dch_telemetry::Parts {
            kind: dch_telemetry::Kind::TelemetrySink,
            turn: None,
            call_id: None,
            span: None,
            data: serde_json::json!({ "sink": "otlp", "event": "failed", "error": failed }),
        });
    }
}

/// Flush the exporters a recorder stands behind, within `bound`.
///
/// The flush is the exporter's own, run off the runtime so a collector that
/// never answers holds no worker of ours; the bound is the exit's, and a
/// flush that outlives it is left to finish in the background and its
/// tail may be lost — the exit's code is never the flush's to change. A
/// failure is one `telemetry.sink` record through the handle, `sink:
/// "otlp"`, when a sink is left to take it, and nothing otherwise.
pub(crate) async fn flush_exporters(handle: &TelemetryHandle, bound: Duration) {
    let Some(flush) = handle.export_flush() else {
        return;
    };
    let outcome =
        tokio::time::timeout(bound, tokio::task::spawn_blocking(move || flush(bound))).await;
    let failed = match outcome {
        Ok(Ok(Ok(()))) => return,
        Ok(Ok(Err(error))) => error,
        Ok(Err(error)) => format!("the exporter's flush could not run: {error}"),
        Err(_) => format!("the exporter did not flush within {bound:?}"),
    };
    let _recorded = handle.record(dch_telemetry::Parts {
        kind: dch_telemetry::Kind::TelemetrySink,
        turn: None,
        call_id: None,
        span: None,
        data: serde_json::json!({ "sink": "otlp", "event": "failed", "error": failed }),
    });
}

#[cfg(all(test, feature = "telemetry-otel"))]
mod tests {
    use super::*;
    use dch_telemetry::config::FileSinkOptions;
    use dch_telemetry::{Detail, Kind, Parts, Recorder, TelemetryOptions};
    use std::sync::Arc;

    /// A recorder over a file sink in a fresh directory, keyed to a
    /// session, so its own notices land in a file the test can read.
    fn recorder_under(dir: &std::path::Path) -> (TelemetryHandle, std::path::PathBuf) {
        let mut file = FileSinkOptions::new("flush".to_owned());
        file.dir = Some(dir.join("telemetry"));
        let sink = dch_telemetry::FileSink::new(&file, dir).expect("the file sink opens");
        let options = TelemetryOptions {
            policy: dch_telemetry::ContentPolicy::with_default_capture(Detail::Full),
            flush_ms: 1,
            ..TelemetryOptions::defaults()
        };
        let (handle, _join) = Recorder::spawn(options, vec![Box::new(sink)], None);
        let session = uuid::Uuid::new_v4();
        let _recorded = handle.record(Parts {
            kind: Kind::RunStart,
            turn: None,
            call_id: None,
            span: None,
            data: serde_json::json!({ "session": session.to_string() }),
        });
        (
            handle,
            dir.join("telemetry")
                .join(session.to_string())
                .join("events.jsonl"),
        )
    }

    /// The `telemetry.sink` records of `file` that say `otlp` failed, read
    /// once the recorder has shut down and the file is whole.
    fn otlp_failures(handle: &TelemetryHandle, file: &std::path::Path) -> Vec<serde_json::Value> {
        let _report = handle.shutdown(std::time::Duration::from_secs(5));
        std::fs::read_to_string(file)
            .expect("the events file reads")
            .lines()
            .map(|line| serde_json::from_str::<serde_json::Value>(line).expect("a record a line"))
            .filter(|record| record["kind"] == "telemetry.sink" && record["data"]["sink"] == "otlp")
            .collect()
    }

    #[tokio::test]
    async fn a_failed_exporter_flush_is_said_once_through_the_handle() {
        // The flush answers `Err` with the collector's words: exactly one
        // `telemetry.sink` record, `sink: "otlp"`, `event: "failed"`, saying
        // them — the operator's only signal that the export was lost.
        let dir = tempfile::tempdir().expect("a tempdir");
        let (handle, file) = recorder_under(dir.path());
        handle.set_export_flush(Arc::new(|_bound| {
            Err("the collector refused the batch".to_owned())
        }));
        flush_exporters(&handle, std::time::Duration::from_secs(1)).await;
        let failures = otlp_failures(&handle, &file);
        assert_eq!(failures.len(), 1, "one record: {failures:?}");
        assert_eq!(failures[0]["data"]["event"], "failed");
        assert_eq!(
            failures[0]["data"]["error"],
            "the collector refused the batch"
        );
    }

    #[tokio::test]
    async fn an_exporter_flush_past_its_bound_is_said_as_not_flushed() {
        // A flush that outlives its bound is left to finish in the
        // background and said so: the record names the bound, and the
        // caller is answered within it — the exit's code is never the
        // flush's to change.
        let dir = tempfile::tempdir().expect("a tempdir");
        let (handle, file) = recorder_under(dir.path());
        handle.set_export_flush(Arc::new(|_bound| {
            std::thread::sleep(std::time::Duration::from_secs(3));
            Ok(())
        }));
        let started = std::time::Instant::now();
        flush_exporters(&handle, std::time::Duration::from_millis(50)).await;
        assert!(
            started.elapsed() < std::time::Duration::from_secs(2),
            "answered within the bound, the flush left running: {:?}",
            started.elapsed()
        );
        let failures = otlp_failures(&handle, &file);
        assert_eq!(failures.len(), 1, "one record: {failures:?}");
        let error = failures[0]["data"]["error"].as_str().unwrap_or_default();
        assert!(error.contains("did not flush within"), "{error}");
    }

    #[tokio::test]
    async fn a_handle_with_no_exporter_flushes_nothing_and_records_nothing() {
        // No exporter armed: the flush returns at once and says nothing.
        let handle = TelemetryHandle::disabled();
        let started = std::time::Instant::now();
        flush_exporters(&handle, std::time::Duration::from_secs(5)).await;
        assert!(started.elapsed() < std::time::Duration::from_secs(1));
    }
}
