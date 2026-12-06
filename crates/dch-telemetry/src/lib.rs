//! The flight recorder for dch: the record vocabulary, the recorder thread
//! that scrubs and batches records off the engine's and the UI's threads,
//! the handle producers write through, the observer that turns the
//! engine's callbacks into records, the tool capture that hands the
//! observer each result's text, the tracing relay that lifts the
//! engine's spans and events into records, the wire tap that turns each
//! provider exchange's bytes into the three wire records, the sinks that
//! persist them, the metrics store that counts the records by kind, the
//! reader that reads a session back for the show and the tail, the
//! private-file rules every telemetry file is created under, the options
//! the OTLP exporter is built from, and the flush an exit hands its bound.
//!
//! Producers call [`TelemetryHandle::record`] and never wait; the recorder
//! thread owns the scrubbing, the capping and the sinks; and with the
//! policy off none of it exists.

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

pub mod capture;
pub mod config;
mod handle;
pub mod metrics;
pub mod observer;
pub mod private_file;
pub mod read;
pub mod record;
pub mod recorder;
pub mod redact;
pub mod relay;
pub mod sink;
#[cfg(test)]
mod test_support;
pub mod wire;

pub use capture::{CaptureMiddleware, CaptureStore, Captured};
pub use config::{
    Capture, ContentPolicy, Detail, MetricsMode, OtlpSinkOptions, Protocol, Redaction, SinkOptions,
    TelemetryOptions,
};
pub use handle::{Closing, ExportFlush, SinkSide, TelemetryHandle, Totals};
pub use metrics::{MetricDescriptor, MetricKind, MetricsSnapshot, MetricsStore, Series};
pub use observer::TelemetryObserver;
pub use record::{Kind, Parts, Record, Recorded};
pub use recorder::{Hooks, Recorder, ShutdownReport, SinkReporter};
pub use relay::RelayLayer;
pub use sink::file::FileSink;
#[cfg(feature = "http-sink")]
pub use sink::http::HttpSink;
pub use sink::{Sink, SinkError};
pub use wire::WireRecorder;
