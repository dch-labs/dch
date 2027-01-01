//! Session assembly: the path from parsed args and a resume
//! control to a running TUI session — runner assembly, seeding
//! of restored history and tokens, teardown, and the exit lines
//! the user copies when the session ends.

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;

use dch_tui::MachineHistory;
use dch_tui::ResumedTokens;
use dch_tui::SessionUpdate;
use dch_tui::TerminalGuard;
use dch_tui::TuiApp;
use dch_tui::TuiObserverState;
use tokio::sync::mpsc;

use crate::args::Args;
use crate::headless::{LaunchConfig, resolve_launch};
use crate::resume::ResumeControl;

use super::commands::{adopt_resumed_permissions, post_session_notice};
use super::driver::{DriverContext, RunOverrides, retirement_publisher, run_driver_loop};
use super::permissions_bridge::{
    InteractiveLanes, LoopGuidance, fail_permission_restore_closed_at_startup, report_fresh_warn,
    wire_permission_memory,
};
use super::transcript::{
    AdoptedState, MachineSnapshot, TranscriptHandle, TranscriptWorker, recorded_compactions,
    snapshot_tokens,
};

/// Publish the resumed machine history to the shared state and the
/// transcript worker.
///
/// The adoption half of a resume: the loaded machine snapshot is
/// filtered (a file saved before a hide may carry the nudge's prompt
/// as a user message), published to the shared state the display and
/// the driver read, and sent to the transcript worker so the first
/// save stamps the same history.
fn seed_resumed_machine(
    machine: Option<&[loopctl::message::Message]>,
    state: &TuiObserverState,
    conversation: &[dch_tui::TuiMessage],
    transcript: &TranscriptHandle,
) {
    let Some(machine) = machine else {
        return;
    };
    let adopted = filtered_machine_history(&std::sync::Arc::new(machine.to_vec()));
    store_machine_history(state, Some(transcript.session_id()), &adopted);
    let compactions = recorded_compactions(conversation);
    transcript.send_machine(machine_snapshot(adopted, compactions));
}

/// Seed the shared token counters from a resumed session's envelope.
///
/// The display half of a resume's accounting: the session's
/// cumulative figures continue from the file's own record instead of
/// restarting at zero, so the context bar and `/cost` read the
/// conversation's totals from the first frame. A fresh control
/// leaves the counters untouched — a new session starts at zero by
/// definition.
fn seed_resumed_tokens(state: &TuiObserverState, control: &ResumeControl) {
    if let ResumeControl::Resumed(outcome) = control {
        seed_token_counters(state, Some(outcome.session_id), outcome.tokens);
    }
}

/// Continue the shared token counters from a session's own figures.
///
/// The accounting core both resume paths drive — the launch through
/// [`seed_resumed_tokens`], a mid-session `/resume` directly — so the
/// four figures continue as one set: the cumulative totals, the last
/// turn's input, and the context the display's bar reads. The seed also
/// names the session the counters belong to, so a publish that reads them
/// before the save target has moved can tell whose accounting it holds.
pub(crate) fn seed_token_counters(
    state: &TuiObserverState,
    session: Option<uuid::Uuid>,
    from: crate::session::SessionTokens,
) {
    // The ownership and the figures move under the counters' own lock, so a
    // reader that takes both as one fact — the completion hook, through
    // `token_snapshot_owned` — can never pair one session's name with
    // another session's totals.
    let mut tokens = state
        .tokens
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    *state
        .token_session
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = session;
    tokens.cumulative_input = from.cumulative_input;
    tokens.cumulative_output = from.cumulative_output;
    tokens.input = from.last_input_tokens;
    tokens.context_tokens = from.context_tokens;
}

/// The shared counters and the session they belong to, read as one fact.
///
/// Both move together under the counters' lock
/// ([`seed_token_counters`]), and this reads both under that same lock: a
/// resume or a rotation re-seeding the counters between two loose reads
/// would otherwise let the completion hook pass the ownership check on one
/// session's name and publish another session's totals under it.
fn token_snapshot_owned(
    tokens: &Arc<std::sync::Mutex<dch_tui::TokenCounts>>,
    token_session: &Arc<std::sync::Mutex<Option<uuid::Uuid>>>,
) -> (Option<uuid::Uuid>, crate::session::SessionTokens) {
    let counts = tokens
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let owned = *token_session
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    (owned, crate::tui::transcript::tokens_of(&counts))
}

/// The machine half of a save, stamped at the moment it publishes.
///
/// Every publish of the adopted history — the launch's seed, a
/// mid-session resume's re-publish, the turn-end hook's own — stamps
/// `saved_at` at publication and leaves the save target the
/// transcript already holds: the snapshot travels without retargeting
/// the writer.
fn machine_snapshot(
    messages: Arc<Vec<loopctl::message::Message>>,
    compactions: u32,
) -> MachineSnapshot {
    MachineSnapshot {
        messages,
        saved_at: chrono::Utc::now(),
        compactions,
        saver: None,
        paired: None,
    }
}

/// Publish a machine history into the shared state under the session it belongs to.
///
/// The cell both resume paths and every run resolution hand the display
/// and the driver to read the engine's history from; the filter is the
/// caller's, so what stands in the cell is exactly what the caller adopted.
/// `session` names the save target the history stands for — the one the
/// driver is about to move onto, for a live resume's store, which precedes
/// the retarget; the panel reads the cache under that session alone
/// ([`MachineHistory`]).
pub(crate) fn store_machine_history(
    state: &TuiObserverState,
    session: Option<uuid::Uuid>,
    adopted: &Arc<Vec<loopctl::message::Message>>,
) {
    *state
        .machine_history
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(MachineHistory {
        session,
        messages: Arc::clone(adopted),
    });
}

/// Cancel the runner the session ends on, through the shared cell.
///
/// The exit's cooperative stop: the cell a rebuild swapped names the
/// runner in flight at exit, which the launch-captured signal may no
/// longer be, so the stop goes to the live handle the session holds.
fn cancel_the_live_runner(state: &TuiObserverState) {
    state
        .cancel_signal
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .cancel();
}

/// The launch saver: the resolved identity under the model the loop
/// starts with, in the workdir the session serves, carrying the name
/// a launch resume adopts.
///
/// The launch's saver, built in one call so the setup reads as the
/// wiring it is; the title is the resumed session's own — `None` on a
/// fresh start, where the first claimed prompt's naming call coins
/// one. The resumed document's facts are the file's own, settled when the
/// adoption took them whole and marked whole when today's defaults
/// refused or dropped an entry, so the first publish writes the adopted
/// layer over the file's; a standing `--permission-mode` flag is marked
/// over the settle as the launch's own change; and the loop's model is
/// re-identified over them: where a launch model flag differs from the
/// document's, the file records the flag's.
pub(crate) fn launch_saver(
    session_id: uuid::Uuid,
    model: String,
    workdir: &std::path::Path,
    title: Option<String>,
    permission_mode: Option<dch_config::PermissionMode>,
    resumed: ResumedFacts,
) -> Arc<crate::session::SessionSaver> {
    let ResumedFacts {
        overlay,
        history,
        defaults_hash,
        model: document_model,
        refused,
        flag_mode,
        flag_model,
        coupling,
        redact,
        naming_subject,
    } = resumed;
    let built = crate::session::SessionSaver::with_model(
        session_id,
        document_model.unwrap_or_else(|| model.clone()),
    )
    .with_title(title)
    .with_naming_subject(naming_subject)
    .with_permission_mode(permission_mode)
    .with_overlay(overlay.clone())
    .with_history(history)
    .with_defaults_hash(Some(defaults_hash));
    let built = built
        .settled()
        .with_defaults_hash(Some(defaults_hash))
        .with_overlay_entries_removed(&refused)
        .with_workdir(workdir);
    let built = match flag_model {
        Some(model) => built.with_named_model(&model),
        None => built,
    };
    let built = match flag_mode {
        Some(mode) => built.with_standing_override(mode, &overlay),
        None => built,
    };
    Arc::new(
        built
            .with_identity(session_id, model)
            .with_coupling(coupling)
            .with_redaction(redact),
    )
}

/// The resumed session's carried facts a launch saver records.
///
/// The adopted session's own layer and recall, beside the defaults
/// hash the fresh load read — everything the envelope carries beside
/// the transcript, arriving at the saver as one value.
pub(crate) struct ResumedFacts {
    /// The session's own configuration choices, from the envelope.
    ///
    /// They land on the saver so the next save records them again.
    pub(crate) overlay: dch_config::SessionOverlay,

    /// The prompts the session sent, oldest first, from the envelope.
    ///
    /// They ride so the recall a restart would have had is not lost.
    pub(crate) history: Vec<String>,

    /// The defaults hash the launching process read.
    ///
    /// The same figure the launch notice compares the stored one
    /// against; recorded so the next resume can compare again.
    pub(crate) defaults_hash: u64,

    /// The model the document names, when a resume was adopted.
    ///
    /// The baseline the launch saver is built under, so that a loop
    /// starting on another model — a `--model` flag — is recorded as the
    /// model moving, and the file comes to name the loop that runs.
    pub(crate) model: Option<String>,

    /// The paths of the saved layer's entries today's defaults refused or
    /// dropped, when any stand.
    ///
    /// Each is marked removed on the saver — the file still carries them as
    /// saved — and nothing else of the layer is marked, so the first
    /// publish takes out the entry the launch notice named and leaves the
    /// file's other entries as the file has them.
    pub(crate) refused: Vec<(Vec<String>, toml::Value)>,

    /// The mode a launch flag names, when one stands.
    ///
    /// The process's standing override: once the adoption settles, the
    /// launch saver marks the mode and its overlay entry as its own
    /// change, so the first publish writes them and the next resume
    /// without a flag finds them on disk.
    pub(crate) flag_mode: Option<dch_config::PermissionMode>,

    /// The configuration's pair of coupled runner limits, as the launch
    /// resolved under it.
    ///
    /// What the saver judges a merged layer's pair against at the write: two
    /// edits each valid against the configuration their writer saw can meet
    /// on disk into a pair the loader refuses.
    pub(crate) coupling: dch_config::fields::RunnerCoupling,

    /// Whether `security.redact_secrets` is on, as the launch's effective
    /// configuration states it.
    ///
    /// The operator's setting as the flags leave it: no session layer
    /// carries it, and `--no-redact` turns it off over the defaults. The
    /// saver takes it as given, and the saved recall is scrubbed under it at
    /// the write, as the model's view and the display are.
    pub(crate) redact: bool,

    /// The model a launch flag names, when one stands.
    ///
    /// Read off the launch flags layer, where `--model` states it: the
    /// launch saver marks the adopted layer's `api.model` entry to the
    /// flag's name, so the layer, the envelope and the next resume agree on
    /// the model the session last ran.
    pub(crate) flag_model: Option<String>,

    /// The task-only subject the resumed session's naming call coins from.
    ///
    /// The subject the run that coined it recorded, any `--skill` preload
    /// cut away: carried onto the saver so a naming retry on a restarted
    /// session names from the user's ask rather than the preloaded opening
    /// turn its history holds. `None` for a fresh start and for sessions
    /// saved before the record existed.
    pub(crate) naming_subject: Option<String>,
}

/// The launch identity and the save target it writes through.
///
/// Consumes the resume control into the session id — a resumed display
/// is seeded with its transcript, a degraded fresh start says its warn
/// — and builds the saver: model, workdir, resumed title, and the
/// session's standing permission override recorded together. The
/// override is the CLI flag's choice when it named one — from this run
/// forward the session's own — otherwise the resumed file's record,
/// and none at all on a fresh start without the flag. Returns the
/// saver, the id the status bar shows, and the machine snapshot the
/// engine seeding consumes later. A fresh launch's target stands
/// closed until its first prompt: the id is assigned here — the status
/// bar's and telemetry's — while the session itself is the first
/// prompt's to open.
///
/// The id also becomes telemetry's session for the run. A resumed
/// session keeps the restored id, and the runner built for it takes the
/// same id as its engine's, so the recorder and the exporters alike file
/// the continuation under the restored session's name. The shared state
/// takes it as the adopted session
/// ([`note_adoption`](dch_tui::TuiObserverState::note_adoption)), the
/// first of the three transitions that name one.
pub(crate) fn launch_identity(
    (app, state): (&mut TuiApp, &TuiObserverState),
    control: ResumeControl,
    built: (&dch_loop::Runner, &dch_telemetry::TelemetryHandle),
    launch: &LaunchConfig,
    flag_mode: dch_config::PermissionMode,
    model: String,
    workdir: &std::path::Path,
) -> (
    Arc<crate::session::SessionSaver>,
    uuid::Uuid,
    Option<Vec<loopctl::message::Message>>,
) {
    let (runner, telemetry) = built;
    let mut resumed_machine: Option<Vec<loopctl::message::Message>> = None;
    let mut resumed_title: Option<String> = None;
    let mut resumed_permission_mode: Option<dch_config::PermissionMode> = None;
    let mut resumed_history: Vec<String> = Vec::new();
    let mut resumed_model: Option<String> = None;
    let mut resumed_subject: Option<String> = None;
    let session_id = match control {
        ResumeControl::Resumed(outcome) => {
            resumed_machine = outcome.machine;
            resumed_title = outcome.title;
            resumed_permission_mode = outcome.permission_mode;
            resumed_history = outcome.history;
            resumed_model = Some(outcome.model);
            resumed_subject = outcome.naming_subject;
            app.seed_messages(outcome.messages);
            outcome.session_id
        }
        ResumeControl::Fresh { session_id, warn } => {
            report_fresh_warn(app, warn);
            session_id.unwrap_or_else(|| runner.session_id())
        }
    };
    app.set_session_id(session_id.to_string());
    state.note_adoption(session_id);
    telemetry.set_session_override(Some(session_id));
    let permission_override = if launch.permission_named {
        Some(flag_mode)
    } else {
        resumed_permission_mode
    };
    (
        launch_saver(
            session_id,
            model,
            workdir,
            resumed_title,
            permission_override,
            ResumedFacts {
                overlay: launch.overlay.clone(),
                history: resumed_history,
                defaults_hash: launch.defaults_hash,
                model: resumed_model,
                refused: launch
                    .refused_overlay
                    .iter()
                    .chain(launch.dropped_overlay.iter())
                    .cloned()
                    .collect(),
                flag_mode: launch.permission_named.then_some(flag_mode),
                flag_model: launch
                    .flags
                    .get("api.model")
                    .and_then(toml::Value::as_str)
                    .filter(|model| !model.trim().is_empty())
                    .map(str::to_string),
                coupling: launch.coupling,
                redact: launch.redacts_recall(),
                naming_subject: resumed_subject,
            },
        ),
        session_id,
        resumed_machine,
    )
}

/// Say the degraded fresh start's reason before the terminal opens.
///
/// A fresh control built from a resume that degraded carries its
/// reason; the user hears it on the normal terminal, where a failure
/// reported before the alternate screen can still be read.
fn report_startup_warn(control: &ResumeControl) {
    if let ResumeControl::Fresh {
        warn: Some(warn), ..
    } = control
    {
        crate::signals::report(&format!("dch: {warn}"));
    }
}

/// Bring up the shared observer state a session publishes into.
///
/// The display's cells and the engine's events share this one state
/// from the first frame; the runner builder derives its own observer
/// from a clone of it (see [`build_session_runner`]), so nothing is
/// split off here.
fn new_display_state(redact_secrets: bool) -> TuiObserverState {
    TuiObserverState::new().with_secret_redaction(redact_secrets)
}

/// Build the launch's runner, resumed reads already re-recorded.
///
/// The launch's construction as one step: the shared build mounts
/// whatever machine history the resumed control brought (a fresh
/// start mounts none), and once the runner stands, the files the
/// resumed conversation had read are re-recorded on it — so the
/// launch owes the same guard re-seeding a mid-session resume
/// performs, and cannot forget it.
///
/// # Errors
///
/// Propagates the shared build's construction failure; the launch
/// words it as its own agent-construction message.
async fn build_launch_runner(
    config: &dch_config::DchConfig,
    workdir: &std::path::Path,
    state: &TuiObserverState,
    lanes: &InteractiveLanes,
    shutting_down: &Arc<AtomicBool>,
    control: &ResumeControl,
) -> Result<dch_loop::Runner, dch_loop::RunnerError> {
    let history = resume_history_for_launch(control, config.security.redact_secrets);
    let session = resumed_session_of(control);
    let runner = build_session_runner(
        config,
        workdir,
        state,
        lanes,
        shutting_down,
        history,
        session,
    )
    .await?;
    if let ResumeControl::Resumed(outcome) = control {
        record_resumed_reads(&runner, outcome).await;
    }
    Ok(runner)
}

/// The telemetry a session stands on, as its two exits need it.
///
/// The recorder its records go through, and the install its log is loaded
/// by: the normal exit flushes the log through the install once the
/// recorder is dropped ([`run_tui_session`]), and the forced hook starts
/// the same flush beside the recorder's forced close
/// ([`forced_exit_hook`]) — handed together, since neither exit has the
/// one to act on without the other.
struct SessionTelemetry<'a> {
    /// The recorder, closed on its drop.
    ///
    /// The session's records go through its handle; the forced hook takes a
    /// clone of that handle for the close it writes itself.
    recorder: &'a crate::telemetry::Recorder,

    /// The install, whose log the exits flush.
    ///
    /// After the recorder is dropped on the normal exit, beside the
    /// recorder's close on the forced one; the hook keeps its own `Arc`.
    install: &'a Arc<crate::telemetry::TracingInstall>,
}

/// Install the cooperative interrupt bridge over the live cell.
///
/// The first external SIGINT or SIGTERM cancels the run in flight;
/// the forced second press restores the terminal before the bridge's
/// own exit. The bridge relays through the shared cancel-signal cell,
/// so a press always reaches the CURRENT runner — whoever adoption
/// last named.
fn arm_interrupt_bridge(
    state: &TuiObserverState,
    telemetry: &SessionTelemetry<'_>,
) -> crate::signals::CancelBridge {
    crate::signals::install_live_cancel_handler(
        Arc::clone(&state.cancel_signal),
        forced_exit_hook(
            || {
                let _restored = dch_tui::restore_terminal();
            },
            telemetry.recorder.handle.clone(),
            Arc::clone(telemetry.install),
        ),
    )
}

/// The force hook the TUI arms against the live runner: the terminal back,
/// then the session's close beside the log's flush.
///
/// No guard drops on a forced exit — the process leaves through
/// `process::exit` once the bridge has run the hook — so the close is the
/// hook's to write, and it goes after the restore: the operator's screen is
/// the durable state here, as the done-file is in headless, and the recorder
/// is stopped first so the close is written before the exit. The log's
/// flush — the normal exit's, which this path never returns to — is started
/// beside the close rather than after it
/// ([`crate::telemetry::TracingInstall::flush_log_beside`]): the lines the
/// run logged are still in the writer's queue, the flush's bound is the
/// exporters' share of the forced bound, and both start together, so the
/// exit costs no more than the close's worst case already allowed. The
/// restore is a parameter so the order is pinnable without a terminal; the
/// bridge passes a closure over [`dch_tui::restore_terminal`].
fn forced_exit_hook(
    restore: impl Fn() + Send + 'static,
    telemetry: dch_telemetry::TelemetryHandle,
    install: Arc<crate::telemetry::TracingInstall>,
) -> impl Fn() + Send + 'static {
    move || {
        restore();
        install.flush_log_beside(|| crate::telemetry::forced(&telemetry));
    }
}

/// Wire the display whole, and open the run's channels.
///
/// Both halves of the app's wiring in one place — the persisting half
/// (the resolved config, the save target, the submit and save channels, the directory,
/// persist target, and branch the place row shows) and the
/// interactive half (the permission lane's receiver and memory beside
/// it, the lane cells the display mirrors and steers through, and the
/// question receiver the panel answers back along). The steer share
/// is the parent's to install. The run's two channels open here: the
/// half the driver consumes and the half the driver publishes the
/// session's updates through come back; their display ends ride onto
/// the app.
fn wire_display_app(
    app: &mut TuiApp,
    launch: &LaunchConfig,
    composer_history: &dch_tui::input::ComposerHistory,
    permission_rx: mpsc::UnboundedReceiver<dch_tui::PermissionRequest>,
    prompt_rx: mpsc::UnboundedReceiver<dch_tui::QuestionPrompt>,
    lanes: &InteractiveLanes,
    workdir: &Path,
) -> (
    mpsc::UnboundedReceiver<dch_tui::Submission>,
    mpsc::UnboundedSender<SessionUpdate>,
) {
    let (submit_tx, submit_rx) = mpsc::unbounded_channel();
    let (session_tx, session_rx) = mpsc::unbounded_channel();
    app.set_config_defaults(launch.defaults.clone());
    app.set_config_flags(launch.flags.clone());
    app.set_session_overlay(launch.overlay.clone());
    app.set_defaults_target(Some(dch_tui::DefaultsTarget {
        source: launch.defaults_source.clone(),
        dir: launch.defaults_dir.clone(),
    }));
    app.set_composer_history(composer_history.clone());
    app.set_submit_tx(submit_tx);
    app.set_session_requests(session_rx);
    app.set_working_dir(workdir);
    app.set_git_branch(git_branch(workdir));
    app.set_permission_requests(permission_rx);
    app.set_permission_memory(lanes.memory.clone());
    app.set_permission_mode_cell(Some(Arc::clone(&lanes.mode_cell)));
    app.set_permission_mode_requests(Some(Arc::clone(&lanes.mode_requests)));
    app.set_permission_config_rules_cell(Some(Arc::clone(&lanes.config_rules_cell)));
    app.set_permission_preset_cell(Some(Arc::clone(&lanes.preset_cell)));
    app.set_permission_adoption_guard(Some(Arc::clone(&lanes.adoption_guard)));
    app.set_question_requests(prompt_rx);
    (submit_rx, session_tx)
}

/// Open the transcript worker and stage the session's first save.
///
/// The persistence half of the launch's staging: the worker opens on
/// the launch saver; the saved permission memory is replayed into the
/// lane cells — and when its file was damaged, `on_damaged_restore` closes
/// the permission lane outright before the first frame, the same refusal
/// a headless run makes; and the turn-end hook goes onto the app beside
/// the handle it publishes through. A resume's session file stands, so
/// `resumed` opens the target before anything publishes through it —
/// the machine seed and the permission write-through are never
/// withheld from a session the store already answers for, an empty
/// saved session included — and the opening snapshot rides out at once
/// when the transcript holds one, so the file the exit lines name is
/// re-seeded before the first frame can fail. A launch that
/// seeded nothing publishes nothing — no prompt has been submitted,
/// so no session exists; the first prompt opens it, and until then
/// the store holds nothing for the exit or `/sessions` to name.
/// Returns
/// the handle the driver and the machine seed publish through, the
/// worker to join at the exit, and the saver cell the exit lines read
/// the final id from.
fn stage_transcript_worker(
    app: &mut TuiApp,
    state: &TuiObserverState,
    saver: Arc<crate::session::SessionSaver>,
    permission_memory: &dch_tui::PermissionMemory,
    resumed: bool,
    on_damaged_restore: impl FnOnce(&mut TuiApp),
    composer_history: &dch_tui::input::ComposerHistory,
) -> (
    TranscriptHandle,
    TranscriptWorker,
    Arc<std::sync::Mutex<Arc<crate::session::SessionSaver>>>,
) {
    let (transcript_handle, transcript_worker) = TranscriptWorker::spawn(saver);
    transcript_handle.set_history_cell(composer_history.clone());
    let initial_transcript = transcript_handle.clone();
    let permission_restore = wire_permission_memory(permission_memory, &initial_transcript);
    if permission_restore.damage_stands() {
        on_damaged_restore(app);
    }
    let exit_saver = Arc::clone(&initial_transcript.saver);
    install_turn_end_hook(app, state, transcript_handle, permission_memory);
    if resumed {
        initial_transcript.mark_opened();
    }
    if !app.conversation().is_empty() {
        initial_transcript.send(app.conversation().to_vec(), snapshot_tokens(&state.tokens));
    }
    (initial_transcript, transcript_worker, exit_saver)
}

/// Bring the alternate screen up and settle the theme onto it.
///
/// The panic hook first, then the guard and canvas together, then the
/// theme's own decision: a terminal that answers the default-
/// background query keeps its canvas as authored, one that does not
/// gets the deferred palette — and the fatal-signal restore net goes
/// up the moment the screen is entered, so an uncatchable death still
/// hands the user a sane terminal.
///
/// # Errors
///
/// A terminal-initialization failure is reported as `terminal init:`
/// beside the system's own reason, before the alternate screen is on.
fn open_session_terminal(
    app: &mut TuiApp,
    mouse_capture: bool,
) -> Result<(TerminalGuard, dch_tui::SessionTerminal), String> {
    TerminalGuard::install_panic_hook();
    let (guard, terminal) =
        TerminalGuard::new(mouse_capture).map_err(|err| format!("terminal init: {err}"))?;
    if dch_tui::sync_default_background(app.theme().ui.background) {
        dch_tui::set_cursor_color(app.theme().ui.primary);
    } else {
        app.set_theme(app.theme().deferred_to_terminal());
    }
    dch_tui::arm_fatal_signal_restore();
    Ok((guard, terminal))
}

/// Spawn the driver loop that owns the runner for the session's life.
///
/// The engine enters on the boxed future the session runs it
/// through, holding the runner, both channel halves, and the
/// context it drives under; the handle comes back for the exit's
/// bounded join — nothing else waits on the run. The `--skill` names
/// travel with it, for the loop to render against whichever runner's
/// first task runs ([`run_driver_loop`]).
fn spawn_session_driver(
    runner: dch_loop::Runner,
    submit_rx: mpsc::UnboundedReceiver<dch_tui::Submission>,
    driver_context: DriverContext,
    initial_transcript: TranscriptHandle,
    session_tx: mpsc::UnboundedSender<SessionUpdate>,
    requested_skills: Vec<String>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(Box::pin(run_driver_loop(
        runner,
        submit_rx,
        driver_context,
        initial_transcript,
        session_tx,
        requested_skills,
    )))
}

