//! `dch` — a terminal-based agentic coding assistant built on `loopctl`.
//!
//! Run-mode dispatch: a task argument or a piped stdin routes to the
//! single-run headless mode (one task, non-interactive, exit code to the
//! shell); otherwise the interactive TUI session is hosted.
//! `--list-sessions` and the three `--telemetry-*` verbs print and exit
//! before any mode; `--resume` resolves to a control both modes continue
//! from.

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
        clippy::indexing_slicing,
        clippy::let_underscore_must_use,
        clippy::missing_errors_doc,
        clippy::missing_panics_doc,
        clippy::panic,
        clippy::unwrap_used,
    )
)]

mod args;
mod done;
mod headless;
mod messages;
mod resume;
mod session;
mod signals;
mod telemetry;
mod tui;

use std::io::IsTerminal as _;

/// Whether this invocation selects the single-run headless mode.
///
/// A task argument selects the mode and consumes a piped stdin as
/// context, so `ip a | dch "what is my ip"` delivers both; with no
/// task, a stdin that is not a terminal (a pipe or a redirect) does
/// too — so `dch "task"` and `echo "task" | dch` both run headlessly,
/// and only a bare invocation on a terminal launches the TUI.
fn wants_headless(args: &args::Args) -> bool {
    selects_single_run(args.task.as_deref(), std::io::stdin().is_terminal())
}

/// Whether the runtime-failure path may write the done-file marker.
///
/// The normal dispatch serves the print-and-leave verbs before the
/// single-run mode and never writes a marker for them; this bootstrap-time
/// mirror of that ordering keeps `--done-file`'s "ignored outside headless
/// mode" promise true even when the runtime itself fails to construct. A
/// resumed run is served by the mode it resumes into — a task argument or
/// a piped stdin still selects headless, so the marker rules follow the
/// mode, not the resume flag.
pub(crate) fn bootstrap_marker_applies(args: &args::Args, stdin_is_terminal: bool) -> bool {
    prints_and_leaves(args) && selects_single_run(args.task.as_deref(), stdin_is_terminal)
}

/// Whether `args` names no verb that prints and leaves.
///
/// The session listing and the three telemetry verbs — `--telemetry-list`,
/// `--telemetry-show` and `--telemetry-tail` — read what the recorder wrote
/// and exit: they host no TUI and run no single run, so both mode decisions
/// consult this before anything else, and this answers false for each. A
/// piped stdin beside one of them is still not a headless run.
fn prints_and_leaves(args: &args::Args) -> bool {
    args.list_sessions.is_none()
        && args.telemetry_list.is_none()
        && args.telemetry_show.is_none()
        && args.telemetry_tail.is_none()
}

/// The mode decision over the task argument and the stdin kind.
///
/// A present task selects the single-run mode whatever stdin is; with
/// no task, any non-terminal stdin (a pipe or a redirect) selects it,
/// and only a terminal leaves the invocation to the TUI.
fn selects_single_run(task: Option<&str>, stdin_is_terminal: bool) -> bool {
    task.is_some() || !stdin_is_terminal
}

/// Whether this invocation hosts the interactive TUI.
///
/// No print-and-leave verb, and no single run: a task argument or a piped
/// stdin selects headless ([`selects_single_run`]), and a table print
/// leaves as soon as it has printed, so its traces keep the ordinary
/// channel and no log file is made for it.
fn hosts_tui(args: &args::Args, stdin_is_terminal: bool) -> bool {
    prints_and_leaves(args) && !selects_single_run(args.task.as_deref(), stdin_is_terminal)
}

/// How long the exit waits for a clipboard helper still sending.
///
/// Well past a helper's own deadline and grace, so the copy gets its
/// chance in full and the bound only ever binds a helper that hung.
const CLIPBOARD_SETTLE_BOUND: std::time::Duration = std::time::Duration::from_secs(5);

