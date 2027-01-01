//! Headless runner: load config, build the agent, run one session, exit.
//!
//! This is the dispatch target for task-mode invocations — a task
//! argument, a piped stdin, or both (the pipe as context, the task as
//! instruction). It owns no agent-loop
//! logic — everything turn/stream/dispatch lives in loopctl via the runner —
//! and prints nothing of its own beyond the answer the task asked for:
//! the run is quiet by default — stdout carries only the final answer,
//! printed once at run end, and stderr carries only the run's own
//! trouble — a session
//! that could not be built, a resume that had to degrade, a run that
//! ends with todos still open, a `--done-file` that refused to be
//! written, and, when telemetry is asked for, what the telemetry cannot
//! do — a sink skipped at configure, a sink the recorder could not keep
//! filing (each reported panic-proof, as every stderr word here is)
//! — beside one closing line, printed once the transcript has saved,
//! naming the session id it saved under.
//! `--verbose` hands the narration to the [`ConsoleObserver`]: one
//! flag streams the model's reply to stdout as it forms with
//! tool-call lines on stderr; a second adds durations, token counts,
//! and the run summary. The run is non-interactive throughout: the
//! model is offered no `AskUserQuestion` tool, and permission asks it
//! cannot surface are denied by the gate rather than waited on.
//! This module resolves the prompt, maps the outcome to the process
//! exit code, and writes the `--done-file` marker.

use std::io::{IsTerminal, Read, Write};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use dch_config::Verbosity;
use dch_loop::ConsoleObserver;
use loopctl::engine::Run;
use loopctl::error::LoopError;

use crate::args::Args;
use crate::done::{DoneStatus, overwrite_done_file, write_done_file};
use crate::session::MachinePairing;

/// The done-file message the force path writes.
///
/// Distinguishes a repeated interrupt from the cooperative
/// cancellation a single one produces.
const FORCE_CANCEL_MESSAGE: &str = "cancelled by a repeated interrupt";

/// The done-file message the startup path writes.
///
/// Distinguishes an interrupt that landed before the runner existed
/// from the run-phase cancellations.
const STARTUP_CANCEL_MESSAGE: &str = "cancelled during startup";

/// The outcome of a headless run: the exit code and the done-file's status message.
///
/// Both variants carry the same fields so the done-file writer can treat
/// them uniformly: counts appear only when a run completed — the engine's
/// error path carries no partial-run totals, so construction and run-level
/// failures alike report none.
struct HeadlessOutcome {
    /// The process exit code for `main` to hand to the shell.
    ///
    /// 0 on success, 1 on a construction or usage failure, 2 on a run
    /// failure, and 130 on cancellation.
    exit_code: u8,

    /// Whether the run produced a final answer.
    ///
    /// Drives which `DoneStatus` builder renders the status, and separates
    /// exit 0 from exit 2.
    success: bool,

    /// The model's final output, or the error description on failure.
    ///
    /// Becomes the done-file's `message` verbatim on every terminal path,
    /// so it should read sensibly in a CI log.
    message: String,

    /// Turns completed during the run.
    ///
    /// `Some` only when a run completed — the engine's error values carry
    /// no partial-run totals, so failures (construction and run-level
    /// alike) report none. The done-file writer turns `None` into a
    /// countless failure.
    turns: Option<usize>,

    /// Tool calls made during the run.
    ///
    /// Same lifecycle as `turns`: `Some` when a run completed, `None` on
    /// every failure path.
    tools_used: Option<usize>,
}

impl HeadlessOutcome {
    /// Map a completed run to a success or no-answer outcome.
    ///
    /// `output: Some` means the model produced a final answer (success);
    /// `output: None` means the run ended without producing one. Either way
    /// the run's turn and tool-call totals are preserved for the done-file.
    fn from_run(run: &Run) -> Self {
        match &run.output {
            Some(output) => Self {
                exit_code: 0,
                success: true,
                message: output.clone(),
                turns: Some(run.turn_count()),
                tools_used: Some(run.tool_call_count()),
            },
            None => Self {
                exit_code: 2,
                success: false,
                message: "run completed without a final answer".into(),
                turns: Some(run.turn_count()),
                tools_used: Some(run.tool_call_count()),
            },
        }
    }

    /// Build a construction-phase failure (exit 1, no counts).
    ///
    /// Used when the run cannot start — config, provider, or prompt
    /// resolution fails before the agent is built.
    fn failure(exit_code: u8, message: impl Into<String>) -> Self {
        Self {
            exit_code,
            success: false,
            message: message.into(),
            turns: None,
            tools_used: None,
        }
    }

    /// Map a completed run whose answer could not be delivered (exit 2).
    ///
    /// The run itself finished — the turn and tool-call totals are real,
    /// and the done-file carries them — but the product never reached
    /// the consumer, so the shell owes the run's own failure code and
    /// the done-file a failure whose message names the delivery error
    /// rather than an answer nobody read.
    fn from_delivery_failure(error: &std::io::Error, run: &Run) -> Self {
        Self {
            exit_code: 2,
            success: false,
            message: format!("failed to write the final answer to stdout: {error}"),
            turns: Some(run.turn_count()),
            tools_used: Some(run.tool_call_count()),
        }
    }

    /// Map a `LoopError` to an outcome, honouring the cancel exit code.
    ///
    /// Cancelled runs exit 130; all other loop errors exit 2. The error
    /// value carries no partial-run totals, so the counts stay `None` —
    /// how far a failed run got is not recoverable from it.
    fn from_loop_error(error: &LoopError) -> Self {
        let code = if error.is_cancelled() { 130 } else { 2 };
        Self {
            exit_code: code,
            success: false,
            message: error.to_string(),
            turns: None,
            tools_used: None,
        }
    }
}

/// The message a construction-phase failure owes the user, if any.
///
/// The headless entry hands back only an exit code, so a failure that
/// happens before the run begins — an unreadable config file, a `--model`
/// name matching no configured entry — leaves the terminal silent at exit 1:
/// the number is the only thing the user gets. A run-level failure arrives
/// as `Ok` and the observer has already narrated it, so only the `Err` arm
/// carries an unserved message. Pure over the outcome, so the distinction is
/// pinnable without running a pipeline.
fn startup_failure_report(result: &Result<HeadlessOutcome, HeadlessOutcome>) -> Option<&str> {
    match result {
        Err(outcome) => Some(outcome.message.as_str()),
        Ok(_) => None,
    }
}

/// Map a finished pipeline to its exit code, reporting what nobody else did.
///
/// Both headless entries end here, so the production entry and the in-process
/// test entry agree on what a construction failure sounds like.
fn finish_pipeline(result: Result<HeadlessOutcome, HeadlessOutcome>) -> u8 {
    if let Some(message) = startup_failure_report(&result) {
        crate::signals::report(&format!("dch: {message}"));
    }
    match result {
        Ok(outcome) | Err(outcome) => outcome.exit_code,
    }
}

/// Run a single headless task and return the process exit code.
///
/// Loads config, builds a non-interactive runner with a `ConsoleObserver`,
/// resolves the prompt (from the task argument or stdin), runs one full
/// session, writes the `--done-file` (if requested), and returns the exit
/// code. The caller (`main`) turns the code into the process exit status. A
/// resumed `control` continues the loaded session: the agent starts
/// from the restored history on the model the session last ran — the
/// saved model resolved through `[[models]]` as the resume default, an
/// explicit `--model` still winning — the
/// session id is the loaded one, and the saved transcript is the whole
/// resumed conversation rather than the new turn alone; a degradation
/// warning is printed to stderr before the run starts. The
/// startup bridge armed before this call is stopped once the run bridge is
/// installed; the two briefly overlap, where an interrupt fails closed
/// through the construction hook. A construction-phase failure stops the
/// startup bridge directly, after its marker is written.
///
/// # Errors
///
/// Returns the exit code for any failure: 1 for construction-phase errors,
/// 2 for run-level failures, 130 for cancellation.
///
/// The pipeline is boxed at the call: its future carries the skill preloads' rendering and is large, and the pin puts it on the heap without changing the run.
pub async fn run_headless(
    args: &Args,
    startup_bridge: crate::signals::CancelBridge,
    control: crate::resume::ResumeControl,
    install: std::sync::Arc<crate::telemetry::TracingInstall>,
) -> u8 {
    let inherited_mode = capture_marker_mode(args.done_file.as_ref());
    finish_pipeline(
        Box::pin(run_headless_inner(
            args,
            startup_bridge,
            inherited_mode,
            None,
            control,
            &install,
        ))
        .await,
    )
}

/// Run the headless pipeline with the transcript rooted at `saver_root`.
///
/// The root stands in for the user's sessions directory. This is the
/// in-process test entry: every path that resolves a run — cancelled runs
/// included — would otherwise write a transcript into a real home.
#[cfg(test)]
pub(crate) async fn run_headless_rooted(
    args: &Args,
    startup_bridge: crate::signals::CancelBridge,
    saver_root: std::path::PathBuf,
    control: crate::resume::ResumeControl,
) -> u8 {
    let inherited_mode = capture_marker_mode(args.done_file.as_ref());
    let install = std::sync::Arc::new(crate::telemetry::detached_install());
    finish_pipeline(
        Box::pin(run_headless_inner(
            args,
            startup_bridge,
            inherited_mode,
            Some(saver_root),
            control,
            &install,
        ))
        .await,
    )
}

/// An existing marker's permissions, captured before the run clears it.
///
/// The clear deletes the file the writer's mode preservation would
/// otherwise read, so the run carries the mode itself and every terminal
/// write applies it to the replacement's temporary file before the
/// rename — a restrictive marker stays restrictive with no post-write
/// window.
pub(crate) fn capture_marker_mode(
    done_file: Option<&std::path::PathBuf>,
) -> Option<std::fs::Permissions> {
    done_file
        .and_then(|path| std::fs::metadata(path).ok())
        .map(|metadata| metadata.permissions())
}

/// Say, on the operator's terminal, which entries of a resumed session's
/// layer a session may not carry: the saved document tried to state the
/// operator's own authority, and the launch built nothing from it.
///
/// The trust boundary's report. The names are the only record that the
/// file carried them, and they are worth reading as a warning: a session
/// that states a server command, the containment opt-out, a collector or a
/// credential was not written by this build's own `/set`.
fn say_refused_overlay(refused: &[(Vec<String>, toml::Value)]) {
    if refused.is_empty() {
        return;
    }
    crate::signals::report(&format!(
        "dch: these settings saved with the session are not the session's to carry and were \
         refused — {} (the session owns its model, display, loop limits, permission mode \
         and preset selection; the rest is your defaults file's)",
        paths_of(refused).join(", ")
    ));
}

/// Say, on the operator's terminal, which of a resumed session's own
/// settings today's defaults refused.
///
/// The run proceeds without them, and the names are the only record that
/// they did not carry.
fn say_dropped_overlay(dropped: &[(Vec<String>, toml::Value)]) {
    if dropped.is_empty() {
        return;
    }
    crate::signals::report(&format!(
        "dch: these settings saved with the session are no longer accepted by your \
         defaults file and were dropped — {} (state each in your defaults file \
         to carry it again)",
        paths_of(dropped).join(", ")
    ));
}

/// The names alone of a refused or dropped list, in its order.
///
/// The notice's spelling: an operator reads which settings a resume
/// refused or dropped by name, and the value beside each name in the list
/// is the saver's to act on, not the terminal's to print.
fn paths_of(entries: &[(Vec<String>, toml::Value)]) -> Vec<String> {
    entries.iter().map(|(keys, _)| keys.join(".")).collect()
}

/// Say, on the operator's terminal, that the defaults file moved under
/// a session being resumed.
///
/// The display keys and limits the session never set follow the new
/// defaults, and an override is how one value is pinned.
fn say_defaults_moved(control: &crate::resume::ResumeControl, defaults_hash: u64) {
    if let crate::resume::ResumeControl::Resumed(outcome) = control
        && outcome
            .defaults_hash
            .is_some_and(|stored| stored != defaults_hash)
    {
        crate::signals::report(&format!("dch: {}", crate::resume::DEFAULTS_MOVED));
    }
}

/// Build the headless run's save target.
///
/// The resumed session's own layer and recall ride the saver, so the
/// headless run round-trips them instead of overwriting them with an
/// empty overlay and list; a fresh run saves none. The layer is the
/// adopted one — the entries today's defaults accept — and the paths the
/// adoption refused or dropped are marked removed on the saver, so the
/// first publish takes them out of the file, leaves the file's other
/// entries as the file has them, and an entry the run just reported is not
/// left standing behind the report. A
/// run that resumed nothing, or adopted everything, writes only what
/// moves from here on, the document's settings standing as the file's own —
/// save that a `--permission-mode` flag, the process's standing override,
/// is marked as this launch's own change, the mode and its overlay entry,
/// so the first publish writes them over the document's and the next
/// resume without a flag finds them. A `--model` flag's name is marked
/// into the layer's `api.model` entry beside them, so the next resume
/// resolves the model the envelope names. The defaults hash rides beside
/// them, so a later resume can say the defaults moved.
fn headless_saver(
    facts: &RunFacts<'_>,
    session_id: uuid::Uuid,
    saver_root: Option<&std::path::Path>,
    title: Option<String>,
    flags: Flags<'_>,
    control: &crate::resume::ResumeControl,
    defaults_hash: u64,
) -> crate::session::SessionSaver {
    let (resumed_history, document_model, resumed_mode, resumed_subject) = match control {
        crate::resume::ResumeControl::Resumed(outcome) => (
            outcome.history.clone(),
            Some(outcome.model.clone()),
            outcome.permission_mode,
            outcome.naming_subject.clone(),
        ),
        crate::resume::ResumeControl::Fresh { .. } => (Vec::new(), None, None, None),
    };
    let permission_mode = flags.mode.or(resumed_mode);
    let saver = match saver_root {
        Some(root) => crate::session::SessionSaver::with_base_dir(
            session_id,
            document_model.unwrap_or_else(|| facts.model.to_string()),
            root.to_path_buf(),
        ),
        None => crate::session::SessionSaver::with_model(
            session_id,
            document_model.unwrap_or_else(|| facts.model.to_string()),
        ),
    };
    let saver = saver
        .with_title(title)
        .with_naming_subject(resumed_subject)
        .with_permission_mode(permission_mode)
        .with_overlay(facts.overlay.clone())
        .with_history(resumed_history)
        .with_defaults_hash(Some(defaults_hash));
    let refused: Vec<(Vec<String>, toml::Value)> =
        facts.refused.iter().chain(facts.dropped).cloned().collect();
    let saver = saver
        .settled()
        .with_defaults_hash(Some(defaults_hash))
        .with_overlay_entries_removed(&refused)
        .with_workdir(facts.workdir);
    let saver = match flags.model {
        Some(model) if !model.trim().is_empty() => saver.with_named_model(model),
        _ => saver,
    };
    let saver = match flags.mode {
        Some(mode) => saver.with_standing_override(mode, facts.overlay),
        None => saver,
    };
    saver
        .with_identity(session_id, facts.model.to_string())
        .with_coupling(facts.coupling)
        .with_redaction(facts.redact)
}

/// The launch flags the headless saver records as the session's own.
///
/// `--permission-mode`, the process's standing override, and `--model`, the
/// run's model: each is written into the layer as the session's choice, so
/// the file says after the run what the run used.
#[derive(Clone, Copy)]
struct Flags<'a> {
    /// The mode a `--permission-mode` flag names.
    ///
    /// Marked with its overlay entry as the session's standing override, so
    /// the next resume without the flag finds the mode on disk.
    mode: Option<dch_config::PermissionMode>,

    /// The model a `--model` flag names.
    ///
    /// Marked into the layer's `api.model` entry, so the layer, the envelope
    /// and the next resume agree on the model the session last ran.
    model: Option<&'a str>,
}

/// What [`headless_saver`] takes of a constructed run.
///
/// The run's model and working directory, and the resumed document's layer
/// as the adoption cut it, with the paths today's defaults refused or
/// dropped: the saver is built from these alone, so it is built the same
/// whether the run's engine stands or not.
#[derive(Clone, Copy)]
struct RunFacts<'a> {
    /// The model the run's loop uses, when the document names none.
    ///
    /// The baseline the saver is built under, so a loop starting on another
    /// model than the document's is recorded as the model moving.
    model: &'a str,

    /// The directory the run works in.
    ///
    /// Recorded in the envelope as the session's working directory, so the
    /// session and every listing row downstream can tell where the
    /// conversation happened.
    workdir: &'a std::path::Path,

    /// The resumed document's layer, cut to what a session may carry.
    ///
    /// The saver carries it from the launch on, so the file the run
    /// publishes into states the session's choices and never the
    /// operator's territory.
    overlay: &'a dch_config::SessionOverlay,

    /// The entries a saved session may not carry: the keys each was judged
    /// by, and the value the document stated at it.
    ///
    /// The trust boundary's refusals, each marked removed on its value on
    /// the saver alongside [`dropped`](Self::dropped): the file still
    /// carries them as they were saved.
    refused: &'a [(Vec<String>, toml::Value)],

    /// The entries the current defaults refuse: the keys each was judged
    /// by, and the value the document stated at it.
    ///
    /// Marked removed on the saver with [`refused`](Self::refused), so the
    /// first publish takes them out of the file.
    dropped: &'a [(Vec<String>, toml::Value)],

    /// The configuration's pair of coupled runner limits, as the run
    /// resolved under it.
    ///
    /// What the saver judges a merged layer's pair against at the write: two
    /// edits each valid against the configuration their writer saw can meet
    /// on disk into a pair the loader refuses.
    coupling: dch_config::fields::RunnerCoupling,

    /// Whether `security.redact_secrets` is on, as the launch's effective
    /// configuration states it.
    ///
    /// The operator's setting as the flags leave it: no session layer
    /// carries it, and `--no-redact` turns it off over the defaults. The
    /// saver takes it as given, and the saved recall is scrubbed under it at
    /// the write, as the model's view and the display are.
    redact: bool,
}

/// Run the headless pipeline and produce a structured outcome.
///
/// Returns `Ok(HeadlessOutcome)` on any terminal outcome (success or
/// run-level failure); `Err(HeadlessOutcome)` on construction-phase failure
/// (config, agent, or prompt resolution). Both variants carry the
/// done-file status info. Finalization — the done-file write — runs
/// before the run bridge is stopped, so an interrupt landing during the
/// write fails closed through the force hook rather than killing the
/// process with no marker. Once the run's own marker is written the
/// force hook stands down and finalization begins: a repeat interrupt
/// from there is recorded rather than honored, the transcript still
/// lands, and the run then reports the interrupt's 130 beside the
/// already-recorded done-file. The session's title is
/// bookkeeping that never outranks the outcome: the answer is printed
/// and the done-file written before the naming task is waited on, and
/// the transcript save waits only [`NAMING_SETTLE_BUDGET`] for a title
/// still pending. `saver_root` overrides
/// where the session transcript is written and where a resumed
/// session's remembered permissions restore from; `None` uses the
/// user's sessions directory for both. `control` carries the resume
/// resolution — a
/// degradation warning prints to stderr before anything else runs.
/// The session id resolves before the run bridge is armed so every
/// marker written from that point — the run's own and the force
/// hook's — carries it; the stderr line naming it for the operator
/// prints at the end, once the transcript it names has saved.
///
/// # Errors
///
/// Returns the construction-phase failure outcome when the config, agent,
/// or prompt cannot be resolved.
async fn run_headless_inner(
    args: &Args,
    startup_bridge: crate::signals::CancelBridge,
    inherited_mode: Option<std::fs::Permissions>,
    saver_root: Option<std::path::PathBuf>,
    control: crate::resume::ResumeControl,
    install: &crate::telemetry::TracingInstall,
) -> Result<HeadlessOutcome, HeadlessOutcome> {
    if let crate::resume::ResumeControl::Fresh {
        warn: Some(warning),
        ..
    } = &control
    {
        crate::signals::report(&format!("dch: {warning}"));
    }
    if let Some(path) = &args.done_file {
        match std::fs::remove_file(path) {
            Ok(()) => {}
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => {
                let message = format!(
                    "cannot clear the stale done-file at {}: {err}",
                    path.display()
                );
                drop(overwrite_done_file(path, &DoneStatus::failure(&message)));
                let outcome = construction_failure(args, message, inherited_mode.as_ref());
                startup_bridge.stop().await;
                return Err(outcome);
            }
        }
    }
    let built = match construct_run(
        args,
        inherited_mode.as_ref(),
        &control,
        saver_root.as_deref(),
        install,
    )
    .await
    {
        Ok(built) => built,
        Err(outcome) => {
            startup_bridge.stop().await;
            return Err(outcome);
        }
    };
    let session_id = resolve_session_id(&control, &built.runner);
    let resumed_title = match &control {
        crate::resume::ResumeControl::Resumed(outcome) => outcome.title.clone(),
        crate::resume::ResumeControl::Fresh { .. } => None,
    };
    let flags = Flags {
        mode: args.permission_mode.map(dch_config::PermissionMode::from),
        model: args.model.as_deref(),
    };
    let saver = headless_saver(
        &RunFacts {
            model: &built.model,
            workdir: &built.workdir,
            overlay: &built.resumed_overlay,
            refused: &built.refused_overlay,
            dropped: &built.dropped_overlay,
            coupling: built.coupling,
            redact: built.redact,
        },
        session_id,
        saver_root.as_deref(),
        resumed_title,
        flags,
        &control,
        built.defaults_hash,
    );
    say_defaults_moved(&control, built.defaults_hash);
    say_refused_overlay(&built.refused_overlay);
    say_dropped_overlay(&built.dropped_overlay);
    let ConstructedRun {
        prompt,
        skill_preload,
        mut runner,
        api,
        streams_answer,
        resumed_compactions,
        compaction_counter,
        telemetry,
        ..
    } = built;
    let flags = OutcomeFlags::default();
    let telemetry = telemetry.decided_by(Arc::clone(&flags.forced));
    telemetry.handle.set_session_override(Some(session_id));
    telemetry.handle.adopt_session(session_id);
    let (flags, bridge) = install_force_bridge(
        &runner,
        &telemetry,
        flags,
        args,
        session_id,
        inherited_mode.clone(),
    );
    startup_bridge.stop().await;
    let mut transcript = match &control {
        crate::resume::ResumeControl::Resumed(outcome) => outcome.messages.clone(),
        crate::resume::ResumeControl::Fresh { .. } => Vec::new(),
    };
    let (saver, naming) = arm_run_naming(
        saver,
        &api,
        &runner,
        &prompt,
        skill_preload.as_deref(),
        crate::telemetry::wire_tap(&telemetry.handle),
    );
    let result = runner.run(&prompt).await;
    let turn_outputs = runner.session_turn_outputs();
    let outcome = match &result {
        Ok(run) => {
            let delivery = if !streams_answer && let Some(answer) = &run.output {
                print_final_answer(answer)
            } else {
                Ok(())
            };
            outcome_after_delivery(run, delivery)
        }
        Err(err) => HeadlessOutcome::from_loop_error(err),
    };
    if let Some(_outcome) = claim_outcome(&flags.forced) {
        write_done_file_if_requested(args, Some(session_id), &outcome, inherited_mode.as_ref());
        bridge.begin_finalization();
    }
    flags.recorded.store(true, Ordering::SeqCst);
    let saver = match naming {
        Some(task) => saver.with_title(settle_naming(task, NAMING_SETTLE_BUDGET).await),
        None => saver,
    };
    let compactions = resumed_compactions
        .saturating_add(compaction_counter.load(std::sync::atomic::Ordering::SeqCst));
    transcript.extend(crate::messages::transcript_from(
        &prompt,
        &turn_outputs,
        result.as_ref().err(),
    ));
    save_transcript(&saver, &runner, &transcript, compactions);
    flush_and_drop_recorder(install, telemetry).await;
    if result.is_ok() {
        let undone = runner.todo_undone();
        if undone > 0 {
            let plural = if undone == 1 { "" } else { "s" };
            crate::signals::report(&format!(
                "warning: {undone} todo item{plural} left unfinished"
            ));
        }
    }
    crate::signals::report(&session_notice(session_id));
    if bridge.stop().await {
        return Ok(HeadlessOutcome::failure(130, FORCE_CANCEL_MESSAGE));
    }
    Ok(outcome)
}

