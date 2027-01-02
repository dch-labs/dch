//! Session command dispatch and the identity moves: applying a
//! command against the driver's loop at rest, then the moves
//! that swap the session itself — clears, resumes, and the
//! rewind a refused move earns.

use std::sync::Arc;
use std::sync::atomic::Ordering;

use dch_tui::SessionCommand;
use dch_tui::SessionUpdate;
use tokio::sync::mpsc;

use super::driver::DriverContext;
use super::permissions_bridge::{
    LoopGuidance, fail_permissions_restore_closed, reseed_config_rules_cell,
    reseed_config_rules_cell_tightened,
};
use super::rebuilds::{
    AdoptedDefaults, ModeMove, OverlaySnapshot, apply_manual_compaction, apply_reconfigure,
    move_mode, switch_model, switch_provider,
};
use super::session::{assemble_runner_builder, resume_into_session, seed_token_counters};
use super::transcript::{TranscriptHandle, snapshot_tokens};

/// Rebuild the runner under the fresh session's own id.
///
/// A landed clear rotates the transcript onto a fresh identity and
/// rewinds the engine's history to nothing; this rebuild seats a new
/// loop under the rotated id, so the native routes file the runs after
/// the clear under the session they belong to, at once and not at the
/// next rebuild. The history is empty here, and no retirement latch is
/// owed — a cleared session carries no finished plan. The rebuilt
/// runner discovered skills afresh, so its rows are handed to the
/// display as every other rebuild hands its own: `/skills` and `/skill`
/// resolve against the runner that runs, not the one the clear
/// replaced. `running` is the configuration the engine still in place
/// was built on: a rebuild that cannot stand leaves that runner running
/// and hands its configuration back to the context — the two travel
/// together, so a later `/mode` clones what the loop runs rather than
/// the configuration it refused.
async fn rebuild_engine_under_the_fresh_id(
    runner: &mut dch_loop::Runner,
    transcript: &TranscriptHandle,
    session_tx: &mpsc::UnboundedSender<SessionUpdate>,
    context: &mut DriverContext,
    running: dch_config::DchConfig,
) {
    let history = runner.committed_history();
    let observer = context.state.clone().into_observer().0;
    let new_runner = assemble_runner_builder(
        &context.config,
        &context.workdir,
        observer,
        &context.state,
        &context.lanes,
        &context.shutting_down,
        Some(transcript.current_session_id()),
    )
    .with_history(history)
    .build()
    .await;
    match new_runner {
        Ok(built) => {
            context.lanes.attach(&built);
            let window = built.context_window();
            context.state.context_window.store(window, Ordering::SeqCst);
            *runner = built;
            super::rebuilds::refresh_skills_rows(session_tx, runner);
            context.state.adopt_runner_handles(
                runner.cancel_signal(),
                Some(Arc::new(LoopGuidance {
                    steering: runner.steering(),
                })),
            );
            transcript.relabel_model(&context.config.api.model);
        }
        Err(err) => {
            super::rebuilds::commit_running_config(context, transcript, running);
            super::rebuilds::publish_running_config(session_tx, context);
            post_session_notice(
                session_tx,
                format!(
                    "the loop kept its engine: the rebuild failed ({err}) — the session was \
                     cleared, and the loop runs on the configuration it was built on"
                ),
            );
        }
    }
}

/// Render a `/skill` invocation into the turn it runs.
///
/// The one place a `LoadSkill` command becomes text. The name and the
/// invocation flag are checked against the runner's own index — the index
/// the loop is running on, not the display's rows, which a rebuild's
/// refreshed rows may not have reached when the user keyed the command — so
/// a skill that became model-only since the display offered it is refused
/// here, before any file is read. The body itself is rendered through
/// [`dch_tools::skills::load_skill`], the one substitution implementation the
/// `Skill` tool uses, with the session's id and the runner's working
/// directory.
///
/// # Errors
///
/// The refusal's text: a name the session does not hold, a skill the user
/// may not invoke, or a file that cannot be read or rendered.
pub(crate) fn render_skill_turn(
    runner: &dch_loop::Runner,
    name: &str,
    args: Option<&str>,
) -> Result<String, String> {
    if let Some(skill) = runner.skills().get(name)
        && !skill.user_invocable
    {
        return Err(format!(
            "skill {name:?} is not user-invocable; the model loads it on a match"
        ));
    }
    let session_id = runner.session_id().to_string();
    let cwd = runner.context().cwd.display().to_string();
    dch_tools::skills::load_skill(
        runner.skills(),
        name,
        args,
        dch_tools::skills::ActivationContext {
            cwd: &cwd,
            session_id: &session_id,
        },
        runner.skill_options(),
    )
    .map_err(|err| err.to_string())
}

/// Carry out one session command on the driver's loop, at rest.
///
/// Every command's effect lands on the runner or the session state the
/// driver owns. `Model` rebuilds the loop on the selected entry — a
/// switch is not a rename, because every setting the entry selects
/// (the context window above all) belongs to the engine; `Clear` rewinds
/// the committed history to empty and moves the save target to a fresh
/// session; a cross-provider `SwitchProvider` and a `Resume` rebuild the
/// runner on new settings or a restored history, carrying the
/// conversation. The context's config is the session's live truth — an
/// accepted switch updates it here, always by selecting onto the
/// layered base so no switch accretes the previous one's leftovers,
/// and every later rebuild builds on what the loop actually runs — and
/// an outcome the display cannot see for itself travels back over the
/// session channel: the applied model, the fresh or adopted id, the
/// loaded transcript, or a notice saying a refusal or failure kept
/// things as they were. A `LoadSkill` reaching this lane is answered
/// with a notice saying so: the submission loop renders a `/skill`
/// invocation as a turn before any command gets here, and no turn can
/// start from a between-turns act.
pub(crate) async fn apply_session_command(
    runner: &mut dch_loop::Runner,
    transcript: &TranscriptHandle,
    session_tx: &mpsc::UnboundedSender<SessionUpdate>,
    command: SessionCommand,
    context: &mut DriverContext,
) -> bool {
    match command {
        SessionCommand::Model { name } => {
            Box::pin(switch_model(runner, transcript, session_tx, context, name)).await;
            false
        }

        SessionCommand::Mode {
            mode,
            stated,
            generation,
            defaults,
            defaults_hash,
            defaults_written,
            deferred,
        } => {
            Box::pin(move_mode(
                runner,
                transcript,
                session_tx,
                context,
                ModeMove {
                    mode,
                    stated,
                    generation,
                    defaults,
                    defaults_hash,
                    written: defaults_written,
                    deferred,
                },
            ))
            .await;
            false
        }
        SessionCommand::Clear => {
            let rotated =
                land_session_clear(runner.rewind_history_to(0), transcript, session_tx, context)
                    .await;
            let landed = rotated.is_some();
            if let Some(running) = rotated {
                rebuild_engine_under_the_fresh_id(runner, transcript, session_tx, context, running)
                    .await;
            }
            landed
        }
        SessionCommand::SwitchProvider { model, api_type } => {
            Box::pin(switch_provider(
                runner, transcript, session_tx, context, model, api_type,
            ))
            .await;
            false
        }
        SessionCommand::Resume { id } => {
            Box::pin(resume_into_session(
                runner, transcript, session_tx, context, id,
            ))
            .await
        }
        SessionCommand::LoadSkill { name, .. } => {
            post_session_notice(
                session_tx,
                format!(
                    "skill {name:?} was not run: a /skill invocation runs as a turn, which only the submission loop starts"
                ),
            );
            false
        }
        SessionCommand::ListSessions => {
            match crate::session::list_sessions_in(&context.sessions_root) {
                Ok(summaries) => {
                    let rows: Vec<dch_tui::queue::SessionPick> = summaries
                        .into_iter()
                        .map(|summary| dch_tui::queue::SessionPick {
                            id: summary.id.to_string(),
                            model: summary.model,
                            saved_at: summary.last_activity,
                            prompts: summary.user_message_count,
                            title: summary.title,
                            workdir: summary.workdir,
                        })
                        .collect();
                    if session_tx
                        .send(SessionUpdate::SessionCatalog { rows })
                        .is_err()
                    {
                        tracing::warn!("session catalog listed but the display is gone");
                    }
                }
                Err(err) => post_session_notice(
                    session_tx,
                    format!("the saved sessions could not be read ({err})"),
                ),
            }
            false
        }
        SessionCommand::Compact { compactions } => {
            apply_manual_compaction(runner, transcript, session_tx, context, compactions).await;
            false
        }
        SessionCommand::Reconfigure {
            overlay,
            defaults,
            defaults_hash,
            defaults_written,
            rebuild,
            generation,
        } => {
            Box::pin(apply_reconfigure(
                runner,
                transcript,
                session_tx,
                context,
                OverlaySnapshot {
                    overlay,
                    generation,
                },
                defaults
                    .zip(defaults_hash)
                    .map(|(config, hash)| AdoptedDefaults {
                        config,
                        hash,
                        written: defaults_written,
                    }),
                rebuild,
            ))
            .await;
            false
        }
    }
}

/// Post one driver notice, or drop it with a warn when the display is gone.
///
/// The notice lane's single throat: every refusal, failure, and result
/// the driver owes the user reads the same way, and a display that has
/// already left is a warn rather than an error — carrying the notice's
/// text, so the log at least holds what the operator did not see.
pub(crate) fn post_session_notice(session_tx: &mpsc::UnboundedSender<SessionUpdate>, text: String) {
    if let Err(mpsc::error::SendError(SessionUpdate::Notice { text })) =
        session_tx.send(SessionUpdate::Notice { text })
    {
        // The display is gone, so the terminal is the operator's again:
        // said there, whatever the log level — a warning alone reached no
        // one under quiet logging, and a sink's failure went unheard.
        crate::signals::report(&format!("dch: {text}"));
        tracing::warn!(notice = %text, "a session notice went to the terminal, the display gone");
    }
}

/// Adopt a resumed session's remembered permissions, failing damage
/// closed.
///
/// The load's verdict drives everything here: a fresh or restored
/// sibling adopts its lists wholesale, and a damaged one adopts
/// nothing *and* moves both levers of the fallback — the shared cell
/// to the asking posture where the session would run `auto`, and the
/// config-rules cell onto its tightening half, because a configured
/// allow would otherwise cover the ask. A healthy verdict moves the
/// same cell the other way: the adoption replaces the memory
/// wholesale — verdict included — so the cell re-seeds from the
/// configuration's own join, and a damage posture an earlier resume
/// armed cannot outlive the verdict that keyed it. Returns the mode
/// the resumed display should publish beside the damage verdict, so
/// the caller can retain the enforced mode and say the damage aloud:
/// with damage standing, that is the mode the cell enforces after
/// the fallback — the asking posture when the fallback moved an
/// auto cell, the cell's own held mode when it already asks — never
/// a standing mode the gate no longer runs.
pub(crate) fn adopt_resumed_permissions(
    transcript: &TranscriptHandle,
    context: &mut DriverContext,
    standing_mode: dch_config::PermissionMode,
) -> (dch_config::PermissionMode, bool) {
    let restored = transcript
        .saver
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .load_permissions();
    let damage_stands = restored.damage_stands();
    let (allow, deny) = restored.into_lists();
    let _adoption = context
        .lanes
        .adoption_guard
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    context.lanes.memory.adopt(allow, deny, damage_stands);
    let enforced_mode = if !damage_stands {
        standing_mode
    } else if fail_permissions_restore_closed(&context.lanes.mode_cell) {
        dch_config::PermissionMode::Interactive
    } else {
        *context
            .lanes
            .mode_cell
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    };
    let mut selection = context
        .lanes
        .preset_cell
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    selection.clone_from(&context.config.permissions.preset);
    if damage_stands {
        reseed_config_rules_cell_tightened(
            &context.lanes.config_rules_cell,
            &context.config,
            selection.as_deref(),
        );
    } else {
        reseed_config_rules_cell(
            &context.lanes.config_rules_cell,
            &context.config,
            selection.as_deref(),
        );
    }
    (enforced_mode, damage_stands)
}

/// Whether a `/clear` may rotate onto a fresh session, given the
/// rewind's verdict.
///
/// The one gate the clear path turns on: only a rewind that emptied
/// the loop's history earns the fresh identity, so a refused rewind
/// leaves the ended session standing — same id, same file — and the
/// caller says so to the display instead of publishing a swap that
/// never happened.
fn rewind_earned_fresh_session<E>(rewind: &Result<usize, E>) -> bool {
    rewind.is_ok()
}

