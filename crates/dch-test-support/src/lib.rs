//! The test harness the dch crates share.
//!
//! A dev-dependency of every crate whose pins read telemetry, and never a
//! product edge: the boundary rules allow it by name, under
//! `[dev-dependencies]` alone. What lives here was once a copy per crate,
//! kept identical by hand; one module ends the mirroring.

#![warn(missing_docs)]
#![cfg_attr(
    test,
    allow(
        clippy::arithmetic_side_effects,
        clippy::cast_possible_wrap,
        clippy::expect_used,
        clippy::field_reassign_with_default,
        clippy::format_collect,
        clippy::indexing_slicing,
        clippy::let_underscore_must_use,
        clippy::map_unwrap_or,
        clippy::missing_errors_doc,
        clippy::missing_panics_doc,
        clippy::must_use_candidate,
        clippy::panic,
        clippy::redundant_closure_for_method_calls,
        clippy::too_many_lines,
        clippy::unwrap_used,
    )
)]

pub mod event_capture;
