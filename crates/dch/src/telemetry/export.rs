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
    /// The exporter's layer, behind the `Arc` the exit's flush holds a copy of.
    ///
    /// The one `OpenTelemetry` hands out; the flush's `Arc::try_unwrap` is
    /// what proves the subscriber's copy is gone before the shutdown.
    #[cfg(feature = "telemetry-otel")]
    layer: Arc<OtelTracingLayer>,

    /// The gate: the targets and levels the layer is handed.
    ///
    /// Asked of every span and event before the layer sees it, since the
    /// layer forwards every field of whatever reaches it.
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
    pub(crate) fn shut_down(&self) -> Result<(), String> {
        // The pinned loopctl takes the teardown by reference (idempotent):
        // the slot, the install and this hook all hold clones of the layer,
        // and a consuming call could not run through them — the meter's
        // final flush would be lost on every exit.
        self.layer.shutdown().map_err(|error| error.to_string())
    }
}

/// Build the exporter for `otlp` over the recorder's metrics hooks, under `policy`.
///
/// `policy` is the sink's own — the global one narrowed to the table's
/// `capture` list — and the content target's admission is read from it, so
/// a class the global policy withholds, by its `capture` set or its
/// `detail`, never reaches the export however the table lists it.
///
/// The process-wide switches are not this builder's: the caller sets them
/// once from the content the destinations built serve, this exporter's
/// `policy` among them, and a table the exporter cannot be built from
/// contributes nothing — so a refused exporter leaves the turn's input and
/// reply and a tool call's arguments and result off the shared span rather
/// than published to every subscriber with no destination served. Only the
/// raw `query` is withheld by key. A
/// collector that cannot be reached is not the builder's to know: the
/// exporter posts on its own clock, and a post that fails is lost there,
/// with no retry of it — the only refusals here are a configuration the
/// exporter cannot be built from.
///
/// # Errors
///
/// The exporter's own reason, in the SDK's words, when the layer cannot be
/// built from the configuration — an endpoint it cannot parse, a client it
/// cannot start — and the transport refusal for an endpoint a credential
/// rides over cleartext ([`credential_transport_refusal`]), the table's
/// headers and the environment's for the trace signal
/// ([`environment_header_names`]) judged alike. Every variable of the
/// environment the build reads comes through `lookup`.
#[cfg(feature = "telemetry-otel")]
pub(crate) fn build(
    otlp: &OtlpSinkOptions,
    policy: &ContentPolicy,
    agent: Arc<MetricsObserver>,
    registry: Arc<MetricsRegistry>,
    lookup: super::EnvLookup<'_>,
) -> Result<SharedOtel, String> {
    let environment = environment_header_names(TRACE_HEADERS_VAR, lookup);
    let headers = otlp
        .headers
        .iter()
        .map(|(name, _)| name.as_str())
        .chain(environment.iter().map(String::as_str));
    if let Some(refusal) = credential_transport_refusal(
        &otlp.endpoint,
        "the otlp sink's endpoint",
        headers,
        |name| lookup(name).ok().map(std::ffi::OsString::from),
    ) {
        return Err(refusal);
    }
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
        headers: otlp.headers.clone(),
        withheld_fields: vec![loopctl::tracing_spans::fields::QUERY.to_owned()],
    };
    let layer = loopctl_otel::otel_layer(&config).map_err(|error| error.to_string())?;
    Ok(SharedOtel {
        layer: Arc::new(layer),
        admits: admission(captures_content(policy)),
    })
}

/// Whether `policy` serves any content class, the one judgment both
/// exporters' gates are built from.
///
/// A prompt, a reply or tool I/O captured under the policy — the trace
/// exporter's own read, which the logs pipeline takes too, so the two gates
/// admit the content target together or hold it together.
#[cfg(feature = "telemetry-otel")]
pub(crate) fn captures_content(policy: &ContentPolicy) -> bool {
    [Capture::Prompts, Capture::Responses, Capture::ToolIo]
        .into_iter()
        .any(|class| policy.captures(class))
}