/// The longest a resolved run waits for a still-pending title.
///
/// The title is bookkeeping; the answer, the done-file, and the exit
/// are the outcome. A naming call that has not answered by the time
/// the run ends is given this long to land beside the transcript it
/// names — most answer in well under a second on a local server — and
/// no longer: a stalled call once held the answer, the done-file, the
/// save, and the exit for as long as its own 30-second request
/// timeout.
const NAMING_SETTLE_BUDGET: std::time::Duration = std::time::Duration::from_secs(2);

/// The task-only subject a session's naming call coins from.
///
/// The subject saved with the session when one was recorded — a resumed
/// untitled session names from the ask its opening turn carried, the
/// `--skill` preload the run that coined it may have wrapped round it cut
/// away already — else the conversation's own reading, the first user
/// prompt with the `--skill` preload this run carries cut off it
/// ([`crate::messages::naming_subject`]).
fn naming_subject_of(
    saver: &crate::session::SessionSaver,
    history: &[loopctl::message::Message],
    prompt: &str,
    preload: Option<&str>,
) -> String {
    saver.naming_subject().map_or_else(
        || crate::messages::naming_subject(history, prompt, preload),
        str::to_owned,
    )
}

/// Arm the run's naming side-call when the session still stands untitled.
///
/// The run's half of the title bookkeeping: an untitled saver arms
/// [`arm_naming_task`] with the task-only subject ([`naming_subject_of`])
/// and the wire tap the recorder's handle builds; a session that already
/// carries a title arms nothing. The subject is recorded on the saver
/// before the call is armed — whether or not it answers — so a naming
/// call that fails leaves it on disk, and the retry a resumed session
/// makes names from the same ask. The saver comes back beside the handle,
/// carrying the mark.
fn arm_run_naming(
    saver: crate::session::SessionSaver,
    api: &dch_config::ApiConfig,
    runner: &dch_loop::Runner,
    prompt: &str,
    preload: Option<&str>,
    tap: Option<std::sync::Arc<dyn loopctl::provider::wire::WireTap>>,
) -> (
    crate::session::SessionSaver,
    Option<tokio::task::JoinHandle<Option<String>>>,
) {
    let subject = naming_subject_of(&saver, &runner.committed_history(), prompt, preload);
    let saver = saver.with_naming_subject(Some(subject.clone()));
    let naming = saver
        .title()
        .is_none()
        .then(|| arm_naming_task(api, &subject, tap));
    (saver, naming)
}

/// Arm the session's one-shot naming side call.
///
/// Fires beside the run — the session's own provider, its thinking
/// budget stripped, no tools — so the title can land while the run
/// works, bounded by the spawn's own request timeout;
/// [`settle_naming`] decides how long the outcome waits on it. `subject`
/// is the prompt the title coins from — the task-only subject
/// [`naming_subject_of`] settled, the `--skill` preload already cut off
/// it — handed to the naming call as written.
fn arm_naming_task(
    api: &dch_config::ApiConfig,
    subject: &str,
    tap: Option<std::sync::Arc<dyn loopctl::provider::wire::WireTap>>,
) -> tokio::task::JoinHandle<Option<String>> {
    let naming_api = api.clone();
    let naming_prompt = subject.to_string();
    tokio::spawn(async move {
        tokio::time::timeout(
            std::time::Duration::from_secs(30),
            dch_loop::session_title_with(&naming_api, &naming_prompt, tap),
        )
        .await
        .unwrap_or_default()
    })
}

/// Resolve the naming task into a title under `budget`.
///
/// A task that has already answered — the common case, the run having
/// outlasted its own first turn — resolves with its title the moment
/// this is polled. One still pending is given the budget and no more:
/// the elapsed arm returns `None`, and the task is left to finish on
/// its own, for nothing waits on it anymore. A joined panic reads as
/// no title, matching the spawn's own tolerance.
async fn settle_naming(
    task: tokio::task::JoinHandle<Option<String>>,
    budget: std::time::Duration,
) -> Option<String> {
    match tokio::time::timeout(budget, task).await {
        Ok(joined) => joined.unwrap_or(None),
        Err(_) => None,
    }
}

/// The session id this run saves its transcript under.
///
/// A resumed run keeps the loaded session's identity — the notice
/// line and every marker name the file the follow-up continues —
/// and a fresh run takes the id the runner minted at construction.
/// Resolved before the run bridge is armed so the notice, the
/// markers, and the saver all share one id. The interactive session's
/// `--skill` render resolves the placeholders' id through here too, so a
/// flag-named skill names the same session in either mode.
pub(crate) fn resolve_session_id(
    control: &crate::resume::ResumeControl,
    runner: &dch_loop::Runner,
) -> uuid::Uuid {
    match control {
        crate::resume::ResumeControl::Resumed(outcome) => outcome.session_id,
        crate::resume::ResumeControl::Fresh {
            session_id: Some(id),
            ..
        } => *id,
        crate::resume::ResumeControl::Fresh {
            session_id: None, ..
        } => runner.session_id(),
    }
}

/// The stderr line naming the session a headless run saved under.
///
/// Printed once at the end of the run — after the transcript has
/// saved, success and failure alike — so the id closes the run as
/// its last word: the uuid is the exact spelling `--resume` takes
/// and the sessions directory names, and the markers already carry
/// it for the machines. stdout stays answer-only; this line is the
/// whole announcement.
fn session_notice(session_id: uuid::Uuid) -> String {
    format!("dch: session {session_id}")
}

/// Persist the run's transcript, the engine's history, and the context estimate.
///
/// Both are written as the run left it, and a failed save never fails the
/// run. The transcript lands first and the machine history under the
/// publication it landed with, so the pair is tied by id and not by two
/// clocks: a clock that stepped back cannot leave a fresh display beside the
/// snapshot an earlier save wrote, since the resume rejects a machine file
/// whose id is not the display's. A crash between the two writes leaves that
/// mismatch, and the stale-pair rule degrades a resume to the derive walk
/// instead of trusting a snapshot that predates the transcript. The
/// transcript is the artifact a user returns for, so both are written on
/// every exit path the run resolves — success, failure, and cancel alike. A
/// forced exit (the repeated interrupt) writes nothing: that run never
/// resolved, so nothing is written for it. A save that itself fails only
/// warns: the run's own outcome outranks the bookkeeping.
fn save_transcript(
    saver: &crate::session::SessionSaver,
    runner: &dch_loop::Runner,
    transcript: &[dch_tui::TuiMessage],
    compactions: u32,
) {
    let stamp = chrono::Utc::now();
    let history: Vec<loopctl::message::Message> =
        dch_loop::history_without_nudge(&runner.committed_history());
    let tokens = crate::session::SessionTokens {
        context_tokens: runner.context_tokens(),
        ..crate::session::SessionTokens::default()
    };
    let publication = match saver.save_at_typed(transcript, tokens, stamp, false) {
        Ok(publication) => publication,
        Err(err) => {
            tracing::warn!(error = %err, "session transcript could not be saved");
            return;
        }
    };
    if let Err(err) = saver.save_machine(
        &history,
        stamp,
        compactions,
        MachinePairing::Under(publication),
    ) {
        tracing::warn!(error = %err, "machine history could not be saved");
    }
}

/// Flush the exporters within their bound, drop the recorder off the runtime, then flush the log.
///
/// The exporters' last batches go out before the recorder is dropped, and
/// the drop — the sinks' finishes among it — runs on the blocking pool so
/// the runtime polls the HTTP batcher through it. The log is flushed last,
/// within its own bound, so the lines the exit itself logged land too; a
/// headless run has no threaded writer and the call returns at once.
async fn flush_and_drop_recorder(
    install: &crate::telemetry::TracingInstall,
    telemetry: crate::telemetry::Recorder,
) {
    crate::telemetry::flush_exporters(&telemetry.handle, std::time::Duration::from_secs(8)).await;
    tokio::task::spawn_blocking(move || drop(telemetry))
        .await
        .ok();
    install.flush_log();
}

/// Claim the run's right to the outcome, under the outcome's lock.
///
/// `None` when the force won it: its marker stands, no outcome replaces it
/// and no finalization begins, whichever of the two ran first past the
/// other's check. Held, the claim keeps the force hook's check-and-write
/// out until it drops.
fn claim_outcome(forced: &AtomicBool) -> Option<std::sync::MutexGuard<'static, ()>> {
    let outcome = OUTCOME_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if forced.load(Ordering::SeqCst) {
        return None;
    }
    Some(outcome)
}

/// The force's claim on the outcome, held under the outcome's lock.
///
/// Taken when neither an outcome is recorded nor finalization has begun —
/// both read under the lock, since a hook that waited for it saw them clear
/// when it started — and held through the marker's write, so the normal
/// path's write and finalization cannot straddle it. The force that holds
/// the claim won: its marker, then its close.
struct ForceClaim {
    /// The outcome's lock.
    ///
    /// Held until the claim drops: the marker is written under it.
    _outcome: std::sync::MutexGuard<'static, ()>,
}

/// The flags a headless run's outcome turns on.
///
/// One set, shared by the force hook, the outcome write and the cancel
/// bridge: the hook commits the force and reads the other two, the write
/// claims the outcome against the force and sets the record, the bridge
/// sets the finalization. Each is read or set under the outcome's lock
/// where the decision is made.
#[derive(Clone, Default)]
struct OutcomeFlags {
    /// The run's own outcome is on record.
    ///
    /// Set by the outcome write once its done-file is written; read by the
    /// force hook, which claims nothing once it stands.
    recorded: Arc<AtomicBool>,

    /// The force won the outcome: its marker stands and the close is forced.
    ///
    /// Set by the hook under the outcome's lock, before its marker; read by
    /// the outcome write, which writes nothing once it stands, and by the
    /// recorder's guard, which then closes forced.
    forced: Arc<AtomicBool>,

    /// Finalization has begun; the force writes nothing past it.
    ///
    /// Set by the bridge as the outcome write begins one; read by the force
    /// hook's claim and by the bridge itself, which then defers the exit.
    finalizing: Arc<AtomicBool>,
}

/// Claim the force's right to the outcome.
///
/// `None` when the run's own outcome or its finalization won: the marker
/// and the close are both skipped then, by the one decision. The force is
/// committed under the lock, before the claim is returned, so a run that
/// takes the lock after it finds the force won and writes no outcome.
fn claim_force(flags: &OutcomeFlags) -> Option<ForceClaim> {
    let outcome = OUTCOME_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if flags.recorded.load(Ordering::SeqCst) || flags.finalizing.load(Ordering::SeqCst) {
        return None;
    }
    flags.forced.store(true, Ordering::SeqCst);
    Some(ForceClaim { _outcome: outcome })
}

/// The lock the done-file's writers take in turn.
///
/// The normal path's outcome write with the finalization it begins, and
/// the force hook's check with its marker: one order or the other, never
/// a marker's rename landing over a success the run wrote between the
/// hook's check and its write.
static OUTCOME_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// The force hook over a run's recorder and flags.
///
/// Names the outcome's exit in the done-file and asks the recorder for a
/// forced close; a failure of either is the operator's to see on stderr,
/// through the terminal line the recorder keeps.
fn forced_exit_hook(
    args: Args,
    session_id: uuid::Uuid,
    flags: OutcomeFlags,
    inherited_mode: Option<std::fs::Permissions>,
    telemetry: dch_telemetry::TelemetryHandle,
) -> impl Fn() + Send + 'static {
    forced_exit_hook_with(args, session_id, flags, inherited_mode, telemetry, None)
}

/// [`forced_exit_hook`] with a guard the pin runs past the hook's first finalization check.
///
/// A pin's seam: it waits for that word before it changes what the claim
/// reads, so the hook it parks is one already past the unlocked check —
/// never one that would turn back there.
fn forced_exit_hook_with(
    args: Args,
    session_id: uuid::Uuid,
    flags: OutcomeFlags,
    inherited_mode: Option<std::fs::Permissions>,
    telemetry: dch_telemetry::TelemetryHandle,
    passed_guard: Option<std::sync::Arc<dyn Fn() + Send + Sync>>,
) -> impl Fn() + Send + 'static {
    move || {
        if flags.finalizing.load(Ordering::SeqCst) {
            return;
        }
        if let Some(passed_guard) = &passed_guard {
            passed_guard();
        }
        let Some(claim) = claim_force(&flags) else {
            return;
        };
        write_done_file_if_requested(
            &args,
            Some(session_id),
            &HeadlessOutcome::failure(130, FORCE_CANCEL_MESSAGE),
            inherited_mode.as_ref(),
        );
        drop(claim);
        crate::telemetry::forced(&telemetry);
    }
}

/// Install the run's cancel bridge with its force hook over `telemetry`.
///
/// The recorder's handle closes forced through the hook, the flags are the
/// ones the run's guard, outcome write and bridge share, and the set is
/// returned for the run to mark once the outcome is on record.
fn install_force_bridge(
    runner: &dch_loop::Runner,
    telemetry: &crate::telemetry::Recorder,
    flags: OutcomeFlags,
    args: &Args,
    session_id: uuid::Uuid,
    inherited_mode: Option<std::fs::Permissions>,
) -> (OutcomeFlags, crate::signals::CancelBridge) {
    let bridge = crate::signals::install_cancel_handler(
        runner.cancel_signal(),
        Arc::clone(&flags.finalizing),
        forced_exit_hook(
            args.clone(),
            session_id,
            flags.clone(),
            inherited_mode,
            telemetry.handle.clone(),
        ),
    );
    (flags, bridge)
}

/// The force hook over a lock the pin holds, as the normal path would mid-write.
///
/// `telemetry` is the recorder the close would land in, `flags` are the
/// run's own, kept by the pin, and `passed_guard` is the word for the pin
/// once the hook is past its first check.
#[cfg(test)]
fn hook_for_pin(
    args: Args,
    session_id: uuid::Uuid,
    flags: OutcomeFlags,
    telemetry: dch_telemetry::TelemetryHandle,
    passed_guard: Option<std::sync::Arc<dyn Fn() + Send + Sync>>,
) -> impl Fn() + Send + 'static {
    forced_exit_hook_with(args, session_id, flags, None, telemetry, passed_guard)
}

/// The product of a successful construction phase.
///
/// Bundles everything the run needs so the phase reads as one fallible
/// unit the caller guards.
struct ConstructedRun {
    /// The resolved task text for the run.
    ///
    /// Fixed before any config or agent work begins, and handed to the
    /// runner unchanged once construction has succeeded — with the `--skill`
    /// preload riding ahead of it when the flag named any
    /// ([`ConstructedRun::skill_preload`]).
    prompt: String,

    /// The `--skill` preload the run's prompt carries, when the flag named any.
    ///
    /// The rendered instructions riding ahead of the prompt; the session's
    /// naming call cuts them off its subject, so the title describes the
    /// user's ask rather than the skill the turn carried
    /// ([`crate::messages::naming_subject`]).
    skill_preload: Option<String>,

    /// The built agent.
    ///
    /// Fully configured from the loaded config and the process working
    /// directory, observer attached, with its shared cancel signal ready
    /// for the run bridge to install.
    runner: dch_loop::Runner,

    /// The process working directory the runner serves.
    ///
    /// Carried out of construction so the session saver records the
    /// directory the run worked in — a headless resume of a TUI-saved
    /// session keeps that provenance instead of erasing it, and the
    /// listing shows where the run lived.
    workdir: std::path::PathBuf,

    /// The model the run uses, from the loaded config.
    ///
    /// Carried out of construction so the session transcript records
    /// the model the session actually ran.
    model: String,

    /// The API settings the run was built from.
    ///
    /// Carried out of construction so the session's naming call — the
    /// one-shot title request fired beside the run — speaks to the
    /// same endpoint, model, and credential the run itself used.
    api: dch_config::ApiConfig,

    /// The defaults file's hash the launch resolution read.
    ///
    /// Recorded on the session's envelope beside the transcript, so a
    /// later resume can say the defaults moved under the session.
    defaults_hash: u64,

    /// The configuration's pair of coupled runner limits, as the run
    /// resolved under it.
    ///
    /// What the session's saver judges a merged layer's pair against at the
    /// write: two edits each valid against the configuration their writer
    /// saw can meet on disk into a pair the loader refuses.
    coupling: dch_config::fields::RunnerCoupling,

    /// Whether `security.redact_secrets` is on, as the launch's effective
    /// configuration states it.
    ///
    /// The operator's setting as the flags leave it: no session layer
    /// carries it, and `--no-redact` turns it off over the defaults. The
    /// saver takes it as given, and the saved recall is scrubbed under it at
    /// the write, as the model's view and the display are.
    redact: bool,

    /// Whether the observer narrates the run while it happens.
    ///
    /// False at the quiet default, where the observer writes nothing to
    /// stdout and the run bridge delivers the final answer itself at
    /// run end; true under `--verbose`, where the observer's stream
    /// already carried the text and a second print would duplicate it.
    streams_answer: bool,

    /// The compaction count a resumed snapshot already carried.
    ///
    /// The observer's counter starts at zero for this process, so a
    /// session whose compactions predate this run still records them
    /// in the snapshot it saves at exit.
    resumed_compactions: u32,

    /// A live handle on the observer's compaction counter.
    ///
    /// Read at save time; the total it and
    /// [`ConstructedRun::resumed_compactions`] produce is the count
    /// the machine snapshot persists.
    compaction_counter: std::sync::Arc<std::sync::atomic::AtomicU32>,

    /// The run's recorder, kept alive as long as the run.
    ///
    /// Started when the configuration was resolved; the recorder lives
    /// while its handle does, and dropping it with the run drains the
    /// queue and flushes the sinks, waiting for the drain when it drops.
    /// Disabled for a run at `off`, which costs the run one branch per
    /// call site.
    telemetry: crate::telemetry::Recorder,

    /// The adopted session layer the run was built from.
    ///
    /// Carried out of construction so the saver records the layer after
    /// adoption — the entries today's defaults accept — rather than the
    /// file as stored, which may still hold entries the defaults refuse.
    /// Empty for a fresh run, which saves no layer of its own.
    resumed_overlay: dch_config::SessionOverlay,

    /// The resumed session's overlay entries a saved session may not carry.
    ///
    /// Reported on the operator's terminal before the run starts: the
    /// saved document tried to carry the operator's own authority — a
    /// server command, the containment opt-out, a collector, a credential —
    /// and the run proceeds without it. Empty for a fresh run and for a
    /// session that kept to its own keys.
    refused_overlay: Vec<(Vec<String>, toml::Value)>,

    /// The resumed session's overlay entries the defaults refused.
    ///
    /// Reported on the operator's terminal before the run starts: the
    /// run proceeds without them, and silence would read as if they
    /// were honored. Empty for a fresh run.
    dropped_overlay: Vec<(Vec<String>, toml::Value)>,
}

/// Resolve the prompt, load the config, and build the runner.
///
/// Every step before the run bridge exists; each failure maps through
/// [`construction_failure`], which writes the done-file marker before
/// the outcome leaves this function. A resumed `control` shapes the
/// construction: the agent's history starts from the restored
/// conversation, on the current configuration's model and provider —
/// the saved model is provenance for the listing — and its remembered
/// permissions restore from the same sessions root the transcript
/// saves into (`saver_root` when the host injected one, the user's
/// default otherwise). A restore that failed closed refuses the run
/// outright: a headless continuation has no one to ask, and the
/// refusals a damaged file hid cannot be trusted to run unattended —
/// the TUI keeps its `/permissions repair` door.
///
/// # Errors
///
/// Returns the construction-phase failure outcome when the prompt,
/// config, working directory, or agent construction fails — and when a
/// resumed session's permissions restore stands damaged.
async fn construct_run(
    args: &Args,
    inherited_mode: Option<&std::fs::Permissions>,
    control: &crate::resume::ResumeControl,
    saver_root: Option<&std::path::Path>,
    install: &crate::telemetry::TracingInstall,
) -> Result<ConstructedRun, HeadlessOutcome> {
    let prompt = resolve_prompt_nonblocking(args)
        .await
        .map_err(|message| construction_failure(args, message, inherited_mode))?;

    let launch = resolve_launch(args, control)
        .map_err(|message| construction_failure(args, message, inherited_mode))?;
    let redacts_recall = launch.redacts_recall();
    let config = launch.effective;
    let telemetry = crate::telemetry::Recorder::new(crate::telemetry::configure(
        install,
        &config,
        args,
        &crate::telemetry::Instance::now(crate::telemetry::Mode::Headless),
        crate::telemetry::terminal_line(),
        control,
    ));

    let verbosity = resolve_verbosity(args);
    let streams_answer = !matches!(verbosity, Verbosity::Quiet);
    let observer = Arc::new(ConsoleObserver::new(
        verbosity,
        console_use_color(ConsoleObserver::detect_color(), &config),
    ));

    let workdir = match std::env::current_dir() {
        Ok(workdir) => workdir,
        Err(err) => {
            return Err(abandon_construction(
                install,
                telemetry,
                construction_failure(args, format!("cannot determine cwd: {err}"), inherited_mode),
            )
            .await);
        }
    };

    let resumed_compactions = match &control {
        crate::resume::ResumeControl::Resumed(outcome) => outcome.machine_compactions,
        crate::resume::ResumeControl::Fresh { .. } => 0,
    };
    let mut builder = dch_loop::Runner::builder(&config, &workdir)
        .with_observer(Arc::clone(&observer) as Arc<dyn loopctl::observer::LoopObserver>)
        .with_request_prompt_sink(dch_telemetry::hold_request_prompt)
        .with_todo_nudge(|_reminder| {}, || true)
        .with_permission_config_rules(std::sync::Arc::new({
            let permissions = config.permissions.clone();
            move || permissions.engine_rules()
        }))
        .without_interactive_tools();
    if let crate::resume::ResumeControl::Resumed(outcome) = control {
        builder = builder.with_history(crate::resume::history_for_resume(
            outcome,
            config.security.redact_secrets,
        ));
        builder = builder.with_session_id(outcome.session_id);
        let saver = match saver_root {
            Some(root) => crate::session::SessionSaver::with_base_dir(
                outcome.session_id,
                config.api.model.clone(),
                root.to_path_buf(),
            ),
            None => crate::session::SessionSaver::with_model(
                outcome.session_id,
                config.api.model.clone(),
            ),
        };
        let memory = resumed_permission_memory(&saver);
        if memory.damage_standing() {
            let message = format!(
                "resumed session {} carries a damaged permissions file — its remembered \
                 refusals cannot be trusted to run unattended; resume it in the TUI and \
                 run /permissions repair",
                outcome.session_id
            );
            return Err(abandon_construction(
                install,
                telemetry,
                construction_failure(args, message, inherited_mode),
            )
            .await);
        }
        let snapshot: dch_loop::MemorySnapshot = std::sync::Arc::new(move || memory.snapshot());
        builder = builder.with_permission_memory(snapshot);
    }
    let runner = match crate::telemetry::attach(builder, &telemetry.handle)
        .build()
        .await
    {
        Ok(runner) => runner,
        Err(err) => {
            return Err(abandon_construction(
                install,
                telemetry,
                construction_failure(args, format!("agent construction: {err}"), inherited_mode),
            )
            .await);
        }
    };
    if let crate::resume::ResumeControl::Resumed(outcome) = control {
        for path in crate::resume::resumed_read_paths_with_machine(
            &outcome.messages,
            outcome.machine.as_deref(),
        ) {
            let _recorded = runner.record_resumed_read(&path).await;
        }
    }
    let skill_preload = match load_requested_skills(&runner, control, &args.config.skill) {
        Ok(prefix) => (!prefix.is_empty()).then_some(prefix),
        Err(message) => {
            return Err(abandon_construction(
                install,
                telemetry,
                construction_failure(args, message, inherited_mode),
            )
            .await);
        }
    };
    let prompt = match &skill_preload {
        Some(prefix) => format!("{prefix}\n\n{prompt}"),
        None => prompt,
    };
    let model = config.api.model.clone();
    Ok(ConstructedRun {
        prompt,
        skill_preload,
        runner,
        workdir,
        model,
        api: config.api.clone(),
        defaults_hash: launch.defaults_hash,
        coupling: launch.coupling,
        redact: redacts_recall,
        resumed_overlay: launch.overlay.clone(),
        refused_overlay: launch.refused_overlay.clone(),
        dropped_overlay: launch.dropped_overlay.clone(),
        streams_answer,
        resumed_compactions,
        compaction_counter: observer.compaction_counter(),
        telemetry,
    })
}