/// Why `name` is not a skill the user may run from `runner`'s index, if it is not.
///
/// The rule the headless flag holds: an unknown name and a model-only one
/// are alike refused, and the message lists the names there are to run —
/// user-invocable ones only, since the listing is what the user may pick
/// from.
fn skill_unavailable(runner: &dch_loop::Runner, name: &str) -> Option<String> {
    if runner
        .skills()
        .get(name)
        .is_some_and(|skill| skill.user_invocable)
    {
        return None;
    }
    let available = runner
        .skills()
        .iter()
        .filter(|skill| skill.user_invocable)
        .map(|skill| skill.name.as_str())
        .collect::<Vec<_>>()
        .join(", ");
    Some(format!(
        "--skill {name:?} is not a skill this session can run; the names available are: {available}"
    ))
}

/// Check the `--skill` flag's names against the launch runner, or name the ones there are.
///
/// The launch half of the flag: each name must be one the user may invoke,
/// under the rule the headless flag holds — an unknown or model-only name is
/// the configuration error that ends the launch rather than a session that
/// silently proceeds without the skill. The bodies render later, against the
/// runner whose first task runs ([`render_requested_skills`]), so a
/// `/resume` before the first task fills the placeholders for the session
/// that runs it.
///
/// # Errors
///
/// The message naming the skill for a name the session cannot run.
fn validate_requested_skills(runner: &dch_loop::Runner, names: &[String]) -> Result<(), String> {
    for name in names {
        if let Some(reason) = skill_unavailable(runner, name) {
            return Err(reason);
        }
    }
    Ok(())
}

/// The `--skill` preloads rendered for the turn about to run.
///
/// Each name renders through [`dch_tools::skills::load_skill`] against the
/// runner whose turn it precedes — its session id and working directory
/// fill the placeholders — joined with a blank line between them, so an
/// interactive session started with the flag begins its first task with the
/// instructions in context, exactly as a headless run does. Rendering at the
/// first task is what keeps `${CLAUDE_SESSION_ID}` and
/// `${CLAUDE_PROJECT_DIR}` true across a `/resume`: the adopted runner
/// answers with the resumed session's own figures.
///
/// # Errors
///
/// The message naming the skill for a name the runner does not hold or the
/// user may not run, or a file that cannot be read or rendered.
pub(super) fn render_requested_skills(
    runner: &dch_loop::Runner,
    names: &[String],
) -> Result<String, String> {
    let session_id = runner.session_id().to_string();
    let cwd = runner.context().cwd.display().to_string();
    let options = runner.skill_options();
    let mut texts = Vec::with_capacity(names.len());
    for name in names {
        if let Some(reason) = skill_unavailable(runner, name) {
            return Err(reason);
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
        tracing::info!(target: "dch::skills", skill = %name, "loaded for the session's first turn");
        texts.push(text);
    }
    Ok(texts.join("\n\n"))
}

/// Wire the display's own stop onto the live runner's signal.
///
/// The canceller the display's Esc,Esc reaches, and the shutdown flag
/// a begun exit raises so a reminder turn declines before it is paid
/// for, are armed together from the runner the screen now owns.
fn arm_run_cancellation(
    app: &mut TuiApp,
    runner: &dch_loop::Runner,
    shutting_down: &Arc<AtomicBool>,
) {
    let cancel = Arc::clone(&runner.cancel_signal());
    app.set_run_canceller(Box::new(move || cancel.cancel()));
    app.set_shutdown_flag(Arc::clone(shutting_down));
}

/// Run the display to its end, then close every lane in order.
///
/// The session's whole teardown as one ordered close: the run loop
/// ends; the shutdown flag goes up before any later claim can race a
/// reminder turn; the settled frame stops with its waiting prompts
/// re-echoed — then the question supervision is pulled, the LIVE runner
/// is cancelled through the shared cell, the driver joins bounded, the
/// late graduations and rescued corrections land in the transcript's
/// final writes, the app drops with the terminal still guarded, and the
/// signal bridge stands down. The run's own result comes back last: a
/// draw failure is reported only after every one of those has run.
///
/// # Errors
///
/// Propagates the draw failure the display's run ended with, after
/// every lane has closed.
async fn close_the_session_run(
    mut app: TuiApp,
    terminal: &mut dch_tui::SessionTerminal,
    state: &TuiObserverState,
    shutting_down: &Arc<AtomicBool>,
    questions: tokio::task::JoinHandle<()>,
    driver: tokio::task::JoinHandle<()>,
    signal_bridge: crate::signals::CancelBridge,
) -> Result<(), Box<dyn std::error::Error>> {
    let session = app.run(terminal).await;
    shutting_down.store(true, Ordering::SeqCst);
    let unclaimed = app.waiting_prompt_texts_at_exit();
    app.settle_exit_stop(terminal);
    app.echo_waiting_prompts_at_exit(unclaimed);
    questions.abort();
    cancel_the_live_runner(state);
    tear_down_driver_bounded(driver).await;
    app.drain_late_graduations_at_exit();
    app.echo_rescued_corrections_at_exit();
    drop(app);
    signal_bridge.stop().await;
    session
}

/// The names alone of a refused or dropped list, in its order.
///
/// The notice's spelling: an operator reads which settings a resume
/// refused or dropped by name, and the value beside each name in the list
/// is the saver's to act on, not the terminal's to print.
fn paths_of(entries: &[(Vec<String>, toml::Value)]) -> Vec<String> {
    entries.iter().map(|(keys, _)| keys.join(".")).collect()
}

/// Host one interactive session end to end.
///
/// Every construction step — config, working directory, agent,
/// terminal — runs before the alternate screen is entered, so a
/// failure reports to the user's normal terminal. Draw failures after
/// the session started are reported only once the guard has restored
/// the terminal, so the message never lands inside raw mode. A
/// resumed control shapes each step: the restored conversation seeds
/// both the agent's history and the display, the engine runs on the
/// model the session last ran — the envelope's own record — unless
/// the CLI names a model outright, and the session id is the loaded
/// one so auto-saves keep writing the resumed file. At the exit the
/// exporters are flushed within their bound, the recorder is dropped
/// off the runtime, and the log is flushed within its own: the lines
/// the exit logged land too, and the terminal stands restored by then,
/// so a dropped count is said where the operator reads.
///
/// # Errors
///
/// Returns a human-readable message when terminal initialization
/// fails or the session's runner cannot be constructed.
pub(crate) async fn run_tui_session(
    args: &Args,
    control: ResumeControl,
    install: Arc<crate::telemetry::TracingInstall>,
) -> Result<(), String> {
    report_startup_warn(&control);
    let mut launch = resolve_launch(args, &control)?;
    if let crate::resume::ResumeControl::Resumed(outcome) = &control
        && outcome
            .defaults_hash
            .is_some_and(|stored| stored != launch.defaults_hash)
    {
        crate::signals::report(&format!("dch: {}", crate::resume::DEFAULTS_MOVED));
    }
    if !launch.refused_overlay.is_empty() {
        crate::signals::report(&format!(
            "dch: refused session setting(s) a saved session may not carry: {}",
            paths_of(&launch.refused_overlay).join(", ")
        ));
    }
    if !launch.dropped_overlay.is_empty() {
        crate::signals::report(&format!(
            "dch: dropped session setting(s) the current defaults refuse: {}",
            paths_of(&launch.dropped_overlay).join(", ")
        ));
    }
    let config = launch.effective.clone();
    let notices = crate::telemetry::OperatorNotices::default();
    let telemetry = crate::telemetry::Recorder::new(crate::telemetry::configure(
        &install,
        &config,
        args,
        &crate::telemetry::Instance::now(crate::telemetry::Mode::Tui),
        notices.reporter(),
        &control,
    ));
    let outcome = Box::pin(session_under_recorder(
        control,
        &mut launch,
        &notices,
        &SessionTelemetry {
            recorder: &telemetry,
            install: &install,
        },
        &args.config.skill,
    ))
    .await;
    crate::telemetry::flush_exporters(&telemetry.handle, std::time::Duration::from_secs(2)).await;
    tokio::task::spawn_blocking(move || drop(telemetry))
        .await
        .ok();
    install.flush_log();
    outcome
}

/// The skills notice the display takes after a runner build: rows, diagnostics, matched `disable` names.
///
/// One `format!` per skill; the description's first line only (already
/// sanitised by discovery), the scope as the word the listing prints, and a
/// `detail` line carrying compatibility, allowed tools, and the two
/// invocation flags. Built at launch for [`TuiApp::set_skills`] and after
/// every rebuild — the rows must be the runner's that holds them now.
pub(crate) fn skills_notice(runner: &dch_loop::Runner) -> dch_tui::app::skills::SkillsNotice {
    use dch_tools::skills::SkillMeta;
    use dch_tools::skills::SkillScope;

    fn detail(skill: &SkillMeta) -> String {
        let mut parts: Vec<String> = Vec::new();
        if let Some(compatibility) = &skill.compatibility {
            parts.push(format!("compatibility: {compatibility}"));
        }
        if let Some(tools) = &skill.allowed_tools {
            parts.push(format!("allowed-tools: {tools} (shown, not enforced)"));
        }
        parts.push(if skill.model_invocable {
            "model-invocable: yes".to_owned()
        } else {
            "model-invocable: no — the user runs it with /skill".to_owned()
        });
        parts.push(if skill.user_invocable {
            "user-invocable: yes".to_owned()
        } else {
            "user-invocable: no — the model loads it on a match".to_owned()
        });
        parts.join(" · ")
    }

    let rows = runner
        .skills()
        .iter()
        .map(|skill| dch_tui::app::skills::SkillRow {
            name: skill.name.clone(),
            description: skill
                .description
                .lines()
                .next()
                .unwrap_or_default()
                .to_owned(),
            scope: match skill.source.scope {
                SkillScope::Project => "project",
                SkillScope::User => "user",
                SkillScope::Extra => "extra",
            },
            location: skill.skill_dir.display().to_string(),
            detail: detail(skill),
            argument_hint: skill.argument_hint.clone(),
            user_invocable: skill.user_invocable,
        })
        .collect();
    let diagnostics = runner
        .skill_diagnostics()
        .iter()
        .map(|diagnostic| format!("{}: {}", diagnostic.path.display(), diagnostic.message))
        .collect();
    dch_tui::app::skills::SkillsNotice {
        rows,
        diagnostics,
        disabled: runner.skill_disabled().to_vec(),
    }
}

/// The session, under a recorder that stands.
///
/// Everything from the cwd on: the display state, the runner, the signal
/// bridge, the driver and the terminal, to the exit lines. The recorder's
/// flush and drop are the caller's, [`run_tui_session`]'s, so an error
/// here is reported as soon as it is known. `requested_skills` are the
/// `--skill` names: checked against the launch runner before the terminal is
/// entered, and handed to the driver to render for the first turn — against
/// the runner that runs it, so a `/resume` before the first task fills the
/// placeholders for the session it runs — so an interactive session started
/// with the flag begins its first task with the instructions in context,
/// exactly as a headless run does — and a name the session cannot run is the
/// same configuration error, raised before the terminal is entered.
///
/// # Errors
///
/// A human-readable message when the cwd cannot be read, the session's
/// runner cannot be constructed, a `--skill` name is not one the session can
/// run, or the terminal fails.
async fn session_under_recorder(
    control: ResumeControl,
    launch: &mut LaunchConfig,
    notices: &crate::telemetry::OperatorNotices,
    telemetry: &SessionTelemetry<'_>,
    requested_skills: &[String],
) -> Result<(), String> {
    let config = launch.effective.clone();
    let flag_mode = config.runner.permission_mode;
    let workdir = std::env::current_dir().map_err(|err| format!("cannot determine cwd: {err}"))?;
    let state = new_display_state(config.security.redact_secrets);
    seed_resumed_tokens(&state, &control);
    let (lanes, permission_rx, prompt_rx, permission_memory) =
        InteractiveLanes::bridges(&config, &telemetry.recorder.handle);
    let shutting_down = Arc::new(AtomicBool::new(false));
    let runner = build_launch_runner(&config, &workdir, &state, &lanes, &shutting_down, &control)
        .await
        .map_err(|err| format!("agent construction: {err}"))?;
    let signal_bridge = arm_interrupt_bridge(&state, telemetry);
    let guidance = adopt_live_runner(&state, &runner);
    let questions = lanes.open(&runner);
    let model = config.api.model.clone();
    let mut driver_config = config.clone();
    let composer_history = dch_tui::input::ComposerHistory::new();
    let mut app = TuiApp::from_observer_state(config, state.clone());
    app.set_guidance(guidance);
    app.set_skills(skills_notice(&runner));

    seed_resumed_recall(&control, &composer_history, &mut app);
    let (submit_rx, session_tx) = wire_display_app(
        &mut app,
        launch,
        &composer_history,
        permission_rx,
        prompt_rx,
        &lanes,
        &workdir,
    );
    let queued_notices = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let notice_lane = session_tx.clone();
    let queued = Arc::clone(&queued_notices);
    notices.open(move |text| {
        queued
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(text.to_owned());
        post_session_notice(&notice_lane, text.to_owned());
    });
    let resumed = matches!(control, ResumeControl::Resumed(_));
    validate_requested_skills(&runner, requested_skills)?;
    let (saver, _session_id, resumed_machine) = launch_identity(
        (&mut app, &state),
        control,
        (&runner, &telemetry.recorder.handle),
        launch,
        flag_mode,
        model,
        &workdir,
    );
    let (initial_transcript, transcript_worker, exit_saver) = stage_transcript_worker(
        &mut app,
        &state,
        saver,
        &permission_memory,
        resumed,
        |app| {
            fail_permission_restore_closed_at_startup(app, &mut driver_config, &lanes, &session_tx);
        },
        &composer_history,
    );
    let (guard, mut terminal) =
        match open_session_terminal(&mut app, driver_config.display.mouse_capture) {
            Ok(opened) => opened,
            Err(error) => {
                say_queued_notices(
                    &queued_notices
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner),
                );
                return Err(error);
            }
        };

    arm_run_cancellation(&mut app, &runner, &shutting_down);
    seed_resumed_machine(
        resumed_machine.as_deref(),
        &state,
        app.conversation(),
        &initial_transcript,
    );
    let driver_context = session_driver_context(
        driver_config,
        launch,
        workdir.clone(),
        state.clone(),
        Arc::clone(&shutting_down),
        lanes,
    );
    let driver = spawn_session_driver(
        runner,
        submit_rx,
        driver_context,
        initial_transcript,
        session_tx,
        requested_skills.to_vec(),
    );

    let session = close_the_session_run(
        app,
        &mut terminal,
        &state,
        &shutting_down,
        questions,
        driver,
        signal_bridge,
    )
    .await;
    restore_and_print_exit(
        transcript_worker,
        guard,
        &exit_saver,
        state.todos_undone_captured(),
    );
    session.map_err(|err| format!("terminal error: {err}"))
}

/// Assemble the driver's context from the session's resolved pieces.
///
/// The session builder hands over the resolved config and the launch's
/// layers (defaults, overlay, flags, and the hash the file carries), its
/// shared state, and the run's CLI statements, and the sessions root
/// and flag overrides land here — the one place that knows where the
/// driver loads resumes from and which flags it owes precedence for
/// the session's whole life.
pub(crate) fn session_driver_context(
    config: dch_config::DchConfig,
    layers: &LaunchConfig,
    workdir: std::path::PathBuf,
    state: TuiObserverState,
    shutting_down: Arc<AtomicBool>,
    lanes: InteractiveLanes,
) -> DriverContext {
    let settled_mode = config.runner.permission_mode;
    DriverContext {
        config,
        settled_mode,
        defaults: Arc::new(layers.defaults.clone()),
        defaults_hash: Some(layers.defaults_hash),
        flags: Arc::new(layers.flags.clone()),
        overlay: layers.overlay.clone(),
        workdir,
        sessions_root: crate::session::sessions_dir(),
        state,
        shutting_down,
        lanes,
        overrides: RunOverrides {
            permission_named: layers.permission_named,
        },
    }
}

/// Join the writer inside the deaf window, then print the exit lines as one write.
///
/// The transcript writer joins with fatal signals deaf so a straggler
/// interrupt cannot take the process out mid-join, and before the
/// terminal restore stands the fatal net down outright — its
/// `_exit(130)` would drop whatever stdout still buffers, the resume
/// command included. The exit lines carry the session's last fact
/// beside the command: plan entries the final run left undone, stated
/// for the user who decides whether to resume. `None` means no run
/// settled a figure to state — the exit says the plan was never read
/// rather than claiming it finished clean.
/// The command's id is read from the save target after the join — the
/// session the LAST save wrote, whatever a `/clear` rotation or a
/// `/resume` retarget left in the cell, never the id the session
/// started under. A target no prompt opened has no file: there is no
/// session to resume, and the exit prints no command for it. What the
/// writer still owed after the join's one last ask is said beside
/// whatever else is printed — an accepted setting or a finished turn
/// the storage refused is otherwise lost in silence, and the next
/// resume reads the file without it ([`session_exit_text`]).
fn restore_and_print_exit(
    transcript_worker: TranscriptWorker,
    guard: dch_tui::TerminalGuard,
    saver: &Arc<std::sync::Mutex<Arc<crate::session::SessionSaver>>>,
    todos_undone: Option<usize>,
) {
    dch_tui::enter_signal_deaf_window();
    let lines = exit_text_after_join(transcript_worker, saver, todos_undone);
    dch_tui::exit_signal_deaf_window();
    dch_tui::ignore_fatal_signals();
    drop(guard);
    if let Some(lines) = lines {
        print_session_exit(&lines);
    }
}

/// The exit text, composed once the writer has joined.
///
/// The join's own answer — the saves it still owed after its one ask —
/// rides into the text beside the resume command and the plan's figure
/// ([`session_exit_text`]), read off the save target as it stands after the
/// last write.
fn exit_text_after_join(
    transcript_worker: TranscriptWorker,
    saver: &Arc<std::sync::Mutex<Arc<crate::session::SessionSaver>>>,
    todos_undone: Option<usize>,
) -> Option<String> {
    let owed = transcript_worker.join();
    let saver = saver
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    session_exit_text(&saver, todos_undone, owed)
}

/// Assemble the session's runner builder with every host axis attached.
///
/// The one place the TUI's registration set lives: the display
/// observer, the input-capturing middleware, the permission bridge,
/// the todo nudge — whose echo is deliberately the no-op (the
/// reminder must never surface as the user's words anywhere a user
/// reads; the turn's own answer is the only trace it leaves) and
/// whose leave-to-extend predicate answers from the session's
/// shutdown flag, so an exit already begun declines the reminder
/// turn before any request is spent on it — and the retirement
/// publisher, so each claim's dropped plan entries reach the display
/// the moment the claim makes them, while the run it precedes is
/// still in flight. A quit that races between the predicate's
/// acceptance and its own cancel may still pay for a reminder turn
/// the teardown then stops — the accepted residual of checking a
/// flag beside any engine turn. Last, when the telemetry handle is
/// live, [`crate::telemetry::attach`] joins the telemetry observer and
/// the tool capture — a no-op over a disabled handle, and the one place
/// a TUI runner gets them.
pub(crate) fn assemble_runner_builder<'a>(
    config: &'a dch_config::DchConfig,
    workdir: &std::path::Path,
    observer: dch_tui::TuiObserver,
    state: &dch_tui::TuiObserverState,
    lanes: &InteractiveLanes,
    shutting_down: &Arc<AtomicBool>,
    session: Option<uuid::Uuid>,
) -> dch_loop::RunnerBuilder<'a> {
    let nudge_gate = Arc::clone(shutting_down);
    let retirements = retirement_publisher(state);
    let builder = dch_loop::Runner::builder(config, workdir)
        .with_observer(Arc::new(observer) as Arc<dyn loopctl::observer::LoopObserver>)
        .with_middleware(Arc::new(
            dch_tui::CapturingMiddleware::new_with_input_redaction(
                Arc::clone(&state.tool_captures),
                config.security.redact_secrets,
            ),
        ))
        .with_permission_resolver(Arc::clone(&lanes.permission))
        .with_permission_mode_cell(Arc::clone(&lanes.mode_cell))
        .with_permission_config_rules(lanes.config_rules_view())
        .with_permission_memory(lanes.memory_snapshot())
        .with_retirement_sink(retirements)
        .with_request_prompt_sink(dch_telemetry::hold_request_prompt)
        .with_todo_nudge(
            move |_reminder| {
                // No row: the reminder must not surface as the user's
                // words anywhere a user reads — not the transcript, not
                // the saved files, not the listing. The turn itself is
                // the engine's to run; its answer lands in the
                // transcript on its own.
            },
            move || !nudge_gate.load(Ordering::SeqCst),
        );
    let builder = match session {
        Some(session) => builder.with_session_id(session),
        None => builder,
    };
    crate::telemetry::attach(builder, &lanes.telemetry)
}

/// The session a launch resume continues, for the engine to answer as its
/// own.
///
/// `None` on a fresh start: the engine mints an id and the transcript
/// adopts it. A resumed control names the saved session, and the runner
/// built for it takes that id
/// (see [`dch_loop::RunnerBuilder::with_session_id`]).
fn resumed_session_of(control: &ResumeControl) -> Option<uuid::Uuid> {
    match control {
        ResumeControl::Resumed(outcome) => Some(outcome.session_id),
        ResumeControl::Fresh { .. } => None,
    }
}

/// Seed a launch's composer recall from its resume.
///
/// A resumed session's own prompts — exactly as its envelope recorded
/// them, oldest first — become what the editor recalls and what the
/// shared cell carries to the save lane, before any prompt can land; a
/// fresh launch seeds neither with anything. One list for both holders,
/// so a restart opens on the recall the session already carried instead
/// of overwriting it with whatever is typed next.
fn seed_resumed_recall(
    control: &ResumeControl,
    cell: &dch_tui::input::ComposerHistory,
    app: &mut TuiApp,
) {
    let history = match control {
        ResumeControl::Resumed(outcome) => outcome.history.clone(),
        ResumeControl::Fresh { .. } => Vec::new(),
    };
    cell.replace(history.clone());
    app.seed_composer_history(history);
}

/// The machine history a resumed launch seeds the engine with.
///
/// The engine half of the control's shape: only a resumed control
/// carries a machine record to seed from, and a fresh start runs on
/// an empty history by definition.
fn resume_history_for_launch(
    control: &ResumeControl,
    redact_secrets: bool,
) -> Option<Vec<loopctl::message::Message>> {
    match control {
        ResumeControl::Resumed(outcome) => {
            Some(crate::resume::history_for_resume(outcome, redact_secrets))
        }
        ResumeControl::Fresh { .. } => None,
    }
}

/// Build the session's runner with every host axis attached.
///
/// Both session entries construct the live agent through here: a
/// fresh launch builds its first runner and a mid-session `/resume`
/// rebuilds the live one the same way — the registration set
/// assembled, the machine history mounted only when the resume's own
/// record brought one, and the build awaited. The observer rides the
/// shared state's own clone, so the engine's events land in the cells
/// the display already reads. A `session` names a session that already
/// stands, and the engine takes it as its own id. Each caller words its
/// own failure; the construction itself says nothing about which entry
/// asked.
///
/// # Errors
///
/// Propagates the engine's own construction failure, verbatim; the
/// caller words it for its path.
async fn build_session_runner(
    config: &dch_config::DchConfig,
    workdir: &std::path::Path,
    state: &TuiObserverState,
    lanes: &InteractiveLanes,
    shutting_down: &Arc<AtomicBool>,
    history: Option<Vec<loopctl::message::Message>>,
    session: Option<uuid::Uuid>,
) -> Result<dch_loop::Runner, dch_loop::RunnerError> {
    let observer = state.clone().into_observer().0;
    let mut builder = assemble_runner_builder(
        config,
        workdir,
        observer,
        state,
        lanes,
        shutting_down,
        session,
    );
    if let Some(history) = history {
        builder = builder.with_history(history);
    }
    builder.build().await
}

/// Re-record on the runner the files the resumed conversation had
/// already read.
///
/// The read-guard half both resumes owe the write guard: a file the
/// session read before it was saved gets its baseline re-recorded on
/// the rebuilt runner, so an edit-resume may still write it. Every
/// path's recording failure is soft — a vanished file costs nothing
/// but its own baseline.
async fn record_resumed_reads(runner: &dch_loop::Runner, outcome: &crate::resume::ResumeOutcome) {
    for path in crate::resume::resumed_read_paths_with_machine(
        &outcome.messages,
        outcome.machine.as_deref(),
    ) {
        let _recorded = runner.record_resumed_read(&path).await;
    }
}

/// Hand the shared state the live runner's handles and return the
/// display's guidance share.
///
/// The adoption both resumes perform, once per runner so it is never
/// half-done: the context-window cell takes the new runner's window,
/// the cancel-signal cell its stop wire, and the guidance cell the
/// panel's own steer handle — stored together, so the display's
/// Esc,Esc and Ctrl+S always reach the CURRENT runner. The guidance
/// comes back for the launch's own app wiring; a mid-session resume
/// lets the stored share stand.
fn adopt_live_runner(
    state: &TuiObserverState,
    runner: &dch_loop::Runner,
) -> Option<Arc<dyn dch_tui::Guidance>> {
    state
        .context_window
        .store(runner.context_window(), Ordering::SeqCst);
    let guidance: Option<Arc<dyn dch_tui::Guidance>> = Some(Arc::new(LoopGuidance {
        steering: runner.steering(),
    }));
    state.adopt_runner_handles(runner.cancel_signal(), guidance.clone());
    guidance
}

