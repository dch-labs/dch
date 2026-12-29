//! Composition layer wiring `loopctl`, `dch-tools`, and `dch-config` into the `dch` loop.

#![warn(missing_docs)]
// Tests assert on internals and fixtures: panicking helpers,
// `unwrap` and `expect` on states the fixture itself built, and
// docs-free test fns are the test canon, so the denied-lint set
// stands down for the whole crate under `cfg(test)` — one
// justification, in one place, instead of one per module.
#![cfg_attr(
    test,
    allow(
        clippy::arithmetic_side_effects,
        clippy::expect_used,
        clippy::field_reassign_with_default,
        clippy::indexing_slicing,
        clippy::let_underscore_must_use,
        clippy::missing_errors_doc,
        clippy::missing_panics_doc,
        clippy::panic,
        clippy::unwrap_used,
    )
)]

pub mod console_observer;
pub mod context_probe;
pub mod error;
#[cfg(test)]
pub(crate) use dch_test_support::event_capture;
pub mod known_windows;
pub(crate) mod model_events;
pub mod permission;
pub mod project;
pub mod prompt;
pub mod provider;
pub mod question_bridge;
pub mod redaction_guard;
pub mod runner;
mod skills;
pub mod title;
pub(crate) mod todo_nudge;
#[cfg(test)]
mod wire_test_support;
pub(crate) mod write_target_gate;

pub use console_observer::ConsoleObserver;
pub use dch_config::Verbosity;
pub use dch_config::{ApiConfig, ApiType, DchConfigError, TechProfile};
pub use error::RunnerError;
pub use model_events::base_url_host;
pub use permission::MemorySnapshot;
pub use permission::RememberRules;
pub use permission::config_rules;
pub use permission::config_rules_at;
pub use permission::permission_layer;
pub use permission::permission_layer_live;
pub use project::MessageAnalysis;
pub use project::analyze_message;
pub use project::detect_tech_stack;
pub use project::merge_by_language;
pub use project::render_techs;
pub use prompt::build_system_prompt;
pub use prompt::with_context;
pub use prompt::with_role;
pub use provider::DchClient;
pub use provider::create_client;
pub use provider::create_client_with;
pub use provider::create_compactor_client;
pub use provider::create_compactor_client_with;
pub use question_bridge::QuestionPath;
pub use question_bridge::{PromptOption, PromptedQuestion, spawn_question_bridge};
pub use runner::Runner;
pub use runner::RunnerBuilder;
pub use title::NAME_SYSTEM_PROMPT;
pub use title::session_title;
pub use title::session_title_with;
pub use todo_nudge::history_without_nudge;
pub use todo_nudge::is_nudge_wording;
