//! The flight recorder for dch: the record vocabulary, the recorder thread
//! that scrubs and batches records off the engine's and the UI's threads,
//! the handle producers write through, the tracing relay that lifts the
//! engine's spans and events into records, and the sinks that persist
//! them.
//!
//! Producers call [`TelemetryHandle::record`] and never wait; the recorder
//! thread owns the scrubbing, the capping and the sinks; and with the
//! policy off none of it exists. The crate depends on no other workspace
//! crate.

// Tests assert on internals and fixtures: panicking helpers, `unwrap` and
// `expect` on states the fixture itself built, and docs-free test fns are
// the test canon, so the denied-lint set stands down for the whole crate
// under `cfg(test)` — one justification, in one place, instead of one per
// module.
#![cfg_attr(
    test,
    allow(
        clippy::expect_used,
        clippy::indexing_slicing,
        clippy::missing_errors_doc,
        clippy::missing_panics_doc,
        clippy::panic,
        clippy::unwrap_used,
    )
)]

pub mod config;
mod handle;
pub mod private_file;
pub mod record;
pub mod recorder;
pub mod redact;
pub mod relay;
pub mod sink;
#[cfg(test)]
mod test_support;

pub use config::{Capture, ContentPolicy, Detail, Redaction, SinkOptions, TelemetryOptions};
pub use handle::TelemetryHandle;
pub use record::{Kind, Parts, Record};
pub use recorder::{Recorder, ShutdownReport};
pub use relay::RelayLayer;
pub use sink::file::FileSink;
pub use sink::{Sink, SinkError};