/// The transport refusal for `endpoint`, when a header name carries a credential to it.
///
/// Judged where an exporter is built, once a value rides the header — never
/// by the loader, which reads the table before the environment does and
/// would refuse a dormant table a launch builds no exporter from. The names
/// are whatever the caller's exporter will send: a table's resolved headers
/// and, for an OTLP exporter, the environment's for its signal
/// ([`environment_header_names`]), since the SDK merges those beside the
/// table's and a credential the environment states rides the endpoint as a
/// table's does. A name
/// that of a credential ([`dch_config::is_credential_header`]) reaches the
/// endpoint on every export, so the endpoint must satisfy
/// [`dch_config::require_secure_url`]: `https://`, or `http://` on a loopback
/// host with no proxy the connection would use standing before it, the
/// bypass list counted through `lookup`. A set naming none of them
/// builds on the scheme check the loader made alone. The refusal names
/// `what`, never the endpoint, which may carry a credential in its userinfo
/// or its query.
pub(crate) fn credential_transport_refusal<'h>(
    endpoint: &str,
    what: &str,
    headers: impl IntoIterator<Item = &'h str>,
    lookup: impl Fn(&str) -> Option<std::ffi::OsString>,
) -> Option<String> {
    headers
        .into_iter()
        .any(dch_config::is_credential_header)
        .then(|| {
            dch_config::require_secure_url_from(endpoint, what, lookup)
                .err()
                .map(|err| err.to_string())
        })
        .flatten()
}

/// The OTLP header variable every signal falls back to when its own is unset.
///
/// The one the SDK reads for a signal whose own variable the environment
/// does not hold, so it is judged with that signal's headers too.
#[cfg(feature = "telemetry-otel")]
pub(crate) const OTEL_EXPORTER_OTLP_HEADERS: &str = "OTEL_EXPORTER_OTLP_HEADERS";

/// The trace exporter's own header variable.
///
/// What the trace exporter merges beside the table's headers
/// ([`environment_header_names`]), and what its transport refusal judges.
#[cfg(feature = "telemetry-otel")]
pub(crate) const TRACE_HEADERS_VAR: &str = "OTEL_EXPORTER_OTLP_TRACES_HEADERS";

/// The logs exporter's own header variable.
///
/// The logs pipeline's counterpart of [`TRACE_HEADERS_VAR`]: merged beside
/// the table's headers, and judged by the logs' own transport refusal.
#[cfg(feature = "telemetry-otel-logs")]
pub(crate) const LOGS_HEADERS_VAR: &str = "OTEL_EXPORTER_OTLP_LOGS_HEADERS";

/// The header names the exporter for `signal_var` merges from the
/// environment, as it reads them.
///
/// The SDK's rule for both its transports: the signal's own variable and,
/// only when that is unset, the common one — never both — as comma-separated
/// `key=value` pairs with both sides trimmed, an entry whose key or value is
/// empty dropped. Read here through `lookup` so the transport refusal judges
/// a credential the environment states as it judges one the table names: the
/// exporter sends either over the endpoint it is given.
#[cfg(feature = "telemetry-otel")]
pub(crate) fn environment_header_names(
    signal_var: &str,
    lookup: super::EnvLookup<'_>,
) -> Vec<String> {
    let Some(text) = lookup(signal_var)
        .or_else(|_| lookup(OTEL_EXPORTER_OTLP_HEADERS))
        .ok()
    else {
        return Vec::new();
    };
    text.split_terminator(',')
        .map(str::trim)
        .filter_map(|entry| entry.split_once('='))
        .map(|(key, value)| (key.trim(), value.trim()))
        .filter(|(key, value)| !key.is_empty() && !value.is_empty())
        .map(|(key, _)| key.to_owned())
        .collect()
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
/// line to stand apart from `dch::`'s `INFO` — the content target in
/// either case: at `DEBUG` when content is set, and off when it is not,
/// since the prefix alone would otherwise admit its `INFO`, `WARN` and
/// `ERROR` events to a sink that must carry no content.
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
        targets.with_target("dch::content", tracing::level_filters::LevelFilter::OFF)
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

/// Flush the Langfuse exporter and keep its evictions for the close.
///
/// The guard is taken off the handle's slot and typed, flushed on the
/// runtime within `bound` — its flusher is a task on this runtime, and a
/// blocking wrapper would starve it, as the http batcher once was — and its
/// evictions read into `evicted` before it goes, since the guard is the
/// only one that knows them. It comes back as the slot's own box, for the
/// drop off the runtime after the rest: dropped on the runtime thread, it
/// would close the sink and lose whatever still waits. The figures
/// themselves are handed over later, by [`flush_exporters`], once the drop
/// is done: the batches lost are counted as they happen, and the drop's
/// shutdown can lose more. A flush that outlives the bound is said once,
/// as a flush that outlived it is.
#[cfg(feature = "telemetry-langfuse")]
async fn flush_langfuse(
    handle: &TelemetryHandle,
    bound: Duration,
    evicted: &mut Option<u64>,
) -> Option<Box<dyn std::any::Any + Send>> {
    let boxed = handle.take_export_guard()?;
    let guard = match boxed.downcast::<loopctl_langfuse::LangfuseGuard>() {
        Ok(guard) => guard,
        Err(boxed) => return Some(boxed),
    };
    if !guard.flush(bound).await {
        say_failure(
            handle,
            "langfuse",
            &format!("the langfuse exporter did not flush within {bound:?}"),
        );
    }
    *evicted = Some(guard.dropped_events());
    Some(guard)
}

/// The Langfuse exporter's figures for the close, with the losses as they
/// stand now.
///
/// Evictions are the guard's own count, read before its drop; the batches
/// lost to a refusal or an exhausted ladder are dch's, counted by the
/// binary's layer since upstream counts only evictions, and read here —
/// after every exporter's step, so a loss the shutdown booked is in them.
#[cfg(feature = "telemetry-langfuse")]
fn langfuse_figures(evicted: u64, handle: &TelemetryHandle) -> serde_json::Value {
    serde_json::json!({
        "langfuse": {
            "evicted": evicted,
            "batches_lost": handle.langfuse_losses(),
        }
    })
}

/// Say one exporter's failure through the handle, as the sinks' own are.
///
/// One `telemetry.sink` record, `event: "failed"`, `sink` naming the
/// exporter and `error` the words; taken when a sink is left to take it,
/// nothing otherwise.
fn say_failure(handle: &TelemetryHandle, sink: &'static str, failed: &str) {
    let _recorded = handle.record(dch_telemetry::Parts {
        kind: dch_telemetry::Kind::TelemetrySink,
        turn: None,
        call_id: None,
        span: None,
        data: serde_json::json!({ "sink": sink, "event": "failed", "error": failed }),
    });
}

/// Start a thread of the exporters' own, as the OS allows.
///
/// `Builder::spawn`, never `thread::spawn`: the forced exit runs where
/// threads may already be refused, and a panicking spawn there would void
/// the hook's remaining steps — the forced close among them. The refusal
/// is the caller's to turn into a word through the handle.
///
/// # Errors
///
/// The OS's reason when it refuses the thread, with nothing started.
fn start_thread<T: Send + 'static>(
    name: &'static str,
    body: impl FnOnce() -> T + Send + 'static,
) -> std::io::Result<std::thread::JoinHandle<T>> {
    #[cfg(test)]
    if threads_refused() {
        return Err(std::io::Error::other("the pin's refused thread"));
    }
    std::thread::Builder::new()
        .name(name.to_string())
        .spawn(body)
}

