//! The loop-rebuild commands: mode moves, model and provider
//! switches, and manual compaction — each settles the live
//! configuration and rebuilds the driver's loop under it.

use std::sync::Arc;
use std::sync::atomic::Ordering;

use dch_tui::CompactionFiling;
use dch_tui::SessionUpdate;
use tokio::sync::mpsc;

use super::commands::post_session_notice;
use super::driver::{DriverContext, yield_the_running_row};
use super::permissions_bridge::LoopGuidance;
use super::session::{assemble_runner_builder, filtered_machine_history, skills_notice};
use super::transcript::TranscriptHandle;

/// Refuse a mode move dated before a change the driver already made.
///
/// The stale move's whole undo: the cell the display flipped on dispatch
/// returns to the settled mode — the one the loop runs, which a switch's
/// carry may have parted from the configuration's own spelling — only while
/// it still holds the requested one, and a deferred move, which flipped
/// nothing, writes the settled mode only while the display keyed no explicit
/// request after it was captured: a `/mode` keyed since owns the cell, and
/// a cell reading the captured value says nothing about who put it there.
/// The display's layers are handed back with the driver's count — and the
/// running defaults beside them when the move carried written ones, since
/// the display adopted those on its side — the configuration the retained
/// runner was built on is published behind them, the running mode is told,
/// and the notice says to run the command again.
fn refuse_stale_mode_move(
    session_tx: &mpsc::UnboundedSender<SessionUpdate>,
    context: &DriverContext,
    was: dch_config::PermissionMode,
    running: dch_config::PermissionMode,
    live: u64,
    carried_defaults: bool,
    deferred: Option<dch_tui::DeferredMode>,
) {
    match deferred {
        Some(deferred) => commit_mode_cell_unless_requested_since(
            &context.lanes.mode_cell,
            &context.lanes.mode_requests,
            deferred.requests,
            running,
        ),
        None => settle_mode_cell_if_still(&context.lanes.mode_cell, was, running),
    }
    let kept_defaults = carried_defaults
        .then(|| restored_defaults_document(&context.defaults))
        .flatten();
    if session_tx
        .send(SessionUpdate::ConfigRestored {
            overlay: context.overlay.clone(),
            defaults: kept_defaults,
            generation: live,
        })
        .is_err()
    {
        tracing::warn!("the stale move's restore landed but the display is gone");
    }
    publish_running_config(session_tx, context);
    if session_tx
        .send(SessionUpdate::PermissionMode { mode: running })
        .is_err()
    {
        tracing::warn!("the stale move's mode landed but the display is gone");
    }
    post_session_notice(
        session_tx,
        "the session changed under that command — it was not applied to this session's \
         values; run it again"
            .to_string(),
    );
}

/// Retarget the shared mode cell only while it still holds `was`.
///
/// The panel flips the cell the moment `/mode` is keyed, so a
/// rebuild finishing after a newer request landed must not stamp its
/// own mode over the newer one — the write, the success confirmation
/// and the failure rollback alike, goes through only while the cell
/// still carries this command's mode. A cell that has moved on
/// belongs to the newer request, whose own rebuild will settle it;
/// writing over it would let a queued prompt dispatch under a mode
/// the display no longer shows.
///
/// A deferred move — a reload of the defaults, which writes no cell —
/// names the mode it replaced as `was` for its rollback and its stale
/// refusal; its commit goes by the request count instead
/// ([`commit_mode_cell_unless_requested_since`]), since an older reload's
/// commit moves the cell's value too.
fn settle_mode_cell_if_still(
    cell: &dch_config::SharedPermissionMode,
    was: dch_config::PermissionMode,
    to: dch_config::PermissionMode,
) {
    let mut guard = cell
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if *guard == was {
        *guard = to;
    }
}

/// Write `to` into the shared mode cell unless the display keyed an
/// explicit mode request after `keyed`.
///
/// A deferred move's commit. The panel wrote nothing when the reload was
/// keyed, so the cell's value says nothing about who last moved it — an
/// older reload's commit moves it too — while the display's count of
/// explicit `/mode` requests moves for nothing else. Successive reloads
/// therefore commit in turn under one count, and a `/mode` keyed after a
/// reload is never overwritten by its commit: the flip raised the count
/// under the cell's lock, and the request's own command settles the cell.
/// The count is read under the cell's lock, so a flip raising it cannot
/// land between the read and the write.
fn commit_mode_cell_unless_requested_since(
    cell: &dch_config::SharedPermissionMode,
    requests: &std::sync::atomic::AtomicU64,
    keyed: u64,
    to: dch_config::PermissionMode,
) {
    let mut guard = cell
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if requests.load(Ordering::SeqCst) == keyed {
        *guard = to;
    }
}

/// Carry the session's live permission mode into a rebuild's config.
///
/// A rebuild selects onto the layered base, whose mode is the
/// boot default — but `/mode` moves the session's mode in the shared
/// cell, not in the base. Without the carry, an accepted switch
/// re-seats the loop's config on the base's stale spelling, and the
/// next failed `/mode` rebuild would roll the cell back to it —
/// enabling side effects under a mode the session had left. The cell
/// is the one truth: whatever it holds when the rebuild is prepared
/// is the mode the new loop's config names too.
pub(crate) fn carry_live_permission_mode(
    config: &mut dch_config::DchConfig,
    cell: &dch_config::SharedPermissionMode,
) {
    config.runner.permission_mode = *cell
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
}

/// The defaults a refused command restored, as the document the display re-reads.
///
/// `Some` for the config the loop resolves from again — serialized whole,
/// the document the loader reads back — and `None` when it cannot be
/// serialized, which no config of this loader's own making can be; the
/// display then keeps the defaults it holds and the refusal's notice is
/// the whole account.
fn restored_defaults_document(defaults: &dch_config::DchConfig) -> Option<toml::Value> {
    match toml::Value::try_from(defaults) {
        Ok(document) => Some(document),
        Err(err) => {
            tracing::warn!(
                "the restored defaults did not serialize ({err}); the display keeps its own"
            );
            None
        }
    }
}

/// What one mode command asks the driver to do.
///
/// The command's payload, handed to [`move_mode`] whole: the mode, the
/// delta bit, the display's count the move is dated with, and the written
/// defaults a `/setg` of the mode rides along.
pub(crate) struct ModeMove {
    /// The mode the loop moves to.
    ///
    /// The config's own spelling, already validated by the display.
    pub(crate) mode: dch_config::PermissionMode,

    /// Whether the display's layer states the mode after the move.
    ///
    /// `true` sets the key on the driver's copy of the layer, `false`
    /// removes it; every other key is the driver's own.
    pub(crate) stated: bool,

    /// The display's overlay count when the command was keyed.
    ///
    /// Behind the driver's own, the move belongs to an ended session and
    /// is refused.
    pub(crate) generation: u64,

    /// The defaults a `/setg` of the mode just wrote, when one did.
    ///
    /// Adopted by the build that stands on them, and by nothing else: the
    /// context resolves from them, and the saver judges its next coupled edit
    /// against their pair, as the ordinary commit's adoption does.
    pub(crate) defaults: Option<Box<dch_config::DchConfig>>,

    /// The written defaults file's hash, beside `defaults`.
    ///
    /// Stamped on the context and the saver with the defaults when the
    /// build stands on them, so the session's file names the defaults the
    /// loop actually ran — a later resume compares like with like instead
    /// of calling this session's own write an outside change. `None`
    /// beside `None` defaults: a plain `/mode` writes nothing.
    pub(crate) defaults_hash: Option<u64>,

    /// Whether the command wrote the defaults file.
    ///
    /// `false` for a reload of a file the command left as it stood.
    pub(crate) written: bool,

    /// The deferred capture, when the display left the cell's flip to the driver.
    ///
    /// `None` for an operator's `/mode` or `/unset permission_mode`: the
    /// panel flipped the cell on the spot, so the cell already carries
    /// `mode`. `Some` for a reload of the defaults, which writes no cell:
    /// the move commits `mode` into the cell once the rebuild stands, while
    /// the display keyed no explicit request after it, and leaves the cell
    /// at the captured mode when the rebuild fails.
    pub(crate) deferred: Option<dch_tui::DeferredMode>,
}

/// The notice a landed mode move posts.
///
/// The mode the gate enforces next; under a damage enforcement the notice
/// says what `/permissions repair` does — clears the marker and restores the
/// configured rules — and that the mode itself still takes `/mode`, so the
/// operator reads why the mode they reloaded is not the one standing and
/// what moves it.
fn mode_moved_notice(
    mode: dch_config::PermissionMode,
    requested: dch_config::PermissionMode,
    enforced: bool,
) -> String {
    if enforced {
        format!(
            "mode is {} — the saved permissions are damaged: /permissions repair clears the \
             damage marker and restores the configured rules, and the mode itself still takes \
             /mode; the reloaded {} is not applied",
            mode.as_str(),
            requested.as_str()
        )
    } else {
        format!("mode is {} — the next turn runs under it", mode.as_str())
    }
}

/// Hand the display a rebuilt runner's skills.
///
/// Every rebuild discovers afresh, and `/skills`, completion and `/skill`'s
/// name check resolve against these rows from the next frame; a display
/// already gone hears nothing, which costs no one a row.
pub(super) fn refresh_skills_rows(
    session_tx: &mpsc::UnboundedSender<SessionUpdate>,
    runner: &dch_loop::Runner,
) {
    if session_tx
        .send(SessionUpdate::Skills {
            notice: skills_notice(runner),
        })
        .is_err()
    {
        tracing::debug!("skills rows not delivered: the display is gone");
    }
}

/// Say so when a mode restore's update finds the display gone.
///
/// Both restores of a refused move report the same way, so the warning is
/// written once; the outcome is logged, never acted on, because there is no
/// display left to act for.
fn restore_delivered(sent: &Result<(), mpsc::error::SendError<SessionUpdate>>) {
    if sent.is_err() {
        tracing::warn!("mode restore landed but the display is gone");
    }
}

/// `/mode`'s driver half: the running gate re-reads the shared mode
/// cell on every dispatch, so the move updates that cell and rebuilds
/// the runner on the new mode — the conversation and its recorded
/// reads carried whole, everything else as it stood — and the loop's
/// own config names the mode the next dispatch enforces. The move is a
/// delta on the driver's own copy of the session's layer — `stated` says
/// whether the display's layer names the mode after the move, as a
/// `/mode` does and an `/unset permission_mode` does not — so the save
/// target records the choice the session made, or its absence, and no
/// other key of the layer moves.
///
/// A command dated before a change the driver already made — a rotation
/// or a resume that landed while the display had not yet heard of it —
/// is refused as a `Reconfigure`'s is: the display's layers are handed
/// back with the driver's count, the cell the display flipped on dispatch
/// returns to the running mode only while it still holds this command's,
/// and the notice says to run it again. The panel flips the cell before
/// dispatching — that is the mid-run liveness — so the failure direction
/// is this function's to write: a rebuild that cannot stand restores the
/// cell to the mode still in the loop's config, leaving the loop exactly
/// as it was, mode included, and the notice says so. Both cell writes —
/// the confirmation and the rollback — go through only while the cell
/// still holds this command's mode, so a newer `/mode` keyed during the
/// rebuild is never dragged back by the older one.
///
/// A deferred move ([`ModeMove::deferred`]) — a reload of the defaults,
/// which must not flip the cell the operator did not move — is committed by
/// the standing rebuild alone: it writes the reloaded mode into the cell
/// while the display keyed no explicit request after the reload, so the
/// gate enforces what the loop was rebuilt on, successive reloads each
/// commit in turn, a `/mode` keyed meanwhile is left for its own command,
/// and a failed rebuild leaves the cell where the reload found it.
///
/// Under a damage enforcement
/// ([`adopt_resumed_permissions`](super::commands::adopt_resumed_permissions))
/// the reloaded mode is a classification the enforced mode stands over: the
/// loop is rebuilt and the cell kept on the enforced mode — the settled
/// one, never the cell's own reading, which a newer request may already
/// hold — the layer and the save target still record the reloaded
/// classification, and the notice says so.
pub(crate) async fn move_mode(
    runner: &mut dch_loop::Runner,
    transcript: &TranscriptHandle,
    session_tx: &mpsc::UnboundedSender<SessionUpdate>,
    context: &mut DriverContext,
    mode_move: ModeMove,
) {
    let ModeMove {
        mode: requested,
        stated,
        generation,
        defaults,
        defaults_hash,
        written,
        deferred,
    } = mode_move;
    let defaults_supplied = defaults.as_ref().map(|_| written);
    let previous = context.settled_mode;
    let live = context.state.overlay_generation.load(Ordering::SeqCst);
    let was = deferred.map_or(requested, |deferred| deferred.replaced);
    if generation < live {
        refuse_stale_mode_move(
            session_tx,
            context,
            was,
            previous,
            live,
            defaults.is_some(),
            deferred,
        );
        return;
    }
    let enforced = deferred.is_some() && context.lanes.memory.damage_standing();
    let mode = if enforced {
        context.settled_mode
    } else {
        requested
    };
    let mut overlay = context.overlay.clone();
    if stated {
        overlay.set(
            "runner.permission_mode",
            toml::Value::String(requested.as_str().to_string()),
        );
    } else {
        overlay.remove("runner.permission_mode");
    }
    let resolved = match defaults.as_deref() {
        Some(written) => crate::headless::resolve(written, &overlay, &context.flags)
            .map_err(|err| err.to_string()),
        None => Ok(context.config.clone()),
    };
    let history = runner.committed_history();
    let read_paths = crate::resume::resumed_read_paths_with_machine(&[], Some(&history));
    let observer = context.state.clone().into_observer().0;
    let carried = runner.carried_retirement();
    let new_runner = match resolved {
        Ok(mut config) => {
            config.runner.permission_mode = mode;
            assemble_runner_builder(
                &config,
                &context.workdir,
                observer,
                &context.state,
                &context.lanes,
                &context.shutting_down,
                Some(transcript.current_session_id()),
            )
            .with_history(history)
            .with_carried_retirement(carried)
            .build()
            .await
            .map(|built| (built, config))
            .map_err(|err| err.to_string())
        }
        Err(err) => Err(err),
    };
    match new_runner {
        Ok((built, config)) => {
            for path in read_paths {
                let _recorded = built.record_resumed_read(&path).await;
            }
            context.lanes.attach(&built);
            let window = built.context_window();
            context.state.context_window.store(window, Ordering::SeqCst);
            if let Some(written) = defaults {
                context.defaults = Arc::new(*written);
                context.defaults_hash = defaults_hash;
                transcript.set_defaults_hash(defaults_hash);
                transcript.refresh_coupling(dch_config::fields::RunnerCoupling::below_overlay(
                    &context.defaults,
                    &context.flags,
                ));
            }
            match deferred {
                Some(deferred) => commit_mode_cell_unless_requested_since(
                    &context.lanes.mode_cell,
                    &context.lanes.mode_requests,
                    deferred.requests,
                    mode,
                ),
                None => settle_mode_cell_if_still(&context.lanes.mode_cell, was, mode),
            }
            if config.api.model != context.config.api.model {
                transcript.relabel_model(&config.api.model);
            }
            context.settled_mode = mode;
            mode_moved(previous, mode, "user");
            *runner = built;
            refresh_skills_rows(session_tx, runner);
            context.state.adopt_runner_handles(
                runner.cancel_signal(),
                Some(Arc::new(LoopGuidance {
                    steering: runner.steering(),
                })),
            );
            context.overlay = overlay;
            transcript.set_overlay(context.overlay.clone());
            let stated = context
                .overlay
                .contains("runner.permission_mode")
                .then_some(requested);
            transcript.set_permission_mode(stated);
            commit_running_config(context, transcript, config);
            announce_overlay_committed(session_tx, transcript, context);
            post_session_notice(session_tx, mode_moved_notice(mode, requested, enforced));
        }
        Err(err) => {
            settle_mode_cell_if_still(&context.lanes.mode_cell, was, context.settled_mode);
            let generation = roll_back_generation(context);
            let kept_defaults = defaults
                .is_some()
                .then(|| restored_defaults_document(&context.defaults))
                .flatten();
            restore_delivered(&session_tx.send(SessionUpdate::ConfigRestored {
                overlay: context.overlay.clone(),
                defaults: kept_defaults,
                generation,
            }));
            publish_running_config(session_tx, context);
            restore_delivered(&session_tx.send(SessionUpdate::PermissionMode {
                mode: context.settled_mode,
            }));
            post_session_notice(session_tx, mode_kept_notice(defaults_supplied, &err));
        }
    }
}

/// The notice a failed mode rebuild posts.
///
/// The loop kept its mode; beside the failure, what became of the defaults
/// the command carried — written, reloaded, or none — since the display
/// adopted them on its side and a new launch reads the file as it stands.
fn mode_kept_notice(defaults_supplied: Option<bool>, err: &str) -> String {
    match defaults_supplied {
        Some(true) => format!(
            "the loop kept its mode: the rebuild failed ({err}) — the default was \
             written to the defaults file, and the session keeps the defaults it ran"
        ),
        Some(false) => format!(
            "the loop kept its mode: the rebuild failed ({err}) — the defaults file was \
             reloaded and the session keeps the defaults it ran; a new launch reads the \
             file as it stands"
        ),
        None => format!("the loop kept its mode: the rebuild failed ({err})"),
    }
}

/// `/model`'s driver half: the session's choice lands on the overlay,
/// the resolution selects the entry, and the loop rebuilds on it with
/// the conversation carried. The closed set is the backstop — the
/// display resolves the name first — and a blank name is no model.
///
/// The entry is matched without regard to case, and the spelling the loop
/// runs is the entry's own: the session's layer, the saver's model, the
/// receipt, and the verdict all carry that resolved spelling rather than
/// the command's, so the layer and the file a later `--resume` reads both
/// name a model the profiles list.
pub(crate) async fn switch_model(
    runner: &mut dch_loop::Runner,
    transcript: &TranscriptHandle,
    session_tx: &mpsc::UnboundedSender<SessionUpdate>,
    context: &mut DriverContext,
    name: String,
) {
    if name.trim().is_empty() {
        post_session_notice(
            session_tx,
            format!(
                "the loop kept {}: a blank name is no model",
                context.config.api.model
            ),
        );
        return;
    }
    if !context.defaults.models.is_empty()
        && !context
            .defaults
            .models
            .iter()
            .any(|entry| entry.model.trim().eq_ignore_ascii_case(name.trim()))
    {
        post_session_notice(
            session_tx,
            format!(
                "the loop kept {}: no model named {name} — /models lists the entries",
                context.config.api.model
            ),
        );
        return;
    }
    if let Some(flag_model) = context.flags.get("api.model").and_then(toml::Value::as_str) {
        post_session_notice(
            session_tx,
            format!(
                "the loop kept {}: this run launched with --model {flag_model}, which \
                 outranks /model for the whole process",
                context.config.api.model
            ),
        );
        return;
    }
    let mut overlay = context.overlay.clone();
    overlay.set("api.model", toml::Value::String(name.clone()));
    let mut config = match crate::headless::resolve(&context.defaults, &overlay, &context.flags) {
        Ok(config) => config,
        Err(err) => {
            post_session_notice(
                session_tx,
                format!(
                    "the loop kept {}: the switch was declined ({err})",
                    context.config.api.model
                ),
            );
            return;
        }
    };
    overlay.set("api.model", toml::Value::String(config.api.model.clone()));
    carry_live_permission_mode(&mut config, &context.lanes.mode_cell);
    let history = runner.committed_history();
    let read_paths = crate::resume::resumed_read_paths_with_machine(&[], Some(&history));
    let observer = context.state.clone().into_observer().0;
    let carried = runner.carried_retirement();
    let new_runner = assemble_runner_builder(
        &config,
        &context.workdir,
        observer,
        &context.state,
        &context.lanes,
        &context.shutting_down,
        Some(transcript.current_session_id()),
    )
    .with_history(history)
    .with_carried_retirement(carried)
    .build()
    .await;
    match new_runner {
        Ok(built) => {
            for path in read_paths {
                let _recorded = built.record_resumed_read(&path).await;
            }
            context.lanes.attach(&built);
            let window = built.context_window();
            context.state.context_window.store(window, Ordering::SeqCst);
            *runner = built;
            refresh_skills_rows(session_tx, runner);
            context.state.adopt_runner_handles(
                runner.cancel_signal(),
                Some(Arc::new(LoopGuidance {
                    steering: runner.steering(),
                })),
            );
            context.overlay = overlay;
            commit_running_config(context, transcript, config);
            context
                .state
                .overlay_generation
                .fetch_add(1, Ordering::SeqCst);
            let resolved = context.config.api.model.clone();
            transcript.commit_model_switch(context.overlay.clone(), &resolved);
            post_session_notice(
                session_tx,
                format!("switched to {resolved} — context window {window} tokens"),
            );
            if session_tx
                .send(SessionUpdate::ModelName {
                    name: resolved,
                    overlay: context.overlay.clone(),
                })
                .is_err()
            {
                tracing::warn!("model switch landed but the display is gone");
            }
        }
        Err(err) => post_session_notice(
            session_tx,
            format!(
                "the loop kept {}: the switch could not be built ({err})",
                context.config.api.model
            ),
        ),
    }
}

/// The display's copy of the session's overlay, dated for the driver.
///
/// What one `Reconfigure` carries besides the defaults and the rebuild
/// ask: the overlay as the panel holds it, and the count of driver-side
/// overlay changes the panel had applied when it took the copy. The
/// driver compares the count with its own
/// [`overlay_generation`](dch_tui::TuiObserverState::overlay_generation):
/// a lower one names a snapshot built before a switch, a resume, or a
/// rotation the panel has not taken in yet, which must not be adopted
/// over that change.
pub(crate) struct OverlaySnapshot {
    /// The overlay as the panel holds it.
    ///
    /// The whole sparse document, not a delta: while it is current the
    /// driver adopts it as its own copy of the session's layer.
    pub(crate) overlay: dch_config::SessionOverlay,

    /// How many driver-side overlay changes the panel had applied when
    /// it built this copy.
    ///
    /// Compared with the driver's own count when the snapshot arrives: a
    /// lower number dates the copy before a switch, a resume, or a
    /// rotation, and the driver then keeps its own overlay instead.
    pub(crate) generation: u64,
}

/// The defaults a landed `/setg` or `/unsetg` hands the driver, with the
/// hash of the file that write produced.
///
/// One value, not two: the driver adopts the config and the hash together
/// or neither, so a session's next save never stamps a hash the running
/// defaults did not come from.
pub(crate) struct AdoptedDefaults {
    /// The defaults file as the write left it.
    ///
    /// The context resolves from these from the commit on: every later
    /// rebuild, resume seed, and `/unset` restore reads the file as
    /// `/setg` wrote it, not the copy the session launched with.
    pub(crate) config: Box<dch_config::DchConfig>,

    /// The hash of the written file's text.
    ///
    /// Stamped into the context together with the config, and on the saver
    /// only by the commit that adopts them: a candidate hash stays off the
    /// session's record while the runner is still being built on it.
    pub(crate) hash: u64,

    /// Whether the command wrote the defaults file.
    ///
    /// `false` for a reload of a file the command left as it stood, which
    /// carries defaults but wrote nothing: a notice may then never say a
    /// default was written.
    pub(crate) written: bool,
}

