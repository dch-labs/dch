//! The agent-to-display bridge.
//!
//! `TuiObserver` is a [`LoopObserver`] that writes every
//! event the display renders into shared state and wakes the app —
//! the sole connection between a running agent loop and the terminal
//! UI. The observer performs no rendering and no I/O; it is a pure
//! state mutator whose every mutation ends with a notify.

use std::collections::HashMap;
use std::sync::atomic::AtomicU64;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use loopctl::middleware::SecretPatternSet;
use loopctl::observer::{
    AttemptResetContext, CompactedContext, CompactionFailedContext, LoopObserver,
    PreCompactionContext, ResponseContext, RunEndContext, StreamContext, StreamFailureContext,
    TextDeltaContext, ThinkingDeltaContext, ToolCallReceivedContext, ToolPreContext,
    TransportFallbackContext, TurnEndContext, TurnStartContext,
};

use crate::message::{ActiveTool, ContentBlock, TokenCounts, TuiMessage};
use crate::queue::PromptQueue;

/// The longest an input summary renders.
///
/// Call inputs can be arbitrarily large JSON; the indicator line
/// needs a glanceable fragment, not the document. Sits above the
/// renderer's own display budget so the stash never clips what the
/// summary row could have shown.
const SUMMARY_LIMIT: usize = 120;

/// Map one compaction pass into its display record.
///
/// Takes the flat facts the event carries rather than the event
/// itself, so the mapping — the trigger's label, the millisecond
/// conversion, the finite-only ratio — is testable without forging
/// engine-side telemetry. An infinite ratio (an empty result) maps to
/// `None` rather than a value no JSON form can carry.
fn compaction_notice(
    tokens_before: u64,
    tokens_after: u64,
    reason: loopctl::compact::CompactReason,
    evicted: usize,
    duration: std::time::Duration,
    compactor: Option<&str>,
    compression_ratio: f64,
) -> TuiMessage {
    TuiMessage::Compacted {
        tokens_before,
        tokens_after,
        reason: reason.to_string(),
        evicted,
        duration_ms: u64::try_from(duration.as_millis()).unwrap_or(u64::MAX),
        compactor: compactor.map(str::to_string),
        compression_ratio: if compression_ratio.is_finite() {
            Some(compression_ratio)
        } else {
            None
        },
        summary: None,
        timestamp: chrono::Utc::now(),
    }
}

/// Map one failed compaction pass into its error-row text.
///
/// Takes the flat facts the event carries rather than the event
/// itself, so the wording is testable without forging the engine's
/// non-exhaustive context. A missing cause is the pass that completed
/// yet still left the history over the window — named as such rather
/// than standing in as a placeholder for real cause text.
fn compaction_failure_text(tokens_before: u64, context_window: u64, cause: Option<&str>) -> String {
    match cause {
        Some(cause) => {
            format!("compaction failed at ~{tokens_before} of {context_window} tokens: {cause}")
        }
        None => format!(
            "compaction failed at ~{tokens_before} of {context_window} tokens: \
             the pass completed but the history still did not fit"
        ),
    }
}

/// One run-level failure as the display drains it.
///
/// The failure's text and the driver's overlay count when it was
/// recorded — the run's own conversation, named the way every graduation
/// names its. A drain that splits a batch at a claim partitions the
/// failures by that count: the ones recorded under it were the outgoing
/// run's and land on the outgoing conversation, the ones at or past it
/// belong to the held turn and ride the hold with its prompt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunFailure {
    /// The driver's overlay count when the failure was recorded.
    ///
    /// The conversation the failing run served: a drain that finds the
    /// panel past this count drops the failure rather than rowing it into
    /// the conversation that followed, and a drain that splits at a claim
    /// reads it to say which side of the claim the run failed on.
    pub boundary: u64,

    /// The failure's message, as the row spells it.
    ///
    /// The driver's own wording for the run's error, or the observer's for a
    /// compaction pass that failed; landed verbatim, one row per failure, in
    /// the order recorded.
    pub text: String,
}

/// One compaction event, as the display drains it.
///
/// The transcript row the observer coins, riding the pass number the
/// observer stamped it with — the same number every summary
/// publication carries, so the display settles the row's summary debt
/// only from the pass's own publication.
#[derive(Debug, Clone)]
pub struct CompactionEvent {
    /// The observer's number for the pass that fired.
    ///
    /// One-based, from the running count the observer keeps; a
    /// summary publication settles this row only when it carries this
    /// number exactly.
    pub pass: u64,

    /// The transcript row the pass left.
    ///
    /// A compacted record carrying the pass's stats, summary-less
    /// until a publication the drain can attribute settles it.
    pub record: crate::message::TuiMessage,

    /// The draw this event took from
    /// [`event_seq`](TuiObserverState::event_seq) as it was queued —
    /// the same counter a sent prompt draws from, so the display can
    /// land the two in the order they happened.
    pub seq: u64,

    /// The driver's overlay count when the pass fired.
    ///
    /// The transcript the row belongs to, as every graduation names
    /// its own: a pass that settled in a conversation the panel has
    /// since left is dropped at the landing, never appended to the
    /// one that replaced it — the sequence orders the rows of one
    /// transcript and says nothing about which one.
    pub boundary: u64,
}

/// One turn-end publication of the engine's committed history.
///
/// The history a successful turn ended with, stamped with the count
/// of compaction passes the observer had noted when the turn ended,
/// and with the driver's overlay count at the publication. The pass
/// stamp is the whole attribution gate: a marked head settles the
/// row of exactly the pass whose number the stamp equals, because the
/// count cannot hold that number until the pass has happened and
/// cannot still hold it once a later pass has folded. The boundary
/// stamp is the publication's session attribution: a drain that holds
/// a claim made past the panel's figure gives the hold the histories
/// published under that claim's count and no other, so a held turn's
/// save carries its own engine history and never the run before it.
#[derive(Debug, Clone)]
pub struct TurnPublication {
    /// Compaction passes noted when the turn ended.
    ///
    /// The observer's running count at publication time; the
    /// publication answers the pass numbered exactly this and no
    /// other.
    pub passes: u64,

    /// The driver's overlay count at the publication.
    ///
    /// The same count every graduation carries at its push: the run
    /// that published this history ran under it, and a drain splitting
    /// a batch at an ahead claim reads it to say which histories were
    /// the held turn's.
    pub boundary: u64,

    /// The committed history as the turn ended.
    ///
    /// The engine's own snapshot; its head, when marked, is the words
    /// of the last fold before this turn ended.
    pub history: Arc<Vec<loopctl::message::Message>>,
}

/// One manual compaction pass's folded feed, filed for its own row.
///
/// A manual pass owns no turn end to carry its publication, so the
/// driver files the folded feed here the moment the pass settles —
/// stamped with the pass's number, which the display matches exactly
/// before the filing settles anything. A filing whose row settles
/// through the turn-end channel instead is dropped rather than left
/// to linger, and a number is never reused, so a stale filing cannot
/// serve a later row.
#[derive(Debug, Clone)]
pub struct CompactionFiling {
    /// The pass the filing answers.
    ///
    /// The observer's number of the compaction event that opened the
    /// pass; the filing settles exactly the row carrying this number.
    pub pass: u64,

    /// The folded history the pass left.
    ///
    /// The engine's committed set after the fold; its head, when
    /// marked, is the pass's own summary words.
    pub folded: Arc<Vec<loopctl::message::Message>>,
}

/// How many stashed input summaries accumulate before the stash drops.
///
/// Summaries are useful only until their call dispatches or the turn
/// moves on; a wholesale drop at this depth bounds entries for calls
/// that never dispatch (unknown tools) without ordering machinery.
const PENDING_SUMMARY_CAP: usize = 64;

/// A completed tool call, formatted for display.
///
/// Carries what a glanceable result line needs — name, outcome,
/// duration — beside the full command and output the expansion
/// shows, taken from the dispatch-side capture when one exists.
/// The numeric loop-detection fingerprint never reaches these
/// fields.
#[derive(Debug, Clone, PartialEq)]
pub struct ToolResultDisplay {
    /// The invoked tool's name.
    ///
    /// As reported by the dispatcher.
    pub name: String,

    /// The model-issued call id.
    ///
    /// Keys the runtime expansion data; empty when no capture
    /// recorded the call.
    pub call_id: String,

    /// Whether the call returned an error.
    ///
    /// Picks the line's success or failure styling.
    pub is_error: bool,

    /// How long the call took.
    ///
    /// Wall-clock time from dispatch to completion.
    pub duration: Duration,

    /// The call's input, compacted, as stashed at dispatch.
    ///
    /// Carried forward from the retiring active entry so the
    /// completed line can humanize ("Reading src/main.rs") without
    /// re-deriving the input; empty when no summary was stashed.
    pub input_summary: String,

    /// The call's retained output, as the capture recorded it.
    ///
    /// Same text as [`full_output`](Self::full_output) — carried
    /// twice so the transcript block's serialized field and the
    /// runtime expansion feed from one graduation. Empty when the
    /// call ran without a capture.
    pub output_preview: String,

    /// The call's full input, pretty-printed JSON, for expansion.
    ///
    /// Taken from the dispatch-side capture; empty when the call
    /// ran without one.
    pub full_input: String,

    /// The call's full output, within the retention cap, for
    /// expansion.
    ///
    /// Taken from the dispatch-side capture — the redacted text the
    /// pipeline returned; empty when the call ran without one.
    pub full_output: String,
}

/// One conversation-ordered completion event.
///
/// Replies, tool completions, and the transcript's own prompt rows all
/// graduate through a single queue so the conversation preserves the
/// order the events actually happened — separate per-kind buffers
/// would drain in buffer order, not event order, and a reply could
/// land above the tool that produced it.
///
/// The prompt row is the case that proves the rule. A run's reply
/// graduates during the run while the next prompt's echo is written
/// microseconds after that run resolves, and background frames are
/// capped at the render interval, so one frame routinely finds both
/// pending: drained from a buffer of its own the newer prompt would
/// land above the older reply, and the misorder would persist into
/// every saved session. Traveling this queue, total order is push
/// order, which is what happened.
#[derive(Debug, Clone, PartialEq)]
pub enum Graduation {
    /// A finalized reply's committed text with its turn's reasoning.
    ///
    /// Pushed by the response event — for a non-streaming turn the
    /// only copy of the text. The thinking block rides the same
    /// graduation so one assistant message carries the turn's
    /// reasoning ahead of its answer; `None` when the turn streamed
    /// no reasoning at all.
    Reply {
        /// The committed reply text.
        ///
        /// The response event's own copy — for a non-streaming turn,
        /// the only one.
        text: String,

        /// The turn's graduated reasoning, if any.
        ///
        /// `None` for turns that streamed no reasoning; the block
        /// carries the concatenated text and its redaction marker.
        thinking: Option<ContentBlock>,

        /// The driver's overlay count when the reply was graduated.
        ///
        /// The stamp every graduation carries, so the display can judge
        /// each row against the figure it has applied: one stamped under a
        /// lower count was produced in a conversation the panel has since
        /// left, and is dropped rather than landed in the one that followed.
        boundary: u64,
    },

