//! The submission driver: the loop that owns the runner and
//! executes queued prompts strictly one at a time, with the
//! context, overrides, and shared state every run is built
//! from.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;

use dch_tui::HealthNotice;
use dch_tui::SessionCommand;
use dch_tui::SessionUpdate;
use dch_tui::Submission;
use dch_tui::TuiObserverState;
use tokio::sync::mpsc;

use super::commands::apply_session_command;
use super::commands::post_session_notice;
use super::commands::render_skill_turn;
use super::corrections::{
    apply_correction_cut, exit_owns_cancel, pull_corrected_wording, pull_pending_correction,
    rescue_correction_text, rescue_stranded_corrections,
};
use super::permissions_bridge::InteractiveLanes;
use super::session::filtered_machine_history;
use super::transcript::TranscriptHandle;

/// Claim a prompt for the turn that asked for it, unless the session
/// is leaving.
///
/// The channel carries an id rather than the text so this read is the last
/// word on what gets sent: a prompt edited between its submit and its turn
/// runs as edited, and a prompt the user dropped in between yields `None`
/// and never runs at all. A prompt that yields nothing is not a failed run
/// and is not treated as one — there is simply no turn to start, and the
/// driver takes the next id the channel holds.
///
/// The shutdown flag is read under the queue's own lock, beside the
/// removal it gates, because the exit's unclaimed-rows snapshot reads
/// the same lock after raising the flag: the mutex orders the two, so
/// a prompt is either claimed here or still waiting when the snapshot
/// reads it — never both, which is what keeps the exit's transcript
/// echo from duplicating a claim that raced it. A claim that finds the
/// flag up declines like any other `None`: the entry is not spent,
/// and the exit's snapshot is what records it.
fn take_queued(state: &TuiObserverState, id: u64, shutting_down: &AtomicBool) -> Option<String> {
    let mut queue = state
        .queued
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if shutting_down.load(Ordering::SeqCst) {
        return None;
    }
    queue.remove(id)
}

/// Put a prompt back where the waiting section shows it.
///
/// The other half of `take_queued`: the queue is shared with the display, so
/// a prompt the driver can no longer send — a submission the shutdown
/// overtook — returns there to be read, edited, or dropped rather than
/// thrown away. It will not run in a session that has stopped taking
/// submissions; neither do its words vanish with one.
fn push_queued(state: &TuiObserverState, text: String) -> u64 {
    state
        .queued
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .push(text)
}

/// Put a claimed prompt back where the waiting section shows it, under its own id.
///
/// The [`push_queued`] of a prompt the driver had already claimed: a turn the
/// `--skill` preload refused returns its words to the waiting queue, and the
/// entry keeps the id it was claimed with, so whatever already names that
/// row — an edit the user has open on it, the retry `r` sends — still finds
/// this prompt. A fresh id would leave the open edit with nothing to save
/// into and send its words as a correction instead, the obsolete text
/// staying queued behind the retry. A turn no queued entry submitted has no
/// id to keep and waits the [`push_queued`] way.
fn restore_queued(state: &TuiObserverState, claimed: Option<u64>, text: String) {
    let Some(id) = claimed else {
        push_queued(state, text);
        return;
    };
    state
        .queued
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .restore(id, text);
}

/// Return a turn its `--skill` preload refused to the waiting queue.
///
/// A `/skill` invocation waits as itself — the spelling [`deferred_skill_row`]
/// builds — with its name and arguments remembered in `turns` for the retry to
/// render again; a task waits under the id it was claimed with
/// ([`restore_queued`]) and the display is told to lift that id's hide
/// ([`SessionUpdate::TaskReturned`]). The claim is retired either way.
fn return_refused_turn(
    context: &DriverContext,
    session_tx: &mpsc::UnboundedSender<SessionUpdate>,
    turns: &mut TurnState,
    invocation: Option<DeferredSkill>,
    claimed: Option<u64>,
    text: String,
) {
    if let Some(skill) = invocation {
        let row = deferred_skill_row(&skill);
        let id = push_queued(&context.state, row);
        turns.deferred_skills.insert(id, skill);
    } else {
        restore_queued(&context.state, claimed, text);
        if let Some(id) = claimed
            && session_tx.send(SessionUpdate::TaskReturned { id }).is_err()
        {
            tracing::warn!(
                id,
                "the display is gone; the returned task is not announced"
            );
        }
    }
    context.state.live_claim.store(u64::MAX, Ordering::SeqCst);
    turns.last_claim = None;
}

/// Post a run's failure as the transcript's error row.
///
/// The row is the session's record that the turn died and why: it
/// lands in the shared buffer the display drains on its next frame,
/// and the wake beside it makes the failure read as part of the run
/// that produced it rather than arriving a frame late.
fn post_run_error(state: &TuiObserverState, err: &loopctl::error::LoopError) {
    state
        .errors
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .push(dch_tui::RunFailure {
            boundary: state
                .overlay_generation
                .load(std::sync::atomic::Ordering::SeqCst),
            text: err.to_string(),
        });
    state.render_notify.notify(1);
}

/// The notice a rate-limit escalation posts beside its error row.
///
/// `None` for every failure but the one whose next step is the
/// user's. An escalation means the retry ladder is spent, so the
/// advice says how long to wait: the provider's own window when its
/// last hint named one, a minute or two when it named none — an
/// immediate retry re-runs the same dead ladder. The fallback
/// sentence rides only when a fallback model is actually armed, and
/// states what the breaker really does: it decides where the turns
/// that follow run. The error row keeps the provider's facts
/// verbatim; the notice carries the part no payload spells: what to
/// do next.
fn rate_limit_escalation_notice(
    err: &loopctl::error::LoopError,
    fallback_armed: bool,
) -> Option<String> {
    let loopctl::error::LoopError::RateLimitEscalation {
        attempts,
        retry_after,
    } = err
    else {
        return None;
    };
    let facts = match retry_after {
        Some(window) => format!("the provider's last hint said {}s", window.as_secs()),
        None => "the provider sent no Retry-After".to_string(),
    };
    let advice = match retry_after {
        Some(window) => format!(
            "Resume after the provider's {}-second window closes: an earlier retry \
             re-runs the same ladder.",
            window.as_secs()
        ),
        None => "Wait a minute or two before resuming: an immediate retry re-runs the \
             same ladder."
            .to_string(),
    };
    let fallback = if fallback_armed {
        " The failure rides the model's breaker; with a fallback model configured, \
         the breaker decides where the turns that follow run."
    } else {
        ""
    };
    Some(format!(
        "rate-limited after {attempts} retries — {facts}. {advice}{fallback}"
    ))
}

/// Land a failed turn where the session reads it.
///
/// The verbatim error row the transcript keeps, plus — for the one
/// failure whose remedy lives outside the session — the notice that
/// names it, on the lane the transient notice row reads. The row and
/// the notice land together or the row lands alone, and nothing else
/// changes.
fn land_run_error(
    state: &TuiObserverState,
    session_tx: &mpsc::UnboundedSender<SessionUpdate>,
    err: &loopctl::error::LoopError,
    fallback_armed: bool,
) {
    post_run_error(state, err);
    if let Some(text) = rate_limit_escalation_notice(err, fallback_armed) {
        post_session_notice(session_tx, text);
    }
}

/// Whether the launch's `--permission-mode` flag named the run's mode.
///
/// A live resume adopts no saved mode over it — the same bow the
/// startup adoption makes — and the flag's value stays the session's
/// standing override, written into the overlay at launch.
#[derive(Debug, Clone, Copy)]
pub(crate) struct RunOverrides {
    /// Whether the flag named the mode.
    ///
    /// A live resume adopts no saved mode over the flag's own, the same
    /// bow the startup resolution makes.
    pub(crate) permission_named: bool,
}

/// The pieces a driver command needs beyond the runner it holds.
///
/// A [`dch_tui::SessionCommand`] that rebuilds the
/// runner — a cross-provider model switch, a live resume — needs the
/// config to build on, the sessions root a resume loads through, the
/// workdir the tools dispatch through, the shared observer state a
/// fresh observer reads, and the shutdown flag the assembler's nudge
/// gate consults. The config is live truth: every switch the loop
/// accepts updates it here, so a later rebuild builds on what the
/// loop actually runs rather than what the session launched with.
/// Bundled here so the driver loop and its command application stay
/// under the argument count the lints enforce.
#[derive(Clone)]
pub(crate) struct DriverContext {
    /// The session's live configuration, kept current by accepted switches.
    ///
    /// The host builds the first copy from its own load; the driver
    /// updates it whenever the loop accepts a model or provider
    /// switch, so a rebuild — a resume, a later switch — runs on the
    /// settings in effect at that moment, not the launch-time ones.
    pub(crate) config: dch_config::DchConfig,

    /// The mode the session settled under, as distinct from the one in
    /// [`config`](Self::config).
    ///
    /// The mode the session's start, an accepted `/mode`, a clear or a resume
    /// installed — the one the loop runs. The configuration's own mode is
    /// not that: a rebuild's carry
    /// ([`carry_live_permission_mode`](crate::tui::rebuilds::carry_live_permission_mode))
    /// overwrites it with the shared cell's value for enforcement, and the
    /// cell holds whatever the panel last keyed, a request the driver may go
    /// on to refuse. A stale move refused after such a switch, or a move whose
    /// rebuild fails, rolls the cell back to this value — the mode the
    /// session runs — never to the one it asked for, so a refusal never
    /// loosens the gate.
    pub(crate) settled_mode: dch_config::PermissionMode,

    /// The defaults the session resolves against.
    ///
    /// The bottom layer: every key the overlay does not state reads from
    /// here, and a `/setg` or `/unsetg` swaps it wholesale. Shared behind
    /// an [`Arc`] because the config is large and replaced, not mutated.
    pub(crate) defaults: Arc<dch_config::DchConfig>,

    /// The defaults hash the session runs from.
    ///
    /// The launch file's hash, replaced by the written file's hash
    /// whenever an adopted `/setg`/`/unsetg` lands; the transcript save
    /// stamps it into the envelope.
    pub(crate) defaults_hash: Option<u64>,

    /// The session's own choices, above the defaults, under the flags.
    ///
    /// The overlay the value commands keep authoritative panel-side and
    /// the driver resolves from; a `/mode` or `/set` lands here, a
    /// `/clear` empties it, a resume adopts the target's.
    pub(crate) overlay: dch_config::SessionOverlay,

    /// The launch flags' layer, above the defaults.
    ///
    /// This run's words: `--model`, `--theme`, the dial and the rest.
    /// Never written session-side; a `/clear` still runs under them.
    pub(crate) flags: Arc<dch_config::SessionOverlay>,

    /// The directory the session's tools dispatch through.
    ///
    /// The workdir every tool's paths resolve against — the same root
    /// the runner was built on, carried so a rebuilt runner inherits
    /// it unchanged.
    pub(crate) workdir: std::path::PathBuf,

    /// The root under which saved sessions live.
    ///
    /// A live resume loads through this root — the same one the
    /// session saver writes under. Carried here rather than derived
    /// at load time so a test points it at a throwaway directory.
    pub(crate) sessions_root: std::path::PathBuf,

    /// The shared observer state the display drains.
    ///
    /// The atomics and queues the driver writes and the panel reads —
    /// tokens, run flags, the todo and tool lanes — one handle shared
    /// by both halves of the session.
    pub(crate) state: TuiObserverState,

    /// The shutdown flag the nudge gate consults.
    ///
    /// Raised by the exit path before its cancel; the todo nudge
    /// refuses to speak for a session on its way out, so a quitting
    /// user's last turn carries no reminder text.
    pub(crate) shutting_down: Arc<AtomicBool>,

    /// The session's interactive lanes: permission gate and ask tool.
    ///
    /// Built once at startup from the very channels the panel holds,
    /// so every runner rebuild re-attaches the same pair — see
    /// [`InteractiveLanes`] for why a rebuild may never build its
    /// own.
    pub(crate) lanes: InteractiveLanes,

    /// Whether the launch's flag named the mode.
    ///
    /// A live resume adopts no saved mode over the flag's own — the
    /// precedence the boot resolution gave it, kept for the whole
    /// session rather than the stretch before the first rebuild.
    pub(crate) overrides: RunOverrides,
}

/// Fire the session's naming call when a claim owes one.
///
/// A session is named once: the ask that opens the conversation is
/// its subject, and the caller hands that subject over — the claimed
/// prompt for a fresh session, the restored history's first user
/// prompt for a resumed one whose naming never answered (see
/// [`crate::messages::naming_subject`]). The subject a session already
/// recorded on its saver wins over the one handed in: a restarted
/// session's file carries the task-only ask the run that coined it
/// saved, so its retry never feeds the naming call the `--skill`
/// preload the saved opening turn still carries — and the subject is
/// recorded on the saver as the call arms, so a call that fails still
/// leaves it on disk for the retry. A prompt still waiting —
/// queued behind a run, or dropped — has not opened anything. A
/// session that already carries a title (a resume, or an earlier
/// answer that landed) is never renamed; a call already in flight for
/// the same session stands that session's later claims down until it
/// settles, while a session the host swapped in meanwhile owes — and
/// fires — its own. The call is fire-and-forget and bounded: a run
/// never waits on its session's name, the answer lands on the saver
/// cell only if the cell still holds the session the call was fired
/// for, and a call that fails or outlives its bound leaves the
/// session as it was — unnamed, its slot settled, and named on a
/// later claim.
/// Name the turn about to run, when its session still stands untitled.
///
/// The subject is the session's own naming subject with the `--skill` preload
/// cut away — the text held by a spent preload, when this turn rides one —
/// so the title names what the user asked rather than the skill it rode
/// ([`crate::messages::naming_subject`]).
fn name_turn(
    runner: &dch_loop::Runner,
    transcript: &TranscriptHandle,
    context: &DriverContext,
    preload: Option<&SkillPreload>,
    text: &str,
) {
    let held = match preload {
        Some(SkillPreload::Spent { text, .. }) => Some(text.as_str()),
        _ => None,
    };
    let naming_prompt = crate::messages::naming_subject(&runner.committed_history(), text, held);
    name_session_if_owed(transcript, context, &naming_prompt);
}

pub(crate) fn name_session_if_owed(
    transcript: &TranscriptHandle,
    context: &DriverContext,
    naming_prompt: &str,
) {
    let id = transcript.current_session_id();
    if transcript.has_title() || !transcript.arm_naming(id) {
        return;
    }
    let subject = transcript
        .naming_subject()
        .unwrap_or_else(|| naming_prompt.to_string());
    transcript.set_naming_subject_for(id, subject.clone());
    let transcript = transcript.clone();
    let holder = transcript.clone();
    let api = context.config.api.clone();
    let tap = crate::telemetry::wire_tap(&context.lanes.telemetry);
    let prompt = subject;
    let task = tokio::spawn(async move {
        let title = tokio::time::timeout(
            std::time::Duration::from_secs(30),
            dch_loop::session_title_with(&api, &prompt, tap),
        )
        .await
        .unwrap_or_default();
        if let Some(title) = title {
            transcript.set_title_for(id, title);
        }
        transcript.settle_naming(id);
    });
    if let Some(stale) = holder.hold_naming(task) {
        stale.abort();
    }
}

/// The claim-edge publisher that carries retired plan entries to
/// the display.
///
/// The runner drops never-started entries at each claim past the
/// first, and the drop is invisible to the transcript until the next
/// `TodoWrite` lands — so the runner's retirement sink hands the batch
/// here the moment the claim makes it, while the run it precedes is
/// still in flight, and the shared state's own publication records the
/// plan generation and wakes the frame beside it: the plan section
/// drops the retired rows on the next render, not a blink late.
pub(crate) fn retirement_publisher(
    state: &TuiObserverState,
) -> impl Fn(&[dch_tools::TodoEntry]) + Send + Sync + 'static {
    let published = state.clone();
    move |entries: &[dch_tools::TodoEntry]| {
        let pairs: Vec<(String, String)> = entries
            .iter()
            .map(|entry| (entry.id.clone(), entry.subject.clone()))
            .collect();
        published.publish_claim_retirements(&pairs);
    }
}

/// The state the driver's submission loop carries from turn to turn.
///
/// The claim a correction measures its cut against, the entry a cancelled
/// turn was interrupted for, and the `/skill` invocations a refused `--skill`
/// preload returned to the queue — the facts a later submission reads.
struct TurnState {
    /// The last claim a submission opened.
    ///
    /// The boundary a correction measures its cut against; `None` once a
    /// replacing command, a rendered `/skill` turn or a landed cut retires it.
    last_claim: Option<crate::tui::corrections::ClaimBoundary>,

    /// The queued entry whose turn a cancellation interrupted.
    ///
    /// The correction that names it next replaces the cancelled turn rather
    /// than landing beside it.
    interrupted_for: Option<u64>,

    /// The `/skill` invocations a refused `--skill` preload returned to the queue.
    ///
    /// Keyed by the queue id the row waits under: the retry claims that id and
    /// renders the invocation against the runner alive then, instead of
    /// sending the text an earlier session's placeholders were substituted
    /// into.
    deferred_skills: BTreeMap<u64, DeferredSkill>,
}

/// A `/skill` invocation waiting in the queue for its retry.
///
/// The name and the argument string the invocation carried, kept so the retry
/// renders them afresh — the rendering `/skill` does, against whichever runner
/// runs the turn then.
struct DeferredSkill {
    /// The skill's invocation name, as [`render_skill_turn`] looks it up.
    ///
    /// The index key the user typed after `/skill`; the retry renders it
    /// against the runner alive then.
    name: String,

    /// The user's arguments after the name, when any were given.
    ///
    /// Substituted for the placeholders the way the original invocation was;
    /// `None` when the invocation carried none.
    args: Option<String>,
}

/// What one submission became: the turn's text and the facts the loop reads about it.
///
/// Every arm of [`submission_turn`] fills it, so the loop reads one shape
/// whatever the submission was.
struct PendingTurn {
    /// The text the turn sends — the user's words, or a `/skill` invocation's
    /// rendered instructions.
    ///
    /// What the loop hands the runner; a refused `--skill` preload returns an
    /// ordinary task's text to the queue under its id, while an invocation's
    /// text is dropped and rendered afresh on the retry.
    text: String,

    /// The queued entry the turn came from, when one was claimed.
    ///
    /// The id the `--skill` prefix is remembered against, and the one a
    /// refused preload restores the task under.
    claimed: Option<u64>,

    /// Whether the submission cut a superseded turn out of the history.
    ///
    /// The one fact the preload's replay is owed to ([`preload_replay_due`]).
    cut: bool,

    /// The `/skill` invocation the turn renders, when it was one.
    ///
    /// Kept so a `--skill` preload that refuses the turn returns the
    /// invocation to the queue and renders it again on the retry.
    invocation: Option<DeferredSkill>,
}

/// Apply one queued between-turns command and retire the boundary it ended.
///
/// A command that replaced the conversation — a landed rotation, an
/// adopted resume — takes the recorded claim with it: the runner the
/// boundary named is gone, and a correction naming that runner must
/// not rewind its replacement with the old prefix. A command that
/// left the conversation unchanged keeps both states, so its own
/// correction semantics still apply. A `/skill` invocation never comes
/// here: the loop renders it as a turn before this is reached.
async fn apply_command_and_retire_boundary(
    runner: &mut dch_loop::Runner,
    transcript: &TranscriptHandle,
    session_tx: &mpsc::UnboundedSender<SessionUpdate>,
    command: SessionCommand,
    context: &mut DriverContext,
    turns: &mut TurnState,
) {
    let replaced = apply_session_command(runner, transcript, session_tx, command, context).await;
    if replaced {
        turns.last_claim = None;
        turns.interrupted_for = None;
    }
}

