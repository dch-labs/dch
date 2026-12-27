//! OTLP logs, behind `telemetry-otel-logs`.
//!
//! A batched OTLP logs pipeline over the same collector endpoint the trace
//! exporter uses: the host's `tracing` events become OTLP logs carrying the
//! current span's `trace_id`/`span_id`, which is what makes Grafana's
//! traces-to-logs jump work against Loki. The layer stands behind the trace
//! exporter's gate and scrubs under the span content path's own pass, and
//! the exit flush shuts the provider down, so a run shorter than the batch
//! interval still delivers its records.

use std::sync::{Arc, OnceLock, RwLock};

use dch_telemetry::config::ContentPolicy;
use dch_telemetry::{OtlpSinkOptions, Protocol};
use opentelemetry::Key;
use opentelemetry::logs::{AnyValue, LogRecord, Logger, LoggerProvider, Severity};
use opentelemetry_otlp::{LogExporter, WithExportConfig as _, WithHttpConfig as _};
use opentelemetry_sdk::logs::{SdkLogger, SdkLoggerProvider};
use opentelemetry_sdk::resource::Resource;
use tracing::field::{Field, Visit};
use tracing_subscriber::filter::Targets;
use tracing_subscriber::layer::{Context, Layer};

use super::export;
use super::install::ExportLayers;

/// The pass every text the logs carry is scrubbed under, as the process stands under it.
///
/// Shared between the layer and the configuration, which sets it beside the
/// span content path's own redactor ([`set_redaction`]): a flip at a commit
/// reaches a layer already installed without rebuilding it, since the pass
/// is read at each event, and `None` leaves every text as it stood.
pub(crate) type Redaction = Arc<RwLock<Option<loopctl::tracing_spans::ContentRedactor>>>;

/// The process's one redaction pass for the logs.
///
/// Made once and shared by every layer built under the feature, so the
/// configuration's writes reach the layer the run installed.
pub(crate) fn redaction() -> Redaction {
    static REDACTION: OnceLock<Redaction> = OnceLock::new();
    Arc::clone(REDACTION.get_or_init(|| Arc::new(RwLock::new(None))))
}

/// Move the logs' scrubbing to `pass`, the span content path's own.
///
/// Written wherever [`loopctl::tracing_spans::set_content_redactor`] is, so
/// the logs and the exported spans scrub under the one pass: a run with
/// redaction off hands `None`, and every text rides as recorded.
pub(crate) fn set_redaction(pass: Option<loopctl::tracing_spans::ContentRedactor>) {
    *redaction()
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = pass;
}

/// The logs pipeline as it was built: the layer for the subscriber, and the
/// provider the exit's flush shuts down.
///
/// The two travel together because the layer holds only a logger, a clone
/// inside the provider, and a provider is flushed by its shutdown and by
/// nothing else — the global subscriber is never dropped, so a flush left to
/// the drop would never run before the process ends.
pub(crate) struct LogsBuilt {
    /// The layer, gated and scrubbing, for the subscriber's list.
    ///
    /// One layer, and nothing beside it needs installing: the gate and the
    /// pass are both read inside it, at each event.
    pub(crate) layers: ExportLayers,

    /// The batched provider the layer emits through.
    ///
    /// Shut down within the exit flush's bound once the exporters are
    /// flushed, which hands the batch processor its tail.
    pub(crate) provider: SdkLoggerProvider,
}

/// Build the logs pipeline for `otlp`, gated as the trace exporter is under
/// `policy` and scrubbing as the process does.
///
/// The exporter speaks the table's protocol — HTTP with the signal path
/// appended, gRPC under `telemetry-otel-grpc` over the endpoint as given —
/// and carries the table's resolved headers either way, so the collector
/// that admits the traces admits the logs. Built only once the trace
/// exporter stood: the transport refusals are that builder's, judged before
/// either is made, and a table it refuses builds no logs pipeline either.
/// The logs' own transport refusal is made here, for the environment the
/// logs exporter reads that the trace exporter does not: a credential the
/// `OTEL_EXPORTER_OTLP_LOGS_HEADERS` variable states rides a cleartext
/// endpoint as a table's would, and is refused the same way.
///
/// # Errors
///
/// The transport refusal for a credential over a cleartext endpoint — the
/// table's headers and the environment's for the logs signal judged alike;
/// the exporter's own reason, when the endpoint cannot parse or the client
/// cannot start; over gRPC, a header tonic's metadata cannot carry; and a
/// `grpc` table in a build without the feature that speaks it, by name.
pub(crate) fn layers(
    otlp: &OtlpSinkOptions,
    policy: &ContentPolicy,
    lookup: super::EnvLookup<'_>,
) -> Result<LogsBuilt, String> {
    let environment = export::environment_header_names(export::LOGS_HEADERS_VAR, lookup);
    let headers = otlp
        .headers
        .iter()
        .map(|(name, _)| name.as_str())
        .chain(environment.iter().map(String::as_str));
    if let Some(refusal) = export::credential_transport_refusal(
        &otlp.endpoint,
        "the otlp logs sink's endpoint",
        headers,
        |name| lookup(name).ok().map(std::ffi::OsString::from),
    ) {
        return Err(refusal);
    }
    let exporter = exporter(otlp)?;
    Ok(over_exporter(
        exporter,
        export::admission(export::captures_content(policy)),
        &otlp.service_name,
    ))
}