/// Await the driver with a bound, then tear it down.
///
/// The exit is prompt even when the run will not die politely: a
/// wedged tool or a stubborn stream gets a bounded wait, then the
/// task is torn down — the session's halves were persisted by the
/// settle above, so nothing more can be saved by waiting. Whatever the
/// run had already settled for the exit lines stands: the bound is on
/// the join, not on what the run reported before it.
///
/// The abort is reaped under its own short bound: a poll already in
/// flight on another worker finishes the synchronous tail it is in —
/// the exit-owned cancel's publication into the error lane, which the
/// late drain that follows strips by name — before the session reads
/// the lanes, so no publication can outlive the strip and land as a
/// twin record. A driver wedged inside a synchronous section still
/// costs only the reap's bound, never the wait the first bound refused.
pub(crate) async fn tear_down_driver_bounded(driver: tokio::task::JoinHandle<()>) {
    let mut driver = driver;
    if tokio::time::timeout(std::time::Duration::from_millis(500), &mut driver)
        .await
        .is_err()
    {
        driver.abort();
        if tokio::time::timeout(std::time::Duration::from_millis(100), &mut driver)
            .await
            .is_err()
        {
            tracing::debug!("the driver stayed wedged through the abort's reap");
        }
    }
}

/// Install the session's turn-end persistence hook.
///
/// Every hook fire publishes one completion — the conversation and the
/// machine half beside it — under one saver, pinned once under the saver
/// lock: the target's own while it still stands on the panel's session,
/// otherwise the saver the retarget retired, so a completion that drains
/// after a resume is filed under the conversation that produced it
/// instead of dropped, and never under the session that followed. A
/// rotation's window is not this publish's: the clear empties the view
/// at its keystroke and nothing of it is published until the verdict.
/// Both halves enter the queue in that one
/// locked step; with each half taking its own pin, a resume landing
/// between the two filed the outgoing session's history under the
/// incoming one's saver. The publish stamps the display half first and
/// the machine half never before it, so the pair rule on resume reads
/// the engine half as the newer of the pair. The publish that opens the
/// target replays the permission write-through after it when something
/// stands to write — the first prompt's lands a rule remembered before
/// that prompt and withheld, the target having no file, and the pair as
/// it stands is written then; a resumed target is opened by the retarget,
/// so a completion filed under a retired saver never replays it.
/// The engine truth comes from the
/// fire's own history when a turn end just graduated, and otherwise
/// from the newest history however it was last known — only under the
/// panel's own session: the driver stores a resumed session's history
/// before the verdict moves the panel, and that cache is never filed
/// under the conversation the panel still holds. A run's
/// trailing error rows re-stamp the display half after the engine
/// half's own publish, and without a re-stamp beside them the pair
/// rule would read the engine half stale and the next resume would
/// derive from the display transcript instead of adopting.
/// A settings commit is no publish of
/// this hook's: its envelope reaches the file through the saver's own
/// metadata save, with no live history or totals read for it, so a
/// verdict taken after a resume moved the saver can never carry the
/// resumed session's counters under the ended one. The counters are read
/// only when they are stamped for the panel's session: a resume seeds them
/// before it moves the saver, and a completion draining in that window is
/// published under the session's own last totals instead.
fn install_turn_end_hook(
    app: &mut TuiApp,
    state: &dch_tui::TuiObserverState,
    transcript_handle: TranscriptHandle,
    memory: &dch_tui::PermissionMemory,
) {
    let hook_tokens = Arc::clone(&state.tokens);
    let hook_state = state.clone();
    let memory = memory.clone();
    app.set_turn_end_hook(Box::new(move |conversation, machine| {
        let was_opened = transcript_handle.is_opened();
        let panel_session = *hook_state
            .panel_session
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let history = machine
            .map(Arc::clone)
            .or_else(|| hook_state.cached_machine_history());
        let machine = history.map(|history| MachineSnapshot {
            messages: filtered_machine_history(&history),
            saved_at: chrono::Utc::now(),
            compactions: recorded_compactions(conversation),
            saver: None,
            paired: None,
        });
        let (counters_own, counters) =
            token_snapshot_owned(&hook_tokens, &hook_state.token_session);
        let counters_are_the_panel_s =
            counters_own.is_none_or(|owned| panel_session.is_none_or(|panel| owned == panel));
        let Some(published) = transcript_handle.send_pair_as(
            panel_session,
            conversation.to_vec(),
            counters_are_the_panel_s.then_some(counters),
            machine,
        ) else {
            return;
        };
        if published && !was_opened && memory.stands_to_write() {
            memory.persist_now();
        }
    }));
}

/// The machine history a save persists, minus the nudge's follow-up
/// prompt.
///
/// The end-of-run nudge's reminder reaches the engine's committed
/// history as a user message — the engine's only post-run mechanism
/// works that way — and persisting it would replay the reminder as the
/// user's own words on every resume. The display owes it no row and
/// the file owes it no message: the shared filter drops exactly the
/// wording the hook emits (see
/// [`dch_loop::history_without_nudge`]) and merges the follow-up
/// turn's answer into the assistant message it now directly follows,
/// so the saved history keeps the alternating shape providers
/// replay.
pub(crate) fn filtered_machine_history(
    history: &Arc<Vec<loopctl::message::Message>>,
) -> Arc<Vec<loopctl::message::Message>> {
    Arc::new(dch_loop::history_without_nudge(history))
}

/// The exit lines the TUI prints once a session ends.
///
/// A `Resume with:` label, then the copy-pasteable command on its own
/// line — and, when the session ends with unfinished plan entries, a
/// third line stating that work as a fact (`N todo item(s) left
/// unfinished`). Nothing else of its own — a save the writer still owed
/// is said beside these lines by [`session_exit_text`] — so the exit
/// leaves exactly the instruction and the standing work behind.
/// Printed after the transcript writer joins and the terminal is
/// restored, on clean exits and failures alike, and only for a session
/// whose file stands ([`session_exit_line_for`]).
fn session_exit_line(session_id: uuid::Uuid, todos_undone: Option<usize>) -> String {
    let resume = format!("Resume with:\ndch --resume {session_id}");
    match todos_undone {
        Some(0) => resume,
        Some(undone) => {
            let plural = if undone == 1 { "" } else { "s" };
            format!("{resume}\n{undone} todo item{plural} left unfinished")
        }
        None => format!(
            "{resume}\nthe run ended before its plan was read — dch cannot \
             say whether todo items stand open"
        ),
    }
}

/// The exit lines for the session the save target names, when its
/// file stands.
///
/// A launch no prompt opened holds an id and no file: there is no
/// session to resume, and a command for it would name nothing a resume
/// could load, so the exit says nothing. A target whose file stands —
/// the first prompt's, a `/clear`'s successor once prompted, a resumed
/// one — is named, with the plan's figure beside the command.
fn session_exit_line_for(
    saver: &crate::session::SessionSaver,
    todos_undone: Option<usize>,
) -> Option<String> {
    saver
        .exists()
        .then(|| session_exit_line(saver.session_id(), todos_undone))
}

/// The exit text: the session's lines, then any saves still owed at the join.
///
/// A session whose file stands is named with the plan's figure beside
/// the command; one whose file does not is not — and a save the writer
/// still owed is said either way, since a write the session accepted
/// and the storage refused is otherwise lost in silence, whichever
/// session it belonged to. `None` when there is nothing to say.
fn session_exit_text(
    saver: &crate::session::SessionSaver,
    todos_undone: Option<usize>,
    owed: usize,
) -> Option<String> {
    let mut lines = session_exit_line_for(saver, todos_undone).unwrap_or_default();
    if owed > 0 {
        if !lines.is_empty() {
            lines.push('\n');
        }
        lines.push_str(&unsaved_save_verdict(owed));
    }
    (!lines.is_empty()).then_some(lines)
}

/// The exit line for the saves the writer still owed when the process quit.
///
/// Names the count the join answered
/// ([`TranscriptWorker::join`](crate::tui::transcript::TranscriptWorker::join)):
/// what the session accepted and ran with, and what the file does not hold.
/// The next resume is the reader that meets the gap, so the line says where
/// it shows.
fn unsaved_save_verdict(owed: usize) -> String {
    match owed {
        1 => "1 session save could not be written; the next resume reads the file without it"
            .to_string(),
        n => format!(
            "{n} session saves could not be written; the next resume reads the files without \
             them"
        ),
    }
}

/// Print the exit lines as one write, once the terminal is restored.
///
/// `println!` would send the label and the command as separate
/// writes — the formatter emits the argument and its newline as two
/// pieces, and the line writer flushes only through the first
/// newline, leaving the command buffered in userspace between them.
/// Anything that ends the process in that gap — above all the deaf
/// fatal handler's `_exit(130)` — drops the buffered half, leaving
/// the label standing over a command that never printed. One
/// `write_all` of the whole two-line string leaves through a single
/// flush, so the lines reach the terminal together or not at all.
fn print_session_exit(lines: &str) {
    use std::io::Write as _;

    let mut lines = lines.to_string();
    lines.push('\n');
    let mut stdout = std::io::stdout().lock();
    drop(stdout.write_all(lines.as_bytes()));
    drop(stdout.flush());
}

/// The workdir's checked-out branch, read from the repository's
/// `HEAD` file — no subprocess.
///
/// A symbolic ref yields its branch name (`ref: refs/heads/x` →
/// `x`), a detached head its seven-character commit id — a full
/// object id of either width git writes, SHA-1's 40 hex characters
/// or SHA-256's 64 — and a
/// linked worktree's `.git` pointer file resolves to the gitdir
/// holding the real `HEAD`. Anything else — no repository, an
/// unreadable head, a ref outside `refs/heads` — reads as no
/// branch, and the caller shows none.
fn git_branch(workdir: &Path) -> Option<String> {
    let dot_git = workdir.join(".git");
    // A linked worktree's `.git` is a file naming the real gitdir;
    // a plain repository's is the directory holding `HEAD` itself.
    let head = match std::fs::read_to_string(&dot_git) {
        Ok(pointer) => {
            let gitdir = pointer.trim().strip_prefix("gitdir: ")?;
            Path::new(gitdir).join("HEAD")
        }
        Err(_) => dot_git.join("HEAD"),
    };
    let head = std::fs::read_to_string(head).ok()?;
    let head = head.trim();
    if let Some(branch) = head.strip_prefix("ref: refs/heads/") {
        return Some(branch.to_string());
    }
    let hex = head.chars().all(|c| c.is_ascii_hexdigit());
    let detached = hex && matches!(head.len(), 40 | 64);
    detached.then(|| head.chars().take(7).collect())
}

/// Fold the identity's newest queued state into a loaded resume.
///
/// The envelope — model, permission mode, recorded name, layer, recall,
/// defaults hash — rides the adoption whenever the save lane holds any
/// queued state of the session, and over whatever record stands: it is the
/// newest saver's settings reconciled over the disk
/// ([`settings_over_the_file`](crate::session::SessionSaver::settings_over_the_file)),
/// exactly what the pending save would land, so a longer disk recall or a
/// newer disk row says nothing about whether the edit reached the file — a
/// theme accepted after another instance's publish, a stricter mode the
/// session recorded, each is applied here as its own write would apply it.
/// The recall is the reconciled one for the same reason: the file's prompts
/// with the saver's own added, never a shorter list over a longer.
///
/// The transcript is selected apart, by provenance
/// ([`disk_supersedes_queued`](crate::resume::disk_supersedes_queued)),
/// decided before the machine file is read and handed in as `superseded`:
/// a transcript still waiting on the writer is newer than the file it will
/// become, and the adopted outcome then reads the queued display, totals,
/// and machine history — compaction count included — under the queued
/// stamp, so the resumed runner cannot step back over a publish the stalled
/// writer has not flushed yet; a disk record the queue does not extend
/// keeps its own rows, accounting, history and stamp, since folding the
/// older queue over it would trade a finished turn for the queue's. The
/// same decision picks the machine floor, so the record the resume keeps
/// and the history it is judged against are one choice. A launch-flag-named
/// mode still outranks the queued one.
fn adopt_queued_snapshots(
    outcome: &mut crate::resume::ResumeOutcome,
    queued: crate::tui::transcript::QueuedForResume,
    superseded: bool,
) {
    outcome.model = queued.model;
    outcome.permission_mode = queued.permission_mode;
    let (owned, refused) = queued.overlay.session_owned();
    debug_assert!(
        refused.is_empty(),
        "the saver's layer is the adopted one and can hold only what a session may carry: \
         {refused:?}"
    );
    outcome.overlay = owned;
    outcome.history = queued.history;
    outcome.defaults_hash = queued.defaults_hash;
    if queued.title.is_some() {
        outcome.title = queued.title;
    }
    let Some(transcript) = queued.transcript else {
        outcome.saved_at = queued.saved_at;
        return;
    };
    if superseded {
        return;
    }
    outcome.saved_at = queued.saved_at;
    outcome.messages = transcript.messages;
    outcome.tokens = transcript.tokens;
    if let Some((machine, compactions)) = transcript.machine {
        outcome.machine = Some(
            std::sync::Arc::try_unwrap(machine).unwrap_or_else(|shared| shared.as_ref().clone()),
        );
        outcome.machine_compactions = compactions;
    }
}

/// The mode a resumed session runs under, and the mode it records.
///
/// A flag named at launch governs both: the live config's mode stands
/// and is recorded onto the save target. Otherwise the resumed file's
/// own mode stands — falling back to the file default the launch
/// recorded when the file names none — and only a saved mode is
/// recorded, since an absent one means the configuration governs.
fn resumed_modes(
    context: &DriverContext,
    config: &dch_config::DchConfig,
    outcome: &crate::resume::ResumeOutcome,
) -> (
    dch_config::PermissionMode,
    Option<dch_config::PermissionMode>,
) {
    let standing_mode = if context.overrides.permission_named {
        context.config.runner.permission_mode
    } else {
        config.runner.permission_mode
    };
    let recorded_mode = if context.overrides.permission_named {
        Some(standing_mode)
    } else {
        outcome.permission_mode
    };
    (standing_mode, recorded_mode)
}

/// Write the mode a launch flag named onto the resumed session's adopted
/// layer, or leave the layer as it was adopted.
///
/// The launch's rule ([`resolve_launch`]
/// writes the flag last, over the adopted record), mid-session: a flag
/// named at launch is the process's own standing override, so it
/// replaces whatever entry the resumed file carried — the loop runs that
/// mode, and the layer and the file must say so rather than record a
/// mode nothing enforces. Without a flag the adopted layer is already
/// right: the file's own entry stands, and one the defaults refused
/// stays dropped instead of being written back.
fn adopt_resumed_permission_mode(
    overlay: &mut dch_config::SessionOverlay,
    named: Option<dch_config::PermissionMode>,
) {
    if let Some(mode) = named {
        overlay.set(
            "runner.permission_mode",
            toml::Value::String(mode.as_str().to_string()),
        );
    }
}

/// Load the session a `/resume` asks for, or say why it cannot.
///
/// The reading half of the mid-session resume: an id that is not one,
/// a file that will not load — each posts its notice and comes back
/// `None`, leaving the loop's decision to the caller. Answers the record
/// kept beside whether it supersedes the queue's transcript, for the
/// retarget to settle the queue by
/// ([`AdoptedState::superseded`](crate::tui::transcript::AdoptedState::superseded)).
/// The session's newest queued state is folded over the file's: a transcript
/// still waiting on the writer is adopted in place of the stale file, and
/// the envelope of any queued save — a commit the writer has not landed —
/// over the file's own, whatever the writer's timing and whatever the file
/// holds. Which transcript is the newer record is judged by provenance,
/// never by the stamps the clocks wrote
/// ([`disk_supersedes_queued`](crate::resume::disk_supersedes_queued)): the
/// queue's while its rows extend the disk's, the disk's once they do not.
/// The disk machine snapshot is judged against the transcript the resume
/// keeps, chosen by that one decision before the machine file is read: the
/// later of the queued transcript's stamp and the disk record's when the
/// queue is the newer record, the disk's own when the disk supersedes the
/// queue.
fn load_resumable_session(
    id: &str,
    transcript: &TranscriptHandle,
    sessions_root: &Path,
    session_tx: &mpsc::UnboundedSender<SessionUpdate>,
) -> Option<(uuid::Uuid, crate::resume::ResumeOutcome, bool, u64)> {
    let Ok(target) = uuid::Uuid::parse_str(id) else {
        post_session_notice(
            session_tx,
            format!("{id} is not a session id — nothing was resumed"),
        );
        return None;
    };
    let queued = transcript.latest_queued_for(target);
    let read_through = queued
        .as_ref()
        .map_or_else(|| transcript.read_through(), |queued| queued.read_through);
    load_read_session(target, queued, read_through, sessions_root, session_tx)
}

/// Say what a superseded retirement set aside, when it set anything aside.
///
/// A reply that completed while the resume read and adopted is not in the
/// resumed conversation and was not saved: its publish predates the record
/// the resume kept, and letting its write through would overwrite that
/// record with an older lineage. The notice names the prompt it answered,
/// so the operator knows which turn to ask for again.
fn report_set_aside(
    session_tx: &mpsc::UnboundedSender<SessionUpdate>,
    set_aside: &[crate::tui::transcript::LatePublish],
) {
    if set_aside.is_empty() {
        return;
    }
    let named: Vec<String> = set_aside
        .iter()
        .map(|late| {
            late.prompt.as_ref().map_or_else(
                || format!("{} rows", late.rows),
                |prompt| format!("{prompt:?}"),
            )
        })
        .collect();
    post_session_notice(
        session_tx,
        format!(
            "a turn that completed during the resume was set aside, its rows superseded by the \
             record the resume kept — not in the resumed conversation, and not saved: {}",
            named.join("; ")
        ),
    );
}

/// Load a session whose queue was already read, for a resume.
///
/// The reading half's second step: the queue read is the caller's, so the
/// same entry can be settled against a file another writer changed after
/// that read — the settings come from the file this load reads, under the
/// queued saver's marks
/// ([`settings_over`](crate::session::SessionSaver::settings_over)), never
/// from the queue read's own reconciliation over an earlier file.
fn load_read_session(
    target: uuid::Uuid,
    queued: Option<crate::tui::transcript::QueuedForResume>,
    read_through: u64,
    sessions_root: &Path,
    session_tx: &mpsc::UnboundedSender<SessionUpdate>,
) -> Option<(uuid::Uuid, crate::resume::ResumeOutcome, bool, u64)> {
    let provenance = queued
        .as_ref()
        .map(|queued| crate::resume::QueuedProvenance {
            rows: queued
                .transcript
                .as_ref()
                .map(|transcript| transcript.messages.as_slice()),
            retried: queued
                .transcript
                .as_ref()
                .is_some_and(|transcript| transcript.retried),
            transcript_saved_at: queued
                .transcript
                .as_ref()
                .map(|transcript| transcript.saved_at),
            saver: queued.saver.as_ref(),
        });
    let Ok((mut outcome, settings, superseded)) =
        crate::resume::load_for_resume_in_with_floor(target, sessions_root, provenance.as_ref())
    else {
        post_session_notice(
            session_tx,
            format!("session {target} could not be loaded — the loop kept its conversation"),
        );
        return None;
    };
    if let (Some(mut queued), Some(settings)) = (queued, settings) {
        let (model, permission_mode, title, overlay, history, defaults_hash) =
            settings.into_parts();
        queued.model = model;
        queued.permission_mode = permission_mode;
        queued.title = title;
        queued.overlay = overlay;
        queued.history = history;
        queued.defaults_hash = defaults_hash;
        adopt_queued_snapshots(&mut outcome, queued, superseded);
    }
    Some((target, outcome, superseded, read_through))
}

/// The error a live resume answers when the adopted session's own layer
/// cannot resolve against today's defaults.
///
/// The per-entry adoption and the whole-set refinement have already run,
/// each dropping what today's defaults refuse and naming it, so what
/// still refuses is the defaults' own fault: a genuine refusal, not a
/// silently inherited default.
#[derive(Debug, thiserror::Error)]
pub(crate) enum ResumedConfigError {
    /// The layers still refuse after the per-entry adoption and the
    /// whole-set refinement.
    ///
    /// Carries the loader's own message, which names the field and the
    /// bound the merged document breaks.
    #[error("{0}")]
    Unresolvable(String),
}

/// What the live resume's read of the saved layer hands back.
///
/// The resolved configuration, the adopted layer, the notice naming what
/// was refused or dropped, and those entries by their keys and values for
/// the saver's removal.
type AdoptedLayer = (
    dch_config::DchConfig,
    dch_config::SessionOverlay,
    Option<String>,
    Vec<(Vec<String>, toml::Value)>,
);

/// Resolve the resumed session's own layer over the defaults, with this
/// run's flags above it.
///
/// The trust boundary runs first, as it does at a launch: a path a saved
/// session may not carry — a server command, the containment opt-out, a
/// rule or preset definition, a credential — is refused by name before the
/// defaults see the layer, and nothing of it reaches the runner or the
/// saver. The session's choices that remain ride the adoption; the mirrors
/// seed what the overlay lacks; a flag outranks them both — the same
/// precedence a launch resolution gives them. Entries the defaults refuse
/// are dropped one by one and named (the launch path's own rule, on the
/// live path), and the live preset selection is lane state the adoption
/// must not withdraw. What the cut refused and the defaults dropped comes
/// back as one text rather than being posted here: the notice row holds
/// one text, and the resume's own verdict may have more to say — a
/// defaults move, damaged permissions — so the caller joins them. The
/// paths come back beside the text, for the saver's removal marks.
///
/// # Errors
///
/// Returns [`ResumedConfigError::Unresolvable`] when the layers still
/// refuse after the per-entry adoption — the caller refuses the resume
/// rather than running a session on the previous session's provider.
fn resumed_run_config(
    context: &DriverContext,
    outcome: &crate::resume::ResumeOutcome,
) -> Result<AdoptedLayer, ResumedConfigError> {
    let mut overlay = outcome.overlay.clone();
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
    let dch_config::AdoptedOverlay {
        overlay,
        refused,
        dropped,
    } = dch_config::adopt_resumed_overlay(&context.defaults, &context.flags, &overlay)
        .map_err(|err| ResumedConfigError::Unresolvable(err.to_string()))?;
    let refused_notice = (!refused.is_empty()).then(|| {
        format!(
            "refused session setting(s) a saved session may not carry: {} — the rest is \
             your defaults file's",
            paths_of(&refused).join(", ")
        )
    });
    let dropped_notice = (!dropped.is_empty()).then(|| {
        format!(
            "dropped session setting(s) the current defaults refuse: {}",
            paths_of(&dropped).join(", ")
        )
    });
    let layer_notice = join_notices(refused_notice, dropped_notice);
    let config = crate::headless::resolve(&context.defaults, &overlay, &context.flags)
        .map_err(|err| ResumedConfigError::Unresolvable(err.to_string()))?;
    Ok((config, overlay, layer_notice, {
        let mut refused = refused;
        refused.extend(dropped);
        refused
    }))
}

/// Adopt the rebuilt runner for the resumed session, or refuse.
///
/// The adoption decision of a mid-session resume, in one gate: the
/// shared build mounts the resumed machine history and awaits the new
/// runner; a success attaches the live lanes to it before it takes
/// the loop's place, and a failure says so beside the engine's own
/// reason and leaves the loop exactly as it stood — the caller keeps
/// its conversation and reports the refusal.
async fn adopt_resumed_runner(
    context: &DriverContext,
    config: &dch_config::DchConfig,
    machine: &[loopctl::message::Message],
    id: &str,
    session: uuid::Uuid,
    session_tx: &mpsc::UnboundedSender<SessionUpdate>,
) -> Option<dch_loop::Runner> {
    let built = build_session_runner(
        config,
        &context.workdir,
        &context.state,
        &context.lanes,
        &context.shutting_down,
        Some(machine.to_vec()),
        Some(session),
    )
    .await;
    match built {
        Ok(built) => {
            context.lanes.attach(&built);
            super::rebuilds::refresh_skills_rows(session_tx, &built);
            Some(built)
        }
        Err(err) => {
            post_session_notice(
                session_tx,
                format!(
                    "session {id} could not be adopted — the loop kept its conversation ({err})"
                ),
            );
            None
        }
    }
}

/// Enforce a resumed session's remembered permissions, or close the
/// lane.
///
/// The enforcement half of a mid-session resume: the saved rules are
/// adopted into the live lane; when their file was damaged, the mode
/// the engine will actually run under replaces the resumed standing
/// in the session's config, and the repair notice — worded once here
/// — says what stands until `/permissions` repair.
/// Enforce the resumed session's permissions, and say so when its saved permissions are damaged.
///
/// The gate's half of the adoption. A damaged record drops the remembered
/// rules and tightens to the configured ones, with side effects asking,
/// until `/permissions repair`: the notice is answered for the caller to
/// post beside whatever else the adoption has to say, since the notice row
/// holds one text and a second post would replace the first.
fn enforce_resumed_permissions(
    transcript: &TranscriptHandle,
    context: &mut DriverContext,
    standing_mode: dch_config::PermissionMode,
) -> (dch_config::PermissionMode, Option<String>) {
    let (enforced_mode, permissions_damaged) =
        adopt_resumed_permissions(transcript, context, standing_mode);
    let damage = permissions_damaged.then(|| {
        context.config.runner.permission_mode = enforced_mode;
        "the saved permissions are damaged — remembered rules were dropped; \
         side effects ask, and the configured rules stay tightened, until \
         /permissions repair (the damage marker rides inside the permissions \
         file — hand-fixing the file leaves it standing)"
            .to_string()
    });
    (enforced_mode, damage)
}