    /// A prompt entering the transcript at the moment its text reached a run.
    ///
    /// Two writers, one rule about where the row lands: the mode driver writes
    /// it when a run claims a waiting prompt, with the text as that claim
    /// resolved it, and the display writes it the instant a steering offer is
    /// accepted mid-turn. Either way the row records what the model is about to
    /// read rather than the draft as it happened to be typed — an edit saved
    /// before the claim reads as its edit, and a prompt the user
    /// dropped is never claimed and so never appears. A cancelled
    /// turn's own prompt keeps the echo row its claim wrote: a cancel
    /// stops the turn in flight and throws nothing away.
    ///
    /// The flag is the one seam where the two writers differ: a claim is a run
    /// boundary — the run before it is over, and everything scoped to a run
    /// retires — while a steer rides into the run already going, which is not
    /// a boundary to anything. The drain reads it for exactly that call.
    Sent {
        /// The text as the run that took it received it.
        ///
        /// The whole prompt, since the row is the transcript's record of what
        /// was asked; a correction carries its corrected text rather than the
        /// wording it replaced.
        text: String,

        /// Whether the display steered this text into a run already going,
        /// rather than the driver claiming it for a run of its own.
        ///
        /// `true` from [`push_steered`](TuiObserverState::push_steered) —
        /// the steer's echo, mid-run, not a boundary; `false` from
        /// [`push_sent`](TuiObserverState::push_sent) — the claim's echo,
        /// the boundary the plan retires at.
        steered: bool,

        /// The session the driver's save target named when the claim was made.
        ///
        /// The shared recall records the claim under that session and no
        /// other: while the panel holds a different one — a `/resume` or a
        /// `/clear` whose verdict has not landed — the claim waits for the
        /// verdict rather than joining the outgoing session's list. `None`
        /// for a steer, which the turn-start cue graduates on the run the
        /// panel already holds the session of — once the state knows it
        /// ([`adopted_session`](TuiObserverState::adopted_session)).
        session: Option<uuid::Uuid>,

        /// The driver's overlay count when the claim was made.
        ///
        /// The adoption boundary in the driver's own terms: a resume, a
        /// clear, or a switch bumps the count before the driver moves on,
        /// and the panel applies the figure at the verdict. A graduation
        /// stamped past the figure the panel has applied was made after a
        /// transition the panel has not taken yet, and the panel holds it
        /// — row and recall together — until the verdict that applies it.
        boundary: u64,

        /// The draw this prompt took from
        /// [`event_seq`](TuiObserverState::event_seq) as it was queued:
        /// the display lands before it every compaction row queued
        /// under a lower draw, so a prompt claimed right after a
        /// settled pass lands after that pass's row.
        seq: u64,
    },

    /// A completed tool call.
    ///
    /// Carries the input summary stashed at dispatch, so the
    /// graduated line humanizes without re-deriving the input, and the
    /// figure it was produced under, as every graduation does.
    Tool {
        /// The call's display payload, with the detail the row keeps.
        ///
        /// What the transcript row is painted from — the call's name, its
        /// input summary as dispatch stashed it, whether it failed — carried
        /// whole so the landing humanizes the line without re-deriving the
        /// input or reaching into display state.
        result: ToolResultDisplay,

        /// The driver's overlay count when the call completed.
        ///
        /// The stamp every graduation carries: a row from under a lower
        /// count than the panel has applied belongs to a conversation it has
        /// left, and is dropped rather than landed in the one that followed.
        boundary: u64,
    },

    /// A finished run's total wall time.
    ///
    /// Pushed by the run-end event, after the run's own replies and
    /// tool completions — the queue's order is the events' order, so
    /// the display can stamp the total onto the run's final reply
    /// without tracking which reply ended the run.
    RunEnded {
        /// The run's total duration, in milliseconds.
        ///
        /// The engine-measured wall time from run start to run end —
        /// the same figure the engine reports to every observer.
        duration_ms: u64,

        /// Whether the run completed on its own terms.
        ///
        /// `false` for a cancelled or failed run — its plan is
        /// interrupted work, not finished work, and the display reads
        /// this to decide whether the next claim retires the plan: a
        /// clean run's plan goes with the claim that follows it, an
        /// interrupted run's plan stands until a new one is filed,
        /// because the work it names is still the work the session
        /// owes.
        success: bool,

        /// The driver's overlay count when the run ended.
        ///
        /// The stamp every graduation carries: a run that ended under a
        /// lower count than the panel has applied belongs to a conversation
        /// it has left, and its end lands nowhere — not on the one that
        /// followed, and not in the save that conversation's hook would make.
        boundary: u64,
    },
}

/// One retry/reconnection line queued for the conversation.
///
/// Tagged with the failure episode it belongs to, so the display
/// updates a single row in place as the attempts of one episode
/// spend, and opens a fresh row only when a later episode begins.
#[derive(Debug, Clone, PartialEq)]
pub struct RetryLine {
    /// The failure episode this line belongs to.
    ///
    /// One episode spans the stream failures and retries of one
    /// rough patch; a recovered stretch closes it, and the next
    /// failure opens the next id.
    pub episode: u64,

    /// The row text, pre-formatted for the conversation.
    ///
    /// Carries the `⟳` marker, the phase wording, and the attempt
    /// counter (`N/max`) — the app moves it into the episode's row
    /// verbatim, so no per-frame formatting ever re-runs. The `max`
    /// mirrors the stream handler's default retry ladder: the runner
    /// installs no custom ladder, and a host that does must keep this
    /// display in step with it.
    pub text: String,
}

/// The in-flight reasoning stream one turn is producing.
///
/// Held by [`TuiObserverState::thinking`]; the display reads it live
/// and the response event graduates it — as does a failed turn's end,
/// which graduates what streamed as a partial block instead of
/// dropping it. `began` is `None` until the
/// first delta arrives, so a turn with no reasoning carries no
/// duration.
#[derive(Debug, Clone, Default)]
pub struct ThinkingStream {
    /// The reasoning text so far, in arrival order.
    ///
    /// Concatenated delta by delta; the live row renders it as it
    /// grows and the graduation takes it whole.
    pub text: String,

    /// Whether the provider signalled redacted reasoning.
    ///
    /// An empty delta means the content was withheld; the section
    /// renders a placeholder rather than blanks.
    pub redacted: bool,

    /// The turn the stream belongs to.
    ///
    /// Carried from the delta context; a stream never spans turns,
    /// so a turn change implies the previous stream graduated or was
    /// discarded first.
    pub turn: usize,

    /// When the first delta arrived.
    ///
    /// Stamped once, then read for the live row's running duration
    /// and the graduated block's `duration_ms`; `None` until the
    /// stream starts.
    pub began: Option<Instant>,

    /// Whether the turn's reply text has begun streaming.
    ///
    /// Set by the first text delta while the stream is living; the
    /// live lane folds to its collapsed row then — the reply takes
    /// the display's attention while the block rides it out until
    /// graduation — and deltas keep arriving into the buffer. A
    /// stream orphaned by a dead run folds the same way when any
    /// later reply streams, but the render drops it instead: the
    /// folded row shows only for the stream whose own turn is the
    /// one replying, which
    /// [`TuiObserverState::reply_turn`](crate::observer::TuiObserverState::reply_turn)
    /// names.
    pub text_began: bool,

    /// When the reply text began, if it has.
    ///
    /// Stamped with the first text delta that set
    /// [`text_began`](Self::text_began); the folded row's duration
    /// reads through it so the timer freezes at the thinking phase's
    /// end instead of running on through the reply it no longer
    /// measures. `None` while the stream is still the live lane.
    pub text_began_at: Option<Instant>,
}

impl ThinkingStream {
    /// Take the stream's graduation, leaving it empty.
    ///
    /// Returns `None` when nothing accumulated — no text and no
    /// redaction marker — so turns without reasoning graduate no
    /// block. The duration comes from `began` when the stream ran.
    fn take_block(&mut self, now: Instant) -> Option<ContentBlock> {
        let began = self.began.take()?;
        // The phase the timer claims ended when the reply began — the
        // same instant the live row's frozen span measures — so the
        // graduated section carries the number the display already
        // showed and the handoff does not visibly rewrite it.
        let phase_end = self.text_began_at.take().unwrap_or(now);
        let block = if self.text.is_empty() && !self.redacted {
            None
        } else {
            Some(ContentBlock::Thinking {
                text: std::mem::take(&mut self.text),
                redacted: self.redacted,
                duration_ms: u64::try_from(phase_end.duration_since(began).as_millis())
                    .unwrap_or(0),
            })
        };
        self.redacted = false;
        self.turn = 0;
        self.text_began = false;
        self.text_began_at = None;
        block
    }

    /// Whether anything is on display — text or the redaction marker.
    ///
    /// The live row renders only while the stream has content.
    #[must_use]
    pub fn is_living(&self) -> bool {
        !self.text.is_empty() || self.redacted
    }
}

/// The newest engine-truth history with the session it was written under.
///
/// What [`machine_history`](TuiObserverState::machine_history) holds: the
/// history as a coherent committed set, and the session the driver's save
/// target stood on — or was about to stand on, for a live resume's store —
/// when it was stored. The panel substitutes it for a publication's own
/// history only while the session is the one its transcript belongs to.
#[derive(Clone, Debug)]
pub struct MachineHistory {
    /// The session the driver's save target stood on when the history was stored.
    ///
    /// `None` when no session had been named — a standalone app's, or a
    /// test's — which a panel naming no session reads as its own.
    pub session: Option<uuid::Uuid>,