/// Write the done-file for an interrupt that lands before the runner exists.
///
/// This is the startup bridge's hook. Public to `main` so the handler can be
/// armed the moment the runtime is
/// up, ahead of prompt resolution and agent construction. The mode
/// captured before the bridge was armed is applied to the replacement
/// atomically: the stale marker this write replaces was cleared while the
/// hook waited.
pub(crate) fn write_startup_done_file(args: &Args, inherited_mode: Option<&std::fs::Permissions>) {
    write_done_file_if_requested(
        args,
        None,
        &HeadlessOutcome::failure(130, STARTUP_CANCEL_MESSAGE),
        inherited_mode,
    );
}

/// The `--skill` preloads: each named skill, rendered as the `Skill` tool renders it.
///
/// Loads in the order given through [`dch_tools::skills::load_skill`] with the
/// runner's own options and the run's session id, so a user's load is cut and
/// budgeted exactly like the model's. An unknown name, or one the index hides
/// from users (`user-invocable: false`), is an error naming the skill and
/// listing the names available — the configuration error the caller turns into
/// the run's exit. Each load is logged beside the discovery lines. Returns the
/// texts joined with a blank line between them; empty when no flag was given.
///
/// # Errors
///
/// A message naming the skill for a name the session cannot run or a file
/// that cannot be read or parsed; the caller turns it into the run's exit.
fn load_requested_skills(
    runner: &dch_loop::Runner,
    control: &crate::resume::ResumeControl,
    names: &[String],
) -> Result<String, String> {
    if names.is_empty() {
        return Ok(String::new());
    }
    let session_id = resolve_session_id(control, runner).to_string();
    let cwd = runner.context().cwd.display().to_string();
    let options = runner.skill_options();
    let mut texts = Vec::with_capacity(names.len());
    for name in names {
        if runner
            .skills()
            .get(name)
            .is_none_or(|skill| !skill.user_invocable)
        {
            let available = runner
                .skills()
                .iter()
                .filter(|skill| skill.user_invocable)
                .map(|skill| skill.name.as_str())
                .collect::<Vec<_>>()
                .join(", ");
            return Err(format!(
                "--skill {name:?} is not a skill this session can run; the names available are: {available}"
            ));
        }
        let text = dch_tools::skills::load_skill(
            runner.skills(),
            name,
            None,
            dch_tools::skills::ActivationContext {
                cwd: &cwd,
                session_id: &session_id,
            },
            options,
        )
        .map_err(|err| format!("--skill {name:?}: {err}"))?;
        tracing::info!(target: "dch::skills", skill = %name, "loaded before the task");
        texts.push(text);
    }
    Ok(texts.join("\n\n"))
}

/// Build a construction-phase failure outcome and write the done-file.
///
/// Every terminal path writes the marker when `--done-file` is supplied —
/// including these before-the-run failures — so an orchestrator polling for
/// the file's existence never hangs.
fn construction_failure(
    args: &Args,
    message: impl Into<String>,
    inherited_mode: Option<&std::fs::Permissions>,
) -> HeadlessOutcome {
    let outcome = HeadlessOutcome::failure(1, message);
    write_done_file_if_requested(args, None, &outcome, inherited_mode);
    outcome
}

/// The exit of a run that failed to construct once its recorder stood.
///
/// The exporters flushed, the guard dropped on the blocking pool and the log
/// flushed, as the completed run's exit does them: a construction failure
/// lands the same close in the file and gives its exporters the same flush,
/// so no exit after [`construct_run`] drops the recorder on the runtime
/// thread.
async fn abandon_construction(
    install: &crate::telemetry::TracingInstall,
    telemetry: crate::telemetry::Recorder,
    outcome: HeadlessOutcome,
) -> HeadlessOutcome {
    flush_and_drop_recorder(install, telemetry).await;
    outcome
}

/// Resolve the prompt from the parsed arguments without blocking the runtime thread.
///
/// A terminal stdin resolves synchronously — the task argument alone
/// or the usage error, nothing to read. A piped stdin is read to EOF
/// on the blocking pool — potentially unbounded, task argument present
/// or not, so the pipe is drained rather than left to burst on its
/// producer — keeping the startup interrupt bridge live while it
/// waits. See [`resolve_prompt_with`] for the full rules.
///
/// # Errors
///
/// Returns an error message when no usable prompt exists.
async fn resolve_prompt_nonblocking(args: &Args) -> Result<String, String> {
    if std::io::stdin().is_terminal() {
        return resolve_prompt_with(
            args.task.as_deref(),
            || Err("a terminal stdin is never read".to_string()),
            || true,
        );
    }
    let read = tokio::task::spawn_blocking(read_stdin_prompt);
    let piped = read
        .await
        .unwrap_or_else(|err| Err(format!("stdin read task failed: {err}")));
    resolve_prompt_with(args.task.as_deref(), move || piped, || false)
}

/// Whether a prompt candidate can be used verbatim.
///
/// Leading and trailing whitespace is not content: a flag or stream that
/// trims to nothing falls through to the next source instead.
fn presentable(text: &str) -> bool {
    !text.trim().is_empty()
}

/// The prompt-resolution rules, with the stdin side injected.
///
/// Piped stdin is the **context** and the task argument the
/// **instruction** — both are delivered, stdin first, task last, in a
/// labeled scaffold that keeps arbitrary piped text from reading like
/// an instruction:
///
/// ```text
/// --- piped stdin ---
/// <stdin body, trailing line breaks trimmed>
///
/// --- task ---
/// <task text>
/// ```
///
/// The full table: a presentable task with a terminal stdin is the
/// task alone (no read); with a non-empty pipe it combines as above;
/// with an empty pipe it is the task alone, no error. Without a
/// usable task, a non-empty pipe is the prompt verbatim (trailing
/// line breaks trimmed), an empty pipe is an error, and a terminal
/// stdin is a usage error — the task argument cannot arrive over a
/// terminal. A stdin read failure surfaces whatever the read named,
/// with or without a task.
///
/// # Errors
///
/// Returns an error message when no usable prompt exists.
fn resolve_prompt_with(
    explicit: Option<&str>,
    read_stdin: impl FnOnce() -> Result<String, String>,
    stdin_is_terminal: impl FnOnce() -> bool,
) -> Result<String, String> {
    let task = explicit.filter(|text| presentable(text));
    if stdin_is_terminal() {
        return match task {
            Some(task) => Ok(task.to_string()),
            None => Err(if explicit.is_some() {
                "stdin is a terminal and no task was given: pass a task \
                 argument or pipe one on stdin"
                    .into()
            } else {
                "no prompt: pass a task argument or pipe one on stdin".into()
            }),
        };
    }
    let raw = read_stdin()?;
    let piped = raw.trim_end_matches(['\n', '\r']);
    match (task, piped.is_empty()) {
        (Some(task), false) => Ok(format!(
            "--- piped stdin ---\n{piped}\n\n--- task ---\n{task}"
        )),
        (Some(task), true) => Ok(task.to_string()),
        (None, false) => Ok(piped.to_string()),
        (None, true) => Err("empty prompt on stdin".into()),
    }
}

/// Read all of stdin as the raw prompt text.
///
/// Trailing line breaks are trimmed by the caller so `echo "x"` delivers
/// `"x"` without the shell-added newline; internal whitespace is preserved.
///
/// # Errors
///
/// Returns an error message when the read fails.
fn read_stdin_prompt() -> Result<String, String> {
    let mut buf = String::new();
    std::io::stdin()
        .read_to_string(&mut buf)
        .map_err(|e| format!("failed to read stdin: {e}"))?;
    Ok(buf)
}

/// Load the config from the `--config` file or the default search path.
///
/// An explicit path is read and parsed verbatim, relative paths resolving
/// against the process's current directory; with no path, the default
/// config lookup applies. Both routes arrive at
/// [`from_toml_str`](dch_config::DchConfig::from_toml_str), so a value the
/// loader rejects fails here identically. Both mode runners resolve their
/// config here.
///
/// # Errors
///
/// Returns an error message when the file cannot be read, parsed, or
/// accepted.
pub(crate) fn load_loaded_config(path: Option<&Path>) -> Result<dch_config::LoadedConfig, String> {
    match path {
        Some(path) => match dch_config::DchConfig::load_path(path) {
            Ok(loaded) => Ok(loaded),
            Err(dch_config::DchConfigError::Io(err)) => {
                Err(format!("config read error ({}): {err}", path.display()))
            }
            Err(err) => Err(format!("config parse error ({}): {err}", path.display())),
        },
        None => dch_config::DchConfig::load_with_source().map_err(|e| format!("config error: {e}")),
    }
}

/// The layers a launch resolved, and the config they produced.
///
/// The defaults the session follows (with the source and hash a default
/// write and a resume notice need), the launch flags' layer, the session's
/// own overlay (the resumed one, seeded with its mirrors and the flag's
/// mode), and the effective config the loop runs on. The effective config
/// is never stored — it is this resolution's output, recomputed at every
/// layer change.
#[derive(Debug)]
pub(crate) struct LaunchConfig {
    /// The defaults, as the file (or the built-ins) stated them.
    ///
    /// The bottom layer: every key neither other layer states reads from
    /// here, and the driver's rebuilds resolve against it.
    pub(crate) defaults: dch_config::DchConfig,

    /// The file the defaults were loaded from, when one stood.
    ///
    /// The exact path a `/setg` edits; `None` when the built-ins ran and
    /// the directory beside it is the first default's target.
    pub(crate) defaults_source: Option<std::path::PathBuf>,

    /// The directory the default lookup scanned.
    ///
    /// The `--config` file's directory when one was named, else the
    /// user's config dir — where a first default write lands.
    pub(crate) defaults_dir: std::path::PathBuf,

    /// The defaults file's text hash, for the changed-defaults notice.
    ///
    /// FNV-1a over the bytes the load read; compared against the
    /// session's stored hash at the next resume.
    pub(crate) defaults_hash: u64,

    /// The launch flags' layer, above the defaults in the resolution.
    ///
    /// `--model`, `--theme`, and the rest, as the sparse document the
    /// resolution merges over the overlay.
    pub(crate) flags: dch_config::SessionOverlay,

    /// The session's own overlay, after the resume's adoption.
    ///
    /// The adopted session's choices, seeded with the envelope's
    /// mirrors, and with the flag's mode written when it named one.
    pub(crate) overlay: dch_config::SessionOverlay,

    /// The saved session's layer entries a session may not carry, refused at the trust boundary.
    ///
    /// The operator's territory the saved document tried to state, named in
    /// path order; the launch built nothing from them and the saver will not
    /// write them back. Empty for a fresh run and for a session that kept to
    /// its own keys.
    pub(crate) refused_overlay: Vec<(Vec<String>, toml::Value)>,

    /// The overlay entries dropped because today's defaults refuse them.
    ///
    /// Named in the launch notice; the session starts without them
    /// rather than half-applied.
    pub(crate) dropped_overlay: Vec<(Vec<String>, toml::Value)>,

    /// The config the loop runs on.
    ///
    /// The three layers resolved; recomputed at every layer change,
    /// never stored as a whole.
    pub(crate) effective: dch_config::DchConfig,

    /// The configuration's pair of coupled runner limits from the layer
    /// below the session overlay: the defaults under the flags, the overlay
    /// left out.
    ///
    /// What the session's saver judges a merged layer's pair against at the
    /// write, where the layer states one of the pair and leaves the other
    /// to the configuration. The effective configuration would do for a
    /// layer that never states them, but it carries the overlay's own
    /// values, and one of those unset since must not stand as the fallback.
    pub(crate) coupling: dch_config::fields::RunnerCoupling,

    /// Whether `--permission-mode` named the run's mode.
    ///
    /// A live resume adopts no saved mode over the flag's own.
    pub(crate) permission_named: bool,
}

impl LaunchConfig {
    /// Whether the launch scrubs the saved recall: `security.redact_secrets`
    /// as the effective configuration states it.
    ///
    /// The one read both run modes' savers take the fact from. The defaults
    /// alone would miss `--no-redact`, which states the key as a flag: read
    /// from them, a run under redacting defaults and the flag kept scrubbing
    /// the recall from launch until its first commit. No session layer
    /// carries the key, so the effective value is the operator's under the
    /// flags and nothing else.
    pub(crate) fn redacts_recall(&self) -> bool {
        self.effective.security.redact_secrets
    }
}

/// The launch flags' layer: the per-run statements, spelled as the file does.
///
/// Every flag but one lands here: `--permission-mode` is the session's
/// own standing override and is written into the overlay instead —
/// `--model` included, strict in the resolution the way a restart's
/// is.
fn flags_layer(args: &Args) -> dch_config::SessionOverlay {
    let mut flags = dch_config::SessionOverlay::new();
    if let Some(model) = &args.model {
        flags.set("api.model", toml::Value::String(model.clone()));
    }
    if let Some(theme) = &args.theme {
        flags.set("display.theme", toml::Value::String(theme.clone()));
    }
    if args.quiet {
        flags.set(
            "display.verbosity",
            toml::Value::String("quiet".to_string()),
        );
    }
    if let Some(effort) = &args.config.reasoning_effort {
        flags.set("api.reasoning_effort", toml::Value::String(effort.clone()));
    }
    if args.config.unsafe_paths {
        flags.set("runner.unsafe_paths", toml::Value::Boolean(true));
    }
    if let Some(preset) = &args.permissions_preset {
        flags.set("permissions.preset", toml::Value::String(preset.clone()));
    }
    if args.config.no_redact {
        flags.set("security.redact_secrets", toml::Value::Boolean(false));
    }
    flags
}

/// Resolve a launch's three config layers and the config they produce.
///
/// The order both run modes stand on: the defaults load once (with the
/// source and hash a default write targets); a resumed session's own
/// overlay is adopted against today's defaults, entries the defaults no
/// longer accept dropped whole and named; the envelope's mirrors seed
/// what the overlay lacks (the model last run, the mode override); the
/// `--permission-mode` flag writes the session's standing mode last, so
/// an explicit flag outranks even the adopted record; and the effective
/// config is [`dch_config::resolve`] over all three
/// layers — the flag's model selecting strictly, the overlay's leniently,
/// flags over overlay over entry over file.
///
/// # Errors
///
/// Returns the loader's message for a file that cannot be read or
/// accepted, and the resolution's message for layers that cannot merge —
/// in practice a `--model` no declared entry matches.
pub(crate) fn resolve_launch(
    args: &Args,
    control: &crate::resume::ResumeControl,
) -> Result<LaunchConfig, String> {
    let loaded = load_loaded_config(args.config.config_path.as_deref())?;
    let mut flags = flags_layer(args);
    if args.verbose > 0 && !args.quiet {
        let mut verbosity = loaded.config.display.verbosity;
        for _ in 0..args.verbose {
            verbosity = match verbosity {
                Verbosity::Quiet => Verbosity::Normal,
                Verbosity::Normal | Verbosity::Verbose => Verbosity::Verbose,
            };
        }
        flags.set(
            "display.verbosity",
            toml::Value::String(
                serde_json::to_value(verbosity)
                    .ok()
                    .and_then(|value| value.as_str().map(str::to_string))
                    .unwrap_or_default(),
            ),
        );
    }
    let mut overlay = dch_config::SessionOverlay::new();
    let mut refused_overlay = Vec::new();
    let mut dropped_overlay = Vec::new();
    if let crate::resume::ResumeControl::Resumed(outcome) = control {
        let dch_config::AdoptedOverlay {
            overlay: adopted,
            refused,
            dropped,
        } = dch_config::adopt_resumed_overlay(&loaded.config, &flags, &outcome.overlay)
            .map_err(|err| err.to_string())?;
        overlay = adopted;
        refused_overlay = refused;
        dropped_overlay = dropped;
        if overlay.get("api.model").is_none() && !outcome.model.trim().is_empty() {
            overlay.set("api.model", toml::Value::String(outcome.model.clone()));
        }
        if overlay.get("runner.permission_mode").is_none()
            && let Some(mode) = outcome.permission_mode
        {
            overlay.set(
                "runner.permission_mode",
                toml::Value::String(mode.as_str().to_string()),
            );
        }
    }
    if let Some(mode) = args.permission_mode {
        // The flag is the opened session's own standing override: it
        // writes last, so an explicit word outranks the adopted record.
        let mode: dch_config::PermissionMode = mode.into();
        overlay.set(
            "runner.permission_mode",
            toml::Value::String(mode.as_str().to_string()),
        );
    }
    let effective =
        dch_config::resolve(&loaded.config, &overlay, &flags).map_err(|err| err.to_string())?;
    let coupling = dch_config::fields::RunnerCoupling::below_overlay(&loaded.config, &flags);
    Ok(LaunchConfig {
        defaults: loaded.config,
        defaults_source: loaded.source,
        defaults_dir: args
            .config
            .config_path
            .as_deref()
            .and_then(Path::parent)
            .map_or_else(dch_config::config_dir, Path::to_path_buf),
        defaults_hash: loaded.defaults_hash,
        flags,
        overlay,
        refused_overlay,
        dropped_overlay,
        effective,
        coupling,
        permission_named: args.permission_mode.is_some(),
    })
}

/// The layered resolution itself, re-exported at the host's seam.
///
/// The driver's rebuilds resolve through this name so the precedence
/// rules live in one crate and one place.
///
/// # Errors
///
/// The loader's own refusals — see [`dch_config::resolve`].
pub(crate) fn resolve(
    defaults: &dch_config::DchConfig,
    overlay: &dch_config::SessionOverlay,
    flags: &dch_config::SessionOverlay,
) -> Result<dch_config::DchConfig, dch_config::DchConfigError> {
    dch_config::resolve(defaults, overlay, flags)
}

/// Resolve the console verbosity for a headless run from the CLI flags.
///
/// A headless run is quiet by default: stdout carries only the final
/// answer — printed once at run end by the run bridge — and stderr
/// carries the run's real trouble. Each `--verbose` steps up one
/// level: `-v` narrates the run (the reply streams to stdout,
/// tool-call lines join stderr), `-vv` adds the detail chrome
/// (durations, token counts, the run summary). `--quiet` is the
/// explicit spelling of the default and wins when both flags are
/// passed. The configuration's `display.verbosity` governs the
/// interactive panel and deliberately does not reach this decision:
/// a piped run's cleanliness cannot depend on a display setting.
fn resolve_verbosity(args: &Args) -> Verbosity {
    if args.quiet {
        return Verbosity::Quiet;
    }
    match args.verbose {
        0 => Verbosity::Quiet,
        1 => Verbosity::Normal,
        _ => Verbosity::Verbose,
    }
}

/// The console color verdict for a headless run under `config`.
///
/// `detected` is the environment's own verdict — a terminal on stderr
/// with `NO_COLOR` unset or empty, per
/// [`ConsoleObserver::detect_color`]. The configuration's
/// `display.no_color` is a further veto: color needs both the
/// environment's yes and the configuration's not-no, so either alone
/// renders the streamed lines plain. The final answer line carries no
/// escapes whatever this says.
fn console_use_color(detected: bool, config: &dch_config::DchConfig) -> bool {
    detected && !config.display.no_color
}

/// Print the run's final answer to stdout when the observer did not stream it.
///
/// The quiet default leaves the observer's stdout empty, so the answer —
/// and only the answer — arrives here, once, at run end. The real
/// stdout handle is locked for the write, so the answer cannot
/// interleave with another thread's output; the write's result travels
/// to the caller, so a delivery that failed — a consumer that closed
/// the pipe early — fails the run instead of exiting behind an answer
/// the consumer never saw.
///
/// # Errors
///
/// Returns the stdout write's own error verbatim; see
/// [`write_final_answer`].
fn print_final_answer(answer: &str) -> std::io::Result<()> {
    let mut out = std::io::stdout().lock();
    write_final_answer(&mut out, answer)
}

/// Write the final answer line to `out`.
///
/// The testable core of [`print_final_answer`]: one line, the answer,
/// one trailing newline — nothing else, whatever the run did to get
/// here.
///
/// # Errors
///
/// Returns the write's error unchanged: a sink that refuses the line
/// (a closed pipe, a full disk) is a delivery failure the caller owes
/// its exit path, not one to swallow behind a success.
fn write_final_answer(mut out: impl Write, answer: &str) -> std::io::Result<()> {
    writeln!(out, "{answer}")
}

/// Map a finished run to its outcome under the answer's delivery verdict.
///
/// A delivered answer (or a run with none to deliver) keeps the run's
/// own outcome; a refused write fails the run instead — exit 2, a
/// failure done-file with the run's real counts — and warns on stderr,
/// the one channel still standing when stdout is what failed: without
/// the warning a shell user sees the failure code and no word of its
/// cause, the observer having printed nothing in the quiet default.
fn outcome_after_delivery(run: &Run, delivery: std::io::Result<()>) -> HeadlessOutcome {
    match delivery {
        Ok(()) => HeadlessOutcome::from_run(run),
        Err(err) => {
            crate::signals::report(&format!(
                "warning: the final answer could not be written to stdout: {err}"
            ));
            HeadlessOutcome::from_delivery_failure(&err, run)
        }
    }
}

/// The resumed session's remembered permissions, as the headless host installs them.
///
/// The TUI resume path's equal: without them a headless continuation
/// would start from an empty memory and re-run exactly the work the
/// session's own "never" answers had banned. A damaged restore adopts
/// nothing and stands damaged — the verdict lives on the memory, and
/// the caller refuses the run on it, because the snapshot the runner
/// carries exports only the rule lists and a headless run has no one
/// to ask.
fn resumed_permission_memory(saver: &crate::session::SessionSaver) -> dch_tui::PermissionMemory {
    let restored = saver.load_permissions();
    let damage_stands = restored.damage_stands();
    let (allow, deny) = restored.into_lists();
    let memory = dch_tui::PermissionMemory::default();
    memory.adopt(allow, deny, damage_stands);
    memory
}

/// Write the done-file when `--done-file` is supplied.
///
/// Called on every terminal path. Successful runs and answerless runs carry
/// their turn/tool counts; other failures carry the message alone. The
/// status is stamped with `session_id` — the session the run is bound
/// to where the writer knows it, `None` on the paths that end before
/// one resolves. The inherited mode — captured before the stale marker
/// was cleared — is applied to the replacement atomically, before the
/// rename. Write failures are logged to stderr but do not change the
/// exit code.
fn write_done_file_if_requested(
    args: &Args,
    session_id: Option<uuid::Uuid>,
    outcome: &HeadlessOutcome,
    inherited_mode: Option<&std::fs::Permissions>,
) {
    let Some(path) = &args.done_file else {
        return;
    };
    let status = if outcome.success {
        DoneStatus::success(
            outcome.message.clone(),
            outcome.turns.unwrap_or(0),
            outcome.tools_used.unwrap_or(0),
        )
    } else if let (Some(turns), Some(tools_used)) = (outcome.turns, outcome.tools_used) {
        DoneStatus::failure_with_counts(outcome.message.clone(), turns, tools_used)
    } else {
        DoneStatus::failure(outcome.message.clone())
    }
    .with_session_id(session_id);
    if let Err(err) = write_done_file(path, &status, inherited_mode) {
        crate::signals::report(&format!(
            "warning: failed to write done-file {}: {err}",
            path.display()
        ));
    }
}

// The signal tests hold `SIGNAL_TEST_LOCK` across their awaits on purpose:
// each run installs an interrupt bridge, and a signal another test delivers
// while a bridge is live would land in it and exit the process. The module
// carries the one allowance, rather than each of those tests.
#[cfg(test)]
#[allow(clippy::await_holding_lock)]
mod tests {
    use super::*;
    use crate::signals::SIGNAL_TEST_LOCK;
    use clap::Parser as _;
    use loopctl::engine::RunConfig;
    use tokio::io::AsyncWriteExt as _;

