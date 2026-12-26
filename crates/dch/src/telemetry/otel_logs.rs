//! OTLP logs, behind `telemetry-otel-logs`.
//!
//! A batched OTLP logs pipeline over the same collector endpoint the trace
//! exporter uses: the host's `tracing` events become OTLP logs carrying the
//! current span's `trace_id`/`span_id`, which is what makes Grafana's
//! traces-to-logs jump work against Loki. The provider flushes on drop, so
//! a run shorter than the batch interval still delivers its records.

use opentelemetry_appender_tracing::layer::OpenTelemetryTracingBridge;
use opentelemetry_otlp::{LogExporter, WithExportConfig as _};
use opentelemetry_sdk::logs::SdkLoggerProvider;
use opentelemetry_sdk::resource::Resource;

/// The logs layers for the subscriber, named off the OTLP sink's endpoint
/// (signal path appended by the exporter) and its `service_name`.
///
/// # Errors
///
/// The exporter's own reason, when the endpoint cannot parse or the client
/// cannot start.
pub(crate) fn layers(
    endpoint: &str,
    service_name: &str,
) -> Result<super::install::ExportLayers, String> {
    let base = endpoint.trim_end_matches('/');
    let exporter = LogExporter::builder()
        .with_http()
        .with_endpoint(format!("{base}/v1/logs"))
        .build()
        .map_err(|error| format!("OTLP logs exporter construction failed: {error}"))?;
    let provider = SdkLoggerProvider::builder()
        .with_batch_exporter(exporter)
        .with_resource(
            Resource::builder()
                .with_service_name(service_name.to_owned())
                .build(),
        )
        .build();
    let layer = OpenTelemetryTracingBridge::new(&provider);
    Ok(vec![Box::new(layer)])
}