/// A Langfuse guard waiting for the thread that drops it.
///
/// Shared between the caller and the thread, so a refused thread leaves the
/// guard held in it rather than dropped where the caller stands.
type GuardSlot = std::sync::Arc<std::sync::Mutex<Option<Box<dyn std::any::Any + Send>>>>;

/// The Langfuse guard on its way off the runtime, dropped by a thread of its own.
///
/// The guard waits in a shared slot until the thread takes it, so a thread
/// the OS refuses leaves it held — never dropped here, where a blocking-
/// pool thread carries the runtime's context and the guard's `Drop` would
/// take it for the runtime thread whose only worker it would park. The
/// answer is the thread, or the refusal with the slot still holding the
/// guard, for the caller to leave to the process's end.
///
/// # Errors
///
/// The refusal, with the slot still holding the guard.
fn langfuse_guard_thread(
    guard: Box<dyn std::any::Any + Send>,
) -> Result<std::thread::JoinHandle<()>, (std::io::Error, GuardSlot)> {
    let slot: GuardSlot = std::sync::Arc::new(std::sync::Mutex::new(Some(guard)));
    let theirs = std::sync::Arc::clone(&slot);
    start_thread("dch-langfuse-drop", move || {
        drop(
            theirs
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .take(),
        );
    })
    .map_err(|error| (error, slot))
}