    /// The engine's committed history at the store, as one coherent set.
    ///
    /// Shared behind the `Arc` the observer or the driver published under,
    /// so a store never clones the conversation and a re-stamp never claims
    /// more truth than the history has.
    pub messages: Arc<Vec<loopctl::message::Message>>,
}

/// Shared, thread-safe state exchanged between the observer and the
/// display.
///
/// Construct this first, then split it via
/// [`into_observer`](Self::into_observer): the returned observer goes
/// to the agent as one of its observers; the retained state goes to
/// the app. Both halves hold clones of the same `Arc`s, so a write
/// on the observer side — or by the mode driver, the third holder —
/// is visible to the app side. The event is the
/// wake-up signal: the observer notifies after every mutation; the
/// app awaits a listener to know when to redraw. The mutexes guard
/// plain data and are never held across an await.
#[derive(Clone)]
pub struct TuiObserverState {
    /// Whether the observer scrubs secret-shaped text from tool input
    /// summaries.
    ///
    /// Carried from the config's `redact_secrets` at construction and
    /// consumed when the state splits into an observer — the pattern
    /// set is built there, once. The default is off.
    secret_redaction: bool,

    /// Retry and reconnect rows awaiting the conversation.
    ///
    /// Pushed by the retry cues — a stream attempt entering, tagged
    /// with the failure episode it belongs to — and drained by the
    /// display into transcript rows: the first line of an episode
    /// opens a row, later lines update it in place, so one rough
    /// patch reads as one row. Persisted in the session file and
    /// dropped on replay (the model never sees them), exactly like
    /// every other lifecycle row.
    pub retry_lines: Arc<Mutex<Vec<RetryLine>>>,

    /// The failure episode currently open, if any.
    ///
    /// Opened by the first stream failure after a settled stretch,
    /// closed when the turn settles or the stream recovers. The
    /// attempt-reset cue attaches its row to the open episode.
    retry_episode: Arc<Mutex<Option<u64>>>,

    /// The next failure-episode id to hand out.
    ///
    /// Monotonic for the process lifetime, so a recovered stretch's
    /// row can never be re-attached by a later episode sharing its
    /// id.
    retry_episode_counter: Arc<AtomicU64>,

    /// The in-flight assistant text, accumulated delta by delta.
    ///
    /// The response event records the turn's committed text in
    /// [`graduations`](Self::graduations) and clears this
    /// buffer — the buffer's own accumulation is not what graduates. A
    /// failed turn discards the partial text at its turn-end event, and
    /// a retried or fallback-served stream discards it at the reset
    /// cue, so the buffer never outlives its reply.
    pub streaming_text: Arc<Mutex<String>>,

    /// The turn the latest reply text delta belonged to.
    ///
    /// Stamped by every text delta and read by the live lane's
    /// render: a folded reasoning stream whose turn matches it is
    /// the reply's own — its collapsed row rides beside the
    /// streaming text until graduation — while a stream from any
    /// other turn is an orphan the display drops instead.
    pub reply_turn: Arc<std::sync::atomic::AtomicUsize>,

    /// The in-flight reasoning stream, accumulated delta by delta.
    ///
    /// Mirrors [`streaming_text`](Self::streaming_text): the response
    /// event graduates it onto the reply's message and clears it; a
    /// failed turn clears it so a cancelled run's reasoning never
    /// graduates later. A retried stream announces itself with the
    /// attempt-reset cue, which discards the dead attempt's partial
    /// reasoning here, so the retry starts from an empty buffer and
    /// only live reasoning ever graduates; a fallback-served turn
    /// clears it the same way at the fallback cue. The first delta
    /// stamps `began`, which the live row's running duration and the
    /// graduated block's `duration_ms` measure from. The reply's first
    /// text delta folds the live display; accumulation continues
    /// regardless.
    pub thinking: Arc<Mutex<ThinkingStream>>,

    /// Conversation events waiting to graduate, oldest first.
    ///
    /// Replies and tool completions arrive here in the order they
    /// happen, whatever kind they are; the display drains the queue
    /// on redraw and graduates each event into the conversation, so
    /// completed calls stay visible without the buffer accumulating
    /// across a session.
    pub graduations: Arc<Mutex<Vec<Graduation>>>,

    /// Machine histories from turn ends, oldest first.
    ///
    /// Written by the turn-end event of every successful turn, which
    /// carries the engine's own coherent snapshot — the committed
    /// history plus the run's turns so far — behind an Arc, and
    /// drained by the display, which hands the newest to the
    /// turn-end hook beside the conversation. Each publication rides
    /// the compaction-pass count of its turn end
    /// ([`compaction_passes`](Self::compaction_passes)), which the
    /// drain reads to attribute a marked head to the pass that coined
    /// it. Failed turns publish nothing here: their committed-only
    /// set is stale against the resolution read the mode driver takes
    /// when the run lands, and a late stale publish would overwrite
    /// it. Entries left behind by a slow frame are superseded, not
    /// replayed: the persistence layer keeps only the newest machine
    /// half anyway. Not cleared by [`reset`](TuiObserver::reset) —
    /// like the prompt queue, it is persistence-bound state that
    /// outlives the turn it came from.
    pub turn_histories: Arc<Mutex<Vec<TurnPublication>>>,

    /// Steers a run accepted but no turn boundary has read yet, in
    /// send order.
    ///
    /// The display pins these just above the running turn's timer as
    /// user rows — the model has not read the words, so they are not
    /// yet part of the conversation — and the turn-start observer
    /// graduates each into the transcript the moment the loop drains
    /// its slot into a request. A run that ends before any boundary
    /// reads them hands them back through the guidance seam, and the
    /// pin empties with that return; an exit that overtakes the run
    /// takes them into the transcript's waiting rows with the
    /// queue's own, so typed words never leave no trace.
    pub pending_steers: Arc<Mutex<Vec<String>>>,

    /// The newest engine-truth history, however it was last known.
    ///
    /// Written at every successful turn end and by the mode driver
    /// when a run resolves (its committed read), so the display's
    /// turn-end hook can re-stamp it beside every display publish —
    /// without that, a run's final error rows re-stamp the display
    /// half after the engine half's last publish, the pair rule reads
    /// the engine half as stale, and the next resume derives from the
    /// display transcript instead of adopting the snapshot. The
    /// content is always a coherent committed set, so a re-stamp
    /// never claims more truth than the history has.
    ///
    /// The session is the driver's own ([`MachineHistory`]): the panel reads
    /// the cache only while it names the session the panel's transcript
    /// belongs to ([`panel_session`](Self::panel_session)), so a publication
    /// drained before a resume's verdict keeps its own history.
    pub machine_history: Arc<Mutex<Option<MachineHistory>>>,

    /// The folded feeds manual compaction passes filed, stamped with
    /// the pass each answers, oldest first.
    ///
    /// A manual pass owns no turn end to carry its publication through
    /// [`turn_histories`](Self::turn_histories), so the driver files
    /// the folded feed here the moment the pass settles, stamped with
    /// the pass's number from
    /// [`compaction_passes`](Self::compaction_passes). The drain
    /// settles a summary-less row from a filing only when the stamps
    /// match exactly — a publication serves exactly the pass that
    /// produced it and never a later row — and drops a filing whose
    /// row settled through the turn-end channel instead. The standing
    /// [`machine_history`](Self::machine_history) stays a cache for
    /// readers, never a backfill source: past the first fold its head
    /// is a marked summary that outlives the pass that coined it.
    pub compaction_publications: Arc<Mutex<Vec<CompactionFiling>>>,

    /// Tools currently executing.
    ///
    /// One entry per dispatched call, removed on completion.
    pub active_tools: Arc<Mutex<Vec<ActiveTool>>>,

    /// Whether a submission is currently executing.
    ///
    /// Set by the mode driver around each run; the display reads it
    /// to route Ctrl+C — a run in flight takes the press as a
    /// cancel, an idle session takes it as the quit chord's first
    /// half.
    pub agent_running: Arc<std::sync::atomic::AtomicBool>,

    /// The live runner's cancel signal, swapped at every rebuild.
    ///
    /// A runner rebuild — `/model`, `/resume`, a cross-provider
    /// switch — creates a new cancel signal; the display's Esc,Esc
    /// and the signal bridge both must reach the CURRENT one. The
    /// driver stores it here at startup and after every rebuild, and
    /// the display reads it live rather than holding a stale closure.
    pub cancel_signal: Arc<std::sync::Mutex<Arc<loopctl::cancel::CancelSignal>>>,

    /// The live runner's steering slot, swapped at every rebuild.
    ///
    /// The same lifetime as the cancel signal: the Ctrl+S steer must
    /// reach the CURRENT runner's slot, not the one the session
    /// started with. The driver stores it beside the cancel signal.
    pub steering: Arc<std::sync::Mutex<Option<Arc<dyn crate::guidance::Guidance>>>>,

    /// When the run in flight started, in Unix-epoch milliseconds.
    ///
    /// Written beside [`agent_running`](Self::agent_running) by the
    /// same marks — never alone, so the pair cannot disagree — and
    /// read by the display to tick the running turn's elapsed line,
    /// the live twin of the completed reply's own duration footer.
    /// Zero while nothing runs.
    pub run_started_ms: Arc<std::sync::atomic::AtomicU64>,

    /// The correction whose save raised the runner's cancel, by id.
    ///
    /// Written by the display at the gone-arm of an edit's commit —
    /// stored before the cancel fires, so the driver reading it after
    /// a cancelled run settles can tell the correction's hand from
    /// the user's: the named correction is already in the channel and
    /// its turn is the next story, so the cancel of the run it names
    /// reports no error row of its own — a settle goes quiet only for
    /// a run whose own claim the flag carries, and a flag naming any
    /// other turn cannot hush it. `u64::MAX` means no correction
    /// caused a cancel —
    /// the queue's ids start at zero, so zero itself is a name a real
    /// prompt can hold — and the driver clears the slot to the empty
    /// name beside the signal reset before every run, so a stale name
    /// cannot outlive the turn it was set for.
    pub correction_cancel: Arc<std::sync::atomic::AtomicU64>,

