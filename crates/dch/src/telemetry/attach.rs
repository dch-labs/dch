//! The one place the observer and the tool capture join a runner builder.
//!
//! Both the TUI and the headless mode build their runners through
//! [`dch_loop::Runner::builder`], and both pass the result here: one
//! function, so neither can attach the observer without the capture, or
//! the capture without the observer, or drift in how either is made.

use std::sync::Arc;

use dch_telemetry::{CaptureMiddleware, CaptureStore, TelemetryHandle, TelemetryObserver};

/// How many of the recorder's field caps a captured result may run to
/// before the capture cuts it.
///
/// The recorder caps a record's field at `max_field_bytes` and marks the
/// cut; the capture keeps four times that, so a result between one and
/// four caps reaches the recorder unshortened and is truncated there —
/// with its hash and length — while one over four caps is cut here, and
/// the recorder's marker then describes the cut text, its length and hash
/// alike.
const CAPTURE_CEILING_FACTOR: usize = 4;

/// Add the telemetry observer and the tool capture to `builder`, and
/// loopctl's metrics observer behind the handle as a second observer.
///
/// With a disabled handle the builder comes back untouched: no observer,
/// no middleware, nothing for the engine to call. Otherwise one
/// [`CaptureStore`] is made and shared between the two — the capture
/// fills it around each tool call, the observer takes from it at each
/// tool result — and the capture's ceiling is the handle's own field cap,
/// times [`CAPTURE_CEILING_FACTOR`]. A handle whose recorder was spawned
/// with loopctl's metrics hooked in carries that observer, and it is
/// registered beside the telemetry one, so the engine's callbacks fill the
/// rollup every `metrics.snapshot` carries; a handle without it adds
/// nothing.
pub(crate) fn attach<'a>(
    builder: dch_loop::RunnerBuilder<'a>,
    handle: &TelemetryHandle,
) -> dch_loop::RunnerBuilder<'a> {
    if !handle.is_on() {
        return builder;
    }
    let captures = Arc::new(CaptureStore::new());
    let ceiling = handle
        .max_field_bytes()
        .saturating_mul(CAPTURE_CEILING_FACTOR);
    let observer = TelemetryObserver::new(handle.clone()).with_captures(Arc::clone(&captures));
    let capture = CaptureMiddleware::new(captures, ceiling);
    let builder = builder
        .with_observer(Arc::new(observer) as Arc<dyn loopctl::observer::LoopObserver>)
        .with_middleware(Arc::new(capture) as Arc<dyn loopctl::middleware::ToolMiddleware>);
    match handle.metrics_observer() {
        Some(metrics) => builder.with_observer(metrics as Arc<dyn loopctl::observer::LoopObserver>),
        None => builder,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A builder over the default config, attached to nothing.
    fn builder() -> dch_loop::RunnerBuilder<'static> {
        let config: &'static dch_config::DchConfig =
            Box::leak(Box::new(dch_config::DchConfig::default()));
        dch_loop::Runner::builder(config, std::path::Path::new("."))
    }

    #[test]
    fn both_modes_share_one_observer_builder() {
        // A disabled handle leaves the builder as it came: no observer,
        // no middleware. A live one adds exactly one of each, the
        // middleware under its own name — the same pair whichever mode
        // built the runner, since both come through here.
        let plain = builder();
        let disabled = attach(plain, &TelemetryHandle::disabled());
        assert_eq!(
            disabled.observer_count(),
            0,
            "nothing attached to a disabled handle"
        );
        assert_eq!(
            disabled.middleware_names(),
            Vec::<&str>::new(),
            "no middleware to a disabled handle"
        );

        let options = dch_telemetry::TelemetryOptions {
            policy: dch_telemetry::ContentPolicy::with_default_capture(dch_telemetry::Detail::Full),
            snapshot_secs: 0,
            ..dch_telemetry::TelemetryOptions::defaults()
        };
        let (handle, _join) = dch_telemetry::Recorder::spawn(options, Vec::new(), None);
        assert!(handle.is_on(), "the handle is live, sinks or not");
        let live = attach(builder(), &handle);
        assert_eq!(live.observer_count(), 1, "the observer");
        assert_eq!(
            live.middleware_names(),
            ["telemetry-capture"],
            "the capture, under its own name"
        );
        let _report = handle.shutdown(std::time::Duration::from_secs(1));
    }

    #[test]
    fn a_hooked_handle_adds_loopctls_observer_as_a_second_observer() {
        // A recorder spawned with loopctl's metrics hooked in hands its
        // observer out through the handle, and `attach` registers it beside
        // the telemetry observer: two observers for the engine to call, the
        // capture still the one middleware.
        let options = dch_telemetry::TelemetryOptions {
            policy: dch_telemetry::ContentPolicy::with_default_capture(dch_telemetry::Detail::Full),
            snapshot_secs: 0,
            ..dch_telemetry::TelemetryOptions::defaults()
        };
        let hooks = dch_telemetry::Hooks {
            agent: Some(Arc::new(loopctl::metrics::MetricsObserver::new())),
            registry: Some(Arc::new(loopctl::metrics::MetricsRegistry::default())),
        };
        let (handle, _join) =
            dch_telemetry::Recorder::spawn_with_hooks(options, Vec::new(), None, hooks);
        assert!(
            handle.metrics_observer().is_some(),
            "the handle hands the observer out"
        );
        let live = attach(builder(), &handle);
        assert_eq!(
            live.observer_count(),
            2,
            "the telemetry observer and loopctl's, both registered"
        );
        assert_eq!(
            live.middleware_names(),
            ["telemetry-capture"],
            "the capture is still the one middleware"
        );
        let _report = handle.shutdown(std::time::Duration::from_secs(1));
    }
}