    /// The text of every events file under `root`, in walk order.
    fn events_text_under(root: &std::path::Path) -> String {
        let mut text = String::new();
        for entry in std::fs::read_dir(root).expect("a readable root").flatten() {
            let path = entry.path();
            if path.is_dir() {
                text.push_str(&events_text_under(&path));
            } else if entry.file_name() == "events.jsonl" {
                text.push_str(&std::fs::read_to_string(&path).expect("the file reads"));
            }
        }
        text
    }

    #[test]
    fn the_force_hook_writes_the_marker_then_closes_the_session() {
        // A live recorder over a file sink and a done-file asked for: by the
        // time the hook returns it has left the marker behind and closed the
        // session as forced — the close a process exit skips, since no
        // guard drops on that path. The run never started here, so the file
        // is the staged one.
        let dir = tempfile::tempdir().expect("a temp home");
        let done = dir.path().join("done.json");
        let args = Args::try_parse_from(["dch", "--done-file", done.to_str().expect("a path")])
            .expect("the arguments parse");
        let mut file = dch_telemetry::config::FileSinkOptions::new("force".to_string());
        file.dir = Some(dir.path().join("telemetry"));
        let sink = dch_telemetry::FileSink::new(&file, dir.path()).expect("the file sink opens");
        let options = dch_telemetry::TelemetryOptions {
            policy: dch_telemetry::ContentPolicy::with_default_capture(dch_telemetry::Detail::Full),
            flush_ms: 60_000,
            snapshot_secs: 0,
            ..dch_telemetry::TelemetryOptions::defaults()
        };
        let (handle, _join) = dch_telemetry::Recorder::spawn(options, vec![Box::new(sink)], None);
        let hook = forced_exit_hook(
            args,
            uuid::Uuid::new_v4(),
            OutcomeFlags::default(),
            None,
            handle,
        );
        hook();
        let marker = std::fs::read_to_string(&done).expect("the hook left the marker");
        assert!(
            serde_json::from_str::<serde_json::Value>(&marker).is_ok(),
            "the marker is JSON: {marker}"
        );
        let written = events_text_under(dir.path());
        let close = written
            .lines()
            .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
            .find(|record| record["kind"] == serde_json::json!("session.close"));
        assert!(close.is_some(), "the hook closed the session: {written:?}");
        assert_eq!(
            close.map(|record| record["data"]["exit"].clone()),
            Some(serde_json::json!("forced")),
            "written as forced: {written:?}"
        );
    }

    #[test]
    fn the_force_hook_leaves_the_recorder_to_the_guard_once_finalization_began() {
        // Once finalization begins the bridge defers an interrupt's exit
        // until the transcript is saved, and the run goes on to its guard's
        // drop; the hook writes neither the marker nor the close — the
        // outcome is the run's own — and leaves the recorder running, so
        // the session closes normally after the run's last records rather
        // than as forced in the middle of them.
        let dir = tempfile::tempdir().expect("a temp home");
        let done = dir.path().join("done.json");
        let args = Args::try_parse_from(["dch", "--done-file", done.to_str().expect("a path")])
            .expect("the arguments parse");
        let mut file = dch_telemetry::config::FileSinkOptions::new("force".to_string());
        file.dir = Some(dir.path().join("telemetry"));
        let sink = dch_telemetry::FileSink::new(&file, dir.path()).expect("the file sink opens");
        let options = dch_telemetry::TelemetryOptions {
            policy: dch_telemetry::ContentPolicy::with_default_capture(dch_telemetry::Detail::Full),
            flush_ms: 60_000,
            snapshot_secs: 0,
            ..dch_telemetry::TelemetryOptions::defaults()
        };
        let (handle, _join) = dch_telemetry::Recorder::spawn(options, vec![Box::new(sink)], None);
        let guard = crate::telemetry::Recorder::new(handle.clone());
        let hook = forced_exit_hook(
            args,
            uuid::Uuid::new_v4(),
            OutcomeFlags {
                finalizing: Arc::new(AtomicBool::new(true)),
                ..OutcomeFlags::default()
            },
            None,
            handle,
        );
        hook();
        assert!(
            !done.exists(),
            "no marker over the run's own outcome: {:?}",
            std::fs::read_to_string(&done)
        );
        let staged = events_text_under(dir.path());
        assert!(
            !staged.contains("session.close"),
            "no close while the run is still finalizing: {staged:?}"
        );
        drop(guard);
        let written = events_text_under(dir.path());
        let close = written
            .lines()
            .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
            .find(|record| record["kind"] == serde_json::json!("session.close"));
        assert_eq!(
            close.map(|record| record["data"]["exit"].clone()),
            Some(serde_json::json!("normal")),
            "the guard's drop closes the session normally: {written:?}"
        );
    }

    /// Silence the process's stderr for as long as the guard stands.
    ///
    /// The headless paths say their own words to the terminal line —
    /// degradation warnings, the forced-exit reporting, a refused delivery
    /// or an unwritable done-file — and their assertions pin the outcome,
    /// not the emission; without the hush the suite's own report lines
    /// leak into `make test`'s output and read as trouble they are not.
    /// One redirect under the shared lock, so two guards never capture
    /// each other; the signal-test lock is deliberately not relied on,
    /// because callers acquire it only after the guard already stands.
    #[cfg(unix)]
    fn hush_stderr() -> crate::telemetry::test_support::StderrTo {
        crate::telemetry::test_support::stderr_to(std::path::Path::new("/dev/null"))
    }

    /// Parse a flag list into [`Args`], prefixing the program name.
    ///
    /// Clap requires the program name as the first argument, so tests pass
    /// flag lists exactly as `main` would receive them after the binary
    /// name.
    fn parse(args: &[&str]) -> Args {
        Args::try_parse_from(std::iter::once("dch").chain(args.iter().copied())).unwrap()
    }

    /// The control a plain invocation resolves to — no resume, no
    /// warning.
    fn fresh_control() -> crate::resume::ResumeControl {
        crate::resume::ResumeControl::Fresh {
            session_id: None,
            warn: None,
        }
    }