    /// The prompt whose turn the driver has in flight, if any.
    ///
    /// Written by the driver at each claim and cleared when that turn
    /// lands, so the display can tell a correction naming the live
    /// turn from one naming a prompt whose turn already finished: the
    /// first stops the superseded wording mid-run, the second is a
    /// turn of its own and must not touch the unrelated run that
    /// happens to be going. `u64::MAX` means no turn is in flight —
    /// the queue's ids start at zero, so zero itself is a name a real
    /// prompt can hold.
    ///
    /// The display's check-then-cancel against this mirror is not
    /// atomic; the guard that follows its cancel re-reads the mirror
    /// and stands the flag down when the claim has moved on. The
    /// sliver that remains — a claim landing between that second read
    /// and the driver's pre-run clear — cannot spend a prompt
    /// silently: a settle goes quiet only for a run whose own claim
    /// the flag carries, so the wrongly cancelled run posts its error
    /// row and the buffered correction runs as its own turn behind
    /// it.
    pub live_claim: Arc<std::sync::atomic::AtomicU64>,

    /// The session the driver's save target stands on, once one is named.
    ///
    /// The driver names it at every transition that moves or names the
    /// saver — the launch, a `/clear`'s rotation, a live resume — through
    /// [`note_adoption`](Self::note_adoption), and the turn-start cue stamps
    /// each steered row with it, so a steer read under a session the panel
    /// has not adopted yet carries that session rather than the panel's
    /// own. `None` until a launch names one: a steer before then records
    /// where the panel stands. A plain lock behind the shared arc, never
    /// held with another.
    pub adopted_session: std::sync::Arc<std::sync::Mutex<Option<uuid::Uuid>>>,

    /// The session the panel's conversation belongs to, as its last verdict named it.
    ///
    /// The panel's side of [`adopted_session`](Self::adopted_session): the
    /// driver names the session its saver stands on, the panel names the one
    /// its transcript does, and the turn-end hook compares the two under the
    /// saver lock before it publishes — a completion the panel drained before
    /// the verdict of a transition belongs to a conversation the saver has
    /// already left, and is never filed under the session that followed.
    pub panel_session: std::sync::Arc<std::sync::Mutex<Option<uuid::Uuid>>>,

    /// Plan entries left not completed when the driver's last run
    /// settled.
    ///
    /// Written by the driver beside every settled run and once more as
    /// its task ends, so the session's exit lines can state unfinished
    /// work as a fact for the user reading them. The field holds
    /// [`UNDONE_NOT_CAPTURED`](Self::UNDONE_NOT_CAPTURED) until a run
    /// records a real figure — a driver taken by the exit's bounded join
    /// reaches no store at all, and the exit must not turn that silence
    /// into a clean plan. Read it through
    /// [`todos_undone_captured`](Self::todos_undone_captured).
    pub todos_undone_at_exit: Arc<std::sync::atomic::AtomicUsize>,

    /// Full tool calls captured at dispatch, keyed by call id.
    ///
    /// Written by the capture middleware on the dispatch pipeline
    /// and drained by [`finish_tool`](TuiObserver::finish_tool) as
    /// calls complete — the lifecycle events alone carry no output
    /// text. Absent in modes that install no middleware; entries
    /// that never graduate are bounded by the store's own cap.
    pub tool_captures: crate::tool_capture::ToolCaptureSink,

    /// Run-level failures the display has not taken yet.
    ///
    /// Written by the mode driver when a submitted task's run fails, and
    /// by the observer when a compaction pass fails; each names the run
    /// that produced it by the count it was recorded under. The display
    /// drains the buffer on redraw, surfacing each as an error row in the
    /// conversation that run served, and dropping the ones from a
    /// conversation it has left.
    pub errors: Arc<Mutex<Vec<RunFailure>>>,

    /// Compaction notices awaiting the conversation.
    ///
    /// Pushed by the compaction event and drained by the display into
    /// transcript rows: one pass, one row, carrying the token counts
    /// and the pass's facts beside the pass number the observer
    /// stamped the event with — the number the drain matches against
    /// every summary publication before attributing one. Persisted in
    /// the session file like every other lifecycle row and dropped on
    /// replay — the engine's context is the machine snapshot's
    /// business, never the notice's.
    pub compactions: Arc<Mutex<Vec<CompactionEvent>>>,

    /// Compaction passes the observer has noted this session.
    ///
    /// Incremented once per compaction event and read by both
    /// publication channels — the turn-end publication carries the
    /// count at its turn end, the manual pass's filing the count after
    /// its event — so every channel speaks one numbering and the
    /// display can match a summary publication to the pass that
    /// coined it. Monotone and never reused; a
    /// [`reset`](TuiObserver::reset) may drop undrained records but
    /// cannot renumber the passes they belonged to, so a stamp always
    /// names the pass it was minted for.
    pub compaction_passes: Arc<AtomicU64>,

    /// The order in which conversation-landing events were emitted.
    ///
    /// A compaction row and a sent prompt each carry the draw they took
    /// from here when the observer queued them, though they travel in
    /// two queues; the display reads the two draws to land them in the
    /// order they happened — a manual pass settles before the driver
    /// claims the prompt waiting behind it, and the row must say so.
    /// Monotone for the session; nothing reads its absolute value.
    pub event_seq: Arc<AtomicU64>,

    /// The context window the engine is actually running against.
    ///
    /// Seeded from the runner's resolved window at startup and
    /// refreshed by every turn-end event, so the status bar divides
    /// by the denominator the thresholds enforce — including one a
    /// provider supplied mid-session. Zero means unknown; the bar
    /// falls back to the config value while it holds.
    pub context_window: Arc<std::sync::atomic::AtomicU64>,

    /// The prompts submitted while a turn runs, waiting for theirs.
    ///
    /// The queue itself rather than a count of it: the panel renders
    /// these entries and the driver takes a prompt's text at the
    /// moment its turn claims it, so words fixed after the submit are
    /// the words that send. Both sides reach the same queue through
    /// this one lock, which is what stops the row on screen and the
    /// prompt about to run from being two copies of one sentence. The
    /// display pushes before sending the id and the driver removes by
    /// id, so a prompt claimed twice — or dropped while its id sat in
    /// the channel — resolves to nothing rather than to a neighbour's
    /// text. Not cleared by [`reset`](TuiObserver::reset): a waiting
    /// prompt outlives the turn state it was typed over.
    pub queued: Arc<Mutex<PromptQueue>>,

    /// Correction wordings the exit collected for the transcript echo.
    ///
    /// The driver pushes each correction still buffered at its exit
    /// breaks — words that left the queue with the claim and would
    /// otherwise die with the channel — and the exit path drains the
    /// buffer once the driver task has settled, writing each text
    /// back as an unclaimed transcript row: the durable record of
    /// words the channel carried but no turn spent.
    pub rescued_corrections: Arc<Mutex<Vec<String>>>,

    /// Plan entries a claim retired, awaiting the display's drain.
    ///
    /// The runner drops never-started entries at each claim past the
    /// first, and the host bridges the two halves here through
    /// [`publish_claim_retirements`](Self::publish_claim_retirements)
    /// at the claim edge itself, so the pairs ride this buffer while
    /// the run that claimed them is still in flight. Identity is the
    /// pair plus the plan generation the retirement was published at:
    /// a later plan may re-use a retired id for a different task, and
    /// a later one still may re-add the same id and subject both —
    /// only a retirement newer than the row's own graduation may take
    /// a pending row, so a reborn entry stands whatever order the
    /// frame drains in. Empty in a session whose claims retire
    /// nothing.
    pub retired_plan_entries: Arc<Mutex<Vec<RetiredPlanEntry>>>,

    /// The plan's edit generation, ordering retirements against
    /// graduations.
    ///
    /// Bumped once by every
    /// [`publish_claim_retirements`](Self::publish_claim_retirements)
    /// call, and snapshotted into
    /// [`todo_graduation_generation`](Self::todo_graduation_generation)
    /// whenever a `TodoWrite` graduation enqueues, so a retirement and
    /// a row can be compared by age even when one frame drains both.
    pub plan_generation: Arc<AtomicU64>,

    /// How many times the driver changed the session's overlay on its
    /// own.
    ///
    /// Bumped by every change the driver originates rather than adopts
    /// from the display — a model or provider switch, a live resume, a
    /// `/clear` rotation. The display stamps each
    /// [`Reconfigure`](crate::queue::SessionCommand::Reconfigure) with the
    /// count it has applied, so the driver can tell a snapshot built
    /// before one of these changes from one built after it, and never
    /// lets the older snapshot write the change back out of the
    /// session's layer.
    pub overlay_generation: Arc<AtomicU64>,

    /// The plan generation the newest `TodoWrite` graduation enqueued
    /// under.
    ///
    /// Written at the enqueue — the moment the observer graduates an
    /// accepted `TodoWrite` result, through
    /// [`note_todo_plan_graduated`](Self::note_todo_plan_graduated) —
    /// rather than at the frame's drain, because a retirement
    /// published between a graduation's enqueue and its drain is the
    /// older change and the filter must read it that way: the rows a
    /// frame drains must carry the age they graduated at, not the age
    /// the frame woke at. Restored transcripts graduate nothing, so a
    /// resumed session's rows hold zero — older than any publication
    /// the session goes on to make, which is exactly their age.
    pub todo_graduation_generation: Arc<AtomicU64>,

    /// Token usage counters, per-turn and cumulative.
    ///
    /// Updated from stream and turn events.
    pub tokens: Arc<Mutex<TokenCounts>>,

    /// The session the token counters belong to, as the last launch or resume seeded them.
    ///
    /// A resume reseeds the counters with the resumed session's own totals,
    /// and for a moment the save target still stands on the session being
    /// left: a completion of that session draining in the window would read
    /// the counters and carry the resumed session's accounting under the
    /// outgoing session's rows. The stamp lets the turn-end hand the
    /// counters to a publish only when they are the panel's session's own,
    /// and name the session's last totals otherwise.
    pub token_session: Arc<Mutex<Option<uuid::Uuid>>>,

    /// The wake-up signal.
    ///
    /// The observer notifies after every mutation; the app's loop
    /// awaits a listener registered on it.
    pub render_notify: Arc<event_listener::Event>,

    /// Turn number of the most recent completed stream, zero-based.
    ///
    /// Mirrored from the observer's dedup ledger so the display layer
    /// can render progress without reaching into the observer itself;
    /// `None` until the first stream reports and after a reset.
    pub current_turn: Arc<Mutex<Option<usize>>>,

    /// Connection health for the notice row.
    ///
    /// Written by the stream lifecycle handlers and read by the
    /// display each frame: the retrying state holds for as long as
    /// retries run, and the reconnected note only until its hold
    /// lapses.
    pub health: Arc<Mutex<HealthNotice>>,
}