/// The OTLP log exporter for the table's protocol, its headers on it.
///
/// # Errors
///
/// As [`layers`]: the builder's reason, or the `grpc` refusal.
fn exporter(otlp: &OtlpSinkOptions) -> Result<LogExporter, String> {
    match otlp.protocol {
        Protocol::Http => http_exporter(otlp),
        Protocol::Grpc => grpc_exporter(otlp),
    }
}

/// The HTTP log exporter: the signal path appended to the endpoint, as the
/// trace exporter appends its own, the headers on the client, and a client
/// that follows no redirect.
///
/// The client is dch's own ([`http_client`]) for that last reason alone;
/// otherwise the headers ride as the SDK's client takes them — a malformed
/// one is dropped rather than refused, and the exporter's `Debug` prints
/// the rest as given, a credential's value among them: the exporter is
/// never logged.
///
/// # Errors
///
/// The builder's reason, when the endpoint cannot parse or the client cannot
/// start, and the client's own when it cannot be built.
fn http_exporter(otlp: &OtlpSinkOptions) -> Result<LogExporter, String> {
    let base = otlp.endpoint.trim_end_matches('/');
    LogExporter::builder()
        .with_http()
        .with_http_client(http_client()?)
        .with_endpoint(format!("{base}/v1/logs"))
        .with_timeout(std::time::Duration::from_secs(10))
        .with_headers(otlp.headers.iter().cloned().collect())
        .build()
        .map_err(|error| format!("OTLP logs exporter construction failed: {error}"))
}

/// The HTTP client the logs exporter posts through: a blocking one that
/// follows no redirect, built on a thread of its own.
///
/// The transport refusal judges the configured endpoint, and a client that
/// followed a redirect would carry the table's headers — `X-Api-Key` among
/// them, which the client keeps across origins — to whatever host answered,
/// over whatever scheme it named. reqwest's default follows ten hops; this
/// one hands the exporter the redirect as its answer, and nothing is sent on
/// to the target. Blocking, because the exporter posts from the SDK's batch
/// thread, where no runtime stands; and built on a spawned thread, because
/// the blocking builder refuses to run on a runtime's own thread — the
/// SDK's default client is made the same way.
///
/// # Errors
///
/// The OS's reason when the thread is refused, or the builder's when the
/// client cannot be built.
fn http_client() -> Result<reqwest::blocking::Client, String> {
    std::thread::Builder::new()
        .name("dch-otlp-logs-client".to_string())
        .spawn(|| {
            reqwest::blocking::Client::builder()
                .redirect(reqwest::redirect::Policy::none())
                .timeout(std::time::Duration::from_secs(10))
                .build()
        })
        .map_err(|error| {
            format!("the OTLP logs HTTP client's thread could not be started: {error}")
        })?
        .join()
        .map_err(|_| "the thread building the OTLP logs HTTP client panicked".to_string())?
        .map_err(|error| format!("the OTLP logs HTTP client could not be built: {error}"))
}