/// The row a deferred `/skill` invocation waits under.
///
/// The command as a user knows it — `/skill` and the name, then the arguments
/// when the invocation carried them — so the waiting row reads as the
/// invocation it is, not as the instructions it would have rendered.
fn deferred_skill_row(skill: &DeferredSkill) -> String {
    match &skill.args {
        Some(args) => format!("/skill {} {args}", skill.name),
        None => format!("/skill {}", skill.name),
    }
}

/// The session's `--skill` preload, through its life in the driver.
///
/// The flag names skills, and the instructions those skills spell ride
/// ahead of the first turn the loop sends, whatever submitted it — a queued
/// prompt, a correction, or a `/skill` invocation's own instructions. The
/// instructions render against the runner whose turn they precede, so a
/// `/resume` before the first task fills `${CLAUDE_SESSION_ID}` and
/// `${CLAUDE_PROJECT_DIR}` for the session that runs it, and a turn the
/// engine refused before committing anything hands the names back to
/// waiting: the retry renders them again, against the session alive then.
enum SkillPreload {
    /// The flag named these skills and nothing has rendered yet.
    ///
    /// The next turn to go out renders them and carries them; a render
    /// that fails refuses that turn and leaves the names waiting for the
    /// retry.
    Requested(Vec<String>),

    /// The rendered instructions a turn carried, spent on the queued entry `claimed` names.
    ///
    /// `claimed` is `None` for a turn no entry queued, a `/skill`
    /// invocation's own instructions. A correction that cut this entry's
    /// turn away carries the same text again while the history has lost it
    /// ([`preload_replay_due`]); a turn the engine refused before
    /// committing anything puts the names back in waiting
    /// ([`restore_unspent_preload`]).
    Spent {
        /// The queued entry the preload rode, when one was claimed.
        ///
        /// `None` for a turn no queued entry submitted — a `/skill`
        /// invocation's own instructions — which owes no replay by id.
        claimed: Option<u64>,

        /// The `--skill` names the text was rendered from, kept for a refused turn's retry.
        ///
        /// A turn the engine refused before committing anything puts these
        /// back in waiting, and the next turn renders them again against
        /// whichever runner runs it then.
        names: Vec<String>,

        /// The rendered instructions, as they rode the turn.
        ///
        /// The text a correction of the entry gets again while the history
        /// has lost it, and the opening [`history_carries_preload`] looks
        /// for.
        text: String,
    },
}

/// Put the session's `--skill` preload ahead of the turn about to go out.
///
/// The one place the preload meets a turn. Names still waiting render here,
/// against `runner` — the one whose turn it is — and ride this turn;
/// a render that fails is the submission's refusal: the error comes back,
/// the names stay waiting for the retry, and the turn does not go out.
/// Rendered instructions are spent on `claimed`'s entry and remembered
/// there; a correction of that very entry gets them again only when
/// `replay` says so — the correction cut the turn that carried them out of
/// the history, or the turn never committed — so a rewording of the first
/// task never drops the skill the session was started with. While a
/// committed turn still carries the preload, or for any other turn, the
/// text goes out as written: one preload per model request, never two. The
/// pair carries the turn's text and whether it rode the preload, which
/// [`restore_unspent_preload`] reads back after the run.
///
/// # Errors
///
/// The message naming the skill when the flag's names cannot render against
/// `runner` — an unknown or model-only name, or a file that cannot be read
/// or rendered — which refuses the turn.
fn carry_skill_preload(
    preload: &mut Option<SkillPreload>,
    claimed: Option<u64>,
    replay: bool,
    runner: &dch_loop::Runner,
    text: &str,
) -> Result<(String, bool), String> {
    match preload.take() {
        None => Ok((text.to_owned(), false)),
        Some(SkillPreload::Requested(names)) => {
            match super::session::render_requested_skills(runner, &names) {
                Ok(rendered) => {
                    *preload = Some(SkillPreload::Spent {
                        claimed,
                        names,
                        text: rendered.clone(),
                    });
                    Ok((format!("{rendered}\n\n{text}"), true))
                }
                Err(reason) => {
                    *preload = Some(SkillPreload::Requested(names));
                    Err(reason)
                }
            }
        }
        Some(SkillPreload::Spent {
            claimed: rode,
            names,
            text: held,
        }) => {
            if !replay {
                *preload = Some(SkillPreload::Spent {
                    claimed: rode,
                    names,
                    text: held,
                });
                return Ok((text.to_owned(), false));
            }
            let carried = format!("{held}\n\n{text}");
            *preload = Some(SkillPreload::Spent {
                claimed: rode,
                names,
                text: held,
            });
            Ok((carried, true))
        }
    }
}

/// Whether the preload's replay is owed on `claimed`'s turn.
///
/// Owed when the correction cut the turn the preload rode out of the
/// committed history (`cut`) and the entry is the one the preload was spent
/// on: the rewording stands where the skill did, so the skill rides it. A
/// correction that cut nothing — the claim retired by a replacing command,
/// another turn claimed since — owes nothing back however the ids line up:
/// the stored text was rendered for a turn that is not this one, and its
/// placeholders name a session this turn is not running in. A standing copy
/// in the history means a request built on it already carries the preload,
/// so a replay beside it would put two copies before the model; a turn no
/// entry queued rode the preload once and owes nothing back.
fn preload_replay_due(
    runner: &dch_loop::Runner,
    preload: Option<&SkillPreload>,
    claimed: Option<u64>,
    cut: bool,
) -> bool {
    if !cut {
        return false;
    }
    let Some(SkillPreload::Spent {
        claimed: rode,
        text: held,
        ..
    }) = preload
    else {
        return false;
    };
    matches!(rode, Some(id) if Some(*id) == claimed)
        && !history_carries_preload(&runner.committed_history(), held)
}

/// Whether a committed user message already carries the `--skill` preload.
///
/// The history check [`preload_replay_due`] reads: a turn sent with the
/// preload ahead of its text opens with the preload and a blank line, so any
/// user message beginning that way means the preload stands in the
/// conversation already.
fn history_carries_preload(history: &[loopctl::message::Message], preload: &str) -> bool {
    let opening = format!("{preload}\n\n");
    history.iter().any(|message| {
        matches!(message.role, loopctl::message::Role::User)
            && message.parts.iter().any(|part| match part {
                loopctl::message::MessagePart::Text { text } => text.starts_with(&opening),
                _ => false,
            })
    })
}

/// Put a preload that reached no history back in waiting for the next turn.
///
/// A turn the engine refused before writing anything — the window guard
/// rejecting the first task outright — leaves no committed message carrying
/// the preload it rode, and the queued entry the preload was spent against
/// is gone, so the next claim cannot replay it by id: without this the
/// session would run on with the flag's skill silently dropped. When the
/// turn carried the preload and `history` holds no message carrying it, the
/// names go back to waiting: the next turn renders them again, against the
/// runner alive then, and carries what they spell — the retry after a
/// `/resume` names the resumed session, never the one the refused attempt
/// named.
fn restore_unspent_preload(
    preload: &mut Option<SkillPreload>,
    carried: bool,
    history: &[loopctl::message::Message],
) {
    if !carried {
        return;
    }
    let Some(SkillPreload::Spent {
        claimed,
        names,
        text,
    }) = preload.take()
    else {
        return;
    };
    if history_carries_preload(history, &text) {
        *preload = Some(SkillPreload::Spent {
            claimed,
            names,
            text,
        });
    } else {
        *preload = Some(SkillPreload::Requested(names));
    }
}

/// Take one submission and produce the turn it asks the loop to send, if any.
///
/// A run claims its queued entry and records the claim the corrections
/// measure against; a correction cuts the turn it supersedes where the claim
/// still names it; a command either acts between turns and yields nothing, or
/// — a `/skill` invocation — renders its instructions here, in the command's
/// own position, so nothing queued behind the invocation can run ahead of
/// them. A rendered skill turn becomes the latest turn and retires the claim
/// with it: a correction naming the prompt that ran before it must not
/// rewind across the instructions it does not name. A refusal or a render
/// failure posts its notice, leaves the claim standing, and yields nothing.
/// The turn comes back with the queued entry it was taken from, when one was
/// claimed — what the `--skill` prefix is remembered against — and with
/// whether the submission cut a superseded turn out of the history, the one
/// fact the preload's replay is owed to ([`preload_replay_due`]). A claimed
/// row that a refused preload returned as a `/skill` invocation renders that
/// invocation again against `runner`; a row reworded while it waited is the
/// user's own words and runs as written.
async fn submission_turn(
    runner: &mut dch_loop::Runner,
    submission: Submission,
    context: &mut DriverContext,
    transcript: &TranscriptHandle,
    session_tx: &mpsc::UnboundedSender<SessionUpdate>,
    turns: &mut TurnState,
) -> Option<PendingTurn> {
    match submission {
        Submission::Run { id } => {
            let text = take_queued(&context.state, id, &context.shutting_down)?;
            let text = match turns.deferred_skills.remove(&id) {
                Some(skill) if text == deferred_skill_row(&skill) => {
                    match render_skill_turn(runner, &skill.name, skill.args.as_deref()) {
                        Ok(rendered) => rendered,
                        Err(reason) => {
                            post_session_notice(
                                session_tx,
                                format!("skill {:?} was not loaded: {reason}", skill.name),
                            );
                            restore_queued(&context.state, Some(id), text);
                            turns.deferred_skills.insert(id, skill);
                            return None;
                        }
                    }
                }
                _ => text,
            };
            let history = std::sync::Arc::new(runner.committed_history());
            turns.last_claim = Some((id, history.len(), history));
            context.state.live_claim.store(id, Ordering::SeqCst);
            turns.interrupted_for = None;
            Some(PendingTurn {
                text,
                claimed: Some(id),
                cut: false,
                invocation: None,
            })
        }
        Submission::Correct { id, text } => {
            let interrupted = turns
                .interrupted_for
                .take()
                .is_some_and(|cancelled| cancelled == id);
            let cut = cut_superseded_turn(
                runner,
                &context.state,
                &mut turns.last_claim,
                id,
                interrupted,
            );
            Some(PendingTurn {
                text,
                claimed: Some(id),
                cut,
                invocation: None,
            })
        }
        Submission::Command { command } => match command {
            SessionCommand::LoadSkill { name, args } => {
                match render_skill_turn(runner, &name, args.as_deref()) {
                    Ok(text) => {
                        turns.last_claim = None;
                        turns.interrupted_for = None;
                        Some(PendingTurn {
                            text,
                            claimed: None,
                            cut: false,
                            invocation: Some(DeferredSkill { name, args }),
                        })
                    }
                    Err(reason) => {
                        post_session_notice(
                            session_tx,
                            format!("skill {name:?} was not loaded: {reason}"),
                        );
                        None
                    }
                }
            }
            between => {
                Box::pin(apply_command_and_retire_boundary(
                    runner, transcript, session_tx, between, context, turns,
                ))
                .await;
                None
            }
        },
    }
}

/// Publish a claim's echo under the session the save target names.
///
/// Called at the claim, the one sender of an unsteered prompt: the session
/// is read here and not earlier, so a `/resume` or a `/clear` the loop
/// applied ahead of the claim is the one the echo names.
fn publish_claim_echo(context: &DriverContext, transcript: &TranscriptHandle, text: &str) {
    context
        .state
        .push_sent(transcript.current_session_id(), text.to_string());
}

/// Arm the turn about to run: the run's start mark, the claim's echo, and the
/// cancellation cells a fresh turn owns.
///
/// The echo the user reads is published under the session the save target
/// names — the one a `/resume` or `/clear` applied ahead of the claim left —
/// and both cancel cells start clean, so the turn's own cancellation is the
/// first one they hear.
fn arm_turn(context: &DriverContext, transcript: &TranscriptHandle, text: &str) {
    context.state.mark_run_started();
    publish_claim_echo(context, transcript, text);
    context
        .state
        .cancel_signal
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .reset();
    context
        .state
        .correction_cancel
        .store(u64::MAX, Ordering::SeqCst);
}

/// Cut a correction's superseded turn when the claim still names it.
///
/// The claim taken here is the driver's whole correction state: a
/// claim for another turn is left untouched, so an older correction
/// runs as an ordinary turn, and the claimed prefix rides beside the
/// length for the boundary check the cut performs. The answer is whether
/// the cut landed: only a cut leaves the history without the superseded
/// turn, and the `--skill` preload's replay hangs on exactly that
/// ([`preload_replay_due`]).
fn cut_superseded_turn(
    runner: &mut dch_loop::Runner,
    state: &TuiObserverState,
    last_claim: &mut Option<crate::tui::corrections::ClaimBoundary>,
    id: u64,
    interrupted: bool,
) -> bool {
    let superseded = if last_claim
        .as_ref()
        .is_some_and(|(claimed, _, _)| *claimed == id)
    {
        last_claim.take()
    } else {
        None
    };
    if let Some((before, claimed)) =
        superseded.map(|(_, before, claimed)| (before, std::sync::Arc::clone(&claimed)))
    {
        apply_correction_cut(runner, state, before, interrupted, &claimed);
        true
    } else {
        false
    }
}

/// Execute submitted tasks one at a time until the session ends.
///
/// Owns the runner for the session's whole lifetime, so runs never
/// overlap: each submitted line runs to completion or failure before
/// the next begins, preserving the order the user submitted in. A
/// failed run records its error into the shared buffer the display
/// drains and wakes the frame — the session continues, and the next
/// submission still runs. A cancelled run changes nothing beyond the
/// turn it stopped: the submissions queued behind it stand, and the
/// next is claimed and sent as soon as the cancelled one settles —
/// one cancel never takes the backlog with it.
/// A correction asks for the turn that already went out to be un-asked:
/// [`Submission::Correct`] cuts the superseded turn out of the committed
/// history — back to the length that turn started from, which this loop
/// records at each claim — and then sends the edited text, so the model
/// reads one prompt where the user asked a question twice. Only the most
/// recently claimed turn is cuttable: a later answer may rest on the turn
/// a correction names, and cutting it would take that answer with it, so
/// an older correction runs as an ordinary turn instead.
/// A correction stops the turn it names rather than queueing behind
/// it: the display raises the runner's cancel at the moment the edit
/// is saved, so the superseded turn resolves cancelled and the cut
/// lands on whatever it had committed by then — the cancel is the
/// correction's own hand, so it raises no error row of its own.
///
/// The loop ends when the channel closes or
/// the shutdown flag is set: the engine clears its cancel signal at
/// the end of every run, so the flag — raised by the display at the
/// very moment the quit ladder fires, before its cancel lands on
/// the run in flight, and stored once more after the display loop
/// as the backstop for every other route out — is what keeps
/// submissions queued behind a quitting user from ever
/// starting. The flag gates the loop condition, so it is checked
/// before a queued submission is admitted, not only after a run
/// returns — and once more when a parked receive wakes, so a
/// submission the flag overtakes mid-park is dropped unclaimed
/// rather than started — and the claim itself reads the flag under
/// the queue's lock, so a submission already past those checks still
/// leaves its entry waiting for the exit's snapshot rather than
/// spending it on a run the exit is stopping. Corrections still
/// buffered when the exit wins — sitting in the channel, or pulled
/// a moment before the flag rose — are collected by the exit drain
/// into the transcript echo's shared buffer: their words left the
/// queue with the claim, so an unclaimed row is the only durable
/// hand-back they take.
///
/// A `/skill` command is the one command that is a turn: its rendered
/// instructions are sent from the slot the command holds, so a task the
/// user queued right behind the invocation cannot run ahead of them.
/// `requested_skills` are the session's `--skill` names — the flag's
/// skills, checked before the terminal opened — rendered for the first turn
/// the loop sends, against the runner whose turn it is, and attached again
/// to a correction that cuts that turn away ([`carry_skill_preload`]), never
/// to a turn another session runs. A turn whose preload cannot render never
/// goes out: its words return to the waiting queue under the entry they
/// were claimed with, and the names stay for the retry.
pub(crate) async fn run_driver_loop(
    mut runner: dch_loop::Runner,
    mut receiver: mpsc::UnboundedReceiver<Submission>,
    mut context: DriverContext,
    transcript: TranscriptHandle,
    session_tx: mpsc::UnboundedSender<SessionUpdate>,
    requested_skills: Vec<String>,
) {
    let mut turns = TurnState {
        last_claim: None,
        interrupted_for: None,
        deferred_skills: BTreeMap::new(),
    };
    let mut revived: std::collections::VecDeque<Submission> = std::collections::VecDeque::new();
    let mut preload: Option<SkillPreload> =
        (!requested_skills.is_empty()).then_some(SkillPreload::Requested(requested_skills));
    context.state.record_todos_undone(runner.todo_undone());
    loop {
        if context.shutting_down.load(Ordering::SeqCst) {
            break;
        }
        let submission = match revived.pop_front() {
            Some(submission) => submission,
            None => {
                if let Ok(submission) = receiver.try_recv() {
                    submission
                } else {
                    context.state.mark_run_ended();
                    match receiver.recv().await {
                        Some(submission) => submission,
                        None => break,
                    }
                }
            }
        };
        if context.shutting_down.load(Ordering::SeqCst) {
            revived.push_front(submission);
            break;
        }
        let Some(PendingTurn {
            text: turn_text,
            claimed,
            cut,
            invocation,
        }) = submission_turn(
            &mut runner,
            submission,
            &mut context,
            &transcript,
            &session_tx,
            &mut turns,
        )
        .await
        else {
            continue;
        };
        let replay = preload_replay_due(&runner, preload.as_ref(), claimed, cut);
        let (text, carried) = match carry_skill_preload(
            &mut preload,
            claimed,
            replay,
            &runner,
            &turn_text,
        ) {
            Ok(carried) => carried,
            Err(reason) => {
                post_session_notice(
                    &session_tx,
                    format!(
                        "the --skill preload was not rendered: {reason} — the task waits in the queue; r on its row retries it"
                    ),
                );
                return_refused_turn(
                    &context,
                    &session_tx,
                    &mut turns,
                    invocation,
                    claimed,
                    turn_text,
                );
                continue;
            }
        };
        name_turn(&runner, &transcript, &context, preload.as_ref(), &text);
        arm_turn(&context, &transcript, &text);
        let result = runner.run(&text).await;
        context.state.live_claim.store(u64::MAX, Ordering::SeqCst);
        let resolved = Arc::new(runner.committed_history());
        transcript.publish_machine(filtered_machine_history(&resolved), 0);
        super::session::store_machine_history(
            &context.state,
            Some(transcript.session_id()),
            &resolved,
        );
        context.state.record_todos_undone(runner.todo_undone());
        restore_unspent_preload(&mut preload, carried, &resolved);
        if let Err(err) = &result {
            context
                .state
                .active_tools
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clear();
            if exit_owns_cancel(err, &context.shutting_down) {
                post_run_error(&context.state, err);
                if let Some(corrected) =
                    pull_corrected_wording(turns.last_claim.clone(), &mut receiver, &mut revived)
                {
                    rescue_correction_text(&context.state, corrected);
                } else {
                    push_queued(&context.state, text.clone());
                }
                context.state.mark_run_ended();
                break;
            }
            let interrupted_id = if matches!(err, loopctl::error::LoopError::Cancelled) {
                context
                    .state
                    .correction_cancel
                    .swap(u64::MAX, Ordering::SeqCst)
            } else {
                u64::MAX
            };
            let names_this_turn = turns
                .last_claim
                .as_ref()
                .is_none_or(|(claimed, _, _)| *claimed == interrupted_id);
            let correction = if interrupted_id != u64::MAX
                && names_this_turn
                && pull_pending_correction(interrupted_id, &mut receiver, &mut revived)
            {
                Some(interrupted_id)
            } else {
                None
            };
            if let Some(cancelled_for) = correction {
                turns.interrupted_for = Some(cancelled_for);
            } else {
                land_run_error(
                    &context.state,
                    &session_tx,
                    err,
                    context.config.api.fallback_model.is_some(),
                );
            }
        }
    }
    if context.shutting_down.load(Ordering::SeqCst) {
        rescue_stranded_corrections(&mut revived, &mut receiver, &context.state);
    }
    context.state.mark_run_ended();
    context.state.record_todos_undone(runner.todo_undone());
}