/// One plan entry a claim retired, as the display will judge it.
///
/// The `id` and `subject` name the entry the claim dropped; the
/// `generation` is the plan generation the retirement was published
/// at, so the drain can tell a retirement that predates a row's own
/// graduation — which may take a pending row — from a stale one a
/// reborn entry outlived.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RetiredPlanEntry {
    /// The entry's id, as the plan's last `TodoWrite` filed it.
    ///
    /// Paired with the subject, this names which row the retirement
    /// speaks of; neither half alone is enough, because ids are re-used
    /// across plans and subjects repeat across ids.
    pub id: String,

    /// The entry's subject wording at retirement.
    ///
    /// The second half of the row-naming pair: a reborn id carrying a
    /// different task is a different entry, and the pair spares it.
    pub subject: String,

    /// The plan generation the retirement was published at.
    ///
    /// Higher than a row's graduation generation means the retirement
    /// is newer than the row; equal or lower means the row graduated
    /// at or after the retirement and only shares its name by re-use.
    pub generation: u64,
}

/// The connection-health line the notice row renders.
///
/// Written by the stream lifecycle handlers: a transport failure
/// raises the retrying state, the attempt-reset cue refines it with
/// the attempt number, a recovered stream replaces it with a brief
/// reconnected note, and every turn end settles it back to idle —
/// no retry outlives the turn it belonged to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HealthNotice {
    /// No retry is in flight.
    ///
    /// The resting state between runs and after a turn settles.
    Idle,
    /// A stream failed and a retry is expected or in flight.
    ///
    /// Raised on the transport-failure cue, which fires before the
    /// engine's retry decision; the attempt-reset cue refines the
    /// entry with the attempt number once the retry is certain.
    Retrying {
        /// The retry the stream is entering, 1-indexed against the
        /// ladder's retry budget.
        ///
        /// `None` until the retry starts — the failure cue fires
        /// before the engine decides whether to retry at all. Once
        /// set, the value is the same index the reconnection row
        /// prints: one less than the 1-indexed attempt the handler
        /// reports, so no two surfaces disagree by one.
        attempt: Option<usize>,
    },
    /// A retried stream recovered.
    ///
    /// Holds only for the notice row's usual hold before hiding, so
    /// recovery is confirmed without lingering.
    Reconnected {
        /// When recovery happened, for the hold's expiry.
        ///
        /// Stamped once at recovery so the display never restarts
        /// the hold.
        at: Instant,
    },
    /// A compaction pass is running.
    ///
    /// Raised at the pass-start cue and held until the pass settles —
    /// the success cue retires it into the transcript's compacted row,
    /// the failure cue into its error row — or the run ends, which
    /// retires it alone when a cancelled in-flight pass never fires
    /// either. A summarizer pass can hold for minutes on a slow
    /// backend, so this is a live state that renders in the
    /// conversation's live lane while it holds; `began` stamps the
    /// cue so the lane's running duration reads true.
    Compacting {
        /// When the pass-start cue fired.
        ///
        /// Stamped once at the raise; the live lane measures its
        /// running duration from this and never restarts it.
        began: Instant,
    },
}

impl TuiObserverState {
    /// Swap the live runner's handles after a rebuild.
    ///
    /// The driver calls this at startup and after every runner
    /// rebuild (`/model`, `/resume`, a cross-provider switch): the
    /// display's Esc,Esc cancel and Ctrl+S steer read these live, so
    /// they always reach the current runner, never a stale one.
    pub fn adopt_runner_handles(
        &self,
        cancel: Arc<loopctl::cancel::CancelSignal>,
        steering: Option<Arc<dyn crate::guidance::Guidance>>,
    ) {
        *self
            .cancel_signal
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = cancel;
        *self.steering.lock().unwrap_or_else(PoisonError::into_inner) = steering;
    }

    /// Name the session the driver's save target stands on.
    ///
    /// Called by the driver at every transition that moves or names the
    /// saver: the launch's identity, a `/clear`'s rotation, a live resume's
    /// retarget. The turn-start cue reads it to stamp each steered row, so
    /// the display can tell a steer read under a session it has not adopted
    /// yet from one read under its own.
    pub fn note_adoption(&self, session: uuid::Uuid) {
        *self
            .adopted_session
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(session);
    }

    /// The newest machine history, when it stands for the session the panel's transcript belongs to.
    ///
    /// The one read of the shared cache every publish path makes — the
    /// display's drain, the exit's own flush, and the turn-end hook's
    /// fallback — so a history the driver stored for a session the panel has
    /// not adopted yet is never handed to the hook under the panel's own.
    pub fn cached_machine_history(&self) -> Option<Arc<Vec<loopctl::message::Message>>> {
        let panel_session = *self
            .panel_session
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        self.machine_history
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
            .filter(|cached| cached.session == panel_session)
            .map(|cached| Arc::clone(&cached.messages))
    }

    /// Name the session the panel's conversation belongs to, or that it names none.
    ///
    /// Called by the panel whenever its identity changes — the launch's
    /// name, a clear's fresh id, a resume's — so the turn-end hook can
    /// refuse a snapshot whose conversation the saver has already left.
    pub fn note_panel_session(&self, session: Option<uuid::Uuid>) {
        *self
            .panel_session
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = session;
    }