/// The gRPC log exporter over the endpoint as the table states it, the
/// headers as metadata on every request.
///
/// gRPC carries its service path in the protocol, so the endpoint is taken
/// verbatim, never with a signal path appended. The headers are tonic
/// metadata, each marked sensitive so no debug print of a request carries a
/// credential, and the environment's `OTEL_EXPORTER_OTLP_LOGS_HEADERS` merge
/// beside them as the exporter's own rule has it.
///
/// # Errors
///
/// The builder's reason, or a header tonic's metadata cannot carry, named by
/// the header and never by its value.
#[cfg(feature = "telemetry-otel-grpc")]
fn grpc_exporter(otlp: &OtlpSinkOptions) -> Result<LogExporter, String> {
    use opentelemetry_otlp::WithTonicConfig as _;
    let builder = LogExporter::builder()
        .with_tonic()
        .with_endpoint(otlp.endpoint.clone());
    let builder = match grpc_metadata(&otlp.headers)? {
        Some(metadata) => builder.with_metadata(metadata),
        None => builder,
    };
    builder
        .build()
        .map_err(|error| format!("OTLP logs exporter construction failed: {error}"))
}

/// The `grpc` table's refusal in a build without `telemetry-otel-grpc`.
///
/// # Errors
///
/// Always: the table's configuration names a transport this build does not
/// speak, and the pipeline is skipped by name rather than sent over HTTP to
/// a collector that listens for gRPC alone.
#[cfg(not(feature = "telemetry-otel-grpc"))]
fn grpc_exporter(otlp: &OtlpSinkOptions) -> Result<LogExporter, String> {
    let _ = otlp;
    Err(
        "the table's protocol is grpc, which this build's logs pipeline does not speak: the \
         telemetry-otel-grpc feature is off"
            .to_owned(),
    )
}

/// The configured headers as tonic metadata, or `None` when none stand.
///
/// # Errors
///
/// A header whose name or value tonic's metadata cannot carry, named by the
/// header alone — a value may be a credential.
#[cfg(feature = "telemetry-otel-grpc")]
fn grpc_metadata(
    headers: &[(String, String)],
) -> Result<Option<tonic::metadata::MetadataMap>, String> {
    use tonic::metadata::{MetadataKey, MetadataValue};
    if headers.is_empty() {
        return Ok(None);
    }
    let mut metadata = tonic::metadata::MetadataMap::new();
    for (name, value) in headers {
        let mut value = MetadataValue::<tonic::metadata::Ascii>::try_from(value.as_str())
            .map_err(|err| refused(name, "a value", err))?;
        value.set_sensitive(true);
        let key = name
            .parse::<MetadataKey<tonic::metadata::Ascii>>()
            .map_err(|err| refused(name, "a name", err))?;
        metadata.insert(key, value);
    }
    Ok(Some(metadata))
}

/// The refusal for a header tonic's metadata cannot carry.
///
/// Names the header and never its value, which may be a credential.
#[cfg(feature = "telemetry-otel-grpc")]
fn refused(name: &str, what: &str, err: impl std::fmt::Display) -> String {
    format!("the header {name:?} has {what} gRPC cannot carry: {err}")
}

/// The pipeline over `exporter`: the batched provider under the service's
/// resource, and the gated layer reading it.
///
/// The test seam as much as the builder's last step: a pin hands an exporter
/// of its own and reads what the layer handed it.
pub(crate) fn over_exporter(
    exporter: impl opentelemetry_sdk::logs::LogExporter + 'static,
    admits: Targets,
    service_name: &str,
) -> LogsBuilt {
    let provider = SdkLoggerProvider::builder()
        .with_batch_exporter(exporter)
        .with_resource(
            Resource::builder()
                .with_service_name(service_name.to_owned())
                .build(),
        )
        .build();
    over_provider(provider, admits)
}

/// The pipeline over a provider already built: the gated layer over its
/// logger, beside the provider for the exit.
///
/// The builder's last step, and the seam a pin takes with a provider of its
/// own to read what the layer hands its exporter.
pub(crate) fn over_provider(provider: SdkLoggerProvider, admits: Targets) -> LogsBuilt {
    let logger = provider.logger("");
    LogsBuilt {
        layers: vec![Box::new(OtelLogs {
            logger,
            admits,
            redaction: redaction(),
        })],
        provider,
    }
}

/// The logs layer behind the trace exporter's gate and the redaction pass.
///
/// The shape the exporter's own layer has: the gate is this newtype's and
/// not a per-layer filter, since a filtered layer in the reload slot has no
/// identity and panics at its first event. An event the gate refuses never
/// reaches the record — the bridge that stood here handed every event's
/// fields to the collector, and a `dch_tools::lsp` `DEBUG` line carrying an
/// `api_key` went out with them — and one it admits has every text scrubbed
/// before the record is built.
struct OtelLogs {
    /// The provider's logger, the record built through and emitted to.
    ///
    /// A clone inside the provider; the SDK fills the record's trace context
    /// from the span current at the emit.
    logger: SdkLogger,