#[cfg(test)]
thread_local! {
    /// Whether a pin is refusing the exporters' threads.
    ///
    /// Thread-local, so a pin's refusal reaches the threads its own calls
    /// start and no other test's. A flag and not a count: one
    /// [`RefusingThreads`] holder at a time on a thread.
    static THREADS_REFUSED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Whether a thread started here and now is refused.
///
/// [`start_thread`] asks on the thread about to start one, so the answer is
/// the pin's own thread's, never another test's, and it holds for every
/// thread started while the guard lives — not for one alone.
#[cfg(test)]
fn threads_refused() -> bool {
    THREADS_REFUSED.with(std::cell::Cell::get)
}

/// A hold on the pin's refusal of the exporters' threads.
///
/// The refusal lasts exactly as long as this value: its `Drop` clears the
/// flag, so a pin keeps it in a binding to the end of its case — a temporary
/// is dropped at once, and ends the refusal with it. One holder at a time on
/// a thread: the flag is not counted, and a second guard dropping first ends
/// the first's refusal.
#[cfg(test)]
pub(crate) struct RefusingThreads;

#[cfg(test)]
impl Drop for RefusingThreads {
    fn drop(&mut self) {
        THREADS_REFUSED.with(|flag| flag.set(false));
    }
}

/// Refuse every thread the exporters would start, until the guard drops.
///
/// Both of them, wherever this thread calls [`start_thread`] while the guard
/// lives: the OTLP flush's thread and the Langfuse guard's own. No thread is
/// started; the start answers with `the pin's refused thread`, which the
/// exit says as it would the OS's own reason.
#[cfg(test)]
pub(crate) fn refuse_threads() -> RefusingThreads {
    THREADS_REFUSED.with(|flag| flag.set(true));
    RefusingThreads
}

/// Flush the exporters a recorder stands behind, each step within `bound`.
///
/// Three steps, each given the bound of its own and each failure said once
/// under the exporter's own name, so a record never blames one exporter for
/// another's wait. The Langfuse flush goes first and on the runtime: its
/// flusher is a task on this runtime, and a blocking wrapper would starve
/// it, as the http batcher once was. Then the `OpenTelemetry` flush runs
/// off the runtime, in a blocking closure of its own — alone, so a panic
/// in it unwinds nothing of the guard's. Last, the guard — the handle's
/// slot box — is dropped on an ordinary thread, started and joined from a
/// second blocking closure. An ordinary thread, because `Drop` must find no
/// runtime current: a blocking-pool thread carries the runtime's context,
/// and the guard would take that for the runtime thread whose only worker
/// the drop would park — the hazard it warns about — and close without
/// draining. An instance and a collector that both hang cost two bounds,
/// the guard's shutdown a third. A step that outlives the bound is left to
/// finish in the background and its tail may be lost — the exit's code is
/// never the flush's to change. A failure is one `telemetry.sink` record
/// through the handle, `sink` naming the exporter, when a sink is left to
/// take it. The Langfuse figures for the close are handed over last, once
/// every exporter's step is done, and still before the close that follows:
/// read any earlier, a batch the shutdown lost would be missing from them.
pub(crate) async fn flush_exporters(handle: &TelemetryHandle, bound: Duration) {
    #[cfg(feature = "telemetry-langfuse")]
    let mut evicted = None;
    #[cfg(feature = "telemetry-langfuse")]
    let guard = flush_langfuse(handle, bound, &mut evicted).await;
    #[cfg(not(feature = "telemetry-langfuse"))]
    let guard: Option<Box<dyn std::any::Any + Send>> = handle.take_export_guard();
    if let Some(flush) = handle.export_flush() {
        match tokio::time::timeout(bound, tokio::task::spawn_blocking(move || flush(bound))).await {
            Ok(Ok(Ok(()))) => {}
            Ok(Ok(Err(error))) => say_failure(handle, "otlp", &error),
            Ok(Err(error)) => say_failure(
                handle,
                "otlp",
                &format!("the exporter's flush could not run: {error}"),
            ),
            Err(_) => say_failure(
                handle,
                "otlp",
                &format!("the exporter did not flush within {bound:?}"),
            ),
        }
    }
    if let Some(guard) = guard {
        let shutdown = tokio::task::spawn_blocking(move || match langfuse_guard_thread(guard) {
            Ok(worker) => worker
                .join()
                .map_err(|_| "the langfuse exporter's shutdown panicked".to_string()),
            Err((error, held)) => {
                std::mem::forget(held);
                Err(format!(
                    "the langfuse exporter's shutdown could not run: {error}"
                ))
            }
        });
        match tokio::time::timeout(bound, shutdown).await {
            Ok(Ok(Ok(()))) => {}
            Ok(Ok(Err(text))) => say_failure(handle, "langfuse", &text),
            Ok(Err(error)) => say_failure(
                handle,
                "langfuse",
                &format!("the langfuse exporter's shutdown could not run: {error}"),
            ),
            Err(_) => say_failure(
                handle,
                "langfuse",
                &format!("the langfuse exporter's shutdown did not finish within {bound:?}"),
            ),
        }
    }
    #[cfg(feature = "telemetry-langfuse")]
    if let Some(evicted) = evicted {
        handle.set_export_figures(langfuse_figures(evicted, handle));
    }
}

/// Flush the exporters a recorder stands behind, within `bound`, from an
/// exit that cannot await.
///
/// The forced exit's: the `OpenTelemetry` flush runs on a thread of its own
/// and is given the bound, and a flush still running when the bound is
/// spent is left to finish or to end with the process — its tail may be
/// lost, which the forced close says of everything it drains. The Langfuse
/// guard — whatever the handle's slot holds — is not flushed here, its
/// flush needing the runtime this hook may be starving, but dropped on a
/// thread of its own, where its bounded blocking shutdown drains what the
/// runtime still gets to run; the exit never waits for it. A failure is
/// said through the handle when a sink is left to take it: the flush's own
/// error, or a flush that panicked within the bound, said as one that could
/// not run. A thread the OS refuses is the same word for the flush, and
/// leaves the guard to the process's end: the process is leaving, where a
/// drop on the calling thread could park the exit.
pub(crate) fn flush_exporters_sync(handle: &TelemetryHandle, bound: Duration) {
    if let Some(guard) = handle.take_export_guard()
        && let Err((error, held)) = langfuse_guard_thread(guard)
    {
        tracing::debug!(
            target: "dch::telemetry",
            %error,
            "the Langfuse guard's thread could not be started; the guard is left to the process's end"
        );
        std::mem::forget(held);
    }
    let Some(flush) = handle.export_flush() else {
        return;
    };
    let worker = match start_thread("dch-otlp-flush", move || flush(bound)) {
        Ok(worker) => worker,
        Err(error) => {
            say_failure(
                handle,
                "otlp",
                &format!("the exporter's flush could not run: {error}"),
            );
            return;
        }
    };
    let started = std::time::Instant::now();
    while !worker.is_finished() && started.elapsed() < bound {
        std::thread::sleep(Duration::from_millis(5));
    }
    if !worker.is_finished() {
        return;
    }
    match worker.join() {
        Ok(Ok(())) => {}
        Ok(Err(failed)) => say_failure(handle, "otlp", &failed),
        // A flush that panicked within the bound: said as one that could
        // not run, as the awaited path says it, and not swallowed.
        Err(panic) => say_failure(
            handle,
            "otlp",
            &format!(
                "the exporter's flush could not run: {}",
                panic
                    .downcast_ref::<&str>()
                    .map(|text| (*text).to_string())
                    .or_else(|| panic.downcast_ref::<String>().cloned())
                    .unwrap_or_default()
            ),
        ),
    }
}

#[cfg(test)]
pub(crate) mod fixtures {
    //! The flush pins' recorders: a file sink the notices land in.
    use super::*;
    use dch_telemetry::config::FileSinkOptions;
    use dch_telemetry::{Detail, Kind, Parts, Recorder, TelemetryOptions};

    /// A recorder over a file sink in a fresh directory, keyed to a
    /// session, so its own notices land in a file the test can read.
    pub(crate) fn recorder_under(dir: &std::path::Path) -> (TelemetryHandle, std::path::PathBuf) {
        recorder_under_policy(
            dir,
            dch_telemetry::ContentPolicy::with_default_capture(Detail::Full),
        )
    }

    /// A recorder over a file sink at `policy`, as [`recorder_under`] shapes
    /// it otherwise: a pin that needs a class the default set withholds
    /// builds its handle here.
    pub(crate) fn recorder_under_policy(
        dir: &std::path::Path,
        policy: dch_telemetry::ContentPolicy,
    ) -> (TelemetryHandle, std::path::PathBuf) {
        let mut file = FileSinkOptions::new("flush".to_owned());
        file.dir = Some(dir.join("telemetry"));
        let sink = dch_telemetry::FileSink::new(&file, dir).expect("the file sink opens");
        let options = TelemetryOptions {
            policy,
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

    /// The `telemetry.sink` records of `file` that name `sink`, read once
    /// the recorder has shut down and the file is whole.
    pub(crate) fn sink_records_of(
        handle: &TelemetryHandle,
        file: &std::path::Path,
        sink: &str,
    ) -> Vec<serde_json::Value> {
        let _report = handle.shutdown(std::time::Duration::from_secs(5));
        all_sink_records(file)
            .into_iter()
            .filter(|record| record["data"]["sink"] == sink)
            .collect()
    }

    /// Every `telemetry.sink` record of `file`, the recorder already shut
    /// down.
    pub(crate) fn all_sink_records(file: &std::path::Path) -> Vec<serde_json::Value> {
        every_record(file)
            .into_iter()
            .filter(|record| record["kind"] == "telemetry.sink")
            .collect()
    }

    /// Every record of `file`, whatever its kind, as the file holds them.
    pub(crate) fn every_record(file: &std::path::Path) -> Vec<serde_json::Value> {
        let Ok(text) = std::fs::read_to_string(file) else {
            return Vec::new();
        };
        text.lines()
            .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
            .collect()
    }
}

#[cfg(all(test, feature = "telemetry-otel"))]
mod tests {
    use super::fixtures::{recorder_under, sink_records_of};
    use super::*;
    use std::sync::Arc;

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
        let failures = sink_records_of(&handle, &file, "otlp");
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
        let failures = sink_records_of(&handle, &file, "otlp");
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

#[cfg(test)]
mod guard_tests {
    //! The guard's way out, with stand-ins in both slots: the flush, then
    //! the drop, off the runtime — and each failure under its own name.
    use super::fixtures::{all_sink_records, recorder_under, sink_records_of};
    use super::*;
    use std::sync::{Arc, Mutex};

    /// A guard that says where it was dropped — the runtime and the thread
    /// — after `linger` if set.
    struct StandIn {
        log: Arc<Mutex<Vec<String>>>,
        linger: Duration,
    }

    impl Drop for StandIn {
        fn drop(&mut self) {
            std::thread::sleep(self.linger);
            let on_runtime = tokio::runtime::Handle::try_current().is_ok();
            self.log.lock().expect("the log").push(format!(
                "dropped on a runtime: {on_runtime} (thread {:?})",
                std::thread::current().id()
            ));
        }
    }

    /// A recorder over no sink at full detail: a live handle for the slots.
    fn live_handle() -> (TelemetryHandle, Option<std::thread::JoinHandle<()>>) {
        let options = dch_telemetry::TelemetryOptions {
            policy: dch_telemetry::ContentPolicy::with_default_capture(dch_telemetry::Detail::Full),
            ..dch_telemetry::TelemetryOptions::defaults()
        };
        let (handle, join) = dch_telemetry::Recorder::spawn(options, Vec::new(), None);
        (handle, join)
    }

    #[test]
    fn a_thread_the_os_refuses_is_said_and_leaves_the_guard_off_the_calling_thread() {
        // The forced exit's path with every thread refused: the OTLP flush
        // is said through the handle as one that could not run, and the
        // Langfuse guard is left to the process's end — not dropped on the
        // calling thread, which a blocking-pool thread would park — so its
        // drop is logged nowhere.
        let dir = tempfile::tempdir().expect("a config dir");
        let (handle, file) = recorder_under(dir.path());
        let log: Arc<Mutex<Vec<String>>> = Arc::default();
        handle.set_export_flush(Arc::new(move |_bound| Ok(())));
        handle.set_export_guard(Box::new(StandIn {
            log: Arc::clone(&log),
            linger: Duration::ZERO,
        }));
        let refusing = refuse_threads();
        flush_exporters_sync(&handle, Duration::from_millis(200));
        drop(refusing);
        let logged = log.lock().expect("the log");
        assert!(
            logged.is_empty(),
            "the guard is not dropped on the calling thread: {logged:?}"
        );
        drop(logged);
        let failures = sink_records_of(&handle, &file, "otlp");
        assert_eq!(failures.len(), 1, "one record: {failures:?}");
        assert_eq!(
            failures[0]["data"]["error"],
            "the exporter's flush could not run: the pin's refused thread"
        );
    }

    #[tokio::test]
    async fn the_export_flush_awaits_the_langfuse_flush_before_the_drop() {
        // The exit's order, with stand-ins: the Langfuse step first — a
        // stand-in is no Langfuse guard, so it is handed straight back, the
        // real guard's flush being the end-to-end shutdown pin's to prove —
        // then the `OpenTelemetry` flush closure, and the guard's drop after
        // it, on the blocking thread, where no runtime is current. The slot
        // is spent: a second exit finds nothing.
        let (handle, join) = live_handle();
        let log: Arc<Mutex<Vec<String>>> = Arc::default();
        let seen = Arc::clone(&log);
        handle.set_export_flush(Arc::new(move |_bound| {
            seen.lock().expect("the log").push("flushed".to_string());
            Ok(())
        }));
        handle.set_export_guard(Box::new(StandIn {
            log: Arc::clone(&log),
            linger: Duration::ZERO,
        }));
        flush_exporters(&handle, Duration::from_secs(1)).await;
        let log = log.lock().expect("the log").clone();
        assert_eq!(log.len(), 2, "the flush, then the drop: {log:?}");
        assert_eq!(log[0], "flushed", "the flush first: {log:?}");
        assert!(
            log[1].starts_with("dropped on a runtime: false"),
            "then the drop, off the runtime: {log:?}"
        );
        assert!(handle.take_export_guard().is_none(), "the slot is spent");
        let _report = handle.shutdown(Duration::from_secs(5));
        if let Some(join) = join {
            join.join().expect("the recorder exits");
        }
    }

    #[tokio::test]
    async fn a_guard_shutdown_past_its_bound_is_said_as_langfuse_and_never_as_otlp() {
        // No `OpenTelemetry` flush stands, and the guard's drop lingers past
        // the bound: the exit moves on at the bound, the one record names
        // `langfuse` — the step that outlived its share — and none names
        // `otlp`, an exporter that is not there; the drop itself still lands
        // off the runtime, late.
        let dir = tempfile::tempdir().expect("a config dir");
        let (handle, file) = recorder_under(dir.path());
        let log: Arc<Mutex<Vec<String>>> = Arc::default();
        handle.set_export_guard(Box::new(StandIn {
            log: Arc::clone(&log),
            linger: Duration::from_millis(400),
        }));
        let started = std::time::Instant::now();
        flush_exporters(&handle, Duration::from_millis(50)).await;
        assert!(
            started.elapsed() < Duration::from_millis(300),
            "the exit does not wait the drop out: {:?}",
            started.elapsed()
        );
        assert!(
            log.lock().expect("the log").is_empty(),
            "the drop is still running when the exit moves on"
        );
        let _report = handle.shutdown(Duration::from_secs(5));
        let said = all_sink_records(&file);
        assert_eq!(
            said.len(),
            1,
            "one record, for the one step that overran: {said:#?}"
        );
        assert_eq!(
            said[0]["data"]["sink"],
            serde_json::json!("langfuse"),
            "{said:#?}"
        );
        assert!(
            said[0]["data"]["error"]
                .as_str()
                .unwrap_or_default()
                .contains("shutdown did not finish within 50ms"),
            "the drop's wait, said as the langfuse exporter's: {said:#?}"
        );
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while log.lock().expect("the log").is_empty() && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        let log = log.lock().expect("the log").clone();
        assert_eq!(log.len(), 1, "late, and off the runtime: {log:?}");
        assert!(
            log[0].starts_with("dropped on a runtime: false"),
            "late, and off the runtime: {log:?}"
        );
    }

    #[test]
    fn a_panicking_exporter_flush_is_said_by_the_forced_exit_too() {
        // The synchronous path, the forced exit's: the flush closure
        // panics within the bound. Its thread's join answers with the
        // panic, which is said once as `otlp`, a flush that could not run —
        // the awaited path's own wording — and not swallowed as no failure.
        let dir = tempfile::tempdir().expect("a config dir");
        let (handle, file) = recorder_under(dir.path());
        handle.set_export_flush(Arc::new(|_bound| {
            panic!("the exporter's flush panicked");
        }));
        flush_exporters_sync(&handle, Duration::from_secs(1));
        let otlp = sink_records_of(&handle, &file, "otlp");
        assert_eq!(otlp.len(), 1, "the panic, said once: {otlp:#?}");
        assert!(
            otlp[0]["data"]["error"]
                .as_str()
                .unwrap_or_default()
                .contains("could not run"),
            "as a flush that could not run: {otlp:#?}"
        );
        assert!(
            otlp[0]["data"]["error"]
                .as_str()
                .unwrap_or_default()
                .contains("the exporter's flush panicked"),
            "naming the panic's words: {otlp:#?}"
        );
    }

    #[tokio::test]
    async fn a_panicking_exporter_flush_still_drops_the_guard_off_the_runtime() {
        // The `OpenTelemetry` flush closure panics: its failure is said once
        // as `otlp`, and the guard — never inside that closure — still
        // reaches its ordinary thread and drops where no runtime is current.
        let dir = tempfile::tempdir().expect("a config dir");
        let (handle, file) = recorder_under(dir.path());
        let log: Arc<Mutex<Vec<String>>> = Arc::default();
        handle.set_export_flush(Arc::new(|_bound| {
            panic!("the exporter's flush panicked");
        }));
        handle.set_export_guard(Box::new(StandIn {
            log: Arc::clone(&log),
            linger: Duration::ZERO,
        }));
        flush_exporters(&handle, Duration::from_secs(1)).await;
        let log = log.lock().expect("the log").clone();
        assert_eq!(log.len(), 1, "the guard's drop, off the runtime: {log:?}");
        assert!(
            log[0].starts_with("dropped on a runtime: false"),
            "the guard's drop, off the runtime: {log:?}"
        );
        let otlp = sink_records_of(&handle, &file, "otlp");
        assert_eq!(otlp.len(), 1, "the panic, said once: {otlp:#?}");
        assert!(
            otlp[0]["data"]["error"]
                .as_str()
                .unwrap_or_default()
                .contains("could not run"),
            "as a flush that could not run: {otlp:#?}"
        );
        assert!(
            all_sink_records(&file)
                .iter()
                .all(|record| record["data"]["sink"] != "langfuse"),
            "and nothing is laid on the langfuse exporter"
        );
    }

    #[test]
    fn the_forced_exit_drops_the_guard_on_a_thread_of_its_own_without_waiting() {
        // The forced exit's: the guard is taken off the slot and dropped on
        // a thread of its own — not the exit's, which this test's thread
        // stands for — where no runtime is current; the exit does not wait
        // for it, and the slot is spent.
        let dir = tempfile::tempdir().expect("a config dir");
        let (handle, _file) = recorder_under(dir.path());
        let log: Arc<Mutex<Vec<String>>> = Arc::default();
        handle.set_export_guard(Box::new(StandIn {
            log: Arc::clone(&log),
            linger: Duration::from_millis(300),
        }));
        let started = std::time::Instant::now();
        flush_exporters_sync(&handle, Duration::from_millis(50));
        assert!(
            started.elapsed() < Duration::from_millis(250),
            "the exit does not wait the drop out: {:?}",
            started.elapsed()
        );
        assert!(handle.take_export_guard().is_none(), "the slot is spent");
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while log.lock().expect("the log").is_empty() && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        let log = log.lock().expect("the log").clone();
        assert_eq!(log.len(), 1, "dropped once, late: {log:?}");
        assert!(
            log[0].starts_with("dropped on a runtime: false"),
            "where no runtime is current: {log:?}"
        );
        assert!(
            !log[0].contains(&format!("{:?}", std::thread::current().id())),
            "on a thread of its own, not the exit's: {log:?}"
        );
        let _report = handle.shutdown(Duration::from_secs(5));
    }

    #[cfg(feature = "telemetry-langfuse")]
    #[tokio::test]
    async fn the_langfuse_figures_carry_a_loss_booked_after_the_flush() {
        // A loss booked after the Langfuse flush and before the figures
        // are handed over — here from the otlp flush that runs between
        // them, standing in for the shutdown's own booking in the guard's
        // drop — is in the figures the close carries. Before, the figures
        // were read right after the flush, and the close could report
        // nothing lost where a batch was.
        let config = loopctl_langfuse::LangfuseConfig {
            host: "http://127.0.0.1:1".to_owned(),
            ..loopctl_langfuse::LangfuseConfig::default()
        };
        let (_layer, guard) =
            loopctl_langfuse::install(config).expect("a runtime is current in this test");
        let (handle, join) = live_handle();
        handle.set_export_guard(Box::new(guard));
        let bumper = handle.clone();
        handle.set_export_flush(Arc::new(move |_bound| {
            bumper.note_langfuse_loss();
            Ok(())
        }));
        flush_exporters(&handle, Duration::from_secs(2)).await;
        assert_eq!(
            handle.export_figures(),
            Some(serde_json::json!({
                "langfuse": { "evicted": 0, "batches_lost": 1 }
            })),
            "the loss booked after the snapshot is in the figures"
        );
        let _report = handle.shutdown(Duration::from_secs(5));
        if let Some(join) = join {
            join.join().expect("the recorder exits");
        }
    }

    #[cfg(feature = "telemetry-langfuse")]
    #[tokio::test]
    async fn a_langfuse_guard_in_the_slot_is_flushed_on_the_runtime_and_figured() {
        // A real guard, idle: its flush is awaited on this runtime and
        // answers at once, the figures for the close are the handle's —
        // nothing evicted, nothing lost — and the guard is dropped on the
        // blocking thread, where its shutdown finds no runtime to starve.
        let config = loopctl_langfuse::LangfuseConfig {
            host: "http://127.0.0.1:1".to_owned(),
            ..loopctl_langfuse::LangfuseConfig::default()
        };
        let (_layer, guard) =
            loopctl_langfuse::install(config).expect("a runtime is current in this test");
        let (handle, join) = live_handle();
        handle.set_export_guard(Box::new(guard));
        let started = std::time::Instant::now();
        flush_exporters(&handle, Duration::from_secs(2)).await;
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "an idle flusher answers at once: {:?}",
            started.elapsed()
        );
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
        let _report = handle.shutdown(Duration::from_secs(5));
        if let Some(join) = join {
            join.join().expect("the recorder exits");
        }
    }
}
