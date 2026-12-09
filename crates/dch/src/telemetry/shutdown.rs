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
    let report = handle.shutdown_closing(FORCED_BOUND, Closing::Forced);
    if handle.is_on() && !report.flushed {
        crate::signals::report_within(
            "dch: the forced close did not finish within its bound; the close record or queued \
             records may be missing",
            crate::signals::LAST_WORD_BOUND,
        );
    }
}

#[cfg(test)]
mod forced_close_tests {
    use super::*;
    #[cfg(unix)]
    use crate::telemetry::test_support::in_a_child_process;

    #[cfg(unix)]
    #[test]
    fn an_incomplete_forced_close_is_said_on_the_terminal_line() {
        // A sink whose finish outlasts the forced bound: the close is not
        // confirmed, and the hook — the only exit no guard sees — says so
        // where the operator reads, before the process leaves.
        let dir = tempfile::tempdir().expect("a config dir");
        let said = dir.path().join("stderr");
        let mut file = dch_telemetry::config::FileSinkOptions::new("slow".to_string());
        file.dir = Some(dir.path().join("telemetry"));
        let sink = dch_telemetry::FileSink::new(&file, dir.path()).expect("the file sink opens");
        let options = dch_telemetry::TelemetryOptions {
            policy: dch_telemetry::ContentPolicy::with_default_capture(dch_telemetry::Detail::Full),
            ..dch_telemetry::TelemetryOptions::defaults()
        };
        let (handle, _join) =
            dch_telemetry::Recorder::spawn(options, vec![Box::new(Stalled(sink))], None);
        let stderr = crate::telemetry::test_support::stderr_to(&said);
        forced(&handle);
        drop(stderr);
        let text = std::fs::read_to_string(&said).expect("the terminal line's file");
        assert!(
            text.contains("did not finish within its bound"),
            "said before the exit: {text}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn the_forced_close_s_own_notice_is_a_last_word_on_a_stderr_nobody_drains() {
        in_a_child_process(
            concat!(
                module_path!(),
                "::the_forced_close_s_own_notice_is_a_last_word_on_a_stderr_nobody_drains"
            ),
            the_forced_close_s_notice_body,
        );
    }

    /// The check itself, run in the child [`in_a_child_process`] starts.
    #[cfg(unix)]
    fn the_forced_close_s_notice_body() {
        // The close does not finish within its bound, and the hook has its
        // word to say — on a stderr nobody reads and nothing more fits
        // into. The word is a last word: handed to a worker and waited for
        // only its bound, so the hook returns and the bridge's exit is
        // reached, while the worker stays on the blocked write. Before,
        // the word was the hook's own synchronous write, and the forced
        // exit it announced was the one that never came.
        let dir = tempfile::tempdir().expect("a config dir");
        let mut file = dch_telemetry::config::FileSinkOptions::new("slow".to_string());
        file.dir = Some(dir.path().join("telemetry"));
        let sink = dch_telemetry::FileSink::new(&file, dir.path()).expect("the file sink opens");
        let options = dch_telemetry::TelemetryOptions {
            policy: dch_telemetry::ContentPolicy::with_default_capture(dch_telemetry::Detail::Full),
            ..dch_telemetry::TelemetryOptions::defaults()
        };
        let (handle, _join) =
            dch_telemetry::Recorder::spawn(options, vec![Box::new(Stalled(sink))], None);
        let blocked = crate::telemetry::test_support::stderr_blocked();
        let started = std::time::Instant::now();
        forced(&handle);
        let took = started.elapsed();
        drop(blocked);
        assert!(
            took < FORCED_BOUND + EXPORTER_BOUND + Duration::from_secs(1),
            "the notice cost the hook its bound and no more, never the reader's silence: {took:?}"
        );
    }

    /// A file sink whose finish stalls past the forced bound, as a stalled
    /// device would have it.
    struct Stalled(dch_telemetry::FileSink);

    impl dch_telemetry::sink::Sink for Stalled {
        fn name(&self) -> &'static str {
            self.0.name()
        }
        fn accepts(&self, kind: dch_telemetry::Kind) -> bool {
            self.0.accepts(kind)
        }
        fn write_batch(
            &mut self,
            records: &[dch_telemetry::Record],
        ) -> Result<(), dch_telemetry::sink::SinkError> {
            self.0.write_batch(records)
        }
        fn flush(&mut self) -> Result<(), dch_telemetry::sink::SinkError> {
            self.0.flush()
        }
        fn rekey(
            &mut self,
            session: Option<uuid::Uuid>,
        ) -> Result<(), dch_telemetry::sink::SinkError> {
            self.0.rekey(session)
        }
        fn finish(&mut self) -> Result<(), dch_telemetry::sink::SinkError> {
            std::thread::sleep(FORCED_BOUND + Duration::from_millis(300));
            self.0.finish()
        }
    }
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