    /// The gate: the targets and levels the trace exporter is handed.
    ///
    /// [`export::admission`]'s own answer, asked of every event first.
    admits: Targets,

    /// The pass every text is scrubbed under, read at each event.
    ///
    /// The process's cell ([`redaction`]), so a commit's flip reaches a layer
    /// already installed.
    redaction: Redaction,
}

impl<S: tracing::Subscriber> Layer<S> for OtelLogs {
    fn on_event(&self, event: &tracing::Event<'_>, _ctx: Context<'_, S>) {
        let metadata = event.metadata();
        if !self
            .admits
            .would_enable(metadata.target(), metadata.level())
        {
            return;
        }
        let severity = severity_of_level(*metadata.level());
        if !self
            .logger
            .event_enabled(severity, metadata.target(), Some(metadata.name()))
        {
            return;
        }
        let pass = self
            .redaction
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let mut record = self.logger.create_log_record();
        record.set_target(metadata.target());
        record.set_event_name(metadata.name());
        record.set_severity_number(severity);
        record.set_severity_text(metadata.level().as_str());
        event.record(&mut Scrubbing {
            record: &mut record,
            pass: pass.as_ref(),
        });
        self.logger.emit(record);
    }
}

/// The `Severity` the SDK reads a `tracing` level as.
///
/// The appender's own mapping, kept so a collector that already reads these
/// logs reads them the same after the gate replaced it.
const fn severity_of_level(level: tracing::Level) -> Severity {
    match level {
        tracing::Level::TRACE => Severity::Trace,
        tracing::Level::DEBUG => Severity::Debug,
        tracing::Level::INFO => Severity::Info,
        tracing::Level::WARN => Severity::Warn,
        tracing::Level::ERROR => Severity::Error,
    }
}

/// The event's fields onto the record, every text scrubbed under the pass.
///
/// The record shape the appender's bridge wrote: the `message` field is the
/// body and every other field an attribute, an error the `exception.message`
/// attribute. A text is scrubbed once, here, whichever way it was recorded —
/// a string, a `Debug` rendering, an error's display, or bytes read as text
/// — so no field reaches the collector as the caller wrote it.
struct Scrubbing<'a> {
    /// The record the fields land on.
    ///
    /// Built by the layer from the event's metadata before the visitor runs;
    /// the body and the attributes are the visitor's to set.
    record: &'a mut opentelemetry_sdk::logs::SdkLogRecord,

    /// The pass, or `None` with redaction off.
    ///
    /// Read once per event from the layer's cell, so the texts of one event
    /// are all judged under the same policy.
    pass: Option<&'a loopctl::tracing_spans::ContentRedactor>,
}

impl Scrubbing<'_> {
    /// `text` under the pass, owned for the record.
    ///
    /// Every text the visitor lays goes through here first, whichever way it
    /// was recorded, so none reaches the record as the caller wrote it.
    fn scrubbed(&self, text: &str) -> String {
        self.pass.map_or_else(|| text.to_owned(), |pass| pass(text))
    }

    /// Lay `value` as the body when `field` is the message, an attribute otherwise.
    ///
    /// The record shape the appender's bridge wrote, kept so a collector that
    /// already reads these logs finds each field where it did.
    fn lay(&mut self, field: &Field, value: AnyValue) {
        if field.name() == "message" {
            self.record.set_body(value);
        } else {
            self.record.add_attribute(Key::new(field.name()), value);
        }
    }
}

impl Visit for Scrubbing<'_> {
    fn record_str(&mut self, field: &Field, value: &str) {
        let scrubbed = self.scrubbed(value);
        self.lay(field, AnyValue::from(scrubbed));
    }

    fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
        let scrubbed = self.scrubbed(&format!("{value:?}"));
        self.lay(field, AnyValue::from(scrubbed));
    }

    fn record_error(&mut self, _field: &Field, value: &(dyn std::error::Error + 'static)) {
        let scrubbed = self.scrubbed(&value.to_string());
        self.record
            .add_attribute(Key::new("exception.message"), scrubbed);
    }

    fn record_bytes(&mut self, field: &Field, value: &[u8]) {
        let scrubbed = self.scrubbed(&String::from_utf8_lossy(value));
        self.lay(field, AnyValue::from(scrubbed));
    }

    fn record_bool(&mut self, field: &Field, value: bool) {
        self.lay(field, AnyValue::from(value));
    }

    fn record_f64(&mut self, field: &Field, value: f64) {
        self.lay(field, AnyValue::from(value));
    }

    fn record_i64(&mut self, field: &Field, value: i64) {
        self.lay(field, AnyValue::from(value));
    }

    fn record_u64(&mut self, field: &Field, value: u64) {
        self.signed(field, value);
    }

    fn record_i128(&mut self, field: &Field, value: i128) {
        self.signed(field, value);
    }

    fn record_u128(&mut self, field: &Field, value: u128) {
        self.signed(field, value);
    }
}

