//! The forced close: the one exit no guard lives to see.

use std::time::Duration;

use dch_telemetry::{Closing, TelemetryHandle};

/// How long the forced close waits for the recorder.
///
/// The process is leaving; the close is written the moment the recorder sees
/// the stop, so the bound covers the drain of whatever else is queued, not
/// the close itself.
const FORCED_BOUND: Duration = Duration::from_millis(500);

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
    let _report = handle.shutdown_closing(FORCED_BOUND, Closing::Forced);
}

#[cfg(test)]
mod tests {
    use std::time::Instant;

    use super::*;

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
