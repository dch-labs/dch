//! The flight recorder's place in the binary: the tracing subscriber with
//! its reload slot, the conversion of `[telemetry]` into the recorder's
//! options, and the one call that starts the recorder once the
//! configuration is known.
//!
//! The subscriber is installed before the runtime exists and the
//! configuration is read inside it, so the two halves meet through the
//! slot: `install` fills it with the log layer alone, and `configure`
//! replaces that with the log layer as `json_logs` asks for it and the
//! relay over the recorder — or with nothing, for a run that asked for
//! nothing.

mod configure;
mod install;

pub(crate) use configure::{Instance, configure};
pub(crate) use install::TracingInstall;
pub(crate) use install::install as install_tracing;

/// An install attached to no registry, for the in-process test entries.
///
/// The headless tests run the real pipeline in one process, where the
/// global subscriber is already taken and no environment may be touched;
/// a detached handle lets `configure` run its course without a layer
/// ever reaching a printer.
#[cfg(test)]
pub(crate) fn detached_install() -> TracingInstall {
    TracingInstall::detached(false, None)
}

/// A recorder handle that shuts the recorder down when it drops.
///
/// Dropping the last handle alone only closes the recorder's queue: the
/// thread drains and flushes on its own schedule, and a process that
/// exits first takes the last records with it. The guard makes the
/// drain part of the drop — at most two seconds, after which the
/// recorder is left to finish on its own — so every path out of the
/// scope that kept it lands what was recorded.
pub(crate) struct Recorder(
    /// The handle the guard shuts down on drop; the mode's own clones of
    /// it record through the same recorder.
    pub(crate) dch_telemetry::TelemetryHandle,
);

impl Drop for Recorder {
    fn drop(&mut self) {
        let _report = self.0.shutdown(std::time::Duration::from_secs(2));
    }
}

/// What the tests of the telemetry modules share.
///
/// The capture a test reads `tracing` output through, and the two
/// fixtures that keep captures honest when the binary's tests run at once:
/// a lock over the tests that capture, and a global default for the
/// process that answers every callsite `sometimes`.
#[cfg(test)]
pub(crate) mod test_support {
    /// Held across a test that captures `tracing` output through a
    /// thread-local default subscriber.
    ///
    /// Creating a dispatcher rebuilds the process-wide callsite cache over
    /// every dispatcher still alive, and a subscriber with a level ceiling
    /// answers `never` to the callsites above it: two capture tests with
    /// different ceilings running at once would turn each other's events
    /// off. One at a time, each rebuild sees its own subscriber alone.
    pub(crate) static CAPTURE_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    /// The test process's global default: a subscriber that answers
    /// `sometimes` to every callsite and records nothing.
    ///
    /// A thread with no default of its own dispatches against the global
    /// one, and so does the rebuild of the process-wide callsite cache that
    /// a layer reload triggers on such a thread. The library's own global
    /// answers `never` to everything, which caches the callsites of a test
    /// capturing on another thread as off for the rest of the process; this
    /// one leaves every event to the default of the thread it fires on.
    #[derive(Debug, Default)]
    pub(crate) struct BenignGlobal;

    impl tracing::Subscriber for BenignGlobal {
        fn register_callsite(
            &self,
            _metadata: &'static tracing::Metadata<'static>,
        ) -> tracing::subscriber::Interest {
            tracing::subscriber::Interest::sometimes()
        }

        fn enabled(&self, _metadata: &tracing::Metadata<'_>) -> bool {
            false
        }

        fn new_span(&self, _attributes: &tracing::span::Attributes<'_>) -> tracing::span::Id {
            tracing::span::Id::from_u64(0xDEAD)
        }