/// The display's report of a resume that happened.
///
/// The update that re-seeds the conversation after the swap: the
/// loaded transcript whole, the continued token figures, and the mode
/// the session now runs under — under the id the save target moved
/// onto, so a later `/resume` names exactly this session.
fn resumed_session_update(
    target: uuid::Uuid,
    outcome: crate::resume::ResumeOutcome,
    permission_mode: dch_config::PermissionMode,
    overlay: dch_config::SessionOverlay,
    history: Vec<String>,
    generation: u64,
) -> SessionUpdate {
    SessionUpdate::Resumed {
        id: target.to_string(),
        transcript: outcome.messages,
        tokens: ResumedTokens {
            cumulative_input: outcome.tokens.cumulative_input,
            cumulative_output: outcome.tokens.cumulative_output,
            last_input: outcome.tokens.last_input_tokens,
            context_tokens: outcome.tokens.context_tokens,
        },
        permission_mode,
        overlay,
        history,
        generation,
    }
}

/// Tell the display a resume was refused: the current session stands.
///
/// Sent on every refusal of a live resume — a target that cannot be
/// loaded, settings that no longer resolve, a runner that cannot be built
/// — so the display stops waiting for the adopted session and lets go of
/// the prompts it kept aside for it, the current recall never having lost
/// them.
fn refuse_resume(session_tx: &mpsc::UnboundedSender<SessionUpdate>) {
    if session_tx.send(SessionUpdate::ResumeRefused).is_err() {
        tracing::warn!("the refused resume landed but the display is gone");
    }
}

/// The notice that says the defaults file moved under a resumed session, when it did.
///
/// The launch statement's wording for the live path
/// ([`DEFAULTS_MOVED`](crate::resume::DEFAULTS_MOVED)): a target saved against
/// a different defaults file than the one the session runs on is resumed
/// with the current defaults, and the notice row says so — the display keys
/// and limits the target never set follow them from here on, an override is
/// how one value is pinned. Answered only when both the saved record and
/// the running session carry a hash and the two differ: an older session
/// that recorded no hash says nothing, since nothing was recorded to move
/// from, and neither does a session whose defaults were never hashed. The
/// caller posts it, joined with whatever else the adoption has to say: the
/// notice row holds one text, and a second post would replace the first.
fn defaults_moved_notice(recorded: Option<u64>, running: Option<u64>) -> Option<String> {
    (matches!(
        (recorded, running),
        (Some(recorded), Some(running)) if recorded != running
    ))
    .then(|| crate::resume::DEFAULTS_MOVED.to_string())
}

/// Two notices the lane could only hold one of, said in one text, the first before the second.
///
/// The notice row is a single slot: two posts in one verdict would leave
/// only the second standing. Both sentences ride one text instead, in the
/// order the caller joins them — on a resume, what the trust boundary
/// refused first, since it says what the file tried to carry; the defaults
/// move next, which explains what the session now runs under; the damage
/// last — each as it would have stood alone.
fn join_notices(first: Option<String>, second: Option<String>) -> Option<String> {
    match (first, second) {
        (Some(first), Some(second)) => Some(format!("{first} {second}")),
        (Some(only), None) | (None, Some(only)) => Some(only),
        (None, None) => None,
    }
}

/// The live resume: adopt a saved session's history, file, and display.
///
/// The driver alone can load: it parses the id, reads the saved pair
/// from the sessions root, rebuilds the runner on the restored machine
/// history — under the saved session's own model, adopted through its
/// `[[models]]` entry exactly as a launch resume adopts it, unless the
/// run's `--model` flag named one outright — with the same read-guard
/// baselines a launch resume builds, restores the token accounting into
/// the shared state, retargets the
/// save target onto the session's own file, and publishes the machine
/// snapshot under it — the target must own the pin before the adopted
/// history publishes, or the write lands under the outgoing session
/// and its newer stamp hands a later resume the wrong pair. Once the
/// runner stands, a target saved against a different defaults file than
/// the running session's is said to have moved under it
/// ([`defaults_moved_notice`]) — the adoption goes through on the current
/// defaults either way — and that sentence and the damage notice, when
/// both apply, ride one text: the notice row holds a single notice. Only then
/// does the loaded transcript travel to the display, which re-seeds
/// from it. Every failure — a malformed id, an unreadable session, a
/// refused rebuild — posts a notice and leaves the loop exactly as it
/// stood. Returns whether the resumed runner replaced the loop's
/// conversation — every refusal keeps it and reports `false`, so the
/// driver can tell a boundary the old conversation named from one the
/// new one owns.
pub(crate) async fn resume_into_session(
    runner: &mut dch_loop::Runner,
    transcript: &TranscriptHandle,
    session_tx: &mpsc::UnboundedSender<SessionUpdate>,
    context: &mut DriverContext,
    id: String,
) -> bool {
    let Some((target, outcome, superseded, read_through)) =
        load_resumable_session(&id, transcript, &context.sessions_root, session_tx)
    else {
        refuse_resume(session_tx);
        return false;
    };
    let resumed_history = outcome.history.clone();
    let recorded_hash = outcome.defaults_hash;
    let (config, adopted_overlay, layer_notice, refused) =
        match resumed_run_config(context, &outcome) {
            Ok(pieces) => pieces,
            Err(err) => {
                refuse_resume(session_tx);
                post_session_notice(
                    session_tx,
                    format!(
                        "session {id} could not be adopted — its settings no longer resolve \
                     against the current defaults ({err}); the loop kept its conversation"
                    ),
                );
                return false;
            }
        };
    // The target's own redaction policy scrubs its history: the config just
    // resolved names it, and the ended session's setting must not stand in
    // for a target that redacts where that one did not — an older unredacted
    // tool result would otherwise reach a runner whose config says redact.
    let machine = crate::resume::history_for_resume(&outcome, config.security.redact_secrets);
    let (standing_mode, recorded_mode) = resumed_modes(context, &config, &outcome);
    let mut config = config;
    config.runner.permission_mode = standing_mode;
    let mut adopted_overlay = adopted_overlay;
    // The adopted layer stands as `resumed_run_config` adopted it — the
    // mode the file stated rides its own entry, and one the defaults
    // refused stays dropped — unless a launch flag named a mode: the
    // flag is the process's own standing override and writes over the
    // file's entry, the launch's rule. The standing mode runs from the
    // retained config and the verdict update either way.
    adopt_resumed_permission_mode(
        &mut adopted_overlay,
        context.overrides.permission_named.then_some(standing_mode),
    );
    let previous = context.lanes.telemetry.session();
    let restore = SessionRestore::armed(&context.lanes.telemetry, previous);
    quiesce_naming_then_adopt(transcript, &context.lanes.telemetry, outcome.session_id).await;
    let Some(built) = adopt_resumed_runner(
        context,
        &config,
        &machine,
        &id,
        outcome.session_id,
        session_tx,
    )
    .await
    else {
        refuse_resume(session_tx);
        return false;
    };
    restore.commit();
    record_resumed_reads(&built, &outcome).await;
    *runner = built;
    adopt_live_runner(&context.state, runner);
    super::rebuilds::commit_running_config(context, transcript, config);
    let defaults_moved = defaults_moved_notice(recorded_hash, context.defaults_hash);
    context.overlay = adopted_overlay.clone();
    context
        .state
        .overlay_generation
        .fetch_add(1, Ordering::SeqCst);
    *context
        .lanes
        .mode_cell
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = standing_mode;
    // The outgoing session's final totals are what its retired saver files a
    // late completion under: captured before the resumed figures replace them.
    transcript.note_outgoing_totals(snapshot_tokens(&context.state.tokens));
    seed_token_counters(&context.state, Some(target), outcome.tokens);
    let adopted = filtered_machine_history(&Arc::new(machine));
    store_machine_history(&context.state, Some(target), &adopted);
    let set_aside = transcript.retarget(
        target,
        &context.config.api.model,
        outcome.title.clone(),
        recorded_mode,
        AdoptedState {
            overlay: adopted_overlay.clone(),
            history: resumed_history.clone(),
            adopted_at: outcome.saved_at,
            tokens: outcome.tokens,
            standing: context.overrides.permission_named.then_some(standing_mode),
            refused,
            superseded,
            read_through,
        },
    );
    report_set_aside(session_tx, &set_aside);
    if let Some(subject) = outcome.naming_subject.clone() {
        transcript.set_naming_subject_for(target, subject);
    }
    if let Some(model) = context
        .flags
        .get("api.model")
        .and_then(toml::Value::as_str)
        .filter(|model| !model.trim().is_empty())
    {
        transcript.name_model(model);
    }
    context.state.note_adoption(target);
    context
        .lanes
        .telemetry
        .set_session_override(Some(outcome.session_id));
    let (enforced_mode, damage) = enforce_resumed_permissions(transcript, context, standing_mode);
    context.settled_mode = enforced_mode;
    if let Some(text) = join_notices(layer_notice, join_notices(defaults_moved, damage)) {
        post_session_notice(session_tx, text);
    }
    transcript.send_machine(machine_snapshot(
        adopted,
        recorded_compactions(&outcome.messages),
    ));
    let update = resumed_session_update(
        target,
        outcome,
        enforced_mode,
        adopted_overlay,
        resumed_history,
        context.state.overlay_generation.load(Ordering::SeqCst),
    );
    if session_tx.send(update).is_err() {
        tracing::warn!("session resumed but the display is gone");
    }
    true
}

/// Puts the recorder back on the session it held before an adoption unless the adoption commits.
///
/// Armed over a handle and the session as it stood, `None` before any run
/// named one. Dropped uncommitted — the adoption returned without a runner,
/// or the future it ran in was dropped while it worked — it restores that
/// session, `None` included, so the records that follow are stamped as if
/// the adoption never happened; [`Self::commit`] disarms it once the runner
/// stands.
struct SessionRestore {
    /// The recorder, a clone of the host's handle.
    ///
    /// Cloned rather than borrowed, so the guard outlives the borrows the
    /// adoption takes and drops with the future it runs in.
    handle: dch_telemetry::TelemetryHandle,

    /// The session the recorder held when the guard was armed.
    ///
    /// `None` when no run had named one; restored as `None`, never as the
    /// session the adoption named.
    previous: Option<uuid::Uuid>,

    /// Whether the adoption committed.
    ///
    /// Set by `commit`; a committed guard restores nothing when it drops.
    committed: bool,
}

impl SessionRestore {
    /// Arm the restore over `handle`, which holds `previous` now.
    ///
    /// Taken before the adoption is attempted, with the session the
    /// recorder holds at that moment — `None` when no run has named one —
    /// so the guard sees the adoption whole: uncommitted, it drops with the
    /// future it was armed in.
    fn armed(handle: &dch_telemetry::TelemetryHandle, previous: Option<uuid::Uuid>) -> Self {
        Self {
            handle: handle.clone(),
            previous,
            committed: false,
        }
    }

    /// Keep the adoption; the guard restores nothing when it drops.
    ///
    /// Taken by value once the runner stands, so the guard ends there, on
    /// the session the adoption named, and cannot outlive the adoption it
    /// keeps.
    fn commit(mut self) {
        self.committed = true;
    }
}

impl Drop for SessionRestore {
    fn drop(&mut self) {
        if self.committed {
            return;
        }
        match self.previous {
            Some(previous) => self.handle.adopt_session(previous),
            None => self.handle.unadopt_session(),
        }
    }
}