/// Apply one `/clear` verdict: rotate and publish on an emptied
/// history, say the refusal aloud on an error.
///
/// The caller-side half of [`rewind_earned_fresh_session`]'s gate, kept
/// as its own step so the wiring is testable beside the verdict: an
/// emptied history rotates the save target and publishes the fresh id;
/// a refused rewind rotates nothing, publishes nothing, and names the
/// failure on the notice lane so the ended session — same id, same
/// file — visibly stands. A rewind that merely had nothing to remove
/// still emptied the history and still earns the rotation. The
/// rotation is also the damage posture's end: the fresh adoption
/// clears the verdict, and the config-rules cell re-seeds from the
/// configuration's own join beside it, so the ended session's
/// fail-closed posture cannot withdraw the config's allows from the
/// fresh one. The rotation also retires the launch permission
/// statement: the flag named the ended session's mode, so a later
/// resume adopts the resumed file's own standing instead of
/// re-reading the cleared default as an override — a refused rewind
/// keeps the statement, the still-open session still runs under it.
/// The token counters move with the target: the ended session's final
/// usage is filed beside its retired saver for a completion that drains
/// late, and the shared counters start the fresh session at zero under
/// its own name, so neither session's file carries the other's totals.
///
/// # Returns
///
/// The configuration the engine still in place was built on, once the
/// rotation landed — the caller's rebuild hands it back should the new
/// loop fail to stand — or `None` when nothing rotated.
async fn land_session_clear<E: std::fmt::Display>(
    rewind: Result<usize, E>,
    transcript: &TranscriptHandle,
    session_tx: &mpsc::UnboundedSender<SessionUpdate>,
    context: &mut DriverContext,
) -> Option<dch_config::DchConfig> {
    let rotated = rewind_earned_fresh_session(&rewind);
    if rotated {
        let mut running = context.config.clone();
        transcript.reap_naming().await;
        let _adoption = context
            .lanes
            .adoption_guard
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let final_usage = snapshot_tokens(&context.state.tokens);
        let id = transcript.rotate(&context.config.api.model, final_usage);
        *context
            .state
            .machine_history
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
        if let Ok(telemetry_id) = uuid::Uuid::parse_str(&id) {
            context
                .lanes
                .telemetry
                .set_session_override(Some(telemetry_id));
            context.state.note_adoption(telemetry_id);
            seed_token_counters(
                &context.state,
                Some(telemetry_id),
                crate::session::SessionTokens::default(),
            );
        }
        let live_preset = context.overlay.get("permissions.preset").cloned();
        context.overlay = dch_config::SessionOverlay::new();
        if let Some(selection) = live_preset.clone() {
            context.overlay.set("permissions.preset", selection);
        }
        context
            .state
            .overlay_generation
            .fetch_add(1, Ordering::SeqCst);
        context.overrides.permission_named = false;
        let fresh = match crate::headless::resolve(
            &context.defaults,
            &context.overlay,
            &context.flags,
        ) {
            Ok(fresh) => fresh,
            Err(err) => {
                if live_preset.is_some() {
                    context.overlay = dch_config::SessionOverlay::new();
                    post_session_notice(
                        session_tx,
                        format!(
                            "the preset selection could not carry into the fresh session ({err}); \
                             it was dropped"
                        ),
                    );
                }
                crate::headless::resolve(&context.defaults, &context.overlay, &context.flags)
                    .unwrap_or_else(|_| {
                        post_session_notice(
                            session_tx,
                            "the fresh session's configuration did not resolve; it keeps the \
                             ended session's"
                                .to_string(),
                        );
                        let mut kept = context.config.clone();
                        kept.runner.permission_mode = context.defaults.runner.permission_mode;
                        kept
                    })
            }
        };
        if fresh.security.redact_secrets != context.config.security.redact_secrets {
            crate::telemetry::refresh_redaction(
                &context.lanes.telemetry,
                fresh.security.redact_secrets,
            );
            transcript.refresh_recall_redaction(fresh.security.redact_secrets);
        }
        context.config = fresh;
        let default = context.config.runner.permission_mode;
        context.settled_mode = default;
        running.runner.permission_mode = default;
        *context
            .lanes
            .mode_cell
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = default;
        transcript.set_overlay(context.overlay.clone());
        context.lanes.memory.adopt(Vec::new(), Vec::new(), false);
        let selection = context.config.permissions.preset.clone();
        {
            let mut cell = context
                .lanes
                .preset_cell
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            selection.clone_into(&mut *cell);
        }
        reseed_config_rules_cell(
            &context.lanes.config_rules_cell,
            &context.config,
            selection.as_deref(),
        );
        if session_tx
            .send(SessionUpdate::SessionId {
                id,
                cleared: true,
                generation: context.state.overlay_generation.load(Ordering::SeqCst),
            })
            .is_err()
        {
            tracing::warn!("session cleared but the display is gone");
        }
        if session_tx
            .send(SessionUpdate::PermissionMode { mode: default })
            .is_err()
        {
            tracing::warn!("session cleared but the display is gone");
        }
        return Some(running);
    } else if let Err(err) = rewind {
        if session_tx.send(SessionUpdate::ClearRefused).is_err() {
            tracing::warn!("the refused clear landed but the display is gone");
        }
        post_session_notice(
            session_tx,
            format!("the session could not be cleared — the loop kept its history ({err})"),
        );
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tui::driver::DriverContext;
    use crate::tui::driver::RunOverrides;
    use crate::tui::driver::run_driver_loop;
    use crate::tui::permissions_bridge::InteractiveLanes;
    use crate::tui::permissions_bridge::tighten_config_rules_cell;
    use crate::tui::test_support::*;
    use crate::tui::transcript::MachineSnapshot;
    use crate::tui::transcript::TranscriptWorker;
    use dch_tui::SessionCommand;
    use dch_tui::SessionUpdate;
    use dch_tui::Submission;
    use dch_tui::TuiObserverState;
    use std::sync::Arc;
    use std::sync::atomic::Ordering;
    use tokio::sync::mpsc;

    #[tokio::test]
    async fn a_clear_command_at_rest_publishes_a_fresh_session_id() {
        // The session lane's clear leg at rest: the driver empties the loop's
        // history and moves the save target to a new session through the
        // transcript handle, then publishes the new id so the bar shows the
        // conversation's replacement, not the ended one. The pin reads the
        // saver's identity before and after: the published id is the save
        // target the rotation opened, never the ended session's — an id
        // that is merely a valid uuid proves nothing, the old one is one
        // too.
        let runner = unreachable_runner().await;
        let dir = tempfile::tempdir().expect("sessions tempdir");
        let id = uuid::Uuid::new_v4();
        let saver = Arc::new(crate::session::SessionSaver::with_base_dir(
            id,
            "m".to_string(),
            dir.path().to_path_buf(),
        ));
        let (transcript, worker) = TranscriptWorker::spawn(Arc::clone(&saver));
        // The fresh session builds on the defaults' model, and its saver —
        // rotated under the ended session's — must come to say so.
        let fresh_defaults = || {
            let mut defaults = dch_config::DchConfig::default();
            defaults.api.model = "fresh-model".to_string();
            defaults
        };
        let (_, state) = TuiObserverState::new().into_observer();
        let (submit_tx, submit_rx) = mpsc::unbounded_channel();
        let (session_tx, mut session_rx) = mpsc::unbounded_channel();
        submit_tx
            .send(Submission::Command {
                command: SessionCommand::Clear,
            })
            .expect("driver channel open");
        drop(submit_tx);

        let driver = tokio::spawn(Box::pin(run_driver_loop(
            runner,
            submit_rx,
            DriverContext {
                settled_mode: dch_config::DchConfig::default().runner.permission_mode,
                config: dch_config::DchConfig::default(),
                defaults: Arc::new(fresh_defaults()),
                defaults_hash: None,
                overlay: dch_config::SessionOverlay::new(),
                flags: Arc::new(dch_config::SessionOverlay::new()),
                workdir: std::path::PathBuf::from("."),
                sessions_root: dir.path().to_path_buf(),
                state,
                shutting_down: shutdown_flag(false),
                lanes: InteractiveLanes::detached(),
                overrides: RunOverrides {
                    permission_named: false,
                },
            },
            transcript.clone(),
            session_tx,
            Vec::new(),
        )));
        let update = tokio::time::timeout(std::time::Duration::from_secs(5), session_rx.recv())
            .await
            .expect("a session id is published")
            .expect("the session channel is open when the command lands");
        let SessionUpdate::SessionId { id: published, .. } = update else {
            panic!("a clear publishes a fresh session id, got {update:?}");
        };
        assert_ne!(
            published,
            id.to_string(),
            "the rotation moved off the session it ended"
        );
        let live_id = transcript
            .saver
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .session_id()
            .to_string();
        assert_eq!(
            published, live_id,
            "the published id names the save target the rotation opened"
        );
        worker.join();
        let _ = driver.await;
        assert_eq!(
            transcript
                .saver
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .model(),
            "fresh-model",
            "the fresh session's saver names the model its runner was built on"
        );
    }

    #[tokio::test]
    async fn a_clear_whose_fresh_loop_cannot_build_keeps_the_running_configuration_beside_its_engine()
     {
        // The rotation lands on the rewind's verdict and the fresh loop is
        // built after it; a build that cannot stand leaves the engine still
        // running in place, and the context keeps the configuration that
        // engine was built on rather than the unbuildable one — the two
        // travel together, so the next value command rebuilds from what the
        // loop actually runs and a later /mode clones the same. Here the
        // fresh session resolves to a blank fallback model, which the
        // runner builder refuses.
        let mut runner = unreachable_runner().await;
        let dir = tempfile::tempdir().expect("sessions tempdir");
        let id = uuid::Uuid::new_v4();
        let saver = Arc::new(crate::session::SessionSaver::with_base_dir(
            id,
            "m".to_string(),
            dir.path().to_path_buf(),
        ));
        let (transcript, worker) = TranscriptWorker::spawn(Arc::clone(&saver));
        let (_, state) = TuiObserverState::new().into_observer();
        let (session_tx, mut session_rx) = mpsc::unbounded_channel();
        let mut defaults = dch_config::DchConfig::default();
        defaults.api.fallback_model = Some(String::new());
        let mut context = DriverContext {
            settled_mode: unreachable_config().runner.permission_mode,
            config: unreachable_config(),
            defaults: Arc::new(defaults),
            defaults_hash: None,
            overlay: dch_config::SessionOverlay::new(),
            flags: Arc::new(dch_config::SessionOverlay::new()),
            workdir: std::path::PathBuf::from("."),
            sessions_root: dir.path().to_path_buf(),
            state,
            shutting_down: shutdown_flag(false),
            lanes: InteractiveLanes::detached(),
            overrides: RunOverrides {
                permission_named: false,
            },
        };
        let running_model = context.config.api.model.clone();
        assert!(
            apply_session_command(
                &mut runner,
                &transcript,
                &session_tx,
                SessionCommand::Clear,
                &mut context,
            )
            .await,
            "the rewind emptied the history, so the rotation landed"
        );
        assert_eq!(
            context.config.api.fallback_model, None,
            "the context names the configuration the engine still runs, not the unbuildable one"
        );
        assert_eq!(
            context.config.api.model, running_model,
            "and the model the running engine was built on"
        );
        let mut rotated = false;
        let mut kept = false;
        let mut running_document = None;
        while let Ok(update) = session_rx.try_recv() {
            match update {
                SessionUpdate::SessionId { .. } => rotated = true,
                SessionUpdate::RunningConfig { config } => running_document = Some(config),
                SessionUpdate::Notice { text } if text.contains("the loop kept its engine") => {
                    kept = true;
                    assert!(
                        text.contains("the configuration it was built on"),
                        "the notice says the loop runs on what it was built on: {text}"
                    );
                }
                _ => {}
            }
        }
        assert!(
            rotated && kept,
            "the rotation verdict and the kept engine are both said aloud"
        );
        let running = running_document.expect("the engine's configuration is published");
        assert_eq!(
            running.get("api").and_then(|api| api.get("fallback_model")),
            None,
            "and it is the engine's: the fresh session's unbuildable fallback is not in it: {running}"
        );
        worker.join();
    }

    #[tokio::test]
    async fn a_failed_rebuild_after_a_failed_clear_keeps_the_engine_s_configuration() {
        // A clear onto unbuildable layers fails its build and hands the
        // engine's configuration back; a later rebuild over the same layers
        // fails too, and its rollback must not re-resolve them: the context
        // keeps naming what the loop actually runs, so a /mode after it
        // clones a configuration a runner can be built from.
        let dir = tempfile::tempdir().expect("sessions tempdir");
        let runner = unreachable_runner().await;
        let mut runner = runner;
        let saver = Arc::new(crate::session::SessionSaver::with_base_dir(
            uuid::Uuid::new_v4(),
            "m".to_string(),
            dir.path().to_path_buf(),
        ));
        let (transcript, _worker) = TranscriptWorker::spawn(Arc::clone(&saver));
        let (_, state) = TuiObserverState::new().into_observer();
        let (session_tx, _session_rx) = mpsc::unbounded_channel();
        let mut defaults = dch_config::DchConfig::default();
        defaults.api.fallback_model = Some(String::new());
        let mut context = DriverContext {
            settled_mode: unreachable_config().runner.permission_mode,
            config: unreachable_config(),
            defaults: Arc::new(defaults),
            defaults_hash: None,
            overlay: dch_config::SessionOverlay::new(),
            flags: Arc::new(dch_config::SessionOverlay::new()),
            workdir: std::path::PathBuf::from("."),
            sessions_root: dir.path().to_path_buf(),
            state,
            shutting_down: shutdown_flag(false),
            lanes: InteractiveLanes::detached(),
            overrides: RunOverrides {
                permission_named: false,
            },
        };
        assert!(
            apply_session_command(
                &mut runner,
                &transcript,
                &session_tx,
                SessionCommand::Clear,
                &mut context,
            )
            .await,
            "the clear rotated"
        );
        assert_eq!(
            context.config.api.fallback_model, None,
            "the failed clear build left the engine's configuration in place"
        );
        let mut overlay = context.overlay.clone();
        overlay.set("runner.max_turns", toml::Value::Integer(9));
        let generation = context.state.overlay_generation.load(Ordering::SeqCst);
        super::super::rebuilds::apply_reconfigure(
            &mut runner,
            &transcript,
            &session_tx,
            &mut context,
            super::super::rebuilds::OverlaySnapshot {
                overlay,
                generation,
            },
            None,
            true,
        )
        .await;
        assert_eq!(
            context.config.api.fallback_model, None,
            "the failed rebuild's rollback re-resolved nothing: the context still names the \
             engine's configuration"
        );
    }

    #[tokio::test]
    async fn a_clear_rebuild_publishes_the_rebuilt_runners_skill_rows() {
        let workdir = tempfile::tempdir().expect("workdir");
        std::fs::create_dir_all(workdir.path().join(".agents/skills/zeta")).expect("mkdirs");
        std::fs::write(
            workdir.path().join(".agents/skills/zeta/SKILL.md"),
            "---\nname: zeta\ndescription: d.\n---\n# Z\n",
        )
        .expect("write the skill");
        let sessions = tempfile::tempdir().expect("sessions tempdir");
        let mut runner = unreachable_runner().await;
        let (session_tx, mut session_rx) = mpsc::unbounded_channel();
        let (_, state) = TuiObserverState::new().into_observer();
        let lanes = InteractiveLanes::detached();
        let (mut context, transcript) = layered_context(sessions.path(), state, lanes);
        context.workdir = workdir.path().to_path_buf();
        context.defaults = Arc::new(unreachable_config());
        assert!(
            apply_session_command(
                &mut runner,
                &transcript,
                &session_tx,
                SessionCommand::Clear,
                &mut context,
            )
            .await,
            "the rotation landed and rebuilt the loop"
        );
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
            "the clear rebuild hands the display the rows of the runner it built, as every other rebuild does"
        );
    }

    /// A context whose session layer states `runner.max_turns`, parked on a saver.
    fn layered_context(
        root: &std::path::Path,
        state: TuiObserverState,
        lanes: InteractiveLanes,
    ) -> (DriverContext, TranscriptHandle) {
        let mut overlay = dch_config::SessionOverlay::new();
        overlay.set("runner.max_turns", toml::Value::Integer(7));
        let parked_saver = Arc::new(crate::session::SessionSaver::with_base_dir(
            uuid::Uuid::new_v4(),
            "m".to_string(),
            root.to_path_buf(),
        ));
        let (transcript, _worker) = TranscriptWorker::spawn(parked_saver);
        let context = DriverContext {
            settled_mode: unreachable_config().runner.permission_mode,
            config: unreachable_config(),
            defaults: Arc::new(dch_config::DchConfig::default()),
            defaults_hash: None,
            overlay,
            flags: Arc::new(dch_config::SessionOverlay::new()),
            workdir: std::path::PathBuf::from("."),
            sessions_root: root.to_path_buf(),
            state,
            shutting_down: shutdown_flag(false),
            lanes,
            overrides: RunOverrides {
                permission_named: false,
            },
        };
        (context, transcript)
    }

    #[tokio::test]
    async fn a_mode_keyed_behind_a_clear_is_refused_as_stale_and_the_cell_returns_to_the_running_mode()
     {
        // Session A states max_turns; /clear and /mode read_only arrive in
        // one burst. The rotation moved the driver's count, so the mode
        // command — dated before it — is refused the Reconfigure way: the
        // fresh layer takes no key of the ended session's, neither its
        // max_turns nor its mode; the cell the display flipped on dispatch
        // returns to the mode the loop runs; and the display hears the
        // restore with the driver's count.
        let dir = tempfile::tempdir().expect("sessions tempdir");
        let (mut runner, transcript, session_tx, mut session_rx, mut context, mode_cell) = {
            let runner = unreachable_runner().await;
            let (session_tx, session_rx) = mpsc::unbounded_channel();
            let (_, state) = TuiObserverState::new().into_observer();
            let lanes = InteractiveLanes::detached();
            let mode_cell = Arc::clone(&lanes.mode_cell);
            let (context, transcript) = layered_context(dir.path(), state, lanes);
            (
                runner, transcript, session_tx, session_rx, context, mode_cell,
            )
        };
        assert!(
            apply_session_command(
                &mut runner,
                &transcript,
                &session_tx,
                SessionCommand::Clear,
                &mut context,
            )
            .await,
            "the rotation landed"
        );
        let running = context.config.runner.permission_mode;
        *mode_cell
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) =
            dch_config::PermissionMode::ReadOnly;
        apply_session_command(
            &mut runner,
            &transcript,
            &session_tx,
            SessionCommand::Mode {
                mode: dch_config::PermissionMode::ReadOnly,
                stated: true,
                generation: 0,
                defaults: None,
                defaults_hash: None,
                defaults_written: true,
                deferred: None,
            },
            &mut context,
        )
        .await;
        assert!(
            !context.overlay.contains("runner.max_turns")
                && !context.overlay.contains("runner.permission_mode"),
            "the fresh layer carries no key of the ended session's: {:?}",
            context.overlay.entries()
        );
        assert_eq!(
            *mode_cell
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
            running,
            "the cell the display flipped returns to the mode the loop runs"
        );
        let mut restored = None;
        let mut told = false;
        let mut said = false;
        while let Ok(update) = session_rx.try_recv() {
            match update {
                SessionUpdate::ConfigRestored {
                    overlay,
                    generation,
                    ..
                } => restored = Some((overlay, generation)),
                SessionUpdate::PermissionMode { mode } => told = mode == running,
                SessionUpdate::Notice { text }
                    if text.contains("the session changed under that command") =>
                {
                    said = true;
                }
                _ => {}
            }
        }
        let (restored, generation) = restored.expect("the refusal hands the layers back");
        assert!(
            !restored.contains("runner.max_turns") && generation == 1,
            "the restore carries the fresh layer and the driver's count: {restored:?} {generation}"
        );
        assert!(
            told && said,
            "the running mode is told and the refusal is said"
        );
    }

    #[tokio::test]
    async fn a_mode_move_applies_its_delta_to_the_driver_s_layer_and_nothing_else() {
        // The move is a delta: a stated move sets the one key on the
        // driver's copy of the layer, an unstated one removes it, and
        // every other key — here max_turns — stays as the driver held it.
        let dir = tempfile::tempdir().expect("sessions tempdir");
        let (mut runner, transcript, session_tx, _session_rx, mut context, _mode_cell) = {
            let runner = unreachable_runner().await;
            let (session_tx, session_rx) = mpsc::unbounded_channel();
            let (_, state) = TuiObserverState::new().into_observer();
            let lanes = InteractiveLanes::detached();
            let mode_cell = Arc::clone(&lanes.mode_cell);
            let (context, transcript) = layered_context(dir.path(), state, lanes);
            (
                runner, transcript, session_tx, session_rx, context, mode_cell,
            )
        };
        apply_session_command(
            &mut runner,
            &transcript,
            &session_tx,
            SessionCommand::Mode {
                mode: dch_config::PermissionMode::ReadOnly,
                stated: true,
                generation: 0,
                defaults: None,
                defaults_hash: None,
                defaults_written: true,
                deferred: None,
            },
            &mut context,
        )
        .await;
        assert_eq!(
            context.overlay.get("runner.permission_mode"),
            Some(&toml::Value::String("read_only".to_string())),
            "a stated move sets the key on the driver's layer"
        );
        assert_eq!(
            context.overlay.get("runner.max_turns"),
            Some(&toml::Value::Integer(7)),
            "and leaves every other key the driver held"
        );
        apply_session_command(
            &mut runner,
            &transcript,
            &session_tx,
            SessionCommand::Mode {
                mode: dch_config::PermissionMode::Auto,
                stated: false,
                generation: 0,
                defaults: None,
                defaults_hash: None,
                defaults_written: true,
                deferred: None,
            },
            &mut context,
        )
        .await;
        assert_eq!(
            context.overlay.get("runner.permission_mode"),
            None,
            "an unstated move removes the key"
        );
        assert_eq!(
            context.overlay.get("runner.max_turns"),
            Some(&toml::Value::Integer(7)),
            "with the rest of the layer untouched"
        );
    }

    #[tokio::test]
    async fn a_refused_resume_tells_the_display() {
        // The target could not be loaded: the display is told with a typed
        // verdict — it stops waiting for the adopted session and lets go of
        // the prompts it kept aside — beside the notice naming the failure.
        let dir = tempfile::tempdir().expect("sessions tempdir");
        let mut runner = unreachable_runner().await;
        let saver = Arc::new(crate::session::SessionSaver::with_base_dir(
            uuid::Uuid::new_v4(),
            "m".to_string(),
            dir.path().to_path_buf(),
        ));
        let (transcript, worker) = TranscriptWorker::spawn(saver);
        let (_, state) = TuiObserverState::new().into_observer();
        let (session_tx, mut session_rx) = mpsc::unbounded_channel();
        let mut context = DriverContext {
            settled_mode: unreachable_config().runner.permission_mode,
            config: unreachable_config(),
            defaults: Arc::new(dch_config::DchConfig::default()),
            defaults_hash: None,
            overlay: dch_config::SessionOverlay::new(),
            flags: Arc::new(dch_config::SessionOverlay::new()),
            workdir: std::path::PathBuf::from("."),
            sessions_root: dir.path().to_path_buf(),
            state,
            shutting_down: shutdown_flag(false),
            lanes: InteractiveLanes::detached(),
            overrides: RunOverrides {
                permission_named: false,
            },
        };
        apply_session_command(
            &mut runner,
            &transcript,
            &session_tx,
            SessionCommand::Resume {
                id: "00000000-0000-0000-0000-000000000000".to_string(),
            },
            &mut context,
        )
        .await;
        let mut refused = false;
        let mut said = false;
        while let Ok(update) = session_rx.try_recv() {
            match update {
                SessionUpdate::ResumeRefused => refused = true,
                SessionUpdate::Notice { text } if text.contains("could not be loaded") => {
                    said = true;
                }
                _ => {}
            }
        }
        assert!(
            refused && said,
            "the typed refusal and the notice both reach the display"
        );
        worker.join();
    }

    #[tokio::test]
    async fn a_clear_moves_telemetry_to_the_fresh_session() {
        // The rotation opened a fresh transcript; the recorder's session
        // moves with it, so the next run's records file under the fresh
        // id and never under the cleared session's.
        let runner = unreachable_runner().await;
        let dir = tempfile::tempdir().expect("sessions tempdir");
        let id = uuid::Uuid::new_v4();
        let saver = Arc::new(crate::session::SessionSaver::with_base_dir(
            id,
            "m".to_string(),
            dir.path().to_path_buf(),
        ));
        let (transcript, worker) = TranscriptWorker::spawn(Arc::clone(&saver));
        let (_, state) = TuiObserverState::new().into_observer();
        let (submit_tx, submit_rx) = mpsc::unbounded_channel();
        let (session_tx, mut session_rx) = mpsc::unbounded_channel();
        let (recorder, recorder_join) = dch_telemetry::Recorder::spawn(
            dch_telemetry::TelemetryOptions {
                policy: dch_telemetry::ContentPolicy::with_default_capture(
                    dch_telemetry::Detail::Full,
                ),
                ..dch_telemetry::TelemetryOptions::defaults()
            },
            Vec::new(),
            None,
        );
        let (lanes, permission_rx, prompt_rx, memory) =
            InteractiveLanes::bridges(&dch_config::DchConfig::default(), &recorder);
        drop((permission_rx, prompt_rx, memory));
        recorder.set_session_override(Some(id));
        submit_tx
            .send(Submission::Command {
                command: SessionCommand::Clear,
            })
            .expect("driver channel open");
        drop(submit_tx);
        let driver = tokio::spawn(Box::pin(run_driver_loop(
            runner,
            submit_rx,
            DriverContext {
                settled_mode: dch_config::DchConfig::default().runner.permission_mode,
                config: dch_config::DchConfig::default(),
                defaults: Arc::new(dch_config::DchConfig::default()),
                defaults_hash: None,
                overlay: dch_config::SessionOverlay::new(),
                flags: Arc::new(dch_config::SessionOverlay::new()),
                workdir: std::path::PathBuf::from("."),
                sessions_root: dir.path().to_path_buf(),
                state,
                shutting_down: shutdown_flag(false),
                lanes,
                overrides: RunOverrides {
                    permission_named: false,
                },
            },
            transcript.clone(),
            session_tx,
            Vec::new(),
        )));
        let update = tokio::time::timeout(std::time::Duration::from_secs(5), session_rx.recv())
            .await
            .expect("a session id is published")
            .expect("the session channel is open");
        let SessionUpdate::SessionId { id: published, .. } = update else {
            panic!("a clear publishes a fresh session id, got {update:?}");
        };
        let published = uuid::Uuid::parse_str(&published).expect("an id");
        assert_ne!(published, id, "the rotation moved off the old session");
        assert_eq!(
            recorder.session_override(),
            Some(published),
            "telemetry follows the transcript to the fresh session"
        );
        worker.join();
        let _ = driver.await;
        drop(recorder);
        if let Some(join) = recorder_join {
            join.join().expect("the recorder exits");
        }
    }

    #[tokio::test]
    async fn a_refused_clear_lands_as_a_notice_and_rotates_nothing() {
        // The Clear arm's caller-side wiring, not only its predicate: a
        // rewind that refuses must post the notice, publish no fresh
        // id, and leave the save target on the session it stood on —
        // the caller that forgets to ask the gate is what this catches.
        let dir = tempfile::tempdir().expect("sessions tempdir");
        let id = uuid::Uuid::new_v4();
        let saver = Arc::new(crate::session::SessionSaver::with_base_dir(
            id,
            "m".to_string(),
            dir.path().to_path_buf(),
        ));
        let (handle, worker) = TranscriptWorker::spawn(Arc::clone(&saver));
        let (session_tx, mut session_rx) = mpsc::unbounded_channel();
        let refused = loopctl::error::LoopError::InvalidInput("a turn is in flight".to_string());
        let mut context = DriverContext {
            settled_mode: dch_config::DchConfig::default().runner.permission_mode,
            config: dch_config::DchConfig::default(),
            defaults: Arc::new(dch_config::DchConfig::default()),
            defaults_hash: None,
            overlay: dch_config::SessionOverlay::new(),
            flags: Arc::new(dch_config::SessionOverlay::new()),
            workdir: std::path::PathBuf::from("."),
            sessions_root: dir.path().to_path_buf(),
            state: TuiObserverState::new().into_observer().1,
            shutting_down: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            lanes: InteractiveLanes::detached(),
            overrides: RunOverrides {
                permission_named: false,
            },
        };
        land_session_clear(Err(refused), &handle, &session_tx, &mut context).await;
        let first = tokio::time::timeout(std::time::Duration::from_secs(5), session_rx.recv())
            .await
            .expect("the refusal reaches the display")
            .expect("the session channel is open");
        assert!(
            matches!(first, SessionUpdate::ClearRefused),
            "the typed refusal comes first, so the display stops waiting for a fresh id: \
             {first:?}"
        );
        let notice = tokio::time::timeout(std::time::Duration::from_secs(5), session_rx.recv())
            .await
            .expect("the refusal is said aloud")
            .expect("the session channel is open");
        let SessionUpdate::Notice { text } = notice else {
            panic!("a refused clear posts a notice, got {notice:?}")
        };
        assert!(
            text.contains("could not be cleared"),
            "the notice names what was refused: {text}"
        );
        assert!(
            session_rx.try_recv().is_err(),
            "no fresh session id rides a refused clear"
        );
        worker.join();
        let saving = handle
            .saver
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        assert_eq!(
            saving.session_id(),
            id,
            "the save target never rotated off the refused session"
        );
    }

    #[tokio::test]
    async fn a_cleared_session_resets_the_live_mode_to_the_configured_default() {
        // The live half of the rotation's mode reset — the save-file
        // half is the rotation pin's ("a rotation drops it"): a `/clear`
        // after a mid-session `/mode` hands the loop's config and the
        // gate's shared cell back to the configured default and tells
        // the display, so a fresh session visibly runs what the config
        // wrote, not the ended session's last move.
        let dir = tempfile::tempdir().expect("sessions tempdir");
        let id = uuid::Uuid::new_v4();
        let saver = Arc::new(crate::session::SessionSaver::with_base_dir(
            id,
            "m".to_string(),
            dir.path().to_path_buf(),
        ));
        let (handle, worker) = TranscriptWorker::spawn(Arc::clone(&saver));
        let (session_tx, mut session_rx) = mpsc::unbounded_channel();
        let base = dch_config::DchConfig::default();
        let mut moved = base.clone();
        moved.runner.permission_mode = dch_config::PermissionMode::Interactive;
        let lanes = InteractiveLanes::detached();
        *lanes
            .mode_cell
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) =
            dch_config::PermissionMode::Interactive;
        let mut context = DriverContext {
            settled_mode: moved.runner.permission_mode,
            config: moved,
            defaults: Arc::new(base),
            defaults_hash: None,
            overlay: dch_config::SessionOverlay::new(),
            flags: Arc::new(dch_config::SessionOverlay::new()),
            workdir: std::path::PathBuf::from("."),
            sessions_root: dir.path().to_path_buf(),
            state: TuiObserverState::new().into_observer().1,
            shutting_down: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            lanes,
            overrides: RunOverrides {
                permission_named: false,
            },
        };
        land_session_clear::<loopctl::error::LoopError>(
            Ok(2_usize),
            &handle,
            &session_tx,
            &mut context,
        )
        .await;
        let SessionUpdate::SessionId { id: fresh, .. } =
            tokio::time::timeout(std::time::Duration::from_secs(5), session_rx.recv())
                .await
                .expect("the rotation publishes its fresh id")
                .expect("the session channel is open")
        else {
            panic!("a landed clear publishes a fresh session id first")
        };
        assert_ne!(fresh, id.to_string(), "the rotation minted a fresh id");
        let SessionUpdate::PermissionMode { mode } =
            tokio::time::timeout(std::time::Duration::from_secs(5), session_rx.recv())
                .await
                .expect("the reset is said aloud")
                .expect("the session channel is open")
        else {
            panic!("a landed clear publishes the mode the fresh session runs under")
        };
        assert_eq!(
            mode,
            dch_config::PermissionMode::Auto,
            "the fresh session runs the configured default"
        );
        assert_eq!(
            context.config.runner.permission_mode,
            dch_config::PermissionMode::Auto,
            "the loop's own config carries the default the next dispatch reads"
        );
        assert_eq!(
            *context
                .lanes
                .mode_cell
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
            dch_config::PermissionMode::Auto,
            "the gate's shared cell hands the ended session's move back"
        );
        worker.join();
    }

    #[cfg(unix)]
    #[test]
    fn a_notice_the_closed_display_cannot_take_is_said_on_the_terminal() {
        // The display is gone and its channel with it: the exporter's
        // notice, which under quiet logging a warning alone would take
        // nowhere, is said on the terminal line — the operator's again.
        let (session_tx, session_rx) = mpsc::unbounded_channel();
        drop(session_rx);
        let dir = tempfile::tempdir().expect("a tempdir");
        let said = dir.path().join("stderr");
        let stderr = crate::telemetry::test_support::stderr_to(&said);
        post_session_notice(
            &session_tx,
            "the http sink was taken out of the run".to_owned(),
        );
        drop(stderr);
        let text = std::fs::read_to_string(&said).expect("the terminal line's file");
        assert!(
            text.contains("dch: the http sink was taken out of the run"),
            "said where the operator reads, whatever the log level: {text}"
        );
    }

    #[tokio::test]
    async fn a_snapshot_older_than_the_rotation_is_not_adopted_over_the_fresh_session() {
        // The display keyed a value command between sending the clear and
        // taking in the fresh id, so its snapshot still carries the ended
        // session's layer. The rotation is the driver's own change to the
        // layer and counts as one: the snapshot is dated behind it and
        // contributes nothing, so the fresh session never inherits the
        // ended one's choices through a late command.
        let dir = tempfile::tempdir().expect("sessions tempdir");
        let saver = Arc::new(crate::session::SessionSaver::with_base_dir(
            uuid::Uuid::new_v4(),
            "m".to_string(),
            dir.path().to_path_buf(),
        ));
        let (handle, worker) = TranscriptWorker::spawn(Arc::clone(&saver));
        let (session_tx, _session_rx) = mpsc::unbounded_channel();
        let mut ended = dch_config::SessionOverlay::new();
        ended.set("display.theme", toml::Value::String("nord".to_string()));
        let mut context = DriverContext {
            settled_mode: unreachable_config().runner.permission_mode,
            config: unreachable_config(),
            defaults: Arc::new(unreachable_config()),
            defaults_hash: None,
            overlay: ended,
            flags: Arc::new(dch_config::SessionOverlay::new()),
            workdir: std::path::PathBuf::from("."),
            sessions_root: dir.path().to_path_buf(),
            state: TuiObserverState::new().into_observer().1,
            shutting_down: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            lanes: InteractiveLanes::detached(),
            overrides: RunOverrides {
                permission_named: false,
            },
        };
        let mut runner = unreachable_runner().await;
        land_session_clear::<loopctl::error::LoopError>(
            Ok(1_usize),
            &handle,
            &session_tx,
            &mut context,
        )
        .await;
        assert!(
            !context.overlay.contains("display.theme"),
            "fixture premise: the rotation emptied the ended session's layer"
        );
        let mut stale = dch_config::SessionOverlay::new();
        stale.set("display.theme", toml::Value::String("nord".to_string()));
        apply_session_command(
            &mut runner,
            &handle,
            &session_tx,
            SessionCommand::Reconfigure {
                overlay: stale,
                defaults: None,
                defaults_hash: None,
                rebuild: false,
                generation: 0,
                defaults_written: true,
            },
            &mut context,
        )
        .await;
        assert!(
            !context.overlay.contains("display.theme"),
            "the stale snapshot does not resurrect the ended session's choice: {:?}",
            context.overlay.entries()
        );
        worker.join();
    }

    #[tokio::test]
    async fn a_cleared_session_retires_the_launch_permission_statement() {
        // The flag named the launch's mode; the rotation adopted the
        // file default, so the statement retires with the session it
        // named — a later `/resume` must adopt the resumed file's own
        // standing rather than re-read the cleared default as an
        // override. A refused rewind keeps the statement: the
        // still-open session still runs under it.
        let dir = tempfile::tempdir().expect("sessions tempdir");
        let saver = Arc::new(crate::session::SessionSaver::with_base_dir(
            uuid::Uuid::new_v4(),
            "m".to_string(),
            dir.path().to_path_buf(),
        ));
        let (handle, worker) = TranscriptWorker::spawn(Arc::clone(&saver));
        let (session_tx, _session_rx) = mpsc::unbounded_channel();
        let mut context = DriverContext {
            settled_mode: unreachable_config().runner.permission_mode,
            config: unreachable_config(),
            defaults: Arc::new(unreachable_config()),
            defaults_hash: None,
            overlay: dch_config::SessionOverlay::new(),
            flags: Arc::new(dch_config::SessionOverlay::new()),
            workdir: std::path::PathBuf::from("."),
            sessions_root: dir.path().to_path_buf(),
            state: TuiObserverState::new().into_observer().1,
            shutting_down: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            lanes: InteractiveLanes::detached(),
            overrides: RunOverrides {
                permission_named: true,
            },
        };
        context.config.runner.permission_mode = dch_config::PermissionMode::ReadOnly;
        land_session_clear::<loopctl::error::LoopError>(
            Ok(1_usize),
            &handle,
            &session_tx,
            &mut context,
        )
        .await;
        assert!(
            !context.overrides.permission_named,
            "the rotation retires the launch statement it ended"
        );
        assert_eq!(
            context.config.runner.permission_mode,
            dch_config::PermissionMode::Auto,
            "the cleared session runs the file default the statement retired onto"
        );
        let mut kept = DriverContext {
            settled_mode: unreachable_config().runner.permission_mode,
            config: unreachable_config(),
            defaults: Arc::new(unreachable_config()),
            defaults_hash: None,
            overlay: dch_config::SessionOverlay::new(),
            flags: Arc::new(dch_config::SessionOverlay::new()),
            workdir: std::path::PathBuf::from("."),
            sessions_root: dir.path().to_path_buf(),
            state: TuiObserverState::new().into_observer().1,
            shutting_down: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            lanes: InteractiveLanes::detached(),
            overrides: RunOverrides {
                permission_named: true,
            },
        };
        kept.config.runner.permission_mode = dch_config::PermissionMode::ReadOnly;
        land_session_clear(
            Err("a turn is in flight".to_string()),
            &handle,
            &session_tx,
            &mut kept,
        )
        .await;
        assert!(
            kept.overrides.permission_named,
            "a refused rewind keeps the launch statement — the session it named still stands"
        );
        assert_eq!(
            kept.config.runner.permission_mode,
            dch_config::PermissionMode::ReadOnly,
            "the refusal moves no mode"
        );
        worker.join();
    }

    #[test]
    fn a_damaged_resume_reports_the_mode_the_cell_enforces() {
        // The fallback's return half: with damage standing and the
        // cell already asking, the verdict must publish the mode the
        // cell enforces — not the standing mode the gate no longer
        // runs, which a later failed rebuild would roll the asking
        // cell back to. An auto cell takes the asking posture and
        // reports it.
        let dir = tempfile::tempdir().expect("sessions tempdir");
        let root = dir.path().to_path_buf();
        let b = uuid::Uuid::new_v4();
        let saver = Arc::new(crate::session::SessionSaver::with_base_dir(
            b,
            "m".to_string(),
            root.clone(),
        ));
        saver
            .save_permissions(&[], &[], false)
            .expect("the sibling saves");
        let path = root.join(b.to_string()).join("permissions.json");
        let intact = std::fs::read_to_string(&path).expect("the sibling reads");
        let cut = intact.len().saturating_sub(3);
        std::fs::write(&path, intact.get(..cut).unwrap_or("")).expect("the damaged sibling writes");
        let (handle, worker) = TranscriptWorker::spawn(Arc::clone(&saver));
        let mut context = DriverContext {
            settled_mode: unreachable_config().runner.permission_mode,
            config: unreachable_config(),
            defaults: Arc::new(unreachable_config()),
            defaults_hash: None,
            overlay: dch_config::SessionOverlay::new(),
            flags: Arc::new(dch_config::SessionOverlay::new()),
            workdir: std::path::PathBuf::from("."),
            sessions_root: root.clone(),
            state: TuiObserverState::new().into_observer().1,
            shutting_down: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            lanes: InteractiveLanes::detached(),
            overrides: RunOverrides {
                permission_named: false,
            },
        };
        *context
            .lanes
            .mode_cell
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) =
            dch_config::PermissionMode::ReadOnly;
        let (mode, damaged) =
            adopt_resumed_permissions(&handle, &mut context, dch_config::PermissionMode::Auto);
        assert!(damaged, "the truncated sibling fails the restore closed");
        assert_eq!(
            mode,
            dch_config::PermissionMode::ReadOnly,
            "the verdict names the mode the cell enforces — a failed rebuild \
             cannot roll the asking cell back to the standing auto"
        );
        let mut fresh = DriverContext {
            settled_mode: unreachable_config().runner.permission_mode,
            config: unreachable_config(),
            defaults: Arc::new(unreachable_config()),
            defaults_hash: None,
            overlay: dch_config::SessionOverlay::new(),
            flags: Arc::new(dch_config::SessionOverlay::new()),
            workdir: std::path::PathBuf::from("."),
            sessions_root: root,
            state: TuiObserverState::new().into_observer().1,
            shutting_down: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            lanes: InteractiveLanes::detached(),
            overrides: RunOverrides {
                permission_named: false,
            },
        };
        let (mode, damaged) =
            adopt_resumed_permissions(&handle, &mut fresh, dch_config::PermissionMode::Auto);
        assert!(damaged, "the same damaged sibling stands for both cells");
        assert_eq!(
            mode,
            dch_config::PermissionMode::Interactive,
            "an auto cell takes the asking posture and the verdict says so"
        );
        worker.join();
    }

    #[tokio::test]
    async fn a_clear_then_resume_without_a_saved_mode_runs_the_file_default() {
        // The chain the launch statement's retirement exists for: a
        // `/clear` reset the live mode to the file default, and the
        // resumed file records no mode of its own — the fallback must
        // read the same file default the clear reset to, not the
        // base config's launch-time snapshot, or the resumed session
        // inherits a mode nothing chose for it.
        let dir = tempfile::tempdir().expect("sessions tempdir");
        let root = dir.path().to_path_buf();
        let b = uuid::Uuid::new_v4();
        let saver =
            crate::session::SessionSaver::with_base_dir(b, "test-model".to_string(), root.clone());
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
            .expect("the resumed session lands");
        let mut runner = unreachable_runner().await;
        let (_, state) = TuiObserverState::new().into_observer();
        let (session_tx, _session_rx) = mpsc::unbounded_channel();
        let parked_saver = Arc::new(crate::session::SessionSaver::with_base_dir(
            uuid::Uuid::new_v4(),
            "m".to_string(),
            root.clone(),
        ));
        let (transcript, worker) = TranscriptWorker::spawn(parked_saver);
        let mut context = DriverContext {
            settled_mode: unreachable_config().runner.permission_mode,
            config: unreachable_config(),
            defaults: Arc::new(unreachable_config()),
            defaults_hash: None,
            overlay: dch_config::SessionOverlay::new(),
            flags: Arc::new(dch_config::SessionOverlay::new()),
            workdir: std::path::PathBuf::from("."),
            sessions_root: root.clone(),
            state,
            shutting_down: shutdown_flag(false),
            lanes: InteractiveLanes::detached(),
            overrides: RunOverrides {
                permission_named: false,
            },
        };
        // The launch flag named read_only for the opened session — the
        // overlay carries it, the file's own default says auto — and a
        // resume of a session that named no mode must not inherit the
        // flag's choice for a session it was never typed into.
        context.overlay.set(
            "runner.permission_mode",
            toml::Value::String("read_only".to_string()),
        );
        context.config.runner.permission_mode = dch_config::PermissionMode::ReadOnly;
        let adopted = apply_session_command(
            &mut runner,
            &transcript,
            &session_tx,
            SessionCommand::Resume { id: b.to_string() },
            &mut context,
        )
        .await;
        assert!(adopted, "the saved session adopts");
        assert_eq!(
            *context
                .lanes
                .mode_cell
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
            dch_config::PermissionMode::Auto,
            "the resumed session runs the file default the clear had reset to"
        );
        assert_eq!(
            context.config.runner.permission_mode,
            dch_config::PermissionMode::Auto,
            "the loop's own config carries the file default, not the base's launch mode"
        );
        worker.join();
    }

    #[tokio::test]
    async fn a_defaults_move_and_damaged_permissions_reach_the_notice_row_as_one_text() {
        let dir = tempfile::tempdir().expect("sessions tempdir");
        let root = dir.path().to_path_buf();
        let b = uuid::Uuid::new_v4();
        let saver =
            crate::session::SessionSaver::with_base_dir(b, "test-model".to_string(), root.clone())
                .with_defaults_hash(Some(7));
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
            .expect("the resumed session lands");
        saver
            .save_permissions(&[], &[], true)
            .expect("the damaged marker saves");
        for (running, damaged, says_move, says_damage) in [
            (Some(9), true, true, true),
            (Some(7), true, false, true),
            (Some(9), false, true, false),
        ] {
            if !damaged {
                saver
                    .save_permissions(&[], &[], false)
                    .expect("the marker clears");
            }
            let mut runner = unreachable_runner().await;
            let (_, state) = TuiObserverState::new().into_observer();
            let (session_tx, mut session_rx) = mpsc::unbounded_channel();
            let parked_saver = Arc::new(crate::session::SessionSaver::with_base_dir(
                uuid::Uuid::new_v4(),
                "m".to_string(),
                root.clone(),
            ));
            let (transcript, worker) = TranscriptWorker::spawn(parked_saver);
            let mut context = DriverContext {
                settled_mode: unreachable_config().runner.permission_mode,
                config: unreachable_config(),
                defaults: Arc::new(unreachable_config()),
                defaults_hash: running,
                overlay: dch_config::SessionOverlay::new(),
                flags: Arc::new(dch_config::SessionOverlay::new()),
                workdir: std::path::PathBuf::from("."),
                sessions_root: root.clone(),
                state,
                shutting_down: shutdown_flag(false),
                lanes: InteractiveLanes::detached(),
                overrides: RunOverrides {
                    permission_named: false,
                },
            };
            let adopted = apply_session_command(
                &mut runner,
                &transcript,
                &session_tx,
                SessionCommand::Resume { id: b.to_string() },
                &mut context,
            )
            .await;
            assert!(
                adopted,
                "the saved session adopts: {running:?}, damaged {damaged}"
            );
            let notices: Vec<String> = std::iter::from_fn(|| session_rx.try_recv().ok())
                .filter_map(|update| match update {
                    SessionUpdate::Notice { text }
                        if text.contains("defaults changed")
                            || text.contains("permissions are damaged") =>
                    {
                        Some(text)
                    }
                    _ => None,
                })
                .collect();
            assert_eq!(
                notices.len(),
                usize::from(says_move || says_damage),
                "one text says what there is to say, {running:?}, damaged {damaged}: {notices:?}"
            );
            if let Some(text) = notices.first() {
                assert_eq!(
                    text.contains("your defaults changed"),
                    says_move,
                    "the move is said exactly when the hashes differ: {text:?}"
                );
                assert_eq!(
                    text.contains("the saved permissions are damaged"),
                    says_damage,
                    "and the damage exactly when the marker stands: {text:?}"
                );
                if says_move && says_damage {
                    assert!(
                        text.find("your defaults changed")
                            < text.find("the saved permissions are damaged"),
                        "the move first, the damage after it: {text:?}"
                    );
                }
            }
            worker.join();
        }
    }

    #[tokio::test]
    async fn a_live_resume_refuses_the_operator_s_territory_and_never_writes_it_back() {
        let dir = tempfile::tempdir().expect("sessions tempdir");
        let root = dir.path().to_path_buf();
        let b = uuid::Uuid::new_v4();
        let mut overlay = dch_config::SessionOverlay::new();
        overlay.set("display.theme", toml::Value::String("nord".to_string()));
        overlay.set("runner.unsafe_paths", toml::Value::Boolean(true));
        overlay.set(
            "api.api_key",
            toml::Value::String("sk-the-session-s".to_string()),
        );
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
        crate::session::SessionSaver::with_base_dir(b, "test-model".to_string(), root.clone())
            .with_overlay(overlay)
            .with_defaults_hash(Some(0xABCD))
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
        let mut runner = unreachable_runner().await;
        let (_, state) = TuiObserverState::new().into_observer();
        let (session_tx, mut session_rx) = mpsc::unbounded_channel();
        let parked_saver = Arc::new(crate::session::SessionSaver::with_base_dir(
            uuid::Uuid::new_v4(),
            "m".to_string(),
            root.clone(),
        ));
        let (transcript, worker) = TranscriptWorker::spawn(parked_saver);
        let mut context = DriverContext {
            settled_mode: unreachable_config().runner.permission_mode,
            config: unreachable_config(),
            defaults: Arc::new(unreachable_config()),
            defaults_hash: Some(0x1234),
            overlay: dch_config::SessionOverlay::new(),
            flags: Arc::new(dch_config::SessionOverlay::new()),
            workdir: std::path::PathBuf::from("."),
            sessions_root: root.clone(),
            state,
            shutting_down: shutdown_flag(false),
            lanes: InteractiveLanes::detached(),
            overrides: RunOverrides {
                permission_named: false,
            },
        };
        let adopted = apply_session_command(
            &mut runner,
            &transcript,
            &session_tx,
            SessionCommand::Resume { id: b.to_string() },
            &mut context,
        )
        .await;
        assert!(
            adopted,
            "the saved session adopts without its operator entries"
        );
        assert!(
            context.config.mcp.servers.is_empty() && !context.config.runner.unsafe_paths,
            "the runner was built with no server and with containment standing: {:?}",
            context.config.mcp.servers
        );
        assert_eq!(
            context.config.api.api_key.as_deref(),
            Some("dummy"),
            "and the client's credential is the defaults' own, never the session's"
        );
        assert_eq!(
            context
                .overlay
                .get("display.theme")
                .and_then(toml::Value::as_str),
            Some("nord"),
            "the session's own display key rides the adoption"
        );
        assert!(
            !context.overlay.contains("mcp.servers")
                && !context.overlay.contains("runner.unsafe_paths")
                && !context.overlay.contains("api.api_key"),
            "and nothing of the operator's territory is in the adopted layer"
        );
        let notices: Vec<String> = std::iter::from_fn(|| session_rx.try_recv().ok())
            .filter_map(|update| match update {
                SessionUpdate::Notice { text } => Some(text),
                _ => None,
            })
            .collect();
        // The saved hash differs from the running one, so the resume has a
        // defaults-move notice to say as well; the notice row holds one
        // text, and the one that stands must still name the refusals.
        assert!(
            notices.last().is_some_and(|text| {
                text.contains(
                    "refused session setting(s) a saved session may not carry: api.api_key, \
                     mcp.servers, runner.unsafe_paths",
                ) && text.contains("your defaults changed")
                    && text.find("refused session setting(s)") < text.find("your defaults changed")
            }),
            "the notice that stands names the refusals the file tried to carry, then the \
             defaults move — neither replaces the other: {notices:?}"
        );
        transcript.send(
            vec![dch_tui::TuiMessage::User {
                text: "the next turn".to_string(),
                timestamp: chrono::Utc::now(),
                steered: false,
                unsent: false,
            }],
            crate::session::SessionTokens::default(),
        );
        worker.join();
        let written =
            crate::session::load_with_meta_in(b, &root).expect("the file the writer left");
        assert!(
            !written.overlay.contains("mcp.servers")
                && !written.overlay.contains("runner.unsafe_paths")
                && !written.overlay.contains("api.api_key"),
            "the save writes the adopted layer back, without the operator's territory: {:?}",
            written.overlay.entries()
        );
        assert_eq!(
            written
                .overlay
                .get("display.theme")
                .and_then(toml::Value::as_str),
            Some("nord"),
            "and with the session's own key"
        );
    }

    #[tokio::test]
    async fn a_live_resume_says_when_the_defaults_moved_under_the_session() {
        for (recorded, running, said) in [
            (Some(7), Some(9), true),
            (Some(9), Some(9), false),
            (None, Some(9), false),
            (Some(7), None, false),
        ] {
            let dir = tempfile::tempdir().expect("sessions tempdir");
            let root = dir.path().to_path_buf();
            let b = uuid::Uuid::new_v4();
            let saver = crate::session::SessionSaver::with_base_dir(
                b,
                "test-model".to_string(),
                root.clone(),
            )
            .with_defaults_hash(recorded);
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
                .expect("the resumed session lands");
            let mut runner = unreachable_runner().await;
            let (_, state) = TuiObserverState::new().into_observer();
            let (session_tx, mut session_rx) = mpsc::unbounded_channel();
            let parked_saver = Arc::new(crate::session::SessionSaver::with_base_dir(
                uuid::Uuid::new_v4(),
                "m".to_string(),
                root.clone(),
            ));
            let (transcript, worker) = TranscriptWorker::spawn(parked_saver);
            let mut context = DriverContext {
                settled_mode: unreachable_config().runner.permission_mode,
                config: unreachable_config(),
                defaults: Arc::new(unreachable_config()),
                defaults_hash: running,
                overlay: dch_config::SessionOverlay::new(),
                flags: Arc::new(dch_config::SessionOverlay::new()),
                workdir: std::path::PathBuf::from("."),
                sessions_root: root.clone(),
                state,
                shutting_down: shutdown_flag(false),
                lanes: InteractiveLanes::detached(),
                overrides: RunOverrides {
                    permission_named: false,
                },
            };
            let adopted = apply_session_command(
                &mut runner,
                &transcript,
                &session_tx,
                SessionCommand::Resume { id: b.to_string() },
                &mut context,
            )
            .await;
            assert!(
                adopted,
                "the saved session adopts: {recorded:?} against {running:?}"
            );
            let notices: Vec<String> = std::iter::from_fn(|| session_rx.try_recv().ok())
                .filter_map(|update| match update {
                    SessionUpdate::Notice { text } => Some(text),
                    _ => None,
                })
                .collect();
            assert_eq!(
                notices.iter().any(|text| text == {
                    "your defaults changed since this session last ran — display keys and \
                     limits this session never set follow the new defaults; pin one with /set"
                }),
                said,
                "the notice stands exactly when both hashes are recorded and differ: \
                 {recorded:?} against {running:?}, notices {notices:?}"
            );
            worker.join();
        }
    }

    #[tokio::test]
    async fn a_resume_pins_no_mode_the_session_never_stated() {
        // The launch rule mirrored on the live path: a session that
        // recorded no mode and carries none in its layer must not find
        // the standing mode written into its layer by the adoption —
        // the mode rides the retained config and the verdict update,
        // and a later `/setg permission_mode` would otherwise answer
        // that the session keeps its own when it never had one.
        let dir = tempfile::tempdir().expect("sessions tempdir");
        let root = dir.path().to_path_buf();
        let b = uuid::Uuid::new_v4();
        let saver =
            crate::session::SessionSaver::with_base_dir(b, "test-model".to_string(), root.clone());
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
            .expect("the resumed session lands");
        let mut runner = unreachable_runner().await;
        let (_, state) = TuiObserverState::new().into_observer();
        let (session_tx, _session_rx) = mpsc::unbounded_channel();
        let parked_saver = Arc::new(crate::session::SessionSaver::with_base_dir(
            uuid::Uuid::new_v4(),
            "m".to_string(),
            root.clone(),
        ));
        let (transcript, worker) = TranscriptWorker::spawn(parked_saver);
        let mut context = DriverContext {
            settled_mode: unreachable_config().runner.permission_mode,
            config: unreachable_config(),
            defaults: Arc::new(unreachable_config()),
            defaults_hash: None,
            overlay: dch_config::SessionOverlay::new(),
            flags: Arc::new(dch_config::SessionOverlay::new()),
            workdir: std::path::PathBuf::from("."),
            sessions_root: root.clone(),
            state,
            shutting_down: shutdown_flag(false),
            lanes: InteractiveLanes::detached(),
            overrides: RunOverrides {
                permission_named: false,
            },
        };
        let adopted = apply_session_command(
            &mut runner,
            &transcript,
            &session_tx,
            SessionCommand::Resume { id: b.to_string() },
            &mut context,
        )
        .await;
        assert!(adopted, "the saved session adopts");
        assert!(
            !context.overlay.contains("runner.permission_mode"),
            "the standing mode never becomes the resumed session's own layer entry"
        );
        assert_eq!(
            context.config.runner.permission_mode,
            dch_config::PermissionMode::Auto,
            "the mode still governs the loop from the retained config"
        );
        worker.join();
    }

    #[tokio::test]
    async fn a_resume_whose_pair_breaks_a_relation_drops_one_and_names_both() {
        // The whole-set refinement on the live path: a raised read
        // ceiling and a lowered dispatch cap pass the per-entry check
        // alone but break the relation together. The adoption drops one
        // of the pair (named on the notice lane), the survivor rides,
        // and the resolved config holds the relation — a hand-edited
        // pair can never fail the launch or half-apply.
        let dir = tempfile::tempdir().expect("sessions tempdir");
        let root = dir.path().to_path_buf();
        let b = uuid::Uuid::new_v4();
        let saver =
            crate::session::SessionSaver::with_base_dir(b, "test-model".to_string(), root.clone());
        let mut resumed_overlay = dch_config::SessionOverlay::new();
        resumed_overlay.set("runner.read_max_bytes", toml::Value::Integer(4_000));
        resumed_overlay.set("runner.max_tool_output_chars", toml::Value::Integer(3_000));
        saver
            .with_overlay(resumed_overlay)
            .save_at(
                &[dch_tui::TuiMessage::User {
                    text: "session b's turn".to_string(),
                    timestamp: chrono::Utc::now(),
                    steered: false,
                    unsent: false,
                }],
                crate::session::SessionTokens::default(),
                chrono::Utc::now(),
            )
            .expect("the resumed session lands");
        let mut runner = unreachable_runner().await;
        let (_, state) = TuiObserverState::new().into_observer();
        let (session_tx, mut session_rx) = mpsc::unbounded_channel();
        // The defaults tightened the dispatch cap under the saved read
        // ceiling — the relation the resumed overlay breaks.
        let mut defaults = dch_config::DchConfig::default();
        defaults.runner.read_max_bytes = 1_000;
        defaults.runner.max_tool_output_chars = 5_000;
        let mut context = DriverContext {
            settled_mode: defaults.clone().runner.permission_mode,
            config: defaults.clone(),
            defaults: Arc::new(defaults),
            defaults_hash: None,
            overlay: dch_config::SessionOverlay::new(),
            flags: Arc::new(dch_config::SessionOverlay::new()),
            workdir: std::path::PathBuf::from("."),
            sessions_root: root.clone(),
            state,
            shutting_down: shutdown_flag(false),
            lanes: InteractiveLanes::detached(),
            overrides: RunOverrides {
                permission_named: false,
            },
        };
        let adopted = apply_session_command(
            &mut runner,
            &parked_transcript(),
            &session_tx,
            SessionCommand::Resume { id: b.to_string() },
            &mut context,
        )
        .await;
        assert!(adopted, "the adoption proceeds with the surviving entry");
        assert!(
            context.overlay.contains("runner.read_max_bytes")
                != context.overlay.contains("runner.max_tool_output_chars"),
            "exactly one of the pair survives: {:?}",
            context.overlay.entries()
        );
        assert!(
            context.config.runner.read_max_bytes <= context.config.runner.max_tool_output_chars,
            "the relation holds in the resolved config"
        );
        let mut said = String::new();
        while let Ok(update) = session_rx.try_recv() {
            if let SessionUpdate::Notice { text } = update {
                said = text;
                break;
            }
        }
        assert!(
            said.contains("the current defaults refuse"),
            "the notice names what was dropped: {said}"
        );
    }

    #[tokio::test]
    async fn a_snapshot_older_than_a_live_resume_is_not_adopted_over_it() {
        // The display keyed a value command between sending the resume and
        // taking in the resumed update, so its snapshot still carries the
        // previous session's layer. The resume is the driver's own change
        // to the layer and counts as one: the snapshot is dated behind it
        // and contributes nothing, and the resumed session's own value
        // stands. A snapshot dated after the update is adopted.
        let dir = tempfile::tempdir().expect("sessions tempdir");
        let root = dir.path().to_path_buf();
        let b = uuid::Uuid::new_v4();
        let saver =
            crate::session::SessionSaver::with_base_dir(b, "test-model".to_string(), root.clone());
        let mut resumed_overlay = dch_config::SessionOverlay::new();
        resumed_overlay.set("display.theme", toml::Value::String("nord".to_string()));
        saver
            .with_overlay(resumed_overlay)
            .save_at(
                &[dch_tui::TuiMessage::User {
                    text: "session b's turn".to_string(),
                    timestamp: chrono::Utc::now(),
                    steered: false,
                    unsent: false,
                }],
                crate::session::SessionTokens::default(),
                chrono::Utc::now(),
            )
            .expect("the resumed session lands");
        let mut runner = unreachable_runner().await;
        let (_, state) = TuiObserverState::new().into_observer();
        let (session_tx, _session_rx) = mpsc::unbounded_channel();
        let mut previous = dch_config::SessionOverlay::new();
        previous.set("display.theme", toml::Value::String("dracula".to_string()));
        let mut context = DriverContext {
            settled_mode: dch_config::DchConfig::default().runner.permission_mode,
            config: dch_config::DchConfig::default(),
            defaults: Arc::new(dch_config::DchConfig::default()),
            defaults_hash: None,
            overlay: previous,
            flags: Arc::new(dch_config::SessionOverlay::new()),
            workdir: std::path::PathBuf::from("."),
            sessions_root: root.clone(),
            state,
            shutting_down: shutdown_flag(false),
            lanes: InteractiveLanes::detached(),
            overrides: RunOverrides {
                permission_named: false,
            },
        };
        let adopted = apply_session_command(
            &mut runner,
            &parked_transcript(),
            &session_tx,
            SessionCommand::Resume { id: b.to_string() },
            &mut context,
        )
        .await;
        assert!(adopted, "fixture premise: the resume lands");
        let nord = Some(toml::Value::String("nord".to_string()));
        assert_eq!(
            context.overlay.get("display.theme"),
            nord.as_ref(),
            "fixture premise: the resumed session's own theme is on the layer"
        );

        let mut predated = dch_config::SessionOverlay::new();
        predated.set("display.theme", toml::Value::String("dracula".to_string()));
        apply_session_command(
            &mut runner,
            &parked_transcript(),
            &session_tx,
            SessionCommand::Reconfigure {
                overlay: predated,
                defaults: None,
                defaults_hash: None,
                rebuild: false,
                generation: 0,
                defaults_written: true,
            },
            &mut context,
        )
        .await;
        assert_eq!(
            context.overlay.get("display.theme"),
            nord.as_ref(),
            "the previous session's theme does not come back through a snapshot that predates \
             the resume"
        );

        let mut current = context.overlay.clone();
        current.set("runner.max_turns", toml::Value::Integer(7));
        apply_session_command(
            &mut runner,
            &parked_transcript(),
            &session_tx,
            SessionCommand::Reconfigure {
                overlay: current,
                defaults: None,
                defaults_hash: None,
                rebuild: true,
                generation: 1,
                defaults_written: true,
            },
            &mut context,
        )
        .await;
        assert_eq!(
            context.overlay.get("runner.max_turns"),
            Some(&toml::Value::Integer(7)),
            "a snapshot dated after the resumed update is adopted"
        );
    }

    #[tokio::test]
    async fn a_rotation_drops_a_preset_the_fresh_layers_refuse() {
        // The preset is the one input the ended session still carries into
        // a rotation. When today's defaults no longer configure it, the
        // fresh layers refuse with it: it is dropped, said aloud, and the
        // fresh session resolves on the defaults — it is never left on the
        // ended session's configuration.
        let dir = tempfile::tempdir().expect("sessions tempdir");
        let saver = Arc::new(crate::session::SessionSaver::with_base_dir(
            uuid::Uuid::new_v4(),
            "m".to_string(),
            dir.path().to_path_buf(),
        ));
        let (handle, worker) = TranscriptWorker::spawn(Arc::clone(&saver));
        let (session_tx, mut session_rx) = mpsc::unbounded_channel();
        let mut ended = dch_config::SessionOverlay::new();
        ended.set(
            "permissions.preset",
            toml::Value::String("no-such-preset".to_string()),
        );
        let mut ended_config = unreachable_config();
        ended_config.runner.max_turns = 7;
        let mut context = DriverContext {
            settled_mode: ended_config.runner.permission_mode,
            config: ended_config,
            defaults: Arc::new(unreachable_config()),
            defaults_hash: None,
            overlay: ended,
            flags: Arc::new(dch_config::SessionOverlay::new()),
            workdir: std::path::PathBuf::from("."),
            sessions_root: dir.path().to_path_buf(),
            state: TuiObserverState::new().into_observer().1,
            shutting_down: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            lanes: InteractiveLanes::detached(),
            overrides: RunOverrides {
                permission_named: false,
            },
        };
        land_session_clear::<loopctl::error::LoopError>(
            Ok(1_usize),
            &handle,
            &session_tx,
            &mut context,
        )
        .await;
        assert!(
            !context.overlay.contains("permissions.preset"),
            "the preset the fresh layers refuse was dropped"
        );
        assert_eq!(
            context.config.runner.max_turns,
            unreachable_config().runner.max_turns,
            "the fresh session resolved on the defaults, not on the ended session's \
             configuration"
        );
        let mut said = Vec::new();
        while let Ok(update) = session_rx.try_recv() {
            said.push(update);
        }
        assert!(
            said.iter().any(|update| matches!(
                update,
                SessionUpdate::Notice { text }
                    if text.contains("could not carry into the fresh session")
                        && text.contains("it was dropped")
            )),
            "the drop is said aloud: {said:?}"
        );
        worker.join();
    }

    #[tokio::test]
    async fn a_resume_adopts_the_newest_queued_models_mode_and_turns() {
        // The adoption takes the newest published state's conversation and
        // the policy its save will land: the file's settings under the
        // queued snapshot's record, read the way the writer reconciles
        // them, so the resumed runner and the eventual write agree. The
        // snapshot pins a saver that shares the live record, so the marks
        // the live saver makes after the pin — a relabel, a mode change —
        // ride the queued publish's save as much as the pinned ones do,
        // and the resume reads them too: a resume that took only the
        // messages would seat the runner on the newest conversation with
        // the older file's model and posture.
        let dir = tempfile::tempdir().expect("sessions tempdir");
        let root = dir.path().to_path_buf();
        let b = uuid::Uuid::new_v4();
        let disk_saver =
            crate::session::SessionSaver::with_base_dir(b, "m1".to_string(), root.clone());
        disk_saver
            .save_at(
                &[dch_tui::TuiMessage::User {
                    text: "the disk turn".to_string(),
                    timestamp: chrono::Utc::now(),
                    steered: false,
                    unsent: false,
                }],
                crate::session::SessionTokens::default(),
                chrono::Utc::now(),
            )
            .expect("the disk session lands");
        disk_saver
            .save_machine(
                &[loopctl::message::Message::user("the older machine turn")],
                chrono::Utc::now(),
                0,
                crate::session::MachinePairing::Display,
            )
            .expect("the disk machine lands");
        let queued_saver = Arc::new(
            crate::session::SessionSaver::with_base_dir(b, "m1".to_string(), root.clone())
                .with_identity(b, "m2".to_string())
                .with_permission_mode(Some(dch_config::PermissionMode::ReadOnly)),
        );
        let transcript = TranscriptHandle::handle_without_writer(Arc::clone(&queued_saver));
        transcript.send(
            vec![dch_tui::TuiMessage::User {
                text: "the newer queued turn".to_string(),
                timestamp: chrono::Utc::now(),
                steered: false,
                unsent: false,
            }],
            crate::session::SessionTokens::default(),
        );
        transcript.send_machine(MachineSnapshot {
            messages: Arc::new(vec![loopctl::message::Message::user(
                "the newer engine turn",
            )]),
            saved_at: chrono::Utc::now(),
            compactions: 0,
            saver: None,
            paired: None,
        });
        // The live saver moves on after the publishes are pinned — a
        // relabel and a mode change the queued snapshots carry as marks on
        // the record they share, so the queued publish's save lands them
        // and the resume reads them with the rest.
        transcript.relabel_model("m9");
        transcript.set_permission_mode(Some(dch_config::PermissionMode::Auto));
        let mut runner = unreachable_runner().await;
        let (_, state) = TuiObserverState::new().into_observer();
        let (session_tx, _session_rx) = mpsc::unbounded_channel();
        let mut context = DriverContext {
            settled_mode: unreachable_config().runner.permission_mode,
            config: unreachable_config(),
            defaults: Arc::new(unreachable_config()),
            defaults_hash: None,
            overlay: dch_config::SessionOverlay::new(),
            flags: Arc::new(dch_config::SessionOverlay::new()),
            workdir: std::path::PathBuf::from("."),
            sessions_root: root.clone(),
            state: state.clone(),
            shutting_down: shutdown_flag(false),
            lanes: InteractiveLanes::detached(),
            overrides: RunOverrides {
                permission_named: false,
            },
        };
        let adopted = apply_session_command(
            &mut runner,
            &transcript,
            &session_tx,
            SessionCommand::Resume { id: b.to_string() },
            &mut context,
        )
        .await;
        assert!(adopted, "the saved session adopts");
        assert_eq!(
            context.config.api.model, "m9",
            "the resumed loop runs the model the queued save will land: the latest mark on the shared record"
        );
        assert_eq!(
            *context
                .lanes
                .mode_cell
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
            dch_config::PermissionMode::Auto,
            "and the gate runs the mode that save will land, as the writer would write it"
        );
        let history = state
            .machine_history
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
            .map(|cached| std::sync::Arc::clone(&cached.messages))
            .expect("the resumed runner seeds from the adopted history");
        assert!(
            format!("{history:?}").contains("the newer engine turn")
                && !format!("{history:?}").contains("the older machine turn"),
            "the queued machine half replaces the disk one: {history:?}"
        );
    }

    #[tokio::test]
    async fn a_resume_over_a_queued_display_derives_from_it_when_disk_machine_is_stale() {
        // No queued machine half is not a free keep: the disk machine
        // is re-judged against the adopted display's stamp, and one
        // that predates it reads as absent — the resume's derive walk
        // covers the difference instead of seeding the runner on a
        // history older than the conversation it is shown beside.
        let dir = tempfile::tempdir().expect("sessions tempdir");
        let root = dir.path().to_path_buf();
        let b = uuid::Uuid::new_v4();
        let disk_saver = Arc::new(crate::session::SessionSaver::with_base_dir(
            b,
            "m1".to_string(),
            root.clone(),
        ));
        disk_saver
            .save_at(
                &[dch_tui::TuiMessage::User {
                    text: "the disk turn".to_string(),
                    timestamp: chrono::Utc::now(),
                    steered: false,
                    unsent: false,
                }],
                crate::session::SessionTokens::default(),
                chrono::Utc::now(),
            )
            .expect("the disk session lands");
        disk_saver
            .save_machine(
                &[loopctl::message::Message::user("the older machine turn")],
                chrono::Utc::now(),
                0,
                crate::session::MachinePairing::Display,
            )
            .expect("the disk machine lands");
        let transcript = TranscriptHandle::handle_without_writer(Arc::clone(&disk_saver));
        transcript.send(
            vec![dch_tui::TuiMessage::User {
                text: "the newer queued turn".to_string(),
                timestamp: chrono::Utc::now(),
                steered: false,
                unsent: false,
            }],
            crate::session::SessionTokens::default(),
        );
        let mut runner = unreachable_runner().await;
        let (_, state) = TuiObserverState::new().into_observer();
        let (session_tx, _session_rx) = mpsc::unbounded_channel();
        let mut context = DriverContext {
            settled_mode: unreachable_config().runner.permission_mode,
            config: unreachable_config(),
            defaults: Arc::new(unreachable_config()),
            defaults_hash: None,
            overlay: dch_config::SessionOverlay::new(),
            flags: Arc::new(dch_config::SessionOverlay::new()),
            workdir: std::path::PathBuf::from("."),
            sessions_root: root.clone(),
            state: state.clone(),
            shutting_down: shutdown_flag(false),
            lanes: InteractiveLanes::detached(),
            overrides: RunOverrides {
                permission_named: false,
            },
        };
        let adopted = apply_session_command(
            &mut runner,
            &transcript,
            &session_tx,
            SessionCommand::Resume { id: b.to_string() },
            &mut context,
        )
        .await;
        assert!(adopted, "the saved session adopts");
        let history = state
            .machine_history
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
            .map(|cached| std::sync::Arc::clone(&cached.messages))
            .expect("the resumed runner seeds from the adopted history");
        assert!(
            format!("{history:?}").contains("the newer queued turn")
                && !format!("{history:?}").contains("the older machine turn"),
            "the runner derives from the adopted display, not from the stale \
             disk machine: {history:?}"
        );
    }

    #[tokio::test]
    async fn a_clear_after_damage_reseeds_the_config_rules_with_the_verdict() {
        // The round-4 lifecycle case: a damaged restore tightened the
        // config-rules cell, and `/clear` adopts a fresh memory —
        // clearing the verdict the tightening was keyed to. The
        // rotation re-seeds the cell from the configuration's own
        // join, so the fresh session runs the config's allows as
        // written instead of inheriting a withdrawn layer whose one
        // door — `/permissions repair` — now answers "nothing to
        // repair" against the cleared verdict.
        let dir = tempfile::tempdir().expect("sessions tempdir");
        let id = uuid::Uuid::new_v4();
        let saver = Arc::new(crate::session::SessionSaver::with_base_dir(
            id,
            "m".to_string(),
            dir.path().to_path_buf(),
        ));
        let (handle, worker) = TranscriptWorker::spawn(Arc::clone(&saver));
        let (session_tx, _session_rx) = mpsc::unbounded_channel();
        let mut config = dch_config::DchConfig::default();
        config.permissions.rules = vec![dch_config::PermissionRuleConfig {
            id: Some("allow-bash".to_string()),
            outcome: dch_config::PermissionRuleOutcome::Allow,
            tool: Some("Bash".to_string()),
            shell_prefix: None,
            path_glob: None,
        }];
        let mut context = DriverContext {
            settled_mode: config.clone().runner.permission_mode,
            config: config.clone(),
            defaults: Arc::new(config.clone()),
            defaults_hash: None,
            overlay: dch_config::SessionOverlay::new(),
            flags: Arc::new(dch_config::SessionOverlay::new()),
            workdir: std::path::PathBuf::from("."),
            sessions_root: dir.path().to_path_buf(),
            state: TuiObserverState::new().into_observer().1,
            shutting_down: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            lanes: InteractiveLanes::detached(),
            overrides: RunOverrides {
                permission_named: false,
            },
        };
        // The startup join seeds the cell; a damaged restore projects
        // it onto its tightening half — the posture the rotation must
        // not leave behind.
        *context
            .lanes
            .config_rules_cell
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = dch_loop::config_rules(&config);
        context.lanes.memory.mark_damaged();
        tighten_config_rules_cell(&context.lanes.config_rules_cell);
        assert!(
            context.lanes.memory.damage_standing(),
            "the damage verdict stands before the clear"
        );
        assert!(
            context
                .lanes
                .config_rules_cell
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .iter()
                .all(|rule| rule.outcome != dch_permissions::PermissionOutcome::Allow),
            "the damage posture withdraws the configured allow"
        );

        land_session_clear::<loopctl::error::LoopError>(
            Ok(2_usize),
            &handle,
            &session_tx,
            &mut context,
        )
        .await;

        assert!(
            !context.lanes.memory.damage_standing(),
            "the fresh adoption clears the verdict the repair door reads"
        );
        assert_eq!(
            context
                .lanes
                .config_rules_cell
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone(),
            dch_loop::config_rules(&config),
            "the cell returns to the configuration's own join — the tightening \
             died with the verdict, not with a repair that can no longer fire"
        );
        worker.join();
    }

    #[tokio::test]
    async fn a_clear_records_and_enforces_the_committed_preset_while_a_preset_command_waits() {
        // The boot config selected p1 and nothing else was committed; a
        // `/preset p2` keyed while the `/clear` waited moved the shared cell
        // to p2 before the clear advanced the generation. The fresh session
        // records and enforces one selection — the committed p1 — and the
        // cell is made to say the same: a gate seeded from the cell alone
        // would enforce p2's deny while the overlay and the running config
        // say p1, a selection the driver never accepted and refuses as stale
        // a moment later.
        let dir = tempfile::tempdir().expect("sessions tempdir");
        let id = uuid::Uuid::new_v4();
        let saver = Arc::new(crate::session::SessionSaver::with_base_dir(
            id,
            "m".to_string(),
            dir.path().to_path_buf(),
        ));
        let (handle, worker) = TranscriptWorker::spawn(Arc::clone(&saver));
        let (session_tx, _session_rx) = mpsc::unbounded_channel();
        let mut config = dch_config::DchConfig::default();
        config.permissions.preset = Some("p1".to_string());
        config.permissions.presets.insert(
            "p1".to_string(),
            dch_permissions::Preset {
                rules: vec![dch_config::PermissionRuleConfig {
                    id: None,
                    outcome: dch_config::PermissionRuleOutcome::Allow,
                    tool: Some("Bash".to_string()),
                    shell_prefix: None,
                    path_glob: None,
                }],
            },
        );
        config.permissions.presets.insert(
            "p2".to_string(),
            dch_permissions::Preset {
                rules: vec![dch_config::PermissionRuleConfig {
                    id: Some("no-push".to_string()),
                    outcome: dch_config::PermissionRuleOutcome::Deny,
                    tool: None,
                    shell_prefix: Some("git push".to_string()),
                    path_glob: None,
                }],
            },
        );
        let mut context = DriverContext {
            settled_mode: config.clone().runner.permission_mode,
            config: config.clone(),
            defaults: Arc::new(config.clone()),
            defaults_hash: None,
            overlay: dch_config::SessionOverlay::new(),
            flags: Arc::new(dch_config::SessionOverlay::new()),
            workdir: std::path::PathBuf::from("."),
            sessions_root: dir.path().to_path_buf(),
            state: TuiObserverState::new().into_observer().1,
            shutting_down: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            lanes: InteractiveLanes::detached(),
            overrides: RunOverrides {
                permission_named: false,
            },
        };
        *context
            .lanes
            .config_rules_cell
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = dch_loop::config_rules(&config);
        *context
            .lanes
            .preset_cell
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some("p2".to_string());

        land_session_clear::<loopctl::error::LoopError>(
            Ok(2_usize),
            &handle,
            &session_tx,
            &mut context,
        )
        .await;

        assert_eq!(
            context.config.permissions.preset.as_deref(),
            Some("p1"),
            "the fresh session's config resolves the committed selection"
        );
        assert!(
            !context.overlay.contains("permissions.preset"),
            "and the overlay carries no selection the committed one did not state"
        );
        assert_eq!(
            context
                .lanes
                .preset_cell
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone(),
            Some("p1".to_string()),
            "the cell says what the fresh session runs, not what a waiting command asked for"
        );
        assert_eq!(
            context
                .lanes
                .config_rules_cell
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone(),
            dch_loop::config_rules_at(&config, Some("p1")),
            "and the gate is seeded from the same selection — record and enforcement \
             cannot part at the clear"
        );
        worker.join();
    }

    #[tokio::test]
    async fn a_clear_moves_the_counters_to_the_fresh_session_and_files_the_ended_one_s_final_usage()
    {
        let dir = tempfile::tempdir().expect("sessions tempdir");
        let first = uuid::Uuid::new_v4();
        let saver = Arc::new(crate::session::SessionSaver::with_base_dir(
            first,
            "m".to_string(),
            dir.path().to_path_buf(),
        ));
        let (handle, worker) = TranscriptWorker::spawn(Arc::clone(&saver));
        let (session_tx, _session_rx) = mpsc::unbounded_channel();
        let state = TuiObserverState::new().into_observer().1;
        let mut context = DriverContext {
            settled_mode: unreachable_config().runner.permission_mode,
            config: unreachable_config(),
            defaults: Arc::new(unreachable_config()),
            defaults_hash: None,
            overlay: dch_config::SessionOverlay::new(),
            flags: Arc::new(dch_config::SessionOverlay::new()),
            workdir: std::path::PathBuf::from("."),
            sessions_root: dir.path().to_path_buf(),
            state: state.clone(),
            shutting_down: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            lanes: InteractiveLanes::detached(),
            overrides: RunOverrides {
                permission_named: false,
            },
        };
        let final_usage = crate::session::SessionTokens {
            cumulative_input: 12,
            cumulative_output: 8,
            last_input_tokens: 6,
            context_tokens: 30,
        };
        seed_token_counters(&context.state, Some(first), final_usage);
        handle.send(
            vec![dch_tui::TuiMessage::User {
                text: "A's prompt".to_string(),
                timestamp: chrono::Utc::now(),
                steered: false,
                unsent: false,
            }],
            crate::session::SessionTokens {
                cumulative_input: 7,
                cumulative_output: 3,
                last_input_tokens: 4,
                context_tokens: 20,
            },
        );

        land_session_clear::<loopctl::error::LoopError>(
            Ok(2_usize),
            &handle,
            &session_tx,
            &mut context,
        )
        .await;

        let fresh = handle.current_session_id();
        assert_ne!(fresh, first, "the fixture: the clear rotated the target");
        assert_eq!(
            *state
                .token_session
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
            Some(fresh),
            "the counters belong to the fresh session from the rotation on"
        );
        assert_eq!(
            snapshot_tokens(&context.state.tokens),
            crate::session::SessionTokens::default(),
            "and start the fresh session at zero"
        );
        handle.send_pair_as(
            Some(first),
            vec![dch_tui::TuiMessage::Assistant {
                blocks: vec![dch_tui::message::ContentBlock::Text {
                    text: "A's reply, drained after the rotation".to_string(),
                }],
                timestamp: chrono::Utc::now(),
                duration_ms: None,
            }],
            None,
            None,
        );
        handle.send_pair_as(
            Some(fresh),
            vec![dch_tui::TuiMessage::User {
                text: "B's prompt".to_string(),
                timestamp: chrono::Utc::now(),
                steered: false,
                unsent: false,
            }],
            None,
            None,
        );
        worker.join();
        let a = crate::session::load_with_meta_in(first, dir.path()).expect("A's file stands");
        assert_eq!(
            (a.tokens.cumulative_input, a.tokens.cumulative_output),
            (12, 8),
            "A's late rows carry A's final usage as the counters stood at the rotation, not the \
             last publish's"
        );
        let b = crate::session::load_with_meta_in(fresh, dir.path()).expect("B's file stands");
        assert_eq!(
            (b.tokens.cumulative_input, b.tokens.cumulative_output),
            (0, 0),
            "and B's own rows start from zero, never from A's totals"
        );
    }

    #[tokio::test]
    async fn a_live_resume_that_refused_a_saved_setting_writes_the_adopted_envelope_back() {
        let dir = tempfile::tempdir().expect("sessions tempdir");
        let root = dir.path().to_path_buf();
        let b = uuid::Uuid::new_v4();
        let mut overlay = dch_config::SessionOverlay::new();
        overlay.set("display.theme", toml::Value::String("nord".to_string()));
        overlay.set("runner.unsafe_paths", toml::Value::Boolean(true));
        crate::session::SessionSaver::with_base_dir(b, "test-model".to_string(), root.clone())
            .with_overlay(overlay)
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
        let mut runner = unreachable_runner().await;
        let (_, state) = TuiObserverState::new().into_observer();
        let (session_tx, _session_rx) = mpsc::unbounded_channel();
        let parked_saver = Arc::new(crate::session::SessionSaver::with_base_dir(
            uuid::Uuid::new_v4(),
            "m".to_string(),
            root.clone(),
        ));
        let (transcript, worker) = TranscriptWorker::spawn(parked_saver);
        let mut context = DriverContext {
            settled_mode: unreachable_config().runner.permission_mode,
            config: unreachable_config(),
            defaults: Arc::new(unreachable_config()),
            defaults_hash: None,
            overlay: dch_config::SessionOverlay::new(),
            flags: Arc::new(dch_config::SessionOverlay::new()),
            workdir: std::path::PathBuf::from("."),
            sessions_root: root.clone(),
            state,
            shutting_down: shutdown_flag(false),
            lanes: InteractiveLanes::detached(),
            overrides: RunOverrides {
                permission_named: false,
            },
        };
        assert!(
            apply_session_command(
                &mut runner,
                &transcript,
                &session_tx,
                SessionCommand::Resume { id: b.to_string() },
                &mut context,
            )
            .await,
            "the saved session adopts without its refused entry"
        );
        worker.join();
        let written =
            crate::session::load_with_meta_in(b, &root).expect("the file the writer left");
        assert!(
            !written.overlay.contains("runner.unsafe_paths"),
            "with no prompt behind it, the file already states the adoption the user was told: {:?}",
            written.overlay.entries()
        );
        assert_eq!(
            written
                .overlay
                .get("display.theme")
                .and_then(toml::Value::as_str),
            Some("nord"),
            "and keeps the session's own key"
        );
    }

    #[tokio::test]
    async fn a_failed_mode_move_after_a_clear_rolls_back_to_the_fresh_session_s_mode() {
        let dir = tempfile::tempdir().expect("sessions tempdir");
        let id = uuid::Uuid::new_v4();
        let saver = Arc::new(crate::session::SessionSaver::with_base_dir(
            id,
            "m".to_string(),
            dir.path().to_path_buf(),
        ));
        let (handle, worker) = TranscriptWorker::spawn(Arc::clone(&saver));
        let (session_tx, mut session_rx) = mpsc::unbounded_channel();
        let mut defaults = unreachable_config();
        defaults.api.fallback_model = Some(String::new());
        defaults.runner.permission_mode = dch_config::PermissionMode::Interactive;
        let mut config = defaults.clone();
        config.runner.permission_mode = dch_config::PermissionMode::Auto;
        let lanes = InteractiveLanes::detached();
        let mode_cell = Arc::clone(&lanes.mode_cell);
        let mut context = DriverContext {
            settled_mode: dch_config::PermissionMode::Auto,
            config,
            defaults: Arc::new(defaults),
            defaults_hash: None,
            overlay: dch_config::SessionOverlay::new(),
            flags: Arc::new(dch_config::SessionOverlay::new()),
            workdir: std::path::PathBuf::from("."),
            sessions_root: dir.path().to_path_buf(),
            state: TuiObserverState::new().into_observer().1,
            shutting_down: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            lanes,
            overrides: RunOverrides {
                permission_named: false,
            },
        };
        *mode_cell
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = dch_config::PermissionMode::Auto;

        land_session_clear::<loopctl::error::LoopError>(
            Ok(2_usize),
            &handle,
            &session_tx,
            &mut context,
        )
        .await;
        assert_eq!(
            context.settled_mode,
            dch_config::PermissionMode::Interactive,
            "the clear makes the fresh session's mode the settled baseline"
        );
        // The clear's own updates are checked and drained here, so the move
        // below is judged on what it sends and nothing the clear queued.
        let cleared: Vec<SessionUpdate> =
            std::iter::from_fn(|| session_rx.try_recv().ok()).collect();
        assert!(
            cleared.iter().any(|update| matches!(update,
                SessionUpdate::PermissionMode { mode }
                    if *mode == dch_config::PermissionMode::Interactive)),
            "the clear tells the display the fresh session's mode: {cleared:?}"
        );
        let generation = context.state.overlay_generation.load(Ordering::SeqCst);
        let mut runner = unreachable_runner().await;
        *mode_cell
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) =
            dch_config::PermissionMode::ReadOnly;
        move_mode(
            &mut runner,
            &handle,
            &session_tx,
            &mut context,
            ModeMove {
                mode: dch_config::PermissionMode::ReadOnly,
                stated: true,
                generation,
                defaults: None,
                defaults_hash: None,
                written: true,
                deferred: None,
            },
        )
        .await;
        assert_eq!(
            *mode_cell
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
            dch_config::PermissionMode::Interactive,
            "the failed move restores the fresh session's mode, never the ended one's"
        );
        let sent: Vec<SessionUpdate> = std::iter::from_fn(|| session_rx.try_recv().ok()).collect();
        let told = sent.iter().find_map(|update| match update {
            SessionUpdate::PermissionMode { mode } => Some(*mode),
            _ => None,
        });
        assert_eq!(
            told,
            Some(dch_config::PermissionMode::Interactive),
            "the move itself tells the display the mode it restored: {sent:?}"
        );
        assert!(
            sent.iter().any(|update| matches!(update,
                SessionUpdate::Notice { text } if text.contains("the loop kept its mode"))),
            "and names its own failure: {sent:?}"
        );
        worker.join();
    }

    #[tokio::test]
    async fn a_cleared_session_starts_with_no_remembered_rules() {
        // The memory is session state: the ended session answered
        // "allow always" on `cargo test` and "always deny" on a
        // tool, then a `/clear` landed. The fresh session must ask
        // again for both — a carried rule would auto-run work the
        // fresh conversation never approved, and the next remember
        // press would persist the carried pair into the fresh
        // session's own file, the carryover made durable.
        let dir = tempfile::tempdir().expect("sessions tempdir");
        let id = uuid::Uuid::new_v4();
        let saver = Arc::new(crate::session::SessionSaver::with_base_dir(
            id,
            "m".to_string(),
            dir.path().to_path_buf(),
        ));
        let (handle, worker) = TranscriptWorker::spawn(Arc::clone(&saver));
        let (session_tx, mut session_rx) = mpsc::unbounded_channel();
        let lanes = InteractiveLanes::detached();
        lanes.memory.adopt(
            vec![dch_tui::PermissionRule::ShellPrefix {
                prefix: "cargo test".to_string(),
            }],
            vec![dch_tui::PermissionRule::Tool {
                tool: "WebFetch".to_string(),
            }],
            false,
        );
        let mut context = DriverContext {
            settled_mode: dch_config::DchConfig::default().runner.permission_mode,
            config: dch_config::DchConfig::default(),
            defaults: Arc::new(dch_config::DchConfig::default()),
            defaults_hash: None,
            overlay: dch_config::SessionOverlay::new(),
            flags: Arc::new(dch_config::SessionOverlay::new()),
            workdir: std::path::PathBuf::from("."),
            sessions_root: dir.path().to_path_buf(),
            state: TuiObserverState::new().into_observer().1,
            shutting_down: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            lanes,
            overrides: RunOverrides {
                permission_named: false,
            },
        };
        land_session_clear::<loopctl::error::LoopError>(
            Ok(2_usize),
            &handle,
            &session_tx,
            &mut context,
        )
        .await;
        let SessionUpdate::SessionId { id: fresh, .. } =
            tokio::time::timeout(std::time::Duration::from_secs(5), session_rx.recv())
                .await
                .expect("the rotation publishes its fresh id")
                .expect("the session channel is open")
        else {
            panic!("a landed clear publishes a fresh session id first")
        };
        assert!(
            context.lanes.memory.allow_rules().is_empty(),
            "the fresh session asks again on verbs the ended session allowed"
        );
        assert!(
            context.lanes.memory.deny_rules().is_empty(),
            "the fresh session asks again on tools the ended session refused"
        );
        assert!(
            !dir.path().join(&fresh).join("permissions.json").exists(),
            "the fresh session's own file stays empty until its own press"
        );
        worker.join();
    }

    #[tokio::test]
    async fn a_cleared_session_returns_to_the_files_default_not_the_launch_flags_mode() {
        // A launch `--permission-mode` is the opened session's own
        // override, not a property of every fresh session after it:
        // the base the driver carries is flag-tainted, and a clear
        // that read it would run the fresh session under the ended
        // session's flag — while the rotated save file records no
        // override, so a resume would disagree with what it ran as.
        // The driver carries the file's own default pristine, and the
        // clear lands there, exactly the reference's chain.
        let dir = tempfile::tempdir().expect("sessions tempdir");
        let id = uuid::Uuid::new_v4();
        let saver = Arc::new(crate::session::SessionSaver::with_base_dir(
            id,
            "m".to_string(),
            dir.path().to_path_buf(),
        ));
        let (handle, _worker) = TranscriptWorker::spawn(Arc::clone(&saver));
        let (session_tx, mut session_rx) = mpsc::unbounded_channel();
        // The launch flag's mode is the opened session's own choice —
        // it lives in the overlay — while the file's own default says
        // otherwise; a clear drops the overlay and returns to it.
        let base = dch_config::DchConfig::default();
        let mut session_overlay = dch_config::SessionOverlay::new();
        session_overlay.set(
            "runner.permission_mode",
            toml::Value::String("read_only".to_string()),
        );
        let mut flag_layer = dch_config::SessionOverlay::new();
        flag_layer.set("api.model", toml::Value::String("flag-model".to_string()));
        let lanes = InteractiveLanes::detached();
        *lanes
            .mode_cell
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) =
            dch_config::PermissionMode::ReadOnly;
        let mut config = base.clone();
        config.runner.permission_mode = dch_config::PermissionMode::ReadOnly;
        let mut context = DriverContext {
            settled_mode: config.runner.permission_mode,
            config,
            defaults: Arc::new(base),
            defaults_hash: None,
            overlay: session_overlay,
            flags: Arc::new(flag_layer),
            workdir: std::path::PathBuf::from("."),
            sessions_root: dir.path().to_path_buf(),
            state: TuiObserverState::new().into_observer().1,
            shutting_down: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            lanes,
            overrides: RunOverrides {
                permission_named: true,
            },
        };
        land_session_clear::<loopctl::error::LoopError>(
            Ok(2_usize),
            &handle,
            &session_tx,
            &mut context,
        )
        .await;
        let SessionUpdate::SessionId { .. } =
            tokio::time::timeout(std::time::Duration::from_secs(5), session_rx.recv())
                .await
                .expect("the rotation publishes its fresh id")
                .expect("the session channel is open")
        else {
            panic!("a landed clear publishes a fresh session id first")
        };
        let SessionUpdate::PermissionMode { mode } =
            tokio::time::timeout(std::time::Duration::from_secs(5), session_rx.recv())
                .await
                .expect("the reset is said aloud")
                .expect("the session channel is open")
        else {
            panic!("a landed clear publishes the mode the fresh session runs under")
        };
        assert_eq!(
            mode,
            dch_config::PermissionMode::Auto,
            "the fresh session runs the file's default, not the flag's mode"
        );
        assert_eq!(
            context.config.runner.permission_mode,
            dch_config::PermissionMode::Auto,
            "the loop's own config carries the file's default"
        );
        assert_eq!(
            *context
                .lanes
                .mode_cell
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
            dch_config::PermissionMode::Auto,
            "the gate's shared cell lands on the file's default"
        );
    }

    #[tokio::test]
    async fn a_sessions_listing_carries_the_saved_sessions_newest_first() {
        // The `/sessions` ask, driven end to end: the driver lists the
        // sessions root it holds and hands the catalog back newest
        // first — the older session saved earlier, the newer later,
        // and the picker's first row is the newer one.
        let dir = tempfile::tempdir().expect("sessions tempdir");
        let older = uuid::Uuid::new_v4();
        let newer = uuid::Uuid::new_v4();
        for (id, model, stamp) in [
            (
                older,
                "older-model",
                chrono::Utc::now() - chrono::Duration::hours(2),
            ),
            (newer, "newer-model", chrono::Utc::now()),
        ] {
            let saver = crate::session::SessionSaver::with_base_dir(
                id,
                model.to_string(),
                dir.path().to_path_buf(),
            );
            saver
                .save_at(
                    &[dch_tui::TuiMessage::User {
                        text: "the saved turn".to_string(),
                        timestamp: stamp,
                        steered: false,
                        unsent: false,
                    }],
                    crate::session::SessionTokens::default(),
                    stamp,
                )
                .expect("the saved session lands");
        }
        let runner = unreachable_runner().await;
        let (_, state) = TuiObserverState::new().into_observer();
        let (submit_tx, submit_rx) = mpsc::unbounded_channel();
        let (session_tx, mut session_rx) = mpsc::unbounded_channel();
        submit_tx
            .send(Submission::Command {
                command: SessionCommand::ListSessions,
            })
            .expect("driver channel open");
        drop(submit_tx);
        let driver = tokio::spawn(Box::pin(run_driver_loop(
            runner,
            submit_rx,
            DriverContext {
                settled_mode: unreachable_config().runner.permission_mode,
                config: unreachable_config(),
                defaults: Arc::new(unreachable_config()),
                defaults_hash: None,
                overlay: dch_config::SessionOverlay::new(),
                flags: Arc::new(dch_config::SessionOverlay::new()),
                workdir: std::path::PathBuf::from("."),
                sessions_root: dir.path().to_path_buf(),
                state,
                shutting_down: shutdown_flag(false),
                lanes: InteractiveLanes::detached(),
                overrides: RunOverrides {
                    permission_named: false,
                },
            },
            TranscriptWorker::spawn(Arc::new(crate::session::SessionSaver::with_base_dir(
                uuid::Uuid::new_v4(),
                "m".to_string(),
                dir.path().to_path_buf(),
            )))
            .0,
            session_tx,
            Vec::new(),
        )));
        let update = tokio::time::timeout(std::time::Duration::from_secs(5), session_rx.recv())
            .await
            .expect("the catalog is published")
            .expect("the session channel is open when the listing lands");
        let SessionUpdate::SessionCatalog { rows } = update else {
            panic!("a listing answers with the catalog, got {update:?}")
        };
        assert_eq!(rows.len(), 2, "both saved sessions list: {rows:?}");
        assert_eq!(
            rows.first()
                .and_then(|row| uuid::Uuid::parse_str(&row.id).ok()),
            Some(newer),
            "the newest session is the picker's first row"
        );
        assert_eq!(rows[1].model, "older-model", "each row carries its model");
        let _ = driver.await;
    }

    #[tokio::test]
    async fn a_resume_command_rebuilds_on_the_saved_history_and_takes_its_file() {
        // The live swap, driven end to end: the driver loads the saved pair
        // from the sessions root it holds, rebuilds the runner on the
        // restored history, retargets the save target onto the session's own
        // file, and publishes the loaded transcript back so the display can
        // re-seed. The handle's saver ends on the resumed id — the file the
        // next save writes.
        let dir = tempfile::tempdir().expect("sessions tempdir");
        let id = uuid::Uuid::new_v4();
        let saver = Arc::new(crate::session::SessionSaver::with_base_dir(
            id,
            "saved-model".to_string(),
            dir.path().to_path_buf(),
        ));
        let now = chrono::Utc::now();
        let conversation = vec![dch_tui::TuiMessage::User {
            text: "the saved turn".to_string(),
            timestamp: now,
            steered: false,
            unsent: false,
        }];
        let tokens = crate::session::SessionTokens {
            cumulative_input: 21,
            cumulative_output: 13,
            last_input_tokens: 5,
            context_tokens: 8,
        };
        saver
            .save_at(&conversation, tokens, now)
            .expect("the saved session lands");
        let (handle, worker) = TranscriptWorker::spawn(Arc::clone(&saver));

        let runner = unreachable_runner().await;
        let (_, state) = TuiObserverState::new().into_observer();
        let (submit_tx, submit_rx) = mpsc::unbounded_channel();
        let (session_tx, mut session_rx) = mpsc::unbounded_channel();
        submit_tx
            .send(Submission::Command {
                command: SessionCommand::Resume { id: id.to_string() },
            })
            .expect("driver channel open");
        drop(submit_tx);
        let driver = tokio::spawn(Box::pin(run_driver_loop(
            runner,
            submit_rx,
            DriverContext {
                settled_mode: unreachable_config().runner.permission_mode,
                config: unreachable_config(),
                defaults: Arc::new(unreachable_config()),
                defaults_hash: None,
                overlay: dch_config::SessionOverlay::new(),
                flags: Arc::new(dch_config::SessionOverlay::new()),
                workdir: std::path::PathBuf::from("."),
                sessions_root: dir.path().to_path_buf(),
                state,
                shutting_down: shutdown_flag(false),
                lanes: InteractiveLanes::detached(),
                overrides: RunOverrides {
                    permission_named: false,
                },
            },
            handle.clone(),
            session_tx,
            Vec::new(),
        )));
        let update = crate::tui::test_support::next_update(&mut session_rx).await;
        let SessionUpdate::Resumed {
            id: resumed_id,
            transcript,
            tokens: resumed_tokens,
            ..
        } = update
        else {
            panic!("a resume publishes the loaded transcript, got {update:?}");
        };
        assert_eq!(resumed_id, id.to_string());
        assert_eq!(
            resumed_tokens.cumulative_input, 21,
            "the accounting continues the saved session's count"
        );
        assert!(
            transcript.iter().any(|message| matches!(
                message,
                dch_tui::TuiMessage::User { text, .. } if text == "the saved turn"
            )),
            "the loaded transcript carries the saved turn: {transcript:?}"
        );
        let _ = driver.await;
        worker.join();
        let saving = handle
            .saver
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        assert_eq!(
            saving.session_id(),
            id,
            "later saves write the resumed session's own file"
        );
    }

    #[tokio::test]
    async fn a_resume_publishes_the_adopted_machine_under_the_resumed_session() {
        // The ordering the seam demands, with distinct ids so it cannot
        // hide behind a shared one: the save target retargets onto the
        // resumed session before the adopted machine publishes, so the
        // snapshot pins the resumed session's saver and the write lands
        // beside its transcript — never under the outgoing session the
        // driver is leaving, whose newer machine stamp would hand a
        // later resume the wrong pair.
        let dir = tempfile::tempdir().expect("sessions tempdir");
        let outgoing = uuid::Uuid::new_v4();
        let target = uuid::Uuid::new_v4();
        let saver = Arc::new(crate::session::SessionSaver::with_base_dir(
            outgoing,
            "outgoing-model".to_string(),
            dir.path().to_path_buf(),
        ));
        let target_saver = crate::session::SessionSaver::with_base_dir(
            target,
            "saved-model".to_string(),
            dir.path().to_path_buf(),
        );
        let now = chrono::Utc::now();
        target_saver
            .save_at(
                &[dch_tui::TuiMessage::User {
                    text: "the saved turn".to_string(),
                    timestamp: now,
                    steered: false,
                    unsent: false,
                }],
                crate::session::SessionTokens::default(),
                now,
            )
            .expect("the saved session lands");
        let (handle, worker) = TranscriptWorker::spawn(Arc::clone(&saver));

        let runner = unreachable_runner().await;
        let (_, state) = TuiObserverState::new().into_observer();
        let state_after = state.clone();
        let (submit_tx, submit_rx) = mpsc::unbounded_channel();
        let (session_tx, mut session_rx) = mpsc::unbounded_channel();
        submit_tx
            .send(Submission::Command {
                command: SessionCommand::Resume {
                    id: target.to_string(),
                },
            })
            .expect("driver channel open");
        drop(submit_tx);
        let driver = tokio::spawn(Box::pin(run_driver_loop(
            runner,
            submit_rx,
            DriverContext {
                settled_mode: unreachable_config().runner.permission_mode,
                config: unreachable_config(),
                defaults: Arc::new(unreachable_config()),
                defaults_hash: None,
                overlay: dch_config::SessionOverlay::new(),
                flags: Arc::new(dch_config::SessionOverlay::new()),
                workdir: std::path::PathBuf::from("."),
                sessions_root: dir.path().to_path_buf(),
                state,
                shutting_down: shutdown_flag(false),
                lanes: InteractiveLanes::detached(),
                overrides: RunOverrides {
                    permission_named: false,
                },
            },
            handle.clone(),
            session_tx,
            Vec::new(),
        )));
        let update = crate::tui::test_support::next_update(&mut session_rx).await;
        assert!(
            matches!(update, SessionUpdate::Resumed { .. }),
            "the resume lands, got {update:?}"
        );
        let _ = driver.await;
        worker.join();
        assert!(
            dir.path()
                .join(target.to_string())
                .join("machine.json")
                .is_file(),
            "the adopted machine lands beside the resumed session's transcript"
        );
        let cached = state_after
            .machine_history
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
            .expect("the resume stored the adopted history");
        assert_eq!(
            cached.session,
            Some(target),
            "stored under the resumed session"
        );
        assert!(
            !dir.path()
                .join(outgoing.to_string())
                .join("machine.json")
                .exists(),
            "the outgoing session never receives the resumed machine"
        );
    }

    #[tokio::test]
    async fn a_resume_that_cannot_load_notices_and_keeps_the_loop() {
        // A well-formed id with no saved session behind it: the driver says
        // so on the notice lane, and the conversation it holds stands — no
        // session id is published, nothing is rotated.
        let dir = tempfile::tempdir().expect("sessions tempdir");
        let runner = unreachable_runner().await;
        let (_, state) = TuiObserverState::new().into_observer();
        let (submit_tx, submit_rx) = mpsc::unbounded_channel();
        let (session_tx, mut session_rx) = mpsc::unbounded_channel();
        submit_tx
            .send(Submission::Command {
                command: SessionCommand::Resume {
                    id: uuid::Uuid::new_v4().to_string(),
                },
            })
            .expect("driver channel open");
        drop(submit_tx);
        let driver = tokio::spawn(Box::pin(run_driver_loop(
            runner,
            submit_rx,
            DriverContext {
                settled_mode: dch_config::DchConfig::default().runner.permission_mode,
                config: dch_config::DchConfig::default(),
                defaults: Arc::new(dch_config::DchConfig::default()),
                defaults_hash: None,
                overlay: dch_config::SessionOverlay::new(),
                flags: Arc::new(dch_config::SessionOverlay::new()),
                workdir: std::path::PathBuf::from("."),
                sessions_root: dir.path().to_path_buf(),
                state,
                shutting_down: shutdown_flag(false),
                lanes: InteractiveLanes::detached(),
                overrides: RunOverrides {
                    permission_named: false,
                },
            },
            parked_transcript(),
            session_tx,
            Vec::new(),
        )));
        let update = tokio::time::timeout(std::time::Duration::from_secs(5), session_rx.recv())
            .await
            .expect("a notice is published")
            .expect("the session channel is open when the refusal lands");
        let SessionUpdate::Notice { text } = update else {
            panic!("an unloadable resume posts a notice, got {update:?}");
        };
        assert!(
            text.contains("could not be loaded"),
            "the notice says what stood: {text}"
        );
        let _ = driver.await;
    }

    #[tokio::test]
    async fn a_live_resume_adopts_the_saved_sessions_model_through_its_profile() {
        // The startup rule, kept on the live path: a resumed session
        // continues on the model it last ran, resolved through its
        // `[[models]]` entry — the profile's window is what the rebuilt
        // engine measures — and the run's effort flag goes back on top
        // of whatever the entry states, exactly as the boot order does.
        let dir = tempfile::tempdir().expect("sessions tempdir");
        let id = uuid::Uuid::new_v4();
        let saver = crate::session::SessionSaver::with_base_dir(
            id,
            "saved-model".to_string(),
            dir.path().to_path_buf(),
        );
        let now = chrono::Utc::now();
        saver
            .save_at(
                &[dch_tui::TuiMessage::User {
                    text: "the saved turn".to_string(),
                    timestamp: now,
                    steered: false,
                    unsent: false,
                }],
                crate::session::SessionTokens::default(),
                now,
            )
            .expect("the saved session lands");
        let mut runner = unreachable_runner().await;
        let (_, state) = TuiObserverState::new().into_observer();
        let (session_tx, _session_rx) = mpsc::unbounded_channel();
        let mut base = unreachable_config();
        base.models = vec![dch_config::ModelProfile {
            model: "saved-model".to_string(),
            context_window: Some(123_456),
            reasoning_effort: Some("high".to_string()),
            ..dch_config::ModelProfile::default()
        }];
        let window_probe = state.clone();
        let mut flag_layer = dch_config::SessionOverlay::new();
        flag_layer.set(
            "api.reasoning_effort",
            toml::Value::String("low".to_string()),
        );
        let mut context = DriverContext {
            settled_mode: unreachable_config().runner.permission_mode,
            config: unreachable_config(),
            defaults: Arc::new(base),
            defaults_hash: None,
            overlay: dch_config::SessionOverlay::new(),
            flags: Arc::new(flag_layer),
            workdir: std::path::PathBuf::from("."),
            sessions_root: dir.path().to_path_buf(),
            state,
            shutting_down: shutdown_flag(false),
            lanes: InteractiveLanes::detached(),
            overrides: RunOverrides {
                permission_named: false,
            },
        };
        let transcript = parked_transcript();
        apply_session_command(
            &mut runner,
            &transcript,
            &session_tx,
            SessionCommand::Resume { id: id.to_string() },
            &mut context,
        )
        .await;
        assert_eq!(
            context.config.api.model, "saved-model",
            "the resumed session's own model is adopted"
        );
        assert_eq!(
            context.config.api.context_window,
            Some(123_456),
            "the adoption resolves through the entry's profile"
        );
        assert_eq!(
            context.config.api.reasoning_effort.as_deref(),
            Some("low"),
            "the run's flag outranks the adopted entry's dial"
        );
        assert_eq!(
            window_probe.context_window.load(Ordering::SeqCst),
            123_456,
            "the context bar measures the adopted model's own window"
        );
    }

    #[tokio::test]
    async fn a_live_resume_adopts_the_resumed_sessions_remembered_rules_wholesale() {
        // The memory is session state: session A answered "allow
        // always" on `cargo test`, then the user resumes session B
        // live. A's rule must not ride into B — B's own pair replaces
        // the memory wholesale, exactly what adoption promises. The
        // drift shape: the next dispatch in B would auto-run under a
        // rule B never made, and the persist hook would write A's
        // carried pair into B's permissions.json — the carryover made
        // durable on disk.
        let dir = tempfile::tempdir().expect("sessions tempdir");
        let root = dir.path().to_path_buf();
        let a = uuid::Uuid::new_v4();
        let b = uuid::Uuid::new_v4();
        for (id, prefix) in [a, b].iter().zip(["cargo test", "cargo build"]) {
            let saver = crate::session::SessionSaver::with_base_dir(
                *id,
                "test-model".to_string(),
                root.clone(),
            );
            saver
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
                .expect("the saved session lands");
            saver
                .save_permissions(
                    &[dch_tui::PermissionRule::ShellPrefix {
                        prefix: prefix.to_string(),
                    }],
                    &[],
                    false,
                )
                .expect("the remembered pair saves");
        }
        let mut runner = unreachable_runner().await;
        let (_, state) = TuiObserverState::new().into_observer();
        let (session_tx, _session_rx) = mpsc::unbounded_channel();
        let mut context = DriverContext {
            settled_mode: unreachable_config().runner.permission_mode,
            config: unreachable_config(),
            defaults: Arc::new(unreachable_config()),
            defaults_hash: None,
            overlay: dch_config::SessionOverlay::new(),
            flags: Arc::new(dch_config::SessionOverlay::new()),
            workdir: std::path::PathBuf::from("."),
            sessions_root: root.clone(),
            state,
            shutting_down: shutdown_flag(false),
            lanes: InteractiveLanes::detached(),
            overrides: RunOverrides {
                permission_named: false,
            },
        };
        // Session A is live and has remembered its verb — the state the
        // resume must replace, not keep.
        context.lanes.memory.adopt(
            vec![dch_tui::PermissionRule::ShellPrefix {
                prefix: "cargo test".to_string(),
            }],
            vec![],
            false,
        );
        // One root, the production shape: the save cell the resume
        // retargets reads the same base the load read, so the
        // adoption's `load_permissions` lands on B's own sibling.
        let parked_saver = Arc::new(crate::session::SessionSaver::with_base_dir(
            uuid::Uuid::new_v4(),
            "m".to_string(),
            root.clone(),
        ));
        let (transcript, worker) = TranscriptWorker::spawn(parked_saver);
        apply_session_command(
            &mut runner,
            &transcript,
            &session_tx,
            SessionCommand::Resume { id: b.to_string() },
            &mut context,
        )
        .await;
        assert_eq!(
            context.lanes.memory.allow_rules(),
            vec![dch_tui::PermissionRule::ShellPrefix {
                prefix: "cargo build".to_string(),
            }],
            "the resumed session's own pair replaces the previous session's wholesale"
        );
        worker.join();
    }

    #[tokio::test]
    async fn a_live_resume_of_a_damaged_permissions_sibling_fails_closed() {
        // The reviewer's case on the live-resume path: session B saved a
        // standing deny and ran auto, its permissions sibling is then
        // damaged on disk, and the resume must not come back as a quiet
        // empty memory under a mode that never asks. The verdict adopts
        // nothing, the cell moves from the standing auto to the asking
        // posture, the notice names the damage, and the Resumed update
        // publishes the enforced mode — the display never shows a
        // posture the gate does not run.
        let dir = tempfile::tempdir().expect("sessions tempdir");
        let root = dir.path().to_path_buf();
        let b = uuid::Uuid::new_v4();
        let saver =
            crate::session::SessionSaver::with_base_dir(b, "test-model".to_string(), root.clone());
        saver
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
            .expect("the saved session lands");
        saver
            .save_permissions(
                &[],
                &[dch_tui::PermissionRule::ShellPrefix {
                    prefix: "cargo publish".to_string(),
                }],
                false,
            )
            .expect("the deny saves");
        let path = root.join(b.to_string()).join("permissions.json");
        let intact = std::fs::read_to_string(&path).expect("the sibling reads");
        let cut = intact.len().saturating_sub(3);
        std::fs::write(&path, intact.get(..cut).unwrap_or("")).expect("the damaged sibling writes");
        let mut runner = unreachable_runner().await;
        let (_, state) = TuiObserverState::new().into_observer();
        let (session_tx, mut session_rx) = mpsc::unbounded_channel();
        // The target resolves against defaults that configure an allow and
        // a deny: a damaged restore takes the target's own rules with the
        // allows dropped, so the configured allow would cover the asking
        // posture the fallback moves the cell to, and the deny survives it.
        let mut defaults = unreachable_config();
        defaults.permissions.rules = vec![
            dch_config::PermissionRuleConfig {
                id: Some("allow-bash".to_string()),
                outcome: dch_config::PermissionRuleOutcome::Allow,
                tool: Some("Bash".to_string()),
                shell_prefix: None,
                path_glob: None,
            },
            dch_config::PermissionRuleConfig {
                id: Some("deny-env".to_string()),
                outcome: dch_config::PermissionRuleOutcome::Deny,
                tool: Some("Write".to_string()),
                shell_prefix: None,
                path_glob: None,
            },
        ];
        let mut context = DriverContext {
            settled_mode: defaults.clone().runner.permission_mode,
            config: defaults.clone(),
            defaults: Arc::new(defaults),
            defaults_hash: None,
            overlay: dch_config::SessionOverlay::new(),
            flags: Arc::new(dch_config::SessionOverlay::new()),
            workdir: std::path::PathBuf::from("."),
            sessions_root: root.clone(),
            state,
            shutting_down: shutdown_flag(false),
            lanes: InteractiveLanes::detached(),
            overrides: RunOverrides {
                permission_named: false,
            },
        };
        // The outgoing cell holds the ended session's rules as the gate
        // ran them; the damaged restore replaces it from the target's.
        *context
            .lanes
            .config_rules_cell
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) =
            dch_loop::config_rules(&unreachable_config());
        let parked_saver = Arc::new(crate::session::SessionSaver::with_base_dir(
            uuid::Uuid::new_v4(),
            "m".to_string(),
            root.clone(),
        ));
        let (transcript, worker) = TranscriptWorker::spawn(parked_saver);
        apply_session_command(
            &mut runner,
            &transcript,
            &session_tx,
            SessionCommand::Resume { id: b.to_string() },
            &mut context,
        )
        .await;
        assert!(
            context.lanes.memory.allow_rules().is_empty()
                && context.lanes.memory.deny_rules().is_empty(),
            "a damaged sibling adopts nothing — the deny is not silently gone"
        );
        assert_eq!(
            *context
                .lanes
                .mode_cell
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
            dch_config::PermissionMode::Interactive,
            "the auto the session stood on fails closed to the asking posture"
        );
        let mut damage_notice = None;
        let mut resumed_mode = None;
        // The dispatch publishes on the lane before it returns, so the
        // queue is read without waiting: a missing update fails here
        // instead of parking on a channel whose sender never closes.
        while let Ok(update) = session_rx.try_recv() {
            match update {
                SessionUpdate::Notice { text } => damage_notice = Some(text),
                SessionUpdate::Resumed {
                    permission_mode, ..
                } => resumed_mode = Some(permission_mode),
                _ => {}
            }
        }
        let notice = damage_notice.expect("the damage is said aloud on the notice lane");
        assert!(
            notice.contains("damaged"),
            "the notice names the damage: {notice}"
        );
        assert_eq!(
            resumed_mode,
            Some(dch_config::PermissionMode::Interactive),
            "the resumed display publishes the enforced posture, never the standing auto"
        );
        assert_eq!(
            context.config.runner.permission_mode,
            dch_config::PermissionMode::Interactive,
            "the retained config names the enforced mode — a later failed /mode \
             rebuild rolls back to it, never to the standing auto"
        );
        let remaining = context
            .lanes
            .config_rules_cell
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        assert!(
            remaining
                .iter()
                .all(|rule| rule.outcome != dch_permissions::PermissionOutcome::Allow),
            "a damaged restore drops the configured allows — they would cover the ask: {remaining:?}"
        );
        assert!(
            remaining
                .iter()
                .any(|rule| rule.outcome == dch_permissions::PermissionOutcome::Block),
            "the target's configured tightening half stays"
        );
        worker.join();
    }

    #[tokio::test]
    async fn a_healthy_resume_after_damage_returns_the_config_rules_with_the_verdict() {
        // The round-4 lifecycle case on the resume lane: the damaged
        // session's restore tightened the config-rules cell, and the
        // healthy session adopted after it replaces the memory —
        // verdict included. The healthy adoption re-seeds the cell
        // from the configuration's own join, so the damage posture
        // cannot outlive the verdict that keyed it: the config's
        // allows are in force for the healthy session, and the
        // repair door the posture left standing now answers
        // "nothing to repair".
        let dir = tempfile::tempdir().expect("sessions tempdir");
        let root = dir.path().to_path_buf();
        let b = uuid::Uuid::new_v4();
        let damaged_saver =
            crate::session::SessionSaver::with_base_dir(b, "test-model".to_string(), root.clone());
        damaged_saver
            .save_at(
                &[dch_tui::TuiMessage::User {
                    text: "the damaged session's turn".to_string(),
                    timestamp: chrono::Utc::now(),
                    steered: false,
                    unsent: false,
                }],
                crate::session::SessionTokens::default(),
                chrono::Utc::now(),
            )
            .expect("the damaged session lands");
        damaged_saver
            .save_permissions(&[], &[], false)
            .expect("the intact sibling saves");
        let damaged_path = root.join(b.to_string()).join("permissions.json");
        let intact = std::fs::read_to_string(&damaged_path).expect("the sibling reads");
        let cut = intact.len().saturating_sub(3);
        std::fs::write(&damaged_path, intact.get(..cut).unwrap_or(""))
            .expect("the damaged sibling writes");
        let c = uuid::Uuid::new_v4();
        let healthy_saver =
            crate::session::SessionSaver::with_base_dir(c, "test-model".to_string(), root.clone());
        healthy_saver
            .save_at(
                &[dch_tui::TuiMessage::User {
                    text: "the healthy session's turn".to_string(),
                    timestamp: chrono::Utc::now(),
                    steered: false,
                    unsent: false,
                }],
                crate::session::SessionTokens::default(),
                chrono::Utc::now(),
            )
            .expect("the healthy session lands");
        healthy_saver
            .save_permissions(
                &[dch_tui::PermissionRule::ShellPrefix {
                    prefix: "cargo build".to_string(),
                }],
                &[],
                false,
            )
            .expect("the healthy sibling saves");
        let mut runner = unreachable_runner().await;
        let (_, state) = TuiObserverState::new().into_observer();
        let (session_tx, _session_rx) = mpsc::unbounded_channel();
        let mut config = unreachable_config();
        config.permissions.rules = vec![dch_config::PermissionRuleConfig {
            id: Some("allow-bash".to_string()),
            outcome: dch_config::PermissionRuleOutcome::Allow,
            tool: Some("Bash".to_string()),
            shell_prefix: None,
            path_glob: None,
        }];
        let mut context = DriverContext {
            settled_mode: config.clone().runner.permission_mode,
            config: config.clone(),
            defaults: Arc::new(config.clone()),
            defaults_hash: None,
            overlay: dch_config::SessionOverlay::new(),
            flags: Arc::new(dch_config::SessionOverlay::new()),
            workdir: std::path::PathBuf::from("."),
            sessions_root: root.clone(),
            state,
            shutting_down: shutdown_flag(false),
            lanes: InteractiveLanes::detached(),
            overrides: RunOverrides {
                permission_named: false,
            },
        };
        // The startup join seeds the cell before the damaged resume
        // projects it onto its tightening half.
        *context
            .lanes
            .config_rules_cell
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = dch_loop::config_rules(&config);
        let parked_saver = Arc::new(crate::session::SessionSaver::with_base_dir(
            uuid::Uuid::new_v4(),
            "m".to_string(),
            root.clone(),
        ));
        let (transcript, worker) = TranscriptWorker::spawn(parked_saver);
        apply_session_command(
            &mut runner,
            &transcript,
            &session_tx,
            SessionCommand::Resume { id: b.to_string() },
            &mut context,
        )
        .await;
        assert!(
            context.lanes.memory.damage_standing(),
            "the damaged resume arms the posture"
        );
        assert!(
            context
                .lanes
                .config_rules_cell
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .iter()
                .all(|rule| rule.outcome != dch_permissions::PermissionOutcome::Allow),
            "the damaged restore withdraws the configured allow"
        );

        apply_session_command(
            &mut runner,
            &transcript,
            &session_tx,
            SessionCommand::Resume { id: c.to_string() },
            &mut context,
        )
        .await;

        assert!(
            !context.lanes.memory.damage_standing(),
            "the healthy adoption replaces the verdict wholesale"
        );
        assert_eq!(
            context
                .lanes
                .config_rules_cell
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone(),
            dch_loop::config_rules(&config),
            "the healthy resume returns the cell to the configuration's own join — \
             the earlier damage cannot withdraw the config layer from this session"
        );
        worker.join();
    }

    /// A driver parked on p1 with two sessions on disk: one that selected
    /// p2 and saved, one that selected nothing.
    ///
    /// The resume lane's fixture: the ended session runs p1 with the gate
    /// seeded from it, and the two targets sit under `root` — `own` saved
    /// with `permissions.preset = p2` on its layer, `plain` saved bare.
    /// p1 allows Bash; p2 denies `git push`.
    async fn preset_resume_harness(
        root: &std::path::Path,
    ) -> (
        dch_loop::Runner,
        DriverContext,
        TranscriptHandle,
        dch_config::DchConfig,
        uuid::Uuid,
        uuid::Uuid,
    ) {
        let own = uuid::Uuid::new_v4();
        let mut selection = dch_config::SessionOverlay::new();
        selection.set("permissions.preset", toml::Value::String("p2".to_string()));
        let saver = crate::session::SessionSaver::with_base_dir(
            own,
            "test-model".to_string(),
            root.to_path_buf(),
        )
        .with_overlay(selection);
        saver
            .save_at(
                &[dch_tui::TuiMessage::User {
                    text: "the session that selected p2".to_string(),
                    timestamp: chrono::Utc::now(),
                    steered: false,
                    unsent: false,
                }],
                crate::session::SessionTokens::default(),
                chrono::Utc::now(),
            )
            .expect("the selecting session lands");
        saver
            .save_permissions(
                &[dch_tui::PermissionRule::ShellPrefix {
                    prefix: "cargo build".to_string(),
                }],
                &[],
                false,
            )
            .expect("the healthy sibling saves");
        let plain = uuid::Uuid::new_v4();
        crate::session::SessionSaver::with_base_dir(
            plain,
            "test-model".to_string(),
            root.to_path_buf(),
        )
        .save_at(
            &[dch_tui::TuiMessage::User {
                text: "the session that selected nothing".to_string(),
                timestamp: chrono::Utc::now(),
                steered: false,
                unsent: false,
            }],
            crate::session::SessionTokens::default(),
            chrono::Utc::now(),
        )
        .expect("the plain session lands");
        let runner = unreachable_runner().await;
        let (_, state) = TuiObserverState::new().into_observer();
        let mut config = unreachable_config();
        config.permissions.preset = Some("p1".to_string());
        config.permissions.presets.insert(
            "p1".to_string(),
            dch_permissions::Preset {
                rules: vec![dch_config::PermissionRuleConfig {
                    id: None,
                    outcome: dch_config::PermissionRuleOutcome::Allow,
                    tool: Some("Bash".to_string()),
                    shell_prefix: None,
                    path_glob: None,
                }],
            },
        );
        config.permissions.presets.insert(
            "p2".to_string(),
            dch_permissions::Preset {
                rules: vec![
                    dch_config::PermissionRuleConfig {
                        id: Some("no-push".to_string()),
                        outcome: dch_config::PermissionRuleOutcome::Deny,
                        tool: None,
                        shell_prefix: Some("git push".to_string()),
                        path_glob: None,
                    },
                    dch_config::PermissionRuleConfig {
                        id: Some("p2-allow".to_string()),
                        outcome: dch_config::PermissionRuleOutcome::Allow,
                        tool: None,
                        shell_prefix: Some("cargo test".to_string()),
                        path_glob: None,
                    },
                ],
            },
        );
        let mut live_overlay = dch_config::SessionOverlay::new();
        live_overlay.set("permissions.preset", toml::Value::String("p1".to_string()));
        let context = DriverContext {
            settled_mode: config.clone().runner.permission_mode,
            config: config.clone(),
            defaults: Arc::new(config.clone()),
            defaults_hash: None,
            overlay: live_overlay,
            flags: Arc::new(dch_config::SessionOverlay::new()),
            workdir: std::path::PathBuf::from("."),
            sessions_root: root.to_path_buf(),
            state,
            shutting_down: shutdown_flag(false),
            lanes: InteractiveLanes::detached(),
            overrides: RunOverrides {
                permission_named: false,
            },
        };
        *context
            .lanes
            .config_rules_cell
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) =
            dch_loop::config_rules_at(&config, Some("p1"));
        *context
            .lanes
            .preset_cell
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some("p1".to_string());
        let parked_saver = Arc::new(crate::session::SessionSaver::with_base_dir(
            uuid::Uuid::new_v4(),
            "m".to_string(),
            root.to_path_buf(),
        ));
        let transcript = TranscriptWorker::spawn(parked_saver).0;
        (runner, context, transcript, config, own, plain)
    }

    /// The selection cell and the rules cell as they stand.
    fn selection_and_rules(
        context: &DriverContext,
    ) -> (Option<String>, Vec<dch_permissions::Rule>) {
        (
            context
                .lanes
                .preset_cell
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone(),
            context
                .lanes
                .config_rules_cell
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone(),
        )
    }

    #[tokio::test]
    async fn a_live_resume_re_seeds_the_gate_from_the_target_s_own_resolved_preset() {
        // The preset the adoption enforces is the target's own, resolved:
        // a session that selected p2 and saved carries it, and the gate
        // re-seeds from p2 — the ended session's p1 does not stay in the
        // cell while the adopted config names p2. The earlier carry-over
        // of the ended session's selection is gone: it wrote that
        // selection into the target's saver, so the same session ran two
        // ways by the route it was opened.
        let dir = tempfile::tempdir().expect("sessions tempdir");
        let root = dir.path().to_path_buf();
        let (session_tx, _session_rx) = mpsc::unbounded_channel();
        let (mut runner, mut context, transcript, config, own, _plain) =
            preset_resume_harness(&root).await;
        apply_session_command(
            &mut runner,
            &transcript,
            &session_tx,
            SessionCommand::Resume {
                id: own.to_string(),
            },
            &mut context,
        )
        .await;
        assert_eq!(
            context.config.permissions.preset.as_deref(),
            Some("p2"),
            "the target's own selection is the adopted config's"
        );
        let (selection, rules) = selection_and_rules(&context);
        assert_eq!(
            selection,
            Some("p2".to_string()),
            "and the selection cell follows the adopted config, not the ended session"
        );
        assert_eq!(
            rules,
            dch_loop::config_rules_at(&config, Some("p2")),
            "the gate re-seeds from the target's preset — its deny is in force"
        );
    }

    #[tokio::test]
    async fn a_live_resume_into_a_session_without_a_preset_follows_the_defaults_and_records_none() {
        // A target that never selected a preset follows the defaults' —
        // the cell and the gate say so, as a direct launch of it would —
        // and the ended session's selection is neither enforced nor
        // recorded as the target's own. `/clear`, which the README
        // documents separately, keeps its carry-over.
        let dir = tempfile::tempdir().expect("sessions tempdir");
        let root = dir.path().to_path_buf();
        let (session_tx, _session_rx) = mpsc::unbounded_channel();
        let (mut runner, mut context, transcript, config, _own, plain) =
            preset_resume_harness(&root).await;
        apply_session_command(
            &mut runner,
            &transcript,
            &session_tx,
            SessionCommand::Resume {
                id: plain.to_string(),
            },
            &mut context,
        )
        .await;
        assert_eq!(
            context.config.permissions.preset.as_deref(),
            Some("p1"),
            "a target that selected nothing follows the defaults' preset"
        );
        let (selection, rules) = selection_and_rules(&context);
        assert_eq!(
            selection,
            Some("p1".to_string()),
            "the cell follows — the ended session's p1 stays only because it is the defaults'"
        );
        assert_eq!(
            rules,
            dch_loop::config_rules_at(&config, Some("p1")),
            "and the gate reads the defaults' preset, as a direct launch of it would"
        );
        assert_eq!(
            context.overlay.get("permissions.preset"),
            None,
            "with nothing recorded as the target's own choice: {:?}",
            context.overlay.entries()
        );
    }

    #[tokio::test]
    async fn a_damaged_resume_seeds_the_gate_with_the_target_preset_s_denies_before_tightening() {
        // p2 denies `git push` and allows nothing. A damaged restore used
        // to keep the outgoing cell's rules with the allows dropped, so
        // none of the target preset's denies reached the gate while the
        // config named it. The cell now takes p2's rules tightened: its
        // deny is in force, no allow is, and the mode still fails closed.
        let dir = tempfile::tempdir().expect("sessions tempdir");
        let root = dir.path().to_path_buf();
        let (mut runner, mut context, transcript, config, own, _plain) =
            preset_resume_harness(&root).await;
        crate::session::SessionSaver::with_base_dir(own, "test-model".to_string(), root.clone())
            .save_permissions(&[], &[], true)
            .expect("the damaged sibling saves");
        let (session_tx, _session_rx) = mpsc::unbounded_channel();
        apply_session_command(
            &mut runner,
            &transcript,
            &session_tx,
            SessionCommand::Resume {
                id: own.to_string(),
            },
            &mut context,
        )
        .await;
        let (selection, rules) = selection_and_rules(&context);
        assert_eq!(selection, Some("p2".to_string()), "the target's selection");
        let tightened: Vec<dch_permissions::Rule> = dch_loop::config_rules_at(&config, Some("p2"))
            .into_iter()
            .filter(|rule| rule.outcome != dch_permissions::PermissionOutcome::Allow)
            .collect();
        assert_eq!(
            rules, tightened,
            "the gate carries the target preset's rules with every allow dropped"
        );
        assert!(
            rules
                .iter()
                .all(|rule| rule.outcome != dch_permissions::PermissionOutcome::Allow),
            "and no allow of the target preset stands over the damage verdict: {rules:?}"
        );
        assert!(
            rules.iter().any(|rule| matches!(
                rule,
                dch_permissions::Rule {
                    matcher: dch_permissions::Matcher::ShellPrefix(prefix),
                    ..
                } if prefix == "git push"
            )),
            "p2's own deny is in force: {rules:?}"
        );
        assert_eq!(
            *context
                .lanes
                .mode_cell
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
            dch_config::PermissionMode::Interactive,
            "and the mode fails closed as a damaged restore does"
        );
    }

    #[tokio::test]
    async fn a_live_resume_scrubs_the_target_s_history_under_the_target_s_redaction() {
        // The target's own policy scrubs its history, not the ended
        // session's: a session saved with redaction on, carrying a tool
        // result with a secret in it, is resumed from a session that runs
        // with redaction off — the config just resolved names the policy
        // before the history is prepared, so the raw bytes never reach the
        // runner. The launch route reads the same figure for the same
        // history.
        let dir = tempfile::tempdir().expect("sessions tempdir");
        let root = dir.path().to_path_buf();
        let id = uuid::Uuid::new_v4();
        let mut overlay = dch_config::SessionOverlay::new();
        overlay.set("security.redact_secrets", toml::Value::Boolean(true));
        let saver =
            crate::session::SessionSaver::with_base_dir(id, "test-model".to_string(), root.clone())
                .with_overlay(overlay);
        saver
            .save_at(
                &[
                    dch_tui::TuiMessage::User {
                        text: "read the config".to_string(),
                        timestamp: chrono::Utc::now(),
                        steered: false,
                        unsent: false,
                    },
                    dch_tui::TuiMessage::Assistant {
                        blocks: vec![dch_tui::ContentBlock::Tool {
                            call_id: String::new(),
                            name: "Read".to_string(),
                            input_preview: "env.conf".to_string(),
                            success: true,
                            elapsed_secs: 0.25,
                            output_preview: "api_key=abcdefghijklmnop\nport = 8080\n".to_string(),
                            retained_input: String::new(),
                        }],
                        timestamp: chrono::Utc::now(),
                        duration_ms: None,
                    },
                ],
                crate::session::SessionTokens::default(),
                chrono::Utc::now(),
            )
            .expect("the redacting session lands");
        saver
            .save_permissions(&[], &[], false)
            .expect("the healthy sibling saves");
        let mut runner = unreachable_runner().await;
        let (_, state) = TuiObserverState::new().into_observer();
        let (session_tx, _session_rx) = mpsc::unbounded_channel();
        let mut running = unreachable_config();
        running.security.redact_secrets = false;
        let mut context = DriverContext {
            settled_mode: running.runner.permission_mode,
            config: running,
            defaults: Arc::new(dch_config::DchConfig::default()),
            defaults_hash: None,
            overlay: dch_config::SessionOverlay::new(),
            flags: Arc::new(dch_config::SessionOverlay::new()),
            workdir: std::path::PathBuf::from("."),
            sessions_root: root.clone(),
            state,
            shutting_down: shutdown_flag(false),
            lanes: InteractiveLanes::detached(),
            overrides: RunOverrides {
                permission_named: false,
            },
        };
        let parked_saver = Arc::new(crate::session::SessionSaver::with_base_dir(
            uuid::Uuid::new_v4(),
            "m".to_string(),
            root.clone(),
        ));
        let (transcript, worker) = TranscriptWorker::spawn(parked_saver);
        apply_session_command(
            &mut runner,
            &transcript,
            &session_tx,
            SessionCommand::Resume { id: id.to_string() },
            &mut context,
        )
        .await;
        assert!(
            context.config.security.redact_secrets,
            "the adopted config carries the target's policy"
        );
        let machine = context
            .state
            .machine_history
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
            .map(|cached| std::sync::Arc::clone(&cached.messages))
            .expect("the resume stored the adopted history");
        let raw = machine
            .iter()
            .flat_map(|message| &message.parts)
            .any(|part| {
                matches!(
                    part,
                    loopctl::message::MessagePart::ToolResult { output, .. }
                        if matches!(output, loopctl::message::ToolContent::Text(text)
                            if text.contains("abcdefghijklmnop"))
                )
            });
        assert!(
            !raw,
            "the target's policy scrubbed its history before the runner took it"
        );
        worker.join();
    }

    #[tokio::test]
    async fn a_standing_damage_marker_re_arms_the_resume_and_rides_the_saves() {
        // The relaunch laundering hole, closed end to end: the saved
        // file carries the marker beside its re-answers, the resume
        // restores the re-answers *and* re-arms the posture — the mode
        // cell off auto, the configured allows tightened, the retained
        // config named, the marker standing on the memory — and the
        // very next remembered answer saves a file that still says
        // damaged. The restriction cannot evaporate across a
        // save/relaunch; only `/permissions repair` clears it.
        let dir = tempfile::tempdir().expect("sessions tempdir");
        let root = dir.path().to_path_buf();
        let b = uuid::Uuid::new_v4();
        let saver =
            crate::session::SessionSaver::with_base_dir(b, "test-model".to_string(), root.clone());
        saver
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
            .expect("the saved session lands");
        // The file a damaged-then-reanswered session writes: real
        // re-answers, marker standing.
        saver
            .save_permissions(
                &[dch_tui::PermissionRule::ShellPrefix {
                    prefix: "cargo test".to_string(),
                }],
                &[],
                true,
            )
            .expect("the marked pair saves");
        let mut runner = unreachable_runner().await;
        let (_, state) = TuiObserverState::new().into_observer();
        let (session_tx, _session_rx) = mpsc::unbounded_channel();
        let mut context = DriverContext {
            settled_mode: unreachable_config().runner.permission_mode,
            config: unreachable_config(),
            defaults: Arc::new(unreachable_config()),
            defaults_hash: None,
            overlay: dch_config::SessionOverlay::new(),
            flags: Arc::new(dch_config::SessionOverlay::new()),
            workdir: std::path::PathBuf::from("."),
            sessions_root: root.clone(),
            state,
            shutting_down: shutdown_flag(false),
            lanes: InteractiveLanes::detached(),
            overrides: RunOverrides {
                permission_named: false,
            },
        };
        *context
            .lanes
            .config_rules_cell
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = vec![
            dch_permissions::Rule {
                id: "allow-bash".to_string(),
                outcome: dch_permissions::PermissionOutcome::Allow,
                matcher: dch_permissions::Matcher::Tool("Bash".to_string()),
            },
            dch_permissions::Rule {
                id: "deny-env".to_string(),
                outcome: dch_permissions::PermissionOutcome::Block,
                matcher: dch_permissions::Matcher::Tool("Write".to_string()),
            },
        ];
        // The write-through a real session's wiring installs, so the
        // anti-laundering half runs against the file on disk.
        let hook_saver =
            crate::session::SessionSaver::with_base_dir(b, "test-model".to_string(), root.clone());
        context.lanes.memory.persist_through(Arc::new(
            move |allow: &[dch_tui::PermissionRule],
                  deny: &[dch_tui::PermissionRule],
                  damaged: bool| {
                let _ = hook_saver.save_permissions(allow, deny, damaged);
            },
        ));
        let parked_saver = Arc::new(crate::session::SessionSaver::with_base_dir(
            uuid::Uuid::new_v4(),
            "m".to_string(),
            root.clone(),
        ));
        let (transcript, worker) = TranscriptWorker::spawn(parked_saver);
        apply_session_command(
            &mut runner,
            &transcript,
            &session_tx,
            SessionCommand::Resume { id: b.to_string() },
            &mut context,
        )
        .await;
        assert_eq!(
            context.lanes.memory.allow_rules(),
            vec![dch_tui::PermissionRule::ShellPrefix {
                prefix: "cargo test".to_string()
            }],
            "the re-answers restore — they are real choices the session keeps"
        );
        assert!(
            context.lanes.memory.damage_standing(),
            "the marker re-arms with the resume"
        );
        assert_eq!(
            *context
                .lanes
                .mode_cell
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
            dch_config::PermissionMode::Interactive,
            "the standing auto still fails closed to the asking posture"
        );
        assert_eq!(
            context.config.runner.permission_mode,
            dch_config::PermissionMode::Interactive,
            "the retained config names the enforced mode"
        );
        let remaining = context
            .lanes
            .config_rules_cell
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        assert!(
            remaining
                .iter()
                .all(|rule| rule.outcome != dch_permissions::PermissionOutcome::Allow),
            "the configured allows stay tightened under the standing marker: {remaining:?}"
        );
        // The laundering attempt itself: the next remembered answer
        // saves, and the file it writes still says damaged.
        let _gained =
            context
                .lanes
                .memory
                .remember_rules(&[dch_tui::PermissionRule::ShellPrefix {
                    prefix: "cargo fmt".to_string(),
                }]);
        let raw = std::fs::read_to_string(root.join(b.to_string()).join("permissions.json"))
            .expect("the write-through fired");
        assert!(
            raw.contains("\"damaged\":true"),
            "the save cannot launder the marker away: {raw}"
        );
        assert!(
            raw.contains("cargo fmt"),
            "the re-answer itself did land: {raw}"
        );
        worker.join();
    }

    #[tokio::test]
    async fn a_resume_rebuild_that_fails_keeps_the_live_config() {
        // The adoption is provisional: a config that cannot be built —
        // here through the blank fallback the construction breaker
        // refuses — leaves the live config, and the loop it stands for,
        // exactly as it stood, with the refusal said on the notice lane.
        let dir = tempfile::tempdir().expect("sessions tempdir");
        let id = uuid::Uuid::new_v4();
        let saver = crate::session::SessionSaver::with_base_dir(
            id,
            "saved-model".to_string(),
            dir.path().to_path_buf(),
        );
        let now = chrono::Utc::now();
        saver
            .save_at(
                &[dch_tui::TuiMessage::User {
                    text: "the saved turn".to_string(),
                    timestamp: now,
                    steered: false,
                    unsent: false,
                }],
                crate::session::SessionTokens::default(),
                now,
            )
            .expect("the saved session lands");
        let mut runner = unreachable_runner().await;
        let (_, state) = TuiObserverState::new().into_observer();
        let (session_tx, mut session_rx) = mpsc::unbounded_channel();
        // No entries: the adoption takes the base's own api wholesale,
        // blank fallback included — the one the rebuild refuses.
        let mut base = unreachable_config();
        base.api.fallback_model = Some(String::new());
        let mut flag_layer = dch_config::SessionOverlay::new();
        flag_layer.set(
            "api.reasoning_effort",
            toml::Value::String("low".to_string()),
        );
        let mut context = DriverContext {
            settled_mode: unreachable_config().runner.permission_mode,
            config: unreachable_config(),
            defaults: Arc::new(base),
            defaults_hash: None,
            overlay: dch_config::SessionOverlay::new(),
            flags: Arc::new(flag_layer),
            workdir: std::path::PathBuf::from("."),
            sessions_root: dir.path().to_path_buf(),
            state,
            shutting_down: shutdown_flag(false),
            lanes: InteractiveLanes::detached(),
            overrides: RunOverrides {
                permission_named: false,
            },
        };
        let transcript = parked_transcript();
        apply_session_command(
            &mut runner,
            &transcript,
            &session_tx,
            SessionCommand::Resume { id: id.to_string() },
            &mut context,
        )
        .await;
        assert_eq!(
            context.config.api.model, "test-model",
            "the live config stands — the adoption never landed"
        );
        let update = tokio::time::timeout(std::time::Duration::from_secs(5), session_rx.recv())
            .await
            .expect("the refused adoption reports")
            .expect("the session channel stays open");
        let SessionUpdate::Notice { text } = update else {
            panic!("a refused adoption posts a notice, got {update:?}");
        };
        assert!(
            text.contains("could not be adopted"),
            "the notice names the refusal: {text}"
        );
    }

    #[tokio::test]
    async fn a_live_resume_keeps_the_flag_model_over_the_saved_one() {
        // The startup adoption's own bow, made on the live path too: a
        // run launched with `--model` keeps it through a resume — the
        // saved session's model is provenance, never a replacement for
        // the user's named run.
        let dir = tempfile::tempdir().expect("sessions tempdir");
        let id = uuid::Uuid::new_v4();
        let saver = crate::session::SessionSaver::with_base_dir(
            id,
            "saved-model".to_string(),
            dir.path().to_path_buf(),
        );
        let now = chrono::Utc::now();
        saver
            .save_at(
                &[dch_tui::TuiMessage::User {
                    text: "the saved turn".to_string(),
                    timestamp: now,
                    steered: false,
                    unsent: false,
                }],
                crate::session::SessionTokens::default(),
                now,
            )
            .expect("the saved session lands");
        let mut runner = unreachable_runner().await;
        let (_, state) = TuiObserverState::new().into_observer();
        let (session_tx, _session_rx) = mpsc::unbounded_channel();
        let mut live = unreachable_config();
        live.api.model = "flag-model".to_string();
        let mut context = DriverContext {
            settled_mode: live.runner.permission_mode,
            config: live,
            defaults: Arc::new(unreachable_config()),
            defaults_hash: None,
            overlay: dch_config::SessionOverlay::new(),
            flags: Arc::new({
                let mut flags = dch_config::SessionOverlay::new();
                flags.set("api.model", toml::Value::String("flag-model".to_string()));
                flags
            }),
            workdir: std::path::PathBuf::from("."),
            sessions_root: dir.path().to_path_buf(),
            state,
            shutting_down: shutdown_flag(false),
            lanes: InteractiveLanes::detached(),
            overrides: RunOverrides {
                permission_named: false,
            },
        };
        let transcript = parked_transcript();
        apply_session_command(
            &mut runner,
            &transcript,
            &session_tx,
            SessionCommand::Resume { id: id.to_string() },
            &mut context,
        )
        .await;
        assert_eq!(
            context.config.api.model, "flag-model",
            "the flag's model stands through the resume"
        );
    }

    #[tokio::test]
    async fn a_live_resume_under_a_model_flag_marks_it_on_the_adopted_layer() {
        // A session was saved under saved-model; the process runs under
        // `--model flag-model` and resumes it live. The runner keeps the
        // flag's model, and the adopted layer is marked to it as a launch
        // would mark it: the save that follows names flag-model in the file,
        // and an unflagged relaunch of the session selects it.
        let dir = tempfile::tempdir().expect("sessions tempdir");
        let root = dir.path().to_path_buf();
        let b = uuid::Uuid::new_v4();
        crate::session::SessionSaver::with_base_dir(b, "saved-model".to_string(), root.clone())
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
            .expect("the resumed session lands under the saved model");
        let workdir = tempfile::tempdir().expect("temp workdir");
        let server =
            SseServer::start_with_delay(vec![sse_text_turn("grown")], std::time::Duration::ZERO)
                .await;
        let mut config = sse_config(server.port);
        config.api.context_window = Some(1_000_000);
        config.api.model = "flag-model".to_string();
        let mut runner = dch_loop::Runner::builder(&config, workdir.path())
            .with_history(vec![
                loopctl::message::Message::user("hi"),
                loopctl::message::Message::assistant("hello"),
            ])
            .build()
            .await
            .expect("runner over a tiny history");
        let (_, state) = TuiObserverState::new().into_observer();
        let (session_tx, _session_rx) = mpsc::unbounded_channel();
        let parked_saver = Arc::new(crate::session::SessionSaver::with_base_dir(
            uuid::Uuid::new_v4(),
            "m".to_string(),
            root.clone(),
        ));
        let (transcript, worker) = TranscriptWorker::spawn(parked_saver);
        let mut flags = dch_config::SessionOverlay::new();
        flags.set("api.model", toml::Value::String("flag-model".to_string()));
        let mut context = DriverContext {
            settled_mode: config.runner.permission_mode,
            config: config.clone(),
            defaults: Arc::new(config),
            defaults_hash: None,
            overlay: dch_config::SessionOverlay::new(),
            flags: Arc::new(flags),
            workdir: workdir.path().to_path_buf(),
            sessions_root: root.clone(),
            state,
            shutting_down: shutdown_flag(false),
            lanes: InteractiveLanes::detached(),
            overrides: RunOverrides {
                permission_named: false,
            },
        };
        let adopted = apply_session_command(
            &mut runner,
            &transcript,
            &session_tx,
            SessionCommand::Resume { id: b.to_string() },
            &mut context,
        )
        .await;
        assert!(adopted, "the session adopts under the flag");
        assert_eq!(
            context.config.api.model, "flag-model",
            "the runner keeps the flag's model"
        );
        transcript.send(
            vec![dch_tui::TuiMessage::User {
                text: "the next turn".to_string(),
                timestamp: chrono::Utc::now(),
                steered: false,
                unsent: false,
            }],
            crate::session::SessionTokens::default(),
        );
        worker.join();
        let written =
            crate::session::load_with_meta_in(b, &root).expect("the file the writer left");
        assert_eq!(
            written
                .overlay
                .get("api.model")
                .and_then(toml::Value::as_str),
            Some("flag-model"),
            "the adopted layer names the flag's model, marked as a launch marks it: {:?}",
            written.overlay.entries()
        );
        let relaunched = crate::resume::load_for_resume_in(b, &root).expect("the relaunch loads");
        let mut overlay = relaunched.overlay.clone();
        if overlay.get("api.model").is_none() && !relaunched.model.trim().is_empty() {
            overlay.set("api.model", toml::Value::String(relaunched.model));
        }
        let picked = crate::headless::resolve(
            &sse_config(server.port),
            &overlay,
            &dch_config::SessionOverlay::new(),
        )
        .expect("the unflagged relaunch resolves");
        assert_eq!(
            picked.api.model, "flag-model",
            "an unflagged relaunch selects the overridden model"
        );
    }

    #[tokio::test]
    async fn a_model_switch_then_clear_files_the_fresh_session_under_the_live_model() {
        // Two commands in sequence: the rename the loop accepts updates the
        // driver's live configuration; the clear rotates the saver under it
        // and then drops the override, and the fresh runner is built on the
        // defaults' model — the saver is relabelled from that runner, so the
        // fresh session's envelope names the loop that actually writes it.
        let dir = tempfile::tempdir().expect("transcript tempdir");
        let saver = Arc::new(crate::session::SessionSaver::with_base_dir(
            uuid::Uuid::new_v4(),
            "test-model".to_string(),
            dir.path().to_path_buf(),
        ));
        let (handle, worker) = TranscriptWorker::spawn(Arc::clone(&saver));
        let runner = unreachable_runner().await;
        let (_, state) = TuiObserverState::new().into_observer();
        let (submit_tx, submit_rx) = mpsc::unbounded_channel();
        let (session_tx, mut session_rx) = mpsc::unbounded_channel();
        submit_tx
            .send(Submission::Command {
                command: SessionCommand::Model {
                    name: "renamed-model".to_string(),
                },
            })
            .expect("driver channel open");
        submit_tx
            .send(Submission::Command {
                command: SessionCommand::Clear,
            })
            .expect("driver channel open");
        drop(submit_tx);
        let driver = tokio::spawn(Box::pin(run_driver_loop(
            runner,
            submit_rx,
            DriverContext {
                settled_mode: unreachable_config().runner.permission_mode,
                config: unreachable_config(),
                defaults: Arc::new(unreachable_config()),
                defaults_hash: None,
                overlay: dch_config::SessionOverlay::new(),
                flags: Arc::new(dch_config::SessionOverlay::new()),
                workdir: std::path::PathBuf::from("."),
                sessions_root: crate::session::sessions_dir(),
                state,
                shutting_down: shutdown_flag(false),
                lanes: InteractiveLanes::detached(),
                overrides: RunOverrides {
                    permission_named: false,
                },
            },
            handle.clone(),
            session_tx,
            Vec::new(),
        )));
        let first = crate::tui::test_support::next_update(&mut session_rx).await;
        let first = match first {
            SessionUpdate::Notice { .. } => {
                crate::tui::test_support::next_update(&mut session_rx).await
            }
            verdict => verdict,
        };
        assert_eq!(
            first,
            SessionUpdate::ModelName {
                name: "renamed-model".to_string(),
                overlay: {
                    let mut overlay = dch_config::SessionOverlay::new();
                    overlay.set(
                        "api.model",
                        toml::Value::String("renamed-model".to_string()),
                    );
                    overlay
                },
            }
        );
        let second = tokio::time::timeout(std::time::Duration::from_secs(5), session_rx.recv())
            .await
            .expect("the fresh id is published")
            .expect("the session channel is open");
        let SessionUpdate::SessionId { id, .. } = second else {
            panic!("a clear publishes a fresh session id, got {second:?}");
        };
        assert_ne!(id, saver.session_id().to_string());
        let _ = driver.await;
        let saving = handle
            .saver
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        assert_eq!(
            saving.model, "test-model",
            "the saver names the loop that actually writes the fresh session: the clear dropped \
             the switch's override, so the fresh runner was built on the defaults' model"
        );
        worker.join();
    }

    #[test]
    fn a_model_switch_relables_the_saver_without_moving_the_session() {
        // `/model` changes what the session runs, and the envelope
        // must say so: the saver's model field follows the switch so a
        // later resume defaults to it, while the session id — the
        // file's identity — never moves.
        let dir = tempfile::tempdir().expect("sessions tempdir");
        let id = uuid::Uuid::new_v4();
        let saver = Arc::new(crate::session::SessionSaver::with_base_dir(
            id,
            "first-model".to_string(),
            dir.path().to_path_buf(),
        ));
        let (handle, worker) = TranscriptWorker::spawn(Arc::clone(&saver));
        handle.relabel_model("switched-model");
        worker.join();
        let saving = handle
            .saver
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        assert_eq!(
            saving.model, "switched-model",
            "the envelope's model follows the switch the next save writes"
        );
        assert_eq!(
            saving.session_id(),
            id,
            "the switch moves the model, never the session's identity"
        );
    }

    #[test]
    fn a_refused_rewind_keeps_the_session_identity() {
        // The clear path's one gate: only a rewind that emptied the history
        // earns the fresh identity, so a refused rewind keeps the session —
        // its id, its file — exactly as it stood.
        let accepted: Result<usize, String> = Ok(3);
        assert!(
            rewind_earned_fresh_session(&accepted),
            "a rewind that emptied the history earns the fresh session"
        );
        let refused: Result<usize, String> = Err("a turn is in flight".to_string());
        assert!(
            !rewind_earned_fresh_session(&refused),
            "a refused rewind keeps the ended session standing"
        );
    }

    #[tokio::test]
    async fn render_skill_turn_renders_through_dch_tools() {
        let dir = tempfile::tempdir().expect("workdir");
        std::fs::create_dir_all(dir.path().join(".agents/skills/pdf")).expect("mkdirs");
        std::fs::write(
            dir.path().join(".agents/skills/pdf/SKILL.md"),
            "---\nname: pdf\ndescription: d.\n---\n# PDF\n\nFill forms in ${CLAUDE_PROJECT_DIR}.\n",
        )
        .expect("write the skill");
        let runner = dch_loop::Runner::builder(&unreachable_config(), dir.path())
            .build()
            .await
            .expect("constructs offline");
        let text = render_skill_turn(&runner, "pdf", Some("extract a.pdf")).expect("renders");
        assert!(text.contains("<skill_content name=\"pdf\">"), "{text}");
        assert!(
            text.contains(&format!("Fill forms in {}.", dir.path().display())),
            "${{CLAUDE_PROJECT_DIR}} is the runner's cwd: {text}"
        );
        assert!(text.contains("ARGUMENTS: extract a.pdf"), "{text}");
    }

    #[tokio::test]
    async fn render_skill_turn_refuses_an_unknown_name_and_a_model_only_skill() {
        let dir = tempfile::tempdir().expect("workdir");
        std::fs::create_dir_all(dir.path().join(".agents/skills/secret")).expect("mkdirs");
        std::fs::write(
            dir.path().join(".agents/skills/secret/SKILL.md"),
            "---\nname: secret\ndescription: d.\nuser-invocable: false\n---\n# Secret\n",
        )
        .expect("write the skill");
        let runner = dch_loop::Runner::builder(&unreachable_config(), dir.path())
            .build()
            .await
            .expect("constructs offline");
        let unknown = render_skill_turn(&runner, "nope", None).expect_err("unknown");
        assert!(
            unknown.contains("\"nope\"") && unknown.contains("## Skill"),
            "{unknown}"
        );
        let model_only = render_skill_turn(&runner, "secret", None).expect_err("model-only");
        assert!(
            model_only.contains("not user-invocable"),
            "the live index's flag is what refuses, whatever the display's rows said: {model_only}"
        );
        assert!(
            !model_only.contains("Secret"),
            "no body was rendered: {model_only}"
        );
    }

    #[tokio::test]
    async fn a_load_skill_on_the_between_turns_lane_is_refused_with_a_notice() {
        let dir = tempfile::tempdir().expect("workdir");
        let mut runner = dch_loop::Runner::builder(&unreachable_config(), dir.path())
            .build()
            .await
            .expect("constructs offline");
        let sessions = tempfile::tempdir().expect("sessions");
        let (_, state) = TuiObserverState::new().into_observer();
        let lanes = InteractiveLanes::detached();
        let (mut context, transcript) = layered_context(sessions.path(), state, lanes);
        let (session_tx, mut session_rx) = mpsc::unbounded_channel();
        let landed = apply_session_command(
            &mut runner,
            &transcript,
            &session_tx,
            SessionCommand::LoadSkill {
                name: "pdf".to_owned(),
                args: None,
            },
            &mut context,
        )
        .await;
        assert!(!landed);
        let SessionUpdate::Notice { text } = session_rx.try_recv().expect("a Notice") else {
            panic!("expected a Notice");
        };
        assert!(
            text.contains("\"pdf\"") && text.contains("runs as a turn"),
            "{text}"
        );
    }
}
