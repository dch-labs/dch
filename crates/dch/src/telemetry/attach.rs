//! The one place the observer and the tool capture join a runner builder,
//! and the gate every wire tap passes through.
//!
//! Both the TUI and the headless mode build their runners through
//! [`dch_loop::Runner::builder`], and both pass the result here: one
//! function, so neither can attach the observer without the capture, or
//! the capture without the observer, or drift in how either is made — nor
//! install the tap on the runner's clients anywhere but here. The title
//! sites' tap is built from the handle through [`wire_tap`] below, the
//! same gate deciding both.

use std::sync::Arc;

use dch_telemetry::{
    Capture, CaptureMiddleware, CaptureStore, TelemetryHandle, TelemetryObserver, WireRecorder,
};
use loopctl::provider::wire::WireTap;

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
/// A handle whose policy captures the `wire` class also puts a
/// [`WireRecorder`] tap on the builder's clients, through [`wire_tap`]; a
/// handle without the class adds none.
///
/// With a disabled handle the builder comes back untouched: no observer,
/// no middleware, no tap, nothing for the engine to call. Otherwise one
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
    let builder = match wire_tap(handle) {
        Some(tap) => builder.with_wire_tap(tap),
        None => builder,
    };
    match handle.metrics_observer() {
        Some(metrics) => builder.with_observer(metrics as Arc<dyn loopctl::observer::LoopObserver>),
        None => builder,
    }
}

/// The wire tap for a handle, when the policy captures the wire class.
///
/// The one gate: a live handle whose policy captures [`Capture::Wire`] gets
/// a [`WireRecorder`] over it, and nothing else does — a disabled handle,
/// or a live one at a detail or a class that withholds the bytes. Called
/// once for the runner's clients by [`attach`] and once at each title site
/// for the title request's client — the headless mode arms its naming call
/// after the runner is built and before the run starts, and neither the
/// builder nor the runner carries the tap out to that site, so the tap is
/// made from the handle where each client is built rather than handed back
/// from [`attach`]. Each client holds exactly one tap, and an exchange is
/// seen by the tap of the client that made it.
pub(crate) fn wire_tap(handle: &TelemetryHandle) -> Option<Arc<dyn WireTap>> {
    if !handle.is_on() || !handle.policy().captures(Capture::Wire) {
        return None;
    }
    Some(Arc::new(WireRecorder::new(handle.clone())))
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
    fn attach_installs_the_tap_only_with_the_wire_class() {
        // The gate: a live handle whose policy captures the wire class at
        // `Full` puts a tap on the builder; a live handle without the class,
        // a handle at `Lifecycle` with it, and the disabled handle put none.
        let live = |detail, wire: bool| {
            let mut policy = dch_telemetry::ContentPolicy::with_default_capture(detail);
            if wire {
                policy.capture.insert(Capture::Wire);
            }
            let options = dch_telemetry::TelemetryOptions {
                policy,
                snapshot_secs: 0,
                ..dch_telemetry::TelemetryOptions::defaults()
            };
            dch_telemetry::Recorder::spawn(options, Vec::new(), None).0
        };
        let full = live(dch_telemetry::Detail::Full, true);
        let unlisted = live(dch_telemetry::Detail::Full, false);
        let shallow = live(dch_telemetry::Detail::Lifecycle, true);
        assert!(
            attach(builder(), &full).has_wire_tap(),
            "the class at full: the builder carries a tap"
        );
        assert!(
            !attach(builder(), &unlisted).has_wire_tap(),
            "without the class: none"
        );
        assert!(
            !attach(builder(), &shallow).has_wire_tap(),
            "the class below full: none"
        );
        assert!(
            !attach(builder(), &TelemetryHandle::disabled()).has_wire_tap(),
            "a disabled handle: none"
        );
        for handle in [&full, &unlisted, &shallow] {
            let _report = handle.shutdown(std::time::Duration::from_secs(5));
        }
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
