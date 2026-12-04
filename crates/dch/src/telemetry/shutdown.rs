//! The forced close: the one exit no guard lives to see.

use std::time::Duration;

use dch_telemetry::{Closing, TelemetryHandle};

/// How long the forced close waits for the recorder.
///
/// The process is leaving; the close is written the moment the recorder sees
/// the stop, so the bound covers the drain of whatever else is queued, not
/// the close itself. The exporters are flushed first under half of it, and
/// may lose their tail — the one bound, shared, so a collector that never
/// answers costs the forced exit the bound and its half, not two bounds.
const FORCED_BOUND: Duration = Duration::from_millis(500);

/// The exporters' share of the forced exit's bound.
///
/// Half of it: the recorder's forced close takes the whole of its own
/// after, so the exit's worst case against a collector that never answers
/// is the one bound and its half, not two bounds.
const EXPORTER_BOUND: Duration = Duration::from_millis(250);

/// Close the session as forced out, and stop the recorder within the bound.
///
/// A signal bridge's force hook calls this before it exits the process —
/// the TUI's after it restores the terminal, headless's after it writes its
/// done-file marker: no guard drops on that path, so this is the one place
/// the session's close is written for a second interrupt, in either mode.
/// The recorder writes `session.close` with `exit: "forced"` the moment it
/// sees the stop — ahead of every record not yet dispatched, since the
/// process may not wait — and then drains what it can while the bound
/// lasts. A disabled handle writes nothing and returns at once.
pub(crate) fn forced(handle: &TelemetryHandle) {
    super::export::flush_exporters_sync(handle, EXPORTER_BOUND);
    let _report = handle.shutdown_closing(FORCED_BOUND, Closing::Forced);
}

#[cfg(test)]
mod tests {
    use std::time::Instant;

    use super::*;

    #[test]
    fn the_forced_hook_hands_the_exporter_half_the_bound() {
        // The one bound is shared: the exporter's flush is given half of it
        // and the recorder's forced close the whole of its own, so a
        // collector that never answers costs the exit no more than the
        // bound and its half in all. Read off the bound the flush was called with, not
        // off a clock: the figure is the contract, and a timing would only
        // re-measure the machine.
        let dir = tempfile::tempdir().expect("a tempdir");
        let mut file = dch_telemetry::config::FileSinkOptions::new("forced".to_string());
        file.dir = Some(dir.path().join("telemetry"));
        let sink = dch_telemetry::FileSink::new(&file, dir.path()).expect("the file sink opens");
        let options = dch_telemetry::TelemetryOptions {
            policy: dch_telemetry::ContentPolicy::with_default_capture(dch_telemetry::Detail::Full),
            ..dch_telemetry::TelemetryOptions::defaults()
        };
        let (handle, _join) = dch_telemetry::Recorder::spawn(options, vec![Box::new(sink)], None);
        let seen = std::sync::Arc::new(std::sync::Mutex::new(None));
        let recorder = std::sync::Arc::clone(&seen);
        handle.set_export_flush(std::sync::Arc::new(move |bound| {
            *recorder
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(bound);
            Ok(())
        }));
        assert_eq!(
            EXPORTER_BOUND,
            FORCED_BOUND / 2,
            "the share is half the bound, as the worst case the docs compute from it"
        );
        forced(&handle);
        assert_eq!(
            *seen
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
            Some(EXPORTER_BOUND),
            "the exporter's flush is given its share of the bound: {EXPORTER_BOUND:?} of {FORCED_BOUND:?}"
        );
    }

    #[test]
    fn the_forced_hook_on_a_disabled_handle_returns_at_once() {
        // Nothing runs, so nothing is closed: the disabled report, and no
        // wait for a recorder that does not exist.
        let started = Instant::now();
        forced(&TelemetryHandle::disabled());
        assert!(
            started.elapsed() < FORCED_BOUND,
            "no wait on a disabled handle: {:?}",
            started.elapsed()
        );
    }
}