impl Scrubbing<'_> {
    /// An integer the record can hold as itself, one it cannot as its digits.
    ///
    /// The appender's own fallback for the widths `AnyValue` has no variant
    /// for: the attribute is kept, as text.
    fn signed(&mut self, field: &Field, value: impl Copy + TryInto<i64> + std::fmt::Debug) {
        match value.try_into() {
            Ok(signed) => self.lay(field, AnyValue::from(signed)),
            Err(_) => self.lay(field, AnyValue::from(format!("{value:?}"))),
        }
    }
}

#[cfg(test)]
pub(crate) mod test_support {
    //! The logs pins' recorder: an exporter that keeps what it is handed.
    use super::*;
    use opentelemetry_sdk::error::OTelSdkResult;
    use opentelemetry_sdk::logs::LogBatch;
    use std::future::Future;
    use std::sync::Mutex;
    use std::time::Duration;

    #[derive(Debug, Clone, PartialEq)]
    pub(crate) struct Kept {
        pub(crate) target: String,
        pub(crate) body: String,
        pub(crate) attributes: Vec<(String, String)>,
    }

    #[derive(Debug, Clone)]
    pub(crate) struct Recording(pub(crate) Arc<Mutex<Vec<Kept>>>);

    impl opentelemetry_sdk::logs::LogExporter for Recording {
        fn export(&self, batch: LogBatch<'_>) -> impl Future<Output = OTelSdkResult> + Send {
            let mut kept = self
                .0
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            for (record, _scope) in batch.iter() {
                kept.push(Kept {
                    target: record
                        .target()
                        .map_or_else(String::new, ToString::to_string),
                    body: record.body().map_or_else(String::new, text_of),
                    attributes: record
                        .attributes_iter()
                        .map(|(key, value)| (key.to_string(), text_of(value)))
                        .collect(),
                });
            }
            std::future::ready(Ok(()))
        }
    }

    fn text_of(value: &AnyValue) -> String {
        match value {
            AnyValue::String(text) => text.to_string(),
            AnyValue::Boolean(flag) => flag.to_string(),
            AnyValue::Int(number) => number.to_string(),
            AnyValue::Double(number) => number.to_string(),
            AnyValue::Bytes(bytes) => String::from_utf8_lossy(bytes).into_owned(),
            other => format!("{other:?}"),
        }
    }

    /// The pipeline over a recording exporter whose batch waits an hour.
    ///
    /// Nothing reaches the exporter on the timer within a pin's lifetime, so
    /// whatever it holds came from a flush or from the shutdown.
    pub(crate) fn slow(recording: Recording, content: bool) -> LogsBuilt {
        over_provider(slow_provider(recording), export::admission(content))
    }

    /// Say one event through the layer over `provider`, as the run installed it.
    ///
    /// The process's gate for `content` and the process's redaction cell: a
    /// pin flips the policy through the configuration and reads the result
    /// from the exporter.
    pub(crate) fn say(provider: &SdkLoggerProvider, content: bool, event: impl FnOnce()) {
        use tracing_subscriber::prelude::*;
        let layer = OtelLogs {
            logger: provider.logger(""),
            admits: export::admission(content),
            redaction: redaction(),
        };
        tracing::subscriber::with_default(tracing_subscriber::registry().with(layer), event);
    }