fn main() -> std::process::ExitCode {
    let args = args::parse_args();
    let install = std::sync::Arc::new(telemetry::install_tracing(hosts_tui(
        &args,
        std::io::stdin().is_terminal(),
    )));
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap_or_else(|err| {
            let message = format!("failed to start tokio runtime: {err}");
            if bootstrap_marker_applies(&args, std::io::stdin().is_terminal())
                && let Some(path) = &args.done_file
                && let Err(write_err) =
                    done::write_done_file(path, &done::DoneStatus::failure(message.clone()), None)
            {
                signals::report(&format!(
                    "dch: cannot write the done-file at {}: {write_err}",
                    path.display()
                ));
            }
            signals::report(&format!("dch: {message}"));
            std::process::exit(1);
        });
    let code = runtime.block_on(async move {
        if let Some(limit) = args.list_sessions {
            resume::run_list_sessions(limit);
        }
        if args.telemetry_list.is_some()
            || args.telemetry_show.is_some()
            || args.telemetry_tail.is_some()
        {
            let root = telemetry::show::telemetry_root(args.telemetry_dir.as_deref());
            let options = telemetry::show::ShowOptions {
                kinds: (!args.telemetry_kind.is_empty()).then_some(args.telemetry_kind.clone()),
                full: args.telemetry_full,
            };
            if let Some(limit) = args.telemetry_list {
                telemetry::show::run_list(&root, limit);
            }
            if let Some(session) = &args.telemetry_show {
                telemetry::show::run_show(&root, session, &options);
            }
            if let Some(session) = &args.telemetry_tail {
                telemetry::show::run_tail(&root, session, &options).await;
            }
        }
        let control = resume::resolve_resume(&args);
        if wants_headless(&args) {
            let startup_args = args.clone();
            let startup_mode = headless::capture_marker_mode(args.done_file.as_ref());
            let startup_bridge = signals::install_construction_handler(move || {
                headless::write_startup_done_file(&startup_args, startup_mode.as_ref());
            });
            let code = headless::run_headless(
                &args,
                startup_bridge,
                control,
                std::sync::Arc::clone(&install),
            )
            .await;
            std::process::ExitCode::from(code)
        } else {
            std::process::ExitCode::from(Box::pin(tui::run_tui(&args, control, install)).await)
        }
    });
    // The clipboard helpers still sending — a copy the operator made
    // just before quitting — get to finish first, under a bound; the
    // runtime's background shutdown would let the process leave under
    // them. The exporters' flush has had its own bound already.
    dch_tui::app::copies::settle_copies(CLIPBOARD_SETTLE_BOUND);
    runtime.shutdown_background();
    code
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser as _;

    #[test]
    fn a_task_argument_selects_the_single_run_mode_on_any_stdin() {
        assert!(selects_single_run(Some("t"), true));
        assert!(selects_single_run(Some("t"), false));
    }

    #[test]
    fn a_piped_stdin_selects_the_single_run_mode_without_a_task() {
        assert!(selects_single_run(None, false));
    }

    #[test]
    fn only_a_terminal_stdin_without_a_task_launches_the_tui() {
        assert!(!selects_single_run(None, true));
    }

    #[test]
    fn the_print_and_leave_verbs_neither_host_the_tui_nor_take_the_bootstrap_marker() {
        // Each print-and-leave verb — the session listing and the three
        // telemetry verbs — leaves as soon as it has printed: on a terminal
        // it is not the TUI's host, so its traces keep the ordinary channel
        // and no log file is made for it; and beside a piped stdin, which
        // would otherwise select a single run, it writes no marker — the
        // piped case is the one where the guard decides, so it is the one
        // asserted.
        let id = "98276523-dbf9-4f9a-be98-4a8e9b8b75c0";
        for words in [
            vec!["dch", "--list-sessions"],
            vec!["dch", "--telemetry-list"],
            vec!["dch", "--telemetry-show", id],
            vec!["dch", "--telemetry-tail", "42-7"],
        ] {
            let args = args::Args::try_parse_from(words).expect("the verb parses");
            assert!(
                !hosts_tui(&args, true),
                "on a terminal, a table print is still not the TUI's host: {args:?}"
            );
            assert!(
                !bootstrap_marker_applies(&args, false),
                "a piped stdin does not make a print-and-leave verb a marker-taking run: {args:?}"
            );
        }
    }

    #[test]
    fn session_listings_never_take_the_bootstrap_marker() {
        let list = args::Args::try_parse_from(["dch", "--list-sessions"]).unwrap();
        assert!(!bootstrap_marker_applies(&list, false));
    }

    #[test]
    fn a_resumed_run_takes_the_marker_of_its_mode() {
        let id = uuid::Uuid::new_v4().to_string();
        // A task argument (with or without a resume) is headless and
        // markers.
        let task = args::Args::try_parse_from(["dch", "probe"]).unwrap();
        assert!(bootstrap_marker_applies(&task, true));
        let resumed_task =
            args::Args::try_parse_from(["dch", "probe", "--resume", id.as_str()]).unwrap();
        assert!(
            bootstrap_marker_applies(&resumed_task, true),
            "a resumed headless run ran a task and markers it"
        );
        // A resume into the TUI (terminal stdin, no task) is not
        // headless and does not marker.
        let resumed_tui = args::Args::try_parse_from(["dch", "--resume", id.as_str()]).unwrap();
        assert!(!bootstrap_marker_applies(&resumed_tui, true));
    }

    #[test]
    fn single_run_invocations_take_the_bootstrap_marker() {
        let piped = args::Args::try_parse_from(["dch"]).unwrap();
        assert!(bootstrap_marker_applies(&piped, false));
    }
}