    /// Mark a run as started, stamping when.
    ///
    /// The display's live elapsed line reads the stamp; call this at
    /// the same edge the running flag itself rises, which every mode
    /// driver does — the pair is written only here so it cannot
    /// disagree. The plan's exit figure is put back to "no answer"
    /// beside it: a count is a statement about the run that ends the
    /// session, so what an earlier run settled stops being true the
    /// moment a new one begins.
    pub fn mark_run_started(&self) {
        self.mark_todos_undone_uncaptured();
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |since| {
                u64::try_from(since.as_millis()).unwrap_or(u64::MAX)
            });
        self.run_started_ms
            .store(now, std::sync::atomic::Ordering::SeqCst);
        self.agent_running
            .store(true, std::sync::atomic::Ordering::SeqCst);
    }

    /// Mark the run as ended, clearing the stamp.
    ///
    /// The completed reply carries its own duration from the run's
    /// end event; the live line's stamp has nothing more to say and
    /// leaves with the flag.
    pub fn mark_run_ended(&self) {
        self.run_started_ms
            .store(0, std::sync::atomic::Ordering::SeqCst);
        self.agent_running
            .store(false, std::sync::atomic::Ordering::SeqCst);
    }

    /// The figure the unfinished-work field holds until a run records
    /// a real one.
    ///
    /// A count of plan entries cannot reach this — an entry count is
    /// bounded by the store's own cap, orders of magnitude below
    /// `usize::MAX` — so the sentinel cannot be confused with a
    /// settled run's answer.
    pub const UNDONE_NOT_CAPTURED: usize = usize::MAX;

    /// Record what the run just settled left undone, for the exit lines.
    ///
    /// The driver calls this beside each settled run and once more as its
    /// task ends; the exit reads the result through
    /// [`Self::todos_undone_captured`].
    pub fn record_todos_undone(&self, undone: usize) {
        self.todos_undone_at_exit
            .store(undone, std::sync::atomic::Ordering::SeqCst);
    }

    /// The recorded count, or `None` while no run has settled one.
    ///
    /// Keeping the two apart is the point: a driver taken by the exit's
    /// bounded join stores nothing, and reading the field's built-in
    /// figure as a count would tell the user the plan ended clean over a
    /// session the save still carries as unfinished.
    #[must_use]
    pub fn todos_undone_captured(&self) -> Option<usize> {
        let stored = self
            .todos_undone_at_exit
            .load(std::sync::atomic::Ordering::SeqCst);
        (stored != Self::UNDONE_NOT_CAPTURED).then_some(stored)
    }

    /// Put the recorded figure back to "no answer" for the exit lines.
    ///
    /// A figure is only worth printing for the run that ended the
    /// session, so [`Self::mark_run_started`] calls this as each new
    /// run begins: what an older run settled says nothing about the
    /// plan as it now stands, and a run that never reaches its settle
    /// must leave the exit silent rather than repeat that. A run that
    /// does record one keeps it, whatever becomes of the task
    /// afterwards.
    pub fn mark_todos_undone_uncaptured(&self) {
        self.todos_undone_at_exit.store(
            Self::UNDONE_NOT_CAPTURED,
            std::sync::atomic::Ordering::SeqCst,
        );
    }

    /// Create empty shared state.
    ///
    /// The single construction entry point — the observer and the
    /// app are both derived from the value returned here, never from
    /// separately-allocated `Arc`s.
    #[must_use]
    pub fn new() -> Self {
        Self {
            streaming_text: Arc::new(Mutex::new(String::new())),
            reply_turn: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            thinking: Arc::new(Mutex::new(ThinkingStream::default())),
            graduations: Arc::new(Mutex::new(Vec::new())),
            turn_histories: Arc::new(Mutex::new(Vec::new())),
            pending_steers: Arc::new(Mutex::new(Vec::new())),
            machine_history: Arc::new(Mutex::new(None)),
            compaction_publications: Arc::new(Mutex::new(Vec::new())),
            compaction_passes: Arc::new(AtomicU64::new(0)),
            event_seq: Arc::new(AtomicU64::new(0)),
            active_tools: Arc::new(Mutex::new(Vec::new())),
            agent_running: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            cancel_signal: Arc::new(std::sync::Mutex::new(Arc::new(
                loopctl::cancel::CancelSignal::default(),
            ))),
            steering: Arc::new(std::sync::Mutex::new(None)),
            run_started_ms: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            correction_cancel: Arc::new(std::sync::atomic::AtomicU64::new(u64::MAX)),
            live_claim: Arc::new(std::sync::atomic::AtomicU64::new(u64::MAX)),
            adopted_session: std::sync::Arc::new(std::sync::Mutex::new(None)),
            panel_session: std::sync::Arc::new(std::sync::Mutex::new(None)),
            todos_undone_at_exit: Arc::new(std::sync::atomic::AtomicUsize::new(
                Self::UNDONE_NOT_CAPTURED,
            )),
            tool_captures: Arc::new(Mutex::new(HashMap::new())),
            errors: Arc::new(Mutex::new(Vec::new())),
            compactions: Arc::new(Mutex::new(Vec::new())),
            context_window: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            queued: Arc::new(Mutex::new(PromptQueue::default())),
            rescued_corrections: Arc::new(Mutex::new(Vec::new())),
            retired_plan_entries: Arc::new(Mutex::new(Vec::new())),
            plan_generation: Arc::new(AtomicU64::new(0)),
            overlay_generation: Arc::new(AtomicU64::new(0)),
            todo_graduation_generation: Arc::new(AtomicU64::new(0)),
            tokens: Arc::new(Mutex::new(TokenCounts::default())),
            token_session: Arc::new(Mutex::new(None)),
            render_notify: Arc::new(event_listener::Event::new()),
            current_turn: Arc::new(Mutex::new(None)),
            health: Arc::new(Mutex::new(HealthNotice::Idle)),
            secret_redaction: false,
            retry_lines: Arc::new(Mutex::new(Vec::new())),
            retry_episode: Arc::new(Mutex::new(None)),
            retry_episode_counter: Arc::new(AtomicU64::new(0)),
        }
    }

    /// Publish one claim's retired plan entries for the display's
    /// drain.
    ///
    /// Called at the claim edge — the moment the runner dropped the
    /// entries, before the run that claimed them has reached the
    /// provider — so the display can drop the retired rows while that
    /// run is still in flight. Every entry of one call shares the plan
    /// generation the call stamps, and the wake beside the publication
    /// makes the change read as part of the claim rather than arriving
    /// a frame late.
    pub fn publish_claim_retirements(&self, entries: &[(String, String)]) {
        if entries.is_empty() {
            return;
        }
        let generation = self
            .plan_generation
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
            .saturating_add(1);
        let mut published = recover(&self.retired_plan_entries);
        published.extend(entries.iter().map(|(id, subject)| RetiredPlanEntry {
            id: id.clone(),
            subject: subject.clone(),
            generation,
        }));
        drop(published);
        self.render_notify.notify(1);
    }

    /// Snapshot the plan generation a `TodoWrite` graduation enqueues
    /// under.
    ///
    /// The stamp the retirement filter compares against: the rows a
    /// graduation lands carry the age recorded here at the moment the
    /// graduation enters the buffer, so a retirement published after
    /// that moment reads as newer and one published before it reads as
    /// stale — whatever order the frame drains the two in.
    pub fn note_todo_plan_graduated(&self) {
        let generation = self
            .plan_generation
            .load(std::sync::atomic::Ordering::SeqCst);
        self.todo_graduation_generation
            .store(generation, std::sync::atomic::Ordering::SeqCst);
    }

    /// Record that `text` reached a run, as its transcript row will show it.
    ///
    /// The one way a prompt's echo enters the display, and the reason it is a
    /// method rather than a write into a public buffer: the row belongs in
    /// [`graduations`](Self::graduations), where its place among the replies is
    /// decided by when it happened. Held anywhere else it drains on its own
    /// schedule, and a prompt that reached a run a moment after another run
    /// answered would be drawn above that answer — in the transcript, and in
    /// every save taken after it.
    ///
    /// The mode driver calls it at a claim, the one sender of an
    /// unsteered prompt, with the session its save target names at that
    /// moment and the overlay count the state then stands at
    /// ([`overlay_generation`](Self::overlay_generation)) — the two the
    /// display reads to hold a claim made past a transition it has not
    /// taken. A steering offer the display lands on a run already going
    /// goes through [`push_steered`](Self::push_steered) instead, so the
    /// two writers never meet. Survives
    /// [`reset`](TuiObserver::reset) — a prompt sent while a run was
    /// being torn down still has a row owed to it.
    pub fn push_sent(&self, session: uuid::Uuid, text: String) {
        let seq = self
            .event_seq
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let boundary = self
            .overlay_generation
            .load(std::sync::atomic::Ordering::SeqCst);
        recover(&self.graduations).push(Graduation::Sent {
            text,
            steered: false,
            session: Some(session),
            boundary,
            seq,
        });
        self.render_notify.notify(1);
    }

    /// Hold a steered prompt for the transcript until the model reads it.
    ///
    /// The offer was accepted, but acceptance is not reading: the text
    /// waits in the run's steering slot until the loop drains it at its
    /// next turn boundary, and a row in the conversation would claim
    /// the model had already heard words it has not. The text is held
    /// here instead — pinned just above the running turn's timer,
    /// drawn as a user message, kept out of the transcript — until the
    /// turn-start observer graduates it at the boundary that reads it,
    /// where it lands after the tool or reply that was running when it
    /// was sent. A run that ends before any boundary reads it returns
    /// the text through the guidance seam, and the pin empties with
    /// that return; an exit that overtakes the run takes it into the
    /// transcript's waiting rows instead, so typed words never leave
    /// no trace.
    pub fn push_steered(&self, text: String) {
        recover(&self.pending_steers).push(text);
        self.render_notify.notify(1);
    }

    /// Arm secret scrubbing of tool input summaries.
    ///
    /// With this set, the observer masks secret-shaped text in the
    /// one-line input summaries it stashes — the same pattern set the
    /// dispatch pipeline's redacting pass applies to tool output — so
    /// a credential echoed inside a command or file content is
    /// displayed and persisted masked. The default is off: redaction
    /// is the host's choice, made once in the config.
    #[must_use]
    pub fn with_secret_redaction(mut self, enabled: bool) -> Self {
        self.secret_redaction = enabled;
        self
    }

    /// Split this state into an observer and the retained state.
    ///
    /// The two are produced together and share the same underlying
    /// allocations, so they can never drift. Cheap — cloning the
    /// state bumps one reference count per shared buffer and copies
    /// no data.
    #[must_use]
    pub fn into_observer(self) -> (TuiObserver, Self) {
        let observer = TuiObserver {
            state: self.clone(),
            pending_summaries: Mutex::new(HashMap::new()),
            last_counted_turn: Mutex::new(None),
            secret_scrub: self.secret_redaction.then(SecretPatternSet::default_common),
        };
        (observer, self)
    }
}

impl Default for TuiObserverState {
    fn default() -> Self {
        Self::new()
    }
}

/// A [`LoopObserver`] that pushes updates into shared state.
///
/// Constructed via
/// [`TuiObserverState::into_observer`](TuiObserverState::into_observer)
/// and registered with the agent as one of its observers. Every
/// callback writes into the shared state and notifies, so a display
/// sharing those `Arc`s redraws. The observer performs no rendering
/// and no I/O.
pub struct TuiObserver {
    /// The shared state every callback writes into.
    ///
    /// The same allocations the display half holds, cloned from the
    /// state this observer was split from.
    state: TuiObserverState,

    /// The pattern set scrubbing tool input summaries, when the host
    /// armed input redaction.
    ///
    /// The same default set the dispatch pipeline's redacting pass
    /// applies to tool output; `None` leaves summaries verbatim.
    secret_scrub: Option<SecretPatternSet>,

    /// Input summaries keyed by call id, stashed when calls are
    /// received.
    ///
    /// Peeked by the dispatch event, never consumed — retries re-fire
    /// the dispatch, and every attempt renders its summary. Calls the
    /// model emits that are never dispatched (unknown tools appear
    /// only here) would otherwise linger: the stash is dropped
    /// wholesale once [`PENDING_SUMMARY_CAP`] entries accumulate, and
    /// `reset` clears it with the rest.
    pending_summaries: Mutex<HashMap<String, String>>,

    /// The turn whose stream tokens were already accumulated.
    ///
    /// The double-count guard: a turn-end event carrying totals the
    /// stream event already counted is skipped.
    last_counted_turn: Mutex<Option<usize>>,
}

/// Lock a mutex, recovering from poisoning.
///
/// A poisoned lock means some other thread panicked mid-mutation;
/// the data may be stale but the display must keep rendering, so the
/// guard is recovered rather than the poison propagated.
fn recover<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Condense a tool call's input into a glanceable summary.
///
/// Extracts the call's primary value from the full input JSON while
/// it is still in hand, then caps it on a character boundary — a
/// capped bare value stays usable for humanizing, where capped JSON
/// would no longer parse.
fn summarize_input(tool: &str, input: &serde_json::Value) -> String {
    let value = crate::tool_render::display_input(tool, input);
    if value.chars().count() <= SUMMARY_LIMIT {
        return value;
    }
    let truncated: String = value
        .chars()
        .take(SUMMARY_LIMIT.saturating_sub(1))
        .collect();
    format!("{truncated}…")
}

impl TuiObserver {
    /// Wake the display after a mutation.
    ///
    /// A listener registered before the notify observes it; a notify
    /// with no registered listener is dropped — which is why the
    /// app's run loop keeps one listener registered across draws
    /// and event handling. A residual window remains: a mutation
    /// landing in the gap between a fired listener and the loop's
    /// re-registration finds none, and its wake-up is lost — the
    /// shared state already holds the mutation, and the caret's
    /// blink tick forces a frame within half a second, so the cost
    /// is a bounded render delay, never a lost update. Never
    /// blocks either way.
    fn notify(&self) {
        self.state.render_notify.notify(1);
    }

    /// Record a completed tool call and retire its active entry.
    ///
    /// The call id pairs this completion with its dispatch exactly —
    /// same-tool retries and parallel calls included. The retiring
    /// entry's input summary carries forward, so the completed line
    /// can humanize without re-deriving the call's input, and the
    /// dispatch-side capture — when the pipeline installed one —
    /// rides along for the expansion. The loop-detection
    /// fingerprint and any display hint stay out of the recorded
    /// fields.
    pub fn finish_tool(&self, call_id: &str, name: &str, is_error: bool, duration: Duration) {
        let input_summary = {
            let mut tools = recover(&self.state.active_tools);
            tools
                .iter()
                .position(|tool| tool.call_id == call_id)
                .map_or_default(|position| tools.remove(position).input_summary)
        };
        let (full_input, full_output) = {
            let mut captures = recover(&self.state.tool_captures);
            captures
                .remove(call_id)
                .map_or_default(|capture| (capture.input_json, capture.output))
        };
        if name == "TodoWrite" && !is_error {
            self.state.note_todo_plan_graduated();
        }
        let boundary = self
            .state
            .overlay_generation
            .load(std::sync::atomic::Ordering::SeqCst);
        recover(&self.state.graduations).push(Graduation::Tool {
            boundary,
            result: ToolResultDisplay {
                name: name.to_string(),
                call_id: call_id.to_string(),
                is_error,
                duration,
                input_summary,
                output_preview: full_output.clone(),
                full_input,
                full_output,
            },
        });
        self.notify();
    }