/// Yield the conversation's running row once a compaction settles.
///
/// The engine's observer contract has no declined event, so the row
/// the pass's opening event raised has no closer on the decline path —
/// this is the closer. An early refusal (a live turn) never raised
/// the row, and an engine failure clears it through the failed
/// event; setting the lane idle is right either way.
pub(crate) fn yield_the_running_row(context: &DriverContext) {
    *context
        .state
        .health
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = HealthNotice::Idle;
}

/// Test-facing driver entry: the loop over a session channel nobody reads.
///
/// The production driver reports between-turns model and session changes on a
/// channel the panel reads; a driver test cares about runs and corrections,
/// not those reports, so it drives through here with a sender whose receiver
/// is dropped immediately. No existing test sends a [`Submission::Command`],
/// so the closed sender is never written to; a test that does exercise a
/// command calls [`run_driver_loop`] directly and keeps the receiver to
/// assert on the published update.
#[cfg(test)]
pub(crate) async fn drive_submissions(
    runner: dch_loop::Runner,
    receiver: mpsc::UnboundedReceiver<Submission>,
    state: TuiObserverState,
    shutting_down: Arc<AtomicBool>,
    transcript: TranscriptHandle,
) {
    drive_submissions_with(
        runner,
        receiver,
        state,
        shutting_down,
        transcript,
        Vec::new(),
    )
    .await;
}