    /// The records `provider`'s shutdown handed `recording`.
    ///
    /// Shuts the provider down within five seconds to read them: the batch
    /// processor hands its tail over at the shutdown and not before.
    pub(crate) fn kept(provider: &SdkLoggerProvider, recording: &Recording) -> Vec<Kept> {
        provider
            .shutdown_with_timeout(Duration::from_secs(5))
            .expect("the provider shuts down");
        recording
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    pub(crate) fn slow_provider(recording: Recording) -> SdkLoggerProvider {
        let config = opentelemetry_sdk::logs::BatchConfigBuilder::default()
            .with_scheduled_delay(Duration::from_secs(3600))
            .build();
        let processor = opentelemetry_sdk::logs::BatchLogProcessor::builder(recording)
            .with_batch_config(config)
            .build();
        SdkLoggerProvider::builder()
            .with_log_processor(processor)
            .build()
    }
}

#[cfg(all(test, feature = "telemetry-otel-logs"))]
mod tests {
    //! The gate, the scrub, the transport and the shutdown, over an exporter
    //! that keeps what it is handed.
    use super::test_support::{Recording, kept, slow_provider};
    use super::*;
    use dch_telemetry::MetricsMode;
    use std::sync::Mutex;
    use std::time::Duration;
    use tracing_subscriber::prelude::*;

    fn table(protocol: Protocol, headers: &[(&str, &str)]) -> OtlpSinkOptions {
        OtlpSinkOptions {
            endpoint: "http://127.0.0.1:1".to_owned(),
            protocol,
            metrics: MetricsMode::Off,
            service_name: "dch".to_owned(),
            logs: true,
            headers: headers
                .iter()
                .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
                .collect(),
            unset_headers: Vec::new(),
            capture: std::collections::BTreeSet::default(),
        }
    }

    fn cleartext(protocol: Protocol) -> OtlpSinkOptions {
        OtlpSinkOptions {
            endpoint: "http://collector.example:4318".to_owned(),
            ..table(protocol, &[])
        }
    }

    fn stating(
        name: &'static str,
        value: &'static str,
    ) -> impl Fn(&str) -> Result<String, std::env::VarError> {
        move |variable: &str| {
            if variable == name {
                Ok(value.to_string())
            } else {
                Err(std::env::VarError::NotPresent)
            }
        }
    }

    #[test]
    fn a_credential_the_environment_states_for_the_logs_refuses_the_logs_pipeline() {
        let policy = ContentPolicy::with_default_capture(dch_telemetry::Detail::Full);
        let refusal = layers(
            &cleartext(Protocol::Http),
            &policy,
            &stating(
                "OTEL_EXPORTER_OTLP_LOGS_HEADERS",
                "Authorization=Bearer the-pin-s-token",
            ),
        )
        .err()
        .expect("the logs' own variable is refused");
        assert!(
            refusal.contains("the otlp logs sink's endpoint must be an https:// URL naming a host")
                && !refusal.contains("the-pin-s-token"),
            "in the transport rule's words, naming neither the endpoint nor the credential: {refusal}"
        );
        let refusal = layers(
            &cleartext(Protocol::Http),
            &policy,
            &stating("OTEL_EXPORTER_OTLP_HEADERS", "x-api-key=the-pin-s-token"),
        )
        .err()
        .expect("the common variable is refused too");
        assert!(
            refusal.contains("the otlp logs sink's endpoint must be an https:// URL"),
            "{refusal}"
        );
        let built = layers(
            &cleartext(Protocol::Http),
            &policy,
            &stating(
                "OTEL_EXPORTER_OTLP_TRACES_HEADERS",
                "Authorization=Bearer the-pin-s-token",
            ),
        )
        .expect("the traces' variable is not the logs exporter's");
        let _ = built.provider.shutdown_with_timeout(Duration::from_secs(1));
        let names = export::environment_header_names(
            export::LOGS_HEADERS_VAR,
            &stating("OTEL_EXPORTER_OTLP_LOGS_HEADERS", " a = b , ,c=d,e="),
        );
        assert_eq!(names, ["a", "c"], "the names as the SDK reads them");
    }