/// The value commands' driver half: adopt the session's layers, and
/// rebuild the loop when the key's class needs it.
///
/// The display has already resolved and adopted the layers panel-side; this
/// carries its authoritative overlay — plus the defaults a `/setg` or
/// `/unsetg` landed — into the context the later rebuilds resolve from,
/// stamps the saver so the session's choices ride the next save, and, when
/// the changed key is construction-class, rebuilds the runner on the
/// resolved config with the conversation carried. A failed rebuild is the
/// `/mode` pattern's: the previous overlay is restored, the saver keeps it,
/// and the notice says the loop kept its config. The written defaults' hash
/// reaches the saver only with the commit, the builds and the commit-free
/// ones alike: while the runner is being built the saver still names the
/// defaults the loop runs, so a save pinned meanwhile cannot say otherwise.
///
/// The snapshot is dated. One older than the driver's last own overlay
/// change — a switch, a resume, a rotation the display has not taken in
/// — contributes no overlay: the driver keeps its own and tells the
/// display, which re-syncs from it, while the command's defaults and its
/// rebuild ask still land against the driver's layers. The layers handed
/// back may be ones no runner could be built from — a clear the engine
/// refused — so the configuration the retained runner runs on is published
/// behind them, and the display does not re-resolve the unbuildable ones
/// over it.
pub(crate) async fn apply_reconfigure(
    runner: &mut dch_loop::Runner,
    transcript: &TranscriptHandle,
    session_tx: &mpsc::UnboundedSender<SessionUpdate>,
    context: &mut DriverContext,
    snapshot: OverlaySnapshot,
    adopted: Option<AdoptedDefaults>,
    rebuild: bool,
) {
    let OverlaySnapshot {
        overlay,
        generation,
    } = snapshot;
    let previous_overlay = context.overlay.clone();
    let previous_defaults = std::sync::Arc::clone(&context.defaults);
    let previous_hash = context.defaults_hash;
    let adopted_new_defaults = adopted.is_some();
    let defaults_written = adopted.as_ref().is_some_and(|adopted| adopted.written);
    let live = context.state.overlay_generation.load(Ordering::SeqCst);
    if generation < live {
        let kept_defaults = adopted_new_defaults
            .then(|| restored_defaults_document(&context.defaults))
            .flatten();
        if session_tx
            .send(SessionUpdate::ConfigRestored {
                overlay: context.overlay.clone(),
                defaults: kept_defaults,
                generation: live,
            })
            .is_err()
        {
            tracing::warn!("the stale snapshot's restore landed but the display is gone");
        }
        publish_running_config(session_tx, context);
        post_session_notice(
            session_tx,
            "the session changed under that command — it was not applied to this session's \
             values; run it again"
                .to_string(),
        );
        return;
    }
    if let Some(adopted) = adopted {
        context.defaults = Arc::new(*adopted.config);
        context.defaults_hash = Some(adopted.hash);
    }
    let effective = match crate::headless::resolve(&context.defaults, &overlay, &context.flags) {
        Ok(effective) => effective,
        Err(err) => {
            context.defaults = previous_defaults;
            context.defaults_hash = previous_hash;
            context.overlay = previous_overlay.clone();
            let generation = roll_back_generation(context);
            if session_tx
                .send(SessionUpdate::ConfigRestored {
                    overlay: previous_overlay,
                    defaults: adopted_new_defaults
                        .then(|| restored_defaults_document(&context.defaults))
                        .flatten(),
                    generation,
                })
                .is_err()
            {
                tracing::warn!("the config restore landed but the display is gone");
            }
            post_session_notice(
                session_tx,
                format!("the session kept its values — the layers no longer resolve ({err})"),
            );
            return;
        }
    };
    let commit = |context: &mut DriverContext,
                  overlay: &dch_config::SessionOverlay,
                  config: &dch_config::DchConfig| {
        let mut config = config.clone();
        carry_live_permission_mode(&mut config, &context.lanes.mode_cell);
        if config.api.model != context.config.api.model {
            transcript.relabel_model(&config.api.model);
        }
        context.overlay = overlay.clone();
        commit_running_config(context, transcript, config.clone());
        if adopted_new_defaults {
            transcript.set_defaults_hash(context.defaults_hash);
            transcript.refresh_coupling(dch_config::fields::RunnerCoupling::below_overlay(
                &context.defaults,
                &context.flags,
            ));
        }
        transcript.set_overlay(overlay.clone());
    };
    if !rebuild && !dch_config::fields::runner_inputs_differ(&context.config, &effective) {
        commit(context, &overlay, &effective);
        announce_overlay_committed(session_tx, transcript, context);
        return;
    }
    let mut config = effective.clone();
    carry_live_permission_mode(&mut config, &context.lanes.mode_cell);
    let history = runner.committed_history();
    let read_paths = crate::resume::resumed_read_paths_with_machine(&[], Some(&history));
    let observer = context.state.clone().into_observer().0;
    let carried = runner.carried_retirement();
    let new_runner = assemble_runner_builder(
        &config,
        &context.workdir,
        observer,
        &context.state,
        &context.lanes,
        &context.shutting_down,
        Some(transcript.current_session_id()),
    )
    .with_history(history)
    .with_carried_retirement(carried)
    .build()
    .await;
    match new_runner {
        Ok(built) => {
            for path in read_paths {
                let _recorded = built.record_resumed_read(&path).await;
            }
            context.lanes.attach(&built);
            let window = built.context_window();
            context.state.context_window.store(window, Ordering::SeqCst);
            *runner = built;
            refresh_skills_rows(session_tx, runner);
            context.state.adopt_runner_handles(
                runner.cancel_signal(),
                Some(Arc::new(LoopGuidance {
                    steering: runner.steering(),
                })),
            );
            commit(context, &overlay, &config);
            announce_overlay_committed(session_tx, transcript, context);
            post_session_notice(
                session_tx,
                "the loop rebuilt on the session's value — the conversation carried".to_string(),
            );
        }
        Err(err) => restore_after_a_failed_build(
            transcript,
            session_tx,
            context,
            RunningLayers {
                defaults: previous_defaults,
                defaults_hash: previous_hash,
                overlay: previous_overlay,
            },
            adopted_new_defaults,
            defaults_written,
            err,
        ),
    }
}

/// The layers a still-running engine was built on.
///
/// What a failed build hands back to the context: the defaults it ran
/// under, the hash recorded for them, and the session's overlay.
struct RunningLayers {
    /// The defaults the running engine resolved from.
    ///
    /// Taken back by the context on a failed build, so the layers the
    /// next value command resolves from are the ones the loop still
    /// runs on rather than the written file's.
    defaults: Arc<dch_config::DchConfig>,

    /// The hash of the defaults file the running defaults came from.
    ///
    /// `None` when no file was recorded for them. Restored on the
    /// context beside the defaults; the saver keeps it throughout, since
    /// a candidate hash reaches the saver only with a commit.
    defaults_hash: Option<u64>,

    /// The session's own layer the running engine resolved with.
    ///
    /// The overlay as it stood before the refused command's snapshot:
    /// restored on the context and the saver, and the one the display
    /// is handed back to re-resolve from.
    overlay: dch_config::SessionOverlay,
}

/// Roll the context back to the layers the still-running engine was built on, and tell the display.
///
/// A rebuild that could not stand leaves the old runner in place, so the
/// context takes back the defaults, the hash and the overlay it ran under:
/// the written defaults stay saved — the file landed — but the running
/// session keeps the ones from the last successful build. The saver keeps
/// the same layers untouched — the candidate hash never reached it — and
/// its overlay is set back to the running one, which the commit alone
/// would have moved.
/// `context.config` stays exactly the configuration the still-running
/// engine was built on — it is not re-resolved, since the restored layers
/// may be ones no runner can be built from, and a later `/mode` must clone
/// what the loop actually runs; only the enforced mode is carried onto it
/// from the cell, the gate outranking the layers. That configuration is
/// published to the display beside the restore, whose own layers would
/// resolve to the unbuildable ones. The count moves past the rollback, so a
/// snapshot dated before it is refused rather than committed over the
/// restored layers without a build, and the restore carries the new
/// figure; the saver's restored overlay is announced so the display
/// publishes it.
fn restore_after_a_failed_build(
    transcript: &TranscriptHandle,
    session_tx: &mpsc::UnboundedSender<SessionUpdate>,
    context: &mut DriverContext,
    running: RunningLayers,
    adopted_new_defaults: bool,
    defaults_written: bool,
    err: impl std::fmt::Display,
) {
    let RunningLayers {
        defaults,
        defaults_hash,
        overlay,
    } = running;
    context.defaults = defaults;
    context.defaults_hash = defaults_hash;
    context.overlay = overlay.clone();
    let generation = roll_back_generation(context);
    transcript.set_overlay(overlay.clone());
    if session_tx
        .send(SessionUpdate::ConfigRestored {
            overlay,
            defaults: adopted_new_defaults
                .then(|| restored_defaults_document(&context.defaults))
                .flatten(),
            generation,
        })
        .is_err()
    {
        tracing::warn!("the config restore landed but the display is gone");
    }
    publish_running_config(session_tx, context);
    announce_overlay_committed(session_tx, transcript, context);
    // A written default stays in the file whatever the build did, so the
    // notice names both outcomes: the session keeps the configuration it
    // ran, and a later launch reads the file as it stands. A command that
    // only reloaded the file — a `/unsetg` of a default the file never
    // carried — wrote nothing, and the notice says that instead.
    let notice = if adopted_new_defaults && defaults_written {
        format!(
            "the loop kept its config — the rebuild failed ({err}) — the default was written \
             to the defaults file, and this session keeps its values; a new launch reads the \
             file as it stands"
        )
    } else if adopted_new_defaults {
        format!(
            "the loop kept its config — the rebuild failed ({err}) — the defaults file was \
             reloaded and this session keeps its values; a new launch reads the file as it \
             stands"
        )
    } else {
        format!("the loop kept its config — the rebuild failed ({err})")
    };
    post_session_notice(session_tx, notice);
}

/// Commit the configuration the engine runs on, and follow its redaction.
///
/// Every commit path's assignment of `context.config`: when the committed
/// config's `redact_secrets` differs from the one the context held, the
/// span content switches are set again to match, so a `/set
/// redact_secrets` that rebuilt the runner scrubs — or stops scrubbing —
/// the spans exported after it, and the saved recall's scrubbing moves with
/// it, so the two never part: a defaults reload that also moved the mode
/// takes the mode rebuild's commit, and its next save would otherwise write
/// the recall unredacted under a configuration that redacts. Nothing else
/// of the telemetry moves.
pub(crate) fn commit_running_config(
    context: &mut DriverContext,
    transcript: &TranscriptHandle,
    config: dch_config::DchConfig,
) {
    if config.security.redact_secrets != context.config.security.redact_secrets {
        crate::telemetry::refresh_redaction(
            &context.lanes.telemetry,
            config.security.redact_secrets,
        );
        transcript.refresh_recall_redaction(config.security.redact_secrets);
    }
    let preset = config.permissions.preset.as_deref();
    let rules_moved = dch_loop::config_rules_at(&context.config, preset)
        != dch_loop::config_rules_at(&config, preset)
        || context.config.permissions.preset != config.permissions.preset;
    if rules_moved {
        let _held = context
            .lanes
            .adoption_guard
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut selection = context
            .lanes
            .preset_cell
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        selection.clone_from(&config.permissions.preset);
        if context.lanes.memory.damage_standing() {
            crate::tui::permissions_bridge::reseed_config_rules_cell_tightened(
                &context.lanes.config_rules_cell,
                &config,
                preset,
            );
        } else {
            crate::tui::permissions_bridge::reseed_config_rules_cell(
                &context.lanes.config_rules_cell,
                &config,
                preset,
            );
        }
    }
    context.config = config;
}

/// Queue the committed envelope for the saver's session, and tell the display it holds.
///
/// The commit paths' last step: the saver's envelope changed, and only a
/// save writes it to disk — a session left idle exits without a publish,
/// which would lose an accepted setting. The driver queues that save
/// itself, so it does not depend on the display draining the lane before a
/// resume moves the saver onto another session. The count is the driver's
/// own, for the display to date its next snapshot from.
fn announce_overlay_committed(
    session_tx: &mpsc::UnboundedSender<SessionUpdate>,
    transcript: &TranscriptHandle,
    context: &DriverContext,
) {
    transcript.persist_metadata();
    if session_tx
        .send(SessionUpdate::OverlayCommitted {
            generation: context.state.overlay_generation.load(Ordering::SeqCst),
        })
        .is_err()
    {
        tracing::warn!("the overlay commit landed but the display is gone");
    }
}

/// Tell the display the configuration the loop actually runs on, under the mode it settled under.
///
/// Sent when the engine kept a configuration the display's own layers do
/// not resolve to — a clear or a rebuild that could not stand left the
/// engine on what it was built on — so the panel shows and re-resolves
/// from that, not from a configuration no runner can be built from. The
/// display assigns it and repaints; identity and recall are not its
/// concern, and stay as the verdicts before this one left them. The
/// configuration's permission mode is the settled one
/// ([`DriverContext::settled_mode`]), never the one a rebuild's carry left
/// in the configuration: that one names the shared cell's pending value for
/// enforcement, and a display restored to it would show a mode the gate
/// does not run.
pub(crate) fn publish_running_config(
    session_tx: &mpsc::UnboundedSender<SessionUpdate>,
    context: &DriverContext,
) {
    let mut config = context.config.clone();
    config.runner.permission_mode = context.settled_mode;
    let Some(document) = restored_defaults_document(&config) else {
        return;
    };
    if session_tx
        .send(SessionUpdate::RunningConfig { config: document })
        .is_err()
    {
        tracing::warn!("the running configuration landed but the display is gone");
    }
}

/// Move the overlay count past a rollback, and answer the new figure.
///
/// A failed build restores the previous layers, and a snapshot the
/// display dated before that restoration must not commit over it without
/// a build; the count is what tells the two apart, so it moves here and
/// the figure rides the restore for the display to re-date its own.
fn roll_back_generation(context: &DriverContext) -> u64 {
    context
        .state
        .overlay_generation
        .fetch_add(1, Ordering::SeqCst)
        .saturating_add(1)
}

/// Apply one manual compaction pass, between runs.
///
/// The `/compact` seam's driver half: the pass folds (or declines) —
/// a settled pass publishes the folded history to the writer,
/// refreshes the cached copy the exit flush reads, and counts itself
/// into the snapshot's total; a declined one yields the running row
/// the engine's observer contract never closes on its own; a refusal
/// names its cause. Every path lands a notice on the session lane.
pub(crate) async fn apply_manual_compaction(
    runner: &mut dch_loop::Runner,
    transcript: &TranscriptHandle,
    session_tx: &mpsc::UnboundedSender<SessionUpdate>,
    context: &mut DriverContext,
    compactions: u32,
) {
    match runner.compact_now().await {
        Ok((true, figures)) => {
            compaction_outcome("applied");
            let folded = filtered_machine_history(&Arc::new(runner.committed_history()));
            super::session::store_machine_history(
                &context.state,
                Some(transcript.session_id()),
                &folded,
            );
            context
                .state
                .compaction_publications
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(CompactionFiling {
                    pass: context
                        .state
                        .compaction_passes
                        .load(std::sync::atomic::Ordering::SeqCst),
                    folded: Arc::clone(&folded),
                });
            transcript.publish_machine(folded, compactions.saturating_add(1));
            post_session_notice(session_tx, figures);
        }
        Ok((false, figures)) => {
            compaction_outcome("declined");
            yield_the_running_row(context);
            post_session_notice(session_tx, figures);
        }
        Err(err) => {
            compaction_outcome("failed");
            yield_the_running_row(context);
            post_session_notice(session_tx, format!("compaction was declined ({err})"));
        }
    }
}

/// `/model`'s cross-provider leg: the entry names a different endpoint
/// or protocol, so the loop cannot simply rename — it rebuilds there,
/// carrying the conversation. The session's choice lands on the overlay
/// as the model alone; the entry's own endpoint, protocol, and
/// credential are what the switch runs on, and any the session stated
/// for the provider it leaves go with it, so a key never travels to the
/// new provider's endpoint. A failed build is the caller's to say aloud.
///
/// A launch `--model` outranks the switch for the whole run — the
/// resolution keeps the flag's model whatever the overlay says — so the
/// switch is declined outright rather than relabelling a session that
/// keeps running the flag's model.
pub(crate) async fn switch_provider(
    runner: &mut dch_loop::Runner,
    transcript: &TranscriptHandle,
    session_tx: &mpsc::UnboundedSender<SessionUpdate>,
    context: &mut DriverContext,
    model: String,
    api_type: String,
) {
    if !api_type.is_empty()
        && serde_json::from_str::<dch_config::ApiType>(&format!("\"{api_type}\"")).is_err()
    {
        post_session_notice(
            session_tx,
            format!("kept the current provider — {model}'s api type is not a known protocol"),
        );
        return;
    }
    if let Some(flag_model) = context.flags.get("api.model").and_then(toml::Value::as_str) {
        post_session_notice(
            session_tx,
            format!(
                "kept the current provider: this run launched with --model {flag_model}, which \
                 outranks /model for the whole process"
            ),
        );
        return;
    }
    let previous_family = family(context.config.api.api_type);
    let mut overlay = context.overlay.clone();
    for wire in ["api.base_url", "api.api_type", "api.api_key"] {
        overlay.remove(wire);
    }
    overlay.set("api.model", toml::Value::String(model.clone()));
    let mut config = match crate::headless::resolve(&context.defaults, &overlay, &context.flags) {
        Ok(config) => config,
        Err(err) => {
            post_session_notice(
                session_tx,
                format!("kept the current provider — the switch was declined ({err})"),
            );
            return;
        }
    };
    carry_live_permission_mode(&mut config, &context.lanes.mode_cell);
    let history = runner.committed_history();
    let read_paths = crate::resume::resumed_read_paths_with_machine(&[], Some(&history));
    let observer = context.state.clone().into_observer().0;
    let carried = runner.carried_retirement();
    let new_runner = assemble_runner_builder(
        &config,
        &context.workdir,
        observer,
        &context.state,
        &context.lanes,
        &context.shutting_down,
        Some(transcript.current_session_id()),
    )
    .with_history(history)
    .with_carried_retirement(carried)
    .build()
    .await;
    match new_runner {
        Ok(built) => {
            for path in read_paths {
                let _recorded = built.record_resumed_read(&path).await;
            }
            context.lanes.attach(&built);
            let window = built.context_window();
            provider_changed(
                &previous_family,
                &family(config.api.api_type),
                &config.api.model,
                dch_loop::base_url_host(&config.api.base_url).as_deref(),
            );
            context.state.context_window.store(window, Ordering::SeqCst);
            *runner = built;
            refresh_skills_rows(session_tx, runner);
            context.state.adopt_runner_handles(
                runner.cancel_signal(),
                Some(Arc::new(LoopGuidance {
                    steering: runner.steering(),
                })),
            );
            context.overlay = overlay;
            commit_running_config(context, transcript, config.clone());
            context
                .state
                .overlay_generation
                .fetch_add(1, Ordering::SeqCst);
            transcript.commit_model_switch(context.overlay.clone(), &config.api.model);
            post_session_notice(
                session_tx,
                format!(
                    "switched to {} — context window {window} tokens",
                    config.api.model
                ),
            );
            let update = SessionUpdate::Provider {
                model: config.api.model.clone(),
                overlay: context.overlay.clone(),
                base_url: config.api.base_url.clone(),
                api_type: serde_json::to_value(config.api.api_type)
                    .ok()
                    .and_then(|value| value.as_str().map(str::to_string))
                    .unwrap_or_default(),
            };
            if session_tx.send(update).is_err() {
                tracing::warn!("provider switch landed but the display is gone");
            }
        }
        Err(err) => post_session_notice(
            session_tx,
            format!("kept the current provider — the rebuild failed ({err})"),
        ),
    }
}

/// Say the permission mode moved, and who moved it.
///
/// A `tracing` event the telemetry relay lifts into `permission.mode`:
/// the mode before and after in their wire spellings, and who asked — the
/// user, through `/mode` or `/unset permission_mode`, today alone.
fn mode_moved(from: dch_config::PermissionMode, to: dch_config::PermissionMode, who: &str) {
    tracing::info!(
        target: "dch::permission",
        kind = "permission.mode",
        from = from.as_str(),
        to = to.as_str(),
        who,
    );
}

/// Say how a manual compaction ended.
///
/// A `tracing` event the relay lifts into `compaction.manual`: applied when
/// the history folded, declined when there was nothing to fold, failed when
/// the engine refused — the engine's own words stay off the record.
fn compaction_outcome(outcome: &str) {
    tracing::info!(
        target: "dch::compaction",
        kind = "compaction.manual",
        outcome,
    );
}

/// Say the provider changed.
///
/// A `tracing` event the relay lifts into `provider.changed`: the provider
/// family before and after in their wire spellings, the model and the host
/// the switch carried — never the endpoint's path or its key.
fn provider_changed(from: &str, to: &str, model: &str, base_url_host: Option<&str>) {
    tracing::info!(
        target: "dch::provider",
        kind = "provider.changed",
        from,
        to,
        model,
        base_url_host = base_url_host.unwrap_or(""),
    );
}