/// [`drive_submissions`] with `--skill` names for the first turn.
///
/// The rig for the preload pins: the same context and parked transcript, and
/// the names the flag carried, rendered against the runner as the first turn
/// goes out, exactly as [`run_driver_loop`] renders them.
#[cfg(test)]
pub(crate) async fn drive_submissions_with(
    runner: dch_loop::Runner,
    receiver: mpsc::UnboundedReceiver<Submission>,
    state: TuiObserverState,
    shutting_down: Arc<AtomicBool>,
    transcript: TranscriptHandle,
    requested_skills: Vec<String>,
) {
    let (session_tx, _session_rx) = mpsc::unbounded_channel();
    state.adopt_runner_handles(runner.cancel_signal(), None);
    Box::pin(run_driver_loop(
        runner,
        receiver,
        DriverContext {
            settled_mode: dch_config::DchConfig::default().runner.permission_mode,
            config: dch_config::DchConfig::default(),
            defaults: std::sync::Arc::new(dch_config::DchConfig::default()),
            defaults_hash: None,
            overlay: dch_config::SessionOverlay::new(),
            flags: std::sync::Arc::new(dch_config::SessionOverlay::new()),
            workdir: std::path::PathBuf::from("."),
            sessions_root: crate::session::sessions_dir(),
            state,
            shutting_down,
            lanes: InteractiveLanes::detached(),
            overrides: RunOverrides {
                permission_named: false,
            },
        },
        transcript,
        session_tx,
        requested_skills,
    ))
    .await;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::headless::LaunchConfig;
    use crate::tui::corrections::pull_pending_correction;
    use crate::tui::permissions_bridge::InteractiveLanes;
    use crate::tui::session::session_driver_context;
    use crate::tui::session::tear_down_driver_bounded;
    use crate::tui::test_support::*;
    use crate::tui::transcript::TranscriptWorker;
    use dch_tui::SessionCommand;
    use dch_tui::SessionUpdate;
    use dch_tui::Submission;
    use dch_tui::TuiObserverState;
    use std::sync::Arc;
    use std::sync::atomic::AtomicBool;
    use std::sync::atomic::Ordering;
    use tokio::sync::mpsc;

    #[test]
    fn an_escalation_notice_names_the_facts_and_the_next_step() {
        // The hintless escalation: the notice carries the payload's
        // facts — four retries, no Retry-After — and advice that
        // matches them: a generic minute-or-two, because the provider
        // named no window. With a fallback model armed, the routing
        // sentence rides along and holds whoever the breaker is
        // currently serving: it decides, it does not promise a
        // destination.
        let notice = rate_limit_escalation_notice(
            &loopctl::error::LoopError::RateLimitEscalation {
                attempts: 4,
                retry_after: None,
            },
            true,
        )
        .expect("an escalation earns its notice");
        assert!(
            notice.contains("4 retries")
                && notice.contains("no Retry-After")
                && notice.contains("Wait a minute or two")
                && notice.contains("breaker decides")
                && notice.contains("fallback model"),
            "the notice names the facts, the honest routing, and the next step: {notice}"
        );
        // Without a fallback model the routing promise is absent — a
        // session with nowhere to reroute is told nothing false.
        let bare = rate_limit_escalation_notice(
            &loopctl::error::LoopError::RateLimitEscalation {
                attempts: 4,
                retry_after: None,
            },
            false,
        )
        .expect("the notice itself does not depend on the fallback");
        assert!(
            !bare.contains("fallback"),
            "no fallback armed, no routing claimed: {bare}"
        );
        // A hinted escalation takes its advice from the hint: the wait
        // is the provider's own window, in seconds, never the generic
        // minute-or-two.
        let hinted = rate_limit_escalation_notice(
            &loopctl::error::LoopError::RateLimitEscalation {
                attempts: 3,
                retry_after: Some(std::time::Duration::from_secs(3600)),
            },
            false,
        )
        .expect("a hinted escalation earns its notice too");
        assert!(
            hinted.contains("3 retries")
                && hinted.contains("3600s")
                && hinted.contains("3600-second window")
                && !hinted.contains("minute or two"),
            "the hint's own window is the advice: {hinted}"
        );
        // Every other failure stays wordless: only the escalation's
        // remedy lives outside the session.
        assert!(
            rate_limit_escalation_notice(&loopctl::error::LoopError::Cancelled, true).is_none(),
            "a cancel owes no advice"
        );
    }

    #[tokio::test]
    async fn an_escalating_failure_lands_the_error_row_and_the_notice_together() {
        // The wired arm's pairing, driven through the seam itself: an
        // escalation writes the verbatim error row the transcript
        // keeps and posts the actionable notice the session shows,
        // while a plain failure writes the row alone — no notice a
        // user could mistake for advice.
        let (_, state) = TuiObserverState::new().into_observer();
        let (session_tx, mut session_rx) = mpsc::unbounded_channel();
        land_run_error(
            &state,
            &session_tx,
            &loopctl::error::LoopError::RateLimitEscalation {
                attempts: 4,
                retry_after: None,
            },
            true,
        );
        {
            let errors = state.errors.lock().unwrap();
            assert_eq!(errors.len(), 1, "the verbatim error row lands");
            assert!(
                errors[0].text.contains("Rate-limit escalation"),
                "the row keeps the provider's facts verbatim: {:?}",
                errors[0]
            );
        }
        let SessionUpdate::Notice { text } = session_rx.try_recv().expect("the notice is posted")
        else {
            panic!("the escalation's update is a notice");
        };
        assert!(
            text.contains("Wait a minute or two"),
            "the posted notice is the actionable one: {text}"
        );
        assert!(
            session_rx.try_recv().is_err(),
            "one escalation posts one notice"
        );

        let (_, plain_state) = TuiObserverState::new().into_observer();
        let (plain_tx, mut plain_rx) = mpsc::unbounded_channel();
        land_run_error(
            &plain_state,
            &plain_tx,
            &loopctl::error::LoopError::Cancelled,
            false,
        );
        assert_eq!(
            plain_state.errors.lock().unwrap().len(),
            1,
            "a plain failure still records its row"
        );
        assert!(
            plain_rx.try_recv().is_err(),
            "a plain failure posts no notice"
        );
    }

    #[tokio::test]
    async fn an_escalated_run_posts_the_notice_because_the_config_arms_a_fallback() {
        // The loop derives the notice's routing sentence from
        // `api.fallback_model` itself, not from a caller's guess: a
        // throttled endpoint — 429s without `Retry-After`, answered on
        // every attempt — with a fallback configured must reach the
        // session channel as exactly one notice carrying the breaker
        // sentence.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("loopback throttle");
        let port = listener
            .local_addr()
            .expect("the throttle has an address")
            .port();
        let _server = std::thread::spawn(move || {
            for accepted in listener.incoming() {
                let Ok(mut stream) = accepted else {
                    continue;
                };
                let mut probe = [0_u8; 512];
                let _read = std::io::Read::read(&mut stream, &mut probe);
                let body = "{\"error\":{\"message\":\"rate limit exceeded\"}}";
                let response = format!(
                    "HTTP/1.1 429 Too Many Requests\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _written = std::io::Write::write_all(&mut stream, response.as_bytes());
                let _flushed = std::io::Write::flush(&mut stream);
            }
        });
        let mut config = unreachable_config();
        config.api.base_url = format!("http://127.0.0.1:{port}");
        config.api.fallback_model = Some("test-fallback".to_string());
        config.runner.rate_limit_delay_secs = 1;
        let dir = tempfile::tempdir().expect("runner tempdir");
        let runner = dch_loop::Runner::builder(&config, dir.path())
            .build()
            .await
            .expect("a runner against the loopback throttle");
        let (observer, state) = TuiObserverState::new().into_observer();
        drop(observer);
        let (tx, rx) = mpsc::unbounded_channel();
        queue_prompt(&state, &tx, "do a thing");
        drop(tx);
        let (session_tx, mut session_rx) = mpsc::unbounded_channel();
        state.adopt_runner_handles(runner.cancel_signal(), None);
        tokio::time::timeout(
            std::time::Duration::from_secs(60),
            run_driver_loop(
                runner,
                rx,
                DriverContext {
                    settled_mode: config.clone().runner.permission_mode,
                    config: config.clone(),
                    defaults: Arc::new(config.clone()),
                    defaults_hash: None,
                    overlay: dch_config::SessionOverlay::new(),
                    flags: Arc::new(dch_config::SessionOverlay::new()),
                    workdir: dir.path().to_path_buf(),
                    sessions_root: crate::session::sessions_dir(),
                    state: state.clone(),
                    shutting_down: shutdown_flag(false),
                    lanes: InteractiveLanes::detached(),
                    overrides: RunOverrides {
                        permission_named: false,
                    },
                },
                parked_transcript(),
                session_tx,
                Vec::new(),
            ),
        )
        .await
        .expect("the throttled run resolves the loop");
        let SessionUpdate::Notice { text } = session_rx
            .try_recv()
            .expect("the wired loop posts the notice")
        else {
            panic!("the escalation's update is a notice");
        };
        assert!(
            text.contains("breaker decides"),
            "the routing sentence rides because the config armed the fallback: {text}"
        );
        assert!(
            session_rx.try_recv().is_err(),
            "one escalation posts one notice"
        );
    }

    #[tokio::test]
    async fn a_failing_run_routes_its_error_into_the_shared_buffer() {
        let runner = unreachable_runner().await;
        let (_, state) = TuiObserverState::new().into_observer();
        let (tx, rx) = mpsc::unbounded_channel();
        queue_prompt(&state, &tx, "do a thing");
        drop(tx);
        let listener = state.render_notify.listen();

        tokio::time::timeout(
            std::time::Duration::from_secs(30),
            drive_submissions(
                runner,
                rx,
                state.clone(),
                shutdown_flag(false),
                parked_transcript(),
            ),
        )
        .await
        .expect("a refused connection resolves without hanging");
        assert!(
            queued_prompts(&state).is_empty(),
            "the driver claims the submission, leaving nothing waiting"
        );
        assert_eq!(
            claimed(&state),
            ["do a thing"],
            "the claimed prompt is handed to the transcript once, as sent"
        );

        {
            let errors = state.errors.lock().unwrap();
            assert_eq!(errors.len(), 1, "exactly one failure is recorded");
            assert!(
                !errors[0].text.is_empty(),
                "the failure carries its message"
            );
        }
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(100), listener)
                .await
                .is_ok(),
            "the driver wakes the frame, so the error row renders without a keypress"
        );
    }

    #[tokio::test]
    async fn a_correction_behind_a_conversation_replacing_resume_cuts_nothing() {
        // The replaced conversation retires the boundary: a claim the
        // ended runner recorded — the prompt taken before a queued
        // `/resume` — must not rewind the resumed runner's history when
        // its correction lands behind the command. The resumed turn
        // stands; only a claim the new conversation mints may cut it.
        let dir = tempfile::tempdir().expect("sessions tempdir");
        let workdir = dir.path().to_path_buf();
        let root = dir.keep();
        let b = uuid::Uuid::new_v4();
        let saver = Arc::new(crate::session::SessionSaver::with_base_dir(
            b,
            "test-model".to_string(),
            root.clone(),
        ));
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
        let runner = unreachable_runner().await;
        let (_, state) = TuiObserverState::new().into_observer();
        let (tx, rx) = mpsc::unbounded_channel();
        let (session_tx, _session_rx) = mpsc::unbounded_channel();
        let claim = queue_prompt(&state, &tx, "the ended runner's prompt");
        tx.send(Submission::Command {
            command: SessionCommand::Resume { id: b.to_string() },
        })
        .expect("driver channel open");
        correct_prompt(&tx, claim, "the correction rides behind the resume");
        drop(tx);
        tokio::time::timeout(
            std::time::Duration::from_secs(30),
            run_driver_loop(
                runner,
                rx,
                DriverContext {
                    settled_mode: unreachable_config().runner.permission_mode,
                    config: unreachable_config(),
                    defaults: Arc::new(unreachable_config()),
                    defaults_hash: None,
                    overlay: dch_config::SessionOverlay::new(),
                    flags: Arc::new(dch_config::SessionOverlay::new()),
                    workdir,
                    sessions_root: root,
                    state: state.clone(),
                    shutting_down: shutdown_flag(false),
                    lanes: InteractiveLanes::detached(),
                    overrides: RunOverrides {
                        permission_named: false,
                    },
                },
                parked_transcript(),
                session_tx,
                Vec::new(),
            ),
        )
        .await
        .expect("the loop ends once the channel closes");
        let cached = state
            .machine_history
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
            .expect("the correction's turn published the history");
        assert_eq!(
            cached.session,
            Some(b),
            "the turn-end store is stamped with the session the driver's save target stands on — \
             the one the panel's transcript belongs to once the resume's verdict lands, and the \
             only one it reads the cache under"
        );
        let history = cached.messages;
        assert_eq!(
            history.len(),
            2,
            "the resumed turn and the correction behind it both stand — a \
             rewind to the ended runner's boundary would have emptied the \
            resumed one: {history:?}"
        );
        let first = history.first().expect("the resumed turn leads the history");
        assert!(
            format!("{first:?}").contains("the resumed turn"),
            "the resumed turn leads the conversation the new runner runs: {first:?}"
        );
    }

    #[tokio::test]
    async fn a_failed_run_retires_stranded_tool_rows() {
        let runner = unreachable_runner().await;
        let (observer, state) = TuiObserverState::new().into_observer();
        drop(observer);
        let (tx, rx) = mpsc::unbounded_channel();
        queue_prompt(&state, &tx, "do a thing");
        drop(tx);
        // A tool stranded mid-flight: the engine will not fire its
        // completion for a run that fails outright.
        state
            .active_tools
            .lock()
            .unwrap()
            .push(dch_tui::ActiveTool {
                call_id: "call-strand".to_string(),
                name: "Read".to_string(),
                input_summary: String::new(),
                start: std::time::Instant::now(),
            });
        tokio::time::timeout(
            std::time::Duration::from_secs(30),
            drive_submissions(
                runner,
                rx,
                state.clone(),
                shutdown_flag(false),
                parked_transcript(),
            ),
        )
        .await
        .expect("a refused connection resolves without hanging");
        assert!(
            state.active_tools.lock().unwrap().is_empty(),
            "a failed run leaves no spinner spinning behind it"
        );
    }

    #[tokio::test]
    async fn a_run_marks_the_agent_running_until_it_lands() {
        let runner = unreachable_runner().await;
        let (observer, state) = TuiObserverState::new().into_observer();
        drop(observer);
        let (tx, rx) = mpsc::unbounded_channel();
        queue_prompt(&state, &tx, "do a thing");
        drop(tx);

        let flag = Arc::clone(&state.agent_running);
        tokio::time::timeout(
            std::time::Duration::from_secs(30),
            drive_submissions(
                runner,
                rx,
                state.clone(),
                shutdown_flag(false),
                parked_transcript(),
            ),
        )
        .await
        .expect("a refused connection resolves without hanging");
        assert!(
            !flag.load(Ordering::SeqCst),
            "the running flag settles false once the run lands, failed or not"
        );
        assert!(
            queued_prompts(&state).is_empty(),
            "nothing stays queued behind the landed run"
        );
    }

    #[tokio::test]
    async fn the_driver_ends_when_the_channel_closes() {
        let runner = unreachable_runner().await;
        let (_, state) = TuiObserverState::new().into_observer();
        let (tx, rx) = mpsc::unbounded_channel();
        drop(tx);

        let ended = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            drive_submissions(runner, rx, state, shutdown_flag(false), parked_transcript()),
        )
        .await;
        assert!(ended.is_ok(), "a closed channel ends the driver promptly");
    }

    #[test]
    fn a_claim_the_exit_flag_gates_never_takes_its_entry() {
        // The exit's unclaimed-rows snapshot and a claim racing it read
        // the queue under one lock; the claim's half of that ordering
        // is the flag check inside `take_queued` itself. Without it, a
        // submission that passed the loop's earlier checks in the same
        // instant the flag rose would take its entry — spending it on
        // a run the exit is stopping — while the snapshot still read
        // it waiting, and the exit would echo it as never spent: the
        // prompt told twice, and resurrected on resume past its own
        // cancel record. The pin drives the guard directly: the flag
        // up, the entry present, the claim declines and the entry
        // stays.
        let (_, state) = TuiObserverState::new().into_observer();
        let id = push_queued(&state, "waiting when the exit fired".to_string());

        assert_eq!(
            take_queued(&state, id, &shutdown_flag(true)),
            None,
            "the claim declines under the flag — the exit's snapshot must \
             be able to read this entry as never spent"
        );
        assert_eq!(
            queued_prompts(&state)
                .iter()
                .map(|(_, text)| text.as_str())
                .collect::<Vec<_>>(),
            ["waiting when the exit fired"],
            "a declined claim leaves its entry waiting — declined, not spent"
        );
        assert_eq!(
            take_queued(&state, id, &shutdown_flag(false)),
            Some("waiting when the exit fired".to_string()),
            "the flag down, the same claim takes its entry — the guard is \
             the exit's alone"
        );
    }

    #[tokio::test]
    async fn queued_prompts_do_not_run_after_shutdown() {
        let runner = unreachable_runner().await;
        let (_, state) = TuiObserverState::new().into_observer();
        let (tx, rx) = mpsc::unbounded_channel();
        queue_prompt(&state, &tx, "first");
        queue_prompt(&state, &tx, "second");
        drop(tx);

        tokio::time::timeout(
            std::time::Duration::from_secs(30),
            drive_submissions(
                runner,
                rx,
                state.clone(),
                shutdown_flag(true),
                parked_transcript(),
            ),
        )
        .await
        .expect("the driver leaves the queue behind instead of draining it");

        let errors = state.errors.lock().unwrap();
        assert!(
            errors.is_empty(),
            "no submission is admitted once shutdown has begun — neither queued task ran"
        );
        assert_eq!(
            queued_prompts(&state)
                .iter()
                .map(|(_, text)| text.as_str())
                .collect::<Vec<_>>(),
            ["first", "second"],
            "unclaimed prompts stay queued, in order, for the panel to show — the queue outlives the driver"
        );
    }

    #[tokio::test]
    async fn a_submission_overtaken_by_shutdown_mid_park_never_starts() {
        let runner = unreachable_runner().await;
        let (_, state) = TuiObserverState::new().into_observer();
        let (tx, rx) = mpsc::unbounded_channel();
        let flag = shutdown_flag(false);

        let driver = spawn_driver(runner, rx, state.clone(), Arc::clone(&flag));
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        queue_prompt(&state, &tx, "late");
        flag.store(true, Ordering::SeqCst);
        drop(tx);
        tokio::time::timeout(std::time::Duration::from_secs(30), driver)
            .await
            .expect("the driver ends once the channel closes")
            .expect("the driver task itself does not panic");

        let errors = state.errors.lock().unwrap();
        assert!(
            errors.is_empty(),
            "a submission the shutdown flag overtakes mid-park never starts a run"
        );
        assert_eq!(
            queued_prompts(&state)
                .iter()
                .map(|(_, text)| text.as_str())
                .collect::<Vec<_>>(),
            ["late"],
            "the overtaken prompt stays queued as unclaimed"
        );
    }

    #[tokio::test]
    async fn a_run_that_never_settles_leaves_no_undone_figure() {
        // The undone count is recorded beside a settled run, and a new
        // run's start is where an older run's answer stops being about
        // this session's plan: a run taken before it settles must leave
        // the exit silent, not repeating what came before it.
        let (_, state) = TuiObserverState::new().into_observer();
        state.record_todos_undone(2);
        state.mark_run_started();
        assert_eq!(
            state.todos_undone_captured(),
            None,
            "the new run's start retires the old run's figure"
        );
        let wedged = tokio::spawn(async {
            std::future::pending::<()>().await;
        });
        tear_down_driver_bounded(wedged).await;
        assert_eq!(
            state.todos_undone_captured(),
            None,
            "an aborted run states no figure of its own"
        );
    }

    #[tokio::test]
    async fn a_settled_figure_survives_a_driver_cut_down_late() {
        // The bound is on the join, not on what the run reported: a run
        // that settled its plan and then stalled going out still owns
        // the exit lines. Clearing the figure at the abort would tell
        // the user nothing about the work the run really left open.
        let (_, state) = TuiObserverState::new().into_observer();
        state.mark_run_started();
        state.record_todos_undone(1);
        let wedged = tokio::spawn(async {
            std::future::pending::<()>().await;
        });
        tear_down_driver_bounded(wedged).await;
        assert_eq!(
            state.todos_undone_captured(),
            Some(1),
            "a settled figure stands whatever the teardown does after"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_publication_in_flight_at_the_abort_lands_before_the_teardown_returns() {
        // The abort's reap: a poll already in flight on another worker
        // runs its synchronous tail out before the task can be dropped
        // — the exit-owned cancel's publication into the error lane is
        // exactly such a tail, and the late drain that follows the
        // teardown strips it by name. The teardown must not return
        // ahead of that publication, or the strip reads an empty lane
        // and the twin record lands after it. The tail is modeled as
        // the drop the abort provokes: it runs on the worker when the
        // cancellation is processed, and only awaiting the aborted
        // handle guarantees it has run. A multi-thread runtime keeps
        // the worker distinct from the caller; no timer rides the
        // margin.
        struct OnDrop(Arc<std::sync::Mutex<Vec<String>>>);
        impl Drop for OnDrop {
            fn drop(&mut self) {
                self.0
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .push("the cancel's record".to_string());
            }
        }
        let lane = Arc::new(std::sync::Mutex::new(Vec::new()));
        let published = Arc::clone(&lane);
        let in_flight = tokio::spawn(async move {
            let _tail = OnDrop(published);
            std::future::pending::<()>().await;
        });
        tear_down_driver_bounded(in_flight).await;
        let landed = lane
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        assert_eq!(
            landed,
            ["the cancel's record"],
            "the in-flight publication landed before the teardown returned"
        );
    }

    #[tokio::test]
    async fn the_title_request_carries_the_tap_when_the_lanes_capture_the_wire() {
        // The TUI's naming call is an exchange like the run's when the
        // session's handle captures the wire class: the tap built from the
        // lanes' handle rides `session_title_with`, and the request reaches
        // the file as a `model.wire_request` carrying the naming prompt, its
        // head and body beside it under the one exchange. With the disabled
        // handle in the lanes — the shape every other driver test builds —
        // the same call still fires its naming request, which is all this
        // half checks: a disabled handle records nothing whatever the site
        // does, so the gate itself is the positive half's evidence.
        let server =
            SseServer::start_with_naming_delay(Vec::new(), std::time::Duration::ZERO).await;
        let dir = tempfile::tempdir().expect("a config dir");
        let mut policy =
            dch_telemetry::ContentPolicy::with_default_capture(dch_telemetry::Detail::Full);
        policy.capture.insert(dch_telemetry::Capture::Wire);
        let (handle, file) = crate::telemetry::fixtures::recorder_under_policy(dir.path(), policy);
        let mut config = sse_config(server.port);
        config.api.context_window = Some(200_000);
        let lanes = InteractiveLanes::detached().with_telemetry(handle.clone());
        let context = DriverContext {
            settled_mode: config.clone().runner.permission_mode,
            config: config.clone(),
            defaults: Arc::new(config.clone()),
            defaults_hash: None,
            overlay: dch_config::SessionOverlay::new(),
            flags: Arc::new(dch_config::SessionOverlay::new()),
            workdir: std::path::PathBuf::from("."),
            sessions_root: crate::session::sessions_dir(),
            state: TuiObserverState::new().into_observer().1,
            shutting_down: shutdown_flag(false),
            lanes,
            overrides: RunOverrides {
                permission_named: false,
            },
        };
        let untitled = parked_transcript();
        name_session_if_owed(&untitled, &context, "name this session");
        wait_until(|| server.naming_bodies().len() == 1).await;
        wait_until(|| {
            let records = crate::telemetry::fixtures::every_record(&file);
            let Some(title) = records.iter().find(|record| {
                record["kind"] == "model.wire_request"
                    && record["data"]["body"]
                        .as_str()
                        .is_some_and(|body| body.contains(dch_loop::NAME_SYSTEM_PROMPT))
            }) else {
                return false;
            };
            let Some(exchange) = title["data"]["exchange"].as_u64() else {
                return false;
            };
            records.iter().any(|record| {
                record["kind"] == "model.wire_response" && record["data"]["exchange"] == exchange
            }) && records.iter().any(|record| {
                record["kind"] == "model.wire_chunk" && record["data"]["exchange"] == exchange
            })
        })
        .await;
        let _report = handle.shutdown(std::time::Duration::from_secs(5));
        let records = crate::telemetry::fixtures::every_record(&file);
        let title_requests: Vec<&serde_json::Value> = records
            .iter()
            .filter(|record| record["kind"] == "model.wire_request")
            .filter(|record| {
                record["data"]["body"]
                    .as_str()
                    .is_some_and(|body| body.contains(dch_loop::NAME_SYSTEM_PROMPT))
            })
            .collect();
        let [title] = title_requests.as_slice() else {
            panic!("one title request on the wire: {records:#?}")
        };
        let exchange = title["data"]["exchange"].as_u64().unwrap_or_else(|| {
            panic!("the title request carries a numeric exchange id: {records:#?}")
        });
        assert!(
            records.iter().any(|record| {
                record["kind"] == "model.wire_chunk" && record["data"]["exchange"] == exchange
            }),
            "and its answer's body: {records:#?}"
        );

        let detached = DriverContext {
            lanes: InteractiveLanes::detached(),
            ..context
        };
        let untitled = parked_transcript();
        name_session_if_owed(&untitled, &detached, "name this one too");
        wait_until(|| server.naming_bodies().len() == 2).await;
        let after = crate::telemetry::fixtures::every_record(&file);
        assert_eq!(
            after
                .iter()
                .filter(|record| record["kind"] == "model.wire_request")
                .count(),
            1,
            "the disabled lanes write no second request: {after:#?}"
        );
    }

    /// Wait for `condition`, failing the test if it does not hold within
    /// five seconds.
    async fn wait_until(mut condition: impl FnMut() -> bool) {
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
        while !condition() {
            assert!(
                tokio::time::Instant::now() < deadline,
                "the condition never held"
            );
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    }

    #[test]
    fn the_session_context_carries_the_runs_flag_statements() {
        // The driver's halves read the flags through this one wiring: a
        // dropped population would leave every mid-session restore
        // inert while each arm's own test still passed, so the mapping
        // from the parsed args is pinned directly.
        use clap::Parser as _;
        let args = crate::args::Args::parse_from([
            "dch",
            "--model",
            "flag-model",
            "--reasoning-effort",
            "low",
        ]);
        let context = session_driver_context(
            dch_config::DchConfig::default(),
            &LaunchConfig {
                defaults: dch_config::DchConfig::default(),
                defaults_source: None,
                defaults_dir: std::path::PathBuf::from("."),
                defaults_hash: 0,
                flags: dch_config::SessionOverlay::new(),
                overlay: dch_config::SessionOverlay::new(),
                refused_overlay: Vec::new(),
                dropped_overlay: Vec::new(),
                effective: dch_config::DchConfig::default(),
                permission_named: args.permission_mode.is_some(),
                coupling: dch_config::fields::RunnerCoupling::of(&dch_config::DchConfig::default()),
            },
            std::path::PathBuf::from("."),
            TuiObserverState::new(),
            shutdown_flag(false),
            InteractiveLanes::detached(),
        );
        assert!(
            context.overrides.permission_named == args.permission_mode.is_some(),
            "the named-mode statement is the launch's"
        );
        assert!(
            !context.overrides.permission_named,
            "no mode flag, no named-mode statement"
        );
    }

    #[tokio::test]
    async fn a_cancelled_run_still_runs_the_prompt_queued_behind_it() {
        // The response is held back far longer than the test runs, so the
        // first run is provably mid-request when the cancel lands. What
        // the pin observes is the queued prompt's claim — the seam every
        // submit's turn takes — rather than its provider connection: the
        // canned endpoint answers one connection at a time behind the
        // delay, so a second request's arrival is not observable inside
        // this test's lifetime.
        let server = SseServer::start_with_delay(
            vec![sse_text_turn("too late")],
            std::time::Duration::from_secs(30),
        )
        .await;
        let dir = tempfile::tempdir().expect("temp workdir");
        let runner = dch_loop::Runner::builder(&sse_config(server.port), dir.path())
            .build()
            .await
            .expect("offline runner construction");
        let cancel = runner.cancel_signal();
        let (_, state) = TuiObserverState::new().into_observer();
        let (tx, rx) = mpsc::unbounded_channel();
        queue_prompt(&state, &tx, "slow");
        queue_prompt(&state, &tx, "queued behind the cancel");
        drop(tx);

        let driver = spawn_driver(runner, rx, state.clone(), shutdown_flag(false));
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        cancel.cancel();

        let mut second_taken = false;
        for _ in 0..1800 {
            if claimed(&state)
                .iter()
                .any(|sent| sent == "queued behind the cancel")
            {
                second_taken = true;
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        assert!(
            second_taken,
            "the prompt queued behind a cancelled run is claimed for its own \
             turn — one cancel stops the turn in flight, not the backlog: \
             claimed {:?}, waiting {:?}, errors {:?}, requests {}",
            claimed(&state),
            queued_prompts(&state),
            state.errors.lock().expect("errors lock"),
            server.request_count(),
        );
        assert!(
            queued_prompts(&state).is_empty(),
            "both prompts are claimed — the waiting section keeps no orphan"
        );
        {
            let errors = state.errors.lock().expect("errors lock");
            assert_eq!(
                errors.first().map(|failure| failure.text.as_str()),
                Some(loopctl::error::LoopError::Cancelled.to_string().as_str()),
                "the cancelled run records its own failure; the queued prompt's \
                 turn is the next story, not part of this one"
            );
        }
        // The queued prompt's own request has no answer coming inside this
        // test's lifetime; the driver is stopped rather than left to wait
        // on it — the claim was already observed at the seam every turn
        // takes.
        driver.abort();
    }

    #[tokio::test]
    async fn the_spent_preload_rides_a_correction_that_cut_its_turn_alone() {
        let runner = unreachable_runner().await;
        let mut preload = Some(SkillPreload::Spent {
            claimed: Some(7),
            names: vec!["pdf".to_owned()],
            text: "# PDF".to_owned(),
        });
        assert_eq!(
            carry_skill_preload(&mut preload, Some(8), false, &runner, "next task")
                .expect("a spent preload never refuses a turn"),
            ("next task".to_owned(), false),
            "a later task rides no preload, so none is carried"
        );
        assert_eq!(
            carry_skill_preload(&mut preload, Some(7), true, &runner, "fill it again")
                .expect("a spent preload never refuses a turn"),
            ("# PDF\n\nfill it again".to_owned(), true),
            "a correction that cut the carrying turn away carries the skill again"
        );
        assert_eq!(
            carry_skill_preload(&mut preload, Some(7), false, &runner, "rewritten beside it")
                .expect("a spent preload never refuses a turn"),
            ("rewritten beside it".to_owned(), false),
            "a correction beside a standing preload does not replay it"
        );
        assert!(
            matches!(
                &preload,
                Some(SkillPreload::Spent {
                    claimed: Some(7),
                    names,
                    text,
                }) if names.first().is_some_and(|name| name == "pdf") && text == "# PDF"
            ),
            "the spent preload keeps its entry, names and text for the rest of the session"
        );
    }

    #[tokio::test]
    async fn a_requested_preload_renders_on_the_turn_it_rides_and_waits_when_it_cannot() {
        let dir = tempfile::tempdir().expect("workdir");
        std::fs::create_dir_all(dir.path().join(".agents/skills/pdf")).expect("mkdirs");
        std::fs::write(
            dir.path().join(".agents/skills/pdf/SKILL.md"),
            "---\nname: pdf\ndescription: d.\n---\n# PDF\n\nFill the form.\n",
        )
        .expect("write the skill");
        let runner =
            dch_loop::Runner::builder(&crate::tui::test_support::unreachable_config(), dir.path())
                .build()
                .await
                .expect("offline runner construction");
        let mut preload = Some(SkillPreload::Requested(vec!["pdf".to_owned()]));
        let (text, carried) =
            carry_skill_preload(&mut preload, Some(4), false, &runner, "fill the form")
                .expect("the flag's skill renders");
        assert!(carried, "the turn rode the preload it rendered");
        assert!(
            text.starts_with("<skill_content name=\"pdf\">") && text.ends_with("\n\nfill the form"),
            "the instructions sit ahead of the task's own text: {text}"
        );
        assert!(
            matches!(
                &preload,
                Some(SkillPreload::Spent {
                    claimed: Some(4),
                    ..
                })
            ),
            "the rendered preload is spent on the claim it rode"
        );

        let mut missing = Some(SkillPreload::Requested(vec!["nope".to_owned()]));
        let reason = carry_skill_preload(&mut missing, Some(5), false, &runner, "fill the form")
            .expect_err("a name the runner cannot run refuses the turn");
        assert!(reason.contains("--skill \"nope\""), "{reason}");
        assert!(
            matches!(
                &missing,
                Some(SkillPreload::Requested(names))
                    if names.first().is_some_and(|name| name == "nope")
            ),
            "the names stay waiting for the retry a refused render leaves them to"
        );
    }

    #[test]
    fn the_history_check_reads_only_a_user_turn_opening_with_the_preload() {
        let preload = "# PRELOAD-MARKER";
        let carrying = loopctl::message::Message::user(format!("{preload}\n\nfill the form"));
        let plain = loopctl::message::Message::user("something else");
        let talking = loopctl::message::Message::assistant(format!("{preload}\n\nquoted back"));
        let abutting = loopctl::message::Message::user(format!("{preload}fill the form"));
        assert!(history_carries_preload(&[plain.clone(), carrying], preload));
        assert!(!history_carries_preload(&[plain], preload));
        assert!(
            !history_carries_preload(&[talking], preload),
            "an assistant message naming the preload is not the preload standing in the conversation"
        );
        assert!(
            !history_carries_preload(&[abutting], preload),
            "the preload is carried only ahead of a blank line, as carry_skill_preload writes it"
        );
    }

    #[test]
    fn a_preload_that_reached_no_history_waits_for_the_next_claim() {
        let marker = "# PRELOAD-MARKER";
        let carrying = loopctl::message::Message::user(format!("{marker}\n\nfill the form"));
        let mut preload = Some(SkillPreload::Spent {
            claimed: Some(7),
            names: vec!["marker".to_owned()],
            text: marker.to_owned(),
        });
        restore_unspent_preload(&mut preload, true, &[carrying]);
        assert!(
            matches!(
                &preload,
                Some(SkillPreload::Spent {
                    claimed: Some(7),
                    ..
                })
            ),
            "a turn standing in the history keeps the preload spent, not waiting"
        );
        restore_unspent_preload(&mut preload, true, &[]);
        assert!(
            matches!(
                &preload,
                Some(SkillPreload::Requested(names))
                    if names.first().is_some_and(|name| name == "marker")
            ),
            "a turn that committed nothing hands the names back to waiting"
        );
        restore_unspent_preload(&mut preload, false, &[]);
        assert!(
            matches!(&preload, Some(SkillPreload::Requested(_))),
            "a turn that rode no preload restores nothing and leaves the waiting names alone"
        );
        let mut gone = None;
        restore_unspent_preload(&mut gone, true, &[]);
        assert!(gone.is_none(), "a session with no preload restores nothing");
    }

    #[tokio::test]
    async fn the_skill_flag_prefix_rides_the_first_task_alone() {
        let server = SseServer::start_timed(vec![
            (sse_text_turn("one"), std::time::Duration::ZERO),
            (sse_text_turn("two"), std::time::Duration::ZERO),
        ])
        .await;
        let dir = tempfile::tempdir().expect("workdir");
        std::fs::create_dir_all(dir.path().join(".agents/skills/pdf")).expect("mkdirs");
        std::fs::write(
            dir.path().join(".agents/skills/pdf/SKILL.md"),
            "---\nname: pdf\ndescription: d.\n---\n# PDF\n\nFill the form.\n",
        )
        .expect("write the skill");
        let mut config = sse_config(server.port);
        config.api.context_window = Some(200_000);
        let runner = dch_loop::Runner::builder(&config, dir.path())
            .build()
            .await
            .expect("offline runner construction");
        let names = vec!["pdf".to_owned()];
        let preload = crate::tui::session::render_requested_skills(&runner, &names)
            .expect("the flag's skill renders");
        let (_, state) = TuiObserverState::new().into_observer();
        let (tx, rx) = mpsc::unbounded_channel();
        queue_prompt(&state, &tx, "fill the form");
        queue_prompt(&state, &tx, "and this one too");
        drop(tx);

        let driver = tokio::spawn(drive_submissions_with(
            runner,
            rx,
            state.clone(),
            shutdown_flag(false),
            parked_transcript(),
            names,
        ));
        wait_until(|| claimed(&state).len() == 2).await;
        let sent = claimed(&state);
        assert_eq!(
            sent[0],
            format!("{preload}\n\nfill the form"),
            "the flag's instructions sit ahead of the first task's text, as the headless flag places them"
        );
        assert_eq!(sent[1], "and this one too", "spent once");
        driver.abort();
    }

    #[tokio::test]
    async fn the_skill_flag_preload_survives_a_first_turn_the_window_refused() {
        let server =
            SseServer::start_timed(vec![(sse_text_turn("settled"), std::time::Duration::ZERO)])
                .await;
        let dir = tempfile::tempdir().expect("workdir");
        std::fs::create_dir_all(dir.path().join(".agents/skills/bulk")).expect("mkdirs");
        std::fs::write(
            dir.path().join(".agents/skills/bulk/SKILL.md"),
            "---\nname: bulk\ndescription: d.\n---\n# Bulk\n\nFill the form.\n",
        )
        .expect("write the skill");
        let mut config = sse_config(server.port);
        config.api.context_window = Some(9_750);
        let runner = dch_loop::Runner::builder(&config, dir.path())
            .build()
            .await
            .expect("offline runner construction");
        let names = vec!["bulk".to_owned()];
        let preload = crate::tui::session::render_requested_skills(&runner, &names)
            .expect("the flag's skill renders");
        let (_, state) = TuiObserverState::new().into_observer();
        let (tx, rx) = mpsc::unbounded_channel();
        let huge = "x".repeat(40_000);
        queue_prompt(&state, &tx, &huge);
        queue_prompt(&state, &tx, "the second");
        drop(tx);

        let driver = tokio::spawn(drive_submissions_with(
            runner,
            rx,
            state.clone(),
            shutdown_flag(false),
            parked_transcript(),
            names,
        ));
        wait_until(|| {
            claimed(&state).len() == 2
                && server
                    .bodies()
                    .iter()
                    .filter(|body| body.contains("\"messages\""))
                    .count()
                    == 1
        })
        .await;
        driver.abort();
        let sent = claimed(&state);
        assert!(
            sent[0].starts_with(&preload) && sent[0].ends_with(&huge),
            "the precondition this test exists for: the first task carried the preload \
             into the turn the window then refused"
        );
        let errors: Vec<String> = state.errors.lock().map_or_else(
            |_| Vec::new(),
            |errors| errors.iter().map(|failure| failure.text.clone()).collect(),
        );
        assert!(
            errors
                .iter()
                .any(|error| error.contains("Context window exceeded")),
            "the window guard is what refused the first turn — a 9,750 window fits the preload plus a small task but not the first task's own prompt, so the smaller next task reaches the provider only if the preload waited for its claim: {errors:?}"
        );
        assert_eq!(
            sent[1],
            format!("{preload}\n\nthe second"),
            "the next task claims the preload the refused turn never committed: the guard rejected the first task before anything of it committed, so the preload stood in no history and the claim names another entry — waiting instead of being silently dropped with the refused turn"
        );
        let bodies: Vec<String> = server
            .bodies()
            .into_iter()
            .filter(|body| body.contains("\"messages\""))
            .collect();
        assert_eq!(
            bodies.len(),
            1,
            "only the smaller task reached the provider: {} errors={errors:?}",
            bodies.len()
        );
        assert!(
            bodies[0].contains("<skill_content name=\\\"bulk\\\">"),
            "the request that went out carries the flag's skill: {}",
            bodies[0]
        );
    }

    #[tokio::test]
    async fn a_resume_before_the_first_task_renders_the_skill_flag_for_the_resumed_session() {
        let dir = tempfile::tempdir().expect("sessions tempdir");
        let root = dir.path().to_path_buf();
        std::fs::create_dir_all(root.join(".agents/skills/sess")).expect("mkdirs");
        std::fs::write(
            root.join(".agents/skills/sess/SKILL.md"),
            "---\nname: sess\ndescription: d.\n---\n# Sess\n\nsid=${CLAUDE_SESSION_ID}\n",
        )
        .expect("write the skill");
        let target = uuid::Uuid::new_v4();
        let saver = Arc::new(crate::session::SessionSaver::with_base_dir(
            target,
            "test-model".to_string(),
            root.clone(),
        ));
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
        let config = unreachable_config();
        let runner = dch_loop::Runner::builder(&config, &root)
            .build()
            .await
            .expect("offline runner construction");
        let launch_id = runner.session_id();
        let (_, state) = TuiObserverState::new().into_observer();
        let (tx, rx) = mpsc::unbounded_channel();
        let (session_tx, _session_rx) = mpsc::unbounded_channel();
        tx.send(Submission::Command {
            command: SessionCommand::Resume {
                id: target.to_string(),
            },
        })
        .expect("driver channel open");
        queue_prompt(&state, &tx, "the first task");
        drop(tx);
        tokio::time::timeout(
            std::time::Duration::from_secs(30),
            run_driver_loop(
                runner,
                rx,
                DriverContext {
                    settled_mode: config.runner.permission_mode,
                    config: config.clone(),
                    defaults: Arc::new(config.clone()),
                    defaults_hash: None,
                    overlay: dch_config::SessionOverlay::new(),
                    flags: Arc::new(dch_config::SessionOverlay::new()),
                    workdir: root.clone(),
                    sessions_root: root.clone(),
                    state: state.clone(),
                    shutting_down: shutdown_flag(false),
                    lanes: InteractiveLanes::detached(),
                    overrides: RunOverrides {
                        permission_named: false,
                    },
                },
                parked_transcript(),
                session_tx,
                vec!["sess".to_owned()],
            ),
        )
        .await
        .expect("the loop ends once the channel closes");
        let sent = claimed(&state);
        assert_eq!(
            sent.len(),
            1,
            "only the task echoes; the resume is no turn: {sent:?}"
        );
        assert!(
            sent[0].contains(&format!("sid={target}")),
            "the preload names the resumed session the task runs under — the `--skill` names render as the first turn goes out, against the runner alive then, so a `/resume` queued ahead of the first task fills `${{CLAUDE_SESSION_ID}}` with the resumed session's own id: {}",
            sent[0]
        );
        assert!(
            !sent[0].contains(&format!("sid={launch_id}")),
            "not the session the terminal opened on: {}",
            sent[0]
        );
        assert!(
            sent[0].ends_with("\n\nthe first task"),
            "the preload sits ahead of the task's own text: {}",
            sent[0]
        );
    }

    #[tokio::test]
    async fn a_correction_after_a_resume_does_not_replay_the_previous_sessions_preload() {
        let server = SseServer::start_timed(vec![
            (sse_text_turn("alpha-answer"), std::time::Duration::ZERO),
            (sse_text_turn("beta-answer"), std::time::Duration::ZERO),
        ])
        .await;
        let dir = tempfile::tempdir().expect("sessions tempdir");
        let root = dir.path().to_path_buf();
        std::fs::create_dir_all(root.join(".agents/skills/marker")).expect("mkdirs");
        std::fs::write(
            root.join(".agents/skills/marker/SKILL.md"),
            "---\nname: marker\ndescription: d.\n---\n# PRELOAD-MARKER\n\nsid=${CLAUDE_SESSION_ID}\n",
        )
        .expect("write the skill");
        let target = uuid::Uuid::new_v4();
        let saver = Arc::new(crate::session::SessionSaver::with_base_dir(
            target,
            "test-model".to_string(),
            root.clone(),
        ));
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
        let mut config = sse_config(server.port);
        config.api.context_window = Some(200_000);
        let runner = dch_loop::Runner::builder(&config, &root)
            .build()
            .await
            .expect("offline runner construction");
        let launch_id = runner.session_id();
        let (_, state) = TuiObserverState::new().into_observer();
        let (tx, rx) = mpsc::unbounded_channel();
        let (session_tx, _session_rx) = mpsc::unbounded_channel();
        let claim = queue_prompt(&state, &tx, "first");
        tx.send(Submission::Command {
            command: SessionCommand::Resume {
                id: target.to_string(),
            },
        })
        .expect("driver channel open");
        correct_prompt(&tx, claim, "first rewritten");
        drop(tx);
        tokio::time::timeout(
            std::time::Duration::from_secs(30),
            run_driver_loop(
                runner,
                rx,
                DriverContext {
                    settled_mode: config.runner.permission_mode,
                    config: config.clone(),
                    defaults: Arc::new(config.clone()),
                    defaults_hash: None,
                    overlay: dch_config::SessionOverlay::new(),
                    flags: Arc::new(dch_config::SessionOverlay::new()),
                    workdir: root.clone(),
                    sessions_root: root.clone(),
                    state: state.clone(),
                    shutting_down: shutdown_flag(false),
                    lanes: InteractiveLanes::detached(),
                    overrides: RunOverrides {
                        permission_named: false,
                    },
                },
                parked_transcript(),
                session_tx,
                vec!["marker".to_owned()],
            ),
        )
        .await
        .expect("the loop ends once the channel closes");
        let bodies: Vec<String> = server
            .bodies()
            .into_iter()
            .filter(|body| body.contains("\"messages\""))
            .collect();
        assert_eq!(
            bodies.len(),
            2,
            "the task, then its correction in the resumed session: {}",
            bodies.len()
        );
        assert_eq!(
            bodies[0].matches("PRELOAD-MARKER").count(),
            1,
            "the task in the first session carried the flag's preload once: {}",
            bodies[0]
        );
        assert!(
            bodies[1].contains("first rewritten"),
            "the correction ran as the resumed session's own turn: {}",
            bodies[1]
        );
        assert!(
            !bodies[1].contains("PRELOAD-MARKER"),
            "the correction replays no stored preload text — the /resume retired the claim from the session the text was rendered for, so nothing cut the carrying turn and nothing is owed back: {}",
            bodies[1]
        );
        assert!(
            !bodies[1].contains(&format!("sid={launch_id}")),
            "nor the placeholders the text was filled in under: {}",
            bodies[1]
        );
    }

    #[tokio::test]
    async fn a_resume_after_a_refused_first_turn_renders_the_preload_for_the_resumed_session() {
        let server =
            SseServer::start_timed(vec![(sse_text_turn("settled"), std::time::Duration::ZERO)])
                .await;
        let dir = tempfile::tempdir().expect("sessions tempdir");
        let root = dir.path().to_path_buf();
        std::fs::create_dir_all(root.join(".agents/skills/sess")).expect("mkdirs");
        std::fs::write(
            root.join(".agents/skills/sess/SKILL.md"),
            "---\nname: sess\ndescription: d.\n---\n# Sess\n\nsid=${CLAUDE_SESSION_ID}\n",
        )
        .expect("write the skill");
        let target = uuid::Uuid::new_v4();
        let saver = Arc::new(crate::session::SessionSaver::with_base_dir(
            target,
            "test-model".to_string(),
            root.clone(),
        ));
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
        let mut config = sse_config(server.port);
        config.api.context_window = Some(9_750);
        let runner = dch_loop::Runner::builder(&config, &root)
            .build()
            .await
            .expect("offline runner construction");
        let launch_id = runner.session_id();
        let (_, state) = TuiObserverState::new().into_observer();
        let (tx, rx) = mpsc::unbounded_channel();
        let (session_tx, _session_rx) = mpsc::unbounded_channel();
        let huge = "x".repeat(40_000);
        queue_prompt(&state, &tx, &huge);
        tx.send(Submission::Command {
            command: SessionCommand::Resume {
                id: target.to_string(),
            },
        })
        .expect("driver channel open");
        queue_prompt(&state, &tx, "the second");
        drop(tx);
        tokio::time::timeout(
            std::time::Duration::from_secs(30),
            run_driver_loop(
                runner,
                rx,
                DriverContext {
                    settled_mode: config.runner.permission_mode,
                    config: config.clone(),
                    defaults: Arc::new(config.clone()),
                    defaults_hash: None,
                    overlay: dch_config::SessionOverlay::new(),
                    flags: Arc::new(dch_config::SessionOverlay::new()),
                    workdir: root.clone(),
                    sessions_root: root.clone(),
                    state: state.clone(),
                    shutting_down: shutdown_flag(false),
                    lanes: InteractiveLanes::detached(),
                    overrides: RunOverrides {
                        permission_named: false,
                    },
                },
                parked_transcript(),
                session_tx,
                vec!["sess".to_owned()],
            ),
        )
        .await
        .expect("the loop ends once the channel closes");
        let sent = claimed(&state);
        assert_eq!(
            sent.len(),
            2,
            "the refused first task and the second task both echo: {sent:?}"
        );
        let errors: Vec<String> = state.errors.lock().map_or_else(
            |_| Vec::new(),
            |errors| errors.iter().map(|failure| failure.text.clone()).collect(),
        );
        assert!(
            errors
                .iter()
                .any(|error| error.contains("Context window exceeded")),
            "the window guard is what refused the first turn: {errors:?}"
        );
        assert!(
            sent[0].starts_with("<skill_content name=\"sess\">"),
            "the refused attempt carried the launch session's preload: {}",
            sent[0]
        );
        assert!(
            sent[1].starts_with("<skill_content name=\"sess\">"),
            "the retry renders the names again instead of reusing the refused attempt's text: {}",
            sent[1]
        );
        assert!(
            sent[1].ends_with("\n\nthe second"),
            "the preload sits ahead of the retry's own text: {}",
            sent[1]
        );
        assert!(
            sent[1].contains(&format!("sid={target}")),
            "the retry names the resumed session the task runs under: {}",
            sent[1]
        );
        assert!(
            !sent[1].contains(&format!("sid={launch_id}")),
            "never the session the refused attempt named: {}",
            sent[1]
        );
    }

    #[tokio::test]
    async fn a_preload_that_cannot_render_keeps_the_task_from_going_out() {
        let server =
            SseServer::start_timed(vec![(sse_text_turn("settled"), std::time::Duration::ZERO)])
                .await;
        let dir = tempfile::tempdir().expect("workdir");
        let skill_md = dir.path().join(".agents/skills/pdf/SKILL.md");
        std::fs::create_dir_all(dir.path().join(".agents/skills/pdf")).expect("mkdirs");
        std::fs::write(
            &skill_md,
            "---\nname: pdf\ndescription: d.\n---\n# PDF\n\nFill the form.\n",
        )
        .expect("write the skill");
        let mut config = sse_config(server.port);
        config.api.context_window = Some(200_000);
        let runner = dch_loop::Runner::builder(&config, dir.path())
            .build()
            .await
            .expect("offline runner construction");
        let names = vec!["pdf".to_owned()];
        let preload = crate::tui::session::render_requested_skills(&runner, &names)
            .expect("the flag's skill renders");
        std::fs::remove_file(&skill_md).expect("the skill file is gone before the first task");
        let (_, state) = TuiObserverState::new().into_observer();
        let (tx, rx) = mpsc::unbounded_channel();
        let (session_tx, mut session_rx) = mpsc::unbounded_channel();
        let first = queue_prompt(&state, &tx, "fill the form");

        let driver = tokio::spawn(Box::pin(run_driver_loop(
            runner,
            rx,
            DriverContext {
                settled_mode: config.runner.permission_mode,
                config: config.clone(),
                defaults: Arc::new(config.clone()),
                defaults_hash: None,
                overlay: dch_config::SessionOverlay::new(),
                flags: Arc::new(dch_config::SessionOverlay::new()),
                workdir: dir.path().to_path_buf(),
                sessions_root: crate::session::sessions_dir(),
                state: state.clone(),
                shutting_down: shutdown_flag(false),
                lanes: InteractiveLanes::detached(),
                overrides: RunOverrides {
                    permission_named: false,
                },
            },
            parked_transcript(),
            session_tx,
            names,
        )));
        // The refusal lands as a notice on the session channel: waiting for
        // it is what proves the turn was refused rather than still queued.
        let notice = tokio::time::timeout(std::time::Duration::from_secs(10), session_rx.recv())
            .await
            .expect("the refusal posts its notice")
            .expect("the session channel is open");
        let SessionUpdate::Notice { text } = notice else {
            panic!("the refusal's update is a notice, got {notice:?}");
        };
        assert!(
            text.contains("the --skill preload was not rendered")
                && text.contains("r on its row retries it"),
            "the notice says what refused and how the waiting task is retried — the queue's own key sends the `Run` this test hands the driver below: {text}"
        );
        let returned = tokio::time::timeout(std::time::Duration::from_secs(10), session_rx.recv())
            .await
            .expect("the refusal announces the returned task")
            .expect("the session channel is open");
        assert_eq!(
            returned,
            SessionUpdate::TaskReturned { id: first },
            "the display is told the id whose hide must go, so the row `r` names is on screen"
        );
        wait_until(|| !queued_prompts(&state).is_empty()).await;
        assert_eq!(
            queued_prompts(&state),
            vec![(first, "fill the form".to_string())],
            "the refused task waits again under the id it was claimed with — the row an open edit and the retry both name is the one that came back"
        );
        assert!(
            claimed(&state).is_empty(),
            "the refused task never went out — the flag's skill is owed to the task, not best-effort: a preload that cannot render refuses the turn, and the `--skill` names wait for the retry the user's next claim makes: {:?}",
            claimed(&state)
        );
        assert!(
            server.bodies().is_empty(),
            "nothing reached the provider: {:?}",
            server.bodies()
        );
        {
            let errors = state.errors.lock().expect("errors lock");
            assert!(
                errors.is_empty(),
                "the refusal is a notice, not a run's error row: {errors:?}"
            );
        }

        std::fs::write(
            &skill_md,
            "---\nname: pdf\ndescription: d.\n---\n# PDF\n\nFill the form.\n",
        )
        .expect("the skill file is back for the retry");
        let retry = queued_prompts(&state)
            .into_iter()
            .find(|(id, _)| *id == first)
            .map(|(id, _)| id)
            .expect("the refused task waits in the queue");
        tx.send(Submission::Run { id: retry })
            .expect("driver channel open");
        wait_until(|| {
            claimed(&state).len() == 1
                && server
                    .bodies()
                    .iter()
                    .filter(|body| body.contains("\"messages\""))
                    .count()
                    == 1
        })
        .await;
        driver.abort();
        assert_eq!(
            claimed(&state)[0],
            format!("{preload}\n\nfill the form"),
            "the retry carries the preload the flag named, rendered now that it can"
        );
    }

    #[tokio::test]
    async fn a_skill_invocation_a_refused_preload_returns_is_rendered_again_on_its_retry() {
        let server =
            SseServer::start_timed(vec![(sse_text_turn("settled"), std::time::Duration::ZERO)])
                .await;
        let dir = tempfile::tempdir().expect("workdir");
        let bulk = dir.path().join(".agents/skills/bulk/SKILL.md");
        let other = dir.path().join(".agents/skills/other/SKILL.md");
        std::fs::create_dir_all(dir.path().join(".agents/skills/bulk")).expect("mkdirs");
        std::fs::create_dir_all(dir.path().join(".agents/skills/other")).expect("mkdirs");
        std::fs::write(
            &bulk,
            "---\nname: bulk\ndescription: d.\n---\n# Bulk\n\nBody.\n",
        )
        .expect("write the bulk skill");
        std::fs::write(
            &other,
            "---\nname: other\ndescription: d.\n---\n# Other\n\nFIRST WORDING.\n",
        )
        .expect("write the other skill");
        let mut config = sse_config(server.port);
        config.api.context_window = Some(200_000);
        let runner = dch_loop::Runner::builder(&config, dir.path())
            .build()
            .await
            .expect("offline runner construction");
        std::fs::remove_file(&bulk).expect("the preload skill goes before the invocation");
        let (_, state) = TuiObserverState::new().into_observer();
        let (tx, rx) = mpsc::unbounded_channel();
        let (session_tx, _session_rx) = mpsc::unbounded_channel();
        let driver = tokio::spawn(Box::pin(run_driver_loop(
            runner,
            rx,
            DriverContext {
                settled_mode: config.runner.permission_mode,
                config: config.clone(),
                defaults: Arc::new(config.clone()),
                defaults_hash: None,
                overlay: dch_config::SessionOverlay::new(),
                flags: Arc::new(dch_config::SessionOverlay::new()),
                workdir: dir.path().to_path_buf(),
                sessions_root: crate::session::sessions_dir(),
                state: state.clone(),
                shutting_down: shutdown_flag(false),
                lanes: InteractiveLanes::detached(),
                overrides: RunOverrides {
                    permission_named: false,
                },
            },
            parked_transcript(),
            session_tx,
            vec!["bulk".to_owned()],
        )));
        tx.send(Submission::Command {
            command: SessionCommand::LoadSkill {
                name: "other".to_owned(),
                args: None,
            },
        })
        .expect("driver channel open");
        wait_until(|| !queued_prompts(&state).is_empty()).await;
        let rows = queued_prompts(&state);
        assert_eq!(
            rows.len(),
            1,
            "the refused invocation waits as one row: {rows:?}"
        );
        assert_eq!(
            rows[0].1, "/skill other",
            "the row is the invocation the user typed, not the instructions it would have rendered"
        );
        // The preload's skill is restored and the invoked skill reworded: a
        // retry that renders the invocation again sends the new wording.
        std::fs::write(
            &bulk,
            "---\nname: bulk\ndescription: d.\n---\n# Bulk\n\nBody.\n",
        )
        .expect("write the bulk skill back");
        std::fs::write(
            &other,
            "---\nname: other\ndescription: d.\n---\n# Other\n\nSECOND WORDING.\n",
        )
        .expect("reword the other skill");
        let id = rows[0].0;
        tx.send(Submission::Run { id })
            .expect("driver channel open");
        wait_until(|| !server.bodies().is_empty()).await;
        let body = server.bodies().join("\n");
        assert!(
            body.contains("SECOND WORDING"),
            "the retry renders the invocation against the runner alive then: {body}"
        );
        assert!(
            !body.contains("FIRST WORDING"),
            "never the text the refused turn had already rendered: {body}"
        );
        driver.abort();
    }

    #[tokio::test]
    async fn the_skill_flag_preload_stays_out_of_the_sessions_naming_call() {
        let server =
            SseServer::start_timed(vec![(sse_text_turn("ok"), std::time::Duration::ZERO)]).await;
        let dir = tempfile::tempdir().expect("workdir");
        std::fs::create_dir_all(dir.path().join(".agents/skills/big")).expect("mkdirs");
        std::fs::write(
            dir.path().join(".agents/skills/big/SKILL.md"),
            format!(
                "---\nname: big\ndescription: d.\n---\n# Big\n\n{}\n",
                "SKILLBODY".repeat(400)
            ),
        )
        .expect("write the skill");
        let mut config = sse_config(server.port);
        config.api.context_window = Some(200_000);
        let runner = dch_loop::Runner::builder(&config, dir.path())
            .build()
            .await
            .expect("offline runner construction");
        let (_, state) = TuiObserverState::new().into_observer();
        let (tx, rx) = mpsc::unbounded_channel();
        let (session_tx, _session_rx) = mpsc::unbounded_channel();
        queue_prompt(&state, &tx, "fill the tax form");
        drop(tx);

        let driver = tokio::spawn(Box::pin(run_driver_loop(
            runner,
            rx,
            DriverContext {
                settled_mode: config.runner.permission_mode,
                config: config.clone(),
                defaults: Arc::new(config.clone()),
                defaults_hash: None,
                overlay: dch_config::SessionOverlay::new(),
                flags: Arc::new(dch_config::SessionOverlay::new()),
                workdir: dir.path().to_path_buf(),
                sessions_root: crate::session::sessions_dir(),
                state: state.clone(),
                shutting_down: shutdown_flag(false),
                lanes: InteractiveLanes::detached(),
                overrides: RunOverrides {
                    permission_named: false,
                },
            },
            parked_transcript(),
            session_tx,
            vec!["big".to_owned()],
        )));
        wait_until(|| server.naming_bodies().len() == 1).await;
        let naming = server.naming_bodies();
        let body = naming.first().expect("the naming call went out");
        assert!(
            body.contains("fill the tax form"),
            "the title coins from the user's own task: {body}"
        );
        assert!(
            !body.contains("SKILLBODY"),
            "the skill's body stays out of the naming call — it would fill the whole cap: {body}"
        );
        tokio::time::timeout(std::time::Duration::from_secs(30), driver)
            .await
            .expect("the run settles and the loop ends once the channel closes")
            .expect("the driver task itself does not panic");
    }

    #[tokio::test]
    async fn a_skill_invocation_runs_ahead_of_the_task_queued_behind_it() {
        let server = SseServer::start_timed(vec![
            (sse_text_turn("one"), std::time::Duration::ZERO),
            (sse_text_turn("two"), std::time::Duration::ZERO),
        ])
        .await;
        let dir = tempfile::tempdir().expect("workdir");
        std::fs::create_dir_all(dir.path().join(".agents/skills/pdf")).expect("mkdirs");
        std::fs::write(
            dir.path().join(".agents/skills/pdf/SKILL.md"),
            "---\nname: pdf\ndescription: d.\n---\n# PDF\n\nFill the form.\n",
        )
        .expect("write the skill");
        let mut config = sse_config(server.port);
        config.api.context_window = Some(200_000);
        let runner = dch_loop::Runner::builder(&config, dir.path())
            .build()
            .await
            .expect("offline runner construction");
        let (_, state) = TuiObserverState::new().into_observer();
        let (tx, rx) = mpsc::unbounded_channel();
        tx.send(Submission::Command {
            command: SessionCommand::LoadSkill {
                name: "pdf".to_owned(),
                args: None,
            },
        })
        .expect("driver channel open");
        queue_prompt(&state, &tx, "fill the form");
        drop(tx);

        let driver = spawn_driver(runner, rx, state.clone(), shutdown_flag(false));
        wait_until(|| claimed(&state).len() == 2).await;
        let sent = claimed(&state);
        assert!(
            sent[0].contains("<skill_content name=\"pdf\">") && sent[0].contains("Fill the form."),
            "the instructions run from the invocation's own slot, ahead of what was queued behind: {sent:?}"
        );
        assert_eq!(sent[1], "fill the form");
        driver.abort();
    }

    #[tokio::test]
    async fn a_correction_that_cut_its_preloaded_turn_replays_the_preload_once() {
        let server = SseServer::start_timed(vec![
            (sse_text_turn("alpha-answer"), std::time::Duration::ZERO),
            (sse_text_turn("beta-answer"), std::time::Duration::ZERO),
        ])
        .await;
        let dir = tempfile::tempdir().expect("workdir");
        std::fs::create_dir_all(dir.path().join(".agents/skills/marker")).expect("mkdirs");
        std::fs::write(
            dir.path().join(".agents/skills/marker/SKILL.md"),
            "---\nname: marker\ndescription: d.\n---\n# PRELOAD-MARKER\n",
        )
        .expect("write the skill");
        let mut config = sse_config(server.port);
        config.api.context_window = Some(200_000);
        let runner = dch_loop::Runner::builder(&config, dir.path())
            .build()
            .await
            .expect("offline runner construction");
        let (_, state) = TuiObserverState::new().into_observer();
        let (tx, rx) = mpsc::unbounded_channel();
        let claim = queue_prompt(&state, &tx, "first");
        correct_prompt(&tx, claim, "first rewritten");
        drop(tx);

        let driver = tokio::spawn(drive_submissions_with(
            runner,
            rx,
            state.clone(),
            shutdown_flag(false),
            parked_transcript(),
            vec!["marker".to_owned()],
        ));
        wait_until(|| {
            claimed(&state).len() == 2
                && server
                    .bodies()
                    .iter()
                    .filter(|body| body.contains("\"messages\""))
                    .count()
                    == 2
        })
        .await;
        driver.abort();
        let bodies: Vec<String> = server
            .bodies()
            .into_iter()
            .filter(|body| body.contains("\"messages\""))
            .collect();
        assert_eq!(bodies.len(), 2, "the prompt, then its correction");
        assert_eq!(
            bodies[1].matches("PRELOAD-MARKER").count(),
            1,
            "the correction cut the preloaded turn away, so it carries the preload itself — once: {}",
            bodies[1]
        );
        assert!(
            bodies[1].contains("first rewritten") && !bodies[1].contains("alpha-answer"),
            "the superseded turn is gone and the rewording stands: {}",
            bodies[1]
        );
    }

    #[tokio::test]
    async fn a_correction_after_a_skill_turn_does_not_replay_the_skill_flag_preload() {
        let server = SseServer::start_timed(vec![
            (sse_text_turn("alpha-answer"), std::time::Duration::ZERO),
            (sse_text_turn("beta-answer"), std::time::Duration::ZERO),
            (sse_text_turn("gamma-answer"), std::time::Duration::ZERO),
        ])
        .await;
        let dir = tempfile::tempdir().expect("workdir");
        std::fs::create_dir_all(dir.path().join(".agents/skills/pdf")).expect("mkdirs");
        std::fs::write(
            dir.path().join(".agents/skills/pdf/SKILL.md"),
            "---\nname: pdf\ndescription: d.\n---\n# PDF\n\nFill the form.\n",
        )
        .expect("write the skill");
        std::fs::create_dir_all(dir.path().join(".agents/skills/marker")).expect("mkdirs");
        std::fs::write(
            dir.path().join(".agents/skills/marker/SKILL.md"),
            "---\nname: marker\ndescription: d.\n---\n# PRELOAD-MARKER\n",
        )
        .expect("write the skill");
        let mut config = sse_config(server.port);
        config.api.context_window = Some(200_000);
        let runner = dch_loop::Runner::builder(&config, dir.path())
            .build()
            .await
            .expect("offline runner construction");
        let (_, state) = TuiObserverState::new().into_observer();
        let (tx, rx) = mpsc::unbounded_channel();
        let claim = queue_prompt(&state, &tx, "first");
        tx.send(Submission::Command {
            command: SessionCommand::LoadSkill {
                name: "pdf".to_owned(),
                args: None,
            },
        })
        .expect("driver channel open");
        correct_prompt(&tx, claim, "first rewritten");
        drop(tx);

        let driver = tokio::spawn(drive_submissions_with(
            runner,
            rx,
            state.clone(),
            shutdown_flag(false),
            parked_transcript(),
            vec!["marker".to_owned()],
        ));
        wait_until(|| {
            claimed(&state).len() == 3
                && server
                    .bodies()
                    .iter()
                    .filter(|body| body.contains("\"messages\""))
                    .count()
                    == 3
        })
        .await;
        driver.abort();
        let bodies: Vec<String> = server
            .bodies()
            .into_iter()
            .filter(|body| body.contains("\"messages\""))
            .collect();
        assert_eq!(
            bodies.len(),
            3,
            "the prompt, the skill turn, the correction"
        );
        assert_eq!(
            bodies[0].matches("PRELOAD-MARKER").count(),
            1,
            "the first turn carries the flag's preload once"
        );
        assert!(
            bodies[1].contains("Fill the form."),
            "the /skill turn ran between the prompt and its correction: {}",
            bodies[1]
        );
        assert!(
            bodies[2].contains("first rewritten"),
            "the correction ran as an ordinary turn: {}",
            bodies[2]
        );
        assert_eq!(
            bodies[2].matches("PRELOAD-MARKER").count(),
            1,
            "one preload before the model: the standing preloaded turn is never doubled by a replay: {}",
            bodies[2]
        );
    }

    #[tokio::test]
    async fn a_correction_for_the_prompt_before_a_skill_turn_cuts_nothing() {
        let server = SseServer::start_timed(vec![
            (sse_text_turn("one"), std::time::Duration::ZERO),
            (sse_text_turn("two"), std::time::Duration::ZERO),
            (sse_text_turn("three"), std::time::Duration::ZERO),
        ])
        .await;
        let dir = tempfile::tempdir().expect("workdir");
        std::fs::create_dir_all(dir.path().join(".agents/skills/pdf")).expect("mkdirs");
        std::fs::write(
            dir.path().join(".agents/skills/pdf/SKILL.md"),
            "---\nname: pdf\ndescription: d.\n---\n# PDF\n\nFill the form.\n",
        )
        .expect("write the skill");
        let mut config = sse_config(server.port);
        config.api.context_window = Some(200_000);
        let runner = dch_loop::Runner::builder(&config, dir.path())
            .build()
            .await
            .expect("offline runner construction");
        let (_, state) = TuiObserverState::new().into_observer();
        let (tx, rx) = mpsc::unbounded_channel();
        let claim = queue_prompt(&state, &tx, "first");
        tx.send(Submission::Command {
            command: SessionCommand::LoadSkill {
                name: "pdf".to_owned(),
                args: None,
            },
        })
        .expect("driver channel open");
        correct_prompt(&tx, claim, "first corrected");
        drop(tx);

        let driver = spawn_driver(runner, rx, state.clone(), shutdown_flag(false));
        wait_until(|| {
            claimed(&state).len() == 3
                && server
                    .bodies()
                    .iter()
                    .filter(|body| body.contains("\"messages\""))
                    .count()
                    == 3
        })
        .await;
        driver.abort();
        let errors: Vec<String> = state.errors.lock().map_or_else(
            |_| Vec::new(),
            |errors| errors.iter().map(|failure| failure.text.clone()).collect(),
        );
        assert!(errors.is_empty(), "every turn succeeded: {errors:?}");
        let bodies: Vec<String> = server
            .bodies()
            .into_iter()
            .filter(|body| body.contains("\"messages\""))
            .collect();
        assert_eq!(
            bodies.len(),
            3,
            "the prompt, the skill turn, the correction"
        );
        assert!(
            bodies[1].contains("Fill the form."),
            "the skill turn ran between the prompt and its correction: {}",
            bodies[1]
        );
        assert!(
            bodies[2].contains("Fill the form."),
            "the correction for the prompt before the skill turn rewinds as an ordinary turn — \
             the instructions it does not name stay in the conversation: {}",
            bodies[2]
        );
    }

    #[tokio::test]
    async fn a_failed_skill_render_leaves_the_correction_boundary_standing() {
        let server = SseServer::start_timed(vec![
            (sse_text_turn("alpha-answer"), std::time::Duration::ZERO),
            (sse_text_turn("beta-answer"), std::time::Duration::ZERO),
        ])
        .await;
        let dir = tempfile::tempdir().expect("workdir");
        let mut config = sse_config(server.port);
        config.api.context_window = Some(200_000);
        let runner = dch_loop::Runner::builder(&config, dir.path())
            .build()
            .await
            .expect("offline runner construction");
        let (_, state) = TuiObserverState::new().into_observer();
        let (tx, rx) = mpsc::unbounded_channel();
        let claim = queue_prompt(&state, &tx, "first");
        tx.send(Submission::Command {
            command: SessionCommand::LoadSkill {
                name: "nope".to_owned(),
                args: None,
            },
        })
        .expect("driver channel open");
        correct_prompt(&tx, claim, "first rewritten");
        drop(tx);

        let driver = spawn_driver(runner, rx, state.clone(), shutdown_flag(false));
        wait_until(|| {
            claimed(&state).len() == 2
                && server
                    .bodies()
                    .iter()
                    .filter(|body| body.contains("\"messages\""))
                    .count()
                    == 2
        })
        .await;
        driver.abort();
        let bodies: Vec<String> = server
            .bodies()
            .into_iter()
            .filter(|body| body.contains("\"messages\""))
            .collect();
        assert_eq!(
            bodies.len(),
            2,
            "the prompt, then the correction — no turn for the refusal"
        );
        assert!(
            bodies[1].contains("first rewritten") && !bodies[1].contains("alpha-answer"),
            "a refused /skill renders nothing and retires nothing: the correction still rewinds the \
             prompt it names, as it would have without the invocation: {}",
            bodies[1]
        );
    }

    #[tokio::test]
    async fn a_run_ending_with_a_clean_plan_gets_no_nudge() {
        // The nudge exists for the filing-and-forgetting shape, not as
        // a tax on every run: a list the run closed — or a session
        // that never planned at all — costs nothing. The echo trail
        // proves the negative: no reminder text ever reaches the
        // transcript.
        let clean_script = vec![
            sse_tool_call_turn(
                "TodoWrite",
                &serde_json::json!({
                    "todos": [{"id": "only", "subject": "the work",
                               "status": "completed"}]
                }),
            ),
            sse_text_turn("all done"),
        ];
        let server =
            SseServer::start_with_delay(clean_script, std::time::Duration::from_millis(50)).await;
        let dir = tempfile::tempdir().expect("temp workdir");
        let mut config = sse_config(server.port);
        config.api.context_window = Some(200_000);
        let (_, state) = TuiObserverState::new().into_observer();
        let runner = with_nudge(dch_loop::Runner::builder(&config, dir.path()), &state)
            .build()
            .await
            .expect("offline runner construction");
        let (tx, rx) = mpsc::unbounded_channel();
        queue_prompt(&state, &tx, "do the thing");
        drop(tx);

        let driver = spawn_driver(runner, rx, state.clone(), shutdown_flag(false));
        let _ = tokio::time::timeout(std::time::Duration::from_secs(15), driver).await;

        let echoes = claimed(&state);
        assert!(
            !echoes.iter().any(|text| text.contains("reminder:")),
            "a clean plan nudges nothing: {echoes:?}"
        );
        assert_eq!(
            server.request_count(),
            2,
            "the tool-call turn and the speak turn — no third request, \
             because there was nothing to remind about"
        );
    }

    #[tokio::test]
    async fn a_run_stamps_its_start_and_clears_the_stamp_at_rest() {
        // The live elapsed line is only as honest as the stamp it
        // reads: the stamp rises beside the running flag at the
        // claim, stands for the run's whole flight — the nudge
        // included, which rides the same window — and returns to
        // zero with the flag, so nothing ticks between turns.
        let server = SseServer::start_with_delay(
            vec![sse_text_turn("the answer")],
            std::time::Duration::from_secs(30),
        )
        .await;
        let dir = tempfile::tempdir().expect("temp workdir");
        let mut config = sse_config(server.port);
        config.api.context_window = Some(200_000);
        let runner = dch_loop::Runner::builder(&config, dir.path())
            .build()
            .await
            .expect("offline runner construction");
        let cancel = runner.cancel_signal();
        let (_, state) = TuiObserverState::new().into_observer();
        let (tx, rx) = mpsc::unbounded_channel();
        let id = queue_prompt(&state, &tx, "a prompt");
        let down = shutdown_flag(false);
        let driver = spawn_driver(runner, rx, state.clone(), Arc::clone(&down));
        for _ in 0..1800 {
            if state.live_claim.load(Ordering::SeqCst) == id {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        assert!(
            state.run_started_ms.load(Ordering::SeqCst) != 0,
            "the stamp stands while the run is in flight"
        );
        assert!(
            state.agent_running.load(Ordering::SeqCst),
            "the flag stands beside it"
        );
        // The exit path clears both together.
        down.store(true, Ordering::SeqCst);
        cancel.cancel();
        let _ = tokio::time::timeout(std::time::Duration::from_secs(15), driver).await;
        assert_eq!(
            state.run_started_ms.load(Ordering::SeqCst),
            0,
            "the stamp returns to zero with the flag"
        );
    }

    #[tokio::test]
    async fn an_exit_stopping_the_followup_leaves_the_stopped_run_record() {
        // The reminder turn joins the run it nudges, so the exit's
        // cancel stops one flight, not two: the whole run resolves
        // cancelled and settles exactly as any stopped run settles —
        // one record row, the claimed prompt waiting again — with no
        // second settle to double the row or spend another request.
        let script = vec![
            (
                sse_tool_call_turn(
                    "TodoWrite",
                    &serde_json::json!({
                        "todos": [{"id": "only", "subject": "the work",
                                   "status": "pending"}]
                    }),
                ),
                std::time::Duration::ZERO,
            ),
            (sse_text_turn("working on it"), std::time::Duration::ZERO),
            (
                sse_text_turn("noted, but not closing it"),
                std::time::Duration::from_secs(30),
            ),
        ];
        let server = SseServer::start_timed(script).await;
        let dir = tempfile::tempdir().expect("temp workdir");
        let mut config = sse_config(server.port);
        config.api.context_window = Some(200_000);
        let (_, state) = TuiObserverState::new().into_observer();
        let runner = with_nudge(dch_loop::Runner::builder(&config, dir.path()), &state)
            .build()
            .await
            .expect("offline runner construction");
        let cancel = runner.cancel_signal();
        let (tx, rx) = mpsc::unbounded_channel();
        queue_prompt(&state, &tx, "the prompt");
        let down = shutdown_flag(false);
        let driver = spawn_driver(runner, rx, state.clone(), Arc::clone(&down));
        for _ in 0..1800 {
            if server.request_count() >= 3 {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        assert!(
            server.request_count() >= 3,
            "the follow-up's request must be in flight before the exit lands"
        );
        down.store(true, Ordering::SeqCst);
        cancel.cancel();
        let _ = tokio::time::timeout(std::time::Duration::from_secs(15), driver).await;
        let errors = state
            .errors
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        assert_eq!(
            errors.len(),
            1,
            "one stop, one record row — the joined follow-up adds no second \
             settle: {errors:?}"
        );
        drop(errors);
        assert!(
            queued_prompts(&state)
                .iter()
                .any(|(_, text)| text == "the prompt"),
            "the stopped run's prompt waits again — the run never landed as a \
             whole: {:?}",
            queued_prompts(&state)
        );
    }

    #[tokio::test]
    async fn a_flag_raised_mid_run_declines_the_followup_without_a_cancel() {
        // The window the cancel-path twin cannot reach: the quit
        // ladder raises the shutdown flag, and only later — after the
        // session snapshot and the settle — does its cancel reach the
        // engine. In between, the run can end clean with the plan
        // undone, and the engine offers the reminder; the nudge's
        // leave-to-extend answers from the same flag the ladder
        // raised, so the offer dies unspent — no third request, no
        // echo row for a turn the exit was already abandoning.
        let script = vec![
            (
                sse_tool_call_turn(
                    "TodoWrite",
                    &serde_json::json!({
                        "todos": [{"id": "t1", "subject": "close the list",
                                   "status": "pending"}]
                    }),
                ),
                std::time::Duration::ZERO,
            ),
            (
                sse_text_turn("the answer that landed"),
                std::time::Duration::from_millis(300),
            ),
        ];
        let server = SseServer::start_timed(script).await;
        let dir = tempfile::tempdir().expect("temp workdir");
        let mut config = sse_config(server.port);
        config.api.context_window = Some(200_000);
        let (_, state) = TuiObserverState::new().into_observer();
        let gate = Arc::new(AtomicBool::new(false));
        let runner = with_gated_nudge(
            dch_loop::Runner::builder(&config, dir.path()),
            &state,
            Arc::clone(&gate),
        )
        .build()
        .await
        .expect("offline runner construction");
        let (tx, rx) = mpsc::unbounded_channel();
        queue_prompt(&state, &tx, "the prompt that ran");
        drop(tx);
        let driver = spawn_driver(runner, rx, state.clone(), shutdown_flag(false));
        for _ in 0..1800 {
            if server.request_count() >= 1 {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        assert!(
            server.request_count() >= 1,
            "the run's first turn must be in flight before the flag rises"
        );
        gate.store(true, Ordering::SeqCst);
        let _ = tokio::time::timeout(std::time::Duration::from_secs(15), driver).await;
        assert_eq!(
            server.request_count(),
            2,
            "the run's own two turns and no reminder — the raised flag \
             declined the offer before any request was spent"
        );
        assert!(
            claimed(&state)
                .iter()
                .all(|sent| !sent.contains("reminder:")),
            "no reminder row lands for a turn the exit was abandoning: {:?}",
            claimed(&state)
        );
    }

    #[tokio::test]
    async fn an_exit_cancelled_run_is_never_offered_its_followup() {
        // The engine offers the follow-up only on a clean end, so the
        // exit's own shape — the flag up, the cancel fired — never
        // reaches the offer: the run resolves cancelled and the
        // reminder turn is not injected, whatever the plan still
        // holds. The follow-up joins runs that land; it does not
        // chase runs that die.
        let script = vec![
            (
                sse_tool_call_turn(
                    "TodoWrite",
                    &serde_json::json!({
                        "todos": [{"id": "t1", "subject": "close the list",
                                   "status": "pending"}]
                    }),
                ),
                std::time::Duration::from_millis(300),
            ),
            (
                sse_text_turn("the answer that landed"),
                std::time::Duration::ZERO,
            ),
        ];
        let server = SseServer::start_timed(script).await;
        let dir = tempfile::tempdir().expect("temp workdir");
        let mut config = sse_config(server.port);
        config.api.context_window = Some(200_000);
        let (_, state) = TuiObserverState::new().into_observer();
        let runner = with_nudge(dch_loop::Runner::builder(&config, dir.path()), &state)
            .build()
            .await
            .expect("offline runner construction");
        let cancel = runner.cancel_signal();
        let (tx, rx) = mpsc::unbounded_channel();
        queue_prompt(&state, &tx, "the prompt that ran");
        drop(tx);
        let down = shutdown_flag(false);
        let driver = spawn_driver(runner, rx, state.clone(), Arc::clone(&down));
        for _ in 0..1800 {
            if server.request_count() >= 1 {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        assert!(
            server.request_count() >= 1,
            "the run's first turn must be in flight before the exit lands"
        );
        down.store(true, Ordering::SeqCst);
        cancel.cancel();
        let _ = tokio::time::timeout(std::time::Duration::from_secs(15), driver).await;
        assert_eq!(
            server.request_count(),
            1,
            "the run's first turn was in flight and the follow-up was never \
             offered to a dying run"
        );
        assert!(
            claimed(&state)
                .iter()
                .all(|sent| !sent.contains("reminder:")),
            "no reminder text is sent — the offer never happened: {:?}",
            claimed(&state)
        );
    }

    #[tokio::test]
    async fn quitting_mid_run_hands_the_prompt_back_to_the_queue() {
        // The exit's cancel must not eat the prompt it stops: the
        // run is killed by the shutdown, the turn never landed, and
        // the words go back into the queue the session dies holding.
        // That queue is process state — the durable record is the
        // claim row already in the transcript, and a resume reads a
        // recorded stop as deliberate: the words are not lost, and
        // they are not re-run either.
        let server = SseServer::start_with_delay(
            vec![sse_text_turn("never lands")],
            std::time::Duration::from_secs(30),
        )
        .await;
        let dir = tempfile::tempdir().expect("temp workdir");
        let mut config = sse_config(server.port);
        config.api.context_window = Some(200_000);
        let runner = dch_loop::Runner::builder(&config, dir.path())
            .build()
            .await
            .expect("offline runner construction");
        let cancel = runner.cancel_signal();
        let (_, state) = TuiObserverState::new().into_observer();
        let (tx, rx) = mpsc::unbounded_channel();
        queue_prompt(&state, &tx, "the prompt in flight");
        let down = shutdown_flag(false);
        let driver = spawn_driver(runner, rx, state.clone(), Arc::clone(&down));
        for _ in 0..1800 {
            if state.live_claim.load(Ordering::SeqCst) != u64::MAX {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        // The exit sequence exactly as run_tui performs it: the
        // shutdown flag, then the cancel, then the driver's settle.
        down.store(true, Ordering::SeqCst);
        cancel.cancel();
        let _ = tokio::time::timeout(std::time::Duration::from_secs(15), driver).await;
        let queued = queued_prompts(&state);
        assert!(
            queued
                .iter()
                .any(|(_, text)| text == "the prompt in flight"),
            "the stopped run's prompt waits again in the dying queue — its claim \
             row is the record: {queued:?}"
        );
        let errors = state
            .errors
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        assert!(
            errors
                .iter()
                .any(|row| row.text == loopctl::error::LoopError::Cancelled.to_string()),
            "the exit's stop lands as the same cancelled record an \
             in-app cancel leaves: {errors:?}"
        );
        assert!(
            state
                .machine_history
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .is_some(),
            "the exit's settle publishes the machine half — the \
             turn-end hook that persists the record fires on it"
        );
    }

    #[tokio::test]
    async fn a_run_ending_with_undone_todos_gets_exactly_one_nudge() {
        // The filing-and-forgetting shape the tool contract forbids
        // but a model mid-flow still falls into: a run that lands
        // with work left on its own plan receives exactly one
        // follow-up reminding it to close the list. The nudge's echo
        // rides the steered flag — a transcript row for honesty, but
        // not a plan boundary — and the nudged run's own list is
        // final: whatever it says, the driver moves on.
        let todo_script = vec![
            // turn 1: file the plan (1 pending), then speak
            sse_tool_call_turn(
                "TodoWrite",
                &serde_json::json!({
                    "todos": [{"id": "only", "subject": "the work",
                               "status": "pending"}]
                }),
            ),
            sse_text_turn("working on it"),
            // turn 2 (the nudge's reply): speak without touching the
            // list — the nudge had its chance and the driver moves on
            sse_text_turn("noted, but not closing it"),
        ];
        let server =
            SseServer::start_with_delay(todo_script, std::time::Duration::from_millis(50)).await;
        let dir = tempfile::tempdir().expect("temp workdir");
        let mut config = sse_config(server.port);
        config.api.context_window = Some(200_000);
        let (_, state) = TuiObserverState::new().into_observer();
        let runner = with_nudge(dch_loop::Runner::builder(&config, dir.path()), &state)
            .build()
            .await
            .expect("offline runner construction");
        let (tx, rx) = mpsc::unbounded_channel();
        queue_prompt(&state, &tx, "do the thing");
        drop(tx);

        let driver = spawn_driver(runner, rx, state.clone(), shutdown_flag(false));
        // Wait for the driver to drain: the run, reminder turn included,
        // completes against its canned turns.
        let _ = tokio::time::timeout(std::time::Duration::from_secs(15), driver).await;

        assert_eq!(
            server.request_count(),
            3,
            "the prompt's run took two requests (the tool-call turn, \
             then the speak turn) and the nudge one more — and only \
             one more: the nudged run left the list as it was and the \
             driver moved on"
        );
        // The nudge's echo is the display's record — held at the edge
        // until a boundary reads it, and flagged as not a plan
        // boundary when it lands.
        let echoes = claimed(&state);
        assert!(
            echoes.iter().any(|text| text.contains("reminder: 1 todo")),
            "the nudge's wording is the display's record: {echoes:?}"
        );
        // The nudge's echo rode the steered flag, so the display's
        // plan survived it — the Graduation::Sent drain clears the
        // plan only on unsteered echoes, and this test's state never
        // saw one after the prompt's own claim.
    }

    #[tokio::test]
    async fn a_claims_retirement_reaches_the_display_while_its_run_is_in_flight() {
        // The bridge the claim-edge publication owes: the runner drops
        // never-started entries at its second claim, the sink the
        // session registers hands the batch to the shared state the
        // same moment, and the frame's wake fires beside it — all while
        // the run that claimed them is still waiting on its held
        // provider answer. A publication that waited for the run to
        // resolve would leave the plan showing retired rows, and an
        // unwoken frame would show them a blink late besides.
        let server = SseServer::start_timed(vec![
            (
                sse_text_turn("first answered"),
                std::time::Duration::from_millis(50),
            ),
            (
                sse_text_turn("held answer"),
                std::time::Duration::from_secs(30),
            ),
        ])
        .await;
        let dir = tempfile::tempdir().expect("temp workdir");
        let mut config = sse_config(server.port);
        config.api.context_window = Some(200_000);
        let (_, state) = TuiObserverState::new().into_observer();
        let runner = dch_loop::Runner::builder(&config, dir.path())
            .with_retirement_sink(retirement_publisher(&state))
            .build()
            .await
            .expect("offline runner construction");
        {
            let mut store = runner.context().todos.lock().expect("todos lock");
            store.push(dch_tools::TodoEntry {
                id: "idea".to_string(),
                subject: "the filed idea".to_string(),
                description: String::new(),
                status: dch_tools::TodoStatus::Pending,
                active_form: None,
            });
        }
        let (tx, rx) = mpsc::unbounded_channel();
        queue_prompt(&state, &tx, "first");
        let driver = spawn_driver(runner, rx, state.clone(), shutdown_flag(false));
        // The spared first claim settles before the wake under test
        // registers: one request made and no live claim left means the
        // first run is done, so the listener can only fire on the
        // second claim's own publication.
        let mut first_settled = false;
        for _ in 0..3600 {
            if server.request_count() == 1 && state.live_claim.load(Ordering::SeqCst) == u64::MAX {
                first_settled = true;
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        assert!(first_settled, "the first prompt's run settles first");
        let wake = state.render_notify.listen();
        queue_prompt(&state, &tx, "second");
        let mut published = false;
        for _ in 0..3600 {
            // The lock is scoped to the read: the runtime is
            // single-threaded here, and a guard held across the sleep
            // below would wedge the sink's publication against it.
            let batch_landed = {
                let retired = state
                    .retired_plan_entries
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                retired.len() == 1
                    && retired.first().is_some_and(|entry| {
                        entry.id == "idea"
                            && entry.subject == "the filed idea"
                            && entry.generation == 1
                    })
            };
            if batch_landed {
                published = true;
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        assert!(
            published,
            "the second claim's retirement is already in the display's buffer \
             while its run is still in flight"
        );
        assert!(
            !driver.is_finished(),
            "the run the claim precedes has not resolved — the publication \
             did not wait for it"
        );
        assert!(
            tokio::time::timeout(std::time::Duration::from_secs(1), wake)
                .await
                .is_ok(),
            "the publication wakes the frame beside it"
        );
        drop(tx);
        driver.abort();
    }

    #[tokio::test]
    async fn the_driver_names_its_live_claim_while_the_turn_runs() {
        // The mirror the display's stale-edit guard reads: a claim
        // names the turn it took, and the landing clears the name back
        // to nothing. Held behind the delay, the turn is provably
        // mid-request when the mirror is read, so the pin observes the
        // name while the run is live — the only state in which a
        // correction may raise a cancel against it.
        let server = SseServer::start_with_delay(
            vec![sse_text_turn("slow answer")],
            std::time::Duration::from_secs(30),
        )
        .await;
        let dir = tempfile::tempdir().expect("temp workdir");
        let runner = dch_loop::Runner::builder(&sse_config(server.port), dir.path())
            .build()
            .await
            .expect("offline runner construction");
        let cancel = runner.cancel_signal();
        let (_, state) = TuiObserverState::new().into_observer();
        let (tx, rx) = mpsc::unbounded_channel();
        let id = queue_prompt(&state, &tx, "slow");
        drop(tx);

        let driver = spawn_driver(runner, rx, state.clone(), shutdown_flag(false));
        let mut named = false;
        for _ in 0..1800 {
            if state.live_claim.load(Ordering::SeqCst) == id {
                named = true;
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        assert!(
            named,
            "the claim names the turn it took while that turn runs"
        );
        cancel.cancel();
        let mut cleared = false;
        for _ in 0..1800 {
            if state.live_claim.load(Ordering::SeqCst) == u64::MAX {
                cleared = true;
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        assert!(
            cleared,
            "the landing clears the mirror — no correction can name a \
             finished turn as the one in flight"
        );
        let _ = driver.await;
    }

    #[tokio::test]
    async fn a_resumed_untitled_session_names_from_the_restored_first_prompt() {
        // A resumed session whose naming never answered owes a retry,
        // and the retry must coin from the conversation's opening ask
        // — the restored history's first user message — not from the
        // follow-up that armed it. The run itself rides the claimed
        // prompt; only the naming side-call carries the old one.
        let server = SseServer::start_with_naming_delay(
            vec![(sse_text_turn("the tides answer"), std::time::Duration::ZERO)],
            std::time::Duration::ZERO,
        )
        .await;
        let workdir = tempfile::tempdir().expect("workdir tempdir");
        let mut config = sse_config(server.port);
        config.api.context_window = Some(200_000);
        let runner = dch_loop::Runner::builder(&config, workdir.path())
            .with_history(vec![
                loopctl::message::Message::user("map the coastline roads"),
                loopctl::message::Message::assistant("the coast is mapped"),
            ])
            .build()
            .await
            .expect("runner over the restored history");
        let sessions = tempfile::tempdir().expect("sessions tempdir");
        let root = sessions.keep();
        let saver = Arc::new(crate::session::SessionSaver::with_base_dir(
            uuid::Uuid::new_v4(),
            "test-model".to_string(),
            root.clone(),
        ));
        let (transcript, _worker) = TranscriptWorker::spawn(saver);
        let (_, state) = TuiObserverState::new().into_observer();
        let (tx, rx) = mpsc::unbounded_channel();
        let (session_tx, _session_rx) = mpsc::unbounded_channel();
        let driver = tokio::spawn(Box::pin(run_driver_loop(
            runner,
            rx,
            DriverContext {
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
            },
            transcript.clone(),
            session_tx,
            Vec::new(),
        )));
        queue_prompt(&state, &tx, "now chart the tides");
        for _ in 0..1800 {
            if transcript.has_title() && server.request_count() >= 1 {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        assert!(
            transcript.has_title(),
            "the retry's answer lands on the session it armed for"
        );
        assert!(
            server.request_count() >= 1,
            "the claimed prompt's turn reached the provider"
        );
        let naming = server.naming_bodies();
        assert_eq!(
            naming.len(),
            1,
            "the untitled resume fires exactly one naming call"
        );
        let naming_body = naming.first().expect("the one naming request");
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
        drop(tx);
        let _ = driver.await;
    }

    #[tokio::test]
    async fn a_restarted_session_names_from_the_recorded_subject_not_the_preload() {
        // The TUI half of the resumed-subject record: a session whose
        // first run carried `--skill bulk` saved its task-only subject
        // beside the title, and a restart without the flag resumes it
        // untitled. The naming retry coins from the recorded subject, not
        // from the saved opening turn the history still carries with the
        // skill body at its head.
        let server = SseServer::start_timed(vec![(
            sse_text_turn("the answer"),
            std::time::Duration::ZERO,
        )])
        .await;
        let workdir = tempfile::tempdir().expect("workdir tempdir");
        let mut config = sse_config(server.port);
        config.api.context_window = Some(200_000);
        let runner = dch_loop::Runner::builder(&config, workdir.path())
            .with_history(vec![
                loopctl::message::Message::user(
                    "<skill_content name=\"bulk\">\nSKILLBODY SKILLBODY\n</skill_content>\n\nfill the tax form",
                ),
                loopctl::message::Message::assistant("the form is filled"),
            ])
            .build()
            .await
            .expect("runner over the restored history");
        let sessions = tempfile::tempdir().expect("sessions tempdir");
        let root = sessions.keep();
        let saver = Arc::new(
            crate::session::SessionSaver::with_base_dir(
                uuid::Uuid::new_v4(),
                "test-model".to_string(),
                root.clone(),
            )
            .with_naming_subject(Some("fill the tax form".to_string())),
        );
        let (transcript, _worker) = TranscriptWorker::spawn(saver);
        let (_, state) = TuiObserverState::new().into_observer();
        let (tx, rx) = mpsc::unbounded_channel();
        let (session_tx, _session_rx) = mpsc::unbounded_channel();
        let driver = tokio::spawn(Box::pin(run_driver_loop(
            runner,
            rx,
            DriverContext {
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
            },
            transcript.clone(),
            session_tx,
            Vec::new(),
        )));
        queue_prompt(&state, &tx, "and the receipts too");
        for _ in 0..1800 {
            if transcript.has_title() && server.request_count() >= 1 {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        assert!(
            transcript.has_title(),
            "the retry's answer lands on the session it armed for"
        );
        let naming = server.naming_bodies();
        assert_eq!(
            naming.len(),
            1,
            "the untitled restarted session fires exactly one naming call"
        );
        let naming_body = naming.first().expect("the one naming request");
        assert!(
            naming_body.contains("fill the tax form"),
            "the naming call coins from the recorded subject: {naming_body}"
        );
        assert!(
            !naming_body.contains("SKILLBODY"),
            "the saved skill body stays out of the naming retry: {naming_body}"
        );
        drop(tx);
        let _ = driver.await;
    }

    #[tokio::test]
    async fn a_cancel_the_correction_flag_does_not_name_keeps_its_error_row() {
        // The state the display's guard cannot exclude by timing
        // alone: its stand-down loses the race, and a correction's
        // flag is still standing when a cancelled run settles —
        // while that run's own claim names someone else. The settle
        // matches ids instead of trusting the race, so the stopped
        // turn keeps its row and the buffered correction runs on as
        // a turn of its own behind it.
        let server = SseServer::start_timed(vec![
            (sse_text_turn("held"), std::time::Duration::from_secs(2)),
            (
                sse_text_turn("replacement answered"),
                std::time::Duration::ZERO,
            ),
        ])
        .await;
        let dir = tempfile::tempdir().expect("temp workdir");
        let mut config = sse_config(server.port);
        config.api.context_window = Some(200_000);
        let runner = dch_loop::Runner::builder(&config, dir.path())
            .build()
            .await
            .expect("offline runner construction");
        let cancel = runner.cancel_signal();
        let (_, state) = TuiObserverState::new().into_observer();
        let (tx, rx) = mpsc::unbounded_channel();
        let id = queue_prompt(&state, &tx, "the running prompt");
        let driver = spawn_driver(runner, rx, state.clone(), shutdown_flag(false));
        let mut live = false;
        for _ in 0..1800 {
            if state.live_claim.load(Ordering::SeqCst) == id {
                live = true;
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        assert!(live, "the prompt's turn is provably in flight");
        // The raced state, raised directly: a flag naming a turn
        // other than the one running, with that other correction
        // already buffered ahead of the cancel — the order the
        // display's commit path uses.
        state.correction_cancel.store(id + 100, Ordering::SeqCst);
        tx.send(Submission::Correct {
            id: id + 100,
            text: "the unrelated replacement".into(),
        })
        .expect("channel open");
        cancel.cancel();
        let mut reported = false;
        for _ in 0..1800 {
            if state
                .errors
                .lock()
                .expect("errors lock")
                .iter()
                .any(|row| row.text == loopctl::error::LoopError::Cancelled.to_string())
            {
                reported = true;
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        assert!(
            reported,
            "a flag naming another run cannot hush this cancel: the \
             stopped turn posts its own error row"
        );
        // The correction was not spent silently: it is claimed as
        // its own turn behind the row, unrewound (its id names no
        // claim), and its echo is the turn's own record. The claim
        // and echo are the driver's contract; the engine's wire send
        // for a turn started immediately after a cancel is its own
        // reset race, not this settle's, so the pin reads the echo.
        let mut echoed = false;
        for _ in 0..1800 {
            if claimed(&state)
                .iter()
                .any(|sent| sent == "the unrelated replacement")
            {
                echoed = true;
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        assert!(
            echoed,
            "the buffered correction is claimed and echoed as its own \
             turn: claimed {:?}",
            claimed(&state)
        );
        drop(tx);
        driver.await.expect("driver settles cleanly");
        assert!(
            state
                .errors
                .lock()
                .expect("errors lock")
                .iter()
                .any(|row| row.text == loopctl::error::LoopError::Cancelled.to_string()),
            "the stopped turn's row stands — no hushing for a foreign flag"
        );
    }

    #[tokio::test]
    async fn a_cancel_under_a_foreign_flag_keeps_its_error_row() {
        // The residual sliver the guard's stand-down leaves: the flag
        // still names an older turn when the cancel it raised stops a
        // run claimed under a newer id. Silence belongs only to the
        // run the flag names, so this settle posts its own error row —
        // the documented guarantee, held by comparing ids rather than
        // by trusting the two atomics' order.
        // The foreign prompt completes at once; the live prompt's
        // answer is held, so the cancel lands on the live run while
        // the flag names the finished one.
        let server = SseServer::start_timed(vec![
            (
                sse_text_turn("the older prompt's answer"),
                std::time::Duration::ZERO,
            ),
            (
                sse_text_turn("the answer that never lands"),
                std::time::Duration::from_secs(30),
            ),
        ])
        .await;
        let dir = tempfile::tempdir().expect("temp workdir");
        let mut config = sse_config(server.port);
        // A pinned window keeps the discovery probes off the script:
        // every canned response belongs to a turn.
        config.api.context_window = Some(200_000);
        let runner = dch_loop::Runner::builder(&config, dir.path())
            .build()
            .await
            .expect("offline runner construction");
        let cancel = runner.cancel_signal();
        let (_, state) = TuiObserverState::new().into_observer();
        let (tx, rx) = mpsc::unbounded_channel();
        // A foreign id no live claim ever held: an older turn's
        // correction, buffered the way the display buffers it.
        let foreign = queue_prompt(&state, &tx, "an older prompt's wording");
        let live = queue_prompt(&state, &tx, "the claim in flight");
        let _ = foreign;
        let driver = spawn_driver(runner, rx, state.clone(), shutdown_flag(false));
        for _ in 0..1800 {
            if state.live_claim.load(Ordering::SeqCst) == live {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        assert_eq!(
            state.live_claim.load(Ordering::SeqCst),
            live,
            "the run under test is the live claim before the cancel lands"
        );
        tx.send(Submission::Correct {
            id: foreign,
            text: "an older correction".to_string(),
        })
        .expect("the stale correction sends");
        state.correction_cancel.store(foreign, Ordering::SeqCst);
        cancel.cancel();

        let mut row_appeared = false;
        for _ in 0..1800 {
            if state
                .errors
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .iter()
                .any(|row| row.text == loopctl::error::LoopError::Cancelled.to_string())
            {
                row_appeared = true;
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        assert!(
            row_appeared,
            "a cancel whose flag names another turn is an error to report — \
             the wrongly cancelled run posts its own row"
        );
        drop(tx);
        driver.abort();
    }

    #[tokio::test]
    async fn a_nudge_cancel_under_a_foreign_flag_keeps_its_error_row() {
        // The nudge's settle answers to the same id rule: mid-nudge
        // the claim the correction answers is still the prompt's own,
        // so a flag left standing for some other turn cannot hush the
        // nudge's cancel — its row stands, exactly as the turn's own
        // settle would post it.
        // The foreign prompt completes at once; the live prompt files
        // the plan and lands, and its nudge — the request held — is
        // the run the stale flag's cancel stops.
        let script = vec![
            (
                sse_text_turn("the older prompt's answer"),
                std::time::Duration::ZERO,
            ),
            (
                sse_tool_call_turn(
                    "TodoWrite",
                    &serde_json::json!({
                        "todos": [{"id": "only", "subject": "the work",
                                   "status": "pending"}]
                    }),
                ),
                std::time::Duration::ZERO,
            ),
            (sse_text_turn("working on it"), std::time::Duration::ZERO),
            (
                sse_text_turn("noted, but not closing it"),
                std::time::Duration::from_secs(30),
            ),
        ];
        let server = SseServer::start_timed(script).await;
        let dir = tempfile::tempdir().expect("temp workdir");
        let mut config = sse_config(server.port);
        config.api.context_window = Some(200_000);
        let (_, state) = TuiObserverState::new().into_observer();
        let runner = with_nudge(dch_loop::Runner::builder(&config, dir.path()), &state)
            .build()
            .await
            .expect("offline runner construction");
        let cancel = runner.cancel_signal();
        let (tx, rx) = mpsc::unbounded_channel();
        let foreign = queue_prompt(&state, &tx, "an older prompt's wording");
        // The live prompt files the plan; its id rides last_claim
        // through the nudge without the test naming it.
        queue_prompt(&state, &tx, "the claim in flight");
        let driver = spawn_driver(runner, rx, state.clone(), shutdown_flag(false));
        for _ in 0..1800 {
            if server.request_count() >= 4 {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        assert!(
            server.request_count() >= 4,
            "the nudge's request must be in flight before the cancel lands"
        );
        tx.send(Submission::Correct {
            id: foreign,
            text: "an older correction".to_string(),
        })
        .expect("the stale correction sends");
        state.correction_cancel.store(foreign, Ordering::SeqCst);
        cancel.cancel();

        let mut row_appeared = false;
        for _ in 0..1800 {
            if state
                .errors
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .iter()
                .any(|row| row.text == loopctl::error::LoopError::Cancelled.to_string())
            {
                row_appeared = true;
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        assert!(
            row_appeared,
            "the nudge's settle answers to the same id rule — a foreign \
             flag cannot hush its cancel row"
        );
        drop(tx);
        driver.abort();
    }

    #[tokio::test]
    async fn a_failed_run_still_runs_prompts_queued_behind_it() {
        let runner = unreachable_runner().await;
        let (_, state) = TuiObserverState::new().into_observer();
        let (tx, rx) = mpsc::unbounded_channel();
        queue_prompt(&state, &tx, "first");
        queue_prompt(&state, &tx, "second");
        drop(tx);

        tokio::time::timeout(
            std::time::Duration::from_secs(30),
            drive_submissions(
                runner,
                rx,
                state.clone(),
                shutdown_flag(false),
                parked_transcript(),
            ),
        )
        .await
        .expect("two refused runs settle without hanging");

        {
            let errors = state.errors.lock().unwrap();
            assert_eq!(
                errors.len(),
                2,
                "a failed — not cancelled — run admits the submission queued behind it"
            );
        }
        assert!(
            queued_prompts(&state).is_empty(),
            "both prompts are claimed"
        );
    }

    #[tokio::test]
    async fn a_stale_cancel_trip_does_not_eat_the_next_submission() {
        let runner = unreachable_runner().await;
        let cancel = runner.cancel_signal();
        let (_, state) = TuiObserverState::new().into_observer();
        let (tx, rx) = mpsc::unbounded_channel();

        // Trip the signal while nothing is running — the shape of a
        // cancel pressed just as a run was ending. The pre-run reset
        // must clear it, or the next submission dies instantly.
        cancel.cancel();
        queue_prompt(&state, &tx, "still runs");
        drop(tx);

        tokio::time::timeout(
            std::time::Duration::from_secs(30),
            drive_submissions(
                runner,
                rx,
                state.clone(),
                shutdown_flag(false),
                parked_transcript(),
            ),
        )
        .await
        .expect("the run settles without hanging");

        {
            let errors = state.errors.lock().unwrap();
            assert_eq!(
                errors.len(),
                1,
                "the submission runs rather than being eaten by the stale trip"
            );
            assert_ne!(
                errors.first().map(|failure| failure.text.as_str()),
                Some(loopctl::error::LoopError::Cancelled.to_string().as_str()),
                "the run must reach its provider failure, not die on a \
                 cancel nobody pressed for it"
            );
        }
    }

    #[tokio::test]
    async fn a_stale_trip_on_the_swapped_signal_does_not_eat_the_rebuilt_run() {
        // The rebuild half of the stale-trip rule: /model swaps the
        // shared signal cell, and the driver's pre-run re-arm must
        // read that swapped cell — resetting only a launch-captured
        // signal would leave the trip standing on the rebuilt runner,
        // whose first turn then dies on a cancel nobody pressed.
        let runner = unreachable_runner().await;
        let (_, state) = TuiObserverState::new().into_observer();
        let (tx, rx) = mpsc::unbounded_channel();
        let mut context = unreachable_config();
        context.models = vec![dch_config::ModelProfile {
            model: "rebuilt-model".to_string(),
            ..dch_config::ModelProfile::default()
        }];
        let (session_tx, mut session_rx) = mpsc::unbounded_channel();
        tx.send(Submission::Command {
            command: SessionCommand::Model {
                name: "rebuilt-model".to_string(),
            },
        })
        .expect("driver channel open");
        let driver = tokio::spawn(Box::pin(run_driver_loop(
            runner,
            rx,
            DriverContext {
                settled_mode: context.runner.permission_mode,
                config: context,
                defaults: Arc::new(unreachable_config()),
                defaults_hash: None,
                overlay: dch_config::SessionOverlay::new(),
                flags: Arc::new(dch_config::SessionOverlay::new()),
                workdir: std::path::PathBuf::from("."),
                sessions_root: crate::session::sessions_dir(),
                state: state.clone(),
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
        // The rebuild's verdict says the swap already happened — the
        // cell now holds the rebuilt runner's own signal.
        let update = crate::tui::test_support::next_update(&mut session_rx).await;
        let verdict = match update {
            SessionUpdate::Notice { .. } => {
                crate::tui::test_support::next_update(&mut session_rx).await
            }
            verdict => verdict,
        };
        assert_eq!(
            verdict,
            SessionUpdate::ModelName {
                name: "rebuilt-model".to_string(),
                overlay: {
                    let mut overlay = dch_config::SessionOverlay::new();
                    overlay.set(
                        "api.model",
                        toml::Value::String("rebuilt-model".to_string()),
                    );
                    overlay
                },
            },
            "the switch landed on the rebuilt runner before the trip"
        );
        // Trip the swapped signal while nothing runs — the shape of a
        // cancel pressed just as a run was ending.
        state.cancel_signal.lock().unwrap().cancel();
        queue_prompt(&state, &tx, "still runs after the rebuild");
        drop(tx);
        let _ = tokio::time::timeout(std::time::Duration::from_secs(30), driver)
            .await
            .expect("the rebuilt run settles without hanging");

        {
            let errors = state.errors.lock().unwrap();
            assert_eq!(
                errors.len(),
                1,
                "the rebuilt runner's submission runs rather than being \
                 eaten by the stale trip"
            );
            assert_ne!(
                errors.first().map(|failure| failure.text.as_str()),
                Some(loopctl::error::LoopError::Cancelled.to_string().as_str()),
                "the run must reach its provider failure, not die on a \
                 cancel nobody pressed for it"
            );
        }
    }

    #[tokio::test]
    async fn a_dropped_prompt_is_never_sent() {
        let runner = unreachable_runner().await;
        let (_, state) = TuiObserverState::new().into_observer();
        let (tx, rx) = mpsc::unbounded_channel();
        queue_prompt(&state, &tx, "the prompt that stays");
        let dropped = queue_prompt(&state, &tx, "the prompt taken out of the list");
        drop(tx);
        // The panel's delete key, issued as the display issues it: the entry
        // leaves the queue while its id is still travelling, which is the
        // only shape of drop the driver can be handed.
        state.queued.lock().expect("queue lock").remove(dropped);

        tokio::time::timeout(
            std::time::Duration::from_secs(30),
            drive_submissions(
                runner,
                rx,
                state.clone(),
                shutdown_flag(false),
                parked_transcript(),
            ),
        )
        .await
        .expect("the surviving run settles without hanging");

        {
            let errors = state.errors.lock().expect("errors lock");
            assert_eq!(
                errors.len(),
                1,
                "one id finds its prompt and one finds nothing — an id naming \
                 nothing starts no run, so a dropped prompt never reaches a \
                 provider"
            );
        }
        assert!(
            queued_prompts(&state).is_empty(),
            "the surviving prompt is claimed and the dropped one leaves nothing \
             stranded behind it"
        );
        assert_eq!(
            claimed(&state),
            ["the prompt that stays"],
            "a prompt removed before its turn is never shown as sent"
        );
    }

    #[tokio::test]
    async fn a_claimed_prompt_echoes_into_the_transcript_exactly_once() {
        let runner = unreachable_runner().await;
        let (_, state) = TuiObserverState::new().into_observer();
        let (tx, rx) = mpsc::unbounded_channel();
        queue_prompt(&state, &tx, "first prompt");
        queue_prompt(&state, &tx, "second prompt");
        drop(tx);
        let transcript = parked_transcript();
        let session = transcript.current_session_id();
        let boundary = context_count_after_a_transition(&state);

        tokio::time::timeout(
            std::time::Duration::from_secs(30),
            drive_submissions(runner, rx, state.clone(), shutdown_flag(false), transcript),
        )
        .await
        .expect("two refused runs settle without hanging");

        assert_eq!(
            claimed(&state),
            ["first prompt", "second prompt"],
            "one row per prompt that ran, in the order they ran — the display \
             echoes what the driver published, so a second publish would put \
             the same prompt in the transcript twice, and once is what the \
             model was actually given"
        );
        let echoes = state
            .graduations
            .lock()
            .expect("graduation lock")
            .iter()
            .filter_map(|graduation| match graduation {
                dch_tui::observer::Graduation::Sent {
                    session, boundary, ..
                } => Some((*session, *boundary)),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(
            echoes,
            vec![(Some(session), boundary), (Some(session), boundary)],
            "each echo names the session the save target stood on and the overlay count \
             the driver had counted when the claim was made, so the display records \
             it under that session, and holds it past that figure until it applies one"
        );
    }

    /// Move the shared state's overlay count as a transition does.
    ///
    /// A resume, a clear, or a switch bumps the count before the driver
    /// claims the next prompt; the pin's claims must carry the moved
    /// figure, not the one the state was built with.
    fn context_count_after_a_transition(state: &TuiObserverState) -> u64 {
        state
            .overlay_generation
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
            .saturating_add(1)
    }

    #[test]
    fn a_peek_keeps_every_submission_its_place() {
        // The interrupt's channel peek: pulling the correction the display
        // named must not eat anything queued around it — a prompt behind
        // the correction rides `revived` back to the front of the queue,
        // a correction that names nothing walks the whole channel into
        // `revived` untouched, and the drain order puts every pulled
        // submission back ahead of what never left the channel.
        // The prompt queues first, the correction behind it — the interrupt
        // finds its name at the back of the line, and everything the peek
        // walked past to get there rides `revived` in the channel's own
        // order, the correction closing the line so the drain replays it
        // next.
        let (tx, mut rx) = mpsc::unbounded_channel();
        tx.send(Submission::Run { id: 8 })
            .expect("the queued prompt sends");
        tx.send(Submission::Correct {
            id: 7,
            text: "the fix".to_string(),
        })
        .expect("the correction sends");
        let mut revived = std::collections::VecDeque::new();
        assert!(
            pull_pending_correction(7, &mut rx, &mut revived),
            "the named correction is found"
        );
        assert_eq!(
            revived.len(),
            2,
            "the peek ate nothing: what it walked past and the correction \
             both ride revived"
        );
        assert!(
            matches!(revived[0], Submission::Run { id: 8 }),
            "the prompt the peek walked past rides revived, not the void"
        );
        assert!(
            matches!(revived[1], Submission::Correct { id: 7, .. }),
            "the matched correction rides revived too — the drain replays \
             it next"
        );

        // A name the channel does not hold: the peek walks everything into
        // `revived` — the unnamed correction included — and answers false,
        // so the run records its cancel as the user's own.
        tx.send(Submission::Correct {
            id: 1,
            text: "someone else's fix".to_string(),
        })
        .expect("the stray correction sends");
        tx.send(Submission::Run { id: 9 })
            .expect("the later prompt sends");
        let mut revived = std::collections::VecDeque::new();
        assert!(
            !pull_pending_correction(123, &mut rx, &mut revived),
            "a name the channel does not hold is not the display's cancel"
        );
        assert_eq!(
            revived.len(),
            2,
            "the walk kept every pulled submission for the drain"
        );
        assert!(
            matches!(revived[0], Submission::Correct { id: 1, .. })
                && matches!(revived[1], Submission::Run { id: 9 }),
            "revived keeps the channel's own order"
        );
    }
}