    #[test]
    fn the_http_exporter_follows_no_redirect() {
        use std::io::{Read as _, Write as _};
        use std::net::TcpListener;
        let redirecting = TcpListener::bind("127.0.0.1:0").expect("the endpoint listens");
        let target = TcpListener::bind("127.0.0.1:0").expect("the redirect target listens");
        let endpoint = redirecting.local_addr().expect("the endpoint's address");
        let elsewhere = target.local_addr().expect("the target's address");
        let answering = std::thread::spawn(move || {
            let (mut socket, _) = redirecting.accept().expect("the export arrives");
            let mut request = [0u8; 4096];
            let _ = socket.read(&mut request);
            let answer = format!(
                "HTTP/1.1 302 Found\r\nLocation: http://{elsewhere}/v1/logs\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            );
            let _ = socket.write_all(answer.as_bytes());
        });
        target.set_nonblocking(true).expect("the target polls");
        let otlp = OtlpSinkOptions {
            endpoint: format!("http://{endpoint}"),
            ..table(Protocol::Http, &[("x-api-key", "the-pin-s-token")])
        };
        let policy = ContentPolicy::with_default_capture(dch_telemetry::Detail::Full);
        let built = layers(&otlp, &policy, &stating("", ""))
            .expect("the pipeline builds over the loopback endpoint");
        super::test_support::say(
            &built.provider,
            false,
            || tracing::info!(target: "dch::session", "the export"),
        );
        built
            .provider
            .shutdown_with_timeout(Duration::from_secs(5))
            .expect("the provider shuts down");
        answering.join().expect("the endpoint answered");
        let deadline = std::time::Instant::now() + Duration::from_millis(500);
        let followed = loop {
            match target.accept() {
                Ok(_) => break true,
                Err(_) if std::time::Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(_) => break false,
            }
        };
        assert!(
            !followed,
            "the redirect is the exporter's answer: the target receives no request, and no header with it"
        );
    }

    fn recording() -> Recording {
        Recording(Arc::new(Mutex::new(Vec::new())))
    }

    /// Say one event through a layer over `provider`, gated for `content`
    /// and scrubbing under `pass`.
    ///
    /// Built here rather than taken from the pipeline so a pin can hand a
    /// pass of its own, off the process's cell.
    fn say(
        provider: &SdkLoggerProvider,
        content: bool,
        pass: Option<loopctl::tracing_spans::ContentRedactor>,
        event: impl FnOnce(),
    ) {
        let layer = OtelLogs {
            logger: provider.logger(""),
            admits: export::admission(content),
            redaction: Arc::new(RwLock::new(pass)),
        };
        tracing::subscriber::with_default(tracing_subscriber::registry().with(layer), event);
    }

    fn pass() -> loopctl::tracing_spans::ContentRedactor {
        let redactor =
            dch_telemetry::redact::Redactor::new(dch_telemetry::Redaction::Common, usize::MAX);
        Arc::new(move |text: &str| redactor.scrub_text(text))
    }

    #[test]
    fn the_gate_hands_an_event_the_trace_exporter_s_gate_refuses_to_no_record() {
        let recording = recording();
        let provider = slow_provider(recording.clone());
        say(&provider, false, None, || {
            tracing::debug!(
                target: "dch_tools::lsp",
                api_key = "sk-live-abcdef0123456789",
                "language server"
            );
            tracing::debug!(target: "dch::content", prompt = "the prompt", "the turn's input");
            tracing::debug!(target: "loopctl::engine", turn = 7, "the engine's turn");
        });
        let kept = kept(&provider, &recording);
        assert_eq!(kept.len(), 1, "the engine's alone: {kept:?}");
        assert_eq!(kept[0].target, "loopctl::engine");
        assert_eq!(kept[0].body, "the engine's turn");
        assert_eq!(
            kept[0].attributes,
            vec![("turn".to_owned(), "7".to_owned())]
        );
    }

    #[test]
    fn the_content_target_rides_only_while_a_content_class_is_captured() {
        let captured = recording();
        let provider = slow_provider(captured.clone());
        say(&provider, true, None, || {
            tracing::debug!(target: "dch::content", "the prompt");
        });
        assert_eq!(kept(&provider, &captured).len(), 1, "captured: it rides");

        let withheld = recording();
        let provider = slow_provider(withheld.clone());
        say(&provider, false, None, || {
            tracing::debug!(target: "dch::content", "the prompt");
        });
        assert!(
            kept(&provider, &withheld).is_empty(),
            "withheld: nothing reaches the collector"
        );
    }

    #[test]
    fn an_admitted_event_is_scrubbed_before_its_record_is_built() {
        let recording = recording();
        let provider = slow_provider(recording.clone());
        let error = std::io::Error::other("for key sk-live-abcdef0123456789");
        say(&provider, true, Some(pass()), || {
            tracing::info!(
                target: "dch::session",
                token = "sk-live-abcdef0123456789",
                pair = ?("sk-live-abcdef0123456789", 2usize),
                error = &error as &dyn std::error::Error,
                "opened with sk-live-abcdef0123456789"
            );
        });
        let kept = kept(&provider, &recording);
        assert_eq!(kept.len(), 1, "admitted: {kept:?}");
        let record = &kept[0];
        assert_eq!(record.body, "opened with [REDACTED:api_key]");
        assert_eq!(
            record.attributes,
            vec![
                ("token".to_owned(), "[REDACTED:api_key]".to_owned()),
                ("pair".to_owned(), "(\"[REDACTED:api_key]\", 2)".to_owned()),
                (
                    "exception.message".to_owned(),
                    "for key [REDACTED:api_key]".to_owned()
                ),
            ]
        );
        assert!(
            !format!("{record:?}").contains("sk-live"),
            "the raw key is nowhere in the record"
        );
    }

    #[test]
    fn with_redaction_off_the_texts_ride_as_recorded() {
        let recording = recording();
        let provider = slow_provider(recording.clone());
        say(&provider, true, None, || {
            tracing::info!(target: "dch::content", token = "sk-live-abcdef0123456789", "as written");
        });
        let kept = kept(&provider, &recording);
        assert_eq!(kept[0].body, "as written");
        assert_eq!(
            kept[0].attributes,
            vec![("token".to_owned(), "sk-live-abcdef0123456789".to_owned())]
        );
    }

    #[test]
    fn the_shutdown_hands_the_batch_processor_its_tail() {
        let recording = recording();
        let provider = slow_provider(recording.clone());
        say(&provider, false, None, || {
            tracing::info!(target: "dch::session", "opened");
        });
        assert!(
            recording
                .0
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .is_empty(),
            "the batch waits for its interval"
        );
        let kept = kept(&provider, &recording);
        assert_eq!(kept.len(), 1, "the tail went with the shutdown: {kept:?}");
        assert_eq!(kept[0].body, "opened");
        assert!(
            provider
                .shutdown_with_timeout(Duration::from_secs(1))
                .is_err(),
            "once: the second shutdown is refused"
        );
    }

    #[test]
    fn the_http_exporter_takes_the_signal_path_and_the_table_s_headers() {
        let exporter = exporter(&table(
            Protocol::Http,
            &[
                ("x-tenant", "acme-west"),
                ("authorization", "Bearer the-pin-s-token"),
            ],
        ))
        .expect("the http exporter builds");
        let said = format!("{exporter:?}");
        assert!(said.contains("Http("), "the HTTP transport: {said}");
        assert!(
            said.contains("http://127.0.0.1:1/v1/logs"),
            "the signal path appended: {said}"
        );
        assert!(
            said.contains("x-tenant") && said.contains("acme-west"),
            "the header rides, by name and value: {said}"
        );
        assert!(
            said.contains("authorization") && said.contains("the-pin-s-token"),
            "and a credential rides with it, by name and value: {said}"
        );
    }

    #[cfg(feature = "telemetry-otel-grpc")]
    #[tokio::test]
    async fn the_grpc_exporter_takes_the_endpoint_verbatim_over_tonic() {
        let exporter = exporter(&table(Protocol::Grpc, &[])).expect("the grpc exporter builds");
        let said = format!("{exporter:?}");
        assert!(said.contains("Tonic("), "the gRPC transport: {said}");
        assert!(
            !said.contains("/v1/logs"),
            "the endpoint verbatim, no signal path appended: {said}"
        );
        let metadata = grpc_metadata(&[(
            "authorization".to_owned(),
            "Bearer the-pin-s-token".to_owned(),
        )])
        .expect("the header converts")
        .expect("one header stands");
        let value = metadata.get("authorization").expect("the header rides");
        assert_eq!(value.to_str().ok(), Some("Bearer the-pin-s-token"));
        assert!(value.is_sensitive(), "a credential is not printed");
        assert!(
            grpc_metadata(&[]).expect("no header, no refusal").is_none(),
            "no headers, no metadata"
        );
        assert!(
            grpc_metadata(&[("bad name".to_owned(), "v".to_owned())]).is_err(),
            "a name the metadata cannot carry is refused"
        );
        let refused = grpc_metadata(&[("x-tenant".to_owned(), "\u{0007}".to_owned())])
            .expect_err("a control byte is refused");
        assert!(
            refused.contains("x-tenant"),
            "named by the header: {refused}"
        );
        assert!(
            !refused.contains('\u{0007}'),
            "never by its value: {refused}"
        );
    }
}
