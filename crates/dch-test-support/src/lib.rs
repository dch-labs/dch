//! The test harness the dch crates share.
//!
//! A dev-dependency of every crate whose pins read telemetry, and never a
//! product edge: the boundary rules allow it by name, under
//! `[dev-dependencies]` alone. What lives here was once a copy per crate,
//! kept identical by hand; one module ends the mirroring.

// The crate is the test canon's own: `unwrap` and `expect` on states the
// fixture itself built, and docs-free test fns, so the denied-lint set
// stands down for the whole crate under `cfg(test)` — one justification, in
// one place, as every crate's root carries it.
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