    /// Discard the live stream lanes for `turn`.
    ///
    /// Shared by the attempt-reset and transport-fallback cues: both
    /// mean the partially streamed prefix the display holds is dead —
    /// a retry replaces it with a fresh attempt, a fallback with a
    /// non-streaming reply — so neither lane may keep showing it and
    /// neither may graduate. The thinking buffer resets only when it
    /// belongs to `turn`; a buffer left over from an older turn is
    /// the delta handlers' discard to make. The text buffer carries
    /// no turn of its own and always clears.
    fn discard_live_streams(&self, turn: usize) {
        {
            let mut stream = recover(&self.state.thinking);
            if stream.is_living() && stream.turn == turn {
                *stream = ThinkingStream::default();
            }
        }
        recover(&self.state.streaming_text).clear();
    }
}

/// The name this observer reports to the loop.
///
/// Constant so the trait's borrowed-string return needs no
/// per-call construction.
const OBSERVER_NAME: &str = "tui";

impl LoopObserver for TuiObserver {
    fn name(&self) -> &str {
        OBSERVER_NAME
    }

    fn on_text_delta(&self, ctx: &TextDeltaContext) {
        {
            let mut stream = recover(&self.state.thinking);
            if stream.is_living() && !stream.text_began {
                // The reply's own text folds the live reasoning lane
                // to its collapsed row — a living stream folds here,
                // stale or not — and the fold freezes the timer at
                // the thinking phase's end.
                stream.text_began = true;
                stream.text_began_at = Some(Instant::now());
            }
        }
        self.state
            .reply_turn
            .store(ctx.turn, std::sync::atomic::Ordering::SeqCst);
        recover(&self.state.streaming_text).push_str(&ctx.delta);
        self.notify();
    }

    fn on_thinking_delta(&self, ctx: &ThinkingDeltaContext) {
        {
            let mut stream = recover(&self.state.thinking);
            if stream.is_living() && stream.turn != ctx.turn {
                // A stream never spans turns; a turn change with
                // living content means the previous turn's terminal
                // event never arrived — discard rather than splice.
                *stream = ThinkingStream::default();
            }
            if ctx.delta.is_empty() {
                stream.redacted = true;
            } else {
                stream.text.push_str(&ctx.delta);
            }
            stream.turn = ctx.turn;
            stream.began.get_or_insert_with(Instant::now);
        }
        self.notify();
    }

    fn on_response(&self, ctx: &ResponseContext) {
        let thinking = {
            let mut stream = recover(&self.state.thinking);
            if stream.is_living() && stream.turn != ctx.turn {
                // A cancelled run's terminal event may never arrive;
                // its reasoning must not graduate onto another turn's
                // reply.
                *stream = ThinkingStream::default();
                None
            } else {
                stream.take_block(Instant::now())
            }
        };
        if !ctx.text.is_empty() || thinking.is_some() {
            let boundary = self
                .state
                .overlay_generation
                .load(std::sync::atomic::Ordering::SeqCst);
            recover(&self.state.graduations).push(Graduation::Reply {
                boundary,
                text: ctx.text.clone(),
                thinking,
            });
        }
        recover(&self.state.streaming_text).clear();
        self.notify();
    }

    fn on_stream_failure(&self, _ctx: &StreamFailureContext) {
        // The partial reasoning stays in the buffer: a retried attempt
        // resets it at its own cue (`on_attempt_reset`), and a terminal
        // failure's turn end graduates it — a timeout after minutes of
        // reasoning must not erase what the model produced.
        {
            let mut episode = recover(&self.state.retry_episode);
            if episode.is_none() {
                let next = self
                    .state
                    .retry_episode_counter
                    .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                *episode = Some(next);
            }
        }
        let mut health = recover(&self.state.health);
        if !matches!(*health, HealthNotice::Retrying { .. }) {
            *health = HealthNotice::Retrying { attempt: None };
        }
        drop(health);
        self.notify();
    }

    fn on_attempt_reset(&self, ctx: &AttemptResetContext) {
        self.discard_live_streams(ctx.turn);
        let max = loopctl::stream::handler::StreamRetryConfig::default().max_retries;
        let max = usize::try_from(max).unwrap_or(usize::MAX);
        // The retry index the row prints — one less than the 1-indexed
        // attempt the handler reports, clamped to the ladder's budget —
        // is the one number every surface carries; a raw attempt here
        // would read one higher than the row beside it.
        let attempt = ctx.attempt.saturating_sub(1).min(max);
        *recover(&self.state.health) = HealthNotice::Retrying {
            attempt: Some(attempt),
        };
        let episode = recover(&self.state.retry_episode);
        if let Some(episode) = *episode {
            recover(&self.state.retry_lines).push(RetryLine {
                episode,
                text: format!("⟳ connection lost — reconnection attempt {attempt}/{max}"),
            });
        }
        self.notify();
    }

    fn on_pre_compaction(&self, _ctx: &PreCompactionContext) {
        *recover(&self.state.health) = HealthNotice::Compacting {
            began: Instant::now(),
        };
        self.notify();
    }

    fn on_compaction(&self, ctx: &CompactedContext) {
        // The pass settled: the transcript's compacted row is the
        // durable record, and the running notice must yield to it.
        *recover(&self.state.health) = HealthNotice::Idle;
        // The bar must read the compacted figure the moment the pass
        // lands — waiting for the next turn end would leave it pegged
        // at the pre-pass size beside a row that just announced the
        // shrink.
        recover(&self.state.tokens).context_tokens = ctx.tokens_after;
        let pass = self
            .state
            .compaction_passes
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
            .saturating_add(1);
        let seq = self
            .state
            .event_seq
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let boundary = self
            .state
            .overlay_generation
            .load(std::sync::atomic::Ordering::SeqCst);
        recover(&self.state.compactions).push(CompactionEvent {
            pass,
            seq,
            boundary,
            record: compaction_notice(
                ctx.tokens_before,
                ctx.tokens_after,
                ctx.reason,
                ctx.evicted_messages,
                ctx.telemetry.duration,
                ctx.stage
                    .as_deref()
                    .or(ctx.telemetry.compactor_name.as_deref()),
                ctx.telemetry.compression_ratio,
            ),
        });
        self.notify();
    }

    fn on_compaction_failed(&self, ctx: &CompactionFailedContext) {
        // The pass died: the error row is the durable record; the
        // running notice yields the same way the success row makes it.
        *recover(&self.state.health) = HealthNotice::Idle;
        let boundary = self
            .state
            .overlay_generation
            .load(std::sync::atomic::Ordering::SeqCst);
        recover(&self.state.errors).push(RunFailure {
            boundary,
            text: compaction_failure_text(
                ctx.tokens_before,
                ctx.context_window,
                ctx.error.as_deref(),
            ),
        });
        self.notify();
    }

    fn on_transport_fallback(&self, ctx: &TransportFallbackContext) {
        self.discard_live_streams(ctx.turn);
        // The reply arrives unstreamed on another transport; a
        // lingering retrying line would describe a stream that no
        // longer exists.
        *recover(&self.state.health) = HealthNotice::Idle;
        self.notify();
    }

    fn on_tool_call_received(&self, ctx: &ToolCallReceivedContext) {
        let mut summary = summarize_input(&ctx.tool, &ctx.input);
        if let Some(set) = &self.secret_scrub {
            set.scrub(&mut summary);
        }
        let mut stash = recover(&self.pending_summaries);
        if stash.len() >= PENDING_SUMMARY_CAP {
            stash.clear();
        }
        stash.insert(ctx.call_id.clone(), summary);
        drop(stash);
    }

    fn on_tool_pre(&self, ctx: &ToolPreContext) {
        let input_summary = recover(&self.pending_summaries)
            .get(&ctx.tool_call_id)
            .cloned()
            .unwrap_or_default();
        recover(&self.state.active_tools).push(ActiveTool {
            call_id: ctx.tool_call_id.clone(),
            name: ctx.tool.clone(),
            input_summary,
            start: Instant::now(),
        });
        self.notify();
    }

    fn on_tool_post(&self, ctx: &loopctl::observer::ToolPostContext) {
        self.finish_tool(&ctx.tool_call_id, &ctx.tool, ctx.is_error, ctx.duration);
    }

    fn on_stream_success(&self, ctx: &StreamContext) {
        {
            let mut tokens = recover(&self.state.tokens);
            tokens.input = ctx.input_tokens;
            tokens.output = ctx.output_tokens;
            tokens.cumulative_input = tokens.cumulative_input.saturating_add(ctx.input_tokens);
            tokens.cumulative_output = tokens.cumulative_output.saturating_add(ctx.output_tokens);
        }
        *recover(&self.last_counted_turn) = Some(ctx.turn);
        *recover(&self.state.current_turn) = Some(ctx.turn);
        *recover(&self.state.retry_episode) = None;
        let mut health = recover(&self.state.health);
        if matches!(*health, HealthNotice::Retrying { .. }) {
            *health = HealthNotice::Reconnected { at: Instant::now() };
        }
        drop(health);
        self.notify();
    }

    fn on_turn_start(&self, _ctx: &TurnStartContext) {
        let steered = std::mem::take(&mut *recover(&self.state.pending_steers));
        if steered.is_empty() {
            return;
        }
        let session = *self
            .state
            .adopted_session
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let boundary = self
            .state
            .overlay_generation
            .load(std::sync::atomic::Ordering::SeqCst);
        let mut graduations = recover(&self.state.graduations);
        for text in steered {
            let seq = self
                .state
                .event_seq
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            graduations.push(Graduation::Sent {
                text,
                steered: true,
                session,
                boundary,
                seq,
            });
        }
        self.notify();
    }