/// End the naming call in flight, then move telemetry to `session`.
///
/// The naming task's last records — a word said as it is dropped — keep
/// the session they were fired under: the reap, which waits for the drop,
/// comes first, so nothing of the session being left is stamped with the
/// one adopted.
async fn quiesce_naming_then_adopt(
    transcript: &TranscriptHandle,
    telemetry: &dch_telemetry::TelemetryHandle,
    session: uuid::Uuid,
) {
    transcript.reap_naming().await;
    telemetry.adopt_session(session);
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_queued_snapshot_adopts_its_layer_recall_and_hash_with_the_conversation() {
        // The stalled-writer case: the queued conversation is the
        // freshest the save lane settled, and its layer, recall, and
        // defaults hash are newer than the file's whenever the writer
        // stalled — the adoption takes them beside the messages, so
        // the next save writes what the session actually ran.
        let mut outcome = crate::resume::ResumeOutcome {
            session_id: uuid::Uuid::new_v4(),
            model: "stale".to_string(),
            messages: Vec::new(),
            machine: None,
            tokens: crate::session::SessionTokens::default(),
            machine_compactions: 0,
            title: Some("the file's title".to_string()),
            naming_subject: None,
            permission_mode: None,
            overlay: dch_config::SessionOverlay::new(),
            history: Vec::new(),
            defaults_hash: Some(1),
            saved_at: chrono::Utc::now(),
        };
        let mut queued_overlay = dch_config::SessionOverlay::new();
        queued_overlay.set("display.theme", toml::Value::String("nord".to_string()));
        let queued = crate::tui::transcript::QueuedForResume {
            saver: Arc::new(crate::session::SessionSaver::with_base_dir(
                uuid::Uuid::new_v4(),
                "fresh".to_string(),
                std::path::PathBuf::from("."),
            )),
            transcript: Some(crate::tui::transcript::QueuedTranscript {
                messages: Vec::new(),
                tokens: crate::session::SessionTokens::default(),
                machine: None,
                saved_at: chrono::Utc::now(),
                retried: false,
            }),
            model: "fresh".to_string(),
            permission_mode: None,
            title: None,
            overlay: queued_overlay,
            saved_at: chrono::Utc::now(),
            history: vec!["the queued prompt".to_string()],
            read_through: 0,
            defaults_hash: Some(2),
        };
        adopt_queued_snapshots(&mut outcome, queued, false);
        assert_eq!(
            outcome
                .overlay
                .get("display.theme")
                .and_then(toml::Value::as_str),
            Some("nord"),
            "the queued layer rides the adoption"
        );
        assert_eq!(
            outcome.history,
            vec!["the queued prompt".to_string()],
            "the queued recall rides the adoption"
        );
        assert_eq!(
            outcome.defaults_hash,
            Some(2),
            "the queued defaults hash rides the adoption"
        );
    }

    fn user(text: &str) -> dch_tui::TuiMessage {
        dch_tui::TuiMessage::User {
            text: text.to_string(),
            timestamp: chrono::Utc::now(),
            steered: false,
            unsent: false,
        }
    }

    #[tokio::test]
    async fn every_transition_names_the_adopted_session() {
        let mut runner = crate::tui::test_support::unreachable_runner().await;
        let kept = Arc::new(std::sync::Mutex::new(Vec::new()));
        let (telemetry, _join) = recorder_over(&kept);
        let (_, state) = TuiObserverState::new().into_observer();
        let mut app = TuiApp::from_observer_state(
            crate::tui::test_support::unreachable_config(),
            state.clone(),
        );
        let launch = LaunchConfig {
            defaults: crate::tui::test_support::unreachable_config(),
            defaults_source: None,
            defaults_dir: std::path::PathBuf::from("."),
            defaults_hash: 0,
            flags: dch_config::SessionOverlay::new(),
            overlay: dch_config::SessionOverlay::new(),
            refused_overlay: Vec::new(),
            dropped_overlay: Vec::new(),
            effective: crate::tui::test_support::unreachable_config(),
            permission_named: false,
            coupling: dch_config::fields::RunnerCoupling::of(&dch_config::DchConfig::default()),
        };
        let (saver, launched, _machine) = launch_identity(
            (&mut app, &state),
            ResumeControl::Fresh {
                session_id: None,
                warn: None,
            },
            (&runner, &telemetry),
            &launch,
            dch_config::PermissionMode::default(),
            "m".to_string(),
            std::path::Path::new("."),
        );
        let adopted = || {
            *state
                .adopted_session
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
        };
        assert_eq!(
            adopted(),
            Some(launched),
            "the launch names the session the saver stands on"
        );

        let dir = tempfile::tempdir().expect("sessions tempdir");
        let (transcript, _worker) = TranscriptWorker::spawn(saver);
        let mut context = DriverContext {
            settled_mode: crate::tui::test_support::unreachable_config()
                .runner
                .permission_mode,
            config: crate::tui::test_support::unreachable_config(),
            defaults: Arc::new(crate::tui::test_support::unreachable_config()),
            defaults_hash: None,
            overlay: dch_config::SessionOverlay::new(),
            flags: Arc::new(dch_config::SessionOverlay::new()),
            workdir: std::path::PathBuf::from("."),
            sessions_root: dir.path().to_path_buf(),
            state: state.clone(),
            shutting_down: crate::tui::test_support::shutdown_flag(false),
            lanes: InteractiveLanes::detached(),
            overrides: RunOverrides {
                permission_named: false,
            },
        };
        let (session_tx, _session_rx) = mpsc::unbounded_channel();
        let rotated = crate::tui::commands::apply_session_command(
            &mut runner,
            &transcript,
            &session_tx,
            dch_tui::SessionCommand::Clear,
            &mut context,
        )
        .await;
        assert!(rotated, "the clear lands");
        let fresh = transcript.current_session_id();
        assert_ne!(
            fresh, launched,
            "the rotation moved off the launched session"
        );
        assert_eq!(
            adopted(),
            Some(fresh),
            "and the rotation names the fresh one"
        );

        let target = uuid::Uuid::new_v4();
        crate::session::SessionSaver::with_base_dir(
            target,
            "test-model".to_string(),
            dir.path().to_path_buf(),
        )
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
        .expect("the resumed session lands");
        let resumed = crate::tui::commands::apply_session_command(
            &mut runner,
            &transcript,
            &session_tx,
            dch_tui::SessionCommand::Resume {
                id: target.to_string(),
            },
            &mut context,
        )
        .await;
        assert!(resumed, "the resume lands");
        assert_eq!(
            adopted(),
            Some(target),
            "and the resume names the adopted session"
        );
        assert_eq!(
            transcript.current_session_id(),
            target,
            "the same one the save target now stands on"
        );
    }

    #[test]
    fn the_machine_floor_follows_the_transcript_the_resume_keeps() {
        let base = tempfile::tempdir().expect("sessions tempdir");
        let id = uuid::Uuid::new_v4();
        let saver = crate::session::SessionSaver::with_base_dir(
            id,
            "the model".to_string(),
            base.path().to_path_buf(),
        );
        let handle = TranscriptHandle::handle_without_writer(Arc::new(
            crate::session::SessionSaver::with_base_dir(
                id,
                "the model".to_string(),
                base.path().to_path_buf(),
            ),
        ));
        let now = chrono::Utc::now();
        let t1 = user("T1's turn");
        handle.send(vec![t1.clone()], crate::session::SessionTokens::default());
        saver
            .save_machine(
                &[loopctl::message::Message::user("M1's history")],
                now + chrono::Duration::minutes(30),
                0,
                crate::session::MachinePairing::Display,
            )
            .expect("the machine snapshot lands between the two");
        saver
            .save_at(
                &[t1, user("T2's completed turn")],
                crate::session::SessionTokens::default(),
                now + chrono::Duration::hours(1),
            )
            .expect("the disk record carries the queued turn and more: the newer record");

        let (tx, _rx) = mpsc::unbounded_channel();
        let (_, outcome, _, _) =
            load_resumable_session(&id.to_string(), &handle, base.path(), &tx).expect("it loads");
        assert!(
            outcome
                .messages
                .iter()
                .any(|message| matches!(message, dch_tui::TuiMessage::User { text, .. } if text == "T2's completed turn")),
            "the disk transcript is the one the resume keeps"
        );
        assert!(
            outcome.machine.is_none(),
            "so M1, fresh against the set-aside T1, is stale against the transcript the resume keeps"
        );

        let queued_base = tempfile::tempdir().expect("sessions tempdir");
        let queued_id = uuid::Uuid::new_v4();
        let queued_saver = crate::session::SessionSaver::with_base_dir(
            queued_id,
            "the model".to_string(),
            queued_base.path().to_path_buf(),
        );
        let queued_handle = TranscriptHandle::handle_without_writer(Arc::new(
            crate::session::SessionSaver::with_base_dir(
                queued_id,
                "the model".to_string(),
                queued_base.path().to_path_buf(),
            ),
        ));
        queued_saver
            .save_at(
                &[user("the older disk turn")],
                crate::session::SessionTokens::default(),
                now - chrono::Duration::hours(1),
            )
            .expect("the disk record is the older");
        queued_handle.send(
            vec![user("T1's newer turn")],
            crate::session::SessionTokens::default(),
        );
        queued_saver
            .save_machine(
                &[loopctl::message::Message::user("M1's history")],
                now + chrono::Duration::seconds(1),
                0,
                crate::session::MachinePairing::Display,
            )
            .expect("the machine snapshot lands after the queued publish");
        let (tx, _rx) = mpsc::unbounded_channel();
        let (_, outcome, _, _) = load_resumable_session(
            &queued_id.to_string(),
            &queued_handle,
            queued_base.path(),
            &tx,
        )
        .expect("it loads");
        assert!(
            outcome
                .messages
                .iter()
                .any(|message| matches!(message, dch_tui::TuiMessage::User { text, .. } if text == "T1's newer turn")),
            "the queued transcript is the one the resume keeps"
        );
        assert!(
            outcome.machine.is_some_and(|machine| !machine.is_empty()),
            "and M1, fresh against it, is adopted with it"
        );

        // The floor is the adopted transcript's publish moment, never the
        // disk record's: a disk machine snapshot stamped after the disk
        // record but before the queued publish predates the transcript the
        // resume keeps, and reads as absent.
        let stale_base = tempfile::tempdir().expect("sessions tempdir");
        let stale_id = uuid::Uuid::new_v4();
        let stale_saver = crate::session::SessionSaver::with_base_dir(
            stale_id,
            "the model".to_string(),
            stale_base.path().to_path_buf(),
        );
        stale_saver
            .save_at(
                &[user("the older disk turn")],
                crate::session::SessionTokens::default(),
                now - chrono::Duration::hours(1),
            )
            .expect("the disk record is the older");
        stale_saver
            .save_machine(
                &[loopctl::message::Message::user("M1's history")],
                now - chrono::Duration::minutes(30),
                0,
                crate::session::MachinePairing::Display,
            )
            .expect("the machine snapshot lands after the disk record, before the publish");
        let stale_handle = TranscriptHandle::handle_without_writer(Arc::new(
            crate::session::SessionSaver::with_base_dir(
                stale_id,
                "the model".to_string(),
                stale_base.path().to_path_buf(),
            ),
        ));
        stale_handle.send(
            vec![user("T1's newer turn")],
            crate::session::SessionTokens::default(),
        );
        let (tx, _rx) = mpsc::unbounded_channel();
        let (_, outcome, _, _) =
            load_resumable_session(&stale_id.to_string(), &stale_handle, stale_base.path(), &tx)
                .expect("it loads");
        assert!(
            outcome.machine.is_none(),
            "M1, fresh against the disk record, is stale against the queued transcript the resume keeps"
        );
    }

    #[test]
    fn a_live_resume_adopts_a_commit_the_writer_has_not_landed() {
        // The session's file stands under the old model and layer. The
        // session then accepted a new overlay and model after its transcript
        // had drained, so the commit queued a metadata save alone. A resume
        // read that needed a published transcript would load the file's
        // envelope and reinstall the old theme and model. The save reaches
        // the resume on its own: the file's content under the committed
        // envelope, whatever the writer's timing.
        let dir = tempfile::tempdir().expect("sessions tempdir");
        let id = uuid::Uuid::new_v4();
        let saver = Arc::new(crate::session::SessionSaver::with_base_dir(
            id,
            "the file's model".to_string(),
            dir.path().to_path_buf(),
        ));
        let (handle, worker) = TranscriptWorker::spawn(Arc::clone(&saver));
        handle.send(
            vec![dch_tui::TuiMessage::User {
                text: "the saved turn".to_string(),
                timestamp: chrono::Utc::now(),
                steered: false,
                unsent: false,
            }],
            crate::session::SessionTokens::default(),
        );
        worker.join();
        let handle = TranscriptHandle::handle_without_writer(saver);
        let mut committed = dch_config::SessionOverlay::new();
        committed.set("display.theme", toml::Value::String("nord".to_string()));
        handle.set_overlay(committed);
        handle.relabel_model("the committed model");
        assert!(
            handle.persist_metadata(),
            "the fixture: the commit's save waits"
        );

        let (tx, _rx) = mpsc::unbounded_channel();
        let (_, outcome, _, _) = load_resumable_session(&id.to_string(), &handle, dir.path(), &tx)
            .expect("the file loads");
        assert_eq!(
            outcome.model, "the committed model",
            "the resume adopts the committed model, not the file's older one"
        );
        assert_eq!(
            outcome
                .overlay
                .get("display.theme")
                .and_then(toml::Value::as_str),
            Some("nord"),
            "and the committed layer — no old theme rides back"
        );
        assert!(
            outcome
                .messages
                .iter()
                .any(|message| matches!(message, dch_tui::TuiMessage::User { text, .. } if text == "the saved turn")),
            "the file's content stands under it: no transcript waits, so nothing replaces it"
        );
    }

    #[test]
    fn a_resume_applies_the_queued_envelope_over_a_disk_record_whose_recall_grew() {
        // The session holds recall [earlier]; another writer lands a record
        // with [earlier, finished]; the session then accepts a theme and
        // queues its envelope. A longer disk recall says nothing about
        // whether the file carries that theme — it does not — so the
        // adoption applies the queued settings over the disk record as
        // their own write would, and keeps the disk's recall and rows.
        let dir = tempfile::tempdir().expect("sessions tempdir");
        let id = uuid::Uuid::new_v4();
        let first = chrono::Utc::now();
        let saver = crate::session::SessionSaver::with_base_dir(
            id,
            "the model".to_string(),
            dir.path().to_path_buf(),
        )
        .with_history(vec!["the earlier prompt".to_string()]);
        saver
            .save_at(
                &[dch_tui::TuiMessage::User {
                    text: "the earlier prompt".to_string(),
                    timestamp: first,
                    steered: false,
                    unsent: false,
                }],
                crate::session::SessionTokens::default(),
                first,
            )
            .expect("the session's file stands");
        let handle = TranscriptHandle::handle_without_writer(Arc::new(
            crate::session::SessionSaver::with_base_dir(
                id,
                "the model".to_string(),
                dir.path().to_path_buf(),
            )
            .with_history(vec!["the earlier prompt".to_string()]),
        ));
        let mut committed = dch_config::SessionOverlay::new();
        committed.set("display.theme", toml::Value::String("nord".to_string()));
        handle.set_overlay(committed.clone());
        assert!(
            handle.persist_metadata(),
            "the fixture: the commit's save waits behind a stalled writer"
        );
        let newer = crate::session::SessionSaver::with_base_dir(
            id,
            "the model".to_string(),
            dir.path().to_path_buf(),
        )
        .with_history(vec![
            "the earlier prompt".to_string(),
            "the finished turn".to_string(),
        ]);
        newer
            .save_at(
                &[
                    dch_tui::TuiMessage::User {
                        text: "the earlier prompt".to_string(),
                        timestamp: first,
                        steered: false,
                        unsent: false,
                    },
                    dch_tui::TuiMessage::User {
                        text: "the finished turn".to_string(),
                        timestamp: first,
                        steered: false,
                        unsent: false,
                    },
                ],
                crate::session::SessionTokens::default(),
                first + chrono::Duration::seconds(1),
            )
            .expect("the writer lands the newer record");

        let (tx, _rx) = mpsc::unbounded_channel();
        let (_, outcome, _, _) = load_resumable_session(&id.to_string(), &handle, dir.path(), &tx)
            .expect("the file loads");
        assert_eq!(
            outcome.history,
            vec![
                "the earlier prompt".to_string(),
                "the finished turn".to_string()
            ],
            "the disk recall stands: the queued saver's, reconciled over the file"
        );
        assert_eq!(
            outcome.overlay.get("display.theme"),
            Some(&toml::Value::String("nord".to_string())),
            "and the queued envelope rides over the record, though its recall had outgrown the \
             saver's own"
        );
        assert_ne!(
            outcome.saved_at,
            first + chrono::Duration::seconds(1),
            "under the envelope's queue moment, not the disk record's stamp: the stamp the \
             adoption hands the retarget"
        );
        assert!(
            outcome
                .messages
                .iter()
                .any(|message| matches!(message, dch_tui::TuiMessage::User { text, .. } if text == "the finished turn")),
            "with the finished prompt's row beside its recall"
        );
    }

    #[test]
    fn a_kept_queued_transcript_judges_the_disk_machine_against_the_later_stamp() {
        // The disk record A is stamped after a backward clock correction;
        // its paired machine snapshot carries a stamp between that record
        // and the queued publish of A+B, which carries no snapshot of its
        // own. The rows A+B are kept, and the floor is the later of the two
        // stamps — the disk record's — so A's snapshot predates the record
        // the kept rows grew from and reads as absent: the resume derives
        // A+B rather than continuing A's history under B's rows.
        let base = tempfile::tempdir().expect("sessions tempdir");
        let id = uuid::Uuid::new_v4();
        let saver = crate::session::SessionSaver::with_base_dir(
            id,
            "the model".to_string(),
            base.path().to_path_buf(),
        );
        let ahead = chrono::Utc::now() + chrono::Duration::hours(1);
        let a = user("turn A");
        let b = user("turn B");
        let first = saver
            .save_at_typed(
                std::slice::from_ref(&a),
                crate::session::SessionTokens::default(),
                ahead,
                false,
            )
            .expect("turn A stands, stamped ahead of the correction");
        saver
            .save_machine(
                &[loopctl::message::Message::user("A's history")],
                chrono::Utc::now() + chrono::Duration::minutes(30),
                0,
                crate::session::MachinePairing::Under(first),
            )
            .expect("A's snapshot lands under A's publication, stamped between the two");
        let handle = TranscriptHandle::handle_without_writer(Arc::new(
            crate::session::SessionSaver::with_base_dir(
                id,
                "the model".to_string(),
                base.path().to_path_buf(),
            )
            .with_history(vec!["turn A".to_string(), "turn B".to_string()]),
        ));
        handle.send(vec![a, b], crate::session::SessionTokens::default());

        let (tx, _rx) = mpsc::unbounded_channel();
        let (_, outcome, superseded, _) =
            load_resumable_session(&id.to_string(), &handle, base.path(), &tx)
                .expect("the file loads");
        assert!(!superseded, "the queued rows extend the disk's");
        assert!(
            outcome
                .messages
                .iter()
                .any(|message| matches!(message, dch_tui::TuiMessage::User { text, .. } if text == "turn B")),
            "the queued rows are kept"
        );
        assert!(
            outcome.machine.is_none(),
            "and A's snapshot, older than the disk record the kept rows grew from, is not the \
             history the resume continues"
        );
    }

    #[test]
    fn a_resume_that_keeps_the_disk_record_retires_the_queued_transcript_at_the_retarget() {
        // T1 waits on a stalled writer, carrying a theme commit restamped
        // onto it; after a backward clock correction another writer lands
        // T1's rows and a turn beyond them, stamped earlier. The resume
        // reads the queue, keeps the disk record and applies the theme; a
        // reply completes meanwhile and publishes. The retarget then
        // retires both — their pending marks carried into the adopted saver,
        // a metadata save queued to land them — so a later drain has no
        // transcript to replace the kept record with, and the late reply is
        // reported rather than dropped in silence.
        let base = tempfile::tempdir().expect("sessions tempdir");
        let id = uuid::Uuid::new_v4();
        let a = user("turn A");
        let b = user("turn B");
        let handle = TranscriptHandle::handle_without_writer(Arc::new(
            crate::session::SessionSaver::with_base_dir(
                id,
                "the model".to_string(),
                base.path().to_path_buf(),
            )
            .with_history(vec!["turn A".to_string(), "turn B".to_string()]),
        ));
        handle.send(
            vec![a.clone(), b.clone()],
            crate::session::SessionTokens::default(),
        );
        let mut nord = dch_config::SessionOverlay::new();
        nord.set("display.theme", toml::Value::String("nord".to_string()));
        handle.set_overlay(nord.clone());
        assert!(
            handle.persist_metadata(),
            "the theme commit restamps the waiting transcript in place"
        );
        let other = crate::session::SessionSaver::with_base_dir(
            id,
            "the model".to_string(),
            base.path().to_path_buf(),
        )
        .with_history(vec![
            "turn A".to_string(),
            "turn B".to_string(),
            "turn C".to_string(),
        ]);
        other
            .save_at(
                &[a.clone(), b.clone(), user("turn C")],
                crate::session::SessionTokens::default(),
                chrono::Utc::now() - chrono::Duration::minutes(10),
            )
            .expect("the other writer's record lands, stamped before the waiting publish");

        let (tx, _rx) = mpsc::unbounded_channel();
        let (_, outcome, superseded, read_through) =
            load_resumable_session(&id.to_string(), &handle, base.path(), &tx)
                .expect("the file loads");
        assert!(
            superseded,
            "the disk record carries the queued rows and more"
        );
        handle.send(
            vec![a, b, user("turn C's reply")],
            crate::session::SessionTokens::default(),
        );
        assert!(
            outcome
                .messages
                .iter()
                .any(|message| matches!(message, dch_tui::TuiMessage::User { text, .. } if text == "turn C")),
            "the disk record is the one kept"
        );
        assert_eq!(
            outcome.overlay.get("display.theme"),
            Some(&toml::Value::String("nord".to_string())),
            "with the queued envelope applied over it"
        );
        let set_aside = handle.retarget(
            id,
            "the model",
            outcome.title.clone(),
            None,
            crate::tui::transcript::AdoptedState {
                overlay: outcome.overlay.clone(),
                history: outcome.history.clone(),
                adopted_at: outcome.saved_at,
                tokens: outcome.tokens,
                standing: None,
                refused: Vec::new(),
                superseded,
                read_through,
            },
        );
        assert_eq!(
            set_aside,
            vec![crate::tui::transcript::LatePublish {
                prompt: Some("turn C's reply".to_string()),
                rows: 3,
            }],
            "the reply that published after the read is set aside with T1 and reported by its \
             prompt; T1 itself, read before the resume, is not"
        );
        let waiting = handle
            .latest_queued_for(id)
            .expect("a metadata save waits to land the carried marks");
        assert!(
            waiting.transcript.is_none(),
            "and no transcript: a later drain has nothing to replace the kept record with"
        );
        assert_eq!(
            waiting.overlay.get("display.theme"),
            Some(&toml::Value::String("nord".to_string())),
            "the save carries the theme the retired entries' savers held"
        );
        assert_eq!(
            handle
                .saver
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .settings_over_the_file()
                .into_parts()
                .3
                .get("display.theme"),
            Some(&toml::Value::String("nord".to_string())),
            "and the adopted saver carries the theme, from the envelope and the retired entry's \
             marks alike"
        );
    }

    #[test]
    fn a_resume_reconciles_the_queued_settings_over_the_envelope_it_decided_from() {
        // The queue is read while the file holds A under no mode override,
        // and the session's theme edit waits in it. Another writer then
        // lands A+B under a stricter mode before the resume loads. The rows
        // come from that second read, and so do the settings: the queued
        // edit is reconciled over the loaded envelope, so the stricter mode
        // stands under the theme rather than the first read's looser one.
        let dir = tempfile::tempdir().expect("sessions tempdir");
        let id = uuid::Uuid::new_v4();
        let a = user("turn A");
        let b = user("turn B");
        let saver = crate::session::SessionSaver::with_base_dir(
            id,
            "the model".to_string(),
            dir.path().to_path_buf(),
        );
        saver
            .save_at_typed(
                std::slice::from_ref(&a),
                crate::session::SessionTokens::default(),
                chrono::Utc::now(),
                false,
            )
            .expect("turn A stands under no mode override");
        let handle = TranscriptHandle::handle_without_writer(Arc::new(
            crate::session::SessionSaver::with_base_dir(
                id,
                "the model".to_string(),
                dir.path().to_path_buf(),
            ),
        ));
        let mut nord = dch_config::SessionOverlay::new();
        nord.set("display.theme", toml::Value::String("nord".to_string()));
        handle.set_overlay(nord.clone());
        assert!(
            handle.persist_metadata(),
            "the theme edit waits in the queue"
        );
        let read = handle
            .latest_queued_for(id)
            .expect("the queue holds the edit");
        assert_eq!(
            read.permission_mode, None,
            "the fixture: the queue was read while the file held no mode override"
        );
        crate::session::SessionSaver::with_base_dir(
            id,
            "the model".to_string(),
            dir.path().to_path_buf(),
        )
        .with_permission_mode(Some(dch_config::PermissionMode::ReadOnly))
        .save_at_typed(
            &[a, b],
            crate::session::SessionTokens::default(),
            chrono::Utc::now(),
            false,
        )
        .expect("the other writer lands A+B under the stricter mode");

        let (tx, _rx) = mpsc::unbounded_channel();
        let read_through = read.read_through;
        let (_, outcome, _, _) = load_read_session(id, Some(read), read_through, dir.path(), &tx)
            .expect("the file loads");
        assert!(
            outcome
                .messages
                .iter()
                .any(|message| matches!(message, dch_tui::TuiMessage::User { text, .. } if text == "turn B")),
            "the rows are the loaded record's"
        );
        assert_eq!(
            outcome.permission_mode,
            Some(dch_config::PermissionMode::ReadOnly),
            "and so is the mode: the first read's reconciliation is not written over the loaded \
             envelope"
        );
        assert_eq!(
            outcome.overlay.get("display.theme"),
            Some(&toml::Value::String("nord".to_string())),
            "with the queued edit reconciled over it"
        );
    }

    /// Poll until `holds` does, within five seconds, or panic naming `what`.
    fn wait_until(what: &str, mut holds: impl FnMut() -> bool) {
        let started = std::time::Instant::now();
        while !holds() {
            assert!(
                started.elapsed() < std::time::Duration::from_secs(5),
                "{what} did not land within the bound"
            );
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_resume_keeps_a_completed_queued_turn_the_clock_dates_before_the_disk_record() {
        use std::os::unix::fs::PermissionsExt as _;
        // Turn A is on disk, stamped while the clock ran ahead; the clock is
        // corrected back, turn B completes, and its display save fails against
        // a read-only store, owed with A's row before it. By stamps the disk
        // reads as the newer record and the resume drops B; by rows the owed
        // transcript extends the disk's, and the resume adopts the turn.
        let base = tempfile::tempdir().expect("sessions tempdir");
        let id = uuid::Uuid::new_v4();
        let saver = Arc::new(
            crate::session::SessionSaver::with_base_dir(
                id,
                "the model".to_string(),
                base.path().to_path_buf(),
            )
            .with_history(vec!["turn A".to_string(), "turn B".to_string()]),
        );
        let ahead = chrono::Utc::now() + chrono::Duration::hours(1);
        let a = user("turn A");
        let b = user("turn B");
        saver
            .save_at(
                std::slice::from_ref(&a),
                crate::session::SessionTokens::default(),
                ahead,
            )
            .expect("turn A stands, stamped ahead of the correction");
        let (handle, worker) = TranscriptWorker::spawn(Arc::clone(&saver));
        let dir = base.path().join(id.to_string());
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o555))
            .expect("the session directory goes read-only");
        handle.send(vec![a, b], crate::session::SessionTokens::default());
        wait_until("the publish is owed", || {
            handle.latest_queued_for(id).is_some_and(|queued| {
                queued
                    .transcript
                    .is_some_and(|transcript| transcript.retried)
            })
        });
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755))
            .expect("the session directory is writable again");

        let (tx, _rx) = mpsc::unbounded_channel();
        let (_, outcome, _, _) = load_resumable_session(&id.to_string(), &handle, base.path(), &tx)
            .expect("the file loads");
        worker.join();
        assert!(
            outcome.messages.iter().any(|message| matches!(message,
                dch_tui::TuiMessage::User { text, .. } if text == "turn B")),
            "the completed turn's rows are adopted over the disk record the clock dated later"
        );
        assert_eq!(
            outcome.history,
            vec!["turn A".to_string(), "turn B".to_string()],
            "with the owed transcript's recall"
        );
        assert!(
            outcome.saved_at < ahead,
            "under the queued transcript's stamp: the one the machine floor followed"
        );
    }

    #[test]
    fn a_resume_keeps_the_disk_record_that_carries_the_queued_rows_and_more() {
        // Turn B's publish waits on a stalled writer when another writer
        // lands a record carrying A's and B's rows and a turn beyond them.
        // The disk is the newer record by content, whatever the stamps say:
        // the resume keeps it, and the waiting transcript neither replaces
        // the newer rows nor dates the machine floor.
        let base = tempfile::tempdir().expect("sessions tempdir");
        let id = uuid::Uuid::new_v4();
        let saver = crate::session::SessionSaver::with_base_dir(
            id,
            "the model".to_string(),
            base.path().to_path_buf(),
        );
        let a = user("turn A");
        let b = user("turn B");
        let handle = TranscriptHandle::handle_without_writer(Arc::new(
            crate::session::SessionSaver::with_base_dir(
                id,
                "the model".to_string(),
                base.path().to_path_buf(),
            )
            .with_history(vec!["turn A".to_string(), "turn B".to_string()]),
        ));
        handle.send(
            vec![a.clone(), b.clone()],
            crate::session::SessionTokens::default(),
        );
        let landed = chrono::Utc::now() + chrono::Duration::hours(1);
        saver
            .save_at(
                &[a, b, user("turn C")],
                crate::session::SessionTokens::default(),
                landed,
            )
            .expect("the other writer's record lands, stamped after the waiting publish");

        let (tx, _rx) = mpsc::unbounded_channel();
        let (_, outcome, _, _) = load_resumable_session(&id.to_string(), &handle, base.path(), &tx)
            .expect("the file loads");
        assert!(
            outcome.messages.iter().any(|message| matches!(message,
                dch_tui::TuiMessage::User { text, .. } if text == "turn C")),
            "the disk transcript, which carries the queued rows and more, is the one kept"
        );
        assert_eq!(
            outcome.saved_at, landed,
            "and it dates the machine floor, not the waiting transcript"
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_resume_keeps_the_disk_record_over_an_owed_transcript_of_another_lineage() {
        use std::os::unix::fs::PermissionsExt as _;
        // Turn B's publish is owed behind a read-only store when another
        // writer lands a record of another lineage — rows that neither extend
        // B's nor are extended by them. The owed transcript's own write would
        // give way to that file, so the resume keeps the disk record too; a
        // first publish waiting instead would land over it, and be adopted.
        let base = tempfile::tempdir().expect("sessions tempdir");
        let id = uuid::Uuid::new_v4();
        let saver = Arc::new(
            crate::session::SessionSaver::with_base_dir(
                id,
                "the model".to_string(),
                base.path().to_path_buf(),
            )
            .with_history(vec!["turn A".to_string(), "turn B".to_string()]),
        );
        let a = user("turn A");
        let b = user("turn B");
        saver
            .save_at(
                std::slice::from_ref(&a),
                crate::session::SessionTokens::default(),
                chrono::Utc::now(),
            )
            .expect("turn A stands");
        let (handle, worker) = TranscriptWorker::spawn(Arc::clone(&saver));
        let dir = base.path().join(id.to_string());
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o555))
            .expect("the session directory goes read-only");
        handle.send(vec![a, b], crate::session::SessionTokens::default());
        wait_until("the publish is owed", || {
            handle.latest_queued_for(id).is_some_and(|queued| {
                queued
                    .transcript
                    .is_some_and(|transcript| transcript.retried)
            })
        });
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755))
            .expect("the session directory is writable again");
        let other = crate::session::SessionSaver::with_base_dir(
            id,
            "the model".to_string(),
            base.path().to_path_buf(),
        );
        other
            .save_at(
                &[user("another lineage's turn")],
                crate::session::SessionTokens::default(),
                chrono::Utc::now(),
            )
            .expect("the other lineage's record lands");

        let (tx, _rx) = mpsc::unbounded_channel();
        let (_, outcome, _, _) = load_resumable_session(&id.to_string(), &handle, base.path(), &tx)
            .expect("the file loads");
        worker.join();
        assert!(
            outcome.messages.iter().all(|message| matches!(message,
                dch_tui::TuiMessage::User { text, .. } if text == "another lineage's turn")),
            "the disk record stands: the owed transcript's own write would give way to it: {:?}",
            outcome.messages
        );
    }

    #[tokio::test]
    async fn a_launch_saver_marks_the_run_s_workdir_over_the_file_s() {
        // A session saved under `/repo/a` is launched from `/repo/b` with
        // every entry of its layer adopted. The launch saver marks the run's
        // working directory after the settle, where an earlier mark would
        // have been cleared, so the first publish moves the file's working
        // directory to the one the runner uses.
        let runner = crate::tui::test_support::unreachable_runner().await;
        let (_, state) = TuiObserverState::new().into_observer();
        let mut app = TuiApp::from_observer_state(
            crate::tui::test_support::unreachable_config(),
            state.clone(),
        );
        let home = tempfile::tempdir().expect("a home");
        let home_env = loopctl::testing::EnvGuard::acquire(&["HOME"]);
        home_env.set("HOME", home.path().to_str().expect("a utf-8 home"));
        let sessions = home.path().join(".dch").join("sessions");
        let session_id = uuid::Uuid::new_v4();
        let overlay = dch_config::SessionOverlay::new();
        crate::session::SessionSaver::with_base_dir(session_id, "m".to_string(), sessions.clone())
            .with_workdir(std::path::Path::new("/repo/a"))
            .with_overlay(overlay.clone())
            .settled()
            .save_at(
                &[dch_tui::TuiMessage::User {
                    text: "the saved turn".to_string(),
                    timestamp: chrono::Utc::now(),
                    steered: false,
                    unsent: false,
                }],
                crate::session::SessionTokens::default(),
                chrono::Utc::now(),
            )
            .expect("the resumed file stands under the old directory");
        let outcome = crate::resume::ResumeOutcome {
            session_id,
            model: "m".to_string(),
            messages: Vec::new(),
            machine: None,
            tokens: crate::session::SessionTokens::default(),
            machine_compactions: 0,
            title: None,
            naming_subject: None,
            permission_mode: None,
            overlay,
            history: Vec::new(),
            defaults_hash: Some(7),
            saved_at: chrono::Utc::now(),
        };
        let launch = LaunchConfig {
            defaults: crate::tui::test_support::unreachable_config(),
            defaults_source: None,
            defaults_dir: std::path::PathBuf::from("."),
            defaults_hash: 7,
            flags: dch_config::SessionOverlay::new(),
            overlay: dch_config::SessionOverlay::new(),
            refused_overlay: Vec::new(),
            dropped_overlay: Vec::new(),
            effective: crate::tui::test_support::unreachable_config(),
            permission_named: false,
            coupling: dch_config::fields::RunnerCoupling::of(&dch_config::DchConfig::default()),
        };
        let kept = Arc::new(std::sync::Mutex::new(Vec::new()));
        let (telemetry, _join) = recorder_over(&kept);
        let (saver, _, _) = launch_identity(
            (&mut app, &state),
            ResumeControl::Resumed(Box::new(outcome)),
            (&runner, &telemetry),
            &launch,
            dch_config::PermissionMode::Interactive,
            "m".to_string(),
            std::path::Path::new("/repo/b"),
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
            .expect("the launch's first publish lands");
        let written: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(sessions.join(session_id.to_string()).join("session.json"))
                .expect("the file reads"),
        )
        .expect("the file parses");
        assert_eq!(
            written["workdir"],
            serde_json::json!("/repo/b"),
            "the run's working directory over the file's: marked after the settling"
        );
        let _report = telemetry.shutdown(std::time::Duration::from_secs(5));
        drop(home_env);
    }

    #[tokio::test]
    async fn a_launch_coupling_comes_from_below_the_session_overlay() {
        // The defaults put the read limit at 40 000 and the cap at 70 000,
        // and the resumed session's layer overrides the read limit to
        // 65 000 — so the effective configuration carries 65 000. The saver's
        // pair is the layer below the overlay: the user unsets the override
        // and sets a cap of 50 000, valid over the configuration's own 40 000,
        // and the launch's first publish writes it — where a pair read from
        // the effective configuration would hold the unset 65 000 as the
        // fallback and refuse the cap.
        let runner = crate::tui::test_support::unreachable_runner().await;
        let (_, state) = TuiObserverState::new().into_observer();
        let mut app = TuiApp::from_observer_state(
            crate::tui::test_support::unreachable_config(),
            state.clone(),
        );
        let home = tempfile::tempdir().expect("a home");
        let home_env = loopctl::testing::EnvGuard::acquire(&["HOME"]);
        home_env.set("HOME", home.path().to_str().expect("a utf-8 home"));
        let sessions = home.path().join(".dch").join("sessions");
        let session_id = uuid::Uuid::new_v4();
        let mut defaults = dch_config::DchConfig::default();
        defaults.runner.read_max_bytes = 40_000;
        defaults.runner.max_tool_output_chars = 70_000;
        let mut stored = dch_config::SessionOverlay::new();
        stored.set("runner.read_max_bytes", toml::Value::Integer(65_000));
        let flags = dch_config::SessionOverlay::new();
        let effective = dch_config::resolve(&defaults, &stored, &flags).expect("it resolves");
        assert_eq!(
            effective.runner.read_max_bytes, 65_000,
            "the fixture: the effective configuration carries the override"
        );
        let outcome = crate::resume::ResumeOutcome {
            session_id,
            model: "m".to_string(),
            messages: Vec::new(),
            machine: None,
            tokens: crate::session::SessionTokens::default(),
            machine_compactions: 0,
            title: None,
            naming_subject: None,
            permission_mode: None,
            overlay: stored,
            history: Vec::new(),
            defaults_hash: Some(7),
            saved_at: chrono::Utc::now(),
        };
        let launch = LaunchConfig {
            defaults,
            defaults_source: None,
            defaults_dir: std::path::PathBuf::from("."),
            defaults_hash: 7,
            flags,
            overlay: dch_config::SessionOverlay::new(),
            refused_overlay: Vec::new(),
            dropped_overlay: Vec::new(),
            effective,
            coupling: dch_config::fields::RunnerCoupling::below_overlay(
                &dch_config::DchConfig::default(),
                &dch_config::SessionOverlay::new(),
            ),
            permission_named: false,
        };
        let launch = LaunchConfig {
            coupling: dch_config::fields::RunnerCoupling::below_overlay(
                &launch.defaults,
                &launch.flags,
            ),
            ..launch
        };
        let kept = Arc::new(std::sync::Mutex::new(Vec::new()));
        let (telemetry, _join) = recorder_over(&kept);
        let (saver, _, _) = launch_identity(
            (&mut app, &state),
            ResumeControl::Resumed(Box::new(outcome)),
            (&runner, &telemetry),
            &launch,
            dch_config::PermissionMode::Interactive,
            "m".to_string(),
            std::path::Path::new("."),
        );
        let mut after_unset = dch_config::SessionOverlay::new();
        after_unset.set("runner.max_tool_output_chars", toml::Value::Integer(50_000));
        let saver = saver
            .with_identity(session_id, "m".to_string())
            .with_overlay(after_unset);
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
            .expect("the launch's first publish lands");
        let written: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(sessions.join(session_id.to_string()).join("session.json"))
                .expect("the file reads"),
        )
        .expect("the file parses");
        assert_eq!(
            written["config"]["runner"]["max_tool_output_chars"],
            serde_json::json!(50_000),
            "the cap lands over the configuration's own read limit: the override unset is not the fallback"
        );
        assert!(
            written["config"]["runner"]["read_max_bytes"].is_null(),
            "and the unset override stays unset"
        );
        let _report = telemetry.shutdown(std::time::Duration::from_secs(5));
        drop(home_env);
    }

    #[tokio::test]
    async fn a_launch_model_flag_is_marked_into_the_layer_over_the_saved_name() {
        // A session whose layer names `m-first` is launched with `--model
        // m-cli`: the flag names the run's model and the envelope says so,
        // and the launch saver marks the layer's `api.model` entry to the
        // flag's name after the settle, so the first publish writes it and
        // the next resume resolves the model the envelope names; the
        // document's theme stands as it was.
        let runner = crate::tui::test_support::unreachable_runner().await;
        let (_, state) = TuiObserverState::new().into_observer();
        let mut app = TuiApp::from_observer_state(
            crate::tui::test_support::unreachable_config(),
            state.clone(),
        );
        let home = tempfile::tempdir().expect("a home");
        let home_env = loopctl::testing::EnvGuard::acquire(&["HOME"]);
        home_env.set("HOME", home.path().to_str().expect("a utf-8 home"));
        let sessions = home.path().join(".dch").join("sessions");
        let session_id = uuid::Uuid::new_v4();
        let mut stored = dch_config::SessionOverlay::new();
        stored.set("display.theme", toml::Value::String("dark".to_string()));
        stored.set("api.model", toml::Value::String("m-first".to_string()));
        crate::session::SessionSaver::with_base_dir(
            session_id,
            "m-first".to_string(),
            sessions.clone(),
        )
        .with_overlay(stored.clone())
        .settled()
        .save_at(
            &[dch_tui::TuiMessage::User {
                text: "the saved turn".to_string(),
                timestamp: chrono::Utc::now(),
                steered: false,
                unsent: false,
            }],
            crate::session::SessionTokens::default(),
            chrono::Utc::now(),
        )
        .expect("the resumed file stands as saved");
        let outcome = crate::resume::ResumeOutcome {
            session_id,
            model: "m-first".to_string(),
            messages: Vec::new(),
            machine: None,
            tokens: crate::session::SessionTokens::default(),
            machine_compactions: 0,
            title: None,
            naming_subject: None,
            permission_mode: None,
            overlay: stored.clone(),
            history: Vec::new(),
            defaults_hash: Some(7),
            saved_at: chrono::Utc::now(),
        };
        let mut flags = dch_config::SessionOverlay::new();
        flags.set("api.model", toml::Value::String("m-cli".to_string()));
        let launch = LaunchConfig {
            defaults: crate::tui::test_support::unreachable_config(),
            defaults_source: None,
            defaults_dir: std::path::PathBuf::from("."),
            defaults_hash: 7,
            flags,
            overlay: stored,
            refused_overlay: Vec::new(),
            dropped_overlay: Vec::new(),
            effective: crate::tui::test_support::unreachable_config(),
            permission_named: false,
            coupling: dch_config::fields::RunnerCoupling::of(&dch_config::DchConfig::default()),
        };
        let kept = Arc::new(std::sync::Mutex::new(Vec::new()));
        let (telemetry, _join) = recorder_over(&kept);
        let (saver, _, _) = launch_identity(
            (&mut app, &state),
            ResumeControl::Resumed(Box::new(outcome)),
            (&runner, &telemetry),
            &launch,
            dch_config::PermissionMode::Interactive,
            "m-cli".to_string(),
            std::path::Path::new("."),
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
            .expect("the launch's first publish lands");
        let held = crate::session::load_with_meta_in(session_id, &sessions).expect("the file");
        assert_eq!(held.model, "m-cli", "the envelope names the flag's model");
        assert_eq!(
            held.overlay.get("api.model"),
            Some(&toml::Value::String("m-cli".to_string())),
            "and the layer's entry follows it: the next resume resolves what the envelope names"
        );
        assert_eq!(
            held.overlay.get("display.theme"),
            Some(&toml::Value::String("dark".to_string())),
            "and the document's theme stands as it was"
        );
        let _report = telemetry.shutdown(std::time::Duration::from_secs(5));
        drop(home_env);
    }

    #[tokio::test]
    async fn a_launch_flag_mode_is_marked_over_the_settled_adoption_and_nothing_else() {
        // A session saved under `auto` is launched with `--permission-mode
        // read-only`: the flag is the process's standing override, marked
        // over the settle as the launch's own change — the mode and the
        // overlay entry it resolves to, nothing else — so the first publish
        // writes them over the document's, and the document's title and
        // theme stand as they were.
        let runner = crate::tui::test_support::unreachable_runner().await;
        let (_, state) = TuiObserverState::new().into_observer();
        let mut app = TuiApp::from_observer_state(
            crate::tui::test_support::unreachable_config(),
            state.clone(),
        );
        let home = tempfile::tempdir().expect("a home");
        let home_env = loopctl::testing::EnvGuard::acquire(&["HOME"]);
        home_env.set("HOME", home.path().to_str().expect("a utf-8 home"));
        let sessions = home.path().join(".dch").join("sessions");
        let session_id = uuid::Uuid::new_v4();
        let mut stored = dch_config::SessionOverlay::new();
        stored.set("display.theme", toml::Value::String("dark".to_string()));
        stored.set(
            "runner.permission_mode",
            toml::Value::String(dch_config::PermissionMode::Auto.as_str().to_string()),
        );
        crate::session::SessionSaver::with_base_dir(session_id, "m".to_string(), sessions.clone())
            .with_title(Some("the saved title".to_string()))
            .with_overlay(stored.clone())
            .with_permission_mode(Some(dch_config::PermissionMode::Auto))
            .settled()
            .save_at(
                &[dch_tui::TuiMessage::User {
                    text: "the saved turn".to_string(),
                    timestamp: chrono::Utc::now(),
                    steered: false,
                    unsent: false,
                }],
                crate::session::SessionTokens::default(),
                chrono::Utc::now(),
            )
            .expect("the resumed file stands as saved");
        let mut resolved = stored.clone();
        resolved.set(
            "runner.permission_mode",
            toml::Value::String(dch_config::PermissionMode::ReadOnly.as_str().to_string()),
        );
        let outcome = crate::resume::ResumeOutcome {
            session_id,
            model: "m".to_string(),
            messages: Vec::new(),
            machine: None,
            tokens: crate::session::SessionTokens::default(),
            machine_compactions: 0,
            title: Some("the saved title".to_string()),
            naming_subject: None,
            permission_mode: Some(dch_config::PermissionMode::Auto),
            overlay: stored,
            history: Vec::new(),
            defaults_hash: Some(7),
            saved_at: chrono::Utc::now(),
        };
        let launch = LaunchConfig {
            defaults: crate::tui::test_support::unreachable_config(),
            defaults_source: None,
            defaults_dir: std::path::PathBuf::from("."),
            defaults_hash: 7,
            flags: dch_config::SessionOverlay::new(),
            overlay: resolved,
            refused_overlay: Vec::new(),
            dropped_overlay: Vec::new(),
            effective: crate::tui::test_support::unreachable_config(),
            permission_named: true,
            coupling: dch_config::fields::RunnerCoupling::of(&dch_config::DchConfig::default()),
        };
        let kept = Arc::new(std::sync::Mutex::new(Vec::new()));
        let (telemetry, _join) = recorder_over(&kept);
        let (saver, _, _) = launch_identity(
            (&mut app, &state),
            ResumeControl::Resumed(Box::new(outcome)),
            (&runner, &telemetry),
            &launch,
            dch_config::PermissionMode::ReadOnly,
            "m".to_string(),
            std::path::Path::new("."),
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
            .expect("the launch's first publish lands");
        let held = crate::session::load_with_meta_in(session_id, &sessions).expect("the file");
        assert_eq!(
            held.permission_mode,
            Some(dch_config::PermissionMode::ReadOnly),
            "the flag's mode is written over the document's"
        );
        assert_eq!(
            held.overlay.get("runner.permission_mode"),
            Some(&toml::Value::String("read_only".to_string())),
            "and the entry it resolves to"
        );
        assert_eq!(
            held.title.as_deref(),
            Some("the saved title"),
            "and no unrelated field: the document's title stands"
        );
        assert_eq!(
            held.overlay.get("display.theme"),
            Some(&toml::Value::String("dark".to_string())),
            "nor its theme"
        );
        assert_eq!(
            held.defaults_hash,
            Some(7),
            "and the launch's defaults hash is written: marked after the settle, with the flag"
        );
        let _report = telemetry.shutdown(std::time::Duration::from_secs(5));
        drop(home_env);
    }

    #[tokio::test]
    async fn a_launch_saver_records_the_adopted_layer_not_the_file_as_stored() {
        // The resume adoption drops the entries today's defaults refuse,
        // and the launch notice names them; the saver must carry the
        // adopted layer, so the first save does not write the refused
        // entries straight back behind the notice.
        let runner = crate::tui::test_support::unreachable_runner().await;
        let (_, state) = TuiObserverState::new().into_observer();
        let mut app = TuiApp::from_observer_state(
            crate::tui::test_support::unreachable_config(),
            state.clone(),
        );
        let kept = Arc::new(std::sync::Mutex::new(Vec::new()));
        let (telemetry, join) = recorder_over(&kept);

        let session_id = uuid::Uuid::new_v4();
        let mut stored = dch_config::SessionOverlay::new();
        stored.set("display.theme", toml::Value::String("nord".to_string()));
        stored.set(
            "runner.max_turns",
            toml::Value::String("not-a-number".to_string()),
        );
        let mut adopted = dch_config::SessionOverlay::new();
        adopted.set("display.theme", toml::Value::String("nord".to_string()));
        let outcome = || crate::resume::ResumeOutcome {
            session_id,
            model: "m".to_string(),
            messages: Vec::new(),
            machine: None,
            tokens: crate::session::SessionTokens::default(),
            machine_compactions: 0,
            title: None,
            naming_subject: None,
            permission_mode: None,
            overlay: stored.clone(),
            history: Vec::new(),
            defaults_hash: Some(7),
            saved_at: chrono::Utc::now(),
        };
        let launch = LaunchConfig {
            defaults: crate::tui::test_support::unreachable_config(),
            defaults_source: None,
            defaults_dir: std::path::PathBuf::from("."),
            defaults_hash: 7,
            flags: dch_config::SessionOverlay::new(),
            overlay: adopted,
            refused_overlay: Vec::new(),
            dropped_overlay: vec![(
                vec!["runner".to_string(), "max_turns".to_string()],
                toml::Value::String("not-a-number".to_string()),
            )],
            effective: crate::tui::test_support::unreachable_config(),
            permission_named: false,
            coupling: dch_config::fields::RunnerCoupling::of(&dch_config::DchConfig::default()),
        };
        let (saver, id, _machine) = launch_identity(
            (&mut app, &state),
            ResumeControl::Resumed(Box::new(outcome())),
            (&runner, &telemetry),
            &launch,
            dch_config::PermissionMode::Interactive,
            "m".to_string(),
            std::path::Path::new("."),
        );
        assert_eq!(id, session_id, "the resumed identity stands");
        let carried = saver.overlay().clone();
        assert_eq!(
            carried.get("display.theme").and_then(toml::Value::as_str),
            Some("nord"),
            "the adopted entry rides the saver"
        );
        assert!(
            carried.get("runner.max_turns").is_none(),
            "the refused entry is not written back behind the notice"
        );
        let _report = telemetry.shutdown(std::time::Duration::from_secs(5));

        let home = tempfile::tempdir().expect("a home");
        let home_env = loopctl::testing::EnvGuard::acquire(&["HOME"]);
        home_env.set("HOME", home.path().to_str().expect("a utf-8 home"));
        let sessions = home.path().join(".dch").join("sessions");
        crate::session::SessionSaver::with_base_dir(session_id, "m".to_string(), sessions.clone())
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
            .expect("the resumed file stands as stored, the dropped entry in it");
        let mut newer = dch_config::SessionOverlay::new();
        newer.set(
            "display.statusline",
            toml::Value::String("short".to_string()),
        );
        crate::session::SessionSaver::with_base_dir(session_id, "m".to_string(), sessions.clone())
            .with_overlay(newer)
            .rewrite_metadata()
            .expect("another instance's save lands before the launch's first publish");
        let runner = crate::tui::test_support::unreachable_runner().await;
        let (telemetry, _join) = recorder_over(&kept);
        let (saver, _, _) = launch_identity(
            (&mut app, &state),
            ResumeControl::Resumed(Box::new(outcome())),
            (&runner, &telemetry),
            &launch,
            dch_config::PermissionMode::Interactive,
            "m".to_string(),
            std::path::Path::new("."),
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
            .expect("the launch's first publish lands");
        let held = crate::session::load_with_meta_in(session_id, &sessions).expect("the file");
        assert!(
            held.overlay.get("runner.max_turns").is_none(),
            "the first publish puts the adopted layer over the file's: the dropped entry is gone: {:?}",
            held.overlay.entries()
        );
        assert_eq!(
            held.overlay
                .get("display.theme")
                .and_then(toml::Value::as_str),
            Some("nord"),
            "and the adopted entry stands"
        );
        assert_eq!(
            held.defaults_hash,
            Some(7),
            "and the launch's defaults hash with it, marked on the settled saver"
        );
        assert_eq!(
            held.overlay.get("display.statusline"),
            Some(&toml::Value::String("short".to_string())),
            "and a newer entry another instance saved stands: the publish marks the dropped key alone"
        );
        let _report = telemetry.shutdown(std::time::Duration::from_secs(5));
        drop(home_env);
        if let Some(join) = join {
            join.join().expect("the recorder exits");
        }
    }
    /// A recorder over a sink that keeps every record, for the pins below.
    fn recorder_over(
        kept: &Arc<std::sync::Mutex<Vec<dch_telemetry::Record>>>,
    ) -> (
        dch_telemetry::TelemetryHandle,
        Option<std::thread::JoinHandle<()>>,
    ) {
        let options = dch_telemetry::TelemetryOptions {
            policy: dch_telemetry::ContentPolicy::with_default_capture(dch_telemetry::Detail::Full),
            flush_ms: 1,
            ..dch_telemetry::TelemetryOptions::defaults()
        };
        dch_telemetry::Recorder::spawn(options, vec![Box::new(Keeping(Arc::clone(kept)))], None)
    }

    #[test]
    fn an_adoption_that_does_not_commit_puts_the_recorder_back_on_its_session() {
        // Armed over a recorder on A and dropped uncommitted after B was
        // adopted: the session is A again. Armed over a recorder no run has
        // named and dropped after B: none again, not B. Committed, the
        // adoption stands — the guard restores nothing. A dropped future
        // drops its locals the same way, which is the teardown's case.
        let a = uuid::Uuid::from_u128(0xA);
        let b = uuid::Uuid::from_u128(0xB);
        let kept = Arc::new(std::sync::Mutex::new(Vec::new()));
        let (handle, join) = recorder_over(&kept);
        handle.adopt_session(a);
        assert_eq!(handle.session(), Some(a), "on A");
        {
            let restore = SessionRestore::armed(&handle, handle.session());
            handle.adopt_session(b);
            drop(restore);
        }
        assert_eq!(handle.session(), Some(a), "uncommitted: back on A");
        SessionRestore::armed(&handle, handle.session()).commit();
        handle.adopt_session(b);
        assert_eq!(handle.session(), Some(b), "committed: the guard left it");
        let _report = handle.shutdown(std::time::Duration::from_secs(5));
        if let Some(join) = join {
            join.join().expect("the recorder exits");
        }
        let (fresh, join) = recorder_over(&kept);
        assert_eq!(fresh.session(), None, "no run has named a session");
        {
            let restore = SessionRestore::armed(&fresh, None);
            fresh.adopt_session(b);
            drop(restore);
        }
        assert_eq!(fresh.session(), None, "uncommitted over none: none again");
        let _report = fresh.shutdown(std::time::Duration::from_secs(5));
        if let Some(join) = join {
            join.join().expect("the recorder exits");
        }
    }

    #[tokio::test]
    async fn a_naming_call_reaped_before_the_adoption_keeps_its_session() {
        // A naming call is in flight for session A when the resume adopts
        // B: the call is reaped first, and the record it leaves as it is
        // dropped — the wire's last word of the ended session — is stamped
        // with A. Adopted first, the drop's record would carry B, a record
        // of A's title request filed under the resumed session.
        struct LastWord(dch_telemetry::TelemetryHandle);
        impl Drop for LastWord {
            fn drop(&mut self) {
                let _ = self.0.record(dch_telemetry::Parts {
                    kind: dch_telemetry::Kind::TurnEnd,
                    turn: None,
                    call_id: None,
                    span: None,
                    data: serde_json::json!({ "last word": true }),
                });
            }
        }

        let kept = Arc::new(std::sync::Mutex::new(Vec::new()));
        let options = dch_telemetry::TelemetryOptions {
            policy: dch_telemetry::ContentPolicy::with_default_capture(dch_telemetry::Detail::Full),
            flush_ms: 1,
            ..dch_telemetry::TelemetryOptions::defaults()
        };
        let (handle, join) = dch_telemetry::Recorder::spawn(
            options,
            vec![Box::new(Keeping(Arc::clone(&kept)))],
            None,
        );
        let (transcript, _worker) = TranscriptWorker::spawn(Arc::new(
            crate::session::SessionSaver::with_model(uuid::Uuid::from_u128(1), "m".to_string()),
        ));
        let a = uuid::Uuid::from_u128(0xA);
        let b = uuid::Uuid::from_u128(0xB);
        handle.adopt_session(a);
        let firing = handle.clone();
        let guard_built = Arc::new(tokio::sync::Notify::new());
        let signal = Arc::clone(&guard_built);
        let task = tokio::spawn(async move {
            let _last_word = LastWord(firing);
            signal.notify_one();
            std::future::pending::<()>().await;
        });
        assert!(
            transcript.hold_naming(task).is_none(),
            "the call is in flight"
        );
        guard_built.notified().await;
        super::quiesce_naming_then_adopt(&transcript, &handle, b).await;
        assert_eq!(handle.session(), Some(b), "adopted");
        for _ in 0..200 {
            if kept
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .iter()
                .any(|record| record.data["last word"] == serde_json::json!(true))
            {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        let _ = handle.shutdown(std::time::Duration::from_secs(5));
        if let Some(join) = join {
            join.join().expect("the recorder exits");
        }
        let records = kept
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let last: Vec<_> = records
            .iter()
            .filter(|record| record.data["last word"] == serde_json::json!(true))
            .collect();
        assert_eq!(
            last.len(),
            1,
            "the dropped call's last word reached the sink: {records:?}"
        );
        assert_eq!(
            last[0].session,
            Some(a),
            "stamped with the session it was fired under, not the one adopted"
        );
    }

    /// A sink that keeps every record it is handed.
    struct Keeping(Arc<std::sync::Mutex<Vec<dch_telemetry::Record>>>);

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
            self.0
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
    use super::*;
    use crate::tui::transcript::TranscriptWorker;
    use clap::Parser as _;
    use std::sync::Arc;

    #[test]
    fn a_flag_preset_typo_refuses_the_interactive_startup() {
        // The interactive startup shares the headless resolution, so
        // the flag's typo gets the same named refusal — the error
        // lists the presets that do exist, and run_tui carries it to
        // its own report-and-exit rather than opening a session that
        // silently runs no preset at all.
        let tmp = tempfile::TempDir::new().expect("config tempdir");
        let path = tmp.path().join("config.toml");
        std::fs::write(
            &path,
            concat!(
                "[permissions.presets.rust-dev]\n",
                "rules = [{ outcome = \"allow\", shell_prefix = \"cargo test\" }]\n",
            ),
        )
        .expect("the config file lands");
        let args = Args::try_parse_from([
            "dch",
            "--config",
            path.to_str().expect("a utf-8 tempdir path"),
            "--permissions-preset",
            "rust-ev",
        ])
        .expect("the flags parse");
        let control = crate::resume::ResumeControl::Fresh {
            session_id: None,
            warn: None,
        };
        let err =
            resolve_launch(&args, &control).expect_err("a typo'd selection refuses the startup");
        assert!(
            err.contains("rust-dev"),
            "the refusal names the preset that does exist: {err}"
        );
    }

    #[test]
    fn the_workdir_branch_reads_the_repository_head() {
        // The branch comes from `HEAD` directly, no subprocess: a
        // symbolic ref names its branch, a detached head shows its
        // short commit id, a worktree's pointer file resolves to the
        // real gitdir, and no repository reads as no branch.
        let dir = tempfile::tempdir().expect("a temp workdir");
        assert_eq!(git_branch(dir.path()), None, "no repository: no branch");

        let git = dir.path().join(".git");
        std::fs::create_dir(&git).expect("the git dir");
        std::fs::write(git.join("HEAD"), "ref: refs/heads/feature/x\n").expect("HEAD");
        assert_eq!(
            git_branch(dir.path()),
            Some("feature/x".to_string()),
            "a symbolic ref names its branch"
        );

        std::fs::write(git.join("HEAD"), "951121ea12375166642754d3766f2a046638e82e").expect("HEAD");
        assert_eq!(
            git_branch(dir.path()),
            Some("951121e".to_string()),
            "a detached head shows its short commit id"
        );

        let sha256 = "5".repeat(64);
        std::fs::write(git.join("HEAD"), sha256).expect("HEAD");
        assert_eq!(
            git_branch(dir.path()),
            Some("5555555".to_string()),
            "a SHA-256 repository's 64-character detached head also shows its short id"
        );

        let worktree = tempfile::tempdir().expect("a linked worktree");
        std::fs::write(
            worktree.path().join(".git"),
            format!("gitdir: {}\n", git.display()),
        )
        .expect("the gitdir pointer");
        std::fs::write(git.join("HEAD"), "ref: refs/heads/master\n").expect("HEAD");
        assert_eq!(
            git_branch(worktree.path()),
            Some("master".to_string()),
            "a worktree's pointer file resolves to the real HEAD"
        );
    }

    #[test]
    fn the_exit_lines_state_unfinished_work_as_a_fact() {
        // The engine offers one follow-up per run and the follow-up's
        // own end never another, so a long run can settle with plan
        // entries still undone and no further nudge coming — the exit
        // line owes the user that fact, beside the resume command.
        let id = uuid::Uuid::new_v4();
        let lines = session_exit_line(id, Some(4));
        let command = format!("dch --resume {id}");
        assert!(
            lines.contains(&command),
            "the resume command keeps its place: {lines}"
        );
        assert!(
            lines.contains("4 todo items left unfinished"),
            "the unfinished count rides the exit lines: {lines}"
        );
        let single = session_exit_line(id, Some(1));
        assert!(
            single.contains("1 todo item left unfinished"),
            "the singular spelling for one entry: {single}"
        );
        let clean = session_exit_line(id, Some(0));
        assert!(
            !clean.contains("unfinished"),
            "a clean plan's exit stays the plain two lines: {clean}"
        );
    }

    #[test]
    fn an_unread_plan_is_never_reported_as_a_clean_one() {
        // The figure the exit lines print comes from the driver, and a
        // driver taken by the exit's bounded join records nothing. The
        // absence has to arrive as its own answer: printed as zero it
        // would tell the user the plan closed clean over a session the
        // save still carries as unfinished.
        let id = uuid::Uuid::new_v4();
        let unknown = session_exit_line(id, None);
        let command = format!("dch --resume {id}");
        assert!(
            unknown.contains(&command),
            "the resume command survives an unread plan: {unknown}"
        );
        assert!(
            !unknown.contains("left unfinished") && !unknown.contains("clean"),
            "the exit states its uncertainty rather than either verdict: {unknown}"
        );
        assert!(
            unknown.contains("before its plan was read"),
            "the unknown names itself as such: {unknown}"
        );
    }

    #[test]
    fn the_exit_lines_label_and_name_the_resume_command() {
        let id = uuid::Uuid::new_v4();
        let lines = session_exit_line(id, Some(0));
        let mut printed = lines.split('\n');
        assert_eq!(
            printed.next(),
            Some("Resume with:"),
            "the first line is the bare label"
        );
        let command = format!("dch --resume {id}");
        assert_eq!(
            printed.next(),
            Some(command.as_str()),
            "the second line is the copy-pasteable command"
        );
        assert_eq!(printed.next(), None, "the exit leaves exactly two lines");
    }

    #[test]
    fn the_exit_names_only_a_session_whose_file_stands() {
        // A launch no prompt opened leaves no file, so the exit owes it
        // no command: one for a session that never ran would name
        // nothing a resume could load. A file the first save stood turns
        // the command back on, with the plan's figure beside it.
        let (saver, dir, id) = crate::tui::test_support::worker_saver();
        assert_eq!(
            session_exit_line_for(&saver, Some(0)),
            None,
            "no file, no command"
        );
        saver
            .save_at(
                &[],
                crate::session::SessionTokens::default(),
                chrono::Utc::now(),
            )
            .expect("the save");
        assert_eq!(
            session_exit_line_for(&saver, Some(2)),
            Some(session_exit_line(id, Some(2))),
            "a standing file is named"
        );
        drop(dir);
    }

    #[test]
    fn the_exit_says_what_the_writer_still_owed_at_the_join() {
        // The writer's last ask leaves a save owed: the exit names it,
        // beside the resume command when the file stands and on its own when
        // it does not; nothing owed adds nothing.
        let (saver, dir, id) = crate::tui::test_support::worker_saver();
        assert_eq!(
            session_exit_text(&saver, Some(0), 1),
            Some(
                "1 session save could not be written; the next resume reads the file without \
                 it"
                .to_string(),
            ),
            "a file-less session's exit is the verdict alone"
        );
        saver
            .save_at(
                &[],
                crate::session::SessionTokens::default(),
                chrono::Utc::now(),
            )
            .expect("the save");
        assert_eq!(
            session_exit_text(&saver, Some(2), 0),
            Some(session_exit_line(id, Some(2))),
            "nothing owed: the exit lines stand as they were"
        );
        assert_eq!(
            session_exit_text(&saver, Some(2), 3),
            Some(format!(
                "{}\n3 session saves could not be written; the next resume reads the files \
                 without them",
                session_exit_line(id, Some(2))
            )),
            "the verdict follows the plan's figure"
        );
        drop(dir);
    }

    #[test]
    fn a_completion_drained_before_the_resume_verdict_is_saved_under_its_own_session() {
        // A's reply drains after the saver moved onto B: filed under the
        // saver the retarget kept for A, rows and engine history both, never
        // under B, and the history adoptable under the pair rule.
        let (saver, dir, first) = crate::tui::test_support::worker_saver();
        let (handle, worker) = TranscriptWorker::spawn(saver);
        let memory = dch_tui::PermissionMemory::default();
        let state = TuiObserverState::new();
        state.note_panel_session(Some(first));
        *state
            .machine_history
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(MachineHistory {
            session: Some(first),
            messages: Arc::new(vec![loopctl::message::Message::user(
                "A's question, as the engine holds it",
            )]),
        });
        let mut app = TuiApp::from_observer_state(
            crate::tui::test_support::unreachable_config(),
            state.clone(),
        );
        install_turn_end_hook(&mut app, &state, handle.clone(), &memory);
        app.seed_messages(vec![dch_tui::TuiMessage::User {
            text: "A's first question".to_string(),
            timestamp: chrono::Utc::now(),
            steered: false,
            unsent: false,
        }]);
        app.flush_turn_end();
        let second = uuid::Uuid::new_v4();
        handle.retarget(
            second,
            "m",
            None,
            None,
            AdoptedState {
                overlay: dch_config::SessionOverlay::new(),
                history: Vec::new(),
                adopted_at: chrono::Utc::now(),
                tokens: crate::session::SessionTokens::default(),
                refused: Vec::new(),
                standing: None,
                superseded: false,
                read_through: 0,
            },
        );
        app.push_message(dch_tui::TuiMessage::Assistant {
            blocks: vec![dch_tui::message::ContentBlock::Text {
                text: "A's reply, drained after the saver moved".to_string(),
            }],
            timestamp: chrono::Utc::now(),
            duration_ms: None,
        });
        app.flush_turn_end();
        assert!(
            handle.latest_queued_for(second).is_none(),
            "nothing of A's conversation is queued for B"
        );
        app.apply_session_update(dch_tui::SessionUpdate::Resumed {
            id: second.to_string(),
            transcript: Vec::new(),
            tokens: dch_tui::ResumedTokens {
                cumulative_input: 0,
                cumulative_output: 0,
                last_input: 0,
                context_tokens: 0,
            },
            permission_mode: dch_config::PermissionMode::default(),
            overlay: dch_config::SessionOverlay::new(),
            history: Vec::new(),
            generation: 1,
        });
        app.push_message(dch_tui::TuiMessage::User {
            text: "B's first question".to_string(),
            timestamp: chrono::Utc::now(),
            steered: false,
            unsent: false,
        });
        app.flush_turn_end();
        assert_eq!(
            worker.join(),
            0,
            "every save lands: A's under the saver kept for it, B's under its own"
        );
        let saved_a = crate::tui::test_support::saved_messages(dir.path(), first);
        assert_eq!(
            saved_a.len(),
            2,
            "A's file carries its opening publish and the reply that drained after the saver \
             moved: {saved_a:?}"
        );
        assert!(
            saved_a
                .iter()
                .any(|row| format!("{row:?}").contains("A's reply")),
            "A's reply rows reach A's file, filed under the saver kept for A"
        );
        let loaded = crate::session::load_with_meta_in(first, dir.path()).expect("A's file stands");
        let (machine, _) =
            crate::session::load_machine_in(first, dir.path(), loaded.saved_at, loaded.publication)
                .expect(
                    "A's history is filed under A, stamped no earlier than the rows beside it: \
                 the pair rule keeps it adoptable",
                );
        assert!(
            format!("{machine:?}").contains("as the engine holds it"),
            "under A's saver, the engine history the hook published: {machine:?}"
        );
        let saved_b = crate::tui::test_support::saved_messages(dir.path(), second);
        assert_eq!(
            saved_b.len(),
            1,
            "B's file carries B's own publish and none of A's rows: {saved_b:?}"
        );
        assert!(
            !saved_b
                .iter()
                .any(|row| format!("{row:?}").contains("A's reply")),
            "A's reply, filed under its own session, never reaches B's file"
        );
        assert!(
            !dir.path()
                .join(second.to_string())
                .join("machine.json")
                .exists(),
            "and nothing of A's engine history reaches B's: the exit's own publish reads the \
             cache under the panel's session alone"
        );
    }

    #[cfg(unix)]
    #[test]
    fn the_exit_text_carries_what_the_join_still_owed() {
        use std::os::unix::fs::PermissionsExt as _;
        // The join runs inside the exit's composition: a save the storage
        // still refused at the quit is named in the text, beside the resume
        // command the standing file earns; a writer that owes nothing adds
        // nothing.
        let (saver, dir, id) = crate::tui::test_support::worker_saver();
        let (handle, worker) = TranscriptWorker::spawn(Arc::clone(&saver));
        handle.send(
            vec![dch_tui::TuiMessage::User {
                text: "the only turn".to_string(),
                timestamp: chrono::Utc::now(),
                steered: false,
                unsent: false,
            }],
            crate::session::SessionTokens::default(),
        );
        let session_dir = dir.path().join(id.to_string());
        for _ in 0..2000 {
            if session_dir.join("session.json").exists() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        std::fs::set_permissions(&session_dir, std::fs::Permissions::from_mode(0o555))
            .expect("the session directory goes read-only");
        handle.relabel_model("the committed model");
        assert!(handle.persist_metadata(), "the commit queues its save");
        drop(handle);
        let cell = Arc::new(std::sync::Mutex::new(Arc::clone(&saver)));
        let text = exit_text_after_join(worker, &cell, Some(0)).expect("the file stands");
        let _ = std::fs::set_permissions(&session_dir, std::fs::Permissions::from_mode(0o755));
        assert!(
            text.contains(&format!("dch --resume {id}")),
            "the standing file still earns its command: {text}"
        );
        assert!(
            text.contains(
                "1 session save could not be written; the next resume reads the file \
                           without it"
            ),
            "and the save the join still owed is named: {text}"
        );

        let (saver, dir, id) = crate::tui::test_support::worker_saver();
        let (handle, worker) = TranscriptWorker::spawn(Arc::clone(&saver));
        handle.send(
            vec![dch_tui::TuiMessage::User {
                text: "the only turn".to_string(),
                timestamp: chrono::Utc::now(),
                steered: false,
                unsent: false,
            }],
            crate::session::SessionTokens::default(),
        );
        drop(handle);
        let cell = Arc::new(std::sync::Mutex::new(Arc::clone(&saver)));
        let text = exit_text_after_join(worker, &cell, Some(0)).expect("the file stands");
        assert!(
            text.contains(&format!("dch --resume {id}")) && !text.contains("could not be written"),
            "nothing owed names nothing: {text}"
        );
        drop(dir);
    }

    #[test]
    fn a_launch_resume_stores_the_adopted_history_under_the_session_it_seeds() {
        // The launch's seed is the first store the panel reads, stamped with
        // the session the worker stands on — the resumed one — so the
        // panel's substitution finds it from the first turn on.
        let (saver, _dir, id) = crate::tui::test_support::worker_saver();
        let (handle, worker) = TranscriptWorker::spawn(saver);
        let state = TuiObserverState::new();
        seed_resumed_machine(
            Some(&[loopctl::message::Message::user("resumed")]),
            &state,
            &[],
            &handle,
        );
        let cached = state
            .machine_history
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
            .expect("the launch stored the adopted history");
        assert_eq!(
            cached.session,
            Some(id),
            "under the session the worker stands on"
        );
        assert_eq!(cached.messages.len(), 1, "with the history itself");
        drop(handle);
        assert_eq!(worker.join(), 0, "every save lands");
    }

    #[test]
    fn a_cache_stored_for_the_resumed_session_is_not_published_under_the_panel_s() {
        // The driver stored the resumed session's history before the panel
        // applied the verdict; the panel's transcript still belongs to the
        // session it left. A publish the hook takes in that window files the
        // rows under their own session and no history from a cache stored
        // for another.
        let (saver, dir, first) = crate::tui::test_support::worker_saver();
        let (handle, worker) = TranscriptWorker::spawn(saver);
        let memory = dch_tui::PermissionMemory::default();
        let state = TuiObserverState::new();
        state.note_panel_session(Some(first));
        let second = uuid::Uuid::new_v4();
        *state
            .machine_history
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(MachineHistory {
            session: Some(second),
            messages: Arc::new(vec![loopctl::message::Message::user("B's resumed history")]),
        });
        let mut app = TuiApp::from_observer_state(
            crate::tui::test_support::unreachable_config(),
            state.clone(),
        );
        install_turn_end_hook(&mut app, &state, handle, &memory);
        app.seed_messages(vec![dch_tui::TuiMessage::User {
            text: "A's last question".to_string(),
            timestamp: chrono::Utc::now(),
            steered: false,
            unsent: false,
        }]);
        app.flush_turn_end();
        assert_eq!(worker.join(), 0, "the rows land");
        assert_eq!(
            crate::tui::test_support::saved_messages(dir.path(), first).len(),
            1,
            "A's rows are filed under A"
        );
        assert!(
            !dir.path()
                .join(first.to_string())
                .join("machine.json")
                .exists(),
            "and no engine history is filed under A: the cache belongs to the session the \
             driver moved on to"
        );
    }

    /// A session with its turn on disk, its hook installed, a `/clear` keyed and pending, and a late reply queued.
    ///
    /// With `turn_end`, the reply comes behind its run end and publication,
    /// so the drain that lands it fires the hook; without, the reply lands
    /// alone and the drain fires nothing, leaving the save to the exit's own
    /// flush.
    fn cleared_view_with_a_late_row(
        turn_end: bool,
    ) -> (
        tempfile::TempDir,
        uuid::Uuid,
        TranscriptHandle,
        TranscriptWorker,
        TuiApp,
    ) {
        let (saver, dir, first) = crate::tui::test_support::worker_saver();
        let (handle, worker) = TranscriptWorker::spawn(saver);
        let memory = dch_tui::PermissionMemory::default();
        let state = TuiObserverState::new();
        state.note_panel_session(Some(first));
        let mut app = TuiApp::from_observer_state(
            crate::tui::test_support::unreachable_config(),
            state.clone(),
        );
        install_turn_end_hook(&mut app, &state, handle.clone(), &memory);
        app.seed_messages(vec![
            dch_tui::TuiMessage::User {
                text: "A's first question".to_string(),
                timestamp: chrono::Utc::now(),
                steered: false,
                unsent: false,
            },
            dch_tui::TuiMessage::Assistant {
                blocks: vec![dch_tui::message::ContentBlock::Text {
                    text: "A's answer".to_string(),
                }],
                timestamp: chrono::Utc::now(),
                duration_ms: None,
            },
        ]);
        app.flush_turn_end();
        let file = dir.path().join(first.to_string()).join("session.json");
        for _ in 0..2000 {
            if file.exists() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert_eq!(
            crate::tui::test_support::saved_messages(dir.path(), first).len(),
            2,
            "the fixture: the ended conversation's file holds its turn"
        );
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        app.set_submit_tx(tx);
        app.run_command(dch_tui::Command::Clear);
        assert!(
            app.conversation().is_empty(),
            "the view empties as the command is keyed"
        );
        if turn_end {
            state
                .graduations
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(dch_tui::Graduation::RunEnded {
                    duration_ms: 1_000,
                    success: true,
                    boundary: 0,
                });
            state
                .turn_histories
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(dch_tui::TurnPublication {
                    passes: 0,
                    boundary: 0,
                    history: Arc::new(vec![loopctl::message::Message::user("A's question")]),
                });
        }
        state
            .graduations
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(dch_tui::Graduation::Reply {
                text: "A's late reply, completed as the clear was keyed".to_string(),
                thinking: None,
                boundary: 0,
            });
        (dir, first, handle, worker, app)
    }

    fn the_ended_file_holds_its_turn_and_the_late_reply(
        dir: &tempfile::TempDir,
        first: uuid::Uuid,
    ) {
        let saved = crate::tui::test_support::saved_messages(dir.path(), first);
        let texts: Vec<String> = saved.iter().map(|row| format!("{row:?}")).collect();
        assert_eq!(
            texts.len(),
            3,
            "the original prompt, its answer and the late reply: {texts:?}"
        );
        assert!(
            texts[0].contains("A's first question")
                && texts[1].contains("A's answer")
                && texts[2].contains("A's late reply"),
            "in their order: {texts:?}"
        );
    }

    fn the_fresh_file_is_not_built_from_the_ended_rows(dir: &tempfile::TempDir, fresh: uuid::Uuid) {
        assert!(
            !dir.path()
                .join(fresh.to_string())
                .join("session.json")
                .exists(),
            "the fresh session's file is not built from the ended conversation's rows"
        );
    }

    #[test]
    fn a_refused_clear_leaves_the_file_whole_through_the_next_publish() {
        // The driver refuses the rewind: the session stands, the keystroke's
        // emptied rows come back with the late reply behind them, and the
        // file holds the turn and the reply — never an emptied view.
        let (dir, first, _handle, worker, mut app) = cleared_view_with_a_late_row(true);
        app.apply_session_update(dch_tui::SessionUpdate::ClearRefused);
        app.drain_late_graduations_at_exit();
        assert_eq!(worker.join(), 0, "every save lands");
        the_ended_file_holds_its_turn_and_the_late_reply(&dir, first);
        assert!(
            app.conversation().len() == 3,
            "and the standing session's view holds them too: {:?}",
            app.conversation()
        );
    }

    #[test]
    fn a_turn_end_drained_while_a_clear_is_pending_saves_the_ended_conversation_as_it_stands() {
        // The clear empties the view at its keystroke and keeps the rows; a
        // run that ended just before drains its turn end after it. The
        // publish carries the kept rows followed by the late reply — the
        // ended conversation as it stands, never the emptied view alone —
        // under the session the panel still names.
        let (dir, first, _handle, worker, mut app) = cleared_view_with_a_late_row(true);
        app.drain_late_graduations_at_exit();
        assert_eq!(worker.join(), 0, "every save lands");
        the_ended_file_holds_its_turn_and_the_late_reply(&dir, first);
    }

    #[test]
    fn the_landed_clear_drops_the_kept_rows_with_the_file_already_whole() {
        // The verdict that lands the rotation lets the kept rows go: the
        // ended session's file already holds the turn and its late reply,
        // and the view and the stash stand empty for the fresh session.
        let (dir, first, handle, worker, mut app) = cleared_view_with_a_late_row(true);
        let fresh = handle.rotate("m", crate::session::SessionTokens::default());
        app.drain_late_graduations_at_exit();
        app.apply_session_update(dch_tui::SessionUpdate::SessionId {
            id: fresh.clone(),
            cleared: true,
            generation: 1,
        });
        assert_eq!(worker.join(), 0, "every save lands");
        the_ended_file_holds_its_turn_and_the_late_reply(&dir, first);
        assert!(
            app.conversation().is_empty(),
            "the view stands empty for the fresh session: {:?}",
            app.conversation()
        );
        let fresh = uuid::Uuid::parse_str(&fresh).expect("the rotation mints an id");
        the_fresh_file_is_not_built_from_the_ended_rows(&dir, fresh);
    }

    #[test]
    fn the_exit_s_flush_during_a_pending_clear_saves_the_ended_conversation_too() {
        // The exit drains the late graduations and then fires the hook
        // itself, and a clear keyed just before it has already emptied the
        // view. The same conversation reaches the hook — the kept rows and
        // the late reply — under the ended session's saver.
        let (dir, first, _handle, worker, mut app) = cleared_view_with_a_late_row(true);
        app.drain_late_graduations_at_exit();
        app.flush_turn_end();
        assert_eq!(worker.join(), 0, "every save lands");
        the_ended_file_holds_its_turn_and_the_late_reply(&dir, first);
    }

    #[test]
    fn the_exit_s_flush_saves_a_late_reply_no_drain_fired_the_hook_for() {
        let (dir, first, _handle, worker, mut app) = cleared_view_with_a_late_row(false);
        app.drain_late_graduations_at_exit();
        app.flush_turn_end();
        assert_eq!(worker.join(), 0, "every save lands");
        the_ended_file_holds_its_turn_and_the_late_reply(&dir, first);
    }

    #[test]
    fn a_turn_end_drained_after_the_rotation_but_before_its_verdict_is_filed_under_the_retired_saver()
     {
        // The driver rotated meanwhile: the live saver is the fresh
        // session's, and the publish goes through the one the rotation
        // retired. The fresh session's file takes none of the ended rows.
        let (dir, first, handle, worker, mut app) = cleared_view_with_a_late_row(true);
        let fresh = handle.rotate("m", crate::session::SessionTokens::default());
        app.drain_late_graduations_at_exit();
        assert_eq!(worker.join(), 0, "every save lands");
        the_ended_file_holds_its_turn_and_the_late_reply(&dir, first);
        let fresh = uuid::Uuid::parse_str(&fresh).expect("the rotation mints an id");
        the_fresh_file_is_not_built_from_the_ended_rows(&dir, fresh);
    }

    #[test]
    fn a_retired_completion_carries_its_own_session_s_totals_not_the_resumed_counters() {
        // A's completion drains after the resume reseeded the shared
        // counters with B's totals: filed under A's retired saver, it
        // carries the totals A's last save did — the rows and their
        // accounting stay one session's — and B's own publish carries B's.
        let (saver, dir, first) = crate::tui::test_support::worker_saver();
        let (handle, worker) = TranscriptWorker::spawn(saver);
        let memory = dch_tui::PermissionMemory::default();
        let state = TuiObserverState::new();
        state.note_panel_session(Some(first));
        let mut app = TuiApp::from_observer_state(
            crate::tui::test_support::unreachable_config(),
            state.clone(),
        );
        install_turn_end_hook(&mut app, &state, handle.clone(), &memory);
        let mut counts = state
            .tokens
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        counts.cumulative_input = 7;
        counts.cumulative_output = 3;
        counts.input = 5;
        counts.context_tokens = 11;
        drop(counts);
        app.seed_messages(vec![dch_tui::TuiMessage::User {
            text: "A's first question".to_string(),
            timestamp: chrono::Utc::now(),
            steered: false,
            unsent: false,
        }]);
        app.flush_turn_end();
        let file = dir.path().join(first.to_string()).join("session.json");
        for _ in 0..2000 {
            if file.exists() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        let second = uuid::Uuid::new_v4();
        handle.retarget(
            second,
            "m",
            None,
            None,
            AdoptedState {
                overlay: dch_config::SessionOverlay::new(),
                history: Vec::new(),
                adopted_at: chrono::Utc::now(),
                tokens: crate::session::SessionTokens::default(),
                refused: Vec::new(),
                standing: None,
                superseded: false,
                read_through: 0,
            },
        );
        seed_token_counters(
            &state,
            Some(second),
            crate::session::SessionTokens {
                cumulative_input: 90,
                cumulative_output: 80,
                last_input_tokens: 70,
                context_tokens: 60,
            },
        );
        app.push_message(dch_tui::TuiMessage::Assistant {
            blocks: vec![dch_tui::message::ContentBlock::Text {
                text: "A's reply, drained after the saver moved".to_string(),
            }],
            timestamp: chrono::Utc::now(),
            duration_ms: None,
        });
        app.flush_turn_end();
        app.apply_session_update(dch_tui::SessionUpdate::Resumed {
            id: second.to_string(),
            transcript: Vec::new(),
            tokens: dch_tui::ResumedTokens {
                cumulative_input: 90,
                cumulative_output: 80,
                last_input: 70,
                context_tokens: 60,
            },
            permission_mode: dch_config::PermissionMode::default(),
            overlay: dch_config::SessionOverlay::new(),
            history: Vec::new(),
            generation: 1,
        });
        app.seed_messages(vec![dch_tui::TuiMessage::User {
            text: "B's first question".to_string(),
            timestamp: chrono::Utc::now(),
            steered: false,
            unsent: false,
        }]);
        app.flush_turn_end();
        assert_eq!(worker.join(), 0, "every save lands");
        let a = crate::session::load_with_meta_in(first, dir.path()).expect("A's file stands");
        assert_eq!(
            (a.tokens.cumulative_input, a.tokens.cumulative_output),
            (7, 3),
            "A's late completion carries the totals A's last save did, never the resumed \
             session's"
        );
        assert_eq!(
            a.messages.len(),
            2,
            "A's prompt and its late reply: {:?}",
            a.messages
        );
        let b = crate::session::load_with_meta_in(second, dir.path()).expect("B's file stands");
        assert_eq!(
            (b.tokens.cumulative_input, b.tokens.cumulative_output),
            (90, 80),
            "and B's own publish carries B's totals"
        );
        assert_eq!(b.messages.len(), 1, "B's prompt alone: {:?}", b.messages);
    }

    #[test]
    fn a_retired_completion_carries_the_final_totals_not_the_last_published_ones() {
        // A's counters moved past the figures its last publish carried (a
        // turn's accounting that no save had taken yet) when the resume noted
        // them and reseeded with B's. A completion draining after the move is
        // filed under A's retired saver with A's final totals, never with the
        // older published ones and never with B's.
        let (saver, dir, first) = crate::tui::test_support::worker_saver();
        let (handle, worker) = TranscriptWorker::spawn(saver);
        let memory = dch_tui::PermissionMemory::default();
        let state = TuiObserverState::new();
        state.note_panel_session(Some(first));
        let mut app = TuiApp::from_observer_state(
            crate::tui::test_support::unreachable_config(),
            state.clone(),
        );
        install_turn_end_hook(&mut app, &state, handle.clone(), &memory);
        {
            let mut counts = state
                .tokens
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            counts.cumulative_input = 7;
            counts.cumulative_output = 3;
            counts.input = 5;
            counts.context_tokens = 11;
        }
        app.seed_messages(vec![dch_tui::TuiMessage::User {
            text: "A's first question".to_string(),
            timestamp: chrono::Utc::now(),
            steered: false,
            unsent: false,
        }]);
        app.flush_turn_end();
        let file = dir.path().join(first.to_string()).join("session.json");
        for _ in 0..2000 {
            if file.exists() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        // A's counters advance to its final figures; nothing has published them.
        {
            let mut counts = state
                .tokens
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            counts.cumulative_input = 12;
            counts.cumulative_output = 5;
            counts.input = 4;
            counts.context_tokens = 13;
        }
        let second = uuid::Uuid::new_v4();
        // The resume's own order: note the outgoing totals, move the target,
        // reseed the counters.
        handle.note_outgoing_totals(snapshot_tokens(&state.tokens));
        handle.retarget(
            second,
            "m",
            None,
            None,
            AdoptedState {
                overlay: dch_config::SessionOverlay::new(),
                history: Vec::new(),
                adopted_at: chrono::Utc::now(),
                tokens: crate::session::SessionTokens::default(),
                refused: Vec::new(),
                standing: None,
                superseded: false,
                read_through: 0,
            },
        );
        seed_token_counters(
            &state,
            Some(second),
            crate::session::SessionTokens {
                cumulative_input: 90,
                cumulative_output: 80,
                last_input_tokens: 70,
                context_tokens: 60,
            },
        );
        app.push_message(dch_tui::TuiMessage::Assistant {
            blocks: vec![dch_tui::message::ContentBlock::Text {
                text: "A's reply, drained after the saver moved".to_string(),
            }],
            timestamp: chrono::Utc::now(),
            duration_ms: None,
        });
        app.flush_turn_end();
        assert_eq!(worker.join(), 0, "every save lands");
        let a = crate::session::load_with_meta_in(first, dir.path()).expect("A's file stands");
        assert_eq!(
            (a.tokens.cumulative_input, a.tokens.cumulative_output),
            (12, 5),
            "A's late completion carries A's final totals, not the ones its last publish did"
        );
        assert_eq!(
            a.messages.len(),
            2,
            "A's prompt and its late reply: {:?}",
            a.messages
        );
    }

    #[test]
    fn a_completion_drained_before_the_target_moves_keeps_its_totals_once_the_counters_are_the_resumed_session_s()
     {
        let (saver, dir, first) = crate::tui::test_support::worker_saver();
        let (handle, worker) = TranscriptWorker::spawn(saver);
        let memory = dch_tui::PermissionMemory::default();
        let state = TuiObserverState::new();
        state.note_panel_session(Some(first));
        let mut app = TuiApp::from_observer_state(
            crate::tui::test_support::unreachable_config(),
            state.clone(),
        );
        install_turn_end_hook(&mut app, &state, handle, &memory);
        let mut counts = state
            .tokens
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        counts.cumulative_input = 7;
        counts.cumulative_output = 3;
        drop(counts);
        app.seed_messages(vec![dch_tui::TuiMessage::User {
            text: "A's first question".to_string(),
            timestamp: chrono::Utc::now(),
            steered: false,
            unsent: false,
        }]);
        app.flush_turn_end();
        let resumed = uuid::Uuid::new_v4();
        seed_token_counters(
            &state,
            Some(resumed),
            crate::session::SessionTokens {
                cumulative_input: 90,
                cumulative_output: 80,
                last_input_tokens: 40,
                context_tokens: 60,
            },
        );
        app.push_message(dch_tui::TuiMessage::Assistant {
            blocks: vec![dch_tui::message::ContentBlock::Text {
                text: "A's reply, drained before the target moved".to_string(),
            }],
            timestamp: chrono::Utc::now(),
            duration_ms: None,
        });
        app.flush_turn_end();
        assert_eq!(worker.join(), 0, "every save lands");
        let a = crate::session::load_with_meta_in(first, dir.path())
            .expect("the outgoing session's file");
        assert_eq!(
            (a.tokens.cumulative_input, a.tokens.cumulative_output),
            (7, 3),
            "A's rows carry A's own totals, never the resumed session's"
        );
    }

    #[test]
    fn the_opening_publish_replays_the_permission_write_through() {
        // A rule remembered while the launch still has no session is
        // withheld — the directory must not appear before a prompt does
        // — and the publish that opens the session replays the
        // write-through with the pair as it then stands.
        let (saver, dir, id) = crate::tui::test_support::worker_saver();
        let (handle, worker) = TranscriptWorker::spawn(saver);
        let memory = dch_tui::PermissionMemory::default();
        let _restored = wire_permission_memory(&memory, &handle);
        let _gained = memory.remember_rules(&[dch_tui::PermissionRule::Tool {
            tool: "Bash".to_string(),
        }]);
        let file = dir.path().join(id.to_string()).join("permissions.json");
        assert!(
            !file.exists(),
            "nothing is written while no prompt opened the session"
        );
        let state = TuiObserverState::new();
        let mut app = TuiApp::from_observer_state(
            crate::tui::test_support::unreachable_config(),
            state.clone(),
        );
        install_turn_end_hook(&mut app, &state, handle, &memory);
        app.seed_messages(vec![dch_tui::TuiMessage::User {
            text: "the first question".to_string(),
            timestamp: chrono::Utc::now(),
            steered: false,
            unsent: false,
        }]);
        app.flush_turn_end();
        worker.join();
        assert!(
            file.is_file(),
            "the opening publish replays the write-through"
        );
        assert_eq!(
            crate::tui::test_support::saved_messages(dir.path(), id).len(),
            1,
            "and the snapshot that opened the session is its first record"
        );
    }

    #[test]
    fn the_exit_command_names_the_session_the_last_save_wrote() {
        // The exit line's id follows the save target: a `/clear`
        // rotation and a `/resume` retarget both swap the cell, and the
        // command a user copies at exit must name the session those
        // saves went to — never the one the session started under.
        let dir = tempfile::tempdir().expect("sessions tempdir");
        let first = uuid::Uuid::new_v4();
        let saver = Arc::new(crate::session::SessionSaver::with_base_dir(
            first,
            "m".to_string(),
            dir.path().to_path_buf(),
        ));
        let (handle, worker) = TranscriptWorker::spawn(Arc::clone(&saver));
        let exit_reads = || {
            handle
                .saver
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .session_id()
        };
        assert_eq!(
            exit_reads(),
            first,
            "before any move, the opening id stands"
        );
        let rotated = handle.rotate("m", crate::session::SessionTokens::default());
        worker.join();
        assert_eq!(
            exit_reads().to_string(),
            rotated,
            "a cleared session's exit names the fresh id"
        );
        let adopted = uuid::Uuid::new_v4();
        handle.retarget(
            adopted,
            "m",
            None,
            None,
            AdoptedState {
                overlay: dch_config::SessionOverlay::new(),
                history: Vec::new(),
                adopted_at: chrono::Utc::now(),
                tokens: crate::session::SessionTokens::default(),
                refused: Vec::new(),
                standing: None,
                superseded: false,
                read_through: 0,
            },
        );
        assert_eq!(
            exit_reads(),
            adopted,
            "a resumed session's exit names the adopted id"
        );
    }

    #[test]
    fn the_machine_snapshot_stamps_now_and_carries_the_pair() {
        // The save's machine half travels with the count it was read
        // at and a stamp taken at publication — the pair rule the next
        // resume compares on. The saver stays off the snapshot: the
        // snapshot publishes, it does not retarget the writer.
        let messages = std::sync::Arc::new(Vec::new());
        let before = chrono::Utc::now();
        let snapshot = machine_snapshot(std::sync::Arc::clone(&messages), 7);
        let after = chrono::Utc::now();
        assert_eq!(
            snapshot.compactions, 7,
            "the snapshot carries the count it was read at"
        );
        assert!(
            snapshot.saved_at >= before && snapshot.saved_at <= after,
            "the stamp is taken at publication, between the two reads of the clock"
        );
        assert!(
            snapshot.saver.is_none(),
            "the snapshot publishes; it never retargets the writer"
        );
        assert!(
            std::sync::Arc::ptr_eq(&snapshot.messages, &messages),
            "the history rides the caller's own allocation, not a copy"
        );
    }

    #[test]
    fn the_store_publishes_the_adopted_history_verbatim() {
        // Whatever the caller adopted is exactly what the shared cell
        // hands the display and the driver — the store filters nothing
        // on the way in.
        let (_observer, state) = TuiObserverState::new().into_observer();
        let adopted = std::sync::Arc::new(Vec::new());
        store_machine_history(&state, None, &adopted);
        let cell = state
            .machine_history
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
            .expect("the publish lands");
        assert!(
            std::sync::Arc::ptr_eq(&cell.messages, &adopted),
            "the shared cell hands back exactly the history adopted — no copy, no filter"
        );
    }

    #[test]
    fn the_token_counters_continue_from_the_file_s_figures() {
        // Both resume paths drive this one set: the cumulative totals,
        // the last turn's input, and the context figure — so the bar
        // and /cost read the resumed conversation's numbers from the
        // first frame.
        let (_observer, state) = TuiObserverState::new().into_observer();
        seed_token_counters(
            &state,
            None,
            crate::session::SessionTokens {
                cumulative_input: 11,
                cumulative_output: 7,
                last_input_tokens: 5,
                context_tokens: 9,
            },
        );
        let tokens = state
            .tokens
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        assert_eq!(
            tokens.cumulative_input, 11,
            "the cumulative input continues from the file's figure"
        );
        assert_eq!(
            tokens.cumulative_output, 7,
            "the cumulative output continues from the file's figure"
        );
        assert_eq!(
            tokens.input, 5,
            "the last turn's input reads the file's figure"
        );
        assert_eq!(
            tokens.context_tokens, 9,
            "the context figure reads the file's figure"
        );
    }

    #[test]
    fn the_counters_and_their_owner_are_read_as_one_fact() {
        // A resume or a rotation re-seeds the counters on another thread
        // while a completion hook reads them. The hook's ownership check and
        // the totals it publishes must come from the same hold of the
        // counters' lock: read loosely, a reseed landing between the two
        // would pass one session's name with the other session's figures,
        // and `send_pair_as` would save them under it.
        let (_observer, state) = TuiObserverState::new().into_observer();
        let first = uuid::Uuid::new_v4();
        let second = uuid::Uuid::new_v4();
        let theirs = crate::session::SessionTokens {
            cumulative_input: 1,
            cumulative_output: 2,
            last_input_tokens: 3,
            context_tokens: 4,
        };
        let mine = crate::session::SessionTokens {
            cumulative_input: 10,
            cumulative_output: 20,
            last_input_tokens: 30,
            context_tokens: 40,
        };
        let seeding = std::thread::spawn({
            let state = state.clone();
            move || {
                for turn in 0..40_000_u32 {
                    if turn % 2 == 0 {
                        seed_token_counters(&state, Some(first), theirs);
                    } else {
                        seed_token_counters(&state, Some(second), mine);
                    }
                }
            }
        });
        for _ in 0..40_000_u32 {
            let (owned, tokens) = token_snapshot_owned(&state.tokens, &state.token_session);
            match owned {
                None => assert_eq!(
                    tokens,
                    crate::session::SessionTokens::default(),
                    "no owner yet: the launch's zeroes"
                ),
                Some(named) if named == first => assert_eq!(
                    tokens, theirs,
                    "the first session's name carries the first session's figures"
                ),
                Some(named) if named == second => assert_eq!(
                    tokens, mine,
                    "the second session's name carries the second session's figures"
                ),
                Some(named) => panic!("an owner no seed gave: {named}"),
            }
        }
        seeding.join().expect("the reseeding thread finishes");
    }

    #[test]
    fn a_launch_seeds_both_recall_holders_with_the_resumed_session_s_own_prompts() {
        // Both holders take the same list before anything is typed: Up
        // recalls the resumed session's newest prompt, and the cell the
        // save lane stamps holds the whole list — never a run's first
        // prompts standing in for the session's history. A fresh launch
        // seeds neither with anything.
        let mut app = TuiApp::new(dch_config::DchConfig::default());
        let cell = dch_tui::input::ComposerHistory::new();
        seed_resumed_recall(
            &ResumeControl::Fresh {
                session_id: None,
                warn: None,
            },
            &cell,
            &mut app,
        );
        assert!(
            cell.snapshot().is_empty(),
            "a fresh launch carries no recall"
        );
        let outcome = crate::resume::ResumeOutcome {
            session_id: uuid::Uuid::new_v4(),
            model: "model-a".into(),
            messages: Vec::new(),
            tokens: crate::session::SessionTokens::default(),
            machine: None,
            machine_compactions: 0,
            title: None,
            naming_subject: None,
            permission_mode: None,
            overlay: dch_config::SessionOverlay::new(),
            history: vec!["first".to_string(), "second".to_string()],
            defaults_hash: None,
            saved_at: chrono::Utc::now(),
        };
        seed_resumed_recall(&ResumeControl::Resumed(Box::new(outcome)), &cell, &mut app);
        assert_eq!(
            cell.snapshot(),
            vec!["first".to_string(), "second".to_string()],
            "the cell carries the session's own prompts, oldest first"
        );
        assert!(
            app.handle_event(&crossterm::event::Event::Key(
                crossterm::event::KeyEvent::new(
                    crossterm::event::KeyCode::Up,
                    crossterm::event::KeyModifiers::NONE,
                )
            )),
            "Up is taken as a recall"
        );
        assert_eq!(
            app.input(),
            "second",
            "and Up recalls the newest of the session's own prompts"
        );
    }

    #[test]
    fn only_a_resumed_control_carries_a_launch_history() {
        // A fresh start mounts no history by definition; a resumed
        // control's own machine record is what the shared build rides.
        assert!(
            resume_history_for_launch(
                &ResumeControl::Fresh {
                    session_id: None,
                    warn: None,
                },
                false,
            )
            .is_none(),
            "a fresh start mounts no history"
        );
        let outcome = crate::resume::ResumeOutcome {
            session_id: uuid::Uuid::new_v4(),
            model: "model-a".into(),
            messages: Vec::new(),
            tokens: crate::session::SessionTokens::default(),
            machine: Some(Vec::new()),
            machine_compactions: 0,
            title: None,
            naming_subject: None,
            permission_mode: None,
            overlay: dch_config::SessionOverlay::new(),
            history: Vec::new(),
            defaults_hash: None,
            saved_at: chrono::Utc::now(),
        };
        let history = resume_history_for_launch(&ResumeControl::Resumed(Box::new(outcome)), false);
        assert!(
            history.is_some_and(|history| history.is_empty()),
            "a resumed control mounts its own machine record, whatever it holds"
        );
    }

    #[test]
    fn a_flag_named_mode_writes_over_the_resumed_file_s_own_entry() {
        // The launch's rule, mid-session: a flag named at launch is the
        // process's standing override, so the adopted layer says the
        // mode the loop runs rather than the entry the file carried.
        let mut overlay = dch_config::SessionOverlay::new();
        overlay.set(
            "runner.permission_mode",
            toml::Value::String(dch_config::PermissionMode::Interactive.as_str().to_string()),
        );
        adopt_resumed_permission_mode(&mut overlay, Some(dch_config::PermissionMode::ReadOnly));
        assert_eq!(
            overlay
                .get("runner.permission_mode")
                .and_then(toml::Value::as_str),
            Some(dch_config::PermissionMode::ReadOnly.as_str()),
            "the flag's mode replaces the file's entry"
        );
    }

    #[test]
    fn without_a_flag_the_adopted_layer_stands_as_it_was_adopted() {
        // No flag: the layer is `resumed_run_config`'s. One that
        // inherits stays absent, and one the defaults refused stays
        // dropped — the recorded mode rides the saver's own field, not
        // a layer entry written back over the refusal.
        let mut inherited = dch_config::SessionOverlay::new();
        adopt_resumed_permission_mode(&mut inherited, None);
        assert!(
            !inherited.contains("runner.permission_mode"),
            "an inherited layer gains no entry"
        );
        let mut own = dch_config::SessionOverlay::new();
        own.set(
            "runner.permission_mode",
            toml::Value::String(dch_config::PermissionMode::Auto.as_str().to_string()),
        );
        adopt_resumed_permission_mode(&mut own, None);
        assert_eq!(
            own.get("runner.permission_mode")
                .and_then(toml::Value::as_str),
            Some(dch_config::PermissionMode::Auto.as_str()),
            "the file's own entry stands"
        );
    }

    #[test]
    fn the_resumed_update_carries_the_file_whole() {
        // The display re-seeds from this one update: the id the target
        // moved onto, the transcript, the continued figures, and the
        // standing mode — all mapped as the file reads them.
        let target = uuid::Uuid::new_v4();
        let outcome = crate::resume::ResumeOutcome {
            session_id: target,
            model: "model-a".into(),
            messages: Vec::new(),
            tokens: crate::session::SessionTokens {
                cumulative_input: 3,
                cumulative_output: 4,
                last_input_tokens: 5,
                context_tokens: 6,
            },
            machine: None,
            machine_compactions: 0,
            title: None,
            naming_subject: None,
            permission_mode: None,
            overlay: dch_config::SessionOverlay::new(),
            history: Vec::new(),
            defaults_hash: None,
            saved_at: chrono::Utc::now(),
        };
        let update = resumed_session_update(
            target,
            outcome,
            dch_config::PermissionMode::default(),
            dch_config::SessionOverlay::new(),
            Vec::new(),
            0,
        );
        match update {
            SessionUpdate::Resumed {
                id,
                transcript,
                tokens,
                permission_mode,
                ..
            } => {
                assert_eq!(
                    id,
                    target.to_string(),
                    "the update names the target it moved onto"
                );
                assert_eq!(
                    transcript,
                    Vec::new(),
                    "the transcript maps as the file reads it"
                );
                assert_eq!(
                    tokens.cumulative_input, 3,
                    "the cumulative input rides the file"
                );
                assert_eq!(
                    tokens.cumulative_output, 4,
                    "the cumulative output rides the file"
                );
                assert_eq!(tokens.last_input, 5, "the last turn's input rides the file");
                assert_eq!(
                    tokens.context_tokens, 6,
                    "the context figure rides the file"
                );
                assert_eq!(
                    permission_mode,
                    dch_config::PermissionMode::default(),
                    "the standing mode rides the file"
                );
            }
            _ => panic!("a resume posts exactly one update"),
        }
    }

    /// A file sink that lets the log's gated lines go as its finish runs: the close's own path, opening the gate the flush waits at.
    struct OpensTheLog {
        /// The sink the records go to.
        inner: dch_telemetry::FileSink,

        /// The log's gate, opened as the finish begins — once a flush is found standing at it.
        log: crate::telemetry::LogGate,
    }

    impl dch_telemetry::sink::Sink for OpensTheLog {
        fn name(&self) -> &'static str {
            self.inner.name()
        }
        fn accepts(&self, kind: dch_telemetry::Kind) -> bool {
            self.inner.accepts(kind)
        }
        fn write_batch(
            &mut self,
            records: &[dch_telemetry::Record],
        ) -> Result<(), dch_telemetry::sink::SinkError> {
            self.inner.write_batch(records)
        }
        fn flush(&mut self) -> Result<(), dch_telemetry::sink::SinkError> {
            self.inner.flush()
        }
        fn rekey(
            &mut self,
            session: Option<uuid::Uuid>,
        ) -> Result<(), dch_telemetry::sink::SinkError> {
            self.inner.rekey(session)
        }
        fn destination(&self, keyed: Option<uuid::Uuid>) -> Option<uuid::Uuid> {
            self.inner.destination(keyed)
        }
        fn finish(&mut self) -> Result<(), dch_telemetry::sink::SinkError> {
            self.inner.finish()
        }
        fn finish_within(
            &mut self,
            bound: std::time::Duration,
        ) -> Result<(), dch_telemetry::sink::SinkError> {
            self.log.open_once_a_flush_waits();
            self.inner.finish_within(bound)
        }
    }

    #[test]
    fn the_tui_force_hook_restores_the_terminal_then_closes_the_session() {
        // The restore goes first and the close second, proven by what the
        // restore sees: it records a probe through the handle it was given,
        // and the probe is queued before the close is stamped — `seq` is
        // assigned as a record is queued, so the probe's is the lower. The
        // file cannot tell: a forced close is written ahead of every record
        // not yet dispatched, by its own rule, so the probe follows the
        // close in the file. A close run first would stop the recorder
        // before the probe arrived, and a stopped recorder takes nothing.
        //
        // The log is flushed beside the close, and the flush is proven at
        // the hook itself, where the forced exit asks for it: four lines of
        // the install's log wait at a gate the sink's finish opens — the
        // close's own path — and by the time the hook returns they have
        // landed only if something waited for them. No line is delayed on
        // its way in: the gate is the whole of the proof, and a delay would
        // be a budget a hook that keeps its own may honestly miss. The
        // writer's thread is known to hold the first line before the hook
        // runs, and the flush is counted too, so a hook without it fails
        // on the count and the lines alike; the flush's own conduct —
        // bounded, and beside the close rather than before or after it — is
        // the install's pin.
        let dir = tempfile::tempdir().expect("a temp home");
        let mut file = dch_telemetry::config::FileSinkOptions::new("tui-force".to_string());
        file.dir = Some(dir.path().join("telemetry"));
        let sink = dch_telemetry::FileSink::new(&file, dir.path()).expect("the file sink opens");
        let options = dch_telemetry::TelemetryOptions {
            policy: dch_telemetry::ContentPolicy::with_default_capture(dch_telemetry::Detail::Full),
            flush_ms: 60_000,
            snapshot_secs: 0,
            ..dch_telemetry::TelemetryOptions::defaults()
        };
        let install = Arc::new(crate::telemetry::TracingInstall::detached(true, None));
        let log = install.gate_log(4);
        let (handle, _join) = dch_telemetry::Recorder::spawn(
            options,
            vec![Box::new(OpensTheLog {
                inner: sink,
                log: log.clone(),
            })],
            None,
        );
        assert!(
            log.held(),
            "the writer's thread holds its first line at the gate before the hook runs"
        );
        let probe = handle.clone();
        let hook = forced_exit_hook(
            move || {
                let _taken = probe.record(dch_telemetry::Parts {
                    kind: dch_telemetry::Kind::ToolCall,
                    turn: None,
                    call_id: None,
                    span: None,
                    data: serde_json::json!({}),
                });
            },
            handle,
            Arc::clone(&install),
        );
        hook();
        assert_eq!(
            install.log_flushes(),
            1,
            "the forced exit's hook flushes the log beside the close"
        );
        assert!(
            log.flush_seen(),
            "the close found the flush standing at the gate before it opened it: a hook that flushes whole and then closes finds none, and one that closes first finds none either"
        );
        assert_eq!(
            log.written(),
            4,
            "and the lines landed before the hook returned: the close opened their gate under the flush waiting at it, and only a flush that waited for them has them there — without it the writer's thread is still at the gate"
        );
        let path = dir
            .path()
            .join("telemetry")
            .join("pending")
            .join("tui-force")
            .join("events.jsonl");
        let text = std::fs::read_to_string(&path).expect("the staged file reads");
        let records: Vec<serde_json::Value> = text
            .lines()
            .map(|line| serde_json::from_str(line).expect("a record per line"))
            .collect();
        let probe = records
            .iter()
            .find(|record| record["kind"] == serde_json::json!("tool.call"))
            .expect("the probe the restore recorded landed");
        let close = records
            .iter()
            .find(|record| record["kind"] == serde_json::json!("session.close"))
            .expect("the close landed");
        assert!(
            probe["seq"].as_u64().expect("a seq") < close["seq"].as_u64().expect("a seq"),
            "the probe was queued before the close was stamped, so the restore ran first: {records:?}"
        );
        assert_eq!(
            close["data"]["exit"],
            serde_json::json!("forced"),
            "and the close says forced: {close:?}"
        );
    }
}

/// Say the notices the display's lane was handed, on the terminal line.
///
/// For the startup whose display never stands: the lane had opened onto
/// the session channel, and nothing will drain it. The terminal is the
/// operator's again, so the lines go there, before the terminal's error.
fn say_queued_notices(queued: &[String]) {
    for notice in queued {
        crate::signals::report(&format!("dch: {notice}"));
    }
}

#[cfg(all(test, unix))]
mod notice_tests {
    use super::say_queued_notices;

    #[test]
    fn the_notices_the_lane_was_handed_are_said_on_the_terminal_when_the_display_never_stands() {
        // Two recorder notices reached the display's lane before the
        // terminal failed to open: said on the terminal line, each once,
        // oldest first — not lost with the channel nobody drained.
        let dir = tempfile::tempdir().expect("a tempdir");
        let said = dir.path().join("stderr");
        let stderr = crate::telemetry::test_support::stderr_to(&said);
        say_queued_notices(&[
            "the http sink was taken out".to_owned(),
            "disk gone".to_owned(),
        ]);
        drop(stderr);
        let text = std::fs::read_to_string(&said).expect("the terminal line's file");
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(
            lines,
            vec!["dch: the http sink was taken out", "dch: disk gone"],
            "each notice, in order, on the terminal"
        );
    }

    #[tokio::test]
    async fn the_skill_flag_names_check_at_launch_and_render_for_the_first_turn() {
        use super::{render_requested_skills, validate_requested_skills};
        let dir = tempfile::tempdir().expect("workdir");
        for (name, extra) in [("pdf", ""), ("secret", "user-invocable: false\n")] {
            std::fs::create_dir_all(dir.path().join(".agents/skills").join(name)).expect("mkdirs");
            std::fs::write(
                dir.path()
                    .join(".agents/skills")
                    .join(name)
                    .join("SKILL.md"),
                format!(
                    "---\nname: {name}\ndescription: d.\n{extra}---\n# {name}\n\nBody at ${{CLAUDE_SESSION_ID}}.\n"
                ),
            )
            .expect("write the skill");
        }
        let runner =
            dch_loop::Runner::builder(&crate::tui::test_support::unreachable_config(), dir.path())
                .build()
                .await
                .expect("constructs offline");
        assert!(
            validate_requested_skills(&runner, &[]).is_ok(),
            "no flag, nothing to check"
        );
        assert!(
            validate_requested_skills(&runner, &["pdf".to_owned(), "pdf".to_owned()]).is_ok(),
            "each flag name is one the user may run"
        );
        let prefix = render_requested_skills(&runner, &["pdf".to_owned(), "pdf".to_owned()])
            .expect("renders");
        assert_eq!(
            prefix.matches("<skill_content name=\"pdf\">").count(),
            2,
            "each flag renders once, joined with a blank line: {prefix}"
        );
        assert!(
            prefix.contains("Body at ") && prefix.ends_with("</skill_resources>"),
            "{prefix}"
        );
        assert!(
            prefix.contains(&format!("Body at {}.", runner.session_id())),
            "the placeholders fill from the runner whose turn the preload precedes: {prefix}"
        );

        let unknown = validate_requested_skills(&runner, &["nope".to_owned()])
            .expect_err("an unknown name ends the launch");
        assert!(
            unknown.contains("--skill \"nope\"")
                && unknown.contains("the names available are: pdf"),
            "{unknown}"
        );
        let model_only = validate_requested_skills(&runner, &["secret".to_owned()])
            .expect_err("a model-only name ends the launch");
        assert!(
            model_only.contains("\"secret\"") && model_only.contains("names available are: pdf"),
            "the listing offers only what the user may run: {model_only}"
        );
        let gone = render_requested_skills(&runner, &["nope".to_owned()])
            .expect_err("a name the runner cannot run does not render");
        assert!(
            gone.contains("--skill \"nope\"") && gone.contains("names available are: pdf"),
            "the render refuses by the same rule the launch check holds: {gone}"
        );
    }

    #[tokio::test]
    async fn adopting_a_resumed_runner_publishes_its_skill_rows() {
        use super::adopt_resumed_runner;
        use crate::tui::driver::{DriverContext, RunOverrides};
        use dch_tui::SessionUpdate;
        use std::sync::Arc;
        use tokio::sync::mpsc;
        let workdir = tempfile::tempdir().expect("workdir");
        std::fs::create_dir_all(workdir.path().join(".agents/skills/zeta")).expect("mkdirs");
        std::fs::write(
            workdir.path().join(".agents/skills/zeta/SKILL.md"),
            "---\nname: zeta\ndescription: d.\n---\n# Z\n",
        )
        .expect("write the skill");
        let config = crate::tui::test_support::unreachable_config();
        let (_, state) = dch_tui::TuiObserverState::new().into_observer();
        let context = DriverContext {
            settled_mode: config.runner.permission_mode,
            config: config.clone(),
            defaults: Arc::new(config.clone()),
            defaults_hash: None,
            overlay: dch_config::SessionOverlay::new(),
            flags: Arc::new(dch_config::SessionOverlay::new()),
            workdir: workdir.path().to_path_buf(),
            sessions_root: workdir.path().to_path_buf(),
            state,
            shutting_down: crate::tui::test_support::shutdown_flag(false),
            lanes: crate::tui::permissions_bridge::InteractiveLanes::detached(),
            overrides: RunOverrides {
                permission_named: false,
            },
        };
        let (session_tx, mut session_rx) = mpsc::unbounded_channel();
        let adopted = adopt_resumed_runner(
            &context,
            &config,
            &[],
            "board",
            uuid::Uuid::new_v4(),
            &session_tx,
        )
        .await;
        assert!(adopted.is_some(), "the resumed runner was built");
        let mut rows = None;
        while let Ok(update) = session_rx.try_recv() {
            if let SessionUpdate::Skills { notice } = update {
                rows = Some(
                    notice
                        .rows
                        .iter()
                        .map(|row| row.name.clone())
                        .collect::<Vec<_>>(),
                );
            }
        }
        assert_eq!(
            rows,
            Some(vec!["zeta".to_owned()]),
            "the adopted runner's rows are handed to the display"
        );
    }
}