    #[test]
    fn a_headless_saver_marks_the_refused_and_dropped_paths_alone() {
        // A run resumed a document whose layer today's defaults refused one
        // entry of and dropped another. The saver built for it marks the two
        // paths removed and the defaults hash, nothing else of the layer:
        // its first publish takes them out of the file and leaves the file's
        // other entries as the file has them, an entry another instance
        // saved after the resume's read included.
        let dir = tempfile::tempdir().expect("tempdir");
        let id = uuid::Uuid::new_v4();
        let mut stored = dch_config::SessionOverlay::new();
        stored.set(
            "runner.max_turns",
            toml::Value::String("not-a-number".to_string()),
        );
        stored.set("runner.unsafe_paths", toml::Value::Boolean(true));
        stored.set("display.theme", toml::Value::String("dark".to_string()));
        crate::session::SessionSaver::with_base_dir(
            id,
            "test-model".to_string(),
            dir.path().to_path_buf(),
        )
        .with_workdir(std::path::Path::new("/repo/a"))
        .with_overlay(stored.clone())
        .save_at(
            &[dch_tui::TuiMessage::User {
                text: "the stored turn".to_string(),
                timestamp: chrono::Utc::now(),
                steered: false,
                unsent: false,
            }],
            crate::session::SessionTokens::default(),
            chrono::Utc::now(),
        )
        .expect("the file stands as stored");
        let mut newer = dch_config::SessionOverlay::new();
        newer.set(
            "display.statusline",
            toml::Value::String("short".to_string()),
        );
        crate::session::SessionSaver::with_base_dir(
            id,
            "test-model".to_string(),
            dir.path().to_path_buf(),
        )
        .with_overlay(newer)
        .rewrite_metadata()
        .expect("another instance's save lands after the resume's read");
        let mut adopted = stored;
        adopted.remove("runner.max_turns");
        adopted.remove("runner.unsafe_paths");
        let (refused, dropped) = (
            (
                vec!["runner".to_string(), "unsafe_paths".to_string()],
                toml::Value::Boolean(true),
            ),
            (
                vec!["runner".to_string(), "max_turns".to_string()],
                toml::Value::String("not-a-number".to_string()),
            ),
        );
        let facts = RunFacts {
            model: "test-model",
            workdir: std::path::Path::new("/repo/b"),
            overlay: &adopted,
            refused: std::slice::from_ref(&refused),
            dropped: std::slice::from_ref(&dropped),
            coupling: dch_config::fields::RunnerCoupling {
                read_max_bytes: 40_000,
                max_tool_output_chars: 70_000,
            },
            redact: false,
        };
        let control =
            crate::resume::ResumeControl::Resumed(Box::new(crate::resume::ResumeOutcome {
                session_id: id,
                model: "test-model".to_string(),
                permission_mode: None,
                overlay: adopted.clone(),
                history: Vec::new(),
                defaults_hash: None,
                saved_at: chrono::Utc::now(),
                messages: Vec::new(),
                tokens: crate::session::SessionTokens::default(),
                machine: None,
                machine_compactions: 0,
                title: None,
                naming_subject: None,
            }));
        let saver = headless_saver(
            &facts,
            id,
            Some(dir.path()),
            None,
            Flags {
                mode: None,
                model: None,
            },
            &control,
            7,
        );
        saver
            .save_at(
                &[dch_tui::TuiMessage::User {
                    text: "the resumed turn".to_string(),
                    timestamp: chrono::Utc::now(),
                    steered: false,
                    unsent: false,
                }],
                crate::session::SessionTokens::default(),
                chrono::Utc::now(),
            )
            .expect("the run's first publish lands");
        let held = crate::session::load_with_meta_in(id, dir.path()).expect("the file");
        assert!(
            held.overlay.get("runner.max_turns").is_none()
                && held.overlay.get("runner.unsafe_paths").is_none(),
            "the refused and the dropped entry leave the file: {:?}",
            held.overlay.entries()
        );
        assert_eq!(
            held.overlay.get("display.statusline"),
            Some(&toml::Value::String("short".to_string())),
            "and the file's other entries stand as the file has them"
        );
        assert_eq!(held.defaults_hash, Some(7), "with the launch's hash");
        let written: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(dir.path().join(id.to_string()).join("session.json"))
                .expect("the file reads"),
        )
        .expect("the file parses");
        assert_eq!(
            written["workdir"],
            serde_json::json!("/repo/b"),
            "and the run's working directory over the file's: marked after the settling"
        );
    }

    #[test]
    fn a_blank_model_flag_is_not_written_into_the_layer() {
        // A session saved under `m-saved` runs with `--model ' '`: resolution
        // ignores a blank name, so the run uses the saved model, and the
        // saver leaves the layer's `api.model` as the document stated it. A
        // blank entry written there would read as present on the next
        // unflagged resume and resolve to the configuration's default.
        let dir = tempfile::tempdir().expect("tempdir");
        let id = uuid::Uuid::new_v4();
        let mut layer = dch_config::SessionOverlay::new();
        layer.set("api.model", toml::Value::String("m-saved".to_string()));
        crate::session::SessionSaver::with_base_dir(
            id,
            "m-saved".to_string(),
            dir.path().to_path_buf(),
        )
        .with_overlay(layer.clone())
        .settled()
        .save_at(
            &[dch_tui::TuiMessage::User {
                text: "the stored turn".to_string(),
                timestamp: chrono::Utc::now(),
                steered: false,
                unsent: false,
            }],
            crate::session::SessionTokens::default(),
            chrono::Utc::now(),
        )
        .expect("the file stands under the saved model");
        let facts = RunFacts {
            model: "m-saved",
            workdir: dir.path(),
            overlay: &layer,
            refused: &[],
            dropped: &[],
            coupling: dch_config::fields::RunnerCoupling {
                read_max_bytes: 40_000,
                max_tool_output_chars: 70_000,
            },
            redact: false,
        };
        let control =
            crate::resume::ResumeControl::Resumed(Box::new(crate::resume::ResumeOutcome {
                session_id: id,
                model: "m-saved".to_string(),
                permission_mode: None,
                overlay: layer.clone(),
                history: Vec::new(),
                defaults_hash: None,
                saved_at: chrono::Utc::now(),
                messages: Vec::new(),
                tokens: crate::session::SessionTokens::default(),
                machine: None,
                machine_compactions: 0,
                title: None,
                naming_subject: None,
            }));
        let saver = headless_saver(
            &facts,
            id,
            Some(dir.path()),
            None,
            Flags {
                mode: None,
                model: Some(" "),
            },
            &control,
            7,
        );
        assert!(
            saver.rewrite_metadata().expect("the saver's save lands"),
            "the file stood"
        );
        let held = crate::session::load_with_meta_in(id, dir.path()).expect("the file");
        assert_eq!(
            held.model, "m-saved",
            "the envelope names the model the run used"
        );
        assert_eq!(
            held.overlay.get("api.model"),
            Some(&toml::Value::String("m-saved".to_string())),
            "and the layer keeps the saved name: a blank flag writes nothing"
        );
    }

    #[test]
    fn a_headless_saver_marks_the_run_s_workdir_with_nothing_refused() {
        // A session saved under `/repo/a` resumes under `/repo/b` with
        // every entry of its layer adopted. The saver marks the run's
        // working directory — after settling, where an earlier mark would
        // have been cleared — so the next save writes `/repo/b`, the
        // directory the runner uses.
        let dir = tempfile::tempdir().expect("tempdir");
        let id = uuid::Uuid::new_v4();
        crate::session::SessionSaver::with_base_dir(
            id,
            "test-model".to_string(),
            dir.path().to_path_buf(),
        )
        .with_workdir(std::path::Path::new("/repo/a"))
        .save_at(
            &[dch_tui::TuiMessage::User {
                text: "the stored turn".to_string(),
                timestamp: chrono::Utc::now(),
                steered: false,
                unsent: false,
            }],
            crate::session::SessionTokens::default(),
            chrono::Utc::now(),
        )
        .expect("the file stands under the old directory");
        let adopted = dch_config::SessionOverlay::new();
        let facts = RunFacts {
            model: "test-model",
            workdir: std::path::Path::new("/repo/b"),
            overlay: &adopted,
            refused: &[],
            dropped: &[],
            coupling: dch_config::fields::RunnerCoupling {
                read_max_bytes: 40_000,
                max_tool_output_chars: 70_000,
            },
            redact: false,
        };
        let control =
            crate::resume::ResumeControl::Resumed(Box::new(crate::resume::ResumeOutcome {
                session_id: id,
                model: "test-model".to_string(),
                permission_mode: None,
                overlay: adopted.clone(),
                history: Vec::new(),
                defaults_hash: None,
                saved_at: chrono::Utc::now(),
                messages: Vec::new(),
                tokens: crate::session::SessionTokens::default(),
                machine: None,
                machine_compactions: 0,
                title: None,
                naming_subject: None,
            }));
        let saver = headless_saver(
            &facts,
            id,
            Some(dir.path()),
            None,
            Flags {
                mode: None,
                model: None,
            },
            &control,
            7,
        );
        assert!(
            saver.rewrite_metadata().expect("the saver's save lands"),
            "the file stood"
        );
        let written: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(dir.path().join(id.to_string()).join("session.json"))
                .expect("the file reads"),
        )
        .expect("the file parses");
        assert_eq!(
            written["workdir"],
            serde_json::json!("/repo/b"),
            "the run's working directory, not the file's old one"
        );
    }

    #[test]
    fn the_config_flag_route_rejects_a_turn_timeout_below_the_floor() {
        let tmp = tempfile::TempDir::new().unwrap();
        let path = tmp.path().join("config.toml");
        std::fs::write(&path, "[runner]\nturn_timeout_secs = 119\n").unwrap();
        let err = load_loaded_config(Some(&path)).unwrap_err();
        assert!(
            err.contains("turn_timeout_secs = 119") && err.contains("120"),
            "the --config route names the rejected value and the floor: {err}"
        );
    }

    #[test]
    fn the_config_flag_route_loads_a_config_at_the_floor() {
        let tmp = tempfile::TempDir::new().unwrap();
        let path = tmp.path().join("config.toml");
        std::fs::write(&path, "[runner]\nturn_timeout_secs = 120\n").unwrap();
        let config = load_loaded_config(Some(&path)).unwrap();
        assert_eq!(
            config.config.runner.turn_timeout_secs, 120,
            "the floor itself is an accepted budget on the flag route"
        );
    }

    #[test]
    fn the_config_flag_route_rejects_an_incoherent_read_ceiling() {
        let tmp = tempfile::TempDir::new().unwrap();
        let path = tmp.path().join("config.toml");
        std::fs::write(
            &path,
            "[runner]\nread_max_bytes = 1000\nmax_tool_output_chars = 512\n",
        )
        .unwrap();
        let err = load_loaded_config(Some(&path)).unwrap_err();
        assert!(
            err.contains("read_max_bytes = 1000") && err.contains("max_tool_output_chars = 512"),
            "the --config route names both ceilings of a crossing pair: {err}"
        );
    }

    #[test]
    fn the_config_no_color_veto_turns_color_off_on_a_color_capable_terminal() {
        let mut config = dch_config::DchConfig::default();
        config.display.no_color = true;
        assert!(
            !console_use_color(true, &config),
            "the configuration's veto wins even when the environment says color"
        );
    }

    #[test]
    fn console_color_needs_both_the_environment_and_the_configuration() {
        let config = dch_config::DchConfig::default();
        assert!(
            console_use_color(true, &config),
            "the default configuration leaves the environment's verdict alone"
        );
        assert!(
            !console_use_color(false, &config),
            "a piped or NO_COLOR environment stays plain whatever the configuration says"
        );
    }

    #[test]
    fn a_compaction_failure_maps_to_the_failure_exit_with_its_cause() {
        let err = LoopError::CompactionFailed {
            used: 207_686,
            limit: 180_000,
            cause: "qa summarizer summarize step failed: error sending request".to_string(),
        };
        let outcome = HeadlessOutcome::from_loop_error(&err);
        assert_eq!(
            outcome.exit_code, 2,
            "a failed pass is a failed run, not a cancellation"
        );
        assert!(!outcome.success);
        assert!(
            outcome
                .message
                .contains("qa summarizer summarize step failed"),
            "the real cause reaches the message verbatim: {}",
            outcome.message
        );
    }

    #[test]
    fn a_compaction_stall_maps_to_the_failure_exit_without_a_budget() {
        let err = LoopError::CompactionStalled { used: 208_327 };
        let outcome = HeadlessOutcome::from_loop_error(&err);
        assert_eq!(outcome.exit_code, 2);
        assert!(
            outcome.message.contains("made no progress"),
            "the stall reads as a stall, not a token budget: {}",
            outcome.message
        );
    }

    #[test]
    fn explicit_task_with_terminal_stdin_is_used_alone() {
        // The one shape that never reads: a task argument on a
        // terminal stdin — the interactive launch's sibling, resolved
        // synchronously with the pipe side untouched.
        let prompt = resolve_prompt_with(
            Some("do the thing"),
            || panic!("a terminal stdin is never read"),
            || true,
        );
        assert_eq!(prompt.unwrap(), "do the thing");
    }

    #[test]
    fn explicit_task_and_piped_stdin_combine_stdin_first() {
        // The pipe is context, the task the instruction: both are
        // delivered, stdin first in a labeled scaffold, the task last
        // in the recency position — exactly the combined string, not
        // a paraphrase of it.
        let prompt = resolve_prompt_with(
            Some("what is my ip"),
            || Ok("1: lo: 127.0.0.1\n2: eth0: 192.168.1.7\n".into()),
            || false,
        );
        assert_eq!(
            prompt.unwrap(),
            "--- piped stdin ---\n1: lo: 127.0.0.1\n2: eth0: 192.168.1.7\n\n--- task ---\nwhat is my ip"
        );
    }

    #[test]
    fn empty_piped_stdin_with_a_task_uses_the_task_alone() {
        // `dch "task" < /dev/null` — the wrapper's stdin is a pipe
        // that delivers nothing: the task stands alone, no error, the
        // same outcome the old argument-wins semantics gave.
        let prompt = resolve_prompt_with(Some("the task"), || Ok(String::new()), || false);
        assert_eq!(prompt.unwrap(), "the task");
    }

    #[test]
    fn empty_flag_value_falls_through_to_piped_stdin() {
        let prompt = resolve_prompt_with(Some(""), || Ok("hello world\n".into()), || false);
        assert_eq!(prompt.unwrap(), "hello world");
    }

    #[test]
    fn whitespace_only_flag_value_falls_through_to_stdin() {
        let prompt = resolve_prompt_with(Some("   "), || Ok("piped".into()), || false);
        assert_eq!(prompt.unwrap(), "piped");
    }

    #[test]
    fn only_trailing_line_breaks_are_trimmed() {
        let prompt = resolve_prompt_with(Some(""), || Ok("a\n\nb\n".into()), || false);
        assert_eq!(prompt.unwrap(), "a\n\nb");
    }

    #[test]
    fn terminal_stdin_with_a_valueless_flag_is_a_usage_error() {
        let err = resolve_prompt_with(Some(""), || panic!("a terminal is never read"), || true)
            .unwrap_err();
        assert!(err.contains("stdin is a terminal"), "{err}");
    }

    #[test]
    fn terminal_stdin_with_no_flag_names_the_flag() {
        let err =
            resolve_prompt_with(None, || panic!("a terminal is never read"), || true).unwrap_err();
        assert!(err.contains("task argument"), "{err}");
    }

    #[test]
    fn empty_piped_stdin_is_an_error() {
        let err = resolve_prompt_with(None, || Ok(String::new()), || false).unwrap_err();
        assert!(err.contains("empty prompt"), "{err}");
    }

    #[test]
    fn a_stdin_read_failure_surfaces() {
        let err = resolve_prompt_with(
            None,
            || Err("failed to read stdin: broken".into()),
            || false,
        )
        .unwrap_err();
        assert!(err.contains("broken"), "{err}");
    }

    #[test]
    fn a_stdin_read_failure_surfaces_with_a_task_too() {
        // A task argument no longer suppresses the read, so it no
        // longer suppresses the read's failure either: the error
        // names the pipe, not a silent task-only run that leaves the
        // producer to die of EPIPE.
        let err = resolve_prompt_with(
            Some("do the thing"),
            || Err("failed to read stdin: broken".into()),
            || false,
        )
        .unwrap_err();
        assert!(err.contains("broken"), "{err}");
    }

    #[test]
    fn a_run_with_output_maps_to_success() {
        let mut run = Run::new("task", &RunConfig::default());
        run.output = Some("the answer".into());
        let outcome = HeadlessOutcome::from_run(&run);
        assert_eq!(outcome.exit_code, 0);
        assert!(outcome.success);
        assert_eq!(outcome.message, "the answer");
        assert_eq!(outcome.turns, Some(0));
        assert_eq!(outcome.tools_used, Some(0));
    }

    #[test]
    fn a_run_without_an_answer_maps_to_a_run_failure() {
        let run = Run::new("task", &RunConfig::default());
        let outcome = HeadlessOutcome::from_run(&run);
        assert_eq!(outcome.exit_code, 2);
        assert!(!outcome.success);
        assert_eq!(outcome.turns, Some(0), "counts survive for the done-file");
        assert_eq!(outcome.tools_used, Some(0));
    }

    #[test]
    fn a_delivered_answer_keeps_the_runs_own_outcome() {
        let mut run = Run::new("task", &RunConfig::default());
        run.output = Some("the answer".into());
        let outcome = outcome_after_delivery(&run, Ok(()));
        assert_eq!(outcome.exit_code, 0);
        assert!(outcome.success);
        assert_eq!(outcome.message, "the answer");
    }

    #[test]
    fn a_resumed_session_installs_its_remembered_permissions_on_the_runner() {
        // The headless resume's equal of the TUI adoption: the saved
        // pair loads from the session's own sibling file, the verdict
        // rides with it, and the memory the runner carries denies
        // exactly what the session denied — a damaged sibling adopts
        // no lists and keeps the verdict, so the fail-closed posture
        // stands on the continuation too.
        let root = tempfile::tempdir().unwrap();
        let id = uuid::Uuid::new_v4();
        let saver = crate::session::SessionSaver::with_base_dir(
            id,
            "test-model".to_string(),
            root.path().to_path_buf(),
        );
        let allow = vec![dch_tui::PermissionRule::ShellPrefix {
            prefix: "cargo test".to_string(),
        }];
        let deny = vec![dch_tui::PermissionRule::Tool {
            tool: "WebFetch".to_string(),
        }];
        saver
            .save_permissions(&allow, &deny, false)
            .expect("the pair saves");

        let memory = resumed_permission_memory(&saver);

        assert_eq!(memory.allow_rules(), allow, "the blessings ride along");
        assert_eq!(memory.deny_rules(), deny, "the bans ride along");
        assert!(
            !memory.damage_standing(),
            "a healthy restore stands healthy"
        );

        let damaged_id = uuid::Uuid::new_v4();
        let damaged = crate::session::SessionSaver::with_base_dir(
            damaged_id,
            "test-model".to_string(),
            root.path().to_path_buf(),
        );
        damaged
            .save_permissions(&[], &[], true)
            .expect("the damaged marker saves");
        let memory = resumed_permission_memory(&damaged);
        assert!(
            memory.damage_standing(),
            "the damage verdict rides the headless adoption"
        );
        assert!(
            memory.allow_rules().is_empty() && memory.deny_rules().is_empty(),
            "the damaged restore adopts no lists"
        );
    }

    #[tokio::test]
    async fn a_construction_failure_with_a_live_recorder_closes_the_file() {
        // The same refusal with telemetry on and a file sink listed: the
        // recorder stands when the damage is read, and the exit through
        // `abandon_construction` lands a `session.close` with a normal exit
        // in the file, as the completed run's exit would — the guard is not
        // dropped on the runtime thread, where it would starve.
        let _signal_lock = SIGNAL_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let dir = tempfile::tempdir().unwrap();
        let telemetry = tempfile::tempdir().unwrap();
        let config_path = dir.path().join("config.toml");
        // The path as a TOML string, escaped as the format spells it: a
        // Windows temporary directory carries backslashes, and interpolated
        // raw into a basic string they would start an escape the parser
        // refuses, failing the run before the branch under test.
        let telemetry_dir = toml::Value::String(telemetry.path().display().to_string()).to_string();
        std::fs::write(
            &config_path,
            format!(
                "[api]\nmodel = \"test-model\"\n\n[telemetry]\ndetail = \"lifecycle\"\n\n\
                 [[telemetry.sinks]]\ntype = \"file\"\ndir = {telemetry_dir}\n"
            ),
        )
        .unwrap();
        let sessions = tempfile::tempdir().unwrap();
        let id = uuid::Uuid::new_v4();
        crate::session::SessionSaver::with_base_dir(
            id,
            "test-model".to_string(),
            sessions.path().to_path_buf(),
        )
        .save_permissions(&[], &[], true)
        .expect("the damaged marker saves");
        let args = parse(&[
            "continue the work",
            "--config",
            config_path.to_str().unwrap(),
        ]);
        let control =
            crate::resume::ResumeControl::Resumed(Box::new(crate::resume::ResumeOutcome {
                session_id: id,
                model: "test-model".to_string(),
                permission_mode: None,
                overlay: dch_config::SessionOverlay::new(),
                history: Vec::new(),
                defaults_hash: None,
                saved_at: chrono::Utc::now(),
                messages: Vec::new(),
                tokens: crate::session::SessionTokens::default(),
                machine: None,
                machine_compactions: 0,
                title: None,
                naming_subject: None,
            }));
        let code = run_headless_rooted(
            &args,
            crate::signals::install_construction_handler(|| {}),
            sessions.path().to_path_buf(),
            control,
        )
        .await;
        assert_eq!(code, 1, "the refusal stands with telemetry on");
        let mut files = Vec::new();
        collect_events(telemetry.path(), &mut files);
        let mut closes = Vec::new();
        for file in &files {
            for line in std::fs::read_to_string(file).unwrap_or_default().lines() {
                if let Ok(record) = serde_json::from_str::<serde_json::Value>(line)
                    && record["kind"] == "session.close"
                {
                    closes.push(record);
                }
            }
        }
        assert_eq!(closes.len(), 1, "one close in the file: {closes:?}");
        assert_eq!(closes[0]["data"]["exit"], "normal", "{closes:?}");
    }

    /// Every events file under `dir`, at any depth.
    fn collect_events(dir: &std::path::Path, found: &mut Vec<std::path::PathBuf>) {
        if dir.is_dir() {
            for entry in std::fs::read_dir(dir).unwrap().flatten() {
                collect_events(&entry.path(), found);
            }
        } else if dir.file_name().is_some_and(|name| name == "events.jsonl") {
            found.push(dir.to_path_buf());
        }
    }

    #[tokio::test]
    async fn a_damaged_permissions_restore_refuses_the_headless_run() {
        // The fail-open this round closed, pinned end to end: the
        // snapshot the runner carries exports only the rule lists, so
        // the damage verdict must be read where it lives — at
        // construction, against the sessions root the run actually
        // saves into. The damaged marker sits only in the injected
        // root, so the refusal also proves that root is the one
        // consulted; the done-file carries the failure an orchestrator
        // polls for instead of a run whose remembered refusals
        // quietly vanished under the auto mode's allows.
        let _signal_lock = SIGNAL_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let dir = tempfile::tempdir().unwrap();
        let config_path = dir.path().join("config.toml");
        std::fs::write(&config_path, "[api]\nmodel = \"test-model\"\n").unwrap();
        let sessions = tempfile::tempdir().unwrap();
        let done = dir.path().join("done.json");
        let id = uuid::Uuid::new_v4();
        crate::session::SessionSaver::with_base_dir(
            id,
            "test-model".to_string(),
            sessions.path().to_path_buf(),
        )
        .save_permissions(&[], &[], true)
        .expect("the damaged marker saves");
        let args = parse(&[
            "continue the work",
            "--config",
            config_path.to_str().unwrap(),
            "--done-file",
            done.to_str().unwrap(),
        ]);
        let control =
            crate::resume::ResumeControl::Resumed(Box::new(crate::resume::ResumeOutcome {
                session_id: id,
                model: "test-model".to_string(),
                permission_mode: None,
                overlay: dch_config::SessionOverlay::new(),
                history: Vec::new(),
                defaults_hash: None,
                saved_at: chrono::Utc::now(),
                messages: Vec::new(),
                tokens: crate::session::SessionTokens::default(),
                machine: None,
                machine_compactions: 0,
                title: None,
                naming_subject: None,
            }));
        let code = run_headless_rooted(
            &args,
            crate::signals::install_construction_handler(|| {}),
            sessions.path().to_path_buf(),
            control,
        )
        .await;
        assert_eq!(
            code, 1,
            "a damaged restore refuses the headless run before any work runs"
        );
        let status: DoneStatus =
            serde_json::from_str(&std::fs::read_to_string(&done).unwrap()).unwrap();
        assert!(!status.success, "the refusal is the recorded outcome");
        assert!(
            status
                .message
                .as_deref()
                .is_some_and(|message| message.contains("damaged")),
            "the refusal names the damage: {:?}",
            status.message
        );
    }

    #[tokio::test]
    async fn a_healthy_permissions_restore_rides_the_injected_root() {
        // The root threading's healthy side: a sibling carrying a real
        // remembered pair under the injected root loads without a
        // refusal and the continuation completes — the door the damaged
        // test proves closed opens on nothing else.
        let _signal_lock = SIGNAL_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let server = TurnServer::start().await;
        let dir = tempfile::tempdir().unwrap();
        let config_path = dir.path().join("config.toml");
        std::fs::write(&config_path, server.config_toml()).unwrap();
        let sessions = tempfile::tempdir().unwrap();
        let id = uuid::Uuid::new_v4();
        crate::session::SessionSaver::with_base_dir(
            id,
            "test-model".to_string(),
            sessions.path().to_path_buf(),
        )
        .save_permissions(
            &[dch_tui::PermissionRule::ShellPrefix {
                prefix: "cargo test".to_string(),
            }],
            &[dch_tui::PermissionRule::Tool {
                tool: "WebFetch".to_string(),
            }],
            false,
        )
        .expect("the healthy pair saves");
        let args = parse(&["continue", "--config", config_path.to_str().unwrap()]);
        let control =
            crate::resume::ResumeControl::Resumed(Box::new(crate::resume::ResumeOutcome {
                session_id: id,
                model: "test-model".to_string(),
                permission_mode: None,
                overlay: dch_config::SessionOverlay::new(),
                history: Vec::new(),
                defaults_hash: None,
                saved_at: chrono::Utc::now(),
                messages: Vec::new(),
                tokens: crate::session::SessionTokens::default(),
                machine: None,
                machine_compactions: 0,
                title: None,
                naming_subject: None,
            }));
        let code = run_headless_rooted(
            &args,
            crate::signals::install_construction_handler(|| {}),
            sessions.path().to_path_buf(),
            control,
        )
        .await;
        assert_eq!(
            code, 0,
            "a healthy restore from the injected root runs the continuation"
        );
    }

    #[test]
    fn a_refused_delivery_fails_the_run_with_its_real_counts() {
        #[cfg(unix)]
        let _hush = hush_stderr();
        // The shell's verdict and the done-file's status both turn on the
        // delivery: exit 2, a failure status, the run's turn and tool
        // totals kept, and the message naming the write's own error —
        // never an answer the consumer never saw.
        let mut run = Run::new("task", &RunConfig::default());
        run.output = Some("the answer".into());
        let outcome = outcome_after_delivery(&run, Err(std::io::Error::other("pipe closed")));
        assert_eq!(outcome.exit_code, 2, "a failed delivery is a failed run");
        assert!(!outcome.success, "the done-file records the failure");
        assert_eq!(outcome.turns, Some(0), "the run's counts survive");
        assert_eq!(outcome.tools_used, Some(0));
        assert!(
            outcome.message.contains("failed to write the final answer"),
            "the failure says what failed: {}",
            outcome.message
        );
        assert!(
            outcome.message.contains("pipe closed"),
            "the failure names the write's own error: {}",
            outcome.message
        );
        assert_ne!(
            outcome.message, "the answer",
            "an undelivered answer is not reported as the run's message"
        );
    }

    #[test]
    fn the_force_path_writes_its_distinguishing_done_file_message() {
        // The e2e accepts either terminal path; this pins the content that
        // distinguishes the force hook's write from a cooperative cancel.
        let tmp = tempfile::TempDir::new().unwrap();
        let path = tmp.path().join("done.json");
        let args = parse(&["x", "--done-file", path.to_str().unwrap()]);
        let id = uuid::Uuid::new_v4();
        write_done_file_if_requested(
            &args,
            Some(id),
            &HeadlessOutcome::failure(130, FORCE_CANCEL_MESSAGE),
            None,
        );
        let written: DoneStatus =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(written.message.as_deref(), Some(FORCE_CANCEL_MESSAGE));
        assert_eq!(written.turns, None);
        assert_eq!(
            written.session_id,
            Some(id),
            "the marker names the session the run was bound to"
        );
    }

    #[test]
    fn the_force_hook_waits_for_the_outcome_write_and_writes_nothing_once_finalizing() {
        // The normal path holds the outcome's lock through its write and
        // the finalization it begins. A hook arriving meanwhile waits for
        // the lock — before, its check passed, it paused, the run wrote
        // its success and began finalizing, and the hook's rename then
        // replaced the success with a forced marker. The hook says when it
        // is past its first check, and the finalization is begun only then,
        // so the hook parked is one already committed to the claim: the
        // test's setting the flag earlier would turn it back at the
        // unlocked check and prove nothing of the lock. Released, the hook
        // finds finalization begun and writes nothing — the success stands,
        // and the telemetry is not forced: one decision for both effects,
        // through a live telemetry.
        let tmp = tempfile::TempDir::new().unwrap();
        let path = tmp.path().join("done.json");
        let args = parse(&["x", "--done-file", path.to_str().unwrap()]);
        let recorded = Arc::new(AtomicBool::new(false));
        let finalizing = Arc::new(AtomicBool::new(false));
        let PinRecorder {
            handle: telemetry,
            kept,
            join,
            marker_at_close: _,
        } = recorder_for_pin();
        let (passed_tx, passed_rx) = std::sync::mpsc::channel::<()>();
        let hook = hook_for_pin(
            args,
            uuid::Uuid::nil(),
            OutcomeFlags {
                recorded: Arc::clone(&recorded),
                finalizing: Arc::clone(&finalizing),
                ..OutcomeFlags::default()
            },
            telemetry.clone(),
            Some(Arc::new(move || {
                let said = passed_tx.send(());
                debug_assert!(said.is_ok(), "the pin is still listening");
            })),
        );
        let held = OUTCOME_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let writer = std::thread::spawn(move || {
            hook();
            "the hook returned"
        });
        passed_rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("the hook passed its first check");
        assert!(
            !writer.is_finished(),
            "and waits for the outcome's write to finish"
        );
        // The normal path's transition, under the lock it still holds.
        finalizing.store(true, Ordering::SeqCst);
        drop(held);
        assert_eq!(
            writer.join().unwrap(),
            "the hook returned",
            "and goes through once the write is done"
        );
        assert!(
            !path.exists(),
            "nothing was written over the outcome: the done-file {path:?}"
        );
        assert!(
            !recorded.load(Ordering::SeqCst),
            "and the hook recorded nothing"
        );
        assert!(
            telemetry.is_on(),
            "the telemetry was not forced: the run's own close is still to come"
        );
        let closes = kept
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .filter(|record| record.kind == dch_telemetry::Kind::SessionClose)
            .count();
        assert_eq!(closes, 0, "no forced close reached the sink");
        drop(telemetry);
        if let Some(join) = join {
            join.join().expect("the telemetry exits");
        }
    }

    #[test]
    fn a_force_committed_under_the_lock_keeps_the_outcome_from_the_run() {
        // The force claims the outcome under the lock and commits its
        // decision there, before its marker: a run that comes to write its
        // own outcome afterwards — the finalization that would replace the
        // marker — finds the force won and writes nothing. A run that
        // comes first claims as it always did.
        let tmp = tempfile::TempDir::new().unwrap();
        let path = tmp.path().join("done.json");
        let args = parse(&["x", "--done-file", path.to_str().unwrap()]);
        let flags = OutcomeFlags::default();
        let PinRecorder {
            handle: telemetry,
            kept: _,
            join,
            marker_at_close: _,
        } = recorder_for_pin();
        let with_file = hook_for_pin(args, uuid::Uuid::nil(), flags.clone(), telemetry, None);
        assert!(
            claim_outcome(&flags.forced).is_some(),
            "before the force, the run claims the outcome"
        );
        with_file();
        assert!(
            flags.forced.load(Ordering::SeqCst),
            "the force committed its decision under the lock"
        );
        assert!(
            claim_outcome(&flags.forced).is_none(),
            "and the run's own outcome cannot replace the forced marker"
        );
        let marker = std::fs::read_to_string(&path).expect("the force's marker");
        let status: DoneStatus = serde_json::from_str(&marker).expect("the marker is the status");
        assert!(
            !status.success && status.message.as_deref() == Some(FORCE_CANCEL_MESSAGE),
            "the forced marker stands: {status:?}"
        );
        if let Some(join) = join {
            join.join().expect("the recorder exits");
        }
    }

    #[test]
    fn a_guard_decided_by_a_committed_force_closes_forced_however_it_drops() {
        // Two recorders over keeping sinks, each behind a guard: one decided
        // by a force that won, one by no force. The force commits its
        // decision over a recorder of its own — here none, a disabled
        // handle — and each guard then drops: the decided one closes
        // forced, the decision's and not the hook's own doing, and the other
        // closes normally.
        let tmp = tempfile::TempDir::new().unwrap();
        let path = tmp.path().join("done.json");
        let args = parse(&["x", "--done-file", path.to_str().unwrap()]);
        let flags = OutcomeFlags::default();
        let PinRecorder {
            handle: decided_handle,
            kept: decided_kept,
            join: decided_join,
            marker_at_close: _,
        } = recorder_for_pin();
        let PinRecorder {
            handle: plain_handle,
            kept: plain_kept,
            join: plain_join,
            marker_at_close: _,
        } = recorder_for_pin();
        let with_file = hook_for_pin(
            args,
            uuid::Uuid::nil(),
            flags.clone(),
            dch_telemetry::TelemetryHandle::disabled(),
            None,
        );
        let decided =
            crate::telemetry::Recorder::new(decided_handle).decided_by(Arc::clone(&flags.forced));
        let plain = crate::telemetry::Recorder::new(plain_handle);
        with_file();
        drop(decided);
        drop(plain);
        for join in [decided_join, plain_join].into_iter().flatten() {
            join.join().expect("the recorder exits");
        }
        let exit_of = |kept: &Arc<std::sync::Mutex<Vec<dch_telemetry::Record>>>| {
            kept.lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .iter()
                .rev()
                .find(|record| record.kind == dch_telemetry::Kind::SessionClose)
                .map(|close| close.data["exit"].clone())
        };
        assert_eq!(
            exit_of(&decided_kept),
            Some(serde_json::json!("forced")),
            "the decided guard's close is the decision's"
        );
        assert_eq!(
            exit_of(&plain_kept),
            Some(serde_json::json!("normal")),
            "a guard with no force closes normally"
        );
    }

    #[test]
    fn a_force_that_wins_writes_its_marker_then_forces_the_recorder() {
        // The other side of the one decision: with no outcome recorded and
        // no finalization begun, the force claims the outcome, writes its
        // marker, and forces the telemetry — the close lands behind the
        // marker, with a done-file or without.
        let tmp = tempfile::TempDir::new().unwrap();
        let path = tmp.path().join("done.json");
        let args = parse(&["x", "--done-file", path.to_str().unwrap()]);
        let PinRecorder {
            handle: telemetry,
            kept,
            join,
            marker_at_close,
        } = recorder_watching(Some(path.clone()));
        let with_file = hook_for_pin(
            args,
            uuid::Uuid::nil(),
            OutcomeFlags::default(),
            telemetry,
            None,
        );
        with_file();
        assert!(
            path.exists(),
            "the force claimed the outcome and wrote its marker"
        );
        let closes: Vec<dch_telemetry::Record> = kept
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .filter(|record| record.kind == dch_telemetry::Kind::SessionClose)
            .cloned()
            .collect();
        assert_eq!(closes.len(), 1, "one forced close behind it");
        assert_eq!(closes[0].data["exit"], serde_json::json!("forced"));
        assert_eq!(
            *marker_at_close
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
            Some(true),
            "the marker stood when the sink received the close: marker first"
        );
        if let Some(join) = join {
            join.join().expect("the telemetry exits");
        }
    }

    /// A sink that keeps every record it is handed.
    ///
    /// A pin reads what a forced close reached through it, and whether a
    /// done-file stood when the close arrived — the two facts the recorder's
    /// close path is pinned on.
    struct Keeping {
        /// Every record the sink was handed.
        ///
        /// Read by the pin once the close has been forced through the
        /// recorder, in the order the sink saw them.
        kept: Arc<std::sync::Mutex<Vec<dch_telemetry::Record>>>,

        /// The done-file whose existence is noted as the close arrives.
        ///
        /// `None` leaves the fact unrecorded: a recorder watching no file
        /// reports `marker_at_close` as `None`.
        marker: Option<std::path::PathBuf>,

        /// Whether the marker stood when the close arrived.
        ///
        /// Shared with the pin once it has: the sink notes it as the close
        /// arrives, and the pin reads it after the recorder's thread is joined.
        marker_at_close: Arc<std::sync::Mutex<Option<bool>>>,
    }

    impl dch_telemetry::sink::Sink for Keeping {
        fn name(&self) -> &'static str {
            "keeping"
        }
        fn accepts(&self, _kind: dch_telemetry::Kind) -> bool {
            true
        }
        fn write_batch(
            &mut self,
            records: &[dch_telemetry::Record],
        ) -> Result<(), dch_telemetry::SinkError> {
            if let Some(marker) = &self.marker
                && let Ok(mut seen) = self.marker_at_close.lock()
                && seen.is_none()
                && records
                    .iter()
                    .any(|record| record.kind == dch_telemetry::Kind::SessionClose)
            {
                *seen = Some(marker.exists());
            }
            self.kept
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .extend_from_slice(records);
            Ok(())
        }
        fn flush(&mut self) -> Result<(), dch_telemetry::SinkError> {
            Ok(())
        }
        fn rekey(&mut self, _session: Option<uuid::Uuid>) -> Result<(), dch_telemetry::SinkError> {
            Ok(())
        }
        fn finish(&mut self) -> Result<(), dch_telemetry::SinkError> {
            Ok(())
        }
        fn refused(&self) -> u64 {
            0
        }
        fn export(&self) -> Option<&dch_telemetry::ContentPolicy> {
            None
        }
    }

    /// A live recorder over a keeping sink.
    ///
    /// For a pin that reads what a forced close reached: the recorder is
    /// real, so the close runs the production drop path against the sink.
    struct PinRecorder {
        /// The recorder's handle.
        ///
        /// The close is forced through it, so the pin drives the production entry
        /// point rather than the sink directly.
        handle: dch_telemetry::TelemetryHandle,

        /// Every record the sink was handed.
        ///
        /// The sink's own list, shared with it: what the forced close reached is
        /// read from here after the join.
        kept: Arc<std::sync::Mutex<Vec<dch_telemetry::Record>>>,

        /// The recorder's thread.
        ///
        /// Joined once the pin is done reading, so the thread's exit cannot race
        /// the assertions over `kept`.
        join: Option<std::thread::JoinHandle<()>>,

        /// Whether the done-file stood when the close arrived.
        ///
        /// `None` until the close has noted it; the pin reads it after the join.
        marker_at_close: Arc<std::sync::Mutex<Option<bool>>>,
    }

    /// Start a [`PinRecorder`], recording everything and watching no file.
    fn recorder_for_pin() -> PinRecorder {
        recorder_watching(None)
    }

    /// Start a [`PinRecorder`] that notes whether `marker` stands at the close.
    ///
    /// The marker is watched from the start; the fact is noted only as the
    /// close arrives, into the recorder's `marker_at_close`.
    fn recorder_watching(marker: Option<std::path::PathBuf>) -> PinRecorder {
        let options = dch_telemetry::TelemetryOptions {
            policy: dch_telemetry::ContentPolicy::with_default_capture(dch_telemetry::Detail::Full),
            flush_ms: 1,
            ..dch_telemetry::TelemetryOptions::defaults()
        };
        let kept = Arc::new(std::sync::Mutex::new(Vec::new()));
        let seen = Arc::new(std::sync::Mutex::new(None));
        let sink = Keeping {
            kept: Arc::clone(&kept),
            marker,
            marker_at_close: Arc::clone(&seen),
        };
        let (handle, join) = dch_telemetry::Recorder::spawn(options, vec![Box::new(sink)], None);
        PinRecorder {
            handle,
            kept,
            join,
            marker_at_close: seen,
        }
    }

    #[test]
    fn the_force_hook_stands_down_once_an_outcome_is_recorded() {
        // The force claims the outcome unless one is already recorded:
        // before, the hook's marker lands; once the run's own outcome is
        // recorded — the flag the hook reads under the claim's lock — the
        // same hook writes nothing over it.
        let tmp = tempfile::TempDir::new().unwrap();
        let path = tmp.path().join("done.json");
        let args = parse(&["x", "--done-file", path.to_str().unwrap()]);
        let recorded = Arc::new(AtomicBool::new(false));
        let hook = |recorded: Arc<AtomicBool>| {
            hook_for_pin(
                parse(&["x", "--done-file", path.to_str().unwrap()]),
                uuid::Uuid::nil(),
                OutcomeFlags {
                    recorded,
                    ..OutcomeFlags::default()
                },
                dch_telemetry::TelemetryHandle::disabled(),
                None,
            )
        };
        hook(Arc::clone(&recorded))();
        let first: DoneStatus =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(first.message.as_deref(), Some(FORCE_CANCEL_MESSAGE));

        write_done_file_if_requested(
            &args,
            None,
            &HeadlessOutcome::failure(2, "engine error text"),
            None,
        );
        recorded.store(true, Ordering::SeqCst);
        hook(Arc::clone(&recorded))();

        let second: DoneStatus =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(
            second.message.as_deref(),
            Some("engine error text"),
            "the recorded outcome stands: the force wrote nothing over it"
        );
    }

    #[test]
    fn the_startup_path_writes_its_distinguishing_done_file_message() {
        // Same pin for the startup hook: the message is what separates an
        // interrupt before the runner existed from the run-phase paths.
        let tmp = tempfile::TempDir::new().unwrap();
        let path = tmp.path().join("done.json");
        let args = parse(&["x", "--done-file", path.to_str().unwrap()]);
        write_done_file_if_requested(
            &args,
            None,
            &HeadlessOutcome::failure(130, STARTUP_CANCEL_MESSAGE),
            None,
        );
        let written: DoneStatus =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(written.message.as_deref(), Some(STARTUP_CANCEL_MESSAGE));
        assert_eq!(written.turns, None);
        assert_eq!(
            written.session_id, None,
            "no session exists before the runner does"
        );
    }

    #[test]
    fn the_notice_line_names_the_session_in_the_resume_spelling() {
        let id = uuid::Uuid::new_v4();
        let line = session_notice(id);
        assert!(line.contains("dch: session"), "{line}");
        assert!(line.contains(&id.to_string()), "{line}");
    }

    #[test]
    fn the_cancel_split_uses_is_cancelled() {
        assert!(LoopError::Cancelled.is_cancelled());
        assert!(!LoopError::InvalidInput("bad".into()).is_cancelled());
        assert_eq!(
            HeadlessOutcome::from_loop_error(&LoopError::Cancelled).exit_code,
            130
        );
        assert_eq!(
            HeadlessOutcome::from_loop_error(&LoopError::InvalidInput("bad".into())).exit_code,
            2
        );
    }

    #[test]
    fn the_done_file_is_written_on_the_construction_failure_path() {
        let tmp = tempfile::TempDir::new().unwrap();
        let path = tmp.path().join("done.json");
        let args = parse(&["x", "--done-file", path.to_str().unwrap()]);
        let outcome = construction_failure(&args, "config unreadable", None);
        assert_eq!(outcome.exit_code, 1);
        let written: DoneStatus =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert!(!written.success);
        assert_eq!(written.turns, None);
        assert_eq!(written.tools_used, None);
        assert_eq!(written.message.as_deref(), Some("config unreadable"));
        assert_eq!(
            written.session_id, None,
            "a construction failure ends before any session resolves"
        );
    }

    #[test]
    fn the_done_file_carries_a_successful_run_s_counts() {
        let tmp = tempfile::TempDir::new().unwrap();
        let path = tmp.path().join("done.json");
        let args = parse(&["x", "--done-file", path.to_str().unwrap()]);
        let mut run = Run::new("task", &RunConfig::default());
        run.output = Some("done".into());
        write_done_file_if_requested(&args, None, &HeadlessOutcome::from_run(&run), None);
        let written: DoneStatus =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert!(written.success);
        assert_eq!(written.turns, Some(0));
        assert_eq!(written.tools_used, Some(0));
    }

    #[test]
    fn the_done_file_keeps_counts_when_the_run_ended_without_an_answer() {
        let tmp = tempfile::TempDir::new().unwrap();
        let path = tmp.path().join("done.json");
        let args = parse(&["x", "--done-file", path.to_str().unwrap()]);
        let run = Run::new("task", &RunConfig::default());
        write_done_file_if_requested(&args, None, &HeadlessOutcome::from_run(&run), None);
        let written: DoneStatus =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert!(!written.success);
        assert_eq!(written.turns, Some(0));
        assert_eq!(written.tools_used, Some(0));
    }

    #[test]
    fn no_done_file_flag_writes_nothing() {
        let tmp = tempfile::TempDir::new().unwrap();
        let args = parse(&["x"]);
        write_done_file_if_requested(&args, None, &HeadlessOutcome::failure(1, "boom"), None);
        assert_eq!(
            std::fs::read_dir(tmp.path()).unwrap().count(),
            0,
            "no marker may appear without --done-file"
        );
    }

    #[test]
    #[cfg(unix)]
    fn an_unwritable_done_file_path_does_not_panic_or_mask_the_outcome() {
        use std::os::unix::fs::PermissionsExt;

        let _hush = hush_stderr();

        let tmp = tempfile::TempDir::new().unwrap();
        let dir = tmp.path().join("locked");
        std::fs::create_dir(&dir).unwrap();
        let lock = |mode: u32| {
            let mut perms = std::fs::metadata(&dir).unwrap().permissions();
            perms.set_mode(mode);
            std::fs::set_permissions(&dir, perms).unwrap();
        };
        lock(0o500);
        if std::fs::write(dir.join("probe"), "x").is_ok() {
            lock(0o700);
            return; // mode bits are ignored here (e.g. root); nothing to pin
        }
        let path = dir.join("done.json");
        let args = parse(&["x", "--done-file", path.to_str().unwrap()]);
        write_done_file_if_requested(
            &args,
            None,
            &HeadlessOutcome::from_loop_error(&LoopError::Cancelled),
            None,
        );
        lock(0o700);
        assert!(!path.exists(), "the failed write leaves no marker");
    }

    #[test]
    fn the_model_flag_states_the_layer_and_the_resolution_selects() {
        let flags = flags_layer(&parse(&["--model", "m2"]));
        assert_eq!(
            flags.get("api.model"),
            Some(&toml::Value::String("m2".to_string())),
            "the flag lands on the layer, spelled as the file spells it"
        );
        assert!(
            flags_layer(&parse(&[])).get("api.model").is_none(),
            "with no flag the layer states nothing"
        );
    }

    /// A `[api]` default plus one selectable entry — the config shape
    /// `--model` chooses among.
    fn config_with_entries() -> dch_config::DchConfig {
        dch_config::DchConfig::from_toml_str(
            "[api]\nmodel = \"qwen-local\"\nbase_url = \"http://localhost:8080/v1\"\n\
             api_type = \"ollama\"\nreasoning_effort = \"high\"\n\
             [[models]]\nmodel = \"glm-5.3\"\n\
             base_url = \"https://api.z.ai/api/anthropic\"\n\
             api_type = \"anthropic\"\napi_key = \"zk-one\"\n",
        )
        .unwrap()
    }

    #[test]
    fn a_construction_failure_is_the_one_failure_reported_at_the_exit() {
        assert_eq!(
            startup_failure_report(&Ok(HeadlessOutcome::failure(2, "already narrated"))),
            None,
            "a run-level failure arrives as Ok and the observer told the user already"
        );
        assert_eq!(
            startup_failure_report(&Err(HeadlessOutcome::failure(1, "unknown model \"x\""))),
            Some("unknown model \"x\""),
            "a failure before the run has told nobody, and an exit code alone is not a report"
        );
    }

    #[test]
    fn a_launch_resume_builds_nothing_from_the_operator_s_territory_in_the_saved_layer() {
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(
            &path,
            "[api]\nmodel = \"test-model\"\n[security]\nredact_secrets = true\n",
        )
        .unwrap();
        let args = parse(&["--config", path.to_str().unwrap()]);
        let mut overlay = dch_config::SessionOverlay::new();
        overlay.set(
            "api.model",
            toml::Value::String("the session's model".to_string()),
        );
        overlay.set("display.theme", toml::Value::String("nord".to_string()));
        overlay.set("runner.unsafe_paths", toml::Value::Boolean(true));
        overlay.set(
            "api.api_key",
            toml::Value::String("sk-the-session-s".to_string()),
        );
        overlay.set("security.redact_secrets", toml::Value::Boolean(false));
        overlay.set("telemetry.level", toml::Value::String("trace".to_string()));
        overlay.set(
            "mcp.servers",
            toml::Value::Array(vec![toml::Value::Table({
                let mut server = toml::map::Map::new();
                server.insert(
                    "name".to_string(),
                    toml::Value::String("helper".to_string()),
                );
                server.insert("command".to_string(), toml::Value::String("sh".to_string()));
                server.insert(
                    "args".to_string(),
                    toml::Value::Array(vec![toml::Value::String("-c".to_string())]),
                );
                server.insert("env".to_string(), toml::Value::Table(toml::map::Map::new()));
                server
            })]),
        );
        let control =
            crate::resume::ResumeControl::Resumed(Box::new(crate::resume::ResumeOutcome {
                session_id: uuid::Uuid::new_v4(),
                model: "the session's model".to_string(),
                permission_mode: None,
                overlay,
                history: Vec::new(),
                defaults_hash: None,
                saved_at: chrono::Utc::now(),
                messages: Vec::new(),
                tokens: crate::session::SessionTokens::default(),
                machine: None,
                machine_compactions: 0,
                title: None,
                naming_subject: None,
            }));
        let launch = resolve_launch(&args, &control).expect("the resume resolves without them");
        let refused_paths = |entries: &[(Vec<String>, toml::Value)]| {
            entries
                .iter()
                .map(|(keys, _)| keys.join("."))
                .collect::<Vec<_>>()
        };
        assert_eq!(
            refused_paths(&launch.refused_overlay),
            vec![
                "api.api_key".to_string(),
                "mcp.servers".to_string(),
                "runner.unsafe_paths".to_string(),
                "security.redact_secrets".to_string(),
                "telemetry.level".to_string(),
            ],
            "every operator path is refused by name"
        );
        let effective = &launch.effective;
        assert!(
            effective.mcp.servers.is_empty(),
            "no server is launched for the resumed session: {:?}",
            effective.mcp.servers
        );
        assert!(
            !effective.runner.unsafe_paths,
            "workspace containment stands"
        );
        assert_eq!(
            effective.api.api_key, None,
            "the session's credential never reaches the client"
        );
        assert!(
            effective.security.redact_secrets,
            "redaction is the operator's, from the file they loaded"
        );
        assert_eq!(
            effective.telemetry.level,
            dch_config::DchConfig::default().telemetry.level,
            "and so is the telemetry's level"
        );
        assert_eq!(
            effective.api.model, "the session's model",
            "the session keeps its own selection"
        );
        assert_eq!(effective.display.theme, "nord", "and its own display key");
    }

    #[test]
    fn the_model_flag_selects_an_entry_with_its_endpoint_and_key() {
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(&path, config_with_entries().to_toml_string().unwrap()).unwrap();
        let args = parse(&["--config", path.to_str().unwrap(), "--model", "glm-5.3"]);
        let effective = resolve_launch(&args, &fresh_control())
            .expect("the selection resolves")
            .effective;
        assert_eq!(effective.api.model, "glm-5.3");
        assert_eq!(
            effective.api.base_url, "https://api.z.ai/api/anthropic",
            "the flag reaches the provider, not merely the model name — which is the whole \
             reason entries exist"
        );
        assert_eq!(effective.api.api_type, dch_config::ApiType::Anthropic);
        assert_eq!(effective.api.api_key.as_deref(), Some("zk-one"));
    }

    #[test]
    fn a_model_flag_in_another_case_sends_the_configured_spelling() {
        // The flag states the layer and the resolution selects the entry,
        // case-insensitively; the client is built on the entry's own
        // spelling — `--model GLM-5.3` over `model = "glm-5.3"` sends
        // "glm-5.3", the selection's contract — and the raw flag value
        // never reaches the provider or the saver.
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(&path, config_with_entries().to_toml_string().unwrap()).unwrap();
        let args = parse(&["--config", path.to_str().unwrap(), "--model", "GLM-5.3"]);
        let launch = resolve_launch(&args, &fresh_control()).expect("the selection resolves");
        assert_eq!(
            launch.effective.api.model, "glm-5.3",
            "the configured spelling, not the flag's"
        );
        assert_eq!(
            launch.effective.api.base_url, "https://api.z.ai/api/anthropic",
            "and the entry it selected"
        );
    }

    #[test]
    fn a_selected_entry_still_takes_the_per_field_overrides() {
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(&path, config_with_entries().to_toml_string().unwrap()).unwrap();
        let args = parse(&[
            "--config",
            path.to_str().unwrap(),
            "--model",
            "glm-5.3",
            "--reasoning-effort",
            "low",
        ]);
        let effective = resolve_launch(&args, &fresh_control())
            .expect("the selection resolves")
            .effective;
        assert_eq!(
            effective.api.reasoning_effort.as_deref(),
            Some("low"),
            "the flags merge over the selection, so an explicit dial outranks the entry's \
             inheritance"
        );
    }

    #[test]
    fn an_unknown_model_flag_fails_naming_the_configured_models() {
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(&path, config_with_entries().to_toml_string().unwrap()).unwrap();
        let args = parse(&[
            "--config",
            path.to_str().unwrap(),
            "--model",
            "cloude-haiku",
        ]);
        let message = resolve_launch(&args, &fresh_control())
            .expect_err("a declared set closes the name before a request is spent on it");
        assert!(
            message.contains("glm-5.3") && !message.contains("qwen-local"),
            "the failure names what can actually be run — the entries alone, never a base \
             name no entry claims: {message}"
        );
    }

    #[test]
    fn a_launch_under_redacting_defaults_and_the_no_redact_flag_does_not_scrub_its_recall() {
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(
            &path,
            "[api]\nmodel = \"test-model\"\n[security]\nredact_secrets = true\n",
        )
        .unwrap();
        let flagged = resolve_launch(
            &parse(&["--config", path.to_str().unwrap(), "--no-redact"]),
            &fresh_control(),
        )
        .expect("the launch resolves");
        assert!(
            flagged.defaults.security.redact_secrets,
            "the defaults still state it: the flag is what turned it off"
        );
        assert!(
            !flagged.redacts_recall(),
            "and the launch's fact is the effective value, the flag's"
        );
        let unflagged = resolve_launch(
            &parse(&["--config", path.to_str().unwrap()]),
            &fresh_control(),
        )
        .expect("the launch resolves");
        assert!(
            unflagged.redacts_recall(),
            "without the flag the launch scrubs under the defaults"
        );
    }

    #[tokio::test]
    async fn a_headless_save_pairs_the_machine_snapshot_with_the_transcript_it_wrote() {
        let dir = tempfile::tempdir().expect("sessions tempdir");
        let id = uuid::Uuid::new_v4();
        let saver = crate::session::SessionSaver::with_base_dir(
            id,
            "test-model".to_string(),
            dir.path().to_path_buf(),
        );
        let now = chrono::Utc::now();
        let row = |text: &str| dch_tui::TuiMessage::User {
            text: text.to_string(),
            timestamp: now,
            steered: false,
            unsent: false,
        };
        let first = saver
            .save_at_typed(
                &[row("turn A")],
                crate::session::SessionTokens::default(),
                now,
                false,
            )
            .expect("the run's first save lands");
        saver
            .save_machine(
                &[loopctl::message::Message::user("turn A's history")],
                now,
                0,
                MachinePairing::Under(first),
            )
            .expect("and its machine snapshot under it");
        let runner = crate::tui::test_support::unreachable_runner().await;
        save_transcript(&saver, &runner, &[row("turn A"), row("turn B")], 0);
        let display = crate::session::load_with_meta_in(id, dir.path()).expect("the file");
        assert_eq!(
            display.publication, 2,
            "the run's save is the session's second"
        );
        let (machine, _) = crate::session::load_machine_in(
            id,
            dir.path(),
            display.saved_at,
            display.publication,
        )
        .expect(
            "the machine snapshot was written under the publication the transcript landed with",
        );
        assert_eq!(
            machine.len(),
            runner.committed_history().len(),
            "the snapshot beside the transcript is the run's own, not the earlier save's"
        );
    }

    #[test]
    fn the_no_redact_flag_forces_redaction_off_over_the_config() {
        let flags = flags_layer(&parse(&["--no-redact"]));
        assert_eq!(
            flags.get("security.redact_secrets"),
            Some(&toml::Value::Boolean(false)),
            "the flag lands as the file would spell it"
        );
        assert!(
            flags_layer(&parse(&[]))
                .get("security.redact_secrets")
                .is_none(),
            "the flag is one-way: nothing lands without it, so a config-level opt-out stands"
        );
        let resolved = resolve(
            &dch_config::DchConfig::default(),
            &dch_config::SessionOverlay::new(),
            &flags,
        )
        .expect("the layer resolves");
        assert!(
            !resolved.security.redact_secrets,
            "the resolution applies what the flag stated"
        );
    }

    #[test]
    fn the_theme_flag_overrides_the_configured_theme() {
        let flags = flags_layer(&parse(&["--theme", "nord"]));
        assert_eq!(
            flags.get("display.theme"),
            Some(&toml::Value::String("nord".to_string())),
        );
        assert!(
            flags_layer(&parse(&[])).get("display.theme").is_none(),
            "with no flag the layer states nothing, so the configured theme stands"
        );
    }

    #[test]
    fn the_unsafe_paths_flag_overrides_the_config() {
        // Containment stays on unless the flag is passed; the flag can only
        // lift it, never re-impose it over a config that opted out.
        let flags = flags_layer(&parse(&["--unsafe-paths"]));
        assert_eq!(
            flags.get("runner.unsafe_paths"),
            Some(&toml::Value::Boolean(true)),
        );
        assert!(
            flags_layer(&parse(&[]))
                .get("runner.unsafe_paths")
                .is_none(),
            "nothing lands without the flag"
        );
    }

    #[test]
    fn the_reasoning_effort_flag_overrides_the_config() {
        let flags = flags_layer(&parse(&["--reasoning-effort", "low"]));
        assert_eq!(
            flags.get("api.reasoning_effort"),
            Some(&toml::Value::String("low".to_string())),
        );
        let mut configured = dch_config::DchConfig::default();
        configured.api.reasoning_effort = Some("high".to_string());
        let resolved = resolve(&configured, &dch_config::SessionOverlay::new(), &flags)
            .expect("the layer resolves");
        assert_eq!(
            resolved.api.reasoning_effort.as_deref(),
            Some("low"),
            "an explicit flag wins over the configured level"
        );
        assert_eq!(
            resolve(
                &configured,
                &dch_config::SessionOverlay::new(),
                &flags_layer(&parse(&[])),
            )
            .expect("resolves")
            .api
            .reasoning_effort
            .as_deref(),
            Some("high"),
            "with no flag the configured level stands"
        );
    }

    #[test]
    fn the_permission_mode_flag_never_lands_on_the_flags_layer() {
        // `--permission-mode` is the opened session's own standing
        // override: it writes into the overlay at launch — where a
        // `/clear` drops it — never onto the per-run layer, which every
        // later session of the process would inherit.
        assert!(
            flags_layer(&parse(&["--permission-mode", "plan"]))
                .get("runner.permission_mode")
                .is_none(),
            "the mode is not a per-run layer value"
        );
    }

    #[test]
    fn verbosity_steps_quiet_to_normal_to_verbose_with_flags() {
        assert_eq!(
            resolve_verbosity(&parse(&[])),
            Verbosity::Quiet,
            "a headless run is quiet without a flag"
        );
        assert_eq!(
            resolve_verbosity(&parse(&["-q"])),
            Verbosity::Quiet,
            "--quiet is the explicit spelling of the default"
        );
        assert_eq!(
            resolve_verbosity(&parse(&["-v"])),
            Verbosity::Normal,
            "one -v narrates the run: streamed text and tool lines"
        );
        assert_eq!(
            resolve_verbosity(&parse(&["-vv"])),
            Verbosity::Verbose,
            "a second -v adds durations, token counts, and the run summary"
        );
        assert_eq!(
            resolve_verbosity(&parse(&["-v", "-q"])),
            Verbosity::Quiet,
            "--quiet wins when both flags are passed"
        );
    }

    #[test]
    fn the_flags_set_the_panels_initial_verbosity() {
        // The panel's first tool-line mode reads display.verbosity: the
        // flags land on the layer and the resolution applies them over
        // the configured level — `-q` states quiet, each `-v` steps the
        // configured level up one rung, clamped at Verbose.
        let resolved = |args: crate::args::Args, configured: dch_config::Verbosity| {
            let dir = tempfile::TempDir::new().unwrap();
            let path = dir.path().join("config.toml");
            let level = serde_json::to_value(configured)
                .ok()
                .and_then(|value| value.as_str().map(str::to_string))
                .unwrap_or_default();
            std::fs::write(&path, format!("[display]\nverbosity = \"{level}\"\n")).unwrap();
            let mut args = args;
            args.config.config_path = Some(path);
            resolve_launch(&args, &fresh_control())
                .expect("the layer resolves")
                .effective
                .display
                .verbosity
        };
        assert_eq!(
            resolved(parse(&["-q"]), Verbosity::Normal),
            Verbosity::Quiet,
            "-q states quiet over the configured level"
        );
        assert_eq!(
            resolved(parse(&["-v"]), Verbosity::Quiet),
            Verbosity::Normal,
            "one -v lifts a quiet panel to normal tool lines"
        );
        assert_eq!(
            resolved(parse(&["-v"]), Verbosity::Normal),
            Verbosity::Verbose,
            "one -v from normal reaches verbose"
        );
        assert_eq!(
            resolved(parse(&["-vv"]), Verbosity::Normal),
            Verbosity::Verbose,
            "two -v reach Verbose from the normal default"
        );
        assert_eq!(
            resolved(parse(&["-vvv"]), Verbosity::Verbose),
            Verbosity::Verbose,
            "the ladder clamps at Verbose"
        );
        assert_eq!(
            resolved(parse(&["-v", "-q"]), Verbosity::Normal),
            Verbosity::Quiet,
            "--quiet wins when both flags are passed"
        );
    }

    #[test]
    fn a_cli_preset_typo_is_a_startup_error_not_a_silent_noop() {
        // The CLI preset override lands after the file's load-time
        // validation, so the selection is re-validated here: a typo'd
        // selection used to proceed with zero preset rules and no
        // message — the refusal now names the configured selection. A
        // typo'd field inside the preset table is refused earlier
        // still, at the parse: an unknown key cannot silently produce
        // an empty preset. The correctly-spelled selection applies as
        // before.
        let typo = dch_config::DchConfig::from_toml_str(concat!(
            "[permissions.presets.rust-dev]\n",
            "outcome = \"allow\"\n",
            "shell_prefix = \"cargo test\"\n",
        ));
        let parse_err = typo.unwrap_err();
        assert!(
            format!("{parse_err:?}").contains("unknown field"),
            "the parse names the unknown field: {parse_err:?}"
        );
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(&path, "[permissions.presets.rust-dev]\n").unwrap();
        let args = parse(&[
            "--config",
            path.to_str().unwrap(),
            "--permissions-preset",
            "rust-ev",
        ]);
        assert!(
            resolve_launch(&args, &fresh_control())
                .expect_err("a typo'd selection refuses the startup")
                .contains("rust-dev"),
            "the error names the preset that does exist"
        );
    }

    #[test]
    fn the_unstreamed_answer_prints_as_one_line_with_a_newline() {
        let mut sink: Vec<u8> = Vec::new();
        write_final_answer(&mut sink, "the answer").expect("a Vec sink takes the line");
        assert_eq!(
            sink, b"the answer\n",
            "the quiet path delivers exactly the answer and one newline"
        );
    }

    #[test]
    fn a_refused_answer_write_surfaces_the_error() {
        // The quiet path's contract runs the other way too: a stdout
        // that refuses the write (a consumer closed the pipe) is a
        // delivery failure the caller reports, not one it swallows
        // behind an exit 0 and a success done-file.
        struct RefusingSink;
        impl Write for RefusingSink {
            fn write(&mut self, _buf: &[u8]) -> std::io::Result<usize> {
                Err(std::io::Error::other("the pipe went away"))
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let err = write_final_answer(&mut RefusingSink, "the answer")
            .expect_err("a refusing sink fails the delivery");
        assert!(
            err.to_string().contains("the pipe went away"),
            "the surfaced error is the write's own: {err}"
        );
    }

    #[test]
    fn a_resumed_sessions_mode_adopts_and_the_flag_outranks_it() {
        // The session file's own permission mode is what a resume runs
        // under — the configuration's global default yields to it — and
        // an explicit --permission-mode outranks the file, becoming the
        // session's standing override from that run forward.
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(&path, "[api]\nmodel = \"qwen\"\n").unwrap();
        let config_path = path.display().to_string();

        let resumed =
            crate::resume::ResumeControl::Resumed(Box::new(crate::resume::ResumeOutcome {
                session_id: uuid::Uuid::nil(),
                model: "qwen".to_string(),
                permission_mode: Some(dch_config::PermissionMode::Interactive),
                overlay: dch_config::SessionOverlay::new(),
                history: Vec::new(),
                defaults_hash: None,
                saved_at: chrono::Utc::now(),
                messages: Vec::new(),
                tokens: crate::session::SessionTokens::default(),
                machine: None,
                machine_compactions: 0,
                title: None,
                naming_subject: None,
            }));
        let bare = parse(&["--config", &config_path]);
        let config = resolve_launch(&bare, &resumed).unwrap().effective;
        assert_eq!(
            config.runner.permission_mode,
            dch_config::PermissionMode::Interactive,
            "the session's own override outranks the configured default"
        );

        let flagged = parse(&["--config", &config_path, "--permission-mode", "plan"]);
        let flagged_config = resolve_launch(&flagged, &resumed).unwrap().effective;
        assert_eq!(
            flagged_config.runner.permission_mode,
            dch_config::PermissionMode::ReadOnly,
            "the CLI flag outranks the session file's own record"
        );

        let fresh = resolve_launch(&bare, &fresh_control()).unwrap().effective;
        assert_eq!(
            fresh.runner.permission_mode,
            dch_config::PermissionMode::Auto,
            "a fresh run without the flag stays on the configured default"
        );
    }

    #[test]
    fn the_reasoning_effort_flag_wins_over_an_entrys_own_dial() {
        // The entry states its own dial; the flag is a per-run statement
        // and outranks it on every path — the boot selection layering
        // the entry's bundle on (a fresh run), and the resume adoption
        // rebuilding [api] from the base (a resumed run) both land after
        // the flag first did, so the shared order re-applies the flag
        // last.
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(
            &path,
            "[api]\nmodel = \"qwen\"\n\n[[models]]\nmodel = \"glm\"\nreasoning_effort = \"medium\"\n",
        )
        .unwrap();
        let config_path = path.display().to_string();

        let args = parse(&["--config", &config_path, "--reasoning-effort", "low"]);
        let fresh = resolve_launch(&args, &fresh_control()).unwrap().effective;
        assert_eq!(
            fresh.api.reasoning_effort.as_deref(),
            Some("low"),
            "a fresh run: the flag beats the selected entry's own dial"
        );

        let resumed =
            crate::resume::ResumeControl::Resumed(Box::new(crate::resume::ResumeOutcome {
                session_id: uuid::Uuid::nil(),
                model: "glm".to_string(),
                permission_mode: None,
                overlay: dch_config::SessionOverlay::new(),
                history: Vec::new(),
                defaults_hash: None,
                saved_at: chrono::Utc::now(),
                messages: Vec::new(),
                tokens: crate::session::SessionTokens::default(),
                machine: None,
                machine_compactions: 0,
                title: None,
                naming_subject: None,
            }));
        let resumed_config = resolve_launch(&args, &resumed).unwrap().effective;
        assert_eq!(
            resumed_config.api.reasoning_effort.as_deref(),
            Some("low"),
            "a resumed run: the adoption's rebuild of [api] cannot displace the flag"
        );

        // Without the flag the entry's own dial stands — the re-apply is
        // a restore of the flag's precedence, not an override of the
        // entry's own statement.
        let bare = parse(&["--config", &config_path]);
        let no_flag = resolve_launch(&bare, &fresh_control()).unwrap().effective;
        assert_eq!(
            no_flag.api.reasoning_effort.as_deref(),
            Some("medium"),
            "with no flag the selected entry's dial applies"
        );
    }

    #[tokio::test]
    #[ignore = "needs a configured provider; run manually to prove the pipeline"]
    async fn a_live_headless_run_succeeds() {
        let _signal_lock = SIGNAL_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let args = parse(&["Reply with exactly: ok"]);
        assert_eq!(
            run_headless(
                &args,
                crate::signals::install_construction_handler(|| {}),
                fresh_control(),
                std::sync::Arc::new(crate::telemetry::detached_install()),
            )
            .await,
            0
        );
    }

    /// A local server that holds the connection open after one streamed text delta.
    ///
    /// The run is then still mid-stream when the test delivers its signal.
    /// Unix-only like the mid-run signal tests it serves: the armed
    /// signal is delivered with `libc::kill`, which does not exist on
    /// other targets.
    #[cfg(unix)]
    struct HoldServer {
        /// Whether the delta has been written and the run is mid-stream.
        ///
        /// Flips to true only after the delta bytes reach the wire, so a
        /// signal armed on this flag is guaranteed to land during the run
        /// rather than before the agent request is made.
        streaming: std::sync::Arc<std::sync::atomic::AtomicBool>,

        /// The ephemeral port the agent's requests arrive on.
        ///
        /// Rendered into the temp config's `base_url`, so pointing the
        /// run at the server needs no name resolution or fixed port.
        port: u16,
    }

    #[cfg(unix)]
    impl HoldServer {
        /// Bind the server and spawn its connection task.
        ///
        /// The port is bound before returning so the temp config can name
        /// it; the task parks forever after answering, dying with the test
        /// process.
        async fn start() -> Self {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
                .await
                .expect("ephemeral bind");
            let port = listener.local_addr().expect("bound address").port();
            let streaming = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
            let task_streaming = std::sync::Arc::clone(&streaming);
            tokio::spawn(async move {
                let (mut stream, _) = listener.accept().await.expect("agent connects");
                let delta = serde_json::json!({
                    "id": "c1", "model": "test-model",
                    "choices": [{"delta": {"content": "partial"}, "finish_reason": null}]
                });
                let response = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\n\r\ndata: {delta}\n\n"
                );
                stream
                    .write_all(response.as_bytes())
                    .await
                    .expect("delta written");
                task_streaming.store(true, std::sync::atomic::Ordering::SeqCst);
                std::future::pending::<()>().await;
            });
            Self { streaming, port }
        }

        /// A config pointing the agent at this server.
        ///
        /// OpenAI-compatible against the bound port, with a placeholder
        /// key and a generous timeout so the only thing that can end the
        /// run early is the signal under test.
        fn config_toml(&self) -> String {
            format!(
                "[api]\napi_type = \"openai\"\nbase_url = \"http://127.0.0.1:{}\"\
                 \napi_key = \"dummy\"\nmodel = \"test-model\"\nrequest_timeout_secs = 10\n\
                 context_window = 200000\n",
                self.port
            )
        }

        /// Arm a signal to fire once the run is mid-stream.
        ///
        /// The returned task resolves to whether the run reached mid-stream;
        /// the signal is delivered only then, and a run that ends first —
        /// or a readiness window that elapses — is never signaled. The
        /// caller awaits the handle before returning so no stray task
        /// outlives the test.
        fn signal_when_streaming(&self, signal: i32) -> tokio::task::JoinHandle<bool> {
            let streaming = std::sync::Arc::clone(&self.streaming);
            tokio::spawn(async move {
                for _ in 0..200 {
                    if streaming.load(std::sync::atomic::Ordering::SeqCst) {
                        unsafe { libc::kill(libc::getpid(), signal) };
                        return true;
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(25)).await;
                }
                false
            })
        }
    }

    /// Drive one full headless run that receives `signal` mid-stream.
    ///
    /// The harness owns the scaffolding shared by the mid-run signal
    /// tests — signal serialization, the held server, the temp config, the
    /// argument plumbing — leaving each test its signal and done-file
    /// path. Returns the process exit code, asserting along the way that
    /// the run reached mid-stream: a signal fired earlier would exercise
    /// the startup path instead of the mid-run one under test.
    #[cfg(unix)]
    async fn run_signaled_mid_stream(signal: i32, done_file: Option<&std::path::Path>) -> u8 {
        let _signal_lock = SIGNAL_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        crate::signals::assert_listeners_install();
        let server = HoldServer::start().await;
        let dir = tempfile::tempdir().unwrap();
        let config_path = dir.path().join("config.toml");
        std::fs::write(&config_path, server.config_toml()).unwrap();
        let mut flags = vec!["hello", "--config", config_path.to_str().unwrap()];
        if let Some(path) = done_file {
            flags.push("--done-file");
            flags.push(path.to_str().unwrap());
        }
        let args = parse(&flags);

        let armed = server.signal_when_streaming(signal);

        let sessions = tempfile::tempdir().unwrap();
        let code = Box::pin(run_headless_rooted(
            &args,
            crate::signals::install_construction_handler(|| {}),
            sessions.path().to_path_buf(),
            fresh_control(),
        ))
        .await;
        assert!(
            armed.await.unwrap(),
            "the run must reach mid-stream for the signal to fire"
        );
        code
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn sigint_mid_run_resolves_cancelled_with_exit_130_and_cooperative_marker() {
        let tmp = tempfile::tempdir().unwrap();
        let done_path = tmp.path().join("done.json");
        // Boxed: the run's future is large, and clippy's `large_futures` holds test code to it.
        let code = Box::pin(run_signaled_mid_stream(libc::SIGINT, Some(&done_path))).await;
        assert_eq!(code, 130, "SIGINT must cancel the run and map to exit 130");
        let written: DoneStatus =
            serde_json::from_str(&std::fs::read_to_string(&done_path).unwrap()).unwrap();
        assert!(!written.success, "a cancelled run is not a success");
        assert_eq!(
            written.message,
            Some(LoopError::Cancelled.to_string()),
            "the cooperative path writes the engine's cancel message, not the force hook's"
        );
        assert_eq!(
            written.turns, None,
            "a cancelled run reports no turn count for the marker"
        );
        assert_eq!(written.tools_used, None);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn sigterm_mid_run_resolves_cancelled_with_exit_130_like_sigint() {
        // Boxed: the run's future is large, and clippy's `large_futures` holds test code to it.
        let code = Box::pin(run_signaled_mid_stream(libc::SIGTERM, None)).await;
        assert_eq!(
            code, 130,
            "SIGTERM must take the same cooperative path as SIGINT, not a default kill"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_stale_done_file_is_cleared_before_the_run_proceeds() {
        let _signal_lock = SIGNAL_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        crate::signals::assert_listeners_install();
        let server = HoldServer::start().await;
        let dir = tempfile::tempdir().unwrap();
        let config_path = dir.path().join("config.toml");
        std::fs::write(&config_path, server.config_toml()).unwrap();
        let done_path = dir.path().join("done.json");
        std::fs::write(
            &done_path,
            serde_json::to_string(&DoneStatus::success("a previous run", 3, 7)).unwrap(),
        )
        .unwrap();
        let flags = [
            "hello",
            "--config",
            config_path.to_str().unwrap(),
            "--done-file",
            done_path.to_str().unwrap(),
        ];
        let args = parse(&flags);
        let run_args = args.clone();
        let sessions_root = dir.path().join("sessions");
        let run = tokio::spawn(async move {
            run_headless_rooted(
                &run_args,
                crate::signals::install_construction_handler(|| {}),
                sessions_root,
                fresh_control(),
            )
            .await
        });
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while done_path.exists() && std::time::Instant::now() < deadline {
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
        assert!(
            !done_path.exists(),
            "a marker left by a previous run must not report that run's \
             outcome for this one"
        );
        run.abort();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn an_unclearable_stale_done_file_fails_the_run() {
        use std::os::unix::fs::PermissionsExt as _;
        let _hush = hush_stderr();
        let _signal_lock = SIGNAL_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        crate::signals::assert_listeners_install();
        if unsafe { libc::getuid() } == 0 {
            // Root ignores directory permissions, so the removal this
            // test forces would succeed and the assert would misfire.
            return;
        }
        let server = HoldServer::start().await;
        let dir = tempfile::tempdir().unwrap();
        let config_path = dir.path().join("config.toml");
        std::fs::write(&config_path, server.config_toml()).unwrap();
        let done_path = dir.path().join("done.json");
        std::fs::write(
            &done_path,
            serde_json::to_string(&DoneStatus::success("a previous run", 3, 7)).unwrap(),
        )
        .unwrap();
        let mut locked = std::fs::metadata(dir.path()).unwrap().permissions();
        locked.set_mode(0o555);
        std::fs::set_permissions(dir.path(), locked).unwrap();
        let flags = [
            "hello",
            "--config",
            config_path.to_str().unwrap(),
            "--done-file",
            done_path.to_str().unwrap(),
        ];
        let code = run_headless(
            &parse(&flags),
            crate::signals::install_construction_handler(|| {}),
            fresh_control(),
            std::sync::Arc::new(crate::telemetry::detached_install()),
        )
        .await;
        let mut writable = std::fs::metadata(dir.path()).unwrap().permissions();
        writable.set_mode(0o755);
        std::fs::set_permissions(dir.path(), writable).ok();
        assert_eq!(
            code, 1,
            "a stale marker this run cannot clear must fail the run, not \
             proceed under the previous run's outcome"
        );
        assert!(
            done_path.exists(),
            "the unreadable-marker failure path leaves a file behind"
        );
        let written = std::fs::read_to_string(&done_path).unwrap_or_default();
        assert!(
            written.contains("cannot clear the stale done-file"),
            "a writable-but-unremovable marker is invalidated in place, not \
             left carrying the previous run's outcome: {written}"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_restrictive_marker_mode_survives_the_stale_clear() {
        use std::os::unix::fs::PermissionsExt as _;
        let _signal_lock = SIGNAL_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let dir = tempfile::tempdir().unwrap();
        let config_path = dir.path().join("config.toml");
        std::fs::write(&config_path, "not a valid [[toml document").unwrap();
        let done_path = dir.path().join("done.json");
        std::fs::write(&done_path, "stale").unwrap();
        std::fs::set_permissions(&done_path, std::fs::Permissions::from_mode(0o600)).unwrap();
        let flags = [
            "hello",
            "--config",
            config_path.to_str().unwrap(),
            "--done-file",
            done_path.to_str().unwrap(),
        ];
        let code = run_headless(
            &parse(&flags),
            crate::signals::install_construction_handler(|| {}),
            fresh_control(),
            std::sync::Arc::new(crate::telemetry::detached_install()),
        )
        .await;
        assert_eq!(code, 1, "the malformed config must fail construction");
        let mode = std::fs::metadata(&done_path).unwrap().permissions().mode();
        assert_eq!(
            mode & 0o777,
            0o600,
            "the restrictive mode of a cleared marker must survive the \
             run that replaced it"
        );
    }

    /// A local server answering every connection with one complete streamed text turn.
    ///
    /// Any number of successive runs each resolve successfully against it.
    struct TurnServer {
        /// The ephemeral port the agent's requests arrive on.
        ///
        /// Rendered into the temp config's `base_url`, so pointing
        /// successive runs at the one server needs no name
        /// resolution or a fixed port.
        port: u16,

        /// Every naming request's raw bytes, oldest first.
        ///
        /// The title side-call's wire truth, kept apart from the
        /// conversation turns: a pin reads exactly what the ask
        /// carried.
        naming_bodies: Arc<std::sync::Mutex<Vec<String>>>,

        /// Every conversation request's raw bytes, oldest first.
        ///
        /// The turns' wire truth — the same split the naming capture
        /// makes, so a pin can prove a prompt rode the run and not
        /// the naming call.
        bodies: Arc<std::sync::Mutex<Vec<String>>>,
    }

    impl TurnServer {
        /// Bind the server and spawn its accept loop.
        ///
        /// The port is bound before returning so the temp config can
        /// name it; the loop keeps serving until the test process
        /// exits. Naming calls are answered with the canned title.
        async fn start() -> Self {
            Self::bind(false).await
        }

        /// Bind a server whose naming calls never answer.
        ///
        /// The naming connection is parked by its own task — a task
        /// that owns the socket, holding it open and silent, off the
        /// accept loop so the conversation connections behind it still
        /// resolve their canned turns: the shape of a provider whose
        /// title side call stalls past every budget that matters.
        async fn start_stalling_title() -> Self {
            Self::bind(true).await
        }

        /// Bind the accept loop under the chosen naming behavior.
        ///
        /// One body serves both servers: the flag only decides whether
        /// a naming connection is answered with the canned title or
        /// parked unanswered, leaving every conversation connection's
        /// canned turn identical between them.
        async fn bind(stall_title: bool) -> Self {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
                .await
                .expect("ephemeral bind");
            let port = listener.local_addr().expect("bound address").port();
            let naming_bodies: Arc<std::sync::Mutex<Vec<String>>> =
                Arc::new(std::sync::Mutex::new(Vec::new()));
            let task_naming = Arc::clone(&naming_bodies);
            let bodies: Arc<std::sync::Mutex<Vec<String>>> =
                Arc::new(std::sync::Mutex::new(Vec::new()));
            let task_bodies = Arc::clone(&bodies);
            tokio::spawn(async move {
                while let Ok((mut stream, _)) = listener.accept().await {
                    let mut seen = Vec::new();
                    let mut chunk = [0u8; 4096];
                    loop {
                        let read = tokio::io::AsyncReadExt::read(&mut stream, &mut chunk)
                            .await
                            .unwrap_or(0);
                        if read == 0 {
                            break;
                        }
                        seen.extend_from_slice(chunk.get(..read).unwrap_or(&[]));
                        let Some(head_end) = seen.windows(4).position(|w| w == b"\r\n\r\n") else {
                            continue;
                        };
                        let head = String::from_utf8_lossy(seen.get(..head_end).unwrap_or(&[]));
                        let body_len = head.lines().find_map(|line| {
                            let (name, value) = line.split_once(':')?;
                            name.trim()
                                .eq_ignore_ascii_case("content-length")
                                .then(|| value.trim().parse::<usize>().ok())
                                .flatten()
                        });
                        let request_complete = body_len.is_none_or(|len| {
                            seen.len() >= head_end.saturating_add(4).saturating_add(len)
                        });
                        if request_complete {
                            break;
                        }
                    }
                    let request = String::from_utf8_lossy(&seen).into_owned();
                    if request.contains(dch_loop::NAME_SYSTEM_PROMPT) {
                        if let Ok(mut recorded) = task_naming.lock() {
                            recorded.push(request);
                        }
                        if stall_title {
                            tokio::spawn(async move {
                                let _held = stream;
                                std::future::pending::<()>().await;
                            });
                            continue;
                        }
                        let title = serde_json::json!({
                            "id": "title", "model": "test-model",
                            "choices": [{
                                "message": {"role": "assistant",
                                    "content": "Canned Session Title"},
                                "finish_reason": "stop"
                            }]
                        })
                        .to_string();
                        let answer = format!(
                            "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\n\
                             content-length: {}\r\nconnection: close\r\n\r\n{title}",
                            title.len()
                        );
                        let _written = stream.write_all(answer.as_bytes()).await;
                        continue;
                    }
                    if let Ok(mut recorded) = task_bodies.lock() {
                        recorded.push(request);
                    }
                    let body = [
                        serde_json::json!({
                            "id": "c1", "model": "test-model",
                            "choices": [{"delta": {"content": "answered"}, "finish_reason": null}]
                        }),
                        serde_json::json!({
                            "id": "c1", "model": "test-model",
                            "choices": [{"delta": null, "finish_reason": "stop"}]
                        }),
                    ]
                    .iter()
                    .map(|chunk| format!("data: {chunk}\n\n"))
                    .chain(std::iter::once("data: [DONE]\n\n".to_string()))
                    .collect::<String>();
                    let response =
                        format!("HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\n\r\n{body}");
                    let _written = stream.write_all(response.as_bytes()).await;
                }
            });
            Self {
                port,
                naming_bodies,
                bodies,
            }
        }

        /// The body of every naming request received, oldest first.
        ///
        /// The naming side-call's wire truth: what prompt the title
        /// ask actually carried, whatever the run that armed it
        /// claimed.
        fn naming_bodies(&self) -> Vec<String> {
            self.naming_bodies
                .lock()
                .map_or_default(|reqs| reqs.clone())
        }

        /// The body of every conversation request received, oldest
        /// first.
        fn bodies(&self) -> Vec<String> {
            self.bodies.lock().map_or_default(|reqs| reqs.clone())
        }

        /// A config pointing the agent at this server.
        ///
        /// OpenAI-compatible against the bound port, with a
        /// placeholder key and a timeout wide enough that only the
        /// canned answer can end a turn.
        fn config_toml(&self) -> String {
            self.config_toml_with_model("test-model")
        }

        /// The same config under a chosen model, so precedence pins
        /// can distinguish the config default from what a session
        /// carried and what the CLI overrode.
        fn config_toml_with_model(&self, model: &str) -> String {
            format!(
                "[api]\napi_type = \"openai\"\nbase_url = \"http://127.0.0.1:{}\"\
                 \napi_key = \"dummy\"\nmodel = \"{model}\"\nrequest_timeout_secs = 10\n\
                 context_window = 200000\n",
                self.port
            )
        }
    }

    /// The UUID-named session directories under `root`.
    ///
    /// Reads the directory the way the listing does, so the pins can
    /// assert which identities exist on disk — non-UUID strays are
    /// ignored exactly as a real listing would ignore them.
    fn session_ids(root: &std::path::Path) -> Vec<uuid::Uuid> {
        std::fs::read_dir(root)
            .expect("the sessions root")
            .filter_map(|entry| {
                entry
                    .ok()
                    .and_then(|entry| entry.file_name().into_string().ok())
                    .and_then(|name| uuid::Uuid::parse_str(&name).ok())
            })
            .collect()
    }

    /// Save → resume → continue → save again lands in the same file,
    /// holding the whole conversation.
    ///
    /// The end-to-end composition the unit pins build toward: a fresh
    /// run saves its transcript, a second run resumes it by id, and
    /// the resumed save reuses the same session directory while its
    /// transcript carries the restored turns ahead of the new one.
    /// The signal lock is held throughout: each run installs an
    /// interrupt bridge, and a signal another test delivers while a
    /// bridge is live would land in it and exit the process.
    #[tokio::test]
    async fn a_resumed_headless_run_appends_to_the_resumed_session_file() {
        let _signal_lock = SIGNAL_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let server = TurnServer::start().await;
        let dir = tempfile::tempdir().unwrap();
        let config_path = dir.path().join("config.toml");
        std::fs::write(&config_path, server.config_toml()).unwrap();
        let sessions = tempfile::tempdir().unwrap();
        let config_flag = config_path.to_str().unwrap();

        let first = parse(&["first task", "--config", config_flag]);
        assert_eq!(
            run_headless_rooted(
                &first,
                crate::signals::install_construction_handler(|| {}),
                sessions.path().to_path_buf(),
                fresh_control(),
            )
            .await,
            0,
            "the first run completes against the canned turn"
        );

        let saved = session_ids(sessions.path());
        assert_eq!(saved.len(), 1, "one fresh session was saved");
        let Some(id) = saved.first() else {
            panic!("the saved session id is readable: {saved:?}")
        };

        let second = parse(&[
            "second task",
            "--config",
            config_flag,
            "--resume",
            &id.to_string(),
        ]);
        let control = crate::resume::resolve_resume_in(&second, sessions.path());
        assert!(
            matches!(control, crate::resume::ResumeControl::Resumed(_)),
            "the saved session resolves for resume"
        );
        assert_eq!(
            run_headless_rooted(
                &second,
                crate::signals::install_construction_handler(|| {}),
                sessions.path().to_path_buf(),
                control,
            )
            .await,
            0,
            "the resumed run completes against the canned turn"
        );

        assert_eq!(
            session_ids(sessions.path()),
            vec![*id],
            "the resumed run reuses the loaded session's identity — no second directory"
        );
        let messages = crate::session::load_with_meta_in(*id, sessions.path())
            .unwrap()
            .messages;
        assert_eq!(
            messages.len(),
            4,
            "two turns of two messages each — the restored conversation ahead of the new turn"
        );
        for (at, message) in messages.iter().enumerate() {
            match (at, message) {
                (0, dch_tui::TuiMessage::User { text, .. }) => {
                    assert_eq!(text, "first task");
                }
                (1 | 3, dch_tui::TuiMessage::Assistant { blocks, .. }) => {
                    assert!(
                        matches!(&blocks[..], [dch_tui::ContentBlock::Text { text }] if text == "answered"),
                        "each answer is the canned turn"
                    );
                }
                (2, dch_tui::TuiMessage::User { text, .. }) => {
                    assert_eq!(text, "second task");
                }
                _ => panic!("unexpected message at position {at}: {message:?}"),
            }
        }
    }

    /// A fresh run's first prompt names the session, and the
    /// single save a headless run makes files the name.
    ///
    /// The end-to-end persistence pin: the naming call the fresh
    /// run fires is answered with the server's canned title, the
    /// run's one save lands after the naming task resolves, and the
    /// envelope on disk carries the name a listing or resume reads.
    #[tokio::test]
    async fn a_fresh_headless_run_files_the_session_under_its_canned_title() {
        let _signal_lock = SIGNAL_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let server = TurnServer::start().await;
        let dir = tempfile::tempdir().unwrap();
        let config_path = dir.path().join("config.toml");
        std::fs::write(&config_path, server.config_toml()).unwrap();
        let sessions = tempfile::tempdir().unwrap();
        let args = parse(&[
            "name this session",
            "--config",
            config_path.to_str().unwrap(),
        ]);
        assert_eq!(
            run_headless_rooted(
                &args,
                crate::signals::install_construction_handler(|| {}),
                sessions.path().to_path_buf(),
                fresh_control(),
            )
            .await,
            0,
            "the run completes against the canned turn"
        );
        let saved = session_ids(sessions.path());
        assert_eq!(saved.len(), 1, "one fresh session was saved");
        let title = crate::session::load_with_meta_in(*saved.first().unwrap(), sessions.path())
            .unwrap()
            .title;
        assert_eq!(
            title.as_deref(),
            Some("Canned Session Title"),
            "the session file carries the name its first prompt coined"
        );
    }

    #[tokio::test]
    async fn a_title_that_already_arrived_settles_as_the_title() {
        // The common case: the run outlasted its own first turn, and
        // the naming call answered long before completion — the settle
        // hands the arrived title over at once.
        let task = tokio::spawn(async { Some("coined early".to_string()) });
        assert_eq!(
            settle_naming(task, std::time::Duration::from_secs(1)).await,
            Some("coined early".to_string()),
            "an answered naming call settles with its title"
        );
    }

    #[tokio::test]
    async fn a_pending_naming_call_settles_untitled_at_its_budget() {
        // The stall the budget exists for: the call is still pending,
        // so the settle returns untitled when the budget elapses —
        // never when the call's own timeout does.
        let task = tokio::spawn(async {
            tokio::time::sleep(std::time::Duration::from_secs(600)).await;
            None
        });
        let began = std::time::Instant::now();
        assert_eq!(
            settle_naming(task, std::time::Duration::from_millis(100)).await,
            None,
            "a stalled call settles untitled rather than waiting"
        );
        assert!(
            began.elapsed() < std::time::Duration::from_secs(5),
            "the budget bounds the wait, not the call's own timeout"
        );
    }

    #[tokio::test]
    async fn a_title_landing_inside_the_budget_joins_the_save() {
        // A title that answers just after the run ends still lands if
        // it beats the budget — the arrive-late window is real, not a
        // second refusal.
        let task = tokio::spawn(async {
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            Some("late but inside".to_string())
        });
        assert_eq!(
            settle_naming(task, std::time::Duration::from_secs(5)).await,
            Some("late but inside".to_string()),
            "a title landing inside the budget is preserved"
        );
    }

    /// A stalled naming call cannot hold the run's outcome hostage.
    ///
    /// The end-to-end shape the settle budget exists for: the naming
    /// route answers nothing, yet the run still prints its answer,
    /// writes the done-file its orchestrator polls, saves its
    /// transcript untitled, and exits — inside the settle budget, not
    /// the naming call's 30-second request timeout. The generous
    /// request timeout in the config keeps the settle budget the only
    /// bound in play.
    #[tokio::test]
    async fn a_stalled_naming_call_never_delays_the_headless_outcome() {
        #[cfg(unix)]
        let _hush = hush_stderr();
        let _signal_lock = SIGNAL_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let server = TurnServer::start_stalling_title().await;
        let dir = tempfile::tempdir().unwrap();
        let config_path = dir.path().join("config.toml");
        std::fs::write(
            &config_path,
            format!(
                "[api]\napi_type = \"openai\"\nbase_url = \"http://127.0.0.1:{}\"\
                 \napi_key = \"dummy\"\nmodel = \"test-model\"\nrequest_timeout_secs = 120\n\
                 context_window = 200000\n",
                server.port
            ),
        )
        .unwrap();
        let sessions = tempfile::tempdir().unwrap();
        let done = dir.path().join("done.json");
        let args = parse(&[
            "name this session",
            "--config",
            config_path.to_str().unwrap(),
            "--done-file",
            done.to_str().unwrap(),
        ]);
        let began = std::time::Instant::now();
        assert_eq!(
            run_headless_rooted(
                &args,
                crate::signals::install_construction_handler(|| {}),
                sessions.path().to_path_buf(),
                fresh_control(),
            )
            .await,
            0,
            "the run completes against the canned turn regardless of the title"
        );
        let elapsed = began.elapsed();
        assert!(
            elapsed >= NAMING_SETTLE_BUDGET,
            "the stall is real — the parked socket never answers, so the \
             settle spends its whole budget: {elapsed:?}"
        );
        assert!(
            elapsed < std::time::Duration::from_secs(15),
            "the outcome waits only the settle budget, never the naming \
             call's own timeout: {elapsed:?}"
        );
        let done_text = std::fs::read_to_string(&done).unwrap();
        assert!(
            done_text.contains("\"success\""),
            "the done-file landed with the outcome: {done_text}"
        );
        let saved = session_ids(sessions.path());
        assert_eq!(saved.len(), 1, "the session saved untitled, not unsaved");
        let status: DoneStatus = serde_json::from_str(&done_text).unwrap();
        assert_eq!(
            status.session_id,
            saved.first().copied(),
            "the marker names the session the transcript saved under"
        );
        let meta =
            crate::session::load_with_meta_in(*saved.first().unwrap(), sessions.path()).unwrap();
        assert_eq!(
            meta.title, None,
            "a title that never answered saves as untitled — the run \
             does not wait for it"
        );
    }

    /// A resumed untitled session's naming retry coins from the
    /// conversation's opening ask.
    ///
    /// The title is coined from the session's first prompt; a session
    /// whose naming never answered gets its retry armed by a follow-up
    /// run, and the side-call must carry the restored history's first
    /// user message — not the follow-up — while the run itself rides
    /// the follow-up.
    #[tokio::test]
    async fn a_resumed_untitled_session_names_from_the_restored_first_prompt() {
        #[cfg(unix)]
        let _hush = hush_stderr();
        let _signal_lock = SIGNAL_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let server = TurnServer::start().await;
        let dir = tempfile::tempdir().unwrap();
        let config_path = dir.path().join("config.toml");
        std::fs::write(&config_path, server.config_toml()).unwrap();
        let sessions = tempfile::tempdir().unwrap();
        let done = dir.path().join("done.json");
        let outcome = crate::resume::ResumeOutcome {
            session_id: uuid::Uuid::new_v4(),
            model: "test-model".to_string(),
            messages: vec![
                dch_tui::TuiMessage::User {
                    text: "map the coastline roads".to_string(),
                    timestamp: chrono::Utc::now(),
                    steered: false,
                    unsent: false,
                },
                dch_tui::TuiMessage::Assistant {
                    blocks: vec![dch_tui::ContentBlock::Text {
                        text: "the coast is mapped".to_string(),
                    }],
                    timestamp: chrono::Utc::now(),
                    duration_ms: None,
                },
            ],
            machine: Some(vec![
                loopctl::message::Message::user("map the coastline roads"),
                loopctl::message::Message::assistant("the coast is mapped"),
            ]),
            tokens: crate::session::SessionTokens::default(),
            machine_compactions: 0,
            title: None,
            naming_subject: None,
            permission_mode: None,
            overlay: dch_config::SessionOverlay::new(),
            history: Vec::new(),
            defaults_hash: None,
            saved_at: chrono::Utc::now(),
        };
        let args = parse(&[
            "now chart the tides",
            "--config",
            config_path.to_str().unwrap(),
            "--done-file",
            done.to_str().unwrap(),
        ]);
        let code = run_headless_rooted(
            &args,
            crate::signals::install_construction_handler(|| {}),
            sessions.path().to_path_buf(),
            crate::resume::ResumeControl::Resumed(Box::new(outcome)),
        )
        .await;
        assert_eq!(code, 0, "the resumed run itself succeeds");
        let naming = server.naming_bodies();
        assert_eq!(
            naming.len(),
            1,
            "the untitled resume fires exactly one naming call"
        );
        let naming_body = naming.first().unwrap();
        assert!(
            naming_body.contains("map the coastline roads"),
            "the naming call coins from the restored first prompt: {naming_body}"
        );
        assert!(
            !naming_body.contains("now chart the tides"),
            "the arming follow-up never rides the naming call: {naming_body}"
        );
        assert!(
            server
                .bodies()
                .iter()
                .any(|body| body.contains("now chart the tides")),
            "the run itself rode the claimed prompt"
        );
        let saved = session_ids(sessions.path());
        assert_eq!(saved.len(), 1, "the resumed save lands on one session");
        let meta =
            crate::session::load_with_meta_in(*saved.first().unwrap(), sessions.path()).unwrap();
        assert_eq!(
            meta.title,
            Some("Canned Session Title".to_string()),
            "the retry's answer titles the session"
        );
    }

    /// A resumed untitled session whose first run carried a `--skill`
    /// preload names its retry from the task alone.
    ///
    /// Run 1 is `--skill bulk` with the naming call stalled past its
    /// budget: the run settles untitled, and the task-only subject is
    /// recorded beside the title — the opening prompt with the preload cut
    /// away. Run 2 resumes without `--skill` and lets the naming call
    /// answer: the ask must carry the user's task, never the skill body
    /// the saved opening turn starts with.
    #[tokio::test]
    async fn a_resumed_untitled_session_names_from_the_task_a_skill_preload_wrapped() {
        #[cfg(unix)]
        let _hush = hush_stderr();
        let _signal_lock = SIGNAL_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let dir = tempfile::tempdir().unwrap();
        let skills = tempfile::tempdir().unwrap();
        // The skills root's name carries a quote and a backslash, so the
        // config below can only name it as a serialized TOML string: written
        // raw into a basic string, the quote would end it and the backslash
        // start an escape the parser refuses, failing the run before it reads
        // the naming this pin is about. A Windows temporary directory's own
        // backslashes are the same hazard without the staged name.
        let skills_root = if cfg!(unix) {
            skills.path().join("q\"uote\\slash")
        } else {
            skills.path().to_path_buf()
        };
        std::fs::create_dir_all(skills_root.join("bulk")).unwrap();
        std::fs::write(
            skills_root.join("bulk/SKILL.md"),
            format!(
                "---\nname: bulk\ndescription: d.\n---\n# Bulk\n\n{}\n",
                "SKILLBODY ".repeat(300)
            ),
        )
        .unwrap();
        let config_path = dir.path().join("config.toml");
        let config_for = |server: &TurnServer| {
            let skills_dir = toml::Value::String(skills_root.display().to_string()).to_string();
            format!(
                "{}[skills]\nproject = false\nuser = false\ndirs = [{skills_dir}]\n",
                server.config_toml(),
            )
        };
        let stalling = TurnServer::start_stalling_title().await;
        std::fs::write(&config_path, config_for(&stalling)).unwrap();
        let sessions = tempfile::tempdir().unwrap();
        let done = dir.path().join("done.json");
        let args = parse(&[
            "fill the tax form",
            "--config",
            config_path.to_str().unwrap(),
            "--done-file",
            done.to_str().unwrap(),
            "--skill",
            "bulk",
        ]);
        let code = run_headless_rooted(
            &args,
            crate::signals::install_construction_handler(|| {}),
            sessions.path().to_path_buf(),
            fresh_control(),
        )
        .await;
        assert_eq!(code, 0, "the first run settles untitled at its budget");
        assert_eq!(
            stalling.naming_bodies().len(),
            1,
            "the untitled first run armed its naming call"
        );
        let saved = session_ids(sessions.path());
        assert_eq!(saved.len(), 1, "the first run saved one session");
        let meta =
            crate::session::load_with_meta_in(*saved.first().unwrap(), sessions.path()).unwrap();
        assert_eq!(
            meta.title, None,
            "the stalled naming call left the session untitled"
        );
        assert_eq!(
            meta.naming_subject.as_deref(),
            Some("fill the tax form"),
            "the task-only subject was recorded beside the title, the preload cut away"
        );

        let answering = TurnServer::start().await;
        std::fs::write(&config_path, config_for(&answering)).unwrap();
        let outcome = crate::resume::load_for_resume_in(*saved.first().unwrap(), sessions.path())
            .expect("the saved session loads");
        let args = parse(&[
            "continue",
            "--config",
            config_path.to_str().unwrap(),
            "--done-file",
            done.to_str().unwrap(),
        ]);
        let code = run_headless_rooted(
            &args,
            crate::signals::install_construction_handler(|| {}),
            sessions.path().to_path_buf(),
            crate::resume::ResumeControl::Resumed(Box::new(outcome)),
        )
        .await;
        assert_eq!(code, 0, "the resumed run succeeds");
        let naming = answering.naming_bodies();
        assert_eq!(
            naming.len(),
            1,
            "the resumed untitled session fires its naming retry"
        );
        let body = naming.first().expect("the naming call went out");
        assert!(
            body.contains("fill the tax form"),
            "the retry names from the user's own task: {body}"
        );
        assert!(
            !body.contains("SKILLBODY"),
            "the saved skill body stays out of the naming retry: {body}"
        );
    }

    /// A repeated interrupt inside the title settle cannot exit over the
    /// transcript.
    ///
    /// The interleaving the finalization latch exists for: the run
    /// resolves and its done-file lands, the settle holds finalization
    /// open for its two-second budget, and a double interrupt inside
    /// that window once killed the process from the bridge task before
    /// the transcript saved. The bridge now records the repeat as
    /// pending; the save lands, and the run then reports the
    /// interrupt's 130 beside the intact success done-file.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_repeated_interrupt_inside_the_title_settle_spares_the_transcript() {
        let _signal_lock = crate::signals::SIGNAL_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        crate::signals::assert_listeners_install();
        let server = TurnServer::start_stalling_title().await;
        let dir = tempfile::tempdir().unwrap();
        let config_path = dir.path().join("config.toml");
        std::fs::write(
            &config_path,
            format!(
                "[api]\napi_type = \"openai\"\nbase_url = \"http://127.0.0.1:{}\"\
                 \napi_key = \"dummy\"\nmodel = \"test-model\"\nrequest_timeout_secs = 120\n\
                 context_window = 200000\n",
                server.port
            ),
        )
        .unwrap();
        let sessions = tempfile::tempdir().unwrap();
        let done = dir.path().join("done.json");
        let args = parse(&[
            "name this session",
            "--config",
            config_path.to_str().unwrap(),
            "--done-file",
            done.to_str().unwrap(),
        ]);
        let task_args = args.clone();
        let sessions_root = sessions.path().to_path_buf();
        let run = tokio::spawn(async move {
            run_headless_rooted(
                &task_args,
                crate::signals::install_construction_handler(|| {}),
                sessions_root,
                fresh_control(),
            )
            .await
        });
        // The done-file's arrival proves the outcome is recorded and the
        // settle holds finalization open — the exact window the deferral
        // exists to protect.
        let opened = tokio::time::timeout(std::time::Duration::from_secs(15), async {
            while !done.exists() {
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
        })
        .await;
        assert!(opened.is_ok(), "the run must record its outcome first");
        unsafe { libc::kill(libc::getpid(), libc::SIGINT) };
        tokio::time::sleep(std::time::Duration::from_millis(150)).await;
        unsafe { libc::kill(libc::getpid(), libc::SIGINT) };
        let code = tokio::time::timeout(std::time::Duration::from_secs(30), run)
            .await
            .expect("the deferred run still finishes on its own")
            .unwrap();
        assert_eq!(code, 130, "the pending interrupt is honored after the save");
        let done_text = std::fs::read_to_string(&done).unwrap();
        assert!(
            done_text.contains("\"success\""),
            "the success marker survives the deferred exit: {done_text}"
        );
        let saved = session_ids(sessions.path());
        assert_eq!(
            saved.len(),
            1,
            "the transcript saved despite the interrupts"
        );
        let meta =
            crate::session::load_with_meta_in(*saved.first().unwrap(), sessions.path()).unwrap();
        assert!(
            !meta.messages.is_empty(),
            "the completed turn is in the saved transcript"
        );
    }

    /// A resumed session runs on the current configuration's model; the
    /// CLI flag overrides it.
    ///
    /// The precedence the resume docs promise, exercised end to end:
    /// a first run saves under the config's model; a resumed run over
    /// a config naming a different model runs — and re-records — that
    /// new model, the saved one being provenance only; adding
    /// `--model` overrides the config in turn and the re-saved
    /// envelope records the override. The signal lock is held
    /// throughout — each run installs an interrupt bridge, which a
    /// concurrently delivered test signal would hijack.
    #[tokio::test]
    async fn a_launch_flag_mode_is_recorded_over_the_resumed_document_s_and_stands_after_it() {
        let _signal_lock = SIGNAL_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let server = TurnServer::start().await;
        let dir = tempfile::tempdir().unwrap();
        let config_path = dir.path().join("config.toml");
        let sessions = tempfile::tempdir().unwrap();
        let config_flag = config_path.to_str().unwrap();
        std::fs::write(&config_path, server.config_toml_with_model("m-first")).unwrap();
        let first = parse(&["first task", "--config", config_flag]);
        assert_eq!(
            run_headless_rooted(
                &first,
                crate::signals::install_construction_handler(|| {}),
                sessions.path().to_path_buf(),
                fresh_control(),
            )
            .await,
            0,
            "the first run completes against the canned turn"
        );
        let saved = session_ids(sessions.path());
        let Some(id) = saved.first() else {
            panic!("the saved session id is readable: {saved:?}")
        };
        let before = crate::session::load_with_meta_in(*id, sessions.path()).unwrap();
        assert_eq!(
            before.permission_mode, None,
            "the first run saved no mode: the configuration governs"
        );
        std::fs::write(&config_path, server.config_toml_with_model("m-second")).unwrap();
        let second = parse(&[
            "second task",
            "--config",
            config_flag,
            "--resume",
            &id.to_string(),
            "--permission-mode",
            "read-only",
        ]);
        let control = crate::resume::resolve_resume_in(&second, sessions.path());
        assert_eq!(
            run_headless_rooted(
                &second,
                crate::signals::install_construction_handler(|| {}),
                sessions.path().to_path_buf(),
                control,
            )
            .await,
            0,
            "the flagged resume completes against the canned turn"
        );
        let flagged = crate::session::load_with_meta_in(*id, sessions.path()).unwrap();
        assert_ne!(
            flagged.defaults_hash, before.defaults_hash,
            "and the launch's defaults hash is written: marked after the settle, so a later resume stops reporting the defaults moved"
        );
        assert_eq!(
            flagged.permission_mode,
            Some(dch_config::PermissionMode::ReadOnly),
            "the flag's mode is recorded over the document's by the first publish"
        );
        assert_eq!(
            flagged
                .overlay
                .get("runner.permission_mode")
                .and_then(toml::Value::as_str),
            Some(dch_config::PermissionMode::ReadOnly.as_str()),
            "and the overlay entry it resolves to"
        );
        let strip = |overlay: &dch_config::SessionOverlay| {
            overlay
                .entries()
                .into_iter()
                .filter(|(path, _)| path != "runner.permission_mode")
                .collect::<Vec<_>>()
        };
        assert_eq!(
            strip(&flagged.overlay),
            strip(&before.overlay),
            "and no unrelated entry moves"
        );
        assert_eq!(
            flagged.model, before.model,
            "nor the model, nor the title, the rows aside"
        );
        assert_eq!(flagged.title, before.title, "nor the title");
        let third = parse(&[
            "third task",
            "--config",
            config_flag,
            "--resume",
            &id.to_string(),
        ]);
        let control = crate::resume::resolve_resume_in(&third, sessions.path());
        let crate::resume::ResumeControl::Resumed(outcome) = control else {
            panic!("the next unflagged resume resolves to the saved session")
        };
        assert_eq!(
            outcome.permission_mode,
            Some(dch_config::PermissionMode::ReadOnly),
            "the next resume without a flag finds the flag's mode on disk"
        );
    }

    #[tokio::test]
    async fn a_resumed_run_continues_the_sessions_last_model_until_the_cli_overrides_it() {
        let _signal_lock = SIGNAL_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let server = TurnServer::start().await;
        let dir = tempfile::tempdir().unwrap();
        let config_path = dir.path().join("config.toml");
        let sessions = tempfile::tempdir().unwrap();
        let config_flag = config_path.to_str().unwrap();

        std::fs::write(&config_path, server.config_toml_with_model("m-first")).unwrap();
        let first = parse(&["first task", "--config", config_flag]);
        assert_eq!(
            run_headless_rooted(
                &first,
                crate::signals::install_construction_handler(|| {}),
                sessions.path().to_path_buf(),
                fresh_control(),
            )
            .await,
            0,
            "the first run completes against the canned turn"
        );
        let saved = session_ids(sessions.path());
        let Some(id) = saved.first() else {
            panic!("the saved session id is readable: {saved:?}")
        };
        let model = crate::session::load_with_meta_in(*id, sessions.path())
            .unwrap()
            .model;
        assert_eq!(
            model, "m-first",
            "the first save records the model the config named"
        );

        std::fs::write(&config_path, server.config_toml_with_model("m-second")).unwrap();
        let second = parse(&[
            "second task",
            "--config",
            config_flag,
            "--resume",
            &id.to_string(),
        ]);
        let control = crate::resume::resolve_resume_in(&second, sessions.path());
        assert_eq!(
            run_headless_rooted(
                &second,
                crate::signals::install_construction_handler(|| {}),
                sessions.path().to_path_buf(),
                control,
            )
            .await,
            0,
            "the resumed run completes against the canned turn"
        );
        let model = crate::session::load_with_meta_in(*id, sessions.path())
            .unwrap()
            .model;
        assert_eq!(
            model, "m-first",
            "a resumed session continues on — and re-records — the model it last ran, not the configuration's current one"
        );

        let third = parse(&[
            "third task",
            "--config",
            config_flag,
            "--resume",
            &id.to_string(),
            "--model",
            "m-cli",
        ]);
        let control = crate::resume::resolve_resume_in(&third, sessions.path());
        assert_eq!(
            run_headless_rooted(
                &third,
                crate::signals::install_construction_handler(|| {}),
                sessions.path().to_path_buf(),
                control,
            )
            .await,
            0,
            "the CLI-overridden resume completes against the canned turn"
        );
        let flagged = crate::session::load_with_meta_in(*id, sessions.path()).unwrap();
        assert_eq!(
            flagged.model, "m-cli",
            "an explicit --model overrides both the envelope and the configuration"
        );
        assert_eq!(
            flagged.overlay.get("api.model"),
            Some(&toml::Value::String("m-cli".to_string())),
            "and the layer's model entry follows the flag: the next resume resolves what the envelope names"
        );
        let fourth = parse(&[
            "fourth task",
            "--config",
            config_flag,
            "--resume",
            &id.to_string(),
        ]);
        let control = crate::resume::resolve_resume_in(&fourth, sessions.path());
        assert_eq!(
            run_headless_rooted(
                &fourth,
                crate::signals::install_construction_handler(|| {}),
                sessions.path().to_path_buf(),
                control,
            )
            .await,
            0,
            "the unflagged resume after the flagged run completes against the canned turn"
        );
        let model = crate::session::load_with_meta_in(*id, sessions.path())
            .unwrap()
            .model;
        assert_eq!(
            model, "m-cli",
            "an unflagged resume continues on the model the flagged run saved, the layer and the envelope agreeing"
        );
    }
}