    fn on_turn_end(&self, ctx: &TurnEndContext) {
        if !ctx.success {
            // A dead turn's partial reply text never graduates — the
            // engine keeps what it salvages and the next turn restarts
            // clean. The reasoning, though, exists only here: what
            // streamed before the cancel is the turn's own record, so
            // it graduates as a partial thinking block instead of
            // vanishing with the run. A retried attempt discarded its
            // dead reasoning at its own cues — the attempt reset or
            // the transport fallback — so this graduation carries only
            // what the turn's last live attempt streamed, and only
            // when it belongs to this turn.
            let thinking = {
                let mut stream = recover(&self.state.thinking);
                if stream.is_living() && stream.turn == ctx.turn {
                    stream.take_block(Instant::now())
                } else {
                    *stream = ThinkingStream::default();
                    None
                }
            };
            recover(&self.state.streaming_text).clear();
            if let Some(block) = thinking {
                let boundary = self
                    .state
                    .overlay_generation
                    .load(std::sync::atomic::Ordering::SeqCst);
                recover(&self.state.graduations).push(Graduation::Reply {
                    boundary,
                    text: String::new(),
                    thinking: Some(block),
                });
            }
        }
        // The turn settled either way; a retry line must not outlive
        // the turn it belonged to — a dead turn's failure surfaces as
        // the run's own error rows. The failure episode closes with
        // it: a later failure opens a fresh reconnection row.
        *recover(&self.state.health) = HealthNotice::Idle;
        *recover(&self.state.retry_episode) = None;
        let already_counted = recover(&self.last_counted_turn).is_some_and(|turn| turn == ctx.turn);
        *recover(&self.state.current_turn) = Some(ctx.turn);
        if ctx.success {
            // Only a successful turn's snapshot publishes: a failed
            // turn's committed-only set is stale the moment the run
            // resolves — the engine commits the salvage after the
            // event — and publishing it would overwrite the larger,
            // later resolution read with an older, smaller history.
            let history = Arc::clone(&ctx.history);
            let passes = self
                .state
                .compaction_passes
                .load(std::sync::atomic::Ordering::SeqCst);
            let boundary = self
                .state
                .overlay_generation
                .load(std::sync::atomic::Ordering::SeqCst);
            recover(&self.state.turn_histories).push(TurnPublication {
                passes,
                history: Arc::clone(&history),
                boundary,
            });
            // Read before the cache's lock: the two are never held together.
            let session = *recover(&self.state.adopted_session);
            *recover(&self.state.machine_history) = Some(MachineHistory {
                session,
                messages: history,
            });
        }
        if let Some(window) = ctx.context_window {
            self.state
                .context_window
                .store(window, std::sync::atomic::Ordering::SeqCst);
        }
        let mut tokens = recover(&self.state.tokens);
        tokens.input = ctx.input_tokens;
        tokens.output = ctx.output_tokens;
        tokens.context_tokens = ctx.context_tokens;
        if !already_counted {
            tokens.cumulative_input = tokens.cumulative_input.saturating_add(ctx.input_tokens);
            tokens.cumulative_output = tokens.cumulative_output.saturating_add(ctx.output_tokens);
        }
        self.notify();
    }

    fn on_run_end(&self, ctx: &RunEndContext) {
        // A cancelled run can drop an in-flight compaction pass — no
        // pass-end cue ever fires — so the running notice must not
        // outlive the run it belonged to. Every other health state
        // already settles at its own cue; this is the belt for the one
        // that cannot.
        *recover(&self.state.health) = HealthNotice::Idle;
        let boundary = self
            .state
            .overlay_generation
            .load(std::sync::atomic::Ordering::SeqCst);
        recover(&self.state.graduations).push(Graduation::RunEnded {
            boundary,
            duration_ms: ctx.duration_ms,
            success: ctx.success,
        });
        self.notify();
    }

    fn reset(&self) {
        recover(&self.state.streaming_text).clear();
        *recover(&self.state.thinking) = ThinkingStream::default();
        // A prompt whose text reached a run owes the transcript a row, and
        // that debt is not run state: the send happened, whatever this reset
        // is clearing away for the next run. Rows of every other kind are the
        // run's own work and go with it.
        recover(&self.state.graduations)
            .retain(|graduation| matches!(graduation, Graduation::Sent { .. }));
        recover(&self.state.active_tools).clear();
        recover(&self.state.errors).clear();
        recover(&self.state.compactions).clear();
        recover(&self.state.retry_lines).clear();
        *recover(&self.state.retry_episode) = None;
        *recover(&self.state.tokens) = TokenCounts::default();
        *recover(&self.state.health) = HealthNotice::Idle;
        recover(&self.pending_summaries).clear();
        *recover(&self.last_counted_turn) = None;
        *recover(&self.state.current_turn) = None;
        self.notify();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use loopctl::compact::CompactReason;

    #[test]
    fn on_run_end_queues_the_run_total_for_the_final_reply() {
        let (observer, state) = TuiObserverState::new().into_observer();
        observer.on_run_end(&RunEndContext::new(true, None, 2, 84_000));
        assert_eq!(
            state.graduations.lock().unwrap().clone(),
            vec![Graduation::RunEnded {
                boundary: 0,
                duration_ms: 84_000,
                success: true,
            }],
            "the run-end event graduates the engine-measured total"
        );
    }

    #[test]
    fn a_held_steer_graduates_at_the_turn_start_and_only_there() {
        // Acceptance parks the text at the edge — no transcript row for
        // words the model has not read — and the turn-start cue, which
        // the loop emits after draining its slot, is the one moment the
        // row is owed: it moves to the ordered lane there, in send
        // order, and the pin empties with the same take.
        let (observer, state) = TuiObserverState::new().into_observer();
        state.push_steered("read this at the boundary".to_string());
        assert!(
            state.graduations.lock().unwrap().is_empty(),
            "an accepted steer holds at the edge, not in the ordered lane"
        );
        observer.on_turn_start(&TurnStartContext {
            turn: 1,
            query: String::new(),
        });
        assert_eq!(
            state.graduations.lock().unwrap().clone(),
            vec![Graduation::Sent {
                text: "read this at the boundary".to_string(),
                steered: true,
                session: None,
                boundary: 0,
                seq: 0,
            }],
            "the boundary that read the words owes the transcript its row"
        );
        assert!(
            state.pending_steers.lock().unwrap().is_empty(),
            "the pin empties with the graduation, so the row cannot land twice"
        );
        observer.on_turn_start(&TurnStartContext {
            turn: 2,
            query: String::new(),
        });
        assert_eq!(
            state.graduations.lock().unwrap().len(),
            1,
            "an empty pin graduates nothing at a later boundary"
        );
    }

    #[test]
    fn compaction_failure_text_names_the_cause_or_the_unfit_pass() {
        let with_cause = compaction_failure_text(
            207_686,
            180_000,
            Some("qa summarizer summarize step failed: error sending request"),
        );
        assert!(
            with_cause.contains("compaction failed at ~207686 of 180000 tokens:"),
            "{with_cause}"
        );
        assert!(
            with_cause.contains("qa summarizer summarize step failed"),
            "the cause reaches the row verbatim: {with_cause}"
        );

        let unfit = compaction_failure_text(9_000, 8_000, None);
        assert!(
            unfit.contains("the pass completed but the history still did not fit"),
            "a causeless failure names its own shape: {unfit}"
        );
    }

    #[test]
    fn the_unfinished_count_keeps_no_answer_apart_from_a_clean_plan() {
        // The session's exit line turns this figure into a claim about
        // the user's plan, so the shared state has to hold "the plan
        // closed clean" apart from "no run ever settled a count" — a
        // driver taken by the exit's bounded join records nothing, and
        // its silence printed as zero would read as the clean verdict
        // over a session the save still carries as unfinished.
        let state = TuiObserverState::new();
        assert_eq!(
            state.todos_undone_captured(),
            None,
            "a fresh state carries no answer"
        );
        state.record_todos_undone(0);
        assert_eq!(
            state.todos_undone_captured(),
            Some(0),
            "a clean plan records a real zero"
        );
        state.record_todos_undone(3);
        assert_eq!(
            state.todos_undone_captured(),
            Some(3),
            "the last settled run's figure wins"
        );
        state.mark_todos_undone_uncaptured();
        assert_eq!(
            state.todos_undone_captured(),
            None,
            "a run cut down before settling answers nothing, even after a \
             run that did settle one"
        );
    }

    #[test]
    fn on_compaction_appends_exactly_one_display_record() {
        let (observer, state) = TuiObserverState::new().into_observer();
        assert!(state.compactions.lock().unwrap().is_empty());
        drop(observer);

        let record = compaction_notice(
            16_686,
            4_231,
            CompactReason::ThresholdExceeded,
            7,
            std::time::Duration::from_millis(312),
            Some("qa"),
            3.9,
        );
        match &record {
            TuiMessage::Compacted {
                tokens_before,
                tokens_after,
                reason,
                evicted,
                duration_ms,
                compactor,
                compression_ratio,
                ..
            } => {
                assert_eq!((*tokens_before, *tokens_after), (16_686, 4_231));
                assert_eq!(reason, "threshold exceeded");
                assert_eq!(*evicted, 7);
                assert_eq!(*duration_ms, 312);
                assert_eq!(compactor.as_deref(), Some("qa"));
                assert_eq!(*compression_ratio, Some(3.9));
            }
            other => panic!("the compaction event becomes a compacted record: {other:?}"),
        }

        let unlabelled = compaction_notice(
            10,
            0,
            CompactReason::Emergency,
            1,
            std::time::Duration::from_millis(5),
            None,
            f64::INFINITY,
        );
        match &unlabelled {
            TuiMessage::Compacted {
                reason,
                compactor,
                compression_ratio,
                ..
            } => {
                assert_eq!(reason, "emergency");
                assert_eq!(compactor.as_deref(), None);
                assert_eq!(*compression_ratio, None, "an infinite ratio is omitted");
            }
            other => panic!("still a compacted record: {other:?}"),
        }
    }

    #[test]
    fn sent_prompts_draw_the_event_counter_in_their_order() {
        // The draw is what lets the display land a prompt after a pass
        // queued before it: each prompt takes the next number off the
        // shared counter as it is queued, never the same one twice.
        let (_observer, state) = TuiObserverState::new().into_observer();
        let session = uuid::Uuid::new_v4();
        state.push_sent(session, "first".to_string());
        state.push_sent(session, "second".to_string());
        let graduations = state
            .graduations
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        assert!(
            graduations.iter().all(|graduation| matches!(
                graduation,
                Graduation::Sent { session: Some(held), .. } if *held == session
            )),
            "each claim carries the session it was made under: {graduations:?}"
        );
        let draws: Vec<u64> = graduations
            .iter()
            .filter_map(|graduation| match graduation {
                Graduation::Sent { seq, .. } => Some(*seq),
                _ => None,
            })
            .collect();
        assert_eq!(draws.len(), 2, "both prompts are queued: {graduations:?}");
        assert!(
            draws[0] < draws[1],
            "the later prompt carries the later draw: {draws:?}"
        );
    }
}