        fn record(&self, _id: &tracing::span::Id, _values: &tracing::span::Record<'_>) {}

        fn record_follows_from(&self, _id: &tracing::span::Id, _follows: &tracing::span::Id) {}

        fn event(&self, _event: &tracing::Event<'_>) {}

        fn enter(&self, _id: &tracing::span::Id) {}

        fn exit(&self, _id: &tracing::span::Id) {}
    }

    /// Installs [`BenignGlobal`] as the process's global default, once.
    ///
    /// A test that captures through a thread-local default calls this under
    /// [`CAPTURE_LOCK`], before it installs its own; a later call finds the
    /// global already set and leaves it.
    pub(crate) fn ensure_benign_global() {
        static ONCE: std::sync::Once = std::sync::Once::new();
        ONCE.call_once(|| {
            tracing::subscriber::set_global_default(BenignGlobal).ok();
        });
    }

    /// A shared string the fmt subscriber can write into, read after.
    ///
    /// The capture of one test: a fmt layer built over a clone writes its
    /// lines into the one string behind the `Arc`, and the test reads the
    /// string back once the code under test has returned. Each test builds
    /// its own, so no test reads another's lines.
    #[derive(Clone, Default)]
    pub(crate) struct Buffer(
        /// The lines written so far, behind the lock that every write and
        /// every read takes in turn.
        std::sync::Arc<std::sync::Mutex<String>>,
    );

    impl Buffer {
        /// What was written, for the assertions.
        ///
        /// A clone of the whole string, taken under the lock, so the test
        /// reads what the layer wrote and never half a line.
        pub(crate) fn text(&self) -> String {
            self.0.lock().expect("the buffer").clone()
        }
    }

    impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for Buffer {
        type Writer = BufferWriter<'a>;

        fn make_writer(&'a self) -> Self::Writer {
            BufferWriter(self.0.lock().expect("the buffer"))
        }
    }

    /// One write into the shared buffer, under the lock for its length.
    ///
    /// The `MakeWriter`'s writer: a `MutexGuard` over the string that
    /// implements `Write` by appending, so whatever the fmt layer writes
    /// for one event lands whole and in order.
    pub(crate) struct BufferWriter<'a>(
        /// The lock over the shared string, held until the writer drops.
        ///
        /// Held for the writer's whole life, which is one event's writes:
        /// nothing else writes or reads the string meanwhile.
        std::sync::MutexGuard<'a, String>,
    );

    impl std::io::Write for BufferWriter<'_> {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.push_str(&String::from_utf8_lossy(buf));
            Ok(buf.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::Recorder;

    #[test]
    fn dropping_the_guard_drains_what_was_queued_behind_a_long_flush() {
        // The guard's whole contract: a record no turn or run end would
        // flush, queued behind an interval no session would outlive, is
        // written when the guard drops, and the recorder is stopped — not
        // left for the process exit to kill with the record still in hand.
        let dir = tempfile::tempdir().expect("a config dir");
        let mut file = dch_telemetry::config::FileSinkOptions::new("guard".to_string());
        file.dir = Some(dir.path().join("telemetry"));
        let sink = dch_telemetry::FileSink::new(&file, dir.path()).expect("the file sink opens");
        let options = dch_telemetry::TelemetryOptions {
            policy: dch_telemetry::ContentPolicy::with_default_capture(dch_telemetry::Detail::Full),
            flush_ms: 60_000,
            snapshot_secs: 0,
            ..dch_telemetry::TelemetryOptions::defaults()
        };
        let (handle, _join) = dch_telemetry::Recorder::spawn(options, vec![Box::new(sink)], None);
        let _taken = handle.record(dch_telemetry::Parts {
            kind: dch_telemetry::Kind::ToolCall,
            turn: None,
            call_id: None,
            span: None,
            data: serde_json::json!({}),
        });
        // The relay's clone, held by the subscriber's slot for the process's
        // life: with it alive, dropping the guard closes nothing, and only
        // the shutdown it sends drains the queue.
        let relays_clone = handle.clone();
        std::thread::sleep(std::time::Duration::from_millis(100));
        let guard = Recorder(handle);
        drop(guard);
        let written = everything_under(dir.path());
        drop(relays_clone);
        assert!(
            written.contains("\"tool.call\""),
            "the queued record landed on the guard's drop: {written:?}"
        );
    }

    /// Every byte under `dir`, files and files alone, concatenated.
    fn everything_under(dir: &std::path::Path) -> String {
        let mut out = String::new();
        let mut pending = vec![dir.to_path_buf()];
        while let Some(next) = pending.pop() {
            for entry in std::fs::read_dir(&next)
                .expect("a readable directory")
                .flatten()
            {
                let path = entry.path();
                if path.is_dir() {
                    pending.push(path);
                } else if path.extension().is_some_and(|ext| ext == "jsonl") {
                    out.push_str(&std::fs::read_to_string(&path).expect("the file reads"));
                }
            }
        }
        out
    }
}