/// A provider family as the configuration spells it on the wire.
///
/// The lowercase serde name — `openai`, `ollama` — which is what a reader
/// of the configuration and of the record sees alike.
fn family(api_type: dch_config::ApiType) -> String {
    serde_json::to_value(api_type)
        .ok()
        .and_then(|value| value.as_str().map(str::to_string))
        .unwrap_or_default()
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::tui::commands::apply_session_command;
    use crate::tui::driver::DriverContext;
    use crate::tui::driver::RunOverrides;
    use crate::tui::driver::run_driver_loop;
    use crate::tui::permissions_bridge::InteractiveLanes;
    use crate::tui::session::filtered_machine_history;
    use crate::tui::test_support::*;
    use crate::tui::transcript::MachineSnapshot;
    use crate::tui::transcript::TranscriptWorker;
    use crossterm::event::Event;
    use crossterm::event::KeyCode;
    use crossterm::event::KeyEvent;
    use crossterm::event::KeyModifiers;
    use dch_tui::HealthNotice;
    use dch_tui::SessionCommand;
    use dch_tui::SessionUpdate;
    use dch_tui::Submission;
    use dch_tui::TuiMessage;
    use dch_tui::TuiObserverState;
    use std::sync::Arc;
    use std::sync::atomic::Ordering;
    use tokio::sync::mpsc;

    #[tokio::test]
    async fn a_mode_move_rebuilds_the_loop_under_the_new_mode() {
        // /mode's driver half: the gate re-reads the shared mode cell
        // on every dispatch, so the move updates that cell and
        // rebuilds the runner — the conversation carried — and the
        // loop's own config names the mode the next dispatch enforces.
        let dir = tempfile::tempdir().expect("session tempdir");
        let root = dir.keep();
        let id = uuid::Uuid::new_v4();
        let saver = Arc::new(crate::session::SessionSaver::with_base_dir(
            id,
            "m".to_string(),
            root.clone(),
        ));
        let (transcript, worker) = TranscriptWorker::spawn(Arc::clone(&saver));
        let workdir = tempfile::tempdir().expect("temp workdir");
        let server =
            SseServer::start_with_delay(vec![sse_text_turn("grown")], std::time::Duration::ZERO)
                .await;
        let mut config = sse_config(server.port);
        config.api.context_window = Some(1_000_000);
        let mut runner = dch_loop::Runner::builder(&config, workdir.path())
            .with_history(vec![
                loopctl::message::Message::user("hi"),
                loopctl::message::Message::assistant("hello"),
            ])
            .build()
            .await
            .expect("runner over a tiny history");
        let (_, state) = TuiObserverState::new().into_observer();
        let (session_tx, mut session_rx) = mpsc::unbounded_channel();
        let mut context = DriverContext {
            settled_mode: config.clone().runner.permission_mode,
            config: config.clone(),
            defaults: Arc::new(config),
            defaults_hash: None,
            overlay: dch_config::SessionOverlay::new(),
            flags: Arc::new(dch_config::SessionOverlay::new()),
            workdir: workdir.path().to_path_buf(),
            sessions_root: root.clone(),
            state: state.clone(),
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
            SessionCommand::Mode {
                mode: dch_config::PermissionMode::ReadOnly,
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
        let recorded = transcript
            .saver
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        worker.join();
        let committed = crate::tui::test_support::next_update(&mut session_rx).await;
        assert!(
            matches!(
                committed,
                SessionUpdate::OverlayCommitted { generation: 0, .. }
            ),
            "a landed move announces the saver's committed overlay first, dated before any \
             verdict moved the count: {committed:?}"
        );
        let notice = tokio::time::timeout(std::time::Duration::from_secs(5), session_rx.recv())
            .await
            .expect("the move reports its verdict")
            .expect("the session channel is open");
        if let SessionUpdate::Notice { text } = notice {
            assert!(
                text.contains("mode is read_only"),
                "the notice names the mode the loop took: {text}"
            );
        } else {
            panic!("expected a notice from the mode move");
        }
        assert_eq!(
            context.config.runner.permission_mode,
            dch_config::PermissionMode::ReadOnly,
            "the loop's config carries the mode the next dispatch reads"
        );
        assert!(
            !context.overlay.contains("runner.permission_mode"),
            "and the layer is the display's, which stated no mode: {:?}",
            context.overlay
        );
        assert!(
            !recorded.overlay().contains("runner.permission_mode")
                && recorded.permission_mode.is_none(),
            "so the save target records no mode the session did not choose: {:?}",
            recorded.overlay()
        );
    }

    #[tokio::test]
    async fn a_deferred_mode_move_commits_its_mode_to_the_cell_once_the_rebuild_stands() {
        // A reload of the defaults moves the mode without the panel's flip:
        // the cell the gate re-reads on every dispatch still holds the mode
        // the reload replaced while the driver rebuilds. The standing
        // rebuild is what commits the new mode to the cell — under the mode
        // it replaced — and the loop's config and the notice name it as any
        // move does.
        let dir = tempfile::tempdir().expect("session tempdir");
        let root = dir.keep();
        let id = uuid::Uuid::new_v4();
        let saver = Arc::new(crate::session::SessionSaver::with_base_dir(
            id,
            "m".to_string(),
            root.clone(),
        ));
        let (transcript, worker) = TranscriptWorker::spawn(Arc::clone(&saver));
        let workdir = tempfile::tempdir().expect("temp workdir");
        let server =
            SseServer::start_with_delay(vec![sse_text_turn("grown")], std::time::Duration::ZERO)
                .await;
        let mut config = sse_config(server.port);
        config.api.context_window = Some(1_000_000);
        let running = config.runner.permission_mode;
        assert_eq!(
            running,
            dch_config::PermissionMode::Auto,
            "the fixture: the loop runs under the default mode"
        );
        let mut runner = dch_loop::Runner::builder(&config, workdir.path())
            .with_history(vec![
                loopctl::message::Message::user("hi"),
                loopctl::message::Message::assistant("hello"),
            ])
            .build()
            .await
            .expect("runner over a tiny history");
        let (_, state) = TuiObserverState::new().into_observer();
        let (session_tx, mut session_rx) = mpsc::unbounded_channel();
        let lanes = InteractiveLanes::detached();
        let mode_cell = Arc::clone(&lanes.mode_cell);
        *mode_cell
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = running;
        let mut context = DriverContext {
            settled_mode: running,
            config: config.clone(),
            defaults: Arc::new(config),
            defaults_hash: None,
            overlay: dch_config::SessionOverlay::new(),
            flags: Arc::new(dch_config::SessionOverlay::new()),
            workdir: workdir.path().to_path_buf(),
            sessions_root: root.clone(),
            state: state.clone(),
            shutting_down: shutdown_flag(false),
            lanes,
            overrides: RunOverrides {
                permission_named: false,
            },
        };
        apply_session_command(
            &mut runner,
            &transcript,
            &session_tx,
            SessionCommand::Mode {
                mode: dch_config::PermissionMode::ReadOnly,
                stated: false,
                generation: 0,
                defaults: None,
                defaults_hash: None,
                defaults_written: false,
                deferred: Some(dch_tui::DeferredMode {
                    replaced: running,
                    requests: 0,
                }),
            },
            &mut context,
        )
        .await;
        worker.join();
        let committed = crate::tui::test_support::next_update(&mut session_rx).await;
        assert!(
            matches!(
                committed,
                SessionUpdate::OverlayCommitted { generation: 0, .. }
            ),
            "a landed move announces the saver's committed overlay first: {committed:?}"
        );
        assert_eq!(
            *mode_cell
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
            dch_config::PermissionMode::ReadOnly,
            "the standing rebuild commits the reloaded mode to the gate's cell"
        );
        assert_eq!(context.settled_mode, dch_config::PermissionMode::ReadOnly);
        assert_eq!(
            context.config.runner.permission_mode,
            dch_config::PermissionMode::ReadOnly,
            "and the loop's config carries it, as any move does"
        );
    }

    #[tokio::test]
    async fn a_deferred_mode_move_leaves_a_newer_explicit_flip_alone() {
        // The reload's rebuild stands, but a `/mode` was keyed while it
        // stood: the panel raised the request count under the cell's lock
        // and flipped the cell to that newer mode. The deferred commit
        // writes only while the count still reads what the reload captured,
        // so the newer request's mode is what the gate reads — its own
        // command settles the cell after this.
        let dir = tempfile::tempdir().expect("session tempdir");
        let root = dir.keep();
        let id = uuid::Uuid::new_v4();
        let saver = Arc::new(crate::session::SessionSaver::with_base_dir(
            id,
            "m".to_string(),
            root.clone(),
        ));
        let (transcript, worker) = TranscriptWorker::spawn(Arc::clone(&saver));
        let workdir = tempfile::tempdir().expect("temp workdir");
        let server =
            SseServer::start_with_delay(vec![sse_text_turn("grown")], std::time::Duration::ZERO)
                .await;
        let mut config = sse_config(server.port);
        config.api.context_window = Some(1_000_000);
        let running = config.runner.permission_mode;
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
        let lanes = InteractiveLanes::detached();
        let mode_cell = Arc::clone(&lanes.mode_cell);
        let mode_requests = Arc::clone(&lanes.mode_requests);
        *mode_cell
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) =
            dch_config::PermissionMode::Interactive;
        mode_requests.fetch_add(1, Ordering::SeqCst);
        let mut context = DriverContext {
            settled_mode: running,
            config: config.clone(),
            defaults: Arc::new(config),
            defaults_hash: None,
            overlay: dch_config::SessionOverlay::new(),
            flags: Arc::new(dch_config::SessionOverlay::new()),
            workdir: workdir.path().to_path_buf(),
            sessions_root: root.clone(),
            state: state.clone(),
            shutting_down: shutdown_flag(false),
            lanes,
            overrides: RunOverrides {
                permission_named: false,
            },
        };
        apply_session_command(
            &mut runner,
            &transcript,
            &session_tx,
            SessionCommand::Mode {
                mode: dch_config::PermissionMode::ReadOnly,
                stated: false,
                generation: 0,
                defaults: None,
                defaults_hash: None,
                defaults_written: false,
                deferred: Some(dch_tui::DeferredMode {
                    replaced: running,
                    requests: 0,
                }),
            },
            &mut context,
        )
        .await;
        worker.join();
        assert_eq!(
            *mode_cell
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
            dch_config::PermissionMode::Interactive,
            "the newer flip survives the deferred commit — the cell belongs to the newest request"
        );
    }

    #[tokio::test]
    async fn successive_deferred_moves_each_commit_their_mode_in_turn() {
        // Two reloads are keyed before either rebuild commits, so both
        // capture the cell still holding the mode they replace. Judged by
        // that value the second commit would find the cell moved by the
        // first and skip it, leaving the gate on the first reload's mode
        // while the loop ran the second's; judged by the request count —
        // which only an explicit `/mode` raises — each commits in turn.
        let dir = tempfile::tempdir().expect("session tempdir");
        let root = dir.keep();
        let id = uuid::Uuid::new_v4();
        let saver = Arc::new(crate::session::SessionSaver::with_base_dir(
            id,
            "m".to_string(),
            root.clone(),
        ));
        let (transcript, worker) = TranscriptWorker::spawn(Arc::clone(&saver));
        let workdir = tempfile::tempdir().expect("temp workdir");
        let server =
            SseServer::start_with_delay(vec![sse_text_turn("grown")], std::time::Duration::ZERO)
                .await;
        let mut config = sse_config(server.port);
        config.api.context_window = Some(1_000_000);
        config.runner.permission_mode = dch_config::PermissionMode::ReadOnly;
        let running = config.runner.permission_mode;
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
        let lanes = InteractiveLanes::detached();
        let mode_cell = Arc::clone(&lanes.mode_cell);
        *mode_cell
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = running;
        let mut context = DriverContext {
            settled_mode: running,
            config: config.clone(),
            defaults: Arc::new(config),
            defaults_hash: None,
            overlay: dch_config::SessionOverlay::new(),
            flags: Arc::new(dch_config::SessionOverlay::new()),
            workdir: workdir.path().to_path_buf(),
            sessions_root: root.clone(),
            state: state.clone(),
            shutting_down: shutdown_flag(false),
            lanes,
            overrides: RunOverrides {
                permission_named: false,
            },
        };
        let capture = dch_tui::DeferredMode {
            replaced: running,
            requests: 0,
        };
        for mode in [
            dch_config::PermissionMode::Auto,
            dch_config::PermissionMode::Interactive,
        ] {
            apply_session_command(
                &mut runner,
                &transcript,
                &session_tx,
                SessionCommand::Mode {
                    mode,
                    stated: false,
                    generation: 0,
                    defaults: None,
                    defaults_hash: None,
                    defaults_written: false,
                    deferred: Some(capture),
                },
                &mut context,
            )
            .await;
            assert_eq!(
                *mode_cell
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner),
                mode,
                "each reload's commit lands on the gate's cell in turn"
            );
            assert_eq!(context.settled_mode, mode);
        }
        worker.join();
    }

    #[tokio::test]
    async fn a_deferred_move_under_a_damage_enforcement_keeps_the_enforced_mode() {
        // The session resumed with damaged permissions: the gate enforces
        // Interactive while the layers say Auto. An unrelated `/setg`
        // reloads the defaults, which classifies Auto and moves the mode as
        // a deferred command. The enforced mode stands: the loop is rebuilt
        // and the cell kept on Interactive, the notice says why, and the
        // layer's own classification is what the save target records.
        let dir = tempfile::tempdir().expect("session tempdir");
        let root = dir.keep();
        let id = uuid::Uuid::new_v4();
        let saver = Arc::new(crate::session::SessionSaver::with_base_dir(
            id,
            "m".to_string(),
            root.clone(),
        ));
        let (transcript, worker) = TranscriptWorker::spawn(Arc::clone(&saver));
        let workdir = tempfile::tempdir().expect("temp workdir");
        let server =
            SseServer::start_with_delay(vec![sse_text_turn("grown")], std::time::Duration::ZERO)
                .await;
        let mut config = sse_config(server.port);
        config.api.context_window = Some(1_000_000);
        let layered = config.runner.permission_mode;
        let mut runner = dch_loop::Runner::builder(&config, workdir.path())
            .with_history(vec![
                loopctl::message::Message::user("hi"),
                loopctl::message::Message::assistant("hello"),
            ])
            .build()
            .await
            .expect("runner over a tiny history");
        let (_, state) = TuiObserverState::new().into_observer();
        let (session_tx, mut session_rx) = mpsc::unbounded_channel();
        let lanes = InteractiveLanes::detached();
        let mode_cell = Arc::clone(&lanes.mode_cell);
        let enforced = dch_config::PermissionMode::Interactive;
        *mode_cell
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = enforced;
        lanes.memory.adopt(Vec::new(), Vec::new(), true);
        config.runner.permission_mode = enforced;
        let mut context = DriverContext {
            settled_mode: enforced,
            config: config.clone(),
            defaults: Arc::new(config),
            defaults_hash: None,
            overlay: dch_config::SessionOverlay::new(),
            flags: Arc::new(dch_config::SessionOverlay::new()),
            workdir: workdir.path().to_path_buf(),
            sessions_root: root.clone(),
            state: state.clone(),
            shutting_down: shutdown_flag(false),
            lanes,
            overrides: RunOverrides {
                permission_named: false,
            },
        };
        apply_session_command(
            &mut runner,
            &transcript,
            &session_tx,
            SessionCommand::Mode {
                mode: layered,
                stated: true,
                generation: 0,
                defaults: None,
                defaults_hash: None,
                defaults_written: false,
                deferred: Some(dch_tui::DeferredMode {
                    replaced: enforced,
                    requests: 0,
                }),
            },
            &mut context,
        )
        .await;
        worker.join();
        assert_eq!(
            *mode_cell
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
            enforced,
            "the enforced mode stands on the gate's cell across the reload"
        );
        assert_eq!(context.settled_mode, enforced);
        assert_eq!(
            context.config.runner.permission_mode, enforced,
            "and the loop was rebuilt under it"
        );
        assert_eq!(
            transcript
                .saver
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .permission_mode(),
            Some(layered),
            "while the save target records the layer's classification, the choice the session made"
        );
        let mut notice = None;
        for _ in 0..4 {
            let update = tokio::time::timeout(std::time::Duration::from_secs(5), session_rx.recv())
                .await
                .expect("the move reports")
                .expect("the session channel is open");
            if let SessionUpdate::Notice { text } = update {
                notice = Some(text);
                break;
            }
        }
        let notice = notice.expect("the move posts a notice");
        assert!(
            notice.contains("mode is interactive")
                && notice.contains("damaged")
                && notice.contains("still takes /mode"),
            "the notice names the standing mode, the damage that keeps it, and that the mode \
             itself still takes /mode: {notice}"
        );
    }

    #[tokio::test]
    async fn a_stale_deferred_move_never_rolls_the_cell_back_over_a_newer_explicit_request() {
        // A reload captured the cell at ReadOnly; an earlier reload committed
        // Auto; the operator then keyed `/mode read_only`, which flipped the
        // cell back to the captured value and raised the request count; a
        // model switch dated the queued reload stale. Its refusal finds the
        // cell reading its capture, but the count moved: the operator's
        // request owns the cell, and the refusal leaves it there.
        let dir = tempfile::tempdir().expect("session tempdir");
        let root = dir.keep();
        let id = uuid::Uuid::new_v4();
        let saver = Arc::new(crate::session::SessionSaver::with_base_dir(
            id,
            "m".to_string(),
            root.clone(),
        ));
        let (transcript, worker) = TranscriptWorker::spawn(Arc::clone(&saver));
        let workdir = tempfile::tempdir().expect("temp workdir");
        let server =
            SseServer::start_with_delay(vec![sse_text_turn("grown")], std::time::Duration::ZERO)
                .await;
        let mut config = sse_config(server.port);
        config.api.context_window = Some(1_000_000);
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
        let lanes = InteractiveLanes::detached();
        let mode_cell = Arc::clone(&lanes.mode_cell);
        let mode_requests = Arc::clone(&lanes.mode_requests);
        let mut context = DriverContext {
            settled_mode: dch_config::PermissionMode::Auto,
            config: config.clone(),
            defaults: Arc::new(config),
            defaults_hash: None,
            overlay: dch_config::SessionOverlay::new(),
            flags: Arc::new(dch_config::SessionOverlay::new()),
            workdir: workdir.path().to_path_buf(),
            sessions_root: root.clone(),
            state: state.clone(),
            shutting_down: shutdown_flag(false),
            lanes,
            overrides: RunOverrides {
                permission_named: false,
            },
        };
        *mode_cell
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) =
            dch_config::PermissionMode::ReadOnly;
        mode_requests.fetch_add(1, Ordering::SeqCst);
        state.overlay_generation.store(1, Ordering::SeqCst);
        apply_session_command(
            &mut runner,
            &transcript,
            &session_tx,
            SessionCommand::Mode {
                mode: dch_config::PermissionMode::Interactive,
                stated: false,
                generation: 0,
                defaults: None,
                defaults_hash: None,
                defaults_written: false,
                deferred: Some(dch_tui::DeferredMode {
                    replaced: dch_config::PermissionMode::ReadOnly,
                    requests: 0,
                }),
            },
            &mut context,
        )
        .await;
        worker.join();
        assert_eq!(
            *mode_cell
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
            dch_config::PermissionMode::ReadOnly,
            "the stale refusal writes nothing over the operator's newer request"
        );
    }

    #[tokio::test]
    async fn a_damage_held_reload_takes_the_settled_mode_not_a_newer_request_s_cell() {
        // The session runs Interactive under a damage enforcement; a reload
        // is queued, and `/mode auto` is keyed while it waits — the cell
        // reads Auto before the driver drains the reload. The enforced
        // branch keeps the settled Interactive rather than the cell's newer
        // reading, so the settled mode never records a request the driver
        // has not accepted; the cell is left to that request's own command.
        let dir = tempfile::tempdir().expect("session tempdir");
        let root = dir.keep();
        let id = uuid::Uuid::new_v4();
        let saver = Arc::new(crate::session::SessionSaver::with_base_dir(
            id,
            "m".to_string(),
            root.clone(),
        ));
        let (transcript, worker) = TranscriptWorker::spawn(Arc::clone(&saver));
        let workdir = tempfile::tempdir().expect("temp workdir");
        let server =
            SseServer::start_with_delay(vec![sse_text_turn("grown")], std::time::Duration::ZERO)
                .await;
        let mut config = sse_config(server.port);
        config.api.context_window = Some(1_000_000);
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
        let lanes = InteractiveLanes::detached();
        let mode_cell = Arc::clone(&lanes.mode_cell);
        let mode_requests = Arc::clone(&lanes.mode_requests);
        lanes.memory.adopt(Vec::new(), Vec::new(), true);
        let mut context = DriverContext {
            settled_mode: dch_config::PermissionMode::Auto,
            config: config.clone(),
            defaults: Arc::new(config),
            defaults_hash: None,
            overlay: dch_config::SessionOverlay::new(),
            flags: Arc::new(dch_config::SessionOverlay::new()),
            workdir: workdir.path().to_path_buf(),
            sessions_root: root.clone(),
            state: state.clone(),
            shutting_down: shutdown_flag(false),
            lanes,
            overrides: RunOverrides {
                permission_named: false,
            },
        };
        context.settled_mode = dch_config::PermissionMode::Interactive;
        context.config.runner.permission_mode = dch_config::PermissionMode::Interactive;
        *mode_cell
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = dch_config::PermissionMode::Auto;
        mode_requests.fetch_add(1, Ordering::SeqCst);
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
                defaults_written: false,
                deferred: Some(dch_tui::DeferredMode {
                    replaced: dch_config::PermissionMode::Interactive,
                    requests: 0,
                }),
            },
            &mut context,
        )
        .await;
        worker.join();
        assert_eq!(
            context.settled_mode,
            dch_config::PermissionMode::Interactive,
            "the settled mode is the enforced one, never a request the driver has not accepted"
        );
        assert_eq!(
            context.config.runner.permission_mode,
            dch_config::PermissionMode::Interactive
        );
        assert_eq!(
            *mode_cell
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
            dch_config::PermissionMode::Auto,
            "and the cell is left to the newer request's own command"
        );
    }

    #[tokio::test]
    async fn a_declining_manual_compact_yields_the_running_row() {
        // /compact on a fitting context is the decline path, and the
        // engine's observer contract has no declined event: the running
        // row the pass's opening event raised has no closer but this
        // arm. Pin that the driver yields the lane beside the notice —
        // an orphaned "Compacting" row reads as a pass that never
        // ends, which is what every small session's manual compact
        // showed before the yield.
        let dir = tempfile::tempdir().expect("session tempdir");
        let root = dir.keep();
        let id = uuid::Uuid::new_v4();
        let saver = Arc::new(crate::session::SessionSaver::with_base_dir(
            id,
            "m".to_string(),
            root.clone(),
        ));
        let (transcript, worker) = TranscriptWorker::spawn(Arc::clone(&saver));
        let workdir = tempfile::tempdir().expect("temp workdir");
        let server =
            SseServer::start_with_delay(vec![sse_text_turn("grown")], std::time::Duration::ZERO)
                .await;
        let mut config = sse_config(server.port);
        config.api.context_window = Some(1_000_000);
        let mut runner = dch_loop::Runner::builder(&config, workdir.path())
            .with_history(vec![
                loopctl::message::Message::user("hi"),
                loopctl::message::Message::assistant("hello"),
            ])
            .build()
            .await
            .expect("runner over a tiny history");
        let (_, state) = TuiObserverState::new().into_observer();
        {
            let mut health = state
                .health
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            *health = HealthNotice::Compacting {
                began: std::time::Instant::now(),
            };
        }
        let (session_tx, mut session_rx) = mpsc::unbounded_channel();
        let mut context = DriverContext {
            settled_mode: config.clone().runner.permission_mode,
            config: config.clone(),
            defaults: Arc::new(config),
            defaults_hash: None,
            overlay: dch_config::SessionOverlay::new(),
            flags: Arc::new(dch_config::SessionOverlay::new()),
            workdir: workdir.path().to_path_buf(),
            sessions_root: root.clone(),
            state: state.clone(),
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
            SessionCommand::Compact { compactions: 0 },
            &mut context,
        )
        .await;
        worker.join();
        let notice = tokio::time::timeout(std::time::Duration::from_secs(5), session_rx.recv())
            .await
            .expect("the decline reports its verdict")
            .expect("the session channel is open");
        if let SessionUpdate::Notice { text } = notice {
            assert!(
                text.contains("nothing to compact"),
                "the decline notice carries the pass's verdict: {text}"
            );
        } else {
            panic!("expected a notice from the declined pass");
        }
        assert!(
            matches!(
                *state
                    .health
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner),
                HealthNotice::Idle
            ),
            "the running row yields with the decline"
        );
    }

    #[tokio::test]
    async fn a_manual_compact_publishes_the_folded_history_and_refreshes_the_cache() {
        // /compact then quit before another run: without this publish
        // the machine snapshot on disk is the pre-compaction history the
        // last turn-end hook stamped, and a resume restores the very
        // context the pass removed. The driver lands the folded history
        // in the file, refreshes the cached copy the exit flush reads,
        // and records the pass in the snapshot's total so the resume's
        // stale-freeze guard cannot misread the shorter folded history.
        let dir = tempfile::tempdir().expect("session tempdir");
        let root = dir.keep();
        let id = uuid::Uuid::new_v4();
        let saver = Arc::new(crate::session::SessionSaver::with_base_dir(
            id,
            "m".to_string(),
            root.clone(),
        ));
        let (transcript, worker) = TranscriptWorker::spawn(Arc::clone(&saver));
        transcript.send(
            vec![TuiMessage::User {
                text: "the conversation so far".to_string(),
                timestamp: chrono::Utc::now(),
                steered: false,
                unsent: false,
            }],
            crate::session::SessionTokens::default(),
        );

        let workdir = tempfile::tempdir().expect("temp workdir");
        let seeds: Vec<loopctl::message::Message> = (0..20)
            .map(|turn| {
                let filler = "a line of context for the compactor ".repeat(120);
                if turn % 2 == 0 {
                    loopctl::message::Message::user(format!("earlier exchange {turn}: {filler}"))
                } else {
                    loopctl::message::Message::assistant(format!("earlier answer {turn}: {filler}"))
                }
            })
            .collect();
        // One scripted run first: the truncator folds material older
        // than the last run, so the seeded bulk must sit behind a
        // completed exchange to be droppable — and the seeds must sit
        // between the threshold and the window so the run itself is
        // sent while a pass is still warranted after it.
        let server =
            SseServer::start_with_delay(vec![sse_text_turn("grown")], std::time::Duration::ZERO)
                .await;
        let mut config = sse_config(server.port);
        config.api.context_window = Some(40_000);
        config.runner.compactor = dch_config::CompactorSelection::Truncating;
        let (observer, state) = TuiObserverState::new().into_observer();
        let mut runner = dch_loop::Runner::builder(&config, workdir.path())
            .with_history(seeds)
            .with_observer(Arc::new(observer))
            .build()
            .await
            .expect("runner over a fat history");
        tokio::time::timeout(std::time::Duration::from_secs(20), runner.run("grow"))
            .await
            .expect("the scripted run completes")
            .expect("the run finishes");
        let (session_tx, mut session_rx) = mpsc::unbounded_channel();
        let mut context = DriverContext {
            settled_mode: config.clone().runner.permission_mode,
            config: config.clone(),
            defaults: Arc::new(config),
            defaults_hash: None,
            overlay: dch_config::SessionOverlay::new(),
            flags: Arc::new(dch_config::SessionOverlay::new()),
            workdir: workdir.path().to_path_buf(),
            sessions_root: root.clone(),
            state: state.clone(),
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
            SessionCommand::Compact { compactions: 1 },
            &mut context,
        )
        .await;
        let cached = context
            .state
            .machine_history
            .lock()
            .expect("the machine-history lock")
            .as_ref()
            .map(|cached| cached.messages.len());
        let cached_session = context
            .state
            .machine_history
            .lock()
            .expect("the machine-history lock")
            .as_ref()
            .and_then(|cached| cached.session);
        assert_eq!(
            cached_session,
            Some(id),
            "the fold is cached under the session the driver's save target stands on — the one \
             the panel reads the cache under"
        );
        let filed = context
            .state
            .compaction_publications
            .lock()
            .expect("the publications lock")
            .first()
            .map(|filing| (filing.pass, filing.folded.len()));
        assert_eq!(
            filed,
            cached.map(|len| (1, len)),
            "the manual pass files its folded feed under its own pass's \
             stamp — the session's first compaction — beside the cache \
             the same path refreshed"
        );
        assert_eq!(
            context
                .state
                .compactions
                .lock()
                .expect("the compaction lock")
                .last()
                .map(|event| event.pass),
            Some(1),
            "the observer numbered the pass's row one — the stamp the filing carries"
        );
        worker.join();

        let notice = tokio::time::timeout(std::time::Duration::from_secs(5), session_rx.recv())
            .await
            .expect("the pass reports its figures")
            .expect("the session channel is open");
        let text = match notice {
            SessionUpdate::Notice { text } => text,
            _ => String::new(),
        };
        assert!(
            text.starts_with("compacted: "),
            "the notice carries the pass's own figures: {text}"
        );

        let cached = state.machine_history.lock().expect("history lock").clone();
        assert!(
            cached
                .as_ref()
                .is_some_and(|cached| cached.messages.len() < 20),
            "the cached machine history is the folded one: {:?}",
            cached.as_ref().map(|cached| cached.messages.len())
        );
        let outcome = crate::resume::load_for_resume_in(id, &root)
            .expect("the session pair loads after the pass");
        let folded = outcome.machine.expect("the machine half landed");
        assert!(
            folded.len() < 20,
            "the snapshot on disk is the folded history, {} messages",
            folded.len()
        );
        assert_eq!(
            outcome.machine_compactions, 2,
            "the recorded total adds this pass to the rows the display carried"
        );
    }

    #[tokio::test]
    async fn a_no_op_compact_publishes_nothing_and_counts_nothing() {
        // A fitting context declines to fold: the machine snapshot the
        // last turn-end hook stamped stands (no machine half lands
        // beside the display), and the recorded total gains no pass —
        // the resume guard's legitimate-shrink exemption must be earned
        // by folds that actually ran.
        let dir = tempfile::tempdir().expect("session tempdir");
        let root = dir.keep();
        let id = uuid::Uuid::new_v4();
        let saver = Arc::new(crate::session::SessionSaver::with_base_dir(
            id,
            "m".to_string(),
            root.clone(),
        ));
        let (transcript, worker) = TranscriptWorker::spawn(Arc::clone(&saver));
        transcript.send(
            vec![TuiMessage::User {
                text: "the conversation so far".to_string(),
                timestamp: chrono::Utc::now(),
                steered: false,
                unsent: false,
            }],
            crate::session::SessionTokens::default(),
        );
        let workdir = tempfile::tempdir().expect("temp workdir");
        let mut runner = dch_loop::Runner::builder(&unreachable_config(), workdir.path())
            .build()
            .await
            .expect("an empty runner constructs");
        let (_, state) = TuiObserverState::new().into_observer();
        let (session_tx, mut session_rx) = mpsc::unbounded_channel();
        let mut context = DriverContext {
            settled_mode: unreachable_config().runner.permission_mode,
            config: unreachable_config(),
            defaults: Arc::new(unreachable_config()),
            defaults_hash: None,
            overlay: dch_config::SessionOverlay::new(),
            flags: Arc::new(dch_config::SessionOverlay::new()),
            workdir: workdir.path().to_path_buf(),
            sessions_root: root.clone(),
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
            SessionCommand::Compact { compactions: 4 },
            &mut context,
        )
        .await;
        worker.join();

        let notice = tokio::time::timeout(std::time::Duration::from_secs(5), session_rx.recv())
            .await
            .expect("the declined pass still reports")
            .expect("the session channel is open");
        let text = match notice {
            SessionUpdate::Notice { text } => text,
            _ => String::new(),
        };
        assert!(
            text.contains("nothing to compact"),
            "the notice names the decline: {text}"
        );
        let loaded = crate::session::load_with_meta_in(id, &root).unwrap();
        let session_at = loaded.saved_at;
        assert!(
            crate::session::load_machine_in(id, &root, session_at, loaded.publication).is_none(),
            "a declined pass republishes nothing"
        );
    }

    #[tokio::test]
    async fn a_model_command_at_rest_rebuilds_the_loop_and_publishes_the_name() {
        // The session lane's model leg, end to end: a `/model` the app
        // already resolved to a name arrives as a command, the driver
        // selects it onto the layered base, rebuilds the loop on it
        // (conversation carried, no turn), and the applied name is
        // published back so the status bar and the next request agree.
        // An offline runner is enough — the rebuild itself never
        // touches the network.
        let runner = unreachable_runner().await;
        let (_, state) = TuiObserverState::new().into_observer();
        let (submit_tx, submit_rx) = mpsc::unbounded_channel();
        let (session_tx, mut session_rx) = mpsc::unbounded_channel();
        submit_tx
            .send(Submission::Command {
                command: SessionCommand::Model {
                    name: "gpt-4o-mini".to_string(),
                },
            })
            .expect("driver channel open");
        // Dropping the submit side lets the driver carry out the command,
        // then see an empty channel and leave its loop.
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
                sessions_root: crate::session::sessions_dir(),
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
        let update = crate::tui::test_support::next_update(&mut session_rx).await;
        let update = match update {
            SessionUpdate::Notice { .. } => {
                crate::tui::test_support::next_update(&mut session_rx).await
            }
            verdict => verdict,
        };
        assert_eq!(
            update,
            SessionUpdate::ModelName {
                name: "gpt-4o-mini".to_string(),
                overlay: {
                    let mut overlay = dch_config::SessionOverlay::new();
                    overlay.set("api.model", toml::Value::String("gpt-4o-mini".to_string()));
                    overlay
                },
            },
            "the applied switch is published by its own name"
        );
        let _ = driver.await;
    }

    #[tokio::test]
    async fn a_failed_rebuild_names_the_model_the_loop_kept() {
        // A switch whose rebuild cannot be built names the model still
        // running — the loop's own, never the requested one — so the two
        // failure notices (a declined selection, a failed build) agree
        // about what "kept" means. The build is made to fail offline: a
        // blank fallback name is refused by the fallback breaker at
        // construction, no network involved.
        let runner = unreachable_runner().await;
        let (_, state) = TuiObserverState::new().into_observer();
        let (submit_tx, submit_rx) = mpsc::unbounded_channel();
        let (session_tx, mut session_rx) = mpsc::unbounded_channel();
        let mut context = unreachable_config();
        context.models = vec![dch_config::ModelProfile {
            model: "wanted-model".to_string(),
            ..dch_config::ModelProfile::default()
        }];
        context.api.model = "kept-model".to_string();
        // The blank fallback is what the rebuild refuses; the loop's own
        // construction predates it and stands.
        context.api.fallback_model = Some(String::new());
        submit_tx
            .send(Submission::Command {
                command: SessionCommand::Model {
                    name: "wanted-model".to_string(),
                },
            })
            .expect("driver channel open");
        drop(submit_tx);
        let driver = tokio::spawn(Box::pin(run_driver_loop(
            runner,
            submit_rx,
            DriverContext {
                defaults: Arc::new(context.clone()),
                defaults_hash: None,
                overlay: dch_config::SessionOverlay::new(),
                flags: Arc::new(dch_config::SessionOverlay::new()),
                settled_mode: context.runner.permission_mode,
                config: context,
                workdir: std::path::PathBuf::from("."),
                sessions_root: crate::session::sessions_dir(),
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
        let mut notice = None;
        for _ in 0..3 {
            let update = tokio::time::timeout(std::time::Duration::from_secs(5), session_rx.recv())
                .await
                .expect("the driver answers the command")
                .expect("the session channel is open when the command lands");
            if let SessionUpdate::Notice { text } = update {
                notice = Some(text);
                break;
            }
        }
        let notice = notice.unwrap_or_else(|| {
            panic!("a failed rebuild posts a notice, not a silent drop");
        });
        assert!(
            notice.contains("the loop kept kept-model"),
            "the notice names the model still running: {notice}"
        );
        assert!(
            !notice.contains("wanted-model"),
            "the requested model is not the one the loop kept: {notice}"
        );
        let _ = driver.await;
    }

    #[tokio::test]
    async fn a_failed_rebuild_leaves_the_enforced_mode_untouched() {
        // The `/mode` twin of the model pin: a switch whose rebuild
        // cannot be built posts the kept-mode notice — and, because the
        // shared cell moves only after the rebuild stands, the gate the
        // old runner reads still enforces the boot mode. Before the
        // ordering fix the cell moved first: the notice said "kept"
        // while the very next dispatch ran under the requested mode.
        let runner = unreachable_runner().await;
        let (_, state) = TuiObserverState::new().into_observer();
        let (submit_tx, submit_rx) = mpsc::unbounded_channel();
        let (session_tx, mut session_rx) = mpsc::unbounded_channel();
        let mut context = unreachable_config();
        context.api.fallback_model = Some(String::new());
        let lanes = InteractiveLanes::detached();
        let mode_cell = Arc::clone(&lanes.mode_cell);
        submit_tx
            .send(Submission::Command {
                command: SessionCommand::Mode {
                    mode: dch_config::PermissionMode::ReadOnly,
                    stated: false,
                    generation: 0,
                    defaults: None,
                    defaults_hash: None,
                    defaults_written: true,
                    deferred: None,
                },
            })
            .expect("driver channel open");
        drop(submit_tx);
        let driver = tokio::spawn(Box::pin(run_driver_loop(
            runner,
            submit_rx,
            DriverContext {
                defaults: Arc::new(context.clone()),
                defaults_hash: None,
                overlay: dch_config::SessionOverlay::new(),
                flags: Arc::new(dch_config::SessionOverlay::new()),
                settled_mode: context.runner.permission_mode,
                config: context,
                workdir: std::path::PathBuf::from("."),
                sessions_root: crate::session::sessions_dir(),
                state,
                shutting_down: shutdown_flag(false),
                lanes,
                overrides: RunOverrides {
                    permission_named: false,
                },
            },
            parked_transcript(),
            session_tx,
            Vec::new(),
        )));
        let notice = loop {
            let update = tokio::time::timeout(std::time::Duration::from_secs(5), session_rx.recv())
                .await
                .expect("the driver answers the command, its notice within the bound")
                .expect("the session channel is open when the command lands");
            if let SessionUpdate::Notice { text } = update {
                break text;
            }
        };
        assert!(
            notice.contains("the loop kept its mode"),
            "the notice names the mode still enforced: {notice}"
        );
        assert_eq!(
            *mode_cell
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
            dch_config::PermissionMode::default(),
            "the enforced mode is still the boot mode — the cell moves only after the rebuild stands"
        );
        let _ = driver.await;
    }

    async fn drive_one_failed_mode_move(
        submit_tx: &mpsc::UnboundedSender<Submission>,
        session_rx: &mut mpsc::UnboundedReceiver<SessionUpdate>,
        mode_cell: &dch_config::SharedPermissionMode,
        requested: dch_config::PermissionMode,
        generation: &Arc<std::sync::atomic::AtomicU64>,
    ) -> (
        dch_config::SessionOverlay,
        dch_config::PermissionMode,
        Option<toml::Value>,
    ) {
        // The panel flips the cell before the command dispatches.
        *mode_cell
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = requested;
        submit_tx
            .send(Submission::Command {
                command: SessionCommand::Mode {
                    mode: requested,
                    stated: false,
                    generation: generation.load(Ordering::SeqCst),
                    defaults: None,
                    defaults_hash: None,
                    defaults_written: true,
                    deferred: None,
                },
            })
            .expect("driver channel open");
        let mut restored = None;
        let mut told = None;
        let mut running = None;
        let mut rolled_back_to = None;
        loop {
            let update = tokio::time::timeout(std::time::Duration::from_secs(5), session_rx.recv())
                .await
                .expect("the driver answers the command")
                .expect("the session channel is open when the command lands");
            match update {
                SessionUpdate::ConfigRestored {
                    overlay,
                    defaults,
                    generation,
                } => {
                    assert!(
                        defaults.is_none(),
                        "a mode move's rollback carries the overlay alone"
                    );
                    rolled_back_to = Some(generation);
                    restored = Some(overlay);
                }
                SessionUpdate::PermissionMode { mode } => told = Some(mode),
                SessionUpdate::RunningConfig { config } => running = Some(config),
                SessionUpdate::Notice { text } if text.contains("the loop kept its mode") => {
                    break;
                }
                _ => {}
            }
        }
        // The rollback moved the driver's count: a display-only snapshot dated
        // before it is refused as stale rather than committed over the
        // restored layers without a build.
        let generation = rolled_back_to.expect("the rollback carries the driver's new count");
        assert!(
            generation >= 1,
            "a rollback moves the count past the refused move: {generation}"
        );
        submit_tx
            .send(Submission::Command {
                command: SessionCommand::Reconfigure {
                    overlay: dch_config::SessionOverlay::new(),
                    defaults: None,
                    defaults_hash: None,
                    rebuild: false,
                    generation: generation.saturating_sub(1),
                    defaults_written: true,
                },
            })
            .expect("driver channel open");
        loop {
            let update = tokio::time::timeout(std::time::Duration::from_secs(5), session_rx.recv())
                .await
                .expect("the driver answers the stale snapshot")
                .expect("the session channel is open");
            if let SessionUpdate::Notice { text } = update
                && text.contains("the session changed under that command")
            {
                break;
            }
        }
        (
            restored.expect("a failed move restores the layers to the display"),
            told.expect("a failed move tells the display the mode the loop runs"),
            running,
        )
    }

    #[tokio::test]
    async fn a_failed_mode_move_keeps_the_standing_mode_on_every_side() {
        // A failed `/mode` never reached the driver's layer: the overlay
        // still states the mode the session stood in before the move, the
        // display is given that layer back together with the mode the loop
        // still runs, and a second failed move rolls the cell back to the
        // same standing mode — never to a default the refused move left
        // behind in the config.
        let runner = unreachable_runner().await;
        let (_, state) = TuiObserverState::new().into_observer();
        let generation = Arc::clone(&state.overlay_generation);
        let (submit_tx, submit_rx) = mpsc::unbounded_channel();
        let (session_tx, mut session_rx) = mpsc::unbounded_channel();
        let mut base = unreachable_config();
        base.api.fallback_model = Some(String::new());
        let mut overlay = dch_config::SessionOverlay::new();
        overlay.set(
            "runner.permission_mode",
            toml::Value::String("read_only".to_string()),
        );
        let lanes = InteractiveLanes::detached();
        let mode_cell = Arc::clone(&lanes.mode_cell);
        *mode_cell
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) =
            dch_config::PermissionMode::ReadOnly;
        let mut context = base.clone();
        context.runner.permission_mode = dch_config::PermissionMode::ReadOnly;
        let driver = tokio::spawn(Box::pin(run_driver_loop(
            runner,
            submit_rx,
            DriverContext {
                defaults: Arc::new(base),
                defaults_hash: None,
                overlay: overlay.clone(),
                flags: Arc::new(dch_config::SessionOverlay::new()),
                settled_mode: context.runner.permission_mode,
                config: context,
                workdir: std::path::PathBuf::from("."),
                sessions_root: crate::session::sessions_dir(),
                state,
                shutting_down: shutdown_flag(false),
                lanes,
                overrides: RunOverrides {
                    permission_named: false,
                },
            },
            parked_transcript(),
            session_tx,
            Vec::new(),
        )));
        let standing = Some(toml::Value::String("read_only".to_string()));

        let (restored, told, running) = drive_one_failed_mode_move(
            &submit_tx,
            &mut session_rx,
            &mode_cell,
            dch_config::PermissionMode::Interactive,
            &generation,
        )
        .await;
        assert_eq!(
            restored.get("runner.permission_mode"),
            standing.as_ref(),
            "the standing mode stays on the layer the display is given back"
        );
        assert_eq!(
            told,
            dch_config::PermissionMode::ReadOnly,
            "the display is told the mode the loop still runs, not the default"
        );
        let running = dch_config::DchConfig::from_toml_value(
            running.expect("a failed move publishes the configuration the retained runner runs"),
        )
        .expect("the running document re-reads");
        assert_eq!(
            running.runner.permission_mode,
            dch_config::PermissionMode::ReadOnly,
            "so `/config` shows the mode the loop runs, not the layers' refused one"
        );
        assert_eq!(
            running.api.fallback_model.as_deref(),
            Some(""),
            "with the retained runner's own construction fields"
        );

        let (restored, told, _running) = drive_one_failed_mode_move(
            &submit_tx,
            &mut session_rx,
            &mode_cell,
            dch_config::PermissionMode::Auto,
            &generation,
        )
        .await;
        assert_eq!(
            restored.get("runner.permission_mode"),
            standing.as_ref(),
            "a second failed move still hands back the standing mode"
        );
        assert_eq!(
            told,
            dch_config::PermissionMode::ReadOnly,
            "and still names the mode the loop runs"
        );
        assert_eq!(
            *mode_cell
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
            dch_config::PermissionMode::ReadOnly,
            "the gate enforces the standing mode after two failed moves"
        );
        drop(submit_tx);
        let _ = driver.await;
    }

    #[tokio::test]
    async fn a_failed_mode_move_publishes_the_settled_mode_in_the_restored_configuration_before_the_mode()
     {
        let mut runner = unreachable_runner().await;
        let (_, state) = TuiObserverState::new().into_observer();
        let (session_tx, mut session_rx) = mpsc::unbounded_channel();
        let lanes = InteractiveLanes::detached();
        let mode_cell = Arc::clone(&lanes.mode_cell);
        let mut base = unreachable_config();
        base.api.fallback_model = Some(String::new());
        let mut context = base.clone();
        context.runner.permission_mode = dch_config::PermissionMode::Auto;
        let mut context = DriverContext {
            settled_mode: dch_config::PermissionMode::Interactive,
            config: context,
            defaults: Arc::new(base),
            defaults_hash: None,
            overlay: dch_config::SessionOverlay::new(),
            flags: Arc::new(dch_config::SessionOverlay::new()),
            workdir: std::path::PathBuf::from("."),
            sessions_root: crate::session::sessions_dir(),
            state,
            shutting_down: shutdown_flag(false),
            lanes,
            overrides: RunOverrides {
                permission_named: false,
            },
        };
        *mode_cell
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) =
            dch_config::PermissionMode::ReadOnly;
        move_mode(
            &mut runner,
            &parked_transcript(),
            &session_tx,
            &mut context,
            ModeMove {
                mode: dch_config::PermissionMode::ReadOnly,
                stated: true,
                generation: 0,
                defaults: None,
                defaults_hash: None,
                written: true,
                deferred: None,
            },
        )
        .await;
        let mut running_at = None;
        let mut mode_at = None;
        let mut published_mode = None;
        for (index, update) in std::iter::from_fn(|| session_rx.try_recv().ok()).enumerate() {
            match update {
                SessionUpdate::RunningConfig { config: document } => {
                    running_at = Some(index);
                    let config = dch_config::DchConfig::from_toml_value(document)
                        .expect("the published document parses");
                    published_mode = Some(config.runner.permission_mode);
                }
                SessionUpdate::PermissionMode { mode } => mode_at = Some((index, mode)),
                _ => {}
            }
        }
        assert_eq!(
            published_mode,
            Some(dch_config::PermissionMode::Interactive),
            "the restored configuration carries the settled mode, not the carried one"
        );
        let (mode_index, told) = mode_at.expect("the mode verdict is sent");
        assert!(
            running_at.is_some_and(|running| running < mode_index),
            "the running configuration is published before the mode verdict"
        );
        assert_eq!(told, dch_config::PermissionMode::Interactive);
        assert_eq!(
            *mode_cell
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
            dch_config::PermissionMode::Interactive,
            "and the cell keeps the settled mode"
        );
    }

    #[tokio::test]
    async fn a_stale_mode_move_refused_after_a_switch_rolls_the_cell_back_to_the_settled_mode() {
        // The session settled under interactive. The panel keyed /mode auto
        // and then switched provider: the switch's carry named the cell's
        // pending auto in the retained config, for enforcement. A /mode keyed
        // before the switch's verdict arrives as stale, and its rollback
        // returns the cell to the mode the loop runs — interactive — never to
        // the pending auto the driver just refused; the display is told the
        // same.
        let mut runner = unreachable_runner().await;
        let (_, state) = TuiObserverState::new().into_observer();
        state.overlay_generation.store(1, Ordering::SeqCst);
        let (session_tx, mut session_rx) = mpsc::unbounded_channel();
        let lanes = InteractiveLanes::detached();
        let mode_cell = Arc::clone(&lanes.mode_cell);
        let mut base = unreachable_config();
        base.runner.permission_mode = dch_config::PermissionMode::Interactive;
        let mut context = base.clone();
        context.runner.permission_mode = dch_config::PermissionMode::Interactive;
        let mut context = DriverContext {
            settled_mode: context.runner.permission_mode,
            config: context,
            defaults: Arc::new(base),
            defaults_hash: None,
            overlay: dch_config::SessionOverlay::new(),
            flags: Arc::new(dch_config::SessionOverlay::new()),
            workdir: std::path::PathBuf::from("."),
            sessions_root: crate::session::sessions_dir(),
            state,
            shutting_down: shutdown_flag(false),
            lanes,
            overrides: RunOverrides {
                permission_named: false,
            },
        };
        *mode_cell
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = dch_config::PermissionMode::Auto;
        carry_live_permission_mode(&mut context.config, &context.lanes.mode_cell);
        assert_eq!(
            context.config.runner.permission_mode,
            dch_config::PermissionMode::Auto,
            "the fixture: the switch's carry named the pending mode in the retained config"
        );
        move_mode(
            &mut runner,
            &parked_transcript(),
            &session_tx,
            &mut context,
            ModeMove {
                mode: dch_config::PermissionMode::Auto,
                stated: true,
                generation: 0,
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
            "the refusal returns the cell to the mode the loop runs, not the one it rejected"
        );
        let mut told = None;
        while let Ok(update) = session_rx.try_recv() {
            if let SessionUpdate::PermissionMode { mode } = update {
                told = Some(mode);
            }
        }
        assert_eq!(
            told,
            Some(dch_config::PermissionMode::Interactive),
            "and the display is told the settled mode"
        );
    }

    #[tokio::test]
    async fn an_enforced_mode_survives_a_value_command_and_a_later_failed_mode_move() {
        // The damaged-restore shape: the enforced mode lives in the
        // retained config and the shared cell alone — the layers resolve
        // to auto, and the overlay states nothing. A damaged permissions
        // restore fails closed by writing exactly those two, so an
        // ordinary value command's commit must carry the cell's mode
        // like a rebuild's does; otherwise the enforcement is dropped
        // and the next failed `/mode` rolls the gate back to the layers'
        // auto — side effects running unasked in the session whose
        // remembered refusals were dropped.
        let runner = unreachable_runner().await;
        let (_, state) = TuiObserverState::new().into_observer();
        let generation = Arc::clone(&state.overlay_generation);
        let (submit_tx, submit_rx) = mpsc::unbounded_channel();
        let (session_tx, mut session_rx) = mpsc::unbounded_channel();
        let mut base = unreachable_config();
        // A rebuild that cannot stand: the empty fallback model refuses
        // client construction, so the failing `/mode` below rolls back.
        base.api.fallback_model = Some(String::new());
        let transcript = parked_transcript();
        base.runner.permission_mode = dch_config::PermissionMode::Auto;
        let lanes = InteractiveLanes::detached();
        let mode_cell = Arc::clone(&lanes.mode_cell);
        *mode_cell
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) =
            dch_config::PermissionMode::Interactive;
        let mut context = base.clone();
        context.runner.permission_mode = dch_config::PermissionMode::Interactive;
        let driver = tokio::spawn(Box::pin(run_driver_loop(
            runner,
            submit_rx,
            DriverContext {
                defaults: Arc::new(base),
                defaults_hash: None,
                overlay: dch_config::SessionOverlay::new(),
                flags: Arc::new(dch_config::SessionOverlay::new()),
                settled_mode: context.runner.permission_mode,
                config: context,
                workdir: std::path::PathBuf::from("."),
                sessions_root: crate::session::sessions_dir(),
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
        let mut display = dch_config::SessionOverlay::new();
        display.set(
            "display.verbosity",
            toml::Value::String("quiet".to_string()),
        );
        submit_tx
            .send(Submission::Command {
                command: SessionCommand::Reconfigure {
                    overlay: display,
                    defaults: None,
                    defaults_hash: None,
                    rebuild: false,
                    generation: 0,
                    defaults_written: true,
                },
            })
            .expect("driver channel open");

        // The commit stamps the saver's layer; the cell, unlike the
        // channel, is shared state the failed move below flips — wait
        // for the stamp so the flip cannot outrun the value command.
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            let landed = transcript
                .saver
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .overlay()
                .contains("display.verbosity");
            if landed {
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "the value command's commit lands on the saver"
            );
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }

        // FIFO: the value command is fully applied before the failed
        // move below is even dispatched, so the rollback target is
        // whatever that commit left in the retained config.
        let (_, told, _running) = drive_one_failed_mode_move(
            &submit_tx,
            &mut session_rx,
            &mode_cell,
            dch_config::PermissionMode::Auto,
            &generation,
        )
        .await;
        assert_eq!(
            told,
            dch_config::PermissionMode::Interactive,
            "the failed move rolls back to the enforced mode, not the layers' auto"
        );
        assert_eq!(
            *mode_cell
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
            dch_config::PermissionMode::Interactive,
            "the gate still enforces the mode the restore wrote"
        );
        drop(submit_tx);
        let _ = driver.await;
    }

    #[tokio::test]
    async fn a_model_moved_by_a_value_command_is_recorded_on_the_saver() {
        // `/setg model` moves the loop through the value lane, not the
        // model lane: the commit relabels the saver, so the envelope says
        // the model the session now runs and a resume seeds that one —
        // never the model the file named before the write.
        let mut runner = unreachable_runner().await;
        let (_, state) = TuiObserverState::new().into_observer();
        let (session_tx, _session_rx) = mpsc::unbounded_channel();
        let defaults = dch_config::DchConfig::from_toml_str(
            "[api]\nmodel = \"a\"\nbase_url = \"https://a.example/v1\"\napi_type = \"anthropic\"\napi_key = \"kA\"\n\n\
             [[models]]\nmodel = \"a\"\n\n\
             [[models]]\nmodel = \"b\"\nbase_url = \"https://b.example/v1\"\napi_type = \"openai\"\napi_key = \"kB\"\n",
        )
        .expect("the fixture parses");
        let start = dch_config::resolve(
            &defaults,
            &dch_config::SessionOverlay::new(),
            &dch_config::SessionOverlay::new(),
        )
        .expect("the base resolves");
        let mut context = DriverContext {
            settled_mode: start.runner.permission_mode,
            config: start,
            defaults: Arc::new(defaults),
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
        };
        let transcript = parked_transcript();
        transcript.relabel_model("a");
        let mut overlay = dch_config::SessionOverlay::new();
        overlay.set("api.model", toml::Value::String("b".to_string()));
        apply_reconfigure(
            &mut runner,
            &transcript,
            &session_tx,
            &mut context,
            OverlaySnapshot {
                overlay: overlay.clone(),
                generation: 0,
            },
            None,
            true,
        )
        .await;
        assert_eq!(
            context.config.api.model, "b",
            "the loop rebuilt on the value the layers moved to"
        );
        let pinned = transcript
            .saver
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .model
            .clone();
        assert_eq!(
            pinned, "b",
            "the saver names the model the session runs — a resume seeds b, not a"
        );
    }

    #[tokio::test]
    async fn a_failed_mode_rebuild_restores_a_preflipped_cell_to_the_boot_mode() {
        // The panel half of the same contract: `/mode` flips the shared
        // cell before the command dispatches — that is the mid-run
        // liveness — so a rebuild that cannot stand must hand the old
        // mode back. The cell arrives armed with the requested mode and
        // must leave holding the boot mode; the no-app pin above cannot
        // see this shape, because nothing there pre-flips the cell it
        // watches.
        let runner = unreachable_runner().await;
        let (_, state) = TuiObserverState::new().into_observer();
        let (submit_tx, submit_rx) = mpsc::unbounded_channel();
        let (session_tx, mut session_rx) = mpsc::unbounded_channel();
        let mut context = unreachable_config();
        context.api.fallback_model = Some(String::new());
        let lanes = InteractiveLanes::detached();
        let mode_cell = Arc::clone(&lanes.mode_cell);
        *mode_cell
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) =
            dch_config::PermissionMode::ReadOnly;
        submit_tx
            .send(Submission::Command {
                command: SessionCommand::Mode {
                    mode: dch_config::PermissionMode::ReadOnly,
                    stated: false,
                    generation: 0,
                    defaults: None,
                    defaults_hash: None,
                    defaults_written: true,
                    deferred: None,
                },
            })
            .expect("driver channel open");
        drop(submit_tx);
        let driver = tokio::spawn(Box::pin(run_driver_loop(
            runner,
            submit_rx,
            DriverContext {
                defaults: Arc::new(context.clone()),
                defaults_hash: None,
                overlay: dch_config::SessionOverlay::new(),
                flags: Arc::new(dch_config::SessionOverlay::new()),
                settled_mode: context.runner.permission_mode,
                config: context,
                workdir: std::path::PathBuf::from("."),
                sessions_root: crate::session::sessions_dir(),
                state,
                shutting_down: shutdown_flag(false),
                lanes,
                overrides: RunOverrides {
                    permission_named: false,
                },
            },
            parked_transcript(),
            session_tx,
            Vec::new(),
        )));
        let mut notice = None;
        let mut restored = None;
        for _ in 0..6 {
            let update = tokio::time::timeout(std::time::Duration::from_secs(5), session_rx.recv())
                .await
                .expect("the driver answers the command")
                .expect("the session channel is open when the command lands");
            match update {
                SessionUpdate::Notice { text } => notice = Some(text),
                SessionUpdate::PermissionMode { mode } => restored = Some(mode),
                _ => {}
            }
            if notice.is_some() && restored.is_some() {
                break;
            }
        }
        let notice =
            notice.unwrap_or_else(|| panic!("a failed rebuild posts a notice, not a silent drop"));
        assert!(
            notice.contains("the loop kept its mode"),
            "the notice names the mode still enforced: {notice}"
        );
        assert_eq!(
            *mode_cell
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
            dch_config::PermissionMode::default(),
            "the pre-flipped cell is restored to the boot mode the loop still runs under"
        );
        assert_eq!(
            restored,
            Some(dch_config::PermissionMode::default()),
            "the standing mode is published back — the panel's display \
             copy rolls to what the loop enforces"
        );
        let _ = driver.await;
    }

    #[test]
    fn the_mode_cell_settle_writes_only_while_the_command_still_owns_it() {
        // Both arms of the conditional in one pin: the settle lands
        // while the cell holds the mode the command requested, and is
        // a no-op the moment anything newer has moved the cell — the
        // newer request's own rebuild is the one that settles it.
        let cell: dch_config::SharedPermissionMode =
            std::sync::Arc::new(std::sync::Mutex::new(dch_config::PermissionMode::Auto));
        settle_mode_cell_if_still(
            &cell,
            dch_config::PermissionMode::Auto,
            dch_config::PermissionMode::ReadOnly,
        );
        assert_eq!(
            *cell
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
            dch_config::PermissionMode::ReadOnly,
            "a still-owned cell settles onto the target mode"
        );
        settle_mode_cell_if_still(
            &cell,
            dch_config::PermissionMode::Auto,
            dch_config::PermissionMode::Interactive,
        );
        assert_eq!(
            *cell
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
            dch_config::PermissionMode::ReadOnly,
            "a moved-on cell is left to its newer owner"
        );
    }

    #[test]
    fn a_rebuilds_config_carries_the_live_mode_not_the_bases() {
        // The whole carry in one pin: the base names Auto, the
        // session's cell holds the ReadOnly a `/mode` moved it to, and
        // the config a rebuild prepares names ReadOnly — so the loop's
        // own record, and any later failed `/mode` rollback, restore
        // what the gate actually enforces, never the base's stale
        // spelling.
        let mut config = unreachable_config();
        config.runner.permission_mode = dch_config::PermissionMode::Auto;
        let cell: dch_config::SharedPermissionMode =
            std::sync::Arc::new(std::sync::Mutex::new(dch_config::PermissionMode::ReadOnly));
        carry_live_permission_mode(&mut config, &cell);
        assert_eq!(
            config.runner.permission_mode,
            dch_config::PermissionMode::ReadOnly,
            "the rebuild's config names the cell's live mode"
        );
    }

    #[tokio::test]
    async fn an_older_failed_mode_rebuild_leaves_a_newer_flip_alone() {
        // The race the conditional settle closes, in the interleaving
        // that produced it: `/mode ReadOnly` is keyed and its rebuild
        // starts, `/mode Interactive` is keyed while that rebuild
        // still stands — the panel's second flip is the cell's newest
        // word. The older rebuild's rollback must leave the newer flip
        // where it is (the old unconditional write dragged the cell
        // back mid-window, and a queued prompt could dispatch under
        // the reverted mode); the newer command's own rebuild is the
        // one that settles the cell.
        let runner = unreachable_runner().await;
        let (_, state) = TuiObserverState::new().into_observer();
        let (submit_tx, submit_rx) = mpsc::unbounded_channel();
        let (session_tx, mut session_rx) = mpsc::unbounded_channel();
        let mut context = unreachable_config();
        context.api.fallback_model = Some(String::new());
        let lanes = InteractiveLanes::detached();
        let mode_cell = Arc::clone(&lanes.mode_cell);
        // The panel keyed ReadOnly first, Interactive second: the cell
        // holds the newest flip before the driver drains the first
        // command.
        *mode_cell
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) =
            dch_config::PermissionMode::Interactive;
        submit_tx
            .send(Submission::Command {
                command: SessionCommand::Mode {
                    mode: dch_config::PermissionMode::ReadOnly,
                    stated: false,
                    generation: 0,
                    defaults: None,
                    defaults_hash: None,
                    defaults_written: true,
                    deferred: None,
                },
            })
            .expect("driver channel open");
        drop(submit_tx);
        let driver = tokio::spawn(Box::pin(run_driver_loop(
            runner,
            submit_rx,
            DriverContext {
                defaults: Arc::new(context.clone()),
                defaults_hash: None,
                overlay: dch_config::SessionOverlay::new(),
                flags: Arc::new(dch_config::SessionOverlay::new()),
                settled_mode: context.runner.permission_mode,
                config: context,
                workdir: std::path::PathBuf::from("."),
                sessions_root: crate::session::sessions_dir(),
                state,
                shutting_down: shutdown_flag(false),
                lanes,
                overrides: RunOverrides {
                    permission_named: false,
                },
            },
            parked_transcript(),
            session_tx,
            Vec::new(),
        )));
        let mut notice = None;
        for _ in 0..6 {
            let update = tokio::time::timeout(std::time::Duration::from_secs(5), session_rx.recv())
                .await
                .expect("the driver answers the command")
                .expect("the session channel is open when the command lands");
            if let SessionUpdate::Notice { text } = update {
                notice = Some(text);
                break;
            }
        }
        let notice =
            notice.unwrap_or_else(|| panic!("a failed rebuild posts a notice, not a silent drop"));
        assert!(
            notice.contains("the loop kept its mode"),
            "the failed rebuild names the mode it kept: {notice}"
        );
        assert_eq!(
            *mode_cell
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
            dch_config::PermissionMode::Interactive,
            "the newer flip survives the older rebuild's rollback — \
             the cell belongs to the newest request"
        );
        let _ = driver.await;
    }

    #[tokio::test]
    async fn a_rebuild_that_flips_redact_secrets_moves_the_span_content_path() {
        use crate::telemetry::test_support::{Recorded, record_turn_input_through};
        let _switch = crate::telemetry::test_support::lock_prompt_switch();
        let dir = tempfile::tempdir().expect("sessions tempdir");
        let handle = crate::telemetry::configured_handle(
            dir.path(),
            "[telemetry]\ndetail = \"full\"\ncapture = [\"prompts\", \"responses\"]\n\
             [[telemetry.sinks]]\ntype = \"file\"\n[security]\nredact_secrets = false\n",
        );
        let runner = unreachable_runner().await;
        let mut runner = runner;
        let saver = Arc::new(crate::session::SessionSaver::with_base_dir(
            uuid::Uuid::new_v4(),
            "m".to_string(),
            dir.path().to_path_buf(),
        ));
        let transcript = TranscriptWorker::spawn(Arc::clone(&saver)).0;
        let (session_tx, _session_rx) = mpsc::unbounded_channel();
        let (_, state) = TuiObserverState::new().into_observer();
        let mut lanes = InteractiveLanes::detached();
        lanes.telemetry = handle;
        let mut base = unreachable_config();
        base.security.redact_secrets = false;
        let mut context = DriverContext {
            settled_mode: base.clone().runner.permission_mode,
            config: base.clone(),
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
        };
        let recorded = Recorded::default();
        loopctl::tracing_spans::set_turn_content_capture(true);
        let secret = "api_key=abcdefghijklmnop\nport = 8080\n";
        let seen = record_turn_input_through(&recorded, secret);
        assert!(
            seen.contains("abcdefghijklmnop"),
            "under the launch value the span content path records verbatim: {seen:?}"
        );
        let mut overlay = context.overlay.clone();
        overlay.set("security.redact_secrets", toml::Value::Boolean(true));
        apply_reconfigure(
            &mut runner,
            &transcript,
            &session_tx,
            &mut context,
            OverlaySnapshot {
                overlay,
                generation: 0,
            },
            None,
            true,
        )
        .await;
        assert!(
            context.config.security.redact_secrets,
            "the rebuild committed the flipped key"
        );
        let seen = record_turn_input_through(&recorded, secret);
        assert!(
            !seen.contains("abcdefghijklmnop"),
            "the commit moved the span content switches: a turn input recorded after it is scrubbed: {seen:?}"
        );
        loopctl::tracing_spans::set_turn_content_capture(false);
    }

    #[tokio::test]
    #[allow(clippy::too_many_lines)]
    async fn written_defaults_ride_the_mode_move_and_are_adopted_only_by_a_standing_build() {
        // A `/setg permission_mode` hands the written defaults to the mode
        // command. A build that cannot stand on them — a blank fallback in
        // the file — leaves the session on the defaults it ran, on the
        // context and the saver alike, hands those back to the display, and
        // the notice says the file was written; a build that stands adopts
        // them, hash included.
        let dir = tempfile::tempdir().expect("sessions tempdir");
        let mut runner = unreachable_runner().await;
        let saver = Arc::new(crate::session::SessionSaver::with_base_dir(
            uuid::Uuid::new_v4(),
            "m".to_string(),
            dir.path().to_path_buf(),
        ));
        let transcript = TranscriptWorker::spawn(Arc::clone(&saver)).0;
        let (session_tx, mut session_rx) = mpsc::unbounded_channel();
        let (_, state) = TuiObserverState::new().into_observer();
        let lanes = InteractiveLanes::detached();
        let mut context = DriverContext {
            settled_mode: unreachable_config().runner.permission_mode,
            config: unreachable_config(),
            defaults: Arc::new(dch_config::DchConfig::default()),
            defaults_hash: Some(0xABCD),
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
        };
        transcript.set_defaults_hash(Some(0xABCD));
        let window_before = context.state.context_window.load(Ordering::SeqCst);
        let mut written = dch_config::DchConfig::default();
        written.api.fallback_model = Some(String::new());
        move_mode(
            &mut runner,
            &transcript,
            &session_tx,
            &mut context,
            ModeMove {
                mode: dch_config::PermissionMode::ReadOnly,
                stated: true,
                generation: 0,
                defaults: Some(Box::new(written)),
                defaults_hash: Some(0xBEEF),
                written: true,
                deferred: None,
            },
        )
        .await;
        assert_eq!(
            context.defaults_hash,
            Some(0xABCD),
            "a build that could not stand adopts neither the written defaults nor their hash"
        );
        assert_eq!(
            context.state.context_window.load(Ordering::SeqCst),
            window_before,
            "and leaves the context bar on the window of the runner it kept"
        );
        assert_eq!(
            context.defaults.api.fallback_model, None,
            "the context keeps the defaults the loop ran"
        );
        assert_eq!(
            transcript
                .saver
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .defaults_hash,
            Some(0xABCD),
            "and so does the saver"
        );
        let mut handed_back = None;
        let mut said = false;
        while let Ok(update) = session_rx.try_recv() {
            match update {
                SessionUpdate::ConfigRestored { defaults, .. } => handed_back = defaults,
                SessionUpdate::Notice { text } if text.contains("the rebuild failed") => {
                    said = text.contains("written to the defaults file");
                }
                _ => {}
            }
        }
        let handed_back = handed_back.expect("the restore hands the running defaults back");
        let running = dch_config::DchConfig::from_toml_value(handed_back)
            .expect("the restore's document is one the loader reads back");
        assert_eq!(
            running.api.fallback_model, None,
            "and they are the ones the loop ran, not the written file's"
        );
        assert!(
            said,
            "the notice says the file was written and the session kept its defaults"
        );

        // A build that stands adopts them.
        let mut written = dch_config::DchConfig::default();
        written.display.theme = "nord".to_string();
        written.api.model = "written-model".to_string();
        written.api.context_window = Some(128_000);
        let live = context.state.overlay_generation.load(Ordering::SeqCst);
        move_mode(
            &mut runner,
            &transcript,
            &session_tx,
            &mut context,
            ModeMove {
                mode: dch_config::PermissionMode::Auto,
                stated: true,
                generation: live,
                defaults: Some(Box::new(written)),
                defaults_hash: Some(0xBEEF),
                written: true,
                deferred: None,
            },
        )
        .await;
        assert_eq!(
            context.defaults_hash,
            Some(0xBEEF),
            "the written file's hash"
        );
        assert_eq!(
            context.defaults.display.theme, "nord",
            "and the written file's defaults"
        );
        assert_eq!(
            context.config.api.model, "written-model",
            "the runner was built on the model the written file names"
        );
        assert_eq!(
            context.state.context_window.load(Ordering::SeqCst),
            128_000,
            "the context bar reads the window the file named, as the rebuilt runner holds it"
        );
        assert_eq!(
            runner.context_window(),
            128_000,
            "which is the installed runner's own"
        );
        assert_eq!(
            transcript
                .saver
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .model,
            "written-model",
            "and the saver was relabelled from it, so a later resume resolves on the model that served"
        );
        assert_eq!(
            transcript
                .saver
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .defaults_hash,
            Some(0xBEEF),
            "stamped on the saver beside them"
        );
    }

    #[tokio::test]
    async fn a_mode_move_adopting_redacting_defaults_moves_the_saved_recall_s_scrubbing_too() {
        let _switch = crate::telemetry::test_support::lock_prompt_switch();
        let dir = tempfile::tempdir().expect("sessions tempdir");
        let mut runner = unreachable_runner().await;
        let mut running = unreachable_config();
        running.security.redact_secrets = false;
        let mut defaults = dch_config::DchConfig::default();
        defaults.security.redact_secrets = false;
        let (mut context, transcript) = parked_context(dir.path(), running, defaults);
        let (session_tx, _session_rx) = mpsc::unbounded_channel();
        let mut written = dch_config::DchConfig::default();
        written.security.redact_secrets = true;
        written.api.model = "written-model".to_string();
        written.api.context_window = Some(128_000);
        assert!(
            !context.config.security.redact_secrets,
            "redaction off, as the session ran"
        );
        let saver = || {
            transcript
                .saver
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone()
        };
        assert!(
            !saver().recalls_redacted(),
            "and the saver wrote its recall as sent"
        );
        let live = context.state.overlay_generation.load(Ordering::SeqCst);
        move_mode(
            &mut runner,
            &transcript,
            &session_tx,
            &mut context,
            ModeMove {
                mode: dch_config::PermissionMode::Auto,
                stated: true,
                generation: live,
                defaults: Some(Box::new(written)),
                defaults_hash: Some(0xBEEF),
                written: true,
                deferred: None,
            },
        )
        .await;
        assert_eq!(
            context.config.api.model, "written-model",
            "the runner was built on the written defaults, so the commit is the mode path's"
        );
        assert!(
            context.config.security.redact_secrets,
            "and the committed configuration redacts"
        );
        assert!(
            saver().recalls_redacted(),
            "so the saver scrubs its recall from the next write: one commit moved both redactions"
        );
    }

    #[tokio::test]
    async fn a_mode_move_adopting_defaults_moves_the_saver_s_coupled_pair_with_them() {
        let dir = tempfile::tempdir().expect("sessions tempdir");
        let mut runner = unreachable_runner().await;
        let (mut context, transcript) = parked_context(
            dir.path(),
            unreachable_config(),
            dch_config::DchConfig::default(),
        );
        let launch = dch_config::fields::RunnerCoupling {
            read_max_bytes: 40_000,
            max_tool_output_chars: 70_000,
        };
        transcript.refresh_coupling(launch);
        let (session_tx, _session_rx) = mpsc::unbounded_channel();
        let live = context.state.overlay_generation.load(Ordering::SeqCst);
        let mut written = dch_config::DchConfig::default();
        written.api.fallback_model = Some(String::new());
        written.runner.max_tool_output_chars = 100_000;
        move_mode(
            &mut runner,
            &transcript,
            &session_tx,
            &mut context,
            ModeMove {
                mode: dch_config::PermissionMode::ReadOnly,
                stated: true,
                generation: live,
                defaults: Some(Box::new(written)),
                defaults_hash: Some(0xBEEF),
                written: true,
                deferred: None,
            },
        )
        .await;
        let coupling = || {
            transcript
                .saver
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .coupling()
        };
        assert_eq!(
            coupling().map(|pair| pair.max_tool_output_chars),
            Some(launch.max_tool_output_chars),
            "a build that could not stand on the written defaults adopts neither them nor their pair"
        );
        let mut written = dch_config::DchConfig::default();
        written.runner.max_tool_output_chars = 100_000;
        written.api.model = "written-model".to_string();
        written.api.context_window = Some(128_000);
        let live = context.state.overlay_generation.load(Ordering::SeqCst);
        move_mode(
            &mut runner,
            &transcript,
            &session_tx,
            &mut context,
            ModeMove {
                mode: dch_config::PermissionMode::Auto,
                stated: true,
                generation: live,
                defaults: Some(Box::new(written)),
                defaults_hash: Some(0xBEEF),
                written: true,
                deferred: None,
            },
        )
        .await;
        assert_eq!(context.defaults.runner.max_tool_output_chars, 100_000);
        assert_eq!(
            coupling(),
            Some(dch_config::fields::RunnerCoupling::below_overlay(
                &context.defaults,
                &context.flags
            )),
            "the saver judges its next edit against the adopted defaults' pair"
        );
        assert_eq!(
            coupling().map(|pair| pair.max_tool_output_chars),
            Some(100_000)
        );
    }

    /// A context parked on a saver under `dir`, with the given defaults and config.
    fn parked_context(
        dir: &std::path::Path,
        config: dch_config::DchConfig,
        defaults: dch_config::DchConfig,
    ) -> (DriverContext, TranscriptHandle) {
        let saver = Arc::new(crate::session::SessionSaver::with_base_dir(
            uuid::Uuid::new_v4(),
            "m".to_string(),
            dir.to_path_buf(),
        ));
        let transcript = TranscriptWorker::spawn(Arc::clone(&saver)).0;
        let context = DriverContext {
            settled_mode: config.runner.permission_mode,
            config,
            defaults: Arc::new(defaults),
            defaults_hash: Some(0xABCD),
            overlay: dch_config::SessionOverlay::new(),
            flags: Arc::new(dch_config::SessionOverlay::new()),
            workdir: std::path::PathBuf::from("."),
            sessions_root: dir.to_path_buf(),
            state: TuiObserverState::new().into_observer().1,
            shutting_down: shutdown_flag(false),
            lanes: InteractiveLanes::detached(),
            overrides: RunOverrides {
                permission_named: false,
            },
        };
        transcript.set_defaults_hash(Some(0xABCD));
        (context, transcript)
    }

    #[tokio::test]
    async fn a_stale_reconfigure_hands_the_carried_defaults_back_and_adopts_nothing() {
        // Dated before a change the driver already made, a reconfigure that
        // carried written defaults is refused before any adoption: the
        // context keeps its defaults and their hash, the saver's hash
        // with them, the restore hands the running defaults back to the
        // display, and nothing of the request commits — no overlay, no
        // announce.
        let dir = tempfile::tempdir().expect("sessions tempdir");
        let runner = unreachable_runner().await;
        let mut runner = runner;
        let (mut context, transcript) = parked_context(
            dir.path(),
            unreachable_config(),
            dch_config::DchConfig::default(),
        );
        let (session_tx, mut session_rx) = mpsc::unbounded_channel();
        // A rotation landed: the driver's count moved past the snapshot's date.
        context
            .state
            .overlay_generation
            .fetch_add(1, Ordering::SeqCst);
        let mut written = dch_config::DchConfig::default();
        written.runner.max_turns = 9;
        apply_reconfigure(
            &mut runner,
            &transcript,
            &session_tx,
            &mut context,
            OverlaySnapshot {
                overlay: dch_config::SessionOverlay::new(),
                generation: 0,
            },
            Some(AdoptedDefaults {
                config: Box::new(written),
                hash: 0xBEEF,
                written: true,
            }),
            false,
        )
        .await;
        assert_eq!(
            context.defaults_hash,
            Some(0xABCD),
            "a stale request's defaults are not the session's"
        );
        assert_eq!(
            context.defaults.runner.max_turns,
            dch_config::DchConfig::default().runner.max_turns,
            "and the context still runs the defaults it ran"
        );
        assert_eq!(
            transcript
                .saver
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .defaults_hash,
            Some(0xABCD),
            "the saver's hash with them"
        );
        let mut restored = None;
        let mut said = false;
        let mut committed = false;
        let mut running = None;
        while let Ok(update) = session_rx.try_recv() {
            match update {
                SessionUpdate::ConfigRestored { defaults, .. } => restored = defaults,
                SessionUpdate::Notice { text }
                    if text.contains("the session changed under that command") =>
                {
                    said = true;
                }
                SessionUpdate::OverlayCommitted { .. } => committed = true,
                SessionUpdate::RunningConfig { config } => running = Some(config),
                _ => {}
            }
        }
        assert!(said, "the refusal is said");
        let restored = restored.expect("the restore carries the running defaults back");
        let running_config =
            running.expect("the refusal publishes the configuration the retained runner runs on");
        let running_config = dch_config::DchConfig::from_toml_value(running_config)
            .expect("the published document is one the loader reads back");
        assert_eq!(
            running_config.api.base_url, "http://127.0.0.1:1",
            "and it is the retained runner's own, which the restored layers do not resolve to"
        );
        let running = dch_config::DchConfig::from_toml_value(restored)
            .expect("the restore's document is one the loader reads back");
        assert_eq!(
            running.runner.max_turns,
            dch_config::DchConfig::default().runner.max_turns,
            "and they are the ones the loop ran, not the written file's"
        );
        assert!(
            !committed,
            "nothing of the request committed, so the saver was not announced"
        );
    }

    #[tokio::test]
    async fn a_stale_mode_move_hands_the_running_configuration_back_with_the_layers() {
        // A /mode dated before a change the driver already made is refused
        // whole: the layers go back with the driver's count, the mode the
        // loop runs is told, and the configuration the retained runner was
        // built on is published behind them — the restored layers may be
        // ones no runner can be built from, and the display must not
        // re-resolve them over the one that runs. Nothing of the move
        // commits.
        let dir = tempfile::tempdir().expect("sessions tempdir");
        let runner = unreachable_runner().await;
        let mut runner = runner;
        let (mut context, transcript) = parked_context(
            dir.path(),
            unreachable_config(),
            dch_config::DchConfig::default(),
        );
        let (session_tx, mut session_rx) = mpsc::unbounded_channel();
        let overlay_before = context.overlay.clone();
        context
            .state
            .overlay_generation
            .fetch_add(1, Ordering::SeqCst);
        move_mode(
            &mut runner,
            &transcript,
            &session_tx,
            &mut context,
            ModeMove {
                mode: dch_config::PermissionMode::ReadOnly,
                stated: true,
                generation: 0,
                defaults: None,
                defaults_hash: None,
                written: true,
                deferred: None,
            },
        )
        .await;
        let mut running = None;
        let mut committed = false;
        let mut told = false;
        while let Ok(update) = session_rx.try_recv() {
            match update {
                SessionUpdate::RunningConfig { config } => running = Some(config),
                SessionUpdate::OverlayCommitted { .. } => committed = true,
                SessionUpdate::PermissionMode { mode } => {
                    told = mode == context.config.runner.permission_mode;
                }
                _ => {}
            }
        }
        let running =
            running.expect("the refusal publishes the configuration the retained runner runs on");
        let running = dch_config::DchConfig::from_toml_value(running)
            .expect("the published document is one the loader reads back");
        assert_eq!(
            running.api.base_url, "http://127.0.0.1:1",
            "and it is the retained runner's own, which the restored layers do not resolve to"
        );
        assert!(told, "the mode the loop runs is told beside it");
        assert!(
            !committed,
            "nothing of the refused move commits, so the saver was not announced"
        );
        assert_eq!(
            context.overlay.get("runner.permission_mode"),
            overlay_before.get("runner.permission_mode"),
            "the refused mode never lands on the session's layer"
        );
    }

    #[tokio::test]
    async fn a_commit_puts_the_accepted_setting_on_disk_without_a_publish() {
        // A display-only /set commits without a build, and no display ever
        // publishes for it — the session is left idle, or a resume moves the
        // saver before the verdict is drained. The commit itself queues the
        // envelope: the writer lands the session's turn beneath the accepted
        // overlay, and the file says what the session chose.
        let dir = tempfile::tempdir().expect("sessions tempdir");
        let id = uuid::Uuid::new_v4();
        let saver = Arc::new(crate::session::SessionSaver::with_base_dir(
            id,
            "m".to_string(),
            dir.path().to_path_buf(),
        ));
        let (transcript, worker) = TranscriptWorker::spawn(Arc::clone(&saver));
        assert!(
            transcript.send(
                vec![TuiMessage::User {
                    text: "the turn before the setting".to_string(),
                    timestamp: chrono::Utc::now(),
                    steered: false,
                    unsent: false,
                }],
                crate::session::SessionTokens::default(),
            ),
            "the session's turn is published"
        );
        let runner = unreachable_runner().await;
        let mut runner = runner;
        let running = unreachable_config();
        let (mut context, _) = parked_context(dir.path(), running.clone(), running.clone());
        let (session_tx, _session_rx) = mpsc::unbounded_channel();
        let mut themed = dch_config::SessionOverlay::new();
        themed.set("display.theme", toml::Value::String("nord".to_string()));
        apply_reconfigure(
            &mut runner,
            &transcript,
            &session_tx,
            &mut context,
            OverlaySnapshot {
                overlay: themed,
                generation: 0,
            },
            None,
            false,
        )
        .await;
        worker.join();
        let loaded = crate::session::load_with_meta_in(id, dir.path())
            .expect("the file stands with the committed envelope");
        assert_eq!(
            loaded.messages.len(),
            1,
            "the conversation is the turn that was published"
        );
        assert_eq!(
            loaded.overlay.get("display.theme"),
            Some(&toml::Value::String("nord".to_string())),
            "and the file carries the accepted setting, with no display publish for it"
        );
    }

    #[tokio::test]
    async fn a_candidate_defaults_hash_reaches_the_saver_only_with_the_commit() {
        // The written defaults' hash is a candidate until the configuration
        // commits. A resolution that refuses and a build that cannot stand
        // both leave the saver naming the defaults the loop still runs —
        // a save pinned meanwhile cannot say the session ran on the written
        // file — and only the commit, a rebuild's or a commit-free one,
        // stamps the written file's hash.
        let dir = tempfile::tempdir().expect("sessions tempdir");
        let runner = unreachable_runner().await;
        let mut runner = runner;
        let (mut context, transcript) = parked_context(
            dir.path(),
            unreachable_config(),
            dch_config::DchConfig::default(),
        );
        let (session_tx, _session_rx) = mpsc::unbounded_channel();
        let saver_hash = |transcript: &TranscriptHandle| {
            transcript
                .saver
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .defaults_hash
        };

        let mut refused = dch_config::DchConfig::default();
        refused.runner.read_max_bytes = 65_537;
        apply_reconfigure(
            &mut runner,
            &transcript,
            &session_tx,
            &mut context,
            OverlaySnapshot {
                overlay: dch_config::SessionOverlay::new(),
                generation: 0,
            },
            Some(AdoptedDefaults {
                config: Box::new(refused),
                hash: 0xBEEF,
                written: true,
            }),
            false,
        )
        .await;
        assert_eq!(
            saver_hash(&transcript),
            Some(0xABCD),
            "a resolution that refuses leaves the saver on the hash of the defaults the loop runs"
        );
        assert_eq!(
            context.defaults_hash,
            Some(0xABCD),
            "and the context with it"
        );

        let mut unbuilt = dch_config::DchConfig::default();
        unbuilt.api.fallback_model = Some(String::new());
        let mut breaking = dch_config::SessionOverlay::new();
        breaking.set("runner.max_turns", toml::Value::Integer(7));
        let live = context.state.overlay_generation.load(Ordering::SeqCst);
        apply_reconfigure(
            &mut runner,
            &transcript,
            &session_tx,
            &mut context,
            OverlaySnapshot {
                overlay: breaking,
                generation: live,
            },
            Some(AdoptedDefaults {
                config: Box::new(unbuilt),
                hash: 0xBEEF,
                written: true,
            }),
            true,
        )
        .await;
        assert_eq!(
            saver_hash(&transcript),
            Some(0xABCD),
            "a build that cannot stand never moved the saver's hash to the candidate"
        );
        assert_eq!(context.defaults_hash, Some(0xABCD), "or the context's");

        let mut written = unreachable_config();
        written.display.theme = "nord".to_string();
        let mut themed = dch_config::SessionOverlay::new();
        themed.set("display.theme", toml::Value::String("nord".to_string()));
        let live = context.state.overlay_generation.load(Ordering::SeqCst);
        apply_reconfigure(
            &mut runner,
            &transcript,
            &session_tx,
            &mut context,
            OverlaySnapshot {
                overlay: themed,
                generation: live,
            },
            Some(AdoptedDefaults {
                config: Box::new(written),
                hash: 0xBEEF,
                written: true,
            }),
            false,
        )
        .await;
        assert_eq!(
            saver_hash(&transcript),
            Some(0xBEEF),
            "the commit that adopts the written defaults stamps their hash on the saver"
        );
        assert_eq!(
            context.config.api.base_url, "http://127.0.0.1:1",
            "and a written file naming the running construction commits without a build"
        );
    }

    #[tokio::test]
    async fn an_adopted_defaults_edit_refreshes_the_pair_the_saver_judges_by() {
        // The saver launched judging the coupled limits against a cap of
        // 70 000. A written defaults file moves the cap to 100 000 and the
        // commit adopts it: the saver's pair is rebuilt from the layer below
        // the session overlay — the adopted defaults under the flags — so an
        // edit the driver accepted against the new cap is not judged against
        // the launch's. A commit that adopts nothing leaves the pair alone.
        let dir = tempfile::tempdir().expect("sessions tempdir");
        let runner = unreachable_runner().await;
        let mut runner = runner;
        let mut defaults = dch_config::DchConfig::default();
        defaults.runner.read_max_bytes = 40_000;
        defaults.runner.max_tool_output_chars = 70_000;
        let (mut context, transcript) =
            parked_context(dir.path(), unreachable_config(), defaults.clone());
        let (session_tx, _session_rx) = mpsc::unbounded_channel();
        let coupling = |transcript: &TranscriptHandle| {
            transcript
                .saver
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .coupling()
        };
        assert_eq!(
            coupling(&transcript),
            None,
            "the fixture: the parked saver judges by no pair until one is set"
        );
        transcript.refresh_coupling(dch_config::fields::RunnerCoupling::below_overlay(
            &defaults,
            &context.flags,
        ));
        let mut written = unreachable_config();
        written.runner.read_max_bytes = 40_000;
        written.runner.max_tool_output_chars = 100_000;
        let live = context.state.overlay_generation.load(Ordering::SeqCst);
        apply_reconfigure(
            &mut runner,
            &transcript,
            &session_tx,
            &mut context,
            OverlaySnapshot {
                overlay: dch_config::SessionOverlay::new(),
                generation: live,
            },
            Some(AdoptedDefaults {
                config: Box::new(written.clone()),
                hash: 0xBEEF,
                written: true,
            }),
            false,
        )
        .await;
        assert_eq!(
            coupling(&transcript),
            Some(dch_config::fields::RunnerCoupling::below_overlay(
                &written,
                &context.flags
            )),
            "the commit that adopts the written defaults rebuilds the pair from the layer below the overlay"
        );
        assert_eq!(
            coupling(&transcript).map(|pair| pair.max_tool_output_chars),
            Some(100_000),
            "the adopted cap, not the launch's"
        );
    }

    #[tokio::test]
    async fn a_snapshot_that_asks_for_no_build_rebuilds_when_the_runner_would_run_differently() {
        // The installed runner's configuration decides a display-only
        // snapshot's fate. A default the rotation adopted under a cleared
        // override moves the turn limit the runner holds: the driver builds
        // before it commits, so the next run takes the new limit. And layers
        // no runner can be built from are not committed either: the build is
        // attempted, fails, and the engine keeps its own configuration.
        let dir = tempfile::tempdir().expect("sessions tempdir");
        let runner = unreachable_runner().await;
        let mut runner = runner;
        let mut built = unreachable_config();
        built.runner.max_turns = 200;
        let (mut context, transcript) = parked_context(dir.path(), built.clone(), built.clone());
        let (session_tx, _session_rx) = mpsc::unbounded_channel();
        let mut written = built.clone();
        written.runner.max_turns = 50;
        apply_reconfigure(
            &mut runner,
            &transcript,
            &session_tx,
            &mut context,
            OverlaySnapshot {
                overlay: dch_config::SessionOverlay::new(),
                generation: 0,
            },
            Some(AdoptedDefaults {
                config: Box::new(written),
                hash: 0xBEEF,
                written: true,
            }),
            false,
        )
        .await;
        assert_eq!(
            context.config.runner.max_turns, 50,
            "the snapshot asked for no build, but the runner would have run 200: it was built"
        );
        assert_eq!(
            context.defaults_hash,
            Some(0xBEEF),
            "and the written defaults were adopted by the standing build"
        );

        let mut unbuildable = built;
        unbuildable.api.fallback_model = Some(String::new());
        apply_reconfigure(
            &mut runner,
            &transcript,
            &session_tx,
            &mut context,
            OverlaySnapshot {
                overlay: dch_config::SessionOverlay::new(),
                generation: 0,
            },
            Some(AdoptedDefaults {
                config: Box::new(unbuildable),
                hash: 0xCAFE,
                written: true,
            }),
            false,
        )
        .await;
        assert_eq!(
            context.config.runner.max_turns, 50,
            "layers no runner can be built from are not committed: the engine's configuration stays"
        );
        assert_eq!(
            context.defaults_hash,
            Some(0xBEEF),
            "and the defaults with them"
        );
    }

    #[tokio::test]
    async fn a_failed_rebuild_keeps_the_settled_mode_not_the_pending_cell() {
        // The display flipped the cell for a mode request still in flight
        // when an unrelated rebuild fails. The rollback leaves the settled
        // mode where it was — the one the engine runs — and when the mode
        // command is then refused as stale, the cell settles to that mode,
        // not to the one the refusal just rejected.
        let dir = tempfile::tempdir().expect("sessions tempdir");
        let runner = unreachable_runner().await;
        let mut runner = runner;
        let (mut context, transcript) = parked_context(
            dir.path(),
            unreachable_config(),
            dch_config::DchConfig::default(),
        );
        let (session_tx, _session_rx) = mpsc::unbounded_channel();
        let cell = Arc::clone(&context.lanes.mode_cell);
        assert_eq!(
            *cell
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
            dch_config::PermissionMode::default(),
            "the fixture: the settled mode is the default"
        );
        *cell
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) =
            dch_config::PermissionMode::ReadOnly;
        let mut overlay = context.overlay.clone();
        overlay.set("api.fallback_model", toml::Value::String(String::new()));
        apply_reconfigure(
            &mut runner,
            &transcript,
            &session_tx,
            &mut context,
            OverlaySnapshot {
                overlay,
                generation: 0,
            },
            None,
            true,
        )
        .await;
        assert_eq!(
            context.config.runner.permission_mode,
            dch_config::PermissionMode::default(),
            "the rollback kept the settled mode, not the cell's pending one"
        );
        move_mode(
            &mut runner,
            &transcript,
            &session_tx,
            &mut context,
            ModeMove {
                mode: dch_config::PermissionMode::ReadOnly,
                stated: true,
                generation: 0,
                defaults: None,
                defaults_hash: None,
                written: true,
                deferred: None,
            },
        )
        .await;
        assert_eq!(
            *cell
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
            dch_config::PermissionMode::default(),
            "the stale refusal settles the cell to the mode the loop runs, not the rejected one"
        );
    }

    #[tokio::test]
    async fn a_commit_that_moves_the_configured_rules_reseeds_the_gate() {
        // A reload that changed the configured rules reaches the gate with
        // the commit that names them: a deny added to the file is in force
        // at the next dispatch, healthy or damaged — and with damage
        // standing, no configured allow comes back with it.
        let mut defaults = unreachable_config();
        defaults.permissions.rules = vec![dch_config::PermissionRuleConfig {
            id: Some("deny-push".to_string()),
            outcome: dch_config::PermissionRuleOutcome::Deny,
            tool: None,
            shell_prefix: Some("git push".to_string()),
            path_glob: None,
        }];
        let dir = tempfile::tempdir().expect("sessions tempdir");
        let runner = unreachable_runner().await;
        let mut runner = runner;
        let (mut context, transcript) =
            parked_context(dir.path(), unreachable_config(), defaults.clone());
        let (session_tx, _session_rx) = mpsc::unbounded_channel();
        apply_reconfigure(
            &mut runner,
            &transcript,
            &session_tx,
            &mut context,
            OverlaySnapshot {
                overlay: dch_config::SessionOverlay::new(),
                generation: 0,
            },
            Some(AdoptedDefaults {
                config: Box::new(defaults),
                hash: 0xBEEF,
                written: true,
            }),
            true,
        )
        .await;
        let rules = context
            .lanes
            .config_rules_cell
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        assert!(
            rules.iter().any(|rule| matches!(
                rule,
                dch_permissions::Rule {
                    matcher: dch_permissions::Matcher::ShellPrefix(prefix),
                    ..
                } if prefix == "git push"
            )),
            "the reload's deny is in the gate: {rules:?}"
        );

        let mut with_allow = unreachable_config();
        with_allow.permissions.rules = vec![dch_config::PermissionRuleConfig {
            id: Some("allow-bash".to_string()),
            outcome: dch_config::PermissionRuleOutcome::Allow,
            tool: Some("Bash".to_string()),
            shell_prefix: None,
            path_glob: None,
        }];
        context.lanes.memory.adopt(Vec::new(), Vec::new(), true);
        apply_reconfigure(
            &mut runner,
            &transcript,
            &session_tx,
            &mut context,
            OverlaySnapshot {
                overlay: dch_config::SessionOverlay::new(),
                generation: 0,
            },
            Some(AdoptedDefaults {
                config: Box::new(with_allow),
                hash: 0xCAFE,
                written: true,
            }),
            true,
        )
        .await;
        let rules = context
            .lanes
            .config_rules_cell
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        assert!(
            rules
                .iter()
                .all(|rule| rule.outcome != dch_permissions::PermissionOutcome::Allow),
            "with damage standing the reload restores no configured allow: {rules:?}"
        );
    }

    /// A display-only snapshot dated before a rollback is refused as stale.
    ///
    /// The rollback moved the driver's count, so a snapshot keyed by the
    /// panel while a rebuild was still failing — dated before the
    /// restoration — does not commit its layers over the restored ones
    /// without a build: the driver answers the stale refusal, and the
    /// overlay the loop runs under keeps the theme it restored.
    async fn assert_a_snapshot_dated_before_the_rollback_is_refused(
        runner: &mut dch_loop::Runner,
        transcript: &TranscriptHandle,
        session_tx: &mpsc::UnboundedSender<SessionUpdate>,
        session_rx: &mut mpsc::UnboundedReceiver<SessionUpdate>,
        context: &mut DriverContext,
        theme: Option<toml::Value>,
    ) {
        // The rollback moved the driver's count: a display-only snapshot
        // dated before it is refused as stale instead of committing its
        // layers over the restored ones without a build.
        assert_eq!(
            context.state.overlay_generation.load(Ordering::SeqCst),
            1,
            "the failed build moved the count once"
        );
        let mut late = context.overlay.clone();
        late.remove("display.theme");
        apply_reconfigure(
            &mut *runner,
            transcript,
            session_tx,
            context,
            OverlaySnapshot {
                overlay: late,
                generation: 0,
            },
            None,
            false,
        )
        .await;
        assert_eq!(
            context.overlay.get("display.theme"),
            theme.as_ref(),
            "a snapshot dated before the rollback does not commit over the restored layers"
        );
        loop {
            let update = tokio::time::timeout(std::time::Duration::from_secs(5), session_rx.recv())
                .await
                .expect("the driver answers the stale snapshot")
                .expect("the channel is open");
            if let SessionUpdate::Notice { text } = update
                && text.contains("the session changed under that command")
            {
                break;
            }
        }
    }

    #[tokio::test]
    async fn a_reconfigure_adopt_commits_the_layers_and_a_failed_rebuild_restores_them() {
        // The adopt path (rebuild=false) commits overlay, config, and
        // saver; a failed rebuild (rebuild=true) rolls the overlay back
        // to the panel's previous layers and tells the display via
        // ConfigRestored — the `/mode` rollback pattern, generalized.
        let mut runner = unreachable_runner().await;
        let dir = tempfile::tempdir().expect("sessions tempdir");
        let saver = Arc::new(crate::session::SessionSaver::with_base_dir(
            uuid::Uuid::new_v4(),
            "m".to_string(),
            dir.path().to_path_buf(),
        ));
        let transcript = TranscriptWorker::spawn(Arc::clone(&saver)).0;
        let (session_tx, mut session_rx) = mpsc::unbounded_channel();

        // The display key rides the overlay (a /set theme, in effect).
        let mut overlay = dch_config::SessionOverlay::new();
        overlay.set("display.theme", toml::Value::String("nord".to_string()));
        let mut context = DriverContext {
            settled_mode: unreachable_config().runner.permission_mode,
            config: unreachable_config(),
            defaults: Arc::new(dch_config::DchConfig::default()),
            defaults_hash: None,
            overlay: dch_config::SessionOverlay::new(),
            flags: Arc::new(dch_config::SessionOverlay::new()),
            workdir: std::path::PathBuf::from("."),
            sessions_root: crate::session::sessions_dir(),
            state: TuiObserverState::new().into_observer().1,
            shutting_down: shutdown_flag(false),
            lanes: InteractiveLanes::detached(),
            overrides: RunOverrides {
                permission_named: false,
            },
        };
        apply_reconfigure(
            &mut runner,
            &transcript,
            &session_tx,
            &mut context,
            OverlaySnapshot {
                overlay: overlay.clone(),
                generation: 0,
            },
            None,
            false,
        )
        .await;
        assert_eq!(
            context.overlay.get("display.theme"),
            overlay.get("display.theme"),
            "the adopt commits the layers"
        );
        assert_eq!(
            context.config.display.theme, "nord",
            "the resolved config carries the display key now"
        );
        {
            // The saver carries it through the transcript's set_overlay,
            // so the session file records the choice on the next save.
            let pinned = transcript
                .saver
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .overlay()
                .get("display.theme")
                .cloned();
            assert_eq!(
                pinned,
                overlay.get("display.theme").cloned(),
                "the saver records the choice"
            );
        }

        // A rebuild-class key whose build cannot stand: the defaults'
        // empty fallback model fails client construction when the
        // rebuilt runner assembles (the resolve succeeds — it is the
        // build that refuses), so the overlay the panel sent is rolled
        // back and ConfigRestored says so. The defaults the same command
        // wrote ride the rollback with their hash: the file keeps them,
        // the session does not, and its saver must not name defaults it
        // never ran.
        let mut defaults = dch_config::DchConfig::default();
        defaults.api.fallback_model = Some(String::new());
        context.defaults_hash = Some(0xABCD);
        transcript.set_defaults_hash(Some(0xABCD));
        let mut breaking = context.overlay.clone();
        breaking.set("runner.max_turns", toml::Value::Integer(7));
        apply_reconfigure(
            &mut runner,
            &transcript,
            &session_tx,
            &mut context,
            OverlaySnapshot {
                overlay: breaking,
                generation: 0,
            },
            Some(AdoptedDefaults {
                config: Box::new(defaults),
                hash: 0xBEEF,
                written: true,
            }),
            true,
        )
        .await;
        assert_eq!(
            context.overlay.get("runner.max_turns"),
            None,
            "the failed rebuild's key never lands on the session's layer"
        );
        assert_eq!(
            context.defaults_hash,
            Some(0xABCD),
            "the written defaults' hash restores with the defaults"
        );
        assert_eq!(
            context.defaults.api.fallback_model,
            dch_config::DchConfig::default().api.fallback_model,
            "and the session resolves from the defaults it ran"
        );
        assert_eq!(
            transcript
                .saver
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .defaults_hash,
            Some(0xABCD),
            "the saver stamps the hash of the defaults the session runs"
        );
        assert_eq!(
            context.overlay.get("display.theme"),
            overlay.get("display.theme"),
            "the adopted key survives the rollback"
        );
        let (restored, restored_defaults) = loop {
            let update = tokio::time::timeout(std::time::Duration::from_secs(5), session_rx.recv())
                .await
                .expect("the driver answers")
                .expect("the channel is open");
            if let SessionUpdate::ConfigRestored {
                overlay, defaults, ..
            } = update
            {
                break (overlay, defaults);
            }
        };
        assert!(
            !restored.contains("runner.max_turns"),
            "the restored layers are what the loop runs: {restored:?}"
        );
        let restored_defaults = restored_defaults.expect(
            "the refused command adopted defaults, so the rollback names the previous ones",
        );
        let restored_defaults = dch_config::DchConfig::from_toml_value(restored_defaults)
            .expect("the rollback's document is one the loader reads back");
        assert!(
            restored_defaults.api.fallback_model.is_none(),
            "and they are the defaults from before the refused write, not the written file's: {restored_defaults:?}"
        );
        assert_a_snapshot_dated_before_the_rollback_is_refused(
            &mut runner,
            &transcript,
            &session_tx,
            &mut session_rx,
            &mut context,
            overlay.get("display.theme").cloned(),
        )
        .await;
    }

    #[tokio::test]
    async fn a_failed_rebuild_with_written_defaults_names_the_file_and_the_kept_values() {
        // The defaults file keeps the written default whatever the build did;
        // the notice the driver posts says both — the loop kept its config,
        // the default was written, and a new launch reads the file — so the
        // session is never read as following an edit the loop refused.
        let dir = tempfile::tempdir().expect("sessions tempdir");
        let saver = Arc::new(crate::session::SessionSaver::with_base_dir(
            uuid::Uuid::new_v4(),
            "m".to_string(),
            dir.path().to_path_buf(),
        ));
        let transcript = TranscriptWorker::spawn(Arc::clone(&saver)).0;
        let (session_tx, mut session_rx) = mpsc::unbounded_channel();
        let mut context = DriverContext {
            settled_mode: unreachable_config().runner.permission_mode,
            config: unreachable_config(),
            defaults: Arc::new(dch_config::DchConfig::default()),
            defaults_hash: None,
            overlay: dch_config::SessionOverlay::new(),
            flags: Arc::new(dch_config::SessionOverlay::new()),
            workdir: std::path::PathBuf::from("."),
            sessions_root: crate::session::sessions_dir(),
            state: TuiObserverState::new().into_observer().1,
            shutting_down: shutdown_flag(false),
            lanes: InteractiveLanes::detached(),
            overrides: RunOverrides {
                permission_named: false,
            },
        };
        restore_after_a_failed_build(
            &transcript,
            &session_tx,
            &mut context,
            RunningLayers {
                defaults: Arc::new(dch_config::DchConfig::default()),
                defaults_hash: Some(0xABCD),
                overlay: dch_config::SessionOverlay::new(),
            },
            true,
            true,
            "the build refused",
        );
        let mut notice = None;
        while let Ok(update) = session_rx.try_recv() {
            if let SessionUpdate::Notice { text } = update {
                notice = Some(text);
            }
        }
        let notice = notice.expect("the driver answers with a notice");
        assert!(
            notice.contains("the loop kept its config")
                && notice.contains("written to the defaults file")
                && notice.contains("this session keeps its values"),
            "the notice names both outcomes: {notice:?}"
        );

        // The same failed build for a command that only reloaded the file —
        // a `/unsetg` of a default the file never carried — wrote nothing,
        // and the notice never says a default was written.
        restore_after_a_failed_build(
            &transcript,
            &session_tx,
            &mut context,
            RunningLayers {
                defaults: Arc::new(dch_config::DchConfig::default()),
                defaults_hash: Some(0xABCD),
                overlay: dch_config::SessionOverlay::new(),
            },
            true,
            false,
            "the build refused",
        );
        let mut notice = None;
        while let Ok(update) = session_rx.try_recv() {
            if let SessionUpdate::Notice { text } = update {
                notice = Some(text);
            }
        }
        let notice = notice.expect("the driver answers with a notice");
        assert!(
            notice.contains("the defaults file was reloaded")
                && !notice.contains("written to the defaults file"),
            "a reload-only command claims no write: {notice:?}"
        );
    }

    #[tokio::test]
    async fn a_default_adopt_stamps_the_written_hash_on_the_saver() {
        // The `/setg` half of the adopt: the written defaults land on the
        // context and the file's hash lands on the save target, so the
        // session's file says the defaults it was saved against are the
        // file as `/setg` wrote it — a later resume compares like with
        // like and never calls this session's own write an outside move.
        let mut runner = unreachable_runner().await;
        let dir = tempfile::tempdir().expect("sessions tempdir");
        let saver = Arc::new(crate::session::SessionSaver::with_base_dir(
            uuid::Uuid::new_v4(),
            "m".to_string(),
            dir.path().to_path_buf(),
        ));
        let transcript = TranscriptWorker::spawn(Arc::clone(&saver)).0;
        let (session_tx, _session_rx) = mpsc::unbounded_channel();
        let mut context = DriverContext {
            settled_mode: unreachable_config().runner.permission_mode,
            config: unreachable_config(),
            defaults: Arc::new(dch_config::DchConfig::default()),
            defaults_hash: Some(0xABCD),
            overlay: dch_config::SessionOverlay::new(),
            flags: Arc::new(dch_config::SessionOverlay::new()),
            workdir: std::path::PathBuf::from("."),
            sessions_root: crate::session::sessions_dir(),
            state: TuiObserverState::new().into_observer().1,
            shutting_down: shutdown_flag(false),
            lanes: InteractiveLanes::detached(),
            overrides: RunOverrides {
                permission_named: false,
            },
        };
        let mut written = dch_config::DchConfig::default();
        written.runner.max_turns = 9;
        apply_reconfigure(
            &mut runner,
            &transcript,
            &session_tx,
            &mut context,
            OverlaySnapshot {
                overlay: dch_config::SessionOverlay::new(),
                generation: 0,
            },
            Some(AdoptedDefaults {
                config: Box::new(written),
                hash: 0x1234,
                written: true,
            }),
            false,
        )
        .await;
        assert_eq!(
            context.defaults.runner.max_turns, 9,
            "the written defaults are what the session resolves from"
        );
        assert_eq!(
            context.defaults_hash,
            Some(0x1234),
            "the context runs the written hash, not the launch one"
        );
        let pinned = transcript
            .saver
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .defaults_hash;
        assert_eq!(
            pinned,
            Some(0x1234),
            "the next save stamps the written file's hash"
        );
    }

    #[tokio::test]
    async fn a_reconfigure_resolve_failure_restores_the_previous_layers() {
        // The belt under the belt: the panel validated its copy, but the
        // driver's defaults can differ (a /setg race); a resolution that
        // refuses restores the previous overlay — and the adopted
        // defaults with their hash, the pair riding together — and
        // tells the display, so the two layers agree again and the
        // saver never names defaults the session did not run.
        let mut runner = unreachable_runner().await;
        let dir = tempfile::tempdir().expect("sessions tempdir");
        let saver = Arc::new(crate::session::SessionSaver::with_base_dir(
            uuid::Uuid::new_v4(),
            "m".to_string(),
            dir.path().to_path_buf(),
        ));
        let transcript = TranscriptWorker::spawn(Arc::clone(&saver)).0;
        let (session_tx, mut session_rx) = mpsc::unbounded_channel();
        let mut breaking_defaults = dch_config::DchConfig::default();
        breaking_defaults.runner.read_max_bytes = 1_000;
        breaking_defaults.runner.max_tool_output_chars = 5_000;
        let mut breaking_overlay = dch_config::SessionOverlay::new();
        // The overlay raises the read ceiling past the defaults' dispatch
        // cap — a relation the whole resolution refuses.
        breaking_overlay.set("runner.read_max_bytes", toml::Value::Integer(6_000));
        let mut context = DriverContext {
            settled_mode: unreachable_config().runner.permission_mode,
            config: unreachable_config(),
            defaults: Arc::new(breaking_defaults.clone()),
            defaults_hash: Some(0xABCD),
            overlay: dch_config::SessionOverlay::new(),
            flags: Arc::new(dch_config::SessionOverlay::new()),
            workdir: std::path::PathBuf::from("."),
            sessions_root: crate::session::sessions_dir(),
            state: TuiObserverState::new().into_observer().1,
            shutting_down: shutdown_flag(false),
            lanes: InteractiveLanes::detached(),
            overrides: RunOverrides {
                permission_named: false,
            },
        };
        transcript.set_defaults_hash(Some(0xABCD));
        // The defaults a /setg race hands the driver: the same refusing
        // relation, told apart from the previous ones by a key the
        // overlay never states, so the restore below is observable.
        let mut adopted_defaults = breaking_defaults.clone();
        adopted_defaults.display.theme = "nord".to_string();
        apply_reconfigure(
            &mut runner,
            &transcript,
            &session_tx,
            &mut context,
            OverlaySnapshot {
                overlay: breaking_overlay,
                generation: 0,
            },
            Some(AdoptedDefaults {
                config: Box::new(adopted_defaults),
                hash: 0xBEEF,
                written: true,
            }),
            false,
        )
        .await;
        assert!(
            !context.overlay.contains("runner.read_max_bytes"),
            "the refused overlay never lands on the session's layer"
        );
        assert_eq!(
            context.defaults.display.theme,
            dch_config::DchConfig::default().display.theme,
            "the adopted defaults restore with the layers they refused"
        );
        assert_eq!(
            context.defaults_hash,
            Some(0xABCD),
            "the refused write's hash never becomes the session's"
        );
        let restored_hash = transcript
            .saver
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .defaults_hash;
        assert_eq!(
            restored_hash,
            Some(0xABCD),
            "the saver stamps the hash of the defaults the session runs"
        );
        let restored = loop {
            let update = tokio::time::timeout(std::time::Duration::from_secs(5), session_rx.recv())
                .await
                .expect("the driver answers")
                .expect("the channel is open");
            if let SessionUpdate::ConfigRestored { overlay, .. } = update {
                break overlay;
            }
        };
        assert!(
            !restored.contains("runner.read_max_bytes"),
            "the restored layers are the previous ones"
        );
    }

    /// A context whose defaults and workdir carry one planted skill, for the rebuild row pins.
    ///
    /// The planted skill lives under the workdir's conventional `.agents/skills` root; every rebuild resolves its config from `defaults` and builds over `workdir`, so a switch that lands posts rows naming the planted skill.
    fn planted_skills_context(
        workdir: &std::path::Path,
        models: Vec<dch_config::ModelProfile>,
    ) -> DriverContext {
        let (_, state) = TuiObserverState::new().into_observer();
        let mut base = unreachable_config();
        base.models = models;
        DriverContext {
            settled_mode: base.runner.permission_mode,
            config: base.clone(),
            defaults: Arc::new(base),
            defaults_hash: None,
            overlay: dch_config::SessionOverlay::new(),
            flags: Arc::new(dch_config::SessionOverlay::new()),
            workdir: workdir.to_path_buf(),
            sessions_root: crate::session::sessions_dir(),
            state,
            shutting_down: shutdown_flag(false),
            lanes: InteractiveLanes::detached(),
            overrides: RunOverrides {
                permission_named: false,
            },
        }
    }

    /// The skill rows the session channel received, if the rebuild posted them.
    ///
    /// Drains everything the command sent: the rows are the update a rebuild hands the display first, and `None` is the pin failing.
    fn posted_skill_rows(
        session_rx: &mut mpsc::UnboundedReceiver<SessionUpdate>,
    ) -> Option<Vec<String>> {
        let mut rows = None;
        while let Ok(update) = session_rx.try_recv() {
            if let SessionUpdate::Skills { notice } = update {
                rows = Some(notice.rows.iter().map(|row| row.name.clone()).collect());
            }
        }
        rows
    }

    #[tokio::test]
    async fn every_switch_publishes_the_rebuilt_runners_skill_rows() {
        let workdir = tempfile::tempdir().expect("workdir");
        std::fs::create_dir_all(workdir.path().join(".agents/skills/zeta")).expect("mkdirs");
        std::fs::write(
            workdir.path().join(".agents/skills/zeta/SKILL.md"),
            "---\nname: zeta\ndescription: d.\n---\n# Z\n",
        )
        .expect("write the skill");
        let elsewhere = dch_config::ModelProfile {
            model: "elsewhere".to_string(),
            ..dch_config::ModelProfile::default()
        };
        let commands = [
            (
                "a model switch",
                SessionCommand::Model {
                    name: "elsewhere".to_string(),
                },
            ),
            (
                "a mode move",
                SessionCommand::Mode {
                    mode: dch_config::PermissionMode::ReadOnly,
                    stated: true,
                    generation: 0,
                    defaults: None,
                    defaults_hash: None,
                    defaults_written: true,
                    deferred: None,
                },
            ),
            (
                "a provider switch",
                SessionCommand::SwitchProvider {
                    model: "elsewhere".to_string(),
                    api_type: "openai".to_string(),
                },
            ),
            (
                "a reconfigure",
                SessionCommand::Reconfigure {
                    overlay: dch_config::SessionOverlay::new(),
                    defaults: None,
                    defaults_hash: None,
                    rebuild: true,
                    generation: 0,
                    defaults_written: true,
                },
            ),
        ];
        for (what, command) in commands {
            let mut runner = unreachable_runner().await;
            let mut context = planted_skills_context(workdir.path(), vec![elsewhere.clone()]);
            let (session_tx, mut session_rx) = mpsc::unbounded_channel();
            apply_session_command(
                &mut runner,
                &parked_transcript(),
                &session_tx,
                command,
                &mut context,
            )
            .await;
            assert_eq!(
                posted_skill_rows(&mut session_rx),
                Some(vec!["zeta".to_owned()]),
                "{what}: the rebuilt runner's rows are handed to the display — a silent rebuild leaves /skills and /skill resolving against the rows of the runner it replaced"
            );
        }
    }

    #[tokio::test]
    async fn a_provider_verdict_then_reconfigure_then_model_switch_keeps_the_entrys_endpoint() {
        // The credential-to-endpoint rule across three commands: the
        // provider switch lands `b`, a `/set` of any key re-commits the
        // overlay, and a later model switch to an entry that inherits
        // `[api]` runs at `[api]`'s endpoint with `[api]`'s key — the
        // previous profile's wire fields left with the switch that
        // brought them in, never traveling to another profile.
        let mut runner = unreachable_runner().await;
        let (_, state) = TuiObserverState::new().into_observer();
        let (session_tx, _session_rx) = mpsc::unbounded_channel();
        let mut base = dch_config::DchConfig::from_toml_str(
            "[api]\nmodel = \"a\"\nbase_url = \"https://a.example/v1\"\napi_type = \"anthropic\"\n\
             api_key = \"kA\"\n\n[[models]]\nmodel = \"b\"\nbase_url = \"https://b.example/v1\"\n\
             api_type = \"openai\"\napi_key = \"kB\"\n",
        )
        .expect("the fixture parses");
        let mut context = DriverContext {
            settled_mode: base.clone().runner.permission_mode,
            config: base.clone(),
            defaults: Arc::new({
                let mut defaults = base.clone();
                defaults.models.push(dch_config::ModelProfile {
                    model: "c".to_string(),
                    ..dch_config::ModelProfile::default()
                });
                defaults
            }),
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
        };
        let _ = &mut base;
        let transcript = parked_transcript();
        // Step 1: switch to the cross-provider profile `b`.
        apply_session_command(
            &mut runner,
            &transcript,
            &session_tx,
            SessionCommand::SwitchProvider {
                model: "b".to_string(),
                api_type: "openai".to_string(),
            },
            &mut context,
        )
        .await;
        assert_eq!(
            context.config.api.base_url, "https://b.example/v1",
            "fixture premise: the first switch landed b's endpoint"
        );
        // Step 2: a value command re-commits the overlay (theme rides the
        // overlay in production; here the reconfigure is sent bare).
        apply_session_command(
            &mut runner,
            &transcript,
            &session_tx,
            SessionCommand::Reconfigure {
                overlay: context.overlay.clone(),
                defaults: None,
                defaults_hash: None,
                rebuild: false,
                generation: 0,
                defaults_written: true,
            },
            &mut context,
        )
        .await;
        // Step 3: a model switch to `c`, which inherits `[api]`.
        apply_session_command(
            &mut runner,
            &transcript,
            &session_tx,
            SessionCommand::Model {
                name: "c".to_string(),
            },
            &mut context,
        )
        .await;
        assert_eq!(
            context.config.api.model, "c",
            "the switch to the inheriting entry landed"
        );
        assert_eq!(
            context.config.api.base_url, "https://a.example/v1",
            "the endpoint is [api]'s own — b's never traveled"
        );
        assert_eq!(
            context.config.api.api_key.as_deref(),
            Some("kA"),
            "and the credential is [api]'s own, never kB"
        );
    }

    #[tokio::test]
    async fn a_model_switch_under_a_launch_model_flag_is_declined_and_lands_nothing() {
        // The run's `--model` flag outranks the session's choice for the
        // whole process: a `/model` beneath it is declined aloud, and
        // nothing lands anywhere — the overlay, the config, and the save
        // target all keep the flag's model.
        let mut runner = unreachable_runner().await;
        let (_, state) = TuiObserverState::new().into_observer();
        let (session_tx, mut session_rx) = mpsc::unbounded_channel();
        let mut base = unreachable_config();
        base.models = vec![
            dch_config::ModelProfile {
                model: "a".to_string(),
                ..dch_config::ModelProfile::default()
            },
            dch_config::ModelProfile {
                model: "b".to_string(),
                ..dch_config::ModelProfile::default()
            },
        ];
        let mut flag_layer = dch_config::SessionOverlay::new();
        flag_layer.set("api.model", toml::Value::String("a".to_string()));
        let mut context = DriverContext {
            config: {
                let mut config = base.clone();
                config.api.model = "a".to_string();
                config
            },
            settled_mode: base.runner.permission_mode,
            defaults: Arc::new(base),
            defaults_hash: None,
            overlay: dch_config::SessionOverlay::new(),
            flags: Arc::new(flag_layer),
            workdir: std::path::PathBuf::from("."),
            sessions_root: crate::session::sessions_dir(),
            state,
            shutting_down: shutdown_flag(false),
            lanes: InteractiveLanes::detached(),
            overrides: RunOverrides {
                permission_named: false,
            },
        };
        apply_session_command(
            &mut runner,
            &parked_transcript(),
            &session_tx,
            SessionCommand::Model {
                name: "b".to_string(),
            },
            &mut context,
        )
        .await;
        assert_eq!(
            context.config.api.model, "a",
            "the flag's model is what the loop still runs"
        );
        assert!(
            context.overlay.get("api.model").is_none(),
            "the declined switch lands nothing on the session's layer"
        );
        let notice = session_rx.try_recv().expect("the refusal is said aloud");
        let SessionUpdate::Notice { text } = notice else {
            panic!("a refusal posts a notice, got {notice:?}");
        };
        assert!(
            text.contains("--model a") && text.contains("outranks"),
            "the refusal names the flag and its precedence: {text}"
        );
    }

    #[tokio::test]
    async fn a_cross_provider_switch_under_a_launch_model_flag_is_declined_and_lands_nothing() {
        // The cross-provider leg of the flag's precedence: the switch is
        // declined before anything lands. Committed, the requested model
        // would sit on the session's layer while the loop kept the flag's,
        // and a later resume without the flag would resolve to a provider
        // the loop never ran.
        let mut runner = unreachable_runner().await;
        let (_, state) = TuiObserverState::new().into_observer();
        let (session_tx, mut session_rx) = mpsc::unbounded_channel();
        let base = dch_config::DchConfig::from_toml_str(
            "[api]\nmodel = \"a\"\nbase_url = \"https://a.example/v1\"\napi_type = \"anthropic\"\n\
             api_key = \"kA\"\n\n[[models]]\nmodel = \"a\"\n\n[[models]]\nmodel = \"b\"\n\
             base_url = \"https://b.example/v1\"\napi_type = \"openai\"\napi_key = \"kB\"\n",
        )
        .expect("the fixture parses");
        let mut flag_layer = dch_config::SessionOverlay::new();
        flag_layer.set("api.model", toml::Value::String("a".to_string()));
        let mut context = DriverContext {
            settled_mode: base.clone().runner.permission_mode,
            config: base.clone(),
            defaults: Arc::new(base),
            defaults_hash: None,
            overlay: dch_config::SessionOverlay::new(),
            flags: Arc::new(flag_layer),
            workdir: std::path::PathBuf::from("."),
            sessions_root: crate::session::sessions_dir(),
            state,
            shutting_down: shutdown_flag(false),
            lanes: InteractiveLanes::detached(),
            overrides: RunOverrides {
                permission_named: false,
            },
        };
        apply_session_command(
            &mut runner,
            &parked_transcript(),
            &session_tx,
            SessionCommand::SwitchProvider {
                model: "b".to_string(),
                api_type: "openai".to_string(),
            },
            &mut context,
        )
        .await;
        assert_eq!(
            context.config.api.model, "a",
            "the flag's model is what the loop still runs"
        );
        assert!(
            !context.overlay.contains("api.model"),
            "the declined switch lands nothing on the session's layer"
        );
        let SessionUpdate::Notice { text } =
            session_rx.try_recv().expect("the refusal is said aloud")
        else {
            panic!("a refusal posts a notice")
        };
        assert!(
            text.contains("--model a") && text.contains("outranks"),
            "the refusal names the flag and its precedence: {text}"
        );
        assert!(
            session_rx.try_recv().is_err(),
            "no provider verdict follows a declined switch"
        );
    }

    #[tokio::test]
    async fn a_model_switch_keeps_the_session_s_own_endpoint_override() {
        // The switch names the model alone: an endpoint the session stated
        // with `/set base_url` is its own choice and stands across the
        // switch, as it stands across a resume. Only a cross-provider
        // switch takes the entry's wire.
        let mut runner = unreachable_runner().await;
        let (_, state) = TuiObserverState::new().into_observer();
        let (session_tx, _session_rx) = mpsc::unbounded_channel();
        let base = dch_config::DchConfig::from_toml_str(
            "[api]\nmodel = \"a\"\nbase_url = \"https://a.example/v1\"\n\n[[models]]\nmodel = \"a\"\n\n\
             [[models]]\nmodel = \"c\"\n",
        )
        .expect("the fixture parses");
        let proxy = "http://127.0.0.1:9/proxy";
        let mut own = dch_config::SessionOverlay::new();
        own.set("api.base_url", toml::Value::String(proxy.to_string()));
        let mut context = DriverContext {
            settled_mode: base.clone().runner.permission_mode,
            config: base.clone(),
            defaults: Arc::new(base),
            defaults_hash: None,
            overlay: own,
            flags: Arc::new(dch_config::SessionOverlay::new()),
            workdir: std::path::PathBuf::from("."),
            sessions_root: crate::session::sessions_dir(),
            state,
            shutting_down: shutdown_flag(false),
            lanes: InteractiveLanes::detached(),
            overrides: RunOverrides {
                permission_named: false,
            },
        };
        apply_session_command(
            &mut runner,
            &parked_transcript(),
            &session_tx,
            SessionCommand::Model {
                name: "c".to_string(),
            },
            &mut context,
        )
        .await;
        assert_eq!(
            context.overlay.get("api.base_url"),
            Some(&toml::Value::String(proxy.to_string())),
            "the session's own endpoint survives the switch on its layer"
        );
        assert_eq!(
            context.config.api.base_url, proxy,
            "and is the endpoint the rebuilt loop runs"
        );
        assert_eq!(context.config.api.model, "c", "the switch itself landed");
    }

    #[tokio::test]
    async fn a_snapshot_older_than_a_model_switch_is_not_adopted_over_it() {
        // The display built this snapshot before the verdict landed, so
        // its count is one behind the driver's. The driver keeps the model
        // it committed, takes nothing from the snapshot, and tells the
        // display — which re-syncs from the driver's layer. A snapshot
        // built after the verdict carries the same count as the driver and
        // is adopted whole.
        let mut runner = unreachable_runner().await;
        let (_, state) = TuiObserverState::new().into_observer();
        let (session_tx, mut session_rx) = mpsc::unbounded_channel();
        let mut base = unreachable_config();
        base.models = vec![dch_config::ModelProfile {
            model: "b".to_string(),
            ..dch_config::ModelProfile::default()
        }];
        let transcript = parked_transcript();
        let mut context = DriverContext {
            settled_mode: unreachable_config().runner.permission_mode,
            config: unreachable_config(),
            defaults: Arc::new(base),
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
        };
        apply_session_command(
            &mut runner,
            &transcript,
            &session_tx,
            SessionCommand::Model {
                name: "b".to_string(),
            },
            &mut context,
        )
        .await;
        assert!(
            context.overlay.contains("api.model"),
            "fixture premise: the switch landed on the session's layer"
        );
        while session_rx.try_recv().is_ok() {}

        let mut predated = dch_config::SessionOverlay::new();
        predated.set("display.theme", toml::Value::String("nord".to_string()));
        apply_reconfigure(
            &mut runner,
            &transcript,
            &session_tx,
            &mut context,
            OverlaySnapshot {
                overlay: predated,
                generation: 0,
            },
            None,
            false,
        )
        .await;
        assert!(
            context.overlay.contains("api.model"),
            "the committed switch stands under a snapshot that predates it"
        );
        assert!(
            !context.overlay.contains("display.theme"),
            "the stale snapshot contributes nothing to the layer"
        );
        let mut told = Vec::new();
        while let Ok(update) = session_rx.try_recv() {
            told.push(update);
        }
        assert!(
            told.iter().any(|update| matches!(
                update,
                SessionUpdate::ConfigRestored { overlay, .. }
                    if overlay.contains("api.model") && !overlay.contains("display.theme")
            )),
            "the display is given the driver's layer back: {told:?}"
        );
        assert!(
            told.iter().any(|update| matches!(
                update,
                SessionUpdate::Notice { text } if text.contains("the session changed under that command")
            )),
            "and told why: {told:?}"
        );

        let mut fresh = context.overlay.clone();
        fresh.set("display.theme", toml::Value::String("nord".to_string()));
        apply_reconfigure(
            &mut runner,
            &transcript,
            &session_tx,
            &mut context,
            OverlaySnapshot {
                overlay: fresh,
                generation: 1,
            },
            None,
            false,
        )
        .await;
        assert!(
            context.overlay.contains("display.theme") && context.overlay.contains("api.model"),
            "a snapshot built after the verdict is adopted whole: {:?}",
            context.overlay.entries()
        );
        assert!(
            matches!(
                session_rx.try_recv(),
                Ok(SessionUpdate::OverlayCommitted { generation: 1, .. })
            ),
            "an adopted snapshot commits with no restore — the commit's announce is all that \
             follows, dated with the switch's count"
        );
        assert!(session_rx.try_recv().is_err(), "and nothing else");
    }

    #[tokio::test]
    async fn a_snapshot_older_than_a_provider_switch_is_not_adopted_over_it() {
        // The cross-provider leg counts as the driver's own change too: a
        // snapshot the display built before the provider verdict is dated
        // behind it, and cannot write the previous model back over the
        // switch.
        let mut runner = unreachable_runner().await;
        let (_, state) = TuiObserverState::new().into_observer();
        let (session_tx, mut session_rx) = mpsc::unbounded_channel();
        let base = dch_config::DchConfig::from_toml_str(
            "[api]\nmodel = \"a\"\nbase_url = \"https://a.example/v1\"\n\n[[models]]\nmodel = \"a\"\n\n\
             [[models]]\nmodel = \"b\"\nbase_url = \"https://b.example/v1\"\napi_type = \"openai\"\n\
             api_key = \"kB\"\n",
        )
        .expect("the fixture parses");
        let transcript = parked_transcript();
        let mut context = DriverContext {
            settled_mode: base.clone().runner.permission_mode,
            config: base.clone(),
            defaults: Arc::new(base),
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
        };
        apply_session_command(
            &mut runner,
            &transcript,
            &session_tx,
            SessionCommand::SwitchProvider {
                model: "b".to_string(),
                api_type: "openai".to_string(),
            },
            &mut context,
        )
        .await;
        let switched = Some(toml::Value::String("b".to_string()));
        assert_eq!(
            context.overlay.get("api.model"),
            switched.as_ref(),
            "fixture premise: the provider switch landed on the session's layer"
        );
        while session_rx.try_recv().is_ok() {}

        let mut predated = dch_config::SessionOverlay::new();
        predated.set("api.model", toml::Value::String("a".to_string()));
        apply_reconfigure(
            &mut runner,
            &transcript,
            &session_tx,
            &mut context,
            OverlaySnapshot {
                overlay: predated,
                generation: 0,
            },
            None,
            false,
        )
        .await;
        assert_eq!(
            context.overlay.get("api.model"),
            switched.as_ref(),
            "the previous model does not come back through a snapshot that predates the switch"
        );
    }

    #[tokio::test]
    async fn a_model_switch_lands_on_the_session_layer_so_later_resolves_keep_it() {
        // The overlay is the later resolves' input: a `/model` that did
        // not land there would survive its own rebuild's config, and the
        // next rebuild — a `/set` of any key, a live resume's adoption
        // failure — would silently fall back to the previous model.
        let mut runner = unreachable_runner().await;
        let (_, state) = TuiObserverState::new().into_observer();
        let (session_tx, _session_rx) = mpsc::unbounded_channel();
        let mut base = unreachable_config();
        base.models = vec![dch_config::ModelProfile {
            model: "elsewhere".to_string(),
            ..dch_config::ModelProfile::default()
        }];
        let mut context = DriverContext {
            settled_mode: unreachable_config().runner.permission_mode,
            config: unreachable_config(),
            defaults: Arc::new(base),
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
        };
        apply_session_command(
            &mut runner,
            &parked_transcript(),
            &session_tx,
            SessionCommand::Model {
                name: "elsewhere".to_string(),
            },
            &mut context,
        )
        .await;
        assert_eq!(
            context.overlay.get("api.model"),
            Some(&toml::Value::String("elsewhere".to_string())),
            "the choice landed on the session's own layer"
        );
    }

    #[tokio::test]
    async fn a_model_switch_selects_onto_the_base_not_the_accreted_live_config() {
        // The driver's half of the no-accretion rule, read off the
        // switch's own receipt: the boot selection laid the seed entry's
        // 200k window onto the live config, and a switch to an entry
        // stating no window must rebuild on the base's own 64k — the
        // receipt names the figure the engine actually measures, never
        // the previous selection's leftover.
        let runner = unreachable_runner().await;
        let (_, state) = TuiObserverState::new().into_observer();
        let (submit_tx, submit_rx) = mpsc::unbounded_channel();
        let (session_tx, mut session_rx) = mpsc::unbounded_channel();
        let mut base = unreachable_config();
        base.api.context_window = Some(64_000);
        base.models = vec![
            dch_config::ModelProfile {
                model: "seed".to_string(),
                context_window: Some(200_000),
                ..dch_config::ModelProfile::default()
            },
            dch_config::ModelProfile {
                model: "plain".to_string(),
                ..dch_config::ModelProfile::default()
            },
        ];
        base.api.model = "seed".to_string();
        let mut live = base.clone();
        live.select_model(None)
            .expect("the boot selection lays the seed entry");
        assert_eq!(
            live.api.context_window,
            Some(200_000),
            "fixture premise: the live config carries the seed's window after boot"
        );
        submit_tx
            .send(Submission::Command {
                command: SessionCommand::Model {
                    name: "plain".to_string(),
                },
            })
            .expect("driver channel open");
        drop(submit_tx);
        let driver = tokio::spawn(Box::pin(run_driver_loop(
            runner,
            submit_rx,
            DriverContext {
                defaults: Arc::new(base),
                defaults_hash: None,
                overlay: dch_config::SessionOverlay::new(),
                flags: Arc::new(dch_config::SessionOverlay::new()),
                settled_mode: live.runner.permission_mode,
                config: live,
                workdir: std::path::PathBuf::from("."),
                sessions_root: crate::session::sessions_dir(),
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
        let mut receipt = None;
        for _ in 0..3 {
            let update = tokio::time::timeout(std::time::Duration::from_secs(5), session_rx.recv())
                .await
                .expect("the driver answers the command")
                .expect("the session channel is open when the command lands");
            if let SessionUpdate::Notice { text } = &update
                && text.contains("switched to plain")
            {
                receipt = Some(text.clone());
                break;
            }
        }
        let receipt = receipt.unwrap_or_else(|| panic!("the switch posts its receipt"));
        assert!(
            receipt.contains("context window 64000 tokens"),
            "the receipt names the base's own window — the seed entry's 200_000 did not \
             accrete: {receipt}"
        );
        let _ = driver.await;
    }

    fn write_the_opening_turn(transcript: &TranscriptHandle, saver: &crate::session::SessionSaver) {
        assert!(
            transcript.send(
                vec![TuiMessage::User {
                    text: "the opening prompt".to_string(),
                    timestamp: chrono::Utc::now(),
                    steered: false,
                    unsent: false,
                }],
                crate::session::SessionTokens::default(),
            ),
            "the opening prompt opens the session and publishes its turn"
        );
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !saver.exists() && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(saver.exists(), "the fixture: the opening turn is on disk");
    }

    #[tokio::test]
    async fn a_model_command_rebuilds_on_the_profile_and_writes_the_file() {
        let dir = tempfile::tempdir().expect("sessions tempdir");
        let id = uuid::Uuid::new_v4();
        let saver = Arc::new(crate::session::SessionSaver::with_base_dir(
            id,
            "first-model".to_string(),
            dir.path().to_path_buf(),
        ));
        let (transcript, worker) = TranscriptWorker::spawn(Arc::clone(&saver));
        write_the_opening_turn(&transcript, &saver);

        let config = dch_config::DchConfig {
            models: vec![dch_config::ModelProfile {
                model: "wide-model".to_string(),
                context_window: Some(123_456),
                ..dch_config::ModelProfile::default()
            }],
            ..dch_config::DchConfig::default()
        };

        let runner = unreachable_runner().await;
        let (_, state) = TuiObserverState::new().into_observer();
        let (submit_tx, submit_rx) = mpsc::unbounded_channel();
        let (session_tx, mut session_rx) = mpsc::unbounded_channel();
        submit_tx
            .send(Submission::Command {
                command: SessionCommand::Model {
                    name: "WIDE-MODEL".to_string(),
                },
            })
            .expect("driver channel open");
        drop(submit_tx);
        let driver = tokio::spawn(Box::pin(run_driver_loop(
            runner,
            submit_rx,
            DriverContext {
                defaults: Arc::new(config.clone()),
                settled_mode: config.runner.permission_mode,
                defaults_hash: None,
                overlay: dch_config::SessionOverlay::new(),
                flags: Arc::new(dch_config::SessionOverlay::new()),
                config,
                workdir: std::path::PathBuf::from("."),
                sessions_root: dir.path().to_path_buf(),
                state: state.clone(),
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
        let update = crate::tui::test_support::next_update(&mut session_rx).await;
        // The switch posts its receipt first (the notice naming what
        // landed and at what window), then the verdict.
        let update = match update {
            SessionUpdate::Notice { text } => {
                assert!(
                    text.contains("switched to wide-model")
                        && text.contains("123456")
                        && !text.contains("WIDE-MODEL"),
                    "the receipt names the model the loop runs and the engine's window, in the \
                     entry's own spelling: {text}"
                );
                crate::tui::test_support::next_update(&mut session_rx).await
            }
            verdict => verdict,
        };
        assert_eq!(
            update,
            SessionUpdate::ModelName {
                name: "wide-model".to_string(),
                overlay: {
                    let mut overlay = dch_config::SessionOverlay::new();
                    overlay.set("api.model", toml::Value::String("wide-model".to_string()));
                    overlay
                },
            },
            "the applied switch is published by its own name"
        );
        let _ = driver.await;
        assert_eq!(
            state.context_window.load(Ordering::SeqCst),
            123_456,
            "the rebuilt engine carries the selected profile's window — the figure the bar shows and the compaction threshold reads"
        );
        // The stamps are the driver's to persist: the metadata save the
        // switch queued — both stamps and the save under the one lock — has
        // rewritten the standing file before any display handled the
        // verdict, and the file carries the layer beside the model.
        worker.join();
        let written =
            crate::session::load_with_meta_in(id, dir.path()).expect("the file the writer left");
        assert_eq!(
            written.model, "wide-model",
            "session.json names the switched model, read off disk"
        );
        assert_eq!(
            written.overlay.get("api.model"),
            Some(&toml::Value::String("wide-model".to_string())),
            "and the session's layer carries the switch beside it: one locked section, both \
             stamps on the file"
        );

        // The display half of the loop: the same wiring run_tui_session
        // installs — the save hook on the app, the session channel in —
        // and the verdict applied the way the run loop applies it. The
        // verdict publishes nothing: the hook does not fire, so no live
        // history or totals are read for a switch that already saved.
        let mut app = dch_tui::TuiApp::from_observer_state(
            dch_config::DchConfig {
                models: vec![dch_config::ModelProfile {
                    model: "wide-model".to_string(),
                    context_window: Some(123_456),
                    ..dch_config::ModelProfile::default()
                }],
                ..dch_config::DchConfig::default()
            },
            state.clone(),
        );
        let (_display_tx, display_rx) = mpsc::unbounded_channel();
        app.set_session_requests(display_rx);
        let fired = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counted = Arc::clone(&fired);
        app.set_turn_end_hook(Box::new(move |_conversation, _machine| {
            counted.fetch_add(1, Ordering::SeqCst);
        }));
        app.apply_session_update(update);
        assert_eq!(
            fired.load(Ordering::SeqCst),
            0,
            "a model verdict is no cue to publish the live transcript"
        );
    }

    #[tokio::test]
    async fn typing_a_model_switch_rewrites_the_file_and_the_window() {
        // The full production path, no shortcuts: the app types the
        // command through its own key handling — parse, the profile
        // match, the send — the driver rebuilds the engine on the
        // selected entry and relabels the saver, the switch's own
        // metadata save rewrites the standing file while the verdict
        // travels back to a display that publishes nothing for it, the
        // writer drains, and the test reads session.json off disk and
        // the shared window. This is the path a user's `/model` takes.
        let dir = tempfile::tempdir().expect("sessions tempdir");
        let id = uuid::Uuid::new_v4();
        let saver = Arc::new(crate::session::SessionSaver::with_base_dir(
            id,
            "first-model".to_string(),
            dir.path().to_path_buf(),
        ));
        let (transcript, worker) = TranscriptWorker::spawn(Arc::clone(&saver));
        write_the_opening_turn(&transcript, &saver);
        let hook_transcript = transcript.clone();

        let config = dch_config::DchConfig {
            models: vec![dch_config::ModelProfile {
                model: "wide-model".to_string(),
                context_window: Some(123_456),
                ..dch_config::ModelProfile::default()
            }],
            ..dch_config::DchConfig::default()
        };

        let runner = unreachable_runner().await;
        let (_, state) = TuiObserverState::new().into_observer();
        let (submit_tx, submit_rx) = mpsc::unbounded_channel();
        let (session_tx, mut session_rx) = mpsc::unbounded_channel();

        let mut app = dch_tui::TuiApp::from_observer_state(config, state.clone());
        app.set_submit_tx(submit_tx);
        let (_drain_tx, session_rx_for_app) = mpsc::unbounded_channel();
        app.set_session_requests(session_rx_for_app);
        app.set_turn_end_hook(Box::new(move |conversation, machine| {
            hook_transcript.send(
                conversation.to_vec(),
                crate::session::SessionTokens::default(),
            );
            if let Some(machine) = machine {
                hook_transcript.send_machine(MachineSnapshot {
                    messages: filtered_machine_history(&Arc::new(machine.to_vec())),
                    saved_at: chrono::Utc::now(),
                    compactions: 0,
                    saver: None,
                    paired: None,
                });
            }
        }));

        let mut switch_config = unreachable_config();
        switch_config.models = vec![dch_config::ModelProfile {
            model: "wide-model".to_string(),
            context_window: Some(123_456),
            ..dch_config::ModelProfile::default()
        }];
        let driver = tokio::spawn(Box::pin(run_driver_loop(
            runner,
            submit_rx,
            DriverContext {
                defaults: Arc::new(switch_config.clone()),
                defaults_hash: None,
                overlay: dch_config::SessionOverlay::new(),
                flags: Arc::new(dch_config::SessionOverlay::new()),
                settled_mode: switch_config.runner.permission_mode,
                config: switch_config,
                workdir: std::path::PathBuf::from("."),
                sessions_root: dir.path().to_path_buf(),
                state: state.clone(),
                shutting_down: shutdown_flag(false),
                lanes: InteractiveLanes::detached(),
                overrides: RunOverrides {
                    permission_named: false,
                },
            },
            transcript,
            session_tx,
            Vec::new(),
        )));

        // Type the command the way a user does: key by key, then Enter.
        for glyph in "/model WIDE-MODEL".chars() {
            app.handle_event(&Event::Key(KeyEvent::new(
                KeyCode::Char(glyph),
                KeyModifiers::NONE,
            )));
        }
        app.handle_event(&Event::Key(KeyEvent::new(
            KeyCode::Enter,
            KeyModifiers::NONE,
        )));

        // The driver's receipt comes first (the notice), then the
        // verdict; apply the verdict the way the run loop does.
        let first = crate::tui::test_support::next_update(&mut session_rx).await;
        let SessionUpdate::Notice { text: receipt } = first else {
            panic!("the driver's receipt comes first, got {first:?}")
        };
        let verdict = tokio::time::timeout(std::time::Duration::from_secs(5), session_rx.recv())
            .await
            .expect("the verdict follows the receipt")
            .expect("the session channel is open");
        let SessionUpdate::ModelName {
            name: verdict_name,
            overlay: verdict_overlay,
        } = verdict
        else {
            panic!("a model switch publishes its verdict, got {verdict:?}")
        };
        app.apply_session_update(SessionUpdate::ModelName {
            name: verdict_name.clone(),
            overlay: verdict_overlay,
        });
        drop(app);
        driver.abort();
        assert_eq!(
            state.context_window.load(Ordering::SeqCst),
            123_456,
            "the shared window carries the selected profile's figure — what the bar and the compaction threshold read"
        );
        assert_eq!(
            receipt, "switched to wide-model — context window 123456 tokens",
            "the receipt names the model the loop runs, in the entry's own spelling"
        );
        assert_eq!(
            verdict_name, "wide-model",
            "and so does the verdict the display is handed"
        );
        worker.join();
        let model = crate::session::load_with_meta_in(id, dir.path())
            .expect("the file the writer left")
            .model;
        assert_eq!(
            model, "wide-model",
            "session.json names the switched model, read off disk — never the command's case"
        );
    }

    #[tokio::test]
    async fn a_declined_model_switch_publishes_a_notice() {
        // The `Model` leg's failure path: a name the live loop refuses must
        // not publish a `ModelName` — the status bar would claim a model the
        // loop never took — and the refusal is said aloud on the notice lane
        // instead of dying in a log. A blank name is refused at the runner.
        let runner = unreachable_runner().await;
        let (_, state) = TuiObserverState::new().into_observer();
        let (submit_tx, submit_rx) = mpsc::unbounded_channel();
        let (session_tx, mut session_rx) = mpsc::unbounded_channel();
        submit_tx
            .send(Submission::Command {
                command: SessionCommand::Model {
                    name: String::new(),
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
                sessions_root: crate::session::sessions_dir(),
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
            .expect("a refusal is published")
            .expect("the session channel is open when the refusal lands");
        let SessionUpdate::Notice { text } = update else {
            panic!("a refused switch posts a notice, got {update:?}");
        };
        assert!(
            text.contains("kept"),
            "the notice names the model that stands: {text}"
        );
        let _ = driver.await;
    }

    #[tokio::test]
    async fn a_mode_move_records_the_override_and_a_rotation_drops_it() {
        // `/mode`'s remembering half: the move lands the override on
        // the save target, so the next crash-atomic save writes it —
        // and a `/clear`'s rotation drops it, because a fresh session
        // has no override of its own and runs the configured default.
        let dir = tempfile::tempdir().expect("sessions tempdir");
        let id = uuid::Uuid::new_v4();
        let saver = Arc::new(crate::session::SessionSaver::with_base_dir(
            id,
            "m".to_string(),
            dir.path().to_path_buf(),
        ));
        let (handle, worker) = TranscriptWorker::spawn(Arc::clone(&saver));
        handle.set_permission_mode(Some(dch_config::PermissionMode::Interactive));
        assert_eq!(
            handle
                .saver
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .permission_mode,
            Some(dch_config::PermissionMode::Interactive),
            "the move records the session's standing override"
        );

        let fresh = handle.rotate("m", crate::session::SessionTokens::default());
        assert_ne!(fresh, id.to_string(), "the rotation mints a fresh id");
        assert_eq!(
            handle
                .saver
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .permission_mode,
            None,
            "a fresh session carries no override — the configured default governs"
        );
        worker.join();
    }

    #[tokio::test]
    async fn a_model_switch_restores_the_flag_effort_over_the_entrys_dial() {
        // The flag is a per-run statement: the entry states its own dial,
        // the switch selects it, and the restore puts the flag's value
        // back on top — the precedence the boot order gives it, kept
        // past the session's first rebuild instead of ending there.
        let mut runner = unreachable_runner().await;
        let (_, state) = TuiObserverState::new().into_observer();
        let (session_tx, _session_rx) = mpsc::unbounded_channel();
        let mut base = unreachable_config();
        base.models = vec![dch_config::ModelProfile {
            model: "dialled".to_string(),
            reasoning_effort: Some("high".to_string()),
            ..dch_config::ModelProfile::default()
        }];
        let mut live = base.clone();
        live.select_model(None)
            .expect("the boot selection lays the entry's dial");
        assert_eq!(
            live.api.reasoning_effort.as_deref(),
            Some("high"),
            "fixture premise: the entry's dial lands without a flag to restore"
        );
        live.api.reasoning_effort = Some("low".to_string()); // the flag's boot restore
        let mut flag_layer = dch_config::SessionOverlay::new();
        flag_layer.set(
            "api.reasoning_effort",
            toml::Value::String("low".to_string()),
        );
        let mut context = DriverContext {
            settled_mode: live.runner.permission_mode,
            config: live,
            defaults: Arc::new(base),
            defaults_hash: None,
            overlay: dch_config::SessionOverlay::new(),
            flags: Arc::new(flag_layer),
            workdir: std::path::PathBuf::from("."),
            sessions_root: crate::session::sessions_dir(),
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
            SessionCommand::Model {
                name: "dialled".to_string(),
            },
            &mut context,
        )
        .await;
        assert_eq!(
            context.config.api.reasoning_effort.as_deref(),
            Some("low"),
            "the flag's dial survives the switch onto the entry"
        );
    }

    #[tokio::test]
    async fn a_provider_switch_restores_the_flag_effort_over_the_entrys_dial() {
        // The same law on the cross-provider wire: an entry naming the
        // switched-to model contributes its own dial through the
        // selection, and the run's flag goes back on top before the
        // rebuild reads it.
        let mut runner = unreachable_runner().await;
        let (_, state) = TuiObserverState::new().into_observer();
        let (session_tx, _session_rx) = mpsc::unbounded_channel();
        let mut base = unreachable_config();
        base.models = vec![dch_config::ModelProfile {
            model: "elsewhere".to_string(),
            reasoning_effort: Some("high".to_string()),
            ..dch_config::ModelProfile::default()
        }];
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
            sessions_root: crate::session::sessions_dir(),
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
            SessionCommand::SwitchProvider {
                model: "elsewhere".to_string(),
                api_type: "openai".to_string(),
            },
            &mut context,
        )
        .await;
        assert_eq!(
            context.config.api.reasoning_effort.as_deref(),
            Some("low"),
            "the flag's dial survives the provider switch onto the entry"
        );
    }

    #[tokio::test]
    async fn a_provider_switch_without_a_base_url_inherits_the_stated_endpoint() {
        // The panel's absent marker: an entry that stated only its
        // protocol sends an empty base_url, and the switch inherits the
        // endpoint the user stated in [api] — never the live one, which
        // may be a previous entry's layer — rather than rebuilding the
        // client against an empty URL.
        let mut runner = unreachable_runner().await;
        let (_, state) = TuiObserverState::new().into_observer();
        let (session_tx, _session_rx) = mpsc::unbounded_channel();
        let mut base = unreachable_config();
        base.models = vec![dch_config::ModelProfile {
            model: "elsewhere".to_string(),
            ..dch_config::ModelProfile::default()
        }];
        let mut context = DriverContext {
            settled_mode: unreachable_config().runner.permission_mode,
            config: unreachable_config(),
            defaults: Arc::new(base),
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
        };
        context.config.api.base_url = "http://127.0.0.1:9/v1".to_string();
        let transcript = parked_transcript();
        apply_session_command(
            &mut runner,
            &transcript,
            &session_tx,
            SessionCommand::SwitchProvider {
                model: "elsewhere".to_string(),
                api_type: "openai".to_string(),
            },
            &mut context,
        )
        .await;
        assert_eq!(
            context.config.api.base_url, "http://127.0.0.1:1",
            "the absent marker inherits the stated endpoint, never the live one"
        );
    }

    #[tokio::test]
    async fn a_stated_key_never_rides_to_a_previous_profile_s_endpoint() {
        // The credential-to-endpoint rule, end to end: a first switch
        // lands another profile's endpoint and key, and a second switch
        // to an entry that stated only its protocol pairs the stated
        // base key with the stated base endpoint — the previous
        // profile's endpoint and key both stay behind.
        let mut runner = unreachable_runner().await;
        let (_, state) = TuiObserverState::new().into_observer();
        let (session_tx, _session_rx) = mpsc::unbounded_channel();
        let mut base = unreachable_config();
        base.models = vec![
            dch_config::ModelProfile {
                model: "other".to_string(),
                base_url: Some("http://other/v1".to_string()),
                api_key: Some("other-key".to_string()),
                ..dch_config::ModelProfile::default()
            },
            dch_config::ModelProfile {
                model: "elsewhere".to_string(),
                api_type: Some(dch_config::ApiType::Anthropic),
                ..dch_config::ModelProfile::default()
            },
        ];
        let mut context = DriverContext {
            settled_mode: unreachable_config().runner.permission_mode,
            config: unreachable_config(),
            defaults: Arc::new(base),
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
        };
        let transcript = parked_transcript();
        apply_session_command(
            &mut runner,
            &transcript,
            &session_tx,
            SessionCommand::SwitchProvider {
                model: "other".to_string(),
                api_type: "openai".to_string(),
            },
            &mut context,
        )
        .await;
        assert_eq!(
            context.config.api.base_url, "http://other/v1",
            "fixture premise: the first switch landed the other profile's endpoint"
        );
        assert_eq!(
            context.config.api.api_key.as_deref(),
            Some("other-key"),
            "fixture premise: and its key"
        );
        apply_session_command(
            &mut runner,
            &transcript,
            &session_tx,
            SessionCommand::SwitchProvider {
                model: "elsewhere".to_string(),
                api_type: "anthropic".to_string(),
            },
            &mut context,
        )
        .await;
        assert_eq!(
            context.config.api.base_url, "http://127.0.0.1:1",
            "the stated key travels only to the stated endpoint — the previous profile's \
             endpoint stays behind"
        );
        assert_eq!(
            context.config.api.api_key.as_deref(),
            Some("dummy"),
            "and the previous profile's key stays behind with it"
        );
    }

    #[tokio::test]
    async fn a_provider_switch_with_an_unknown_protocol_is_refused_whole() {
        // The api type names the wire shape: one the config's vocabulary
        // rejects is refused before any rebuild, so the endpoint is never
        // half-moved and the loop keeps the conversation it holds.
        let runner = unreachable_runner().await;
        let (_, state) = TuiObserverState::new().into_observer();
        let (submit_tx, submit_rx) = mpsc::unbounded_channel();
        let (session_tx, mut session_rx) = mpsc::unbounded_channel();
        submit_tx
            .send(Submission::Command {
                command: SessionCommand::SwitchProvider {
                    model: "elsewhere-model".to_string(),
                    api_type: "not-a-protocol".to_string(),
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
                sessions_root: crate::session::sessions_dir(),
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
            panic!("an unknown protocol posts a notice, got {update:?}");
        };
        assert!(
            text.contains("not a known protocol"),
            "the refusal names the half-move it prevented: {text}"
        );
        let _ = driver.await;
    }

    /// Drive one session command over a runner with a tiny history and
    /// hand back what the command told the relay on the calling thread.
    async fn commanded_events(
        command: SessionCommand,
    ) -> Vec<crate::telemetry::event_capture::Captured> {
        let (recorder, guard) = crate::telemetry::event_capture::capture();
        let dir = tempfile::tempdir().expect("session tempdir");
        let root = dir.keep();
        let id = uuid::Uuid::new_v4();
        let saver = Arc::new(crate::session::SessionSaver::with_base_dir(
            id,
            "m".to_string(),
            root.clone(),
        ));
        let (transcript, worker) = TranscriptWorker::spawn(Arc::clone(&saver));
        let workdir = tempfile::tempdir().expect("temp workdir");
        let server =
            SseServer::start_with_delay(vec![sse_text_turn("grown")], std::time::Duration::ZERO)
                .await;
        let mut config = sse_config(server.port);
        config.api.context_window = Some(1_000_000);
        let mut runner = dch_loop::Runner::builder(&config, workdir.path())
            .with_history(vec![loopctl::message::Message::user("hi")])
            .build()
            .await
            .expect("runner over a tiny history");
        let (_, state) = TuiObserverState::new().into_observer();
        let (session_tx, _session_rx) = mpsc::unbounded_channel();
        let mut context = DriverContext {
            settled_mode: config.clone().runner.permission_mode,
            config: config.clone(),
            defaults: Arc::new(config),
            defaults_hash: None,
            overlay: dch_config::SessionOverlay::new(),
            flags: Arc::new(dch_config::SessionOverlay::new()),
            workdir: workdir.path().to_path_buf(),
            sessions_root: root.clone(),
            state: state.clone(),
            shutting_down: shutdown_flag(false),
            lanes: InteractiveLanes::detached(),
            overrides: RunOverrides {
                permission_named: false,
            },
        };
        apply_session_command(&mut runner, &transcript, &session_tx, command, &mut context).await;
        worker.join();
        let events = recorder.events();
        drop(guard);
        events
    }

    #[tokio::test]
    async fn a_mode_move_announces_from_to_and_who() {
        // The move the `/permissions` command makes is one `permission.mode`
        // naming the mode before and after, in their wire spellings, and
        // the one asker there is.
        let events = commanded_events(SessionCommand::Mode {
            mode: dch_config::PermissionMode::ReadOnly,
            stated: false,
            generation: 0,
            defaults: None,
            defaults_hash: None,
            defaults_written: true,
            deferred: None,
        })
        .await;
        let moves: Vec<_> = events
            .iter()
            .filter(|event| event.kind() == Some("permission.mode"))
            .collect();
        assert_eq!(moves.len(), 1, "{events:?}");
        let the_move = moves[0];
        assert_eq!(the_move.target(), "dch::permission", "{events:?}");
        assert_eq!(the_move.field("from"), Some("auto"), "{events:?}");
        assert_eq!(the_move.field("to"), Some("read_only"), "{events:?}");
        assert_eq!(the_move.field("who"), Some("user"), "{events:?}");
    }

    #[tokio::test]
    async fn a_manual_compaction_reports_its_outcome() {
        // A `/compact` on a fitting context declines, and the record says
        // so in one word — the engine's figures and verdict stay on the
        // notice the user reads.
        let events = commanded_events(SessionCommand::Compact { compactions: 0 }).await;
        let compactions: Vec<_> = events
            .iter()
            .filter(|event| event.kind() == Some("compaction.manual"))
            .collect();
        assert_eq!(compactions.len(), 1, "{events:?}");
        assert_eq!(compactions[0].target(), "dch::compaction", "{events:?}");
        assert_eq!(
            compactions[0].field("outcome"),
            Some("declined"),
            "{events:?}"
        );
        assert!(
            compactions[0].field("error").is_none(),
            "the engine's words stay off the record: {events:?}"
        );
    }

    #[tokio::test]
    async fn a_provider_switch_announces_from_and_to() {
        // A switch the panel makes is one `provider.changed` naming the
        // family before and after on the wire, the model and the host the
        // switch carried — and never the endpoint's path or its key.
        let (recorder, _guard) = crate::telemetry::event_capture::capture();
        let mut runner = unreachable_runner().await;
        let (_, state) = TuiObserverState::new().into_observer();
        let (session_tx, _session_rx) = mpsc::unbounded_channel();
        let mut base = unreachable_config();
        base.models = vec![dch_config::ModelProfile {
            model: "elsewhere".to_string(),
            ..dch_config::ModelProfile::default()
        }];
        let mut context = DriverContext {
            settled_mode: unreachable_config().runner.permission_mode,
            config: unreachable_config(),
            defaults: Arc::new(base),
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
        };
        context.config.api.base_url = "http://127.0.0.1:9/v1".to_string();
        let transcript = parked_transcript();
        apply_session_command(
            &mut runner,
            &transcript,
            &session_tx,
            SessionCommand::SwitchProvider {
                model: "elsewhere".to_string(),
                api_type: "openai".to_string(),
            },
            &mut context,
        )
        .await;
        let events = recorder.of_kind("provider.changed");
        assert_eq!(events.len(), 1, "{events:?}");
        assert_eq!(events[0].target(), "dch::provider", "{events:?}");
        assert_eq!(events[0].field("to"), Some("openai"), "{events:?}");
        assert_eq!(events[0].field("model"), Some("elsewhere"), "{events:?}");
        assert!(
            events[0].field("from").is_some_and(|from| !from.is_empty()),
            "the family before: {events:?}"
        );
        assert!(
            events[0].values().all(|value| !value.contains("/v1")),
            "never the endpoint's path: {events:?}"
        );
    }

    #[tokio::test]
    async fn a_provider_switch_reports_the_family_the_profile_built() {
        // The command names a protocol, and the selected profile replaces
        // it with its own; the runner is built on the profile's, and the
        // record says that family — before, it said the command's, and a
        // reader was told the session moved to a provider it never used.
        let (recorder, _guard) = crate::telemetry::event_capture::capture();
        let mut runner = unreachable_runner().await;
        let (_, state) = TuiObserverState::new().into_observer();
        let (session_tx, _session_rx) = mpsc::unbounded_channel();
        let mut base = unreachable_config();
        base.models = vec![dch_config::ModelProfile {
            model: "elsewhere".to_string(),
            api_type: Some(dch_config::ApiType::Anthropic),
            ..dch_config::ModelProfile::default()
        }];
        let mut context = DriverContext {
            settled_mode: unreachable_config().runner.permission_mode,
            config: unreachable_config(),
            defaults: Arc::new(base),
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
        };
        context.config.api.base_url = "http://127.0.0.1:9/v1".to_string();
        let transcript = parked_transcript();
        apply_session_command(
            &mut runner,
            &transcript,
            &session_tx,
            SessionCommand::SwitchProvider {
                model: "elsewhere".to_string(),
                api_type: "openai".to_string(),
            },
            &mut context,
        )
        .await;
        let events = recorder.of_kind("provider.changed");
        assert_eq!(events.len(), 1, "{events:?}");
        assert_eq!(
            events[0].field("to"),
            Some("anthropic"),
            "the built configuration's family, not the command's: {events:?}"
        );
    }
}
