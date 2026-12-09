//! The observer: loopctl's callbacks turned into records through a handle.
//!
//! [`TelemetryObserver`] implements loopctl's `LoopObserver`, so the host
//! attaches it where it attaches any observer and nothing else in the crate
//! needs to know the loop's shape. It never changes what the loop does and
//! never blocks it: every callback reads a context the loop has already
//! built, takes the state lock only to update the observer's own counters,
//! and offers records through the handle's non-blocking send. With the
//! policy off, every callback returns on one `Option` test; with the detail
//! below a kind's floor, every callback but the deltas and the attempt
//! reset does too — a delta counts and stamps its arrival for the stream's
//! timing whatever the detail, and reads the clock and takes the lock once
//! to do it, and the attempt reset discards a failed attempt's gathered
//! text whatever the detail, under the lock, since it must not flow into
//! the next attempt's records; the compaction, whose floor it shares,
//! invalidates the baseline the same way.

use std::fmt::Debug;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use loopctl::message::{Message, MessagePart};
use loopctl::observer::{
    AttemptResetContext, BudgetWarnContext, CompactedContext, CompactionFailedContext,
    ConvergenceDetectedContext, FallbackContext, GateDecisionContext, LoopDetectedContext,
    LoopObserver, ModelSwitchedContext, PreCompactionContext, RepetitionDetectedContext,
    ResponseContext, RunEndContext, RunStartContext, StreamContext, StreamFailureContext,
    TextDeltaContext, ThinkingDeltaContext, ToolCallReceivedContext, ToolPostContext,
    ToolPreContext, ToolSurfaceContext, TransportFallbackContext, TurnEndContext, TurnStartContext,
};
use loopctl::pricing::PriceTable;
use loopctl::stream::Usage;
use loopctl::tool::permission::GateVerdict;
use serde::Serialize;
use serde_json::{Value, json};

use crate::capture::CaptureStore;
use crate::config::{Capture, ContentPolicy};
use crate::handle::TelemetryHandle;
use crate::record::{Kind, Parts, Recorded};
use crate::recorder::SharedClock;
use crate::redact::{FNV_OFFSET_BASIS, FNV_PRIME, fnv1a64};

/// How long a kind's deltas gather into one record before a later delta closes the window.
///
/// Checked only when a delta arrives: the first delta 250 ms or more after
/// the window opened closes it with what was gathered, and itself starts
/// the next window. Nothing runs on a timer, so a kind that falls silent
/// is closed by the turn's end, or before that by [`DELTA_BYTES`].
const DELTA_WINDOW: Duration = Duration::from_millis(250);

/// The size at which a kind's gathered deltas become a record at once.
///
/// 4 `KiB`: the largest payload a reader wants in one delta record, and the
/// bound a burst of large deltas is cut at whatever the window says.
const DELTA_BYTES: usize = 4096;

/// How dch-loop's permission layer begins a configured rule's denial, as the observer reads it.
///
/// The prefix is shared with dch-loop by word of mouth — the crates may not
/// depend on each other — and pinned on both sides: the layer spells the
/// id after it, and the record carries the id under its own key.
const CONFIG_RULE_DENIAL: &str = "denied by configured rule ";

/// loopctl's callbacks as records, through a [`TelemetryHandle`].
///
/// The one invariant a host relies on: the observer never changes what the
/// loop does and never blocks it. A callback that is not recorded returns
/// on the policy check; one that is reads the context the loop built,
/// updates the observer's own turn state under a lock held briefly, and
/// offers the record or records after the lock is released — the
/// handle's send never waits. Content is the policy's to withhold: a
/// prompt, a response or tool I/O goes into a record only when its class
/// is captured, and the count or hash of what was withheld goes in its
/// place where the shape has one.
pub struct TelemetryObserver {
    /// The handle every record goes through.
    ///
    /// Cheap to clone, and the only way out: the observer never touches a sink
    /// or the recorder thread, so nothing it does can wait on either.
    handle: TelemetryHandle,

    /// The policy read once at construction, as the relay reads it.
    ///
    /// A recorder's policy does not change under it, and the content gates
    /// below consult this copy rather than asking the handle per field.
    policy: ContentPolicy,

    /// A clock of the recorder's kind, for the observer's own timings.
    ///
    /// `new` builds a system clock of its own, whose monotonic zero is
    /// nobody else's; only differences are published, so nothing on the wire
    /// depends on it, and the test constructor `with_clock` is the one that
    /// shares the recorder's clock so a test moves both by hand. Read for
    /// the monotonic reading alone, twice: at
    /// [`TelemetryObserver::on_turn_start`], for the moment the first delta
    /// is measured from, and once per delta, for the window. The observer
    /// stamps no record itself; the wall time on the envelope is the
    /// recorder's.
    clock: SharedClock,

    /// What one turn accumulates: timings, gathered deltas, the model to price by, the history baseline.
    ///
    /// [`LoopObserver`]'s methods take `&self`, so the turn's state sits
    /// behind a lock. Each callback takes it once, for a single statement,
    /// and offers its records after releasing it, so nothing the handle
    /// does waits on this lock; a poisoned lock is recovered rather than
    /// propagated, since a panic in one callback must not fail the next.
    state: Mutex<TurnState>,

    /// The tool calls' captured text, taken at each tool result.
    ///
    /// Set by [`TelemetryObserver::with_captures`]; `None` leaves every
    /// `tool.result` with the hash the engine gives it and no text.
    captures: Option<Arc<CaptureStore>>,
}

/// What one turn accumulates between its start and its end.
///
/// The timings, the delta count and the model are reset at every
/// `on_turn_start`, and everything is cleared by `reset`; the gathered
/// deltas are closed by the turn's end, and the history baseline outlives
/// a turn.
#[derive(Default)]
struct TurnState {
    /// The monotonic reading at `on_turn_start`.
    ///
    /// Where `model.stream`'s time to first delta is measured from — the
    /// start of the turn, which includes context assembly, not the first
    /// byte on the wire.
    turn_started_nanos: Option<u64>,

    /// The monotonic reading at the first text or thinking delta.
    ///
    /// Stamped once a turn, by whichever kind of delta came first; `None`
    /// until then, which is why a stream without deltas reports no time.
    first_delta_nanos: Option<u64>,

    /// The deltas this turn brought, text and thinking alike.
    ///
    /// `model.stream`'s `delta_count`: what the provider sent, whatever the
    /// coalescing made of it.
    delta_count: u64,

    /// The text deltas gathered for the next `model.text_delta`.
    ///
    /// Closed by the window, by the size bound, or by the turn's end.
    text: PendingDelta,

    /// The thinking deltas gathered for the next `model.thinking_delta`.
    ///
    /// Kept apart from the text: the two never share a record, so a reader
    /// sees the model's reasoning and its words as separate streams.
    thinking: PendingDelta,

    /// The model of the last stream success this turn, to price the turn by.
    ///
    /// `TurnEndContext` names no model; `StreamContext` does, and a run
    /// may switch models mid-turn, so the last one that answered is the one
    /// whose price the turn's tokens take. Cleared at the turn's start, so
    /// a turn whose stream failed before any success is priced by no
    /// model at all — never by the turn before's.
    model: Option<String>,

    /// How much of the committed history the sinks have on record.
    ///
    /// What `turn.history` is written against: the next one carries only
    /// what was added, or starts over when this cannot be trusted. A
    /// baseline enters it only once every active sink has written the
    /// history that covered it — confirmed by the recorder, not by the
    /// queue's taking the record.
    history: HistoryBaseline,

    /// The last history queued, by its sequence number, with the baseline it would cover.
    ///
    /// Pending until the recorder says the sinks have written that record: a
    /// history queued behind an undelivered one is a delta over the confirmed
    /// baseline alone, never over a prefix a file may not hold, and replaces
    /// it in the slot — the earlier one's word, when it comes, matches
    /// nothing, promotes nothing and leaves the slot alone, so a newer
    /// pending record, a reset among them, waits for its own word or its
    /// invalidation. Cleared by a compaction: a history computed before it
    /// must not restore the baseline after.
    history_pending: Option<PendingHistory>,
}

/// A history queued and not yet known to be on record in the sinks.
///
/// One slot: the latest history queued, replacing any before it, and read
/// by the gather that finds the recorder's word for its record.
struct PendingHistory {
    /// The record's sequence number, the word the recorder confirms by.
    ///
    /// The process's own number, stamped as the record was queued; a word
    /// about any other record leaves the history pending.
    seq: u64,

    /// The baseline the history covered, promoted once the record is confirmed.
    ///
    /// The confirmed prefix the next delta would start from; until the
    /// promotion, the baseline before it stands.
    baseline: HistoryBaseline,

    /// Whether the history was a reset.
    ///
    /// A reset outstanding is a prefix the sinks may still be about to
    /// replace: until it is confirmed or replaced, every history is a reset
    /// too, since a delta over the confirmed prefix could land behind a
    /// reset that rewrites it.
    reset: bool,
}

/// One kind's deltas gathered into a record.
///
/// The buffer between two `model.*_delta` records: the text so far and
/// when its window opened.
#[derive(Default)]
struct PendingDelta {
    /// The gathered text.
    ///
    /// The deltas concatenated in arrival order; the record's whole payload
    /// and the only figure it carries, so nothing here counts the parts.
    text: String,

    /// When the window opened, in the recorder's monotonic reading.
    ///
    /// A delta arriving 250 ms or more after this closes the window with what
    /// is gathered and opens the next; `None` while nothing is gathered.
    opened_nanos: Option<u64>,
}

/// How much of the committed history the last `turn.history` covered.
///
/// The baseline `history_delta` writes against. A prefix is trusted only
/// while it still chains to what was recorded, message for message, and
/// after a compaction not at all.
#[derive(Default, Clone, PartialEq)]
struct HistoryBaseline {
    /// How many messages of the history were recorded.
    ///
    /// The `from` of the next delta, when the prefix holds.
    len: usize,

    /// Whether the recorded prefix can still be trusted.
    ///
    /// `false` until the first `turn.history` is recorded, after a compaction,
    /// and after a baseline that moved under a turn end. The gate in
    /// [`history_delta`]: `false` makes the next record a reset
    /// whatever the chain says, so a history a compaction shrank is never
    /// read as an addition. Only a `turn.history` that was recorded sets it
    /// back; [`TelemetryObserver::on_compaction`] clears it, as does a turn
    /// end that finds the baseline no longer the one its snapshot took.
    valid: bool,

    /// The chain hash of the recorded messages, each folded over the ones before it.
    ///
    /// [`chain_of`] over the first `len` messages as they were recorded. A
    /// change to any one of them — the first, the last, or one between —
    /// breaks it, where a hash of the two at the ends saw nothing in
    /// between; `None` while nothing is recorded.
    chain: Option<u64>,
}

impl TelemetryObserver {
    /// The observer over `handle`, on a system clock of its own.
    ///
    /// The constructor the host uses. The clock is of the recorder's kind
    /// but not the recorder's: its monotonic zero is its own, and only
    /// differences are published, so nothing on the wire depends on it.
    #[must_use]
    pub fn new(handle: TelemetryHandle) -> Self {
        let policy = handle.policy();
        Self {
            handle,
            policy,
            clock: Arc::new(crate::recorder::SystemClock::default()),
            state: Mutex::new(TurnState::default()),
            captures: None,
        }
    }

    /// The observer that takes each tool result's text from `captures`.
    ///
    /// The store the capture middleware fills around each tool call, as
    /// the binary registers them together on a runner; without it the
    /// observer still records the call and the result's hash, and no text.
    #[must_use]
    pub fn with_captures(mut self, captures: Arc<CaptureStore>) -> Self {
        self.captures = Some(captures);
        self
    }

    /// The observer over `handle` on a clock the caller supplies, for the
    /// tests: the same clock the recorder stamps with, so one hand moves
    /// both.
    ///
    /// [`TelemetryObserver::new`] takes the system clock, which no test can
    /// move; this one takes the test's manual clock, so a test opens and
    /// closes the delta window by advancing it, and proves an off handle
    /// never asked it by the clock's count.
    #[cfg(test)]
    pub(crate) fn with_clock(handle: TelemetryHandle, clock: SharedClock) -> Self {
        let policy = handle.policy();
        Self {
            handle,
            policy,
            clock,
            state: Mutex::new(TurnState::default()),
            captures: None,
        }
    }

    /// The turn state, a poisoned lock notwithstanding.
    ///
    /// The state is counters and buffers the observer rebuilds from the
    /// next context; a panic in one callback must not silence the rest.
    fn state(&self) -> MutexGuard<'_, TurnState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Offer one record, after the policy's own check on its kind; whether the queue took it.
    ///
    /// The check every callback opens with, so an off or lower-detail policy
    /// costs one `Option` test and returns before any lock or clock. `false`
    /// for a kind the policy does not record and for a record a full or
    /// closed queue turned away — the one caller that keeps state against a
    /// record, the history baseline, reads it.
    fn offer(&self, kind: Kind, turn: Option<usize>, call_id: Option<&str>, data: Value) -> bool {
        if !self.handle.records(kind) {
            return false;
        }
        matches!(
            self.handle.record(Parts {
                kind,
                turn,
                call_id,
                span: None,
                data,
            }),
            Recorded::Queued
        )
    }

    /// Flush what a kind has gathered, as one record, if anything.
    ///
    /// Nothing gathered is no record — an empty turn end does not write an
    /// empty delta — and the policy check inside `offer` still applies,
    /// which for a delta kind is the `responses` class of its catalog row.
    fn flush(&self, kind: Kind, turn: Option<usize>, gathered: Option<String>) {
        if let Some(text) = gathered
            && !text.is_empty()
        {
            self.offer(kind, turn, None, json!({ "text": text }));
        }
    }
}

/// The tokens of an exchange, by the names the records spell them.
///
/// One shape for the records the engine's usage feeds — a turn end, a
/// stream success, a run end — so a reader sums the same five keys on each;
/// a response carries only the two its own usage gives, input and output.
fn tokens(input: u64, output: u64, cached_input: u64, cache_write: u64, reasoning: u64) -> Value {
    json!({
        "input": input,
        "output": output,
        "cached_input": cached_input,
        "cache_write": cache_write,
        "reasoning": reasoning,
    })
}

/// A value the configuration file's vocabulary can spell, spelled that way.
///
/// Anything that fails to serialize is its `Debug` string. The serde
/// spelling, where one is derived: a gate verdict, a budget
/// dimension or a stop reason goes into the record under the name it has
/// in the configuration file's vocabulary, not its `Debug` form. A value
/// that derives no `Serialize` takes [`debugged`] instead; the fallback
/// here is for a serialization that fails as it runs, which leaves a
/// readable string in the record rather than failing the callback.
fn spelled<T: Serialize + Debug>(value: &T) -> Value {
    serde_json::to_value(value).unwrap_or_else(|_| Value::String(format!("{value:?}")))
}

/// A value with no serialization, as its `Debug` string.
///
/// The compaction telemetry and the context figure derive no `Serialize`;
/// their `Debug` is a stable enough spelling for a record, and the
/// alternative — a hand-written mirror of loopctl's types — would drift.
fn debugged<T: Debug>(value: &T) -> Value {
    Value::String(format!("{value:?}"))
}

/// Put one key into a record's data, which is always an object.
///
/// The records are built as `json!` objects and completed field by field
/// as the context allows; this is the one inserter, so no record index-
/// assigns into a value that might not be a map.
fn put(data: &mut Value, key: &str, value: Value) {
    if let Some(map) = data.as_object_mut() {
        map.insert(key.to_string(), value);
    }
}

impl LoopObserver for TelemetryObserver {
    fn name(&self) -> &'static str {
        "telemetry"
    }

    fn on_run_start(&self, ctx: &RunStartContext) {
        if !self.handle.records(Kind::RunStart) {
            return;
        }
        // The transcript's session when the host named one: a resumed
        // session's restored id, which the rebuilt engine's own is not.
        let session = self.handle.session_override().unwrap_or(ctx.session_id);
        self.offer(
            Kind::RunStart,
            None,
            None,
            json!({ "session": session.to_string() }),
        );
    }

    fn on_run_end(&self, ctx: &RunEndContext) {
        if !self.handle.records(Kind::RunEnd) {
            return;
        }
        let mut data = json!({
            "success": ctx.success,
            "error": ctx.error,
            "total_turns": ctx.total_turns,
            "duration_ms": ctx.duration_ms,
            "tokens": tokens(
                ctx.input_tokens,
                ctx.output_tokens,
                ctx.cached_input_tokens,
                ctx.cache_write_tokens,
                ctx.reasoning_tokens,
            ),
        });
        if let Some(figure) = &ctx.context_figure {
            put(&mut data, "context_figure", debugged(figure));
        }
        if let Some(input) = &ctx.unfinished_input
            && self.policy.captures(Capture::Prompts)
        {
            put(&mut data, "unfinished_input", json!(input));
        }
        self.offer(Kind::RunEnd, None, None, data);
    }

    fn on_turn_start(&self, ctx: &TurnStartContext) {
        if !self.handle.records(Kind::TurnStart) {
            return;
        }
        let mut state = self.state();
        state.turn_started_nanos = Some(self.clock.monotonic_nanos());
        state.first_delta_nanos = None;
        state.delta_count = 0;
        state.model = None;
        drop(state);
        let mut data = json!({ "turn": ctx.turn });
        if self.policy.captures(Capture::Prompts) {
            put(&mut data, "query", json!(ctx.query));
        } else {
            put(&mut data, "query_chars", json!(ctx.query.chars().count()));
        }
        self.offer(Kind::TurnStart, Some(ctx.turn), None, data);
    }

    fn on_turn_end(&self, ctx: &TurnEndContext) {
        let end = self.handle.records(Kind::TurnEnd);
        if !end && !self.handle.records(Kind::TurnHistory) {
            return;
        }
        let (text, thinking, snapshot) = self.gather_for_end();
        self.finish_turn(
            &TurnEnd {
                turn: ctx.turn,
                success: ctx.success,
                history: ctx.history.as_slice(),
            },
            end.then(|| turn_end_record(ctx, &snapshot)),
            text,
            thinking,
            &snapshot,
        );
    }

    fn on_stream_success(&self, ctx: &StreamContext) {
        if !self.handle.records(Kind::ModelStream) {
            return;
        }
        let (started, first_delta, delta_count) = {
            let mut state = self.state();
            state.model = Some(ctx.model.clone());
            (
                state.turn_started_nanos,
                state.first_delta_nanos,
                state.delta_count,
            )
        };
        let mut data = json!({
            "turn": ctx.turn,
            "model": ctx.model,
            "tokens": tokens(
                ctx.input_tokens,
                ctx.output_tokens,
                ctx.cached_input_tokens,
                ctx.cache_write_tokens,
                ctx.reasoning_tokens,
            ),
            "delta_count": delta_count,
        });
        if let (Some(started), Some(first)) = (started, first_delta) {
            put(
                &mut data,
                "time_to_first_delta_ms",
                json!(first.saturating_sub(started) / 1_000_000),
            );
        }
        self.offer(Kind::ModelStream, Some(ctx.turn), None, data);
    }

    fn on_stream_failure(&self, ctx: &StreamFailureContext) {
        if !self.handle.records(Kind::ModelFailure) {
            return;
        }
        self.offer(
            Kind::ModelFailure,
            Some(ctx.turn),
            None,
            json!({ "turn": ctx.turn, "model": ctx.model, "error": ctx.error.to_string() }),
        );
    }

    fn on_response(&self, ctx: &ResponseContext) {
        if !self.handle.records(Kind::ModelResponse) {
            return;
        }
        let mut data = json!({ "turn": ctx.turn, "text": ctx.text });
        if let Some(usage) = &ctx.usage {
            put(
                &mut data,
                "tokens",
                json!({ "input": usage.input_tokens, "output": usage.output_tokens }),
            );
        }
        self.offer(Kind::ModelResponse, Some(ctx.turn), None, data);
    }

    fn on_text_delta(&self, ctx: &TextDeltaContext) {
        self.delta(Kind::ModelTextDelta, ctx.turn, &ctx.delta, DeltaKind::Text);
    }

    fn on_thinking_delta(&self, ctx: &ThinkingDeltaContext) {
        self.delta(
            Kind::ModelThinkingDelta,
            ctx.turn,
            &ctx.delta,
            DeltaKind::Thinking,
        );
    }

    fn on_attempt_reset(&self, ctx: &AttemptResetContext) {
        {
            let mut state = self.state();
            drop(std::mem::take(&mut state.text));
            drop(std::mem::take(&mut state.thinking));
        }
        if !self.handle.records(Kind::ModelAttemptReset) {
            return;
        }
        self.offer(
            Kind::ModelAttemptReset,
            Some(ctx.turn),
            None,
            json!({ "turn": ctx.turn, "attempt": ctx.attempt }),
        );
    }

    fn on_gate_decision(&self, ctx: &GateDecisionContext) {
        if !self.handle.records(Kind::PermissionDecision) {
            return;
        }
        let decision = &ctx.decision;
        self.offer(
            Kind::PermissionDecision,
            Some(ctx.turn),
            Some(&ctx.call_id),
            json!({
                "turn": ctx.turn,
                "call_id": ctx.call_id,
                "tool": decision.tool,
                "args_digest": decision.args_digest,
                "verdict": spelled(&decision.verdict),
                "rule_id": decision.rule_id,
                "rule_source": spelled(&decision.rule_source),
                "matched_pattern": decision.matched_pattern,
                "configured_rule": decision
                    .reason
                    .as_deref()
                    .and_then(|reason| reason.strip_prefix(CONFIG_RULE_DENIAL)),
                "reason": decision.reason,
                "ts": decision.ts,
            }),
        );
        if denies(decision.verdict) {
            self.offer(
                Kind::ToolDenied,
                Some(ctx.turn),
                Some(&ctx.call_id),
                json!({
                    "call_id": ctx.call_id,
                    "tool": decision.tool,
                    "verdict": spelled(&decision.verdict),
                }),
            );
        }
    }

    fn on_budget_warn(&self, ctx: &BudgetWarnContext) {
        if !self.handle.records(Kind::BudgetWarn) {
            return;
        }
        self.offer(
            Kind::BudgetWarn,
            None,
            None,
            json!({
                "dimension": spelled(&ctx.dimension),
                "spent": ctx.spent,
                "limit": ctx.limit,
            }),
        );
    }

    fn on_tool_call_received(&self, ctx: &ToolCallReceivedContext) {
        if !self.handle.records(Kind::ToolCall) {
            return;
        }
        let mut data = json!({ "turn": ctx.turn, "tool": ctx.tool, "call_id": ctx.call_id });
        if self.policy.captures(Capture::ToolIo) {
            put(&mut data, "input", ctx.input.clone());
        } else {
            let spelled = ctx.input.to_string();
            put(&mut data, "input_bytes", json!(spelled.len()));
            put(
                &mut data,
                "input_hash",
                json!(format!("fnv1a64:{:016x}", fnv1a64(spelled.as_bytes()))),
            );
        }
        self.offer(Kind::ToolCall, Some(ctx.turn), Some(&ctx.call_id), data);
    }

    /// Deliberately silent: the pre-dispatch callback records nothing.
    ///
    /// `tool.call` and `tool.result` bracket the dispatch, and a third
    /// record between them would say nothing they do not: the call carries
    /// the arguments, the result the outcome and the timing.
    fn on_tool_pre(&self, _ctx: &ToolPreContext) {}

    fn on_tool_post(&self, ctx: &ToolPostContext) {
        if !self.handle.records(Kind::ToolResult) {
            return;
        }
        self.tool_result(ToolResultEnd {
            turn: ctx.turn,
            tool: &ctx.tool,
            call_id: &ctx.tool_call_id,
            is_error: ctx.is_error,
            duration_ms: u64::try_from(ctx.duration.as_millis()).unwrap_or(u64::MAX),
            result_hash: ctx.result_hash,
            display_hint: ctx.display_hint.as_ref().map(spelled),
        });
    }

    fn on_pre_compaction(&self, ctx: &PreCompactionContext) {
        if !self.handle.records(Kind::CompactionPre) {
            return;
        }
        self.offer(
            Kind::CompactionPre,
            Some(ctx.turn),
            None,
            json!({
                "turn": ctx.turn,
                "reason": spelled(&ctx.reason),
                "tokens_before": ctx.tokens_before,
                "context_window": ctx.context_window,
                "message_count": ctx.message_count,
            }),
        );
    }

    fn on_compaction(&self, ctx: &CompactedContext) {
        if !self.handle.is_on() {
            return;
        }
        let record = self.handle.records(Kind::CompactionDone).then(|| {
            json!({
                "tokens_before": ctx.tokens_before,
                "tokens_after": ctx.tokens_after,
                "tokens_saved": ctx.tokens_saved,
                "reason": spelled(&ctx.reason),
                "evicted_messages": ctx.evicted_messages,
                "stage": ctx.stage,
                "telemetry": debugged(&ctx.telemetry),
            })
        });
        self.compaction_done(record);
    }

    fn on_compaction_failed(&self, ctx: &CompactionFailedContext) {
        if !self.handle.records(Kind::CompactionFailed) {
            return;
        }
        self.offer(
            Kind::CompactionFailed,
            Some(ctx.turn),
            None,
            json!({
                "turn": ctx.turn,
                "reason": spelled(&ctx.reason),
                "tokens_before": ctx.tokens_before,
                "context_window": ctx.context_window,
                "error": ctx.error,
            }),
        );
    }

    fn on_fallback(&self, ctx: &FallbackContext) {
        if !self.handle.records(Kind::Fallback) {
            return;
        }
        self.offer(
            Kind::Fallback,
            None,
            None,
            json!({ "from": ctx.from, "to": ctx.to }),
        );
    }

    fn on_transport_fallback(&self, ctx: &TransportFallbackContext) {
        if !self.handle.records(Kind::TransportFallback) {
            return;
        }
        self.offer(
            Kind::TransportFallback,
            Some(ctx.turn),
            None,
            json!({ "turn": ctx.turn, "stop_reason": spelled(&ctx.stop_reason) }),
        );
    }

    fn on_repetition_detected(&self, ctx: &RepetitionDetectedContext) {
        if !self.handle.records(Kind::GuardRepetition) {
            return;
        }
        self.offer(
            Kind::GuardRepetition,
            Some(ctx.turn),
            None,
            json!({
                "turn": ctx.turn,
                "period_bytes": ctx.period_bytes,
                "repeats": ctx.repeats,
                "partial_text_bytes": ctx.partial_text_bytes,
            }),
        );
    }

    fn on_model_switched(&self, ctx: &ModelSwitchedContext) {
        if !self.handle.records(Kind::ModelSwitch) {
            return;
        }
        self.offer(
            Kind::ModelSwitch,
            None,
            None,
            json!({ "from": ctx.from, "to": ctx.to }),
        );
    }

    fn on_tool_surface_changed(&self, ctx: &ToolSurfaceContext) {
        if !self.handle.records(Kind::ToolSurface) {
            return;
        }
        self.offer(
            Kind::ToolSurface,
            None,
            None,
            json!({
                "version": ctx.version,
                "added": ctx.added,
                "removed": ctx.removed,
                "changed": ctx.changed,
            }),
        );
    }

    fn on_loop_detected(&self, ctx: &LoopDetectedContext) {
        if !self.handle.records(Kind::LoopDetected) {
            return;
        }
        self.offer(
            Kind::LoopDetected,
            None,
            None,
            json!({ "pattern": ctx.pattern, "repetitions": ctx.repetitions }),
        );
    }

    fn on_convergence_detected(&self, ctx: &ConvergenceDetectedContext) {
        if !self.handle.records(Kind::ConvergenceDetected) {
            return;
        }
        self.offer(
            Kind::ConvergenceDetected,
            None,
            None,
            json!({ "action": ctx.action }),
        );
    }

    fn reset(&self) {
        *self.state() = TurnState::default();
    }
}

/// Which kind of delta a callback gathers.
///
/// The two delta callbacks share one path and differ only in the buffer
/// they fill and the kind they close into.
#[derive(Clone, Copy)]
enum DeltaKind {
    Text,
    Thinking,
}

impl TelemetryObserver {
    /// Note a compaction and write its record.
    ///
    /// The committed history is rewritten from here, so the next
    /// `turn.history` starts over whatever its chain says: the baseline is
    /// marked untrusted before anything else, recorded or not — the
    /// compaction record is no condition for that. The state lock is
    /// released before the record is offered, as every callback's is. The
    /// body of `on_compaction` once the engine's context is unpacked; a
    /// test drives it with no record to prove the invalidation.
    fn compaction_done(&self, record: Option<Value>) {
        {
            let mut state = self.state();
            state.history.valid = false;
            state.history_pending = None;
        }
        if let Some(record) = record {
            self.offer(Kind::CompactionDone, None, None, record);
        }
    }

    /// Write one tool result: the engine's figures, and the result's text when captured.
    ///
    /// The text rides only when the capture holds the call and the policy
    /// captures `tool_io`. The body of `on_tool_post` once the engine's context is unpacked.
    /// The capture is taken by the call id — once, so a result is written
    /// once — and never under the turn state's lock: the store has its own.
    /// With a capture, `result_bytes` is always written and `result` only
    /// under `tool_io`; without one — a call denied above the capture, or
    /// evicted from it — the record carries the engine's hash and nothing
    /// of the text.
    fn tool_result(&self, end: ToolResultEnd<'_>) {
        let captured = self
            .captures
            .as_ref()
            .and_then(|store| store.take(end.call_id));
        let mut data = json!({
            "turn": end.turn,
            "tool": end.tool,
            "is_error": end.is_error,
            "duration_ms": end.duration_ms,
        });
        if let Some(hash) = end.result_hash {
            // The engine's own digest, under a label of its own: it is not
            // an FNV-1a of the result, so it never matches the relay's
            // `fnv1a64:` stand-in for the same field, and a reader must
            // not take it for one.
            put(
                &mut data,
                "result_hash",
                json!(format!("engine:{hash:016x}")),
            );
        }
        if let Some(hint) = end.display_hint {
            put(&mut data, "display_hint", hint);
        }
        if let Some(captured) = &captured {
            put(&mut data, "result_bytes", json!(captured.result_bytes));
            if self.policy.captures(Capture::ToolIo)
                && let Some(text) = captured.result.as_deref()
            {
                put(&mut data, "result", json!(text));
            }
        }
        self.offer(Kind::ToolResult, Some(end.turn), Some(end.call_id), data);
    }

    /// Gather one delta, flushing by the window or the size.
    ///
    /// Every delta of a live recorder counts and stamps the first one, so
    /// `model.stream` reports its time to first delta whatever the detail.
    /// The text is gathered only when the kind is recorded, which for a
    /// delta kind means `responses` is captured — a gathered record is
    /// content, withheld exactly as `model.response` is. What is gathered
    /// closes by the window or the size; one delta can close the old window
    /// and itself fill pieces of the next, and all are then offered, the
    /// older first, after the lock is released.
    fn delta(&self, kind: Kind, turn: usize, text: &str, which: DeltaKind) {
        if !self.handle.is_on() {
            return;
        }
        let now = self.clock.monotonic_nanos();
        let (closed, pieces) = {
            let mut state = self.state();
            state.delta_count = state.delta_count.saturating_add(1);
            if state.first_delta_nanos.is_none() {
                state.first_delta_nanos = Some(now);
            }
            if !self.handle.records(kind) {
                return;
            }
            let pending = match which {
                DeltaKind::Text => &mut state.text,
                DeltaKind::Thinking => &mut state.thinking,
            };
            let closed = if let Some(opened) = pending.opened_nanos
                && Duration::from_nanos(now.saturating_sub(opened)) >= DELTA_WINDOW
            {
                std::mem::take(pending).into_gathered()
            } else {
                None
            };
            if pending.opened_nanos.is_none() {
                pending.opened_nanos = Some(now);
            }
            pending.text.push_str(text);
            // Pieces of the limit as the bytes arrive, each cut at a
            // character boundary and emitted at once, the remainder pending
            // for the window's end or the next piece — never a payload over
            // the limit, and the older window's text first.
            // One walk over the text: each piece copied out once at its
            // boundary, and only the remainder kept — a split-off per piece
            // would copy the whole remaining suffix every time, under the
            // lock every exchange shares.
            let text = std::mem::take(&mut pending.text);
            let mut pieces = Vec::new();
            let mut start = 0;
            while text.len().saturating_sub(start) >= DELTA_BYTES {
                let mut cut = start.saturating_add(DELTA_BYTES);
                while !text.is_char_boundary(cut) {
                    cut = cut.saturating_sub(1);
                }
                pieces.push(text[start..cut].to_owned());
                start = cut;
            }
            text[start..].clone_into(&mut pending.text);
            (closed, pieces)
        };
        self.flush(kind, Some(turn), closed);
        for piece in pieces {
            self.flush(kind, Some(turn), Some(piece));
        }
    }

    /// Read the turn state for its end, under one lock.
    ///
    /// The read yields the gathered deltas and the snapshot the end's records
    /// are written against. The turn end writes up to three records and updates the baseline;
    /// reading the state once is the lock discipline the observer promises,
    /// and the lock is held only across what cannot wait — the queue's one
    /// `try_send` in [`TelemetryObserver::finish_turn`], never a call that
    /// blocks. Whatever moves the state after this read and before that
    /// compare-and-write is what it guards against.
    ///
    /// The recorder's word is matched before the slot is touched: it
    /// promotes the pending record it names and no other, and a word about
    /// an older record leaves a newer pending one — a reset, say — where it
    /// waits, still outstanding, for its own word.
    fn gather_for_end(&self) -> (Option<String>, Option<String>, TurnSnapshot) {
        let mut state = self.state();
        if let Some(delivered) = self.handle.take_history_delivered()
            && state
                .history_pending
                .as_ref()
                .is_some_and(|pending| pending.seq == delivered)
            && let Some(pending) = state.history_pending.take()
        {
            state.history = pending.baseline;
        }
        (
            std::mem::take(&mut state.text).into_gathered(),
            std::mem::take(&mut state.thinking).into_gathered(),
            TurnSnapshot {
                model: state.model.clone(),
                history: state.history.clone(),
            },
        )
    }

    /// Close a turn: its gathered deltas, its `turn.end`, and its history delta when recorded.
    ///
    /// The history delta is written for a successful turn the policy records
    /// history for. The body of [`TelemetryObserver::on_turn_end`] once the engine's
    /// context is unpacked and its record built, so a test that cannot run
    /// the engine drives this same path with a hand-built [`TurnEnd`]. The
    /// gathered deltas go first, so a reader meets them before the end they
    /// belong to, and `offer` applies the policy to each kind. The new
    /// baseline is written only if the state still holds the snapshot this
    /// end was read against — a compaction that landed in between would be
    /// lost to the write, so a moved baseline is marked untrusted instead —
    /// and only if the queue took the history record: a dropped one leaves
    /// the prefix it claimed unrecorded. Either way the next turn starts
    /// over.
    fn finish_turn(
        &self,
        end: &TurnEnd<'_>,
        record: Option<Value>,
        text: Option<String>,
        thinking: Option<String>,
        snapshot: &TurnSnapshot,
    ) {
        self.flush(Kind::ModelTextDelta, Some(end.turn), text);
        self.flush(Kind::ModelThinkingDelta, Some(end.turn), thinking);
        if let Some(record) = record {
            self.offer(Kind::TurnEnd, Some(end.turn), None, record);
        }
        if !end.success || !self.handle.records(Kind::TurnHistory) {
            return;
        }
        let lost = self.handle.take_history_lost();
        let mut state = self.state();
        let outstanding_reset = state
            .history_pending
            .as_ref()
            .is_some_and(|pending| pending.reset);
        let whole = self.handle.lossy_sinks() || lost || outstanding_reset;
        let (data, baseline) = history_delta(end.history, &snapshot.history, &self.policy, whole);
        let reset = data.get("reset").and_then(Value::as_bool).unwrap_or(true);
        let queued = self
            .handle
            .records(Kind::TurnHistory)
            .then(|| {
                self.handle.record_seq(Parts {
                    kind: Kind::TurnHistory,
                    turn: Some(end.turn),
                    call_id: None,
                    span: None,
                    data,
                })
            })
            .flatten();
        if state.history == snapshot.history {
            if let Some(seq) = queued {
                state.history_pending = Some(PendingHistory {
                    seq,
                    baseline,
                    reset,
                });
            } else {
                state.history.valid = false;
            }
        } else {
            state.history.valid = false;
        }
        drop(state);
    }
}

impl PendingDelta {
    /// What was gathered, if anything.
    ///
    /// The text, or `None` when nothing came since the last close — which
    /// spares the turn end an empty record.
    fn into_gathered(self) -> Option<String> {
        (!self.text.is_empty()).then_some(self.text)
    }
}

/// Whether a verdict refuses the call.
///
/// `Deny` outright, and the three ask outcomes that end without a `yes`:
/// the operator denied, the ask went unanswered, or it ran out of time.
/// `Cancelled` is the run ending, not a decision about the call.
fn denies(verdict: GateVerdict) -> bool {
    matches!(
        verdict,
        GateVerdict::Deny
            | GateVerdict::AskDenied
            | GateVerdict::AskUnresolved
            | GateVerdict::AskExpired
    )
}

/// What a tool result tells the observer, once the engine's context is unpacked.
///
/// The fields [`TelemetryObserver::tool_result`] reads off the engine's
/// `ToolPostContext`, which is `#[non_exhaustive]` and built by the engine
/// alone; a test drives the production path with one of these by hand.
struct ToolResultEnd<'a> {
    /// The turn the call ran in.
    ///
    /// The engine's own number, as the context carried it.
    turn: usize,

    /// The tool's name as the engine spells it.
    ///
    /// The registry's own name, carried into the record beside the call id.
    tool: &'a str,

    /// The call id the engine gave the call, the capture's key.
    ///
    /// The id the model named, so the call and its result are matched and
    /// the capture's entry is found.
    call_id: &'a str,

    /// Whether the tool reported the call as failed.
    ///
    /// The dispatch result's own flag, written as it came.
    is_error: bool,

    /// How long the call took, in milliseconds.
    ///
    /// The engine's measurement around the tool, saturating rather than
    /// overflowing a duration past the type.
    duration_ms: u64,

    /// The engine's own digest of the result text, when it took one.
    ///
    /// Not an FNV-1a: the engine hashes a result its own way, and the number
    /// is the engine's, as it handed it over. The observer writes it under
    /// the `engine:` label, never as a `fnv1a64:` figure, since no hash of
    /// that family produces it.
    result_hash: Option<u64>,

    /// The display hint's serde spelling, when the engine gave one.
    ///
    /// How the result should be shown, as the tool declared it; spelled by
    /// serde, the vocabulary a configuration shares.
    display_hint: Option<Value>,
}

/// What a turn end tells the observer, once the engine's context is unpacked.
///
/// The three fields [`TelemetryObserver::finish_turn`] reads off the
/// engine's `TurnEndContext`; that type is `#[non_exhaustive]` with no
/// public constructor, so a test that cannot run the engine builds this by
/// hand and drives the same production path.
struct TurnEnd<'a> {
    /// The turn that ended.
    ///
    /// Numbered from zero within a run, as the context numbers it.
    turn: usize,

    /// Whether the loop committed the turn's messages to the history.
    ///
    /// A failed turn adds no history, whatever the history holds.
    success: bool,

    /// The history as it stands at the end.
    ///
    /// The committed messages in order, exactly what the next `turn.history`
    /// is written against.
    history: &'a [Message],
}

/// What `on_turn_end` reads off the turn state, under one lock.
///
/// The turn end writes up to three records and updates the baseline; the
/// snapshot lets it read the state once, release the lock before the delta
/// and `turn.end` records are offered, and take it again across the
/// history's one non-blocking enqueue and the pending slot's write — the
/// lock discipline the observer promises, as
/// [`TelemetryObserver::gather_for_end`] states it: held only across what
/// cannot wait, never a call that blocks.
struct TurnSnapshot {
    model: Option<String>,
    history: HistoryBaseline,
}

/// The `turn.end` record: the turn's outcome, tokens, stop reason, context, and cost.
///
/// The cost is carried where the curated table prices the turn's model. The
/// context supplies everything but the model, which the snapshot
/// carries from the turn's last stream success; with no model, or no price
/// for it in the table, the two cost fields are left out rather than
/// estimated. The price is figured from the plain input and output counts,
/// so a turn that read from the cache is charged for those tokens at the
/// full input rate.
fn turn_end_record(ctx: &TurnEndContext, snapshot: &TurnSnapshot) -> Value {
    let mut data = json!({
        "turn": ctx.turn,
        "success": ctx.success,
        "error": ctx.error,
        "duration_ms": ctx.duration_ms,
        "tokens": tokens(
            ctx.input_tokens,
            ctx.output_tokens,
            ctx.cached_input_tokens,
            ctx.cache_write_tokens,
            ctx.reasoning_tokens,
        ),
        "stop_reason": spelled(&ctx.stop_reason),
        "context_tokens": ctx.context_tokens,
        "context_window": ctx.context_window,
    });
    if let Some(cost) = cost_of(snapshot, ctx.input_tokens, ctx.output_tokens) {
        put(&mut data, "cost_usd_micro", json!(cost.total_usd_micro));
        put(&mut data, "cost_table_version", json!(cost.table_version));
    }
    data
}

/// What the turn's tokens cost at the snapshot's model, when the curated table prices it.
///
/// `None` when the turn named no model — it streamed no success, or the one
/// it named is priced nowhere — so the record carries no cost fields rather
/// than a figure guessed at another model's rate.
fn cost_of(
    snapshot: &TurnSnapshot,
    input: u64,
    output: u64,
) -> Option<loopctl::pricing::CostBreakdown> {
    let model = snapshot.model.as_deref()?;
    PriceTable::curated().cost(
        model,
        Usage::new(
            u32::try_from(input).unwrap_or(u32::MAX),
            u32::try_from(output).unwrap_or(u32::MAX),
        ),
    )
}

/// The `turn.history` delta against the baseline.
///
/// The three cases: a baseline that cannot be trusted records the whole
/// history with `reset: true`; a history whose recorded prefix still
/// chains to what was recorded records only what was added, with `from`; a
/// prefix that changed without a compaction the observer saw records the
/// whole history again, as a reset. The prefix is checked by [`chain_of`]
/// over its first `len` messages, each by the hash of its serialized form,
/// so a change to any one of them is seen; every message is serialized
/// twice here — once to a value for the record, once to text for the chain.
fn history_delta(
    history: &[Message],
    baseline: &HistoryBaseline,
    policy: &ContentPolicy,
    whole: bool,
) -> (Value, HistoryBaseline) {
    let serialized: Vec<Value> = history.iter().map(spelled).collect();
    let prefix_holds = serialized.get(..baseline.len).and_then(chain_of) == baseline.chain;
    let next = HistoryBaseline {
        len: history.len(),
        valid: true,
        chain: chain_of(&serialized),
    };
    let shown: Vec<Value> = history
        .iter()
        .zip(&serialized)
        .map(|(message, spelled)| parts_under(message, spelled.clone(), policy))
        .collect();
    if !whole && baseline.valid && prefix_holds {
        let added: Vec<Value> = shown.iter().skip(baseline.len).cloned().collect();
        (
            json!({ "reset": false, "from": baseline.len, "messages": added }),
            next,
        )
    } else {
        (json!({ "reset": true, "messages": shown }), next)
    }
}

/// The message as its classes allow it on record.
///
/// The history record is of the prompt class, so a policy that captures
/// prompts alone would carry the model's replies and every tool result
/// inside it by the back door. Each part is read under its own class: a
/// user's text or image under `Prompts`, the assistant's text and thinking
/// under `Responses`, a tool call's input and a tool result's output under
/// `ToolIo`; a part whose class is withheld stands in by its bytes, in the
/// part's own shape, so a reader sees that a part was there and how large.
fn parts_under(message: &Message, spelled: Value, policy: &ContentPolicy) -> Value {
    let mut shown = spelled;
    let Some(parts) = shown.get_mut("parts").and_then(Value::as_array_mut) else {
        return shown;
    };
    for (part, slot) in message.parts.iter().zip(parts.iter_mut()) {
        let gate = |slot: &mut Value, class: Capture, fields: &[&str]| {
            if policy.captures(class) {
                return;
            }
            for field in fields {
                let Some(value) = slot.get_mut(field) else {
                    continue;
                };
                let bytes = value
                    .as_str()
                    .map_or_else(|| value.to_string().len(), str::len);
                *value = json!({ "withheld": true, "bytes": bytes });
            }
        };
        let user = matches!(message.role, loopctl::message::Role::User);
        match part {
            MessagePart::Text { .. } => {
                let class = if user {
                    Capture::Prompts
                } else {
                    Capture::Responses
                };
                gate(slot, class, &["text"]);
            }
            MessagePart::Image { .. } => gate(slot, Capture::Prompts, &["source"]),
            MessagePart::Thinking { .. } => {
                gate(slot, Capture::Responses, &["text", "redacted", "signature"]);
            }
            MessagePart::ToolCall { .. } => gate(slot, Capture::ToolIo, &["input"]),
            MessagePart::ToolResult { .. } => gate(slot, Capture::ToolIo, &["output"]),
            _ => {
                let bytes = slot.to_string().len();
                *slot = json!({ "withheld": true, "bytes": bytes });
            }
        }
    }
    shown
}

/// The chain hash of `messages`: each one's own hash folded over the chain of the ones before.
///
/// FNV-1a over the bytes of every message's hash in order, so the chain
/// changes when any message changes, when one is inserted or removed, and
/// when two trade places — where a hash of the two at the ends saw nothing
/// in between. `None` for no message, the chain of an empty history.
fn chain_of(messages: &[Value]) -> Option<u64> {
    let chain = messages.iter().fold(FNV_OFFSET_BASIS, |chain, message| {
        let hash = fnv1a64(message.to_string().as_bytes());
        hash.to_be_bytes().into_iter().fold(chain, |chain, byte| {
            (chain ^ u64::from(byte)).wrapping_mul(FNV_PRIME)
        })
    });
    (!messages.is_empty()).then_some(chain)
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::time::Duration;

    use loopctl::engine::{BareLoop, Loop, RunConfig};
    use loopctl::error::LoopError;
    use loopctl::managers::LoopManagers;
    use loopctl::observer::LoopObserver;
    use loopctl::stream::Usage;
    use loopctl::testing::{MockApiClient, MockTool};
    use loopctl::tool::ToolRegistry;
    use loopctl::tool::permission::{GateDecision, GateRuleSource, GateVerdict};

    use proptest::prelude::*;

    use super::*;
    use crate::config::{Detail, TelemetryOptions};
    use crate::record::Record;
    use crate::recorder::Recorder;
    use crate::test_support::{
        Behaviour, Gate, ManualClock, RecordingSink, SESSION_X, SESSION_Y, SharedSink, text_turn,
        tool_turn, wait_until,
    };

    /// The default capture set, for the pins that want content recorded.
    const ALL: [Capture; 4] = [
        Capture::Prompts,
        Capture::Responses,
        Capture::ToolIo,
        Capture::Env,
    ];

    /// An observer over a live recorder at `detail` with `capture`, on a
    /// manual clock shared with the recorder, and the sink it writes to.
    fn observer_at(
        detail: Detail,
        capture: &[Capture],
    ) -> (
        TelemetryObserver,
        TelemetryHandle,
        Arc<RecordingSink>,
        ManualClock,
    ) {
        let (clock, control) = ManualClock::shared();
        let sink = Arc::new(RecordingSink::new("observer"));
        let options = TelemetryOptions {
            policy: ContentPolicy {
                detail,
                capture: capture.iter().copied().collect(),
            },
            snapshot_secs: 0,
            ..TelemetryOptions::defaults()
        };
        let (handle, join) = Recorder::spawn_for_test(
            &options,
            vec![Box::new(SharedSink(Arc::clone(&sink)))],
            Arc::clone(&clock),
            None,
        );
        std::mem::forget(join);
        (
            TelemetryObserver::with_clock(handle.clone(), clock),
            handle,
            sink,
            control,
        )
    }

    /// Everything the sink holds once the recorder has drained.
    fn recorded(handle: &TelemetryHandle, sink: &Arc<RecordingSink>) -> Vec<Record> {
        assert!(
            handle.shutdown(Duration::from_secs(1)).flushed,
            "the recorder drained"
        );
        sink.records()
    }

    /// The records of one kind.
    fn of_kind(records: &[Record], kind: Kind) -> Vec<&Record> {
        records
            .iter()
            .filter(|record| record.kind == kind)
            .collect()
    }

    /// A recorder at `full` with every class captured, over a recording
    /// sink on a fresh manual clock: the handle, the shared clock, the
    /// thread and the sink, for the pins that run the mock engine.
    fn real_run_recorder() -> (
        TelemetryHandle,
        SharedClock,
        Option<std::thread::JoinHandle<()>>,
        Arc<RecordingSink>,
    ) {
        let (clock, _control) = ManualClock::shared();
        let sink = Arc::new(RecordingSink::new("observer"));
        let options = TelemetryOptions {
            policy: ContentPolicy::with_default_capture(Detail::Full),
            snapshot_secs: 0,
            ..TelemetryOptions::defaults()
        };
        let (handle, join) = Recorder::spawn_for_test(
            &options,
            vec![Box::new(SharedSink(Arc::clone(&sink)))],
            Arc::clone(&clock),
            None,
        );
        (handle, clock, join, sink)
    }

    /// Run the mock engine once with `observer` attached as the host
    /// attaches it: `client`'s responses answer the run in order, over a
    /// registry that holds the `echo` tool.
    async fn mock_run(client: MockApiClient, observer: Arc<TelemetryObserver>) {
        let registry = ToolRegistry::new();
        registry.register(MockTool::new("echo", "echoes the text").with_result("hi"));
        let mut managers = LoopManagers::new();
        managers.register_observer(observer as Arc<dyn LoopObserver>);
        let mut engine = BareLoop::new_with_managers(
            Arc::new(client),
            registry,
            loopctl::config::SessionConfig::default(),
            managers,
        );
        let run = engine.run("say hi", &RunConfig::default()).await;
        assert!(
            run.is_ok(),
            "the run completes over the mock: {:?}",
            run.as_ref().err()
        );
    }

    /// A history of `count` user messages, each distinct.
    /// End one turn through the observer with `history`, as a run's turn ends.
    fn end_turn(observer: &TelemetryObserver, turn: usize, history: &[Message]) {
        observer.on_turn_start(&turn_start());
        let (text, thinking, snapshot) = observer.gather_for_end();
        observer.finish_turn(
            &TurnEnd {
                turn,
                success: true,
                history,
            },
            Some(turn_end_shaped(turn, true, &snapshot)),
            text,
            thinking,
            &snapshot,
        );
    }

    /// A turn end of no turn, queued after a history to prove the history's batch was dispatched.
    fn trailing_turn_end() -> crate::record::Parts<'static> {
        crate::record::Parts {
            kind: Kind::TurnEnd,
            turn: None,
            call_id: None,
            span: None,
            data: serde_json::json!({}),
        }
    }

    fn history(count: usize) -> Vec<Message> {
        (0..count)
            .map(|index| Message::user(format!("message {index}")))
            .collect()
    }

    fn run_start() -> RunStartContext {
        RunStartContext {
            session_id: SESSION_X,
        }
    }

    /// `SESSION_X` as the scripted sink spells a rekey's session.
    fn session_x() -> String {
        SESSION_X.to_string()
    }

    /// `SESSION_Y` as the scripted sink spells a rekey's session.
    fn session_y() -> String {
        SESSION_Y.to_string()
    }

    #[test]
    fn a_prompts_only_history_withholds_a_thinking_parts_signature_with_its_text() {
        // A signed thinking part in the prompt's history: under prompts
        // alone, the local `turn.history` gates the part as the export
        // does — its text, its redacted payload and its signature, the
        // response's every one of them. An unsigned part is unchanged by
        // the gate's third name, and a history under Responses captured
        // keeps the signature.
        let (observer, handle, sink, _clock) = observer_at(Detail::Full, &[Capture::Prompts]);
        let mut signed = Message::assistant("");
        signed.parts = vec![MessagePart::Thinking {
            text: "a plan".to_owned(),
            signature: Some("sig-abc".to_owned()),
            redacted: None,
        }];
        let mut unsigned = Message::assistant("");
        unsigned.parts = vec![MessagePart::Thinking {
            text: "another plan".to_owned(),
            signature: None,
            redacted: None,
        }];
        observer.on_run_start(&run_start());
        observer.on_turn_start(&turn_start());
        let (text, thinking, snapshot) = observer.gather_for_end();
        observer.finish_turn(
            &TurnEnd {
                turn: 1,
                success: true,
                history: &[signed, unsigned],
            },
            Some(turn_end_shaped(1, true, &snapshot)),
            text,
            thinking,
            &snapshot,
        );
        let records = recorded(&handle, &sink);
        let histories = of_kind(&records, Kind::TurnHistory);
        let parts = histories[0].data["messages"][0]["parts"]
            .as_array()
            .expect("the parts stay");
        assert_eq!(
            parts[0],
            json!({ "type": "thinking", "text": { "withheld": true, "bytes": 6 },
                    "signature": { "withheld": true, "bytes": 7 } }),
            "the signature goes with the text under prompts alone: {parts:?}"
        );
        let unsigned = histories[0].data["messages"][1]["parts"]
            .as_array()
            .expect("the parts stay");
        assert_eq!(
            unsigned[0],
            json!({ "type": "thinking", "text": { "withheld": true, "bytes": 12 } }),
            "an unsigned part gains no signature field: {unsigned:?}"
        );
    }

    #[test]
    fn a_history_under_responses_keeps_a_thinking_parts_signature() {
        let (observer, handle, sink, _clock) =
            observer_at(Detail::Full, &[Capture::Prompts, Capture::Responses]);
        let mut signed = Message::assistant("");
        signed.parts = vec![MessagePart::Thinking {
            text: "a plan".to_owned(),
            signature: Some("sig-abc".to_owned()),
            redacted: None,
        }];
        observer.on_run_start(&run_start());
        observer.on_turn_start(&turn_start());
        let (text, thinking, snapshot) = observer.gather_for_end();
        observer.finish_turn(
            &TurnEnd {
                turn: 1,
                success: true,
                history: std::slice::from_ref(&signed),
            },
            Some(turn_end_shaped(1, true, &snapshot)),
            text,
            thinking,
            &snapshot,
        );
        let records = recorded(&handle, &sink);
        let histories = of_kind(&records, Kind::TurnHistory);
        assert_eq!(
            histories[0].data["messages"][0]["parts"][0]["signature"],
            json!("sig-abc"),
            "captured Responses keep the signature: {histories:?}"
        );
    }

    #[test]
    fn a_run_start_names_the_transcripts_session_when_the_host_named_one() {
        // A resumed session keeps the restored transcript id while the
        // rebuilt engine mints its own: the host names the transcript's on
        // the handle, and `run.start` publishes that one, so the recorder
        // files the continuation under the restored session. With none
        // named, the engine's, as before.
        let (observer, handle, sink, _clock) = observer_at(Detail::Full, &ALL);
        let restored = uuid::Uuid::from_u128(0x5151);
        handle.set_session_override(Some(restored));
        observer.on_run_start(&run_start());
        handle.set_session_override(None);
        observer.on_run_start(&run_start());
        let records = recorded(&handle, &sink);
        let starts = of_kind(&records, Kind::RunStart);
        assert_eq!(starts.len(), 2, "{records:?}");
        assert_eq!(
            starts[0].data["session"],
            json!(restored.to_string()),
            "the transcript's session: {:?}",
            starts[0]
        );
        assert_eq!(
            starts[1].data["session"],
            json!(run_start().session_id.to_string()),
            "and the engine's once more with none named"
        );
    }

    fn run_end() -> RunEndContext {
        RunEndContext::new(true, None, 3, 4_000)
            .with_usage_totals(800, 90, 100, 0, 40)
            .with_unfinished_input(None)
    }

    fn turn_start() -> TurnStartContext {
        TurnStartContext {
            turn: 1,
            query: "do the thing".to_string(),
        }
    }

    fn stream_success(model: &str) -> StreamContext {
        StreamContext::new(1, model, 800, 90)
    }

    fn stream_failure() -> StreamFailureContext {
        StreamFailureContext {
            turn: 1,
            model: "test-model".to_string(),
            error: LoopError::tool_not_found("no-such-tool", &["read"]),
        }
    }

    fn response() -> ResponseContext {
        ResponseContext {
            turn: 1,
            text: "the answer".to_string(),
            usage: Some(Usage::new(800, 90)),
        }
    }

    fn text_delta(delta: &str) -> TextDeltaContext {
        TextDeltaContext {
            turn: 1,
            delta: delta.to_string(),
        }
    }

    fn thinking_delta(delta: &str) -> ThinkingDeltaContext {
        ThinkingDeltaContext {
            turn: 1,
            delta: delta.to_string(),
        }
    }

    fn attempt_reset() -> AttemptResetContext {
        AttemptResetContext {
            turn: 1,
            attempt: 2,
        }
    }

    fn gate_decision(verdict: GateVerdict) -> GateDecisionContext {
        let mut decision =
            GateDecision::new("Bash", verdict, "allow-echo", GateRuleSource::Middleware);
        decision.args_digest = "digest-7".to_string();
        decision.matched_pattern = Some("echo *".to_string());
        decision.reason = Some("the rule matched".to_string());
        decision.ts = 1_700_000_000_000;
        GateDecisionContext {
            turn: 1,
            call_id: "call_7".to_string(),
            decision,
        }
    }

    fn budget_warn() -> BudgetWarnContext {
        BudgetWarnContext {
            dimension: loopctl::budget::BudgetDimension::Tokens,
            spent: 90_000,
            limit: 100_000,
        }
    }

    fn tool_call_received() -> ToolCallReceivedContext {
        ToolCallReceivedContext {
            turn: 1,
            tool: "Bash".to_string(),
            call_id: "call_7".to_string(),
            input: json!({ "command": "echo hi" }),
        }
    }

    fn fallback() -> FallbackContext {
        FallbackContext {
            from: "primary".to_string(),
            to: "backup".to_string(),
        }
    }

    fn repetition() -> RepetitionDetectedContext {
        RepetitionDetectedContext {
            turn: 1,
            period_bytes: 1_024,
            repeats: 4,
            partial_text_bytes: 512,
        }
    }

    fn model_switched() -> ModelSwitchedContext {
        ModelSwitchedContext {
            from: "primary".to_string(),
            to: "backup".to_string(),
        }
    }

    fn tool_surface() -> ToolSurfaceContext {
        ToolSurfaceContext {
            version: 3,
            added: vec!["read".to_string()],
            removed: vec!["write".to_string()],
            changed: vec!["bash".to_string()],
        }
    }

    fn loop_detected() -> LoopDetectedContext {
        LoopDetectedContext {
            pattern: "edit-then-read".to_string(),
            repetitions: 5,
        }
    }

    fn convergence() -> ConvergenceDetectedContext {
        ConvergenceDetectedContext {
            action: "nudge".to_string(),
        }
    }

    /// One recording callback this crate can call by hand: its name, the
    /// kinds it yields, and the call with a minimal context.
    type Callback = fn(&TelemetryObserver);

    /// The callbacks whose contexts loopctl lets a host build.
    ///
    /// The one list the census reads: a new callback joins here, or in the
    /// engine-driven list beside it, or the census cannot see it.
    fn hand_built_callbacks() -> Vec<(&'static str, Vec<Kind>, Callback)> {
        vec![
            ("on_run_start", vec![Kind::RunStart], |o| {
                o.on_run_start(&run_start());
            }),
            ("on_run_end", vec![Kind::RunEnd], |o| {
                o.on_run_end(&run_end());
            }),
            ("on_turn_start", vec![Kind::TurnStart], |o| {
                o.on_turn_start(&turn_start());
            }),
            ("on_stream_success", vec![Kind::ModelStream], |o| {
                o.on_stream_success(&stream_success("test-model"));
            }),
            ("on_stream_failure", vec![Kind::ModelFailure], |o| {
                o.on_stream_failure(&stream_failure());
            }),
            ("on_response", vec![Kind::ModelResponse], |o| {
                o.on_response(&response());
            }),
            (
                "on_text_delta",
                vec![Kind::TurnStart, Kind::ModelTextDelta],
                |o| {
                    o.on_turn_end_setup();
                    o.on_text_delta(&text_delta("a"));
                    o.on_turn_end_flush();
                },
            ),
            (
                "on_thinking_delta",
                vec![Kind::TurnStart, Kind::ModelThinkingDelta],
                |o| {
                    o.on_turn_end_setup();
                    o.on_thinking_delta(&thinking_delta("t"));
                    o.on_turn_end_flush();
                },
            ),
            ("on_attempt_reset", vec![Kind::ModelAttemptReset], |o| {
                o.on_attempt_reset(&attempt_reset());
            }),
            (
                "on_gate_decision",
                vec![Kind::PermissionDecision, Kind::ToolDenied],
                |o| o.on_gate_decision(&gate_decision(GateVerdict::Deny)),
            ),
            ("on_budget_warn", vec![Kind::BudgetWarn], |o| {
                o.on_budget_warn(&budget_warn());
            }),
            ("on_tool_call_received", vec![Kind::ToolCall], |o| {
                o.on_tool_call_received(&tool_call_received());
            }),
            ("on_fallback", vec![Kind::Fallback], |o| {
                o.on_fallback(&fallback());
            }),
            ("on_repetition_detected", vec![Kind::GuardRepetition], |o| {
                o.on_repetition_detected(&repetition());
            }),
            ("on_model_switched", vec![Kind::ModelSwitch], |o| {
                o.on_model_switched(&model_switched());
            }),
            ("on_tool_surface_changed", vec![Kind::ToolSurface], |o| {
                o.on_tool_surface_changed(&tool_surface());
            }),
            ("on_loop_detected", vec![Kind::LoopDetected], |o| {
                o.on_loop_detected(&loop_detected());
            }),
            (
                "on_convergence_detected",
                vec![Kind::ConvergenceDetected],
                |o| o.on_convergence_detected(&convergence()),
            ),
        ]
    }

    /// The callbacks a host cannot call by hand at this loopctl: their
    /// contexts are `#[non_exhaustive]` with no public constructor, so the
    /// engine alone builds them. The two flagged `true` are seen through a
    /// real run in [`a_real_run_records_its_turns_and_its_tool_results`],
    /// and a third's body — the compaction's — is driven by hand through
    /// `compaction_done`; `on_pre_compaction`, `on_compaction_failed` and
    /// `on_transport_fallback` are not pinned.
    const ENGINE_BUILT: &[(&str, Kind, bool)] = &[
        ("on_turn_end", Kind::TurnEnd, true),
        ("on_tool_post", Kind::ToolResult, true),
        ("on_pre_compaction", Kind::CompactionPre, false),
        ("on_compaction", Kind::CompactionDone, false),
        ("on_compaction_failed", Kind::CompactionFailed, false),
        ("on_transport_fallback", Kind::TransportFallback, false),
    ];

    /// The callbacks that record nothing, and the call that proves it.
    fn silent_callbacks() -> Vec<(&'static str, Callback)> {
        vec![("reset", |o| LoopObserver::reset(o))]
    }

    impl TelemetryObserver {
        /// Start a turn for a delta to belong to, through the real
        /// callback, so an off handle returns before the clock as everywhere.
        fn on_turn_end_setup(&self) {
            self.on_turn_start(&turn_start());
        }

        /// Close whatever the deltas gathered, as `on_turn_end` would.
        fn on_turn_end_flush(&self) {
            self.delta_close_all();
        }

        /// Close whatever the deltas gathered, through the turn end's own
        /// read of the state and the policy check of `flush`.
        fn delta_close_all(&self) {
            let (text, thinking, _snapshot) = self.gather_for_end();
            self.flush(Kind::ModelTextDelta, Some(1), text);
            self.flush(Kind::ModelThinkingDelta, Some(1), thinking);
        }
    }

    #[test]
    fn every_observer_callback_yields_exactly_one_record() {
        // The two lists are the whole surface at this loopctl: 18 the
        // host builds, 6 the engine builds, `reset` and `on_tool_pre`
        // silent — 26 callbacks besides `name`, the trait's own count.
        // Each hand-built callback yields exactly the kinds its row names.
        assert_eq!(
            hand_built_callbacks().len() + ENGINE_BUILT.len() + silent_callbacks().len() + 1,
            26,
            "the lists cover the trait: 18 + 6 + reset + on_tool_pre"
        );
        for (name, expected, call) in hand_built_callbacks() {
            let (observer, handle, sink, _clock) = observer_at(Detail::Full, &ALL);
            call(&observer);
            // The callback's own records: the recorder's are left out, since
            // a run's end forces a metrics snapshot after the `run.end`.
            let records = recorded(&handle, &sink);
            let mut kinds: Vec<Kind> = records
                .iter()
                .filter(|record| !crate::handle::Shared::is_self(record.kind))
                .map(|record| record.kind)
                .collect();
            kinds.sort();
            let mut sorted = expected;
            sorted.sort();
            assert_eq!(kinds, sorted, "{name}: {records:?}");
            for kind in &kinds {
                assert!(
                    kind.is_written_in_this_build(),
                    "{name}: the observer writes {kind:?}, so its row says so"
                );
            }
        }
        for (name, kind, _) in ENGINE_BUILT {
            assert!(
                kind.is_written_in_this_build(),
                "{name}: the engine's callback writes {kind:?}, so its row says so"
            );
        }
        let (observer, handle, sink, _clock) = observer_at(Detail::Full, &ALL);
        for (name, call) in silent_callbacks() {
            call(&observer);
            assert!(recorded(&handle, &sink).is_empty(), "{name} is silent");
        }
    }

    #[tokio::test]
    async fn a_real_run_records_its_turns_and_its_tool_results() {
        // The contexts loopctl builds only in the engine, seen through a
        // real run over the mock client: one tool turn then one text
        // turn, with the observer attached as the host attaches it.
        let (handle, clock, join, sink) = real_run_recorder();
        let observer = Arc::new(TelemetryObserver::with_clock(handle.clone(), clock));
        mock_run(
            MockApiClient::new("test-model").with_responses(vec![tool_turn(), text_turn()]),
            observer,
        )
        .await;
        let records = recorded(&handle, &sink);
        drop(join);
        for (name, kind, proven) in ENGINE_BUILT {
            if *proven {
                assert!(
                    !of_kind(&records, *kind).is_empty(),
                    "{name} records {kind:?} in a real run: {records:?}"
                );
            }
        }
        for kind in [
            Kind::RunStart,
            Kind::TurnStart,
            Kind::ModelStream,
            Kind::TurnHistory,
            Kind::RunEnd,
        ] {
            assert!(
                !of_kind(&records, kind).is_empty(),
                "{kind:?} is recorded: {records:?}"
            );
        }
        let end = of_kind(&records, Kind::TurnEnd);
        assert!(
            end.iter()
                .all(|record| record.data["success"] == json!(true)),
            "{end:?}"
        );
        assert!(
            end.iter()
                .all(|record| record.data["tokens"]["output"].is_u64()),
            "the engine's usage reaches the record: {end:?}"
        );
        let calls = of_kind(&records, Kind::ToolCall);
        let results = of_kind(&records, Kind::ToolResult);
        assert_eq!(calls.len(), 1, "one tool call: {records:?}");
        assert_eq!(results.len(), 1, "one tool result: {records:?}");
        assert_eq!(
            calls[0].call_id.as_deref(),
            Some("call_1"),
            "the call carries the engine's call id"
        );
        assert_eq!(
            results[0].call_id.as_deref(),
            Some("call_1"),
            "and so does its result"
        );
        assert_eq!(
            calls[0].data["tool"],
            json!("echo"),
            "the call names the tool"
        );
        assert_eq!(
            results[0].data["tool"],
            json!("echo"),
            "and so does the result"
        );
        assert_eq!(
            results[0].data["is_error"],
            json!(false),
            "the mock tool answered without error"
        );
        assert!(
            results[0].data["duration_ms"].is_u64(),
            "the engine's duration reaches the record: {results:?}"
        );
        let hash = results[0]
            .data
            .get("result_hash")
            .expect("the mock tool's result carries the engine's digest");
        let digest = loopctl::detection::loop_detector::hash_result("hi")
            .expect("the mock tool's result is not empty");
        assert_ne!(
            fnv1a64(b"hi"),
            digest,
            "the engine's digest of a result is not this crate's FNV-1a of the same text"
        );
        assert_eq!(
            hash,
            &json!(format!("engine:{digest:016x}")),
            "the engine's own digest under a label of its own, never an `fnv1a64:` one: {results:?}"
        );
        let histories = of_kind(&records, Kind::TurnHistory);
        assert!(
            histories
                .iter()
                .all(|record| record.data["messages"].is_array()),
            "every turn's history is an array: {histories:?}"
        );
    }

    #[tokio::test]
    async fn turn_history_carries_only_the_content_its_classes_allow() {
        // The history record is of the prompt class, so a prompts-only
        // policy would carry the model's replies and the tool's result inside
        // it by the back door. A real run — the prompt, a tool call, its
        // result, the answer — under prompts alone: the user's text is on
        // record, and the assistant's text, the call's input and the
        // result's output stand in by their bytes; under every class, all
        // of it is on record.
        for (classes, open) in [(&[Capture::Prompts][..], false), (&ALL[..], true)] {
            let (observer, handle, sink, _clock) = observer_at(Detail::Full, classes);
            mock_run(
                MockApiClient::new("test-model").with_responses(vec![tool_turn(), text_turn()]),
                Arc::new(observer),
            )
            .await;
            let records = recorded(&handle, &sink);
            let histories = of_kind(&records, Kind::TurnHistory);
            assert!(!histories.is_empty(), "{records:#?}");
            let mut saw_prompt = false;
            let mut saw_answer = false;
            let mut saw_call = false;
            let mut saw_result = false;
            for record in &histories {
                for message in record.data["messages"].as_array().into_iter().flatten() {
                    for part in message["parts"].as_array().into_iter().flatten() {
                        match part["type"].as_str().unwrap_or_default() {
                            "text" if message["role"] == "user" => {
                                assert_eq!(
                                    part["text"],
                                    json!("say hi"),
                                    "the prompt, under its class"
                                );
                                saw_prompt = true;
                            }
                            "text" => {
                                if open {
                                    assert_eq!(part["text"], json!("done"), "the answer: {part}");
                                } else {
                                    assert!(
                                        part["text"]["withheld"] == json!(true),
                                        "the answer withheld by its bytes: {part}"
                                    );
                                }
                                saw_answer = open;
                            }
                            "tool_call" => {
                                if open {
                                    assert_eq!(
                                        part["input"],
                                        json!({ "text": "hi" }),
                                        "the call's input: {part}"
                                    );
                                } else {
                                    assert!(
                                        part["input"]["withheld"] == json!(true),
                                        "the call's input withheld by its bytes: {part}"
                                    );
                                }
                                saw_call = open;
                            }
                            "tool_result" => {
                                if open {
                                    assert_eq!(
                                        part["output"],
                                        json!("hi"),
                                        "the result's output: {part}"
                                    );
                                } else {
                                    assert!(
                                        part["output"]["withheld"] == json!(true),
                                        "the result's output withheld by its bytes: {part}"
                                    );
                                }
                                saw_result = open;
                            }
                            _ => {}
                        }
                    }
                }
            }
            assert!(saw_prompt, "the prompt class is on in both arms");
            assert_eq!(
                (saw_answer, saw_call, saw_result),
                (open, open, open),
                "the rest only as their classes allow: {histories:#?}"
            );
            if !open {
                let wire = histories
                    .iter()
                    .map(|r| r.data.to_string())
                    .collect::<String>();
                assert!(
                    !wire.contains("\"done\"") && !wire.contains("\"text\":\"hi\""),
                    "nothing of the withheld parts rides the history: {wire}"
                );
            }
        }
    }

    #[tokio::test]
    async fn on_tool_pre_is_silent_in_a_real_run() {
        // The one callback a host cannot call by hand and that must
        // record nothing: a real run with a tool call produces no record
        // between the call and its result.
        let (handle, clock, join, sink) = real_run_recorder();
        let observer = Arc::new(TelemetryObserver::with_clock(handle.clone(), clock));
        // A tool call, then a text answer.
        mock_run(
            MockApiClient::new("test-model").with_responses(vec![tool_turn(), text_turn()]),
            observer,
        )
        .await;
        let records = recorded(&handle, &sink);
        drop(join);
        let positions: Vec<usize> = records
            .iter()
            .enumerate()
            .filter(|(_, record)| matches!(record.kind, Kind::ToolCall | Kind::ToolResult))
            .map(|(index, _)| index)
            .collect();
        assert_eq!(
            positions.len(),
            2,
            "a call and a result, nothing between: {records:?}"
        );
        assert_eq!(positions[1] - positions[0], 1, "{records:?}");
    }

    #[test]
    fn an_off_handle_makes_every_callback_silent() {
        // A disabled handle: every callback returns on the policy check —
        // no record, and no reading of the clock, which a callback that
        // took the lock would have asked for.
        let (clock, control) = ManualClock::shared();
        let observer = TelemetryObserver::with_clock(TelemetryHandle::disabled(), clock);
        for (_, _, call) in hand_built_callbacks() {
            call(&observer);
        }
        for (_, call) in silent_callbacks() {
            call(&observer);
        }
        observer.delta_close_all();
        assert_eq!(control.reads(), 0, "the clock is never read when off");
    }

    /// Drive a turn end by hand: the engine-only callback, over a history
    /// this test owns, through the production path the callback unpacks its
    /// context into — `gather_for_end` and `finish_turn` — so the baseline
    /// write under test is the one the engine's turn end runs.
    fn turn_end_by_hand(
        observer: &TelemetryObserver,
        turn: usize,
        success: bool,
        history: &[Message],
    ) {
        // A turn ends as a real one would: after the recorder has said the sinks
        // have the history the last turn queued, by its record. Bounded, and the pending record read
        // into a local first, so no state guard is held across the wait; a history
        // no sink takes is never confirmed, and the turn ends over what stands.
        let pending = observer
            .state()
            .history_pending
            .as_ref()
            .map(|pending| pending.seq);
        if let Some(pending_seq) = pending {
            wait_until(Duration::from_secs(5), || {
                observer
                    .handle
                    .history_delivered_seq()
                    .is_some_and(|delivered| delivered >= pending_seq)
            });
        }
        let end = observer.handle.records(Kind::TurnEnd);
        if !end && !observer.handle.records(Kind::TurnHistory) {
            return;
        }
        let (text, thinking, snapshot) = observer.gather_for_end();
        observer.finish_turn(
            &TurnEnd {
                turn,
                success,
                history,
            },
            end.then(|| turn_end_shaped(turn, success, &snapshot)),
            text,
            thinking,
            &snapshot,
        );
        // This turn's own history is left confirmed through the same gather.
        let pending = observer
            .state()
            .history_pending
            .as_ref()
            .map(|pending| pending.seq);
        if let Some(pending_seq) = pending {
            wait_until(Duration::from_secs(5), || {
                observer
                    .handle
                    .history_delivered_seq()
                    .is_some_and(|delivered| delivered >= pending_seq)
            });
            let _ = observer.gather_for_end();
        }
    }

    /// The `turn.end` data for a hand-driven turn end, shaped as the
    /// engine's context shapes it; `turn_end_record` needs the context
    /// itself, which only the engine builds.
    fn turn_end_shaped(turn: usize, success: bool, _snapshot: &TurnSnapshot) -> Value {
        json!({
            "turn": turn,
            "success": success,
            "error": null,
            "duration_ms": 1_200,
            "tokens": tokens(800, 90, 100, 0, 40),
            "stop_reason": "EndTurn",
            "context_tokens": 7_000,
            "context_window": 200_000,
        })
    }

    #[test]
    fn turn_history_carries_only_the_messages_added_since_the_previous_turn() {
        // Three turns appending 2, 2 and 3 messages: the first history is
        // a reset with both messages, the next carries two from 2, the last
        // three from 4.
        let (observer, handle, sink, _clock) = observer_at(Detail::Full, &ALL);
        turn_end_by_hand(&observer, 1, true, &history(2));
        turn_end_by_hand(&observer, 2, true, &history(4));
        turn_end_by_hand(&observer, 3, true, &history(7));
        let records = recorded(&handle, &sink);
        let histories = of_kind(&records, Kind::TurnHistory);
        assert_eq!(histories.len(), 3, "{records:?}");
        assert_eq!(
            histories[0].data["reset"],
            json!(true),
            "the first history is a reset"
        );
        assert_eq!(
            histories[0].data["messages"].as_array().map(Vec::len),
            Some(2),
            "both messages, as a reset"
        );
        assert_eq!(
            histories[1].data["reset"],
            json!(false),
            "the second is a delta"
        );
        assert_eq!(
            histories[1].data["from"],
            json!(2),
            "from the two already recorded"
        );
        assert_eq!(
            histories[1].data["messages"].as_array().map(Vec::len),
            Some(2),
            "the two added since the previous turn end"
        );
        assert_eq!(
            histories[1].data["messages"][0]["parts"][0]["text"],
            json!("message 2"),
            "and the first of them is the second message"
        );
        assert_eq!(
            histories[2].data["from"],
            json!(4),
            "the third from the four recorded before it"
        );
        assert_eq!(
            histories[2].data["messages"].as_array().map(Vec::len),
            Some(3),
            "the three added since the turn before"
        );
    }

    #[test]
    fn an_invalid_baseline_resets_the_history_whatever_the_anchors() {
        // What a compaction leaves behind: the baseline marked invalid,
        // so the next history starts over even when the prefix is intact.
        let (observer, handle, sink, _clock) = observer_at(Detail::Full, &ALL);
        turn_end_by_hand(&observer, 1, true, &history(6));
        observer.state().history.valid = false;
        turn_end_by_hand(&observer, 2, true, &history(6));
        let records = recorded(&handle, &sink);
        let histories = of_kind(&records, Kind::TurnHistory);
        assert_eq!(histories.len(), 2, "one history per turn end");
        assert_eq!(histories[1].data["reset"], json!(true), "{histories:?}");
        assert_eq!(
            histories[1].data["messages"].as_array().map(Vec::len),
            Some(6),
            "the whole history again, as a reset"
        );
    }

    #[test]
    fn a_rewritten_prefix_resets_without_a_compaction_event() {
        let (observer, handle, sink, _clock) = observer_at(Detail::Full, &ALL);
        turn_end_by_hand(&observer, 1, true, &history(3));
        let mut rewritten = history(4);
        rewritten[0] = Message::user("a different first message");
        turn_end_by_hand(&observer, 2, true, &rewritten);
        let records = recorded(&handle, &sink);
        let histories = of_kind(&records, Kind::TurnHistory);
        assert_eq!(histories.len(), 2, "one history per turn end");
        assert_eq!(
            histories[1].data["reset"],
            json!(true),
            "the first message changed"
        );
        assert!(
            histories[1].data.get("from").is_none(),
            "a reset carries no `from`"
        );
    }

    #[test]
    fn a_rewritten_middle_message_resets_without_a_compaction_event() {
        // The chain covers every recorded message: a change to one between
        // the first and the last is seen, where two hashes at the ends let
        // it through as an addition and left the reader a stale middle.
        let (observer, handle, sink, _clock) = observer_at(Detail::Full, &ALL);
        turn_end_by_hand(&observer, 1, true, &history(3));
        let mut rewritten = history(4);
        rewritten[1] = Message::user("a different middle message");
        turn_end_by_hand(&observer, 2, true, &rewritten);
        let records = recorded(&handle, &sink);
        let histories = of_kind(&records, Kind::TurnHistory);
        assert_eq!(histories.len(), 2, "one history per turn end");
        assert_eq!(
            histories[1].data["reset"],
            json!(true),
            "the middle message changed"
        );
        assert_eq!(
            histories[1].data["messages"][1]["parts"][0]["text"],
            json!("a different middle message"),
            "and the record carries the rewritten history"
        );
    }

    #[test]
    fn a_shrunk_history_resets_without_a_compaction_event() {
        // A prune that shortens the history below the recorded prefix
        // cannot carry its anchors; the next history is a reset.
        let (observer, handle, sink, _clock) = observer_at(Detail::Full, &ALL);
        turn_end_by_hand(&observer, 1, true, &history(5));
        turn_end_by_hand(&observer, 2, true, &history(2));
        let records = recorded(&handle, &sink);
        let histories = of_kind(&records, Kind::TurnHistory);
        assert_eq!(histories[1].data["reset"], json!(true), "{histories:?}");
    }

    #[test]
    fn a_failed_turn_end_adds_only_what_was_committed() {
        let (observer, handle, sink, _clock) = observer_at(Detail::Full, &ALL);
        turn_end_by_hand(&observer, 1, true, &history(2));
        turn_end_by_hand(&observer, 2, false, &history(1));
        let records = recorded(&handle, &sink);
        assert_eq!(
            of_kind(&records, Kind::TurnEnd).len(),
            2,
            "both turn ends land"
        );
        assert_eq!(
            of_kind(&records, Kind::TurnHistory).len(),
            1,
            "a failed turn adds no history"
        );
        assert_eq!(
            of_kind(&records, Kind::TurnEnd)[1].data["success"],
            json!(false),
            "the second turn failed"
        );
    }

    #[test]
    fn unfinished_input_is_written_only_under_the_prompts_class() {
        // `run.end`'s `unfinished_input` — the words a run never got to — is
        // content the catalog has no field gate for, so the observer gates
        // it itself: under the prompt class it is written, and without the
        // class the field is absent, at `full` as at every detail.
        for prompts in [false, true] {
            let (clock, _control) = ManualClock::shared();
            let sink = Arc::new(RecordingSink::new("unfinished"));
            let mut policy = ContentPolicy {
                detail: Detail::Full,
                capture: std::collections::BTreeSet::new(),
            };
            if prompts {
                policy.capture.insert(Capture::Prompts);
            }
            let options = TelemetryOptions {
                policy,
                snapshot_secs: 0,
                ..TelemetryOptions::defaults()
            };
            let (handle, join) = Recorder::spawn_for_test(
                &options,
                vec![Box::new(SharedSink(Arc::clone(&sink)))],
                Arc::clone(&clock),
                None,
            );
            let observer = TelemetryObserver::new(handle.clone());
            observer.on_run_end(
                &RunEndContext::new(true, None, 3, 4_000)
                    .with_unfinished_input(Some("MARKER-UNFINISHED".to_owned())),
            );
            let records = recorded(&handle, &sink);
            drop(join);
            let ends = of_kind(&records, Kind::RunEnd);
            let [end] = ends.as_slice() else {
                panic!("one run.end: {records:#?}")
            };
            assert_eq!(
                end.data.get("unfinished_input").is_some(),
                prompts,
                "prompts {prompts}: {end:#?}"
            );
        }
    }

    #[test]
    fn turn_end_carries_the_engine_tokens_and_stop_reason_in_a_real_run() {
        // The figures the engine reports reach `turn.end` untouched —
        // pinned through the real run above; here the shape is read back
        // from one more run with usage the mock sets.
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("a runtime");
        let (handle, clock, join, sink) = real_run_recorder();
        let observer = Arc::new(TelemetryObserver::with_clock(handle.clone(), clock));
        let client = MockApiClient::new("aion-2-0")
            .with_text_response("hello")
            .with_usage(Usage::new(800, 90));
        rt.block_on(mock_run(client, observer));
        let records = recorded(&handle, &sink);
        drop(join);
        let end = of_kind(&records, Kind::TurnEnd);
        assert_eq!(end.len(), 1, "{records:?}");
        assert_eq!(end[0].data["tokens"]["input"], json!(800), "{end:?}");
        assert_eq!(
            end[0].data["tokens"]["output"],
            json!(90),
            "the engine's output tokens reach the record"
        );
        // The serde name, which `StreamStopReason` spells as its variant.
        assert_eq!(end[0].data["stop_reason"], json!("EndTurn"), "{end:?}");
        assert!(
            end[0].data["cost_usd_micro"]
                .as_u64()
                .is_some_and(|cost| cost > 0),
            "a priced model brings its cost: {end:?}"
        );
        assert!(
            end[0].data["cost_table_version"].is_string(),
            "and the table's version names the price's source"
        );
    }

    #[test]
    fn an_unpriced_model_records_no_cost_fields() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("a runtime");
        let (handle, clock, join, sink) = real_run_recorder();
        let observer = Arc::new(TelemetryObserver::with_clock(handle.clone(), clock));
        let client = MockApiClient::new("no-such-model").with_text_response("hello");
        rt.block_on(mock_run(client, observer));
        let records = recorded(&handle, &sink);
        drop(join);
        let end = of_kind(&records, Kind::TurnEnd);
        assert_eq!(end.len(), 1, "{records:?}");
        assert!(
            end[0].data.get("cost_usd_micro").is_none(),
            "absent, not zero: {end:?}"
        );
        assert!(
            end[0].data.get("cost_table_version").is_none(),
            "no table version without a price"
        );
    }

    #[test]
    fn time_to_first_delta_is_measured_from_turn_start() {
        let (observer, handle, sink, clock) = observer_at(Detail::Full, &ALL);
        observer.on_turn_start(&turn_start());
        clock.advance_nanos(612_000_000);
        observer.on_text_delta(&text_delta("a"));
        clock.advance_nanos(2_388_000_000);
        observer.on_stream_success(&stream_success("test-model"));
        let records = recorded(&handle, &sink);
        let stream = of_kind(&records, Kind::ModelStream);
        assert_eq!(stream.len(), 1, "{records:?}");
        assert_eq!(
            stream[0].data["time_to_first_delta_ms"],
            json!(612),
            "the time to the first delta, from the turn's start"
        );
        assert_eq!(
            stream[0].data["delta_count"],
            json!(1),
            "and one delta was counted"
        );
    }

    #[test]
    fn a_stream_without_deltas_reports_no_time_to_first_delta() {
        let (observer, handle, sink, _clock) = observer_at(Detail::Full, &ALL);
        observer.on_turn_start(&turn_start());
        observer.on_stream_success(&stream_success("test-model"));
        let records = recorded(&handle, &sink);
        let stream = of_kind(&records, Kind::ModelStream);
        assert_eq!(stream.len(), 1, "{records:?}");
        assert!(
            stream[0].data.get("time_to_first_delta_ms").is_none(),
            "no time without a delta"
        );
        assert_eq!(stream[0].data["delta_count"], json!(0), "and none counted");
    }

    #[test]
    fn deltas_are_coalesced_by_time_and_by_size() {
        // A hundred small deltas inside one window are one record of a
        // hundred parts; a burst past 4 KiB is records of at most 4 KiB
        // each; text and thinking never share a record.
        let (observer, handle, sink, _clock) = observer_at(Detail::Full, &ALL);
        observer.on_turn_start(&turn_start());
        for index in 0..100 {
            observer.on_text_delta(&text_delta(&format!("{index},")));
        }
        observer.delta_close_all();
        let records = recorded(&handle, &sink);
        let texts = of_kind(&records, Kind::ModelTextDelta);
        assert_eq!(texts.len(), 1, "one record inside the window: {texts:?}");
        assert_eq!(
            texts[0].data["text"]
                .as_str()
                .map(|t| t.matches(',').count()),
            Some(100),
            "a hundred parts inside the window"
        );

        let (observer, handle, sink, _clock) = observer_at(Detail::Full, &ALL);
        observer.on_turn_start(&turn_start());
        for _ in 0..9 {
            observer.on_text_delta(&text_delta(&"k".repeat(1_024)));
        }
        observer.delta_close_all();
        let records = recorded(&handle, &sink);
        let texts = of_kind(&records, Kind::ModelTextDelta);
        assert_eq!(
            texts.len(),
            3,
            "9 KiB in three records of 4, 4, 1 KiB: {texts:?}"
        );
        for record in &texts {
            let len = record.data["text"].as_str().map_or(0, str::len);
            assert!(len <= DELTA_BYTES, "no record over the bound: {len}");
        }
        assert_eq!(
            texts
                .iter()
                .map(|r| r.data["text"].as_str().map_or(0, str::len))
                .sum::<usize>(),
            9 * 1_024,
            "the burst's bytes all land, over three records"
        );

        let (observer, handle, sink, clock) = observer_at(Detail::Full, &ALL);
        observer.on_turn_start(&turn_start());
        observer.on_text_delta(&text_delta("one"));
        clock.advance_nanos(250_000_000);
        observer.on_text_delta(&text_delta("two"));
        observer.on_thinking_delta(&thinking_delta("think"));
        observer.delta_close_all();
        let records = recorded(&handle, &sink);
        let texts: Vec<String> = of_kind(&records, Kind::ModelTextDelta)
            .iter()
            .map(|r| r.data["text"].as_str().unwrap_or("").to_string())
            .collect();
        assert_eq!(
            texts,
            vec!["one", "two"],
            "a delta after the window closes the one before"
        );
        let thoughts = of_kind(&records, Kind::ModelThinkingDelta);
        assert_eq!(thoughts.len(), 1, "the thinking is its own record");
        assert_eq!(
            thoughts[0].data["text"],
            json!("think"),
            "carrying its text"
        );
    }

    #[test]
    fn a_large_delta_on_the_call_the_window_expires_yields_both_records() {
        // The window closes with what was gathered, and the new delta is
        // itself past the size bound: both leave the state on one call, the
        // older window first, the large one in pieces of the limit with the
        // remainder pending for the turn's end — never one for the other,
        // and never a payload over the limit.
        let (observer, handle, sink, clock) = observer_at(Detail::Full, &ALL);
        observer.on_turn_start(&turn_start());
        observer.on_text_delta(&text_delta("a"));
        clock.advance_nanos(250_000_000);
        let large = "L".repeat(5 * 1_024);
        observer.on_text_delta(&text_delta(&large));
        turn_end_by_hand(&observer, 1, true, &[]);
        let texts: Vec<String> = of_kind(&recorded(&handle, &sink), Kind::ModelTextDelta)
            .iter()
            .map(|r| r.data["text"].as_str().unwrap_or("").to_string())
            .collect();
        let pieces = ["L".repeat(DELTA_BYTES), "L".repeat(5 * 1_024 - DELTA_BYTES)];
        let expected: Vec<String> = std::iter::once("a".to_string()).chain(pieces).collect();
        assert_eq!(
            texts, expected,
            "both, in order, the large one in pieces of the limit"
        );
        assert!(
            texts.iter().all(|text| text.len() <= DELTA_BYTES),
            "no payload over the limit: {:?}",
            texts.iter().map(String::len).collect::<Vec<_>>()
        );
        assert_eq!(
            texts.concat(),
            format!("a{large}"),
            "and nothing of the input is lost"
        );
    }

    #[test]
    fn an_attempt_reset_discards_the_failed_attempts_pending_text() {
        // A delta of a failed attempt still pending when the reset comes is
        // dropped there, before the reset's own record is weighed: the
        // retry's first delta does not join the failed text, so the turn's
        // records carry only what the retry streamed. The same under a
        // policy that records nothing of the reset.
        for classes in [&ALL[..], &[Capture::Responses][..]] {
            let (observer, handle, sink, _clock) = observer_at(Detail::Full, classes);
            observer.on_turn_start(&turn_start());
            observer.on_text_delta(&text_delta("the failed attempt's words"));
            observer.on_attempt_reset(&attempt_reset());
            observer.on_text_delta(&text_delta("the retry's words"));
            turn_end_by_hand(&observer, 1, true, &[]);
            let records = recorded(&handle, &sink);
            let texts: Vec<String> = of_kind(&records, Kind::ModelTextDelta)
                .iter()
                .map(|record| record.data["text"].as_str().unwrap_or_default().to_owned())
                .collect();
            assert_eq!(
                texts,
                vec!["the retry's words".to_owned()],
                "only what the retry streamed, under {classes:?}: {records:#?}"
            );
        }
    }

    #[test]
    fn a_burst_without_responses_captured_records_no_deltas() {
        // The gathered buffer is content too: closed by the window or the
        // size, it is dropped unless `responses` is captured, exactly as
        // the turn-end flush drops it — never written because the kind
        // alone was recorded.
        let (observer, handle, sink, clock) =
            observer_at(Detail::Full, &[Capture::Prompts, Capture::ToolIo]);
        observer.on_turn_start(&turn_start());
        for _ in 0..9 {
            observer.on_text_delta(&text_delta(&"k".repeat(1_024)));
        }
        observer.on_text_delta(&text_delta("late"));
        clock.advance_nanos(250_000_000);
        observer.on_text_delta(&text_delta("later"));
        observer.on_thinking_delta(&thinking_delta(&"t".repeat(5_000)));
        let records = recorded(&handle, &sink);
        assert_eq!(
            of_kind(&records, Kind::ModelTextDelta).len(),
            0,
            "{records:?}"
        );
        assert_eq!(
            of_kind(&records, Kind::ModelThinkingDelta).len(),
            0,
            "no thinking record at lifecycle"
        );
    }

    #[test]
    fn time_to_first_delta_is_reported_at_lifecycle() {
        // `model.stream` is a lifecycle record, and its time to first delta
        // is the provider's, not the content's: stamped at lifecycle even
        // though no delta record is written there.
        let (observer, handle, sink, clock) = observer_at(Detail::Lifecycle, &ALL);
        observer.on_turn_start(&turn_start());
        clock.advance_nanos(612_000_000);
        observer.on_text_delta(&text_delta("a"));
        observer.on_stream_success(&stream_success("test-model"));
        let records = recorded(&handle, &sink);
        let stream = of_kind(&records, Kind::ModelStream);
        assert_eq!(stream.len(), 1, "{records:?}");
        assert_eq!(
            stream[0].data["time_to_first_delta_ms"],
            json!(612),
            "the time to the first delta, from the turn's start"
        );
        assert_eq!(
            stream[0].data["delta_count"],
            json!(1),
            "and one delta was counted"
        );
        assert_eq!(
            of_kind(&records, Kind::ModelTextDelta).len(),
            0,
            "no delta record at lifecycle"
        );
    }

    #[test]
    fn a_baseline_moved_under_a_turn_end_is_marked_untrusted() {
        // The turn end reads the state once (`gather_for_end`) and writes
        // the baseline back later (`finish_turn`); a compaction that lands
        // in between must not be overwritten as trusted. Driven on the
        // production pair with the move between them, as a concurrent
        // callback would leave it.
        let (observer, handle, sink, _clock) = observer_at(Detail::Full, &ALL);
        turn_end_by_hand(&observer, 1, true, &history(3));
        let (text, thinking, snapshot) = observer.gather_for_end();
        observer.state().history.valid = false;
        observer.finish_turn(
            &TurnEnd {
                turn: 2,
                success: true,
                history: &history(5),
            },
            Some(turn_end_shaped(2, true, &snapshot)),
            text,
            thinking,
            &snapshot,
        );
        assert!(
            !observer.state().history.valid,
            "a moved baseline is not trusted"
        );
        turn_end_by_hand(&observer, 3, true, &history(5));
        let records = recorded(&handle, &sink);
        let histories = of_kind(&records, Kind::TurnHistory);
        assert_eq!(histories.len(), 3, "{histories:?}");
        assert_eq!(
            histories[1].data["reset"],
            json!(false),
            "the turn that raced still records the delta it computed against its snapshot"
        );
        assert_eq!(
            histories[2].data["reset"],
            json!(true),
            "so the next turn starts over"
        );
    }

    #[test]
    fn a_turn_end_flushes_the_pending_deltas() {
        let (observer, handle, sink, _clock) = observer_at(Detail::Full, &ALL);
        observer.on_turn_start(&turn_start());
        observer.on_text_delta(&text_delta("held"));
        turn_end_by_hand(&observer, 1, true, &[]);
        let records = recorded(&handle, &sink);
        let text_at = records
            .iter()
            .position(|record| record.kind == Kind::ModelTextDelta)
            .expect("the delta landed");
        let end_at = records
            .iter()
            .position(|record| record.kind == Kind::TurnEnd)
            .expect("the end landed");
        assert!(text_at < end_at, "the delta precedes the end: {records:?}");
    }

    #[test]
    fn content_is_withheld_unless_captured() {
        // At `full` without `prompts`: the query is a count and no history
        // is recorded; without `responses`: no response and no deltas;
        // without `tool_io`: the call's input is a size and a hash.
        let (observer, handle, sink, _clock) =
            observer_at(Detail::Full, &[Capture::Responses, Capture::ToolIo]);
        observer.on_turn_start(&turn_start());
        turn_end_by_hand(&observer, 1, true, &history(2));
        let records = recorded(&handle, &sink);
        let start = of_kind(&records, Kind::TurnStart);
        assert_eq!(
            start[0].data["query_chars"],
            json!(12),
            "the query's length without prompts"
        );
        assert!(start[0].data.get("query").is_none(), "and no query");
        assert_eq!(
            of_kind(&records, Kind::TurnHistory).len(),
            0,
            "no prompts, no history"
        );

        let (observer, handle, sink, _clock) =
            observer_at(Detail::Full, &[Capture::Prompts, Capture::ToolIo]);
        observer.on_response(&response());
        observer.on_text_delta(&text_delta("a"));
        observer.delta_close_all();
        let records = recorded(&handle, &sink);
        assert_eq!(
            of_kind(&records, Kind::ModelResponse).len(),
            0,
            "no response without responses"
        );
        assert_eq!(
            of_kind(&records, Kind::ModelTextDelta).len(),
            0,
            "no responses, no deltas"
        );

        let (observer, handle, sink, _clock) =
            observer_at(Detail::Full, &[Capture::Prompts, Capture::Responses]);
        observer.on_tool_call_received(&tool_call_received());
        let records = recorded(&handle, &sink);
        let call = of_kind(&records, Kind::ToolCall);
        assert_eq!(call.len(), 1, "one call record");
        assert!(
            call[0].data.get("input").is_none(),
            "no input without tool_io"
        );
        assert!(
            call[0].data["input_bytes"].as_u64().is_some_and(|n| n > 0),
            "its byte count instead"
        );
        assert!(
            call[0].data["input_hash"]
                .as_str()
                .is_some_and(|h| h.starts_with("fnv1a64:")),
            "the withheld input's hash"
        );
    }

    /// Drive a tool result by hand: the engine-only callback, through the
    /// production function its context is unpacked into.
    fn tool_post(observer: &TelemetryObserver, call_id: &str, result_hash: Option<u64>) {
        observer.tool_result(ToolResultEnd {
            turn: 1,
            tool: "Bash",
            call_id,
            is_error: false,
            duration_ms: 12,
            result_hash,
            display_hint: None,
        });
    }

    #[test]
    fn tool_result_carries_the_captured_text_when_tool_io_is_captured() {
        // The capture holds the call's text; at `full` with `tool_io` the
        // record carries it beside the engine's hash and the stored length,
        // and the capture is spent. Without `tool_io` the text stays out and
        // the length still says how much there was.
        let store = Arc::new(CaptureStore::new());
        store.record_input("call_1", 1, "Bash", &json!({ "command": "echo hi" }));
        store.record_result("call_1", "hi from the tool", false);
        let (observer, handle, sink, _clock) = observer_at(Detail::Full, &ALL);
        let observer = observer.with_captures(Arc::clone(&store));
        tool_post(&observer, "call_1", Some(7));
        let records = recorded(&handle, &sink);
        let results = of_kind(&records, Kind::ToolResult);
        assert_eq!(results.len(), 1, "{records:?}");
        assert_eq!(
            results[0].data["result"],
            json!("hi from the tool"),
            "the captured text reaches the record under `tool_io`"
        );
        assert_eq!(
            results[0].data["result_bytes"],
            json!(16),
            "the stored text's length"
        );
        assert_eq!(
            results[0].data["result_hash"],
            json!("engine:0000000000000007"),
            "the engine's digest under its own label"
        );
        assert_eq!(
            results[0].call_id.as_deref(),
            Some("call_1"),
            "the result names its call"
        );
        assert!(store.is_empty(), "the capture is taken once");

        let store = Arc::new(CaptureStore::new());
        store.record_input("call_2", 1, "Bash", &json!({}));
        store.record_result("call_2", "hidden", true);
        let (observer, handle, sink, _clock) = observer_at(Detail::Full, &[Capture::Prompts]);
        let observer = observer.with_captures(Arc::clone(&store));
        tool_post(&observer, "call_2", None);
        let records = recorded(&handle, &sink);
        let results = of_kind(&records, Kind::ToolResult);
        assert_eq!(results.len(), 1, "{records:?}");
        assert!(
            results[0].data.get("result").is_none(),
            "no text without tool_io: {results:?}"
        );
        assert_eq!(
            results[0].data["result_bytes"],
            json!(6),
            "the stored length is written without the text"
        );
        assert!(
            results[0].data.get("result_hash").is_none(),
            "no hash came with the result, so none is written"
        );
    }

    #[test]
    fn lifecycle_withholds_the_query_the_input_and_the_result_whatever_is_captured() {
        // The level is the run's shape without its words: every class
        // captured, and still the three fields that carry words are
        // withheld at `lifecycle`, each replaced by the stand-in `full`
        // writes when its class is not captured.
        let store = Arc::new(CaptureStore::new());
        store.record_input("call_7", 1, "Bash", &json!({ "command": "echo hi" }));
        store.record_result("call_7", "hi from the tool", false);
        let (observer, handle, sink, _clock) = observer_at(Detail::Lifecycle, &ALL);
        let observer = observer.with_captures(Arc::clone(&store));
        observer.on_turn_start(&turn_start());
        observer.on_tool_call_received(&tool_call_received());
        tool_post(&observer, "call_7", Some(7));
        let records = recorded(&handle, &sink);
        let starts = of_kind(&records, Kind::TurnStart);
        assert_eq!(starts.len(), 1, "{records:?}");
        assert!(
            starts[0].data.get("query").is_none(),
            "no query at lifecycle, prompts captured: {starts:?}"
        );
        assert!(
            starts[0].data["query_chars"].is_u64(),
            "its length instead: {starts:?}"
        );
        let calls = of_kind(&records, Kind::ToolCall);
        assert_eq!(calls.len(), 1, "{records:?}");
        assert!(
            calls[0].data.get("input").is_none(),
            "no input at lifecycle, tool_io captured: {calls:?}"
        );
        assert!(
            calls[0].data["input_bytes"].is_u64() && calls[0].data["input_hash"].is_string(),
            "its bytes and hash instead: {calls:?}"
        );
        let results = of_kind(&records, Kind::ToolResult);
        assert_eq!(results.len(), 1, "{records:?}");
        assert!(
            results[0].data.get("result").is_none(),
            "no result text though the capture holds it: {results:?}"
        );
        assert_eq!(
            results[0].data["result_bytes"],
            json!(16),
            "the stored length still says how much there was"
        );
    }

    #[test]
    fn a_result_without_a_capture_reports_the_context_hash_only() {
        // A call the capture never held — denied above it, or evicted from
        // it — records the engine's figures and hash, and neither the text
        // nor a length: nothing is invented for a result nobody saw.
        let (observer, handle, sink, _clock) = observer_at(Detail::Lifecycle, &ALL);
        tool_post(&observer, "call_unknown", Some(7));
        let records = recorded(&handle, &sink);
        let results = of_kind(&records, Kind::ToolResult);
        assert_eq!(results.len(), 1, "{records:?}");
        assert_eq!(
            results[0].data["result_hash"],
            json!("engine:0000000000000007"),
            "the engine's digest under its own label"
        );
        assert!(results[0].data.get("result").is_none(), "{results:?}");
        assert!(results[0].data.get("result_bytes").is_none(), "{results:?}");
    }

    #[test]
    fn a_turn_whose_stream_failed_is_priced_by_no_model() {
        // The model a turn is priced by is the turn's own: one that
        // streamed no success carries none forward from the turn before,
        // so its `turn.end` has no cost fields rather than a figure at
        // another model's rate.
        let (observer, _handle, _sink, _clock) = observer_at(Detail::Full, &ALL);
        observer.on_turn_start(&turn_start());
        observer.on_stream_success(&stream_success("aion-2-0"));
        let (_, _, snapshot) = observer.gather_for_end();
        assert!(
            cost_of(&snapshot, 800, 90).is_some(),
            "a turn that streamed a success is priced by its model"
        );
        turn_end_by_hand(&observer, 1, true, &history(2));
        observer.on_turn_start(&turn_start());
        observer.on_stream_failure(&stream_failure());
        let (_, _, snapshot) = observer.gather_for_end();
        assert!(
            cost_of(&snapshot, 800, 90).is_none(),
            "a turn whose stream failed is priced by no model, not the turn before's"
        );
    }

    #[test]
    fn a_compaction_invalidates_the_history_baseline_whatever_its_chain() {
        // The one production site that invalidates the baseline outside a
        // turn end: driven through the function the callback unpacks into,
        // with no record to write, since the engine builds the context.
        let (observer, handle, sink, _clock) = observer_at(Detail::Full, &ALL);
        turn_end_by_hand(&observer, 1, true, &history(3));
        assert!(
            observer.state().history.valid,
            "a recorded turn leaves the baseline trusted"
        );
        observer.compaction_done(None);
        assert!(
            !observer.state().history.valid,
            "the compaction marks the baseline untrusted"
        );
        turn_end_by_hand(&observer, 2, true, &history(3));
        let records = recorded(&handle, &sink);
        let histories = of_kind(&records, Kind::TurnHistory);
        assert_eq!(histories.len(), 2, "no compaction record was asked for");
        assert_eq!(
            histories[1].data["reset"],
            json!(true),
            "so the next turn starts over, chain or no chain: {histories:?}"
        );
    }

    #[test]
    fn a_sink_that_may_lose_batches_gets_whole_histories() {
        // An HTTP-style sink gives batches up on its own time, after the
        // recorder counted them written; the observer's baseline would
        // then lean on a prefix the sink may have dropped, and the next
        // history would be a delta over a gap no reset marks. With such a
        // sink configured, every history is whole; the recorder says so
        // once, from its sinks, and the observer reads it off the handle.
        let (clock, _control) = ManualClock::shared();
        let inner = Arc::new(RecordingSink::new("lossy"));
        let options = TelemetryOptions {
            policy: ContentPolicy {
                detail: Detail::Full,
                capture: ALL.into_iter().collect(),
            },
            snapshot_secs: 0,
            ..TelemetryOptions::defaults()
        };
        let (handle, join) = Recorder::spawn_for_test(
            &options,
            vec![Box::new(Lossy(SharedSink(Arc::clone(&inner))))],
            Arc::clone(&clock),
            None,
        );
        let observer = TelemetryObserver::with_clock(handle.clone(), clock);
        assert!(
            handle.lossy_sinks(),
            "the recorder published what its sinks said of themselves"
        );
        observer.on_turn_start(&turn_start());
        turn_end_by_hand(&observer, 1, true, &history(2));
        observer.on_turn_start(&turn_start());
        turn_end_by_hand(&observer, 2, true, &history(3));
        let records = recorded(&handle, &inner);
        if let Some(join) = join {
            join.join().expect("the recorder exits");
        }
        let histories = of_kind(&records, Kind::TurnHistory);
        assert_eq!(histories.len(), 2, "{records:?}");
        for (at, history) in histories.iter().enumerate() {
            assert_eq!(
                history.data["reset"],
                json!(true),
                "whole, every turn: {histories:?}"
            );
            assert_eq!(
                history.data["messages"].as_array().map(Vec::len),
                Some(at + 2),
                "the whole history as it stood: {histories:?}"
            );
        }
    }

    #[test]
    fn a_history_queued_but_not_delivered_leaves_the_next_a_reset() {
        // The baseline advances on delivery, not on the queue's taking the
        // record: a sink gated before its first write holds the first
        // history in the recorder's queue, undelivered, and the next turn's
        // history is a reset over the baseline that stands confirmed — none.
        // Before, the queue's acceptance was the baseline, and the second
        // history was a delta over a prefix no sink held. Let through, both
        // histories land, the later baseline is confirmed, and the one after
        // is a delta again.
        let (clock, _control) = ManualClock::shared();
        let inner = Arc::new(RecordingSink::new("gated"));
        let gate = Arc::new(crate::test_support::Gate::default());
        inner.set_behaviour(crate::test_support::Behaviour::Block(Arc::clone(&gate)));
        let options = TelemetryOptions {
            policy: ContentPolicy {
                detail: Detail::Full,
                capture: ALL.into_iter().collect(),
            },
            snapshot_secs: 0,
            ..TelemetryOptions::defaults()
        };
        let (handle, join) = Recorder::spawn_for_test(
            &options,
            vec![Box::new(SharedSink(Arc::clone(&inner)))],
            Arc::clone(&clock),
            None,
        );
        let observer = TelemetryObserver::with_clock(handle.clone(), clock);
        observer.on_turn_start(&turn_start());
        turn_end_by_hand(&observer, 1, true, &history(2));
        observer.on_turn_start(&turn_start());
        // Driven without the kit's wait for a delivery: the gate holds this
        // one back on purpose, and the kit's wait would spend the gate's
        // own bound standing at it.
        let (text, thinking, snapshot) = observer.gather_for_end();
        observer.finish_turn(
            &TurnEnd {
                turn: 2,
                success: true,
                history: &history(3),
            },
            Some(turn_end_shaped(2, true, &snapshot)),
            text,
            thinking,
            &snapshot,
        );
        assert_eq!(
            handle.history_delivered_seq(),
            None,
            "the gate holds the histories undelivered: the recorder has confirmed none"
        );
        gate.open();
        observer.on_turn_start(&turn_start());
        turn_end_by_hand(&observer, 3, true, &history(4));
        let records = recorded(&handle, &inner);
        if let Some(join) = join {
            join.join().expect("the recorder exits");
        }
        let histories = of_kind(&records, Kind::TurnHistory);
        assert_eq!(histories.len(), 3, "{records:?}");
        assert_eq!(
            histories[1].data["reset"],
            json!(true),
            "queued is not delivered: the second history is a reset: {histories:?}"
        );
        assert_eq!(
            histories[1].data["messages"].as_array().map(Vec::len),
            Some(3),
            "over the whole history as it stood: {histories:?}"
        );
        assert_eq!(
            histories[2].data["reset"],
            json!(false),
            "and once both landed, the delta path is back: {histories:?}"
        );
        assert_eq!(
            histories[2].data["from"],
            json!(3),
            "a delta over the second's baseline, which covers all three: {histories:?}"
        );
    }

    #[test]
    fn no_delta_leaves_while_a_reset_can_still_replace_the_confirmed_prefix() {
        // [A] is on record in the sinks, confirmed. A rewrite queues a reset
        // to [B], and before the sinks have it the next turn produces
        // [A, C]: a delta over [A] would read `from: 1` with [C] — and a
        // sink that writes the reset first would truncate to [B] and append
        // [C]. While a reset is outstanding every history is a reset; the
        // delta path returns once the latest history is confirmed.
        let (clock, _control) = ManualClock::shared();
        let inner = Arc::new(RecordingSink::new("kept"));
        let gate = Arc::new(crate::test_support::Gate::default());
        inner.set_behaviour(crate::test_support::Behaviour::Block(Arc::clone(&gate)));
        let options = TelemetryOptions {
            policy: ContentPolicy {
                detail: Detail::Full,
                capture: ALL.into_iter().collect(),
            },
            snapshot_secs: 0,
            ..TelemetryOptions::defaults()
        };
        let (handle, join) = Recorder::spawn_for_test(
            &options,
            vec![Box::new(SharedSink(Arc::clone(&inner)))],
            Arc::clone(&clock),
            None,
        );
        let observer = TelemetryObserver::with_clock(handle.clone(), clock);
        let a = history(1);
        let b = vec![Message::user("rewritten")];
        let mut a_c = history(1);
        a_c.push(Message::user("message 1"));
        observer.on_turn_start(&turn_start());
        let (text, thinking, snapshot) = observer.gather_for_end();
        observer.finish_turn(
            &TurnEnd {
                turn: 0,
                success: true,
                history: &a,
            },
            Some(turn_end_shaped(0, true, &snapshot)),
            text,
            thinking,
            &snapshot,
        );
        let first = observer
            .state()
            .history_pending
            .as_ref()
            .map(|pending| pending.seq)
            .expect("the first history is pending");
        handle.note_history_delivered(first);
        observer.on_turn_start(&turn_start());
        let (text, thinking, snapshot) = observer.gather_for_end();
        observer.finish_turn(
            &TurnEnd {
                turn: 1,
                success: true,
                history: &b,
            },
            Some(turn_end_shaped(1, true, &snapshot)),
            text,
            thinking,
            &snapshot,
        );
        assert!(
            observer.state().history_pending.is_some(),
            "the rewrite is pending"
        );
        observer.on_turn_start(&turn_start());
        let (text, thinking, snapshot) = observer.gather_for_end();
        observer.finish_turn(
            &TurnEnd {
                turn: 2,
                success: true,
                history: &a_c,
            },
            Some(turn_end_shaped(2, true, &snapshot)),
            text,
            thinking,
            &snapshot,
        );
        gate.open();
        let _report = handle.shutdown(Duration::from_secs(5));
        drop(join);
        let records = inner.records();
        let histories = of_kind(&records, Kind::TurnHistory);
        assert_eq!(histories.len(), 3, "three histories: {histories:?}");
        assert_eq!(histories[0].data["reset"], json!(true));
        assert_eq!(histories[1].data["reset"], json!(true));
        assert_eq!(
            histories[2].data["reset"],
            json!(true),
            "a reset while the rewrite is outstanding, never a delta over [A]: {:?}",
            histories[2].data
        );
    }

    #[test]
    fn an_older_historys_word_leaves_a_newer_pending_reset_outstanding() {
        // Turn 0's history is confirmed and its baseline promoted. Turn
        // 1's record is a reset — the recorder reported a history lost —
        // and stands pending when turn 0's word arrives once more: a word
        // about an older record. Compared before the slot is touched, it
        // promotes nothing and leaves the reset pending, so the next
        // history is a reset too, never a delta over turn 0's prefix, and
        // the three records read back to the history turn by turn. Before,
        // the unmatched take dropped the pending reset and a delta followed
        // it, to be read behind a reset it duplicated.
        let (clock, _control) = ManualClock::shared();
        let inner = Arc::new(RecordingSink::new("kept"));
        let gate = Arc::new(crate::test_support::Gate::default());
        inner.set_behaviour(crate::test_support::Behaviour::Block(Arc::clone(&gate)));
        let options = TelemetryOptions {
            policy: ContentPolicy {
                detail: Detail::Full,
                capture: ALL.into_iter().collect(),
            },
            snapshot_secs: 0,
            ..TelemetryOptions::defaults()
        };
        let (handle, join) = Recorder::spawn_for_test(
            &options,
            vec![Box::new(SharedSink(Arc::clone(&inner)))],
            Arc::clone(&clock),
            None,
        );
        let observer = TelemetryObserver::with_clock(handle.clone(), clock);
        let first = history(1);
        observer.on_turn_start(&turn_start());
        let (text, thinking, snapshot) = observer.gather_for_end();
        observer.finish_turn(
            &TurnEnd {
                turn: 0,
                success: true,
                history: &first,
            },
            Some(turn_end_shaped(0, true, &snapshot)),
            text,
            thinking,
            &snapshot,
        );
        let first_seq = observer
            .state()
            .history_pending
            .as_ref()
            .map(|pending| pending.seq)
            .expect("turn 0's history is pending");
        handle.note_history_delivered(first_seq);
        handle.note_history_lost();
        let second = history(2);
        observer.on_turn_start(&turn_start());
        let (text, thinking, snapshot) = observer.gather_for_end();
        observer.finish_turn(
            &TurnEnd {
                turn: 1,
                success: true,
                history: &second,
            },
            Some(turn_end_shaped(1, true, &snapshot)),
            text,
            thinking,
            &snapshot,
        );
        assert!(
            observer.state().history.valid,
            "turn 0's baseline is promoted by its word"
        );
        assert!(
            observer
                .state()
                .history_pending
                .as_ref()
                .is_some_and(|pending| pending.reset),
            "turn 1's record is a reset, pending"
        );
        handle.note_history_delivered(first_seq);
        let third = history(3);
        observer.on_turn_start(&turn_start());
        let (text, thinking, snapshot) = observer.gather_for_end();
        assert!(
            observer
                .state()
                .history_pending
                .as_ref()
                .is_some_and(|pending| pending.reset),
            "the older word leaves the newer reset pending"
        );
        observer.finish_turn(
            &TurnEnd {
                turn: 2,
                success: true,
                history: &third,
            },
            Some(turn_end_shaped(2, true, &snapshot)),
            text,
            thinking,
            &snapshot,
        );
        gate.open();
        let _report = handle.shutdown(Duration::from_secs(5));
        drop(join);
        let records = inner.records();
        let histories = of_kind(&records, Kind::TurnHistory);
        assert_eq!(histories.len(), 3, "three histories: {histories:?}");
        for record in &histories {
            assert_eq!(
                record.data["reset"],
                json!(true),
                "a reset while the one before it is outstanding, never a delta: {:?}",
                record.data
            );
        }
        let last = histories.last().expect("the third history");
        assert_eq!(
            last.data["messages"].as_array().map(Vec::len),
            Some(3),
            "the last reset carries the whole history: {:?}",
            last.data
        );
    }

    #[test]
    fn another_historys_word_confirms_no_pending_baseline() {
        // A reset is pending for a new run's turn 0, and the recorder's word
        // that arrives is an older run's history, turn 5 — a record of
        // another number, delivered. Keyed on the turn, 0 stood as no more
        // than 5 and the pending was promoted by a word about another
        // record; keyed on the record, the word matches nothing, and the
        // next history is still a reset. The sink is gated so the pending
        // record's own word never comes; the foreign word is the recorder's,
        // noted as the recorder notes it.
        let (clock, _control) = ManualClock::shared();
        let inner = Arc::new(RecordingSink::new("kept"));
        let gate = Arc::new(crate::test_support::Gate::default());
        inner.set_behaviour(crate::test_support::Behaviour::Block(Arc::clone(&gate)));
        let options = TelemetryOptions {
            policy: ContentPolicy {
                detail: Detail::Full,
                capture: ALL.into_iter().collect(),
            },
            snapshot_secs: 0,
            ..TelemetryOptions::defaults()
        };
        let (handle, join) = Recorder::spawn_for_test(
            &options,
            vec![Box::new(SharedSink(Arc::clone(&inner)))],
            Arc::clone(&clock),
            None,
        );
        let observer = TelemetryObserver::with_clock(handle.clone(), clock);
        observer.on_turn_start(&turn_start());
        let (text, thinking, snapshot) = observer.gather_for_end();
        observer.finish_turn(
            &TurnEnd {
                turn: 0,
                success: true,
                history: &history(2),
            },
            Some(turn_end_shaped(0, true, &snapshot)),
            text,
            thinking,
            &snapshot,
        );
        let pending = observer
            .state()
            .history_pending
            .as_ref()
            .map(|pending| pending.seq);
        let pending = pending.expect("the reset is pending");
        handle.note_history_delivered(pending.saturating_add(7));
        observer.on_turn_start(&turn_start());
        let (text, thinking, snapshot) = observer.gather_for_end();
        observer.finish_turn(
            &TurnEnd {
                turn: 1,
                success: true,
                history: &history(3),
            },
            Some(turn_end_shaped(1, true, &snapshot)),
            text,
            thinking,
            &snapshot,
        );
        gate.open();
        let _report = handle.shutdown(Duration::from_secs(5));
        drop(join);
        assert!(
            !observer.state().history.valid,
            "nothing was confirmed by another record's word: the baseline stands unconfirmed"
        );
    }

    #[test]
    fn a_history_queued_before_a_compaction_is_not_confirmed_by_its_late_delivery() {
        // A history is queued, and before the sinks have it a compaction
        // rewrites the committed history: the baseline it would have
        // covered describes a history that no longer exists, and its late
        // delivery must not restore it. The compaction clears the pending
        // candidate, and the next turn starts over.
        let (clock, _control) = ManualClock::shared();
        let inner = Arc::new(RecordingSink::new("kept"));
        let gate = Arc::new(crate::test_support::Gate::default());
        inner.set_behaviour(crate::test_support::Behaviour::Block(Arc::clone(&gate)));
        let options = TelemetryOptions {
            policy: ContentPolicy {
                detail: Detail::Full,
                capture: ALL.into_iter().collect(),
            },
            snapshot_secs: 0,
            ..TelemetryOptions::defaults()
        };
        let (handle, join) = Recorder::spawn_for_test(
            &options,
            vec![Box::new(SharedSink(Arc::clone(&inner)))],
            Arc::clone(&clock),
            None,
        );
        let observer = TelemetryObserver::with_clock(handle.clone(), clock);
        observer.on_turn_start(&turn_start());
        let (text, thinking, snapshot) = observer.gather_for_end();
        observer.finish_turn(
            &TurnEnd {
                turn: 1,
                success: true,
                history: &history(2),
            },
            Some(turn_end_shaped(1, true, &snapshot)),
            text,
            thinking,
            &snapshot,
        );
        observer.compaction_done(None);
        gate.open();
        // The gated history lands now, and its word is said: the gather
        // reads it, and finds no candidate it could confirm.
        assert!(
            wait_until(Duration::from_secs(5), || {
                inner
                    .records()
                    .iter()
                    .any(|record| record.kind == Kind::TurnHistory)
            }),
            "the history lands after the gate"
        );
        let (text, thinking, snapshot) = observer.gather_for_end();
        observer.finish_turn(
            &TurnEnd {
                turn: 2,
                success: true,
                history: &history(3),
            },
            Some(turn_end_shaped(2, true, &snapshot)),
            text,
            thinking,
            &snapshot,
        );
        let _report = handle.shutdown(Duration::from_secs(5));
        drop(join);
        let records = inner.records();
        let histories = of_kind(&records, Kind::TurnHistory);
        assert_eq!(histories.len(), 2, "{histories:?}");
        assert_eq!(
            histories[1].data["reset"],
            json!(true),
            "the late delivery confirmed nothing after the compaction: {histories:?}"
        );
    }

    #[test]
    fn a_history_a_sink_wrote_under_the_key_it_still_holds_confirms_nothing() {
        // Two sinks, keyed to X. The run names Y: one sink switches, the
        // other is held off its rekey and stays on X — so the recorder's
        // own reading of the keys stays X. The run names X again: the sink
        // that switched is held off and stays on Y, the other takes X. The
        // recorder still reads X, and a history of X is written by the sink
        // on X and held by the one on Y, which owes X the rekey — written
        // nowhere until it takes X. Written by one sink is not delivered to
        // X's reader: each sink's own key and rekey debt are read, and
        // nothing is confirmed until the sink on Y takes X and a later
        // history is written by both under X. The trailing turn end that
        // proves the history's batch was dispatched is queued only once
        // the history itself is seen in the sink on X: queued beside it, it
        // could ride in the history's own batch, and its arrival then said
        // nothing of the confirmation that follows a batch's writes.
        let a_allowed = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let b_allowed = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let a = Arc::new(RecordingSink::rekeying_once_allowed(
            "a",
            Arc::clone(&a_allowed),
        ));
        let b = Arc::new(RecordingSink::rekeying_once_allowed(
            "b",
            Arc::clone(&b_allowed),
        ));
        let options = TelemetryOptions {
            policy: ContentPolicy {
                detail: Detail::Full,
                capture: ALL.into_iter().collect(),
            },
            snapshot_secs: 0,
            ..TelemetryOptions::defaults()
        };
        let (handle, join) = Recorder::spawn(
            options,
            vec![
                Box::new(SharedSink(Arc::clone(&a))),
                Box::new(SharedSink(Arc::clone(&b))),
            ],
            None,
        );
        let observer = TelemetryObserver::new(handle.clone());
        observer.on_run_start(&run_start());
        assert!(
            wait_until(Duration::from_secs(5), || {
                a.rekeys() == 1 && b.rekeys() == 1
            }),
            "both keyed to X"
        );
        b_allowed.store(false, std::sync::atomic::Ordering::SeqCst);
        observer.on_run_start(&RunStartContext {
            session_id: SESSION_Y,
        });
        assert!(
            wait_until(Duration::from_secs(5), || a.rekeys() == 2),
            "one sink keyed to Y"
        );
        assert!(
            wait_until(Duration::from_secs(5), || {
                b.rekey_sessions()
                    .iter()
                    .any(|session| *session == session_y())
                    && b.rekeys() == 1
            }),
            "the other sink refused Y and is held on X: {:?}",
            b.rekey_sessions()
        );
        a_allowed.store(false, std::sync::atomic::Ordering::SeqCst);
        observer.on_run_start(&run_start());
        assert!(
            wait_until(Duration::from_secs(5), || {
                b.rekey_sessions()
                    .last()
                    .is_some_and(|session| *session == session_x())
                    && b.rekeys() == 1
            }),
            "the run names X: the held sink refuses X too, still on X: {:?}",
            b.rekey_sessions()
        );
        assert_eq!(a.rekeys(), 2, "the other stays on Y");
        assert_eq!(
            a.rekey_sessions().last().cloned(),
            Some(session_x()),
            "it refused X: {:?}",
            a.rekey_sessions()
        );
        b_allowed.store(true, std::sync::atomic::Ordering::SeqCst);
        assert!(
            wait_until(Duration::from_secs(5), || b.rekeys() == 2),
            "the held sink takes X once let in"
        );
        assert_eq!(
            b.rekey_sessions().last().cloned(),
            Some(session_x()),
            "and that success is X's, not Y's: {:?}",
            b.rekey_sessions()
        );
        end_turn(&observer, 1, &history(2));
        let histories = |sink: &RecordingSink| {
            sink.records()
                .iter()
                .filter(|record| record.kind == Kind::TurnHistory)
                .count()
        };
        assert!(
            wait_until(Duration::from_secs(5), || histories(&b) == 1),
            "the sink on X wrote the history: its batch's writes are made"
        );
        let trailing = handle
            .record_seq(trailing_turn_end())
            .expect("the trailing record is taken");
        assert!(
            wait_until(Duration::from_secs(5), || {
                b.records().iter().any(|record| record.seq == trailing)
            }),
            "a batch after the history's is dispatched: the trailing record reached the sink on X, so the history's batch was confirmed or withheld"
        );
        assert_eq!(histories(&b), 1, "the sink on X wrote the history");
        assert_eq!(
            histories(&a),
            0,
            "and the one on Y, owing X the rekey, holds it — written nowhere: {:?}",
            a.records()
        );
        assert_eq!(
            handle.history_delivered_seq(),
            None,
            "and nothing is confirmed: one sink holds the history back"
        );
        a_allowed.store(true, std::sync::atomic::Ordering::SeqCst);
        assert!(
            wait_until(Duration::from_secs(5), || a.rekeys() == 3),
            "the held sink takes X once let in"
        );
        assert!(
            wait_until(Duration::from_secs(5), || histories(&a) == 1),
            "and the held history lands in X's file once it does"
        );
        end_turn(&observer, 2, &history(3));
        assert!(
            wait_until(Duration::from_secs(5), || handle
                .history_delivered_seq()
                .is_some()),
            "the next history, written everywhere under X, is confirmed"
        );
        let second = b
            .records()
            .into_iter()
            .rfind(|record| record.kind == Kind::TurnHistory)
            .expect("both histories reached the sink on X")
            .seq;
        assert_eq!(
            handle.history_delivered_seq(),
            Some(second),
            "and it is the second history's own sequence, never the first's"
        );
        let _report = handle.shutdown(Duration::from_secs(5));
        drop(join);
    }

    #[test]
    fn a_history_written_under_a_session_the_sinks_are_not_keyed_to_is_not_confirmed() {
        // A run names its session, and the sink's rekey to it fails: the
        // history the recorder writes meanwhile is held for the sink, since
        // it names a session the sink does not hold and owes the rekey to —
        // written nowhere until the rekey lands, and then delivered without
        // being confirmed, a confirmation being the dispatch's own. Held is
        // not delivered: the recorder confirms a history only when its
        // session is the one the sinks are keyed to as it is written. The
        // rekey is held off until a trailing record is seen to reach a
        // healthy witness sink — proof the history's batch was dispatched,
        // which a flush alone is not, the flush timer firing on its own —
        // since the recorder retries a failed rekey once a tick, and a retry
        // landing before the history is dispatched would key the sink in time
        // and make the history's confirmation the right answer. The witness
        // is seen to hold the history before the trailing record is queued:
        // queued beside it, the sentinel could ride in the history's own
        // batch, and its arrival then proved nothing of the confirmation
        // that follows a batch's writes. Once let in and seen to take, the
        // next history is confirmed.
        let allowed = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let disk = Arc::new(RecordingSink::rekeying_once_allowed(
            "disk",
            Arc::clone(&allowed),
        ));
        let options = TelemetryOptions {
            policy: ContentPolicy {
                detail: Detail::Full,
                capture: ALL.into_iter().collect(),
            },
            snapshot_secs: 0,
            ..TelemetryOptions::defaults()
        };
        let witness = Arc::new(RecordingSink::new("witness"));
        let (handle, join) = Recorder::spawn(
            options,
            vec![
                Box::new(SharedSink(Arc::clone(&disk))),
                Box::new(SharedSink(Arc::clone(&witness))),
            ],
            None,
        );
        let observer = TelemetryObserver::new(handle.clone());
        observer.on_run_start(&run_start());
        end_turn(&observer, 1, &history(2));
        assert!(
            wait_until(Duration::from_secs(5), || {
                witness
                    .records()
                    .iter()
                    .any(|record| record.kind == Kind::TurnHistory)
            }),
            "the witness wrote the history: its batch's writes are made"
        );
        let trailing = handle
            .record_seq(trailing_turn_end())
            .expect("the trailing record is taken");
        assert!(
            wait_until(Duration::from_secs(5), || {
                witness
                    .records()
                    .iter()
                    .any(|record| record.seq == trailing)
            }),
            "a batch after the history's was dispatched: the trailing record reached the witness, so the history's batch was confirmed or withheld"
        );
        assert!(
            disk.records()
                .iter()
                .all(|record| record.kind != Kind::TurnHistory),
            "and the history was held for the rekey, written nowhere: {:?}",
            disk.records()
        );
        assert_eq!(
            handle.history_delivered_seq(),
            None,
            "and not confirmed: the sinks were not keyed to its session"
        );
        allowed.store(true, std::sync::atomic::Ordering::SeqCst);
        assert!(
            wait_until(Duration::from_secs(5), || disk.rekeys() >= 1),
            "the rekey takes once the sink lets it"
        );
        assert!(
            wait_until(Duration::from_secs(5), || {
                disk.records()
                    .iter()
                    .any(|record| record.kind == Kind::TurnHistory)
            }),
            "and the held history is delivered into its session's file"
        );
        assert_eq!(
            handle.history_delivered_seq(),
            None,
            "a delivery is not a confirmation: the next history decides"
        );
        end_turn(&observer, 2, &history(3));
        assert!(
            wait_until(Duration::from_secs(5), || handle
                .history_delivered_seq()
                .is_some()),
            "the rekey took, and the next history is confirmed"
        );
        let _report = handle.shutdown(Duration::from_secs(5));
        drop(join);
    }

    #[test]
    fn a_history_one_of_two_sinks_missed_makes_the_next_whole() {
        // Two sinks take the run and one fails the first history: the other
        // has the prefix, the first does not, and a delta over it would
        // leave the first's file with a gap no reset marks. A history every
        // sink offered it wrote confirms the baseline; one some sink missed
        // is as lost as one none took, and the next history is whole.
        let (clock, _control) = ManualClock::shared();
        let whole = Arc::new(RecordingSink::new("whole"));
        let fails = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let options = TelemetryOptions {
            policy: ContentPolicy {
                detail: Detail::Full,
                capture: ALL.into_iter().collect(),
            },
            snapshot_secs: 0,
            ..TelemetryOptions::defaults()
        };
        let (handle, join) = Recorder::spawn_for_test(
            &options,
            vec![
                Box::new(FailsOnce {
                    inner: SharedSink(Arc::new(RecordingSink::new("disk"))),
                    fails: Arc::clone(&fails),
                }),
                Box::new(SharedSink(Arc::clone(&whole))),
            ],
            Arc::clone(&clock),
            None,
        );
        let observer = TelemetryObserver::with_clock(handle.clone(), clock);
        observer.on_turn_start(&turn_start());
        turn_end_by_hand(&observer, 1, true, &history(2));
        observer.on_turn_start(&turn_start());
        turn_end_by_hand(&observer, 2, true, &history(3));
        let records = recorded(&handle, &whole);
        if let Some(join) = join {
            join.join().expect("the recorder exits");
        }
        let histories = of_kind(&records, Kind::TurnHistory);
        assert_eq!(histories.len(), 2, "{records:?}");
        assert_eq!(
            histories[1].data["reset"],
            json!(true),
            "one sink's miss is the baseline's: the next history is whole: {histories:?}"
        );
    }

    /// A real file sink whose return to no session, and whose writes, a pin holds off.
    ///
    /// Everything else is the file sink's own: what it writes lands in a
    /// file a reader can replay.
    struct Stumbled {
        inner: crate::sink::file::FileSink,
        return_allowed: Arc<std::sync::atomic::AtomicBool>,
        failing: Arc<std::sync::atomic::AtomicBool>,
    }

    impl crate::sink::Sink for Stumbled {
        fn name(&self) -> &'static str {
            "stumbled"
        }
        fn accepts(&self, kind: Kind) -> bool {
            self.inner.accepts(kind)
        }
        fn write_batch(&mut self, records: &[Record]) -> Result<(), crate::sink::SinkError> {
            if self.failing.load(std::sync::atomic::Ordering::SeqCst) {
                return Err(crate::sink::SinkError::Io("no room".to_string()));
            }
            self.inner.write_batch(records)
        }
        fn flush(&mut self) -> Result<(), crate::sink::SinkError> {
            self.inner.flush()
        }
        fn rekey(&mut self, session: Option<uuid::Uuid>) -> Result<(), crate::sink::SinkError> {
            if session.is_none()
                && !self
                    .return_allowed
                    .load(std::sync::atomic::Ordering::SeqCst)
            {
                return Err(crate::sink::SinkError::Io("the disk is gone".to_string()));
            }
            self.inner.rekey(session)
        }
        fn destination(&self, keyed: Option<uuid::Uuid>) -> Option<uuid::Uuid> {
            self.inner.destination(keyed)
        }
        fn finish_within(&mut self, bound: Duration) -> Result<(), crate::sink::SinkError> {
            self.inner.finish_within(bound)
        }
        fn finish(&mut self) -> Result<(), crate::sink::SinkError> {
            self.inner.finish()
        }
        fn refused(&self) -> u64 {
            self.inner.refused()
        }
        fn bytes_written(&self) -> u64 {
            self.inner.bytes_written()
        }
    }

    /// Every record in every events file under `root`, by sequence number.
    fn records_under(root: &std::path::Path) -> Vec<Record> {
        let mut records = Vec::new();
        let mut stack = vec![root.to_path_buf()];
        while let Some(dir) = stack.pop() {
            let Ok(entries) = std::fs::read_dir(&dir) else {
                continue;
            };
            for entry in entries.flatten() {
                let path = entry.path();
                if path.is_dir() {
                    stack.push(path);
                } else if path.file_name().is_some_and(|name| name == "events.jsonl")
                    && let Ok(text) = std::fs::read_to_string(&path)
                {
                    records.extend(
                        text.lines()
                            .filter_map(|line| serde_json::from_str::<Record>(line).ok()),
                    );
                }
            }
        }
        records.sort_by_key(|record| record.seq);
        records
    }

    /// The message count the history `seq` under `root` builds on, for a delta.
    fn history_builds_on(root: &std::path::Path, seq: u64) -> Option<u64> {
        records_under(root)
            .into_iter()
            .find(|record| record.kind == Kind::TurnHistory && record.seq == seq)
            .and_then(|record| record.data.get("from").and_then(serde_json::Value::as_u64))
    }

    /// The histories under `root`, by sequence number: each with whether it is whole.
    fn histories_under(root: &std::path::Path) -> Vec<(u64, bool)> {
        records_under(root)
            .into_iter()
            .filter(|record| record.kind == Kind::TurnHistory)
            .map(|record| {
                (
                    record.seq,
                    record
                        .data
                        .get("reset")
                        .and_then(serde_json::Value::as_bool)
                        == Some(true),
                )
            })
            .collect()
    }

    /// Two real file sinks under one recorder: where their files live, the recorder, and the flags the second is held by.
    struct FilePair {
        /// The recorder's handle.
        handle: TelemetryHandle,

        /// The recorder thread's join.
        join: Option<std::thread::JoinHandle<()>>,

        /// The root the healthy sink's files live under.
        whole_root: std::path::PathBuf,

        /// The root the held sink's files live under.
        stumbled_root: std::path::PathBuf,

        /// Whether the held sink's return to no session is allowed.
        return_allowed: Arc<std::sync::atomic::AtomicBool>,

        /// Whether the held sink's writes fail.
        failing: Arc<std::sync::atomic::AtomicBool>,
    }

    /// Two real file sinks under one recorder, the run started on X and both adopted by the time it answers.
    fn recorder_over_two_file_sinks(dir: &std::path::Path) -> FilePair {
        let whole_root = dir.join("whole");
        let stumbled_root = dir.join("stumbled");
        let whole = crate::sink::file::FileSink::new(
            &crate::config::FileSinkOptions {
                dir: Some(whole_root.clone()),
                ..crate::config::FileSinkOptions::new("whole".to_string())
            },
            dir,
        )
        .expect("the file sink opens");
        let return_allowed = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let failing = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let stumbled = Stumbled {
            inner: crate::sink::file::FileSink::new(
                &crate::config::FileSinkOptions {
                    dir: Some(stumbled_root.clone()),
                    ..crate::config::FileSinkOptions::new("stumbled".to_string())
                },
                dir,
            )
            .expect("the file sink opens"),
            return_allowed: Arc::clone(&return_allowed),
            failing: Arc::clone(&failing),
        };
        let options = TelemetryOptions {
            policy: ContentPolicy {
                detail: Detail::Full,
                capture: ALL.into_iter().collect(),
            },
            snapshot_secs: 0,
            ..TelemetryOptions::defaults()
        };
        let (handle, join) =
            Recorder::spawn(options, vec![Box::new(whole), Box::new(stumbled)], None);
        TelemetryObserver::new(handle.clone()).on_run_start(&run_start());
        let x_file = |root: &std::path::Path| root.join(SESSION_X.to_string()).join("events.jsonl");
        assert!(
            wait_until(Duration::from_secs(5), || {
                x_file(&whole_root).is_file() && x_file(&stumbled_root).is_file()
            }),
            "both sinks adopted X"
        );
        FilePair {
            handle,
            join,
            whole_root,
            stumbled_root,
            return_allowed,
            failing,
        }
    }

    #[test]
    fn a_history_a_file_sink_held_and_lost_at_the_bound_leaves_its_next_whole() {
        // Two file sinks under one recorder. The run names X and its first
        // history, whole, lands in both files. The host takes the session
        // back: the one sink returns to staging, the other cannot, and holds
        // what follows; let back, its first write fails too, so the turn end
        // it held is a tail and the next two histories — deltas, the
        // baseline confirmed through the healthy sink — are held behind it.
        // Seventy run ends later its list has overflowed the bound and set
        // the first held history aside; the delta behind it goes with it.
        // The sink writes again, and the fourth history is written: the
        // recorder told the observer of the loss, so it is whole, and the
        // holder's file takes it — never a delta over a history the file
        // lacks. Before, the loss was counted like any record and
        // forgotten, and the holder's file took the delta unreplayable.
        let dir = tempfile::tempdir().expect("a tempdir");
        let pair = recorder_over_two_file_sinks(dir.path());
        let FilePair {
            handle,
            join,
            whole_root,
            stumbled_root,
            return_allowed,
            failing,
        } = pair;
        let observer = TelemetryObserver::new(handle.clone());
        end_turn(&observer, 1, &history(2));
        assert!(
            wait_until(Duration::from_secs(5), || {
                histories_under(&whole_root).len() == 1
                    && histories_under(&stumbled_root).len() == 1
            }),
            "the first history, whole, is in both files"
        );
        assert!(
            histories_under(&stumbled_root)[0].1,
            "a reset: the observer's first history"
        );
        return_allowed.store(false, std::sync::atomic::Ordering::SeqCst);
        handle.unadopt_session();
        let held = handle
            .record_seq(trailing_turn_end())
            .expect("the turn end is taken");
        assert!(
            wait_until(Duration::from_secs(5), || {
                records_under(&whole_root)
                    .iter()
                    .any(|record| record.seq == held)
            }),
            "the healthy sink returned to staging and wrote the turn end; the other owes its return and holds it"
        );
        failing.store(true, std::sync::atomic::Ordering::SeqCst);
        return_allowed.store(true, std::sync::atomic::Ordering::SeqCst);
        assert!(
            wait_until(Duration::from_secs(5), || {
                records_under(&whole_root).iter().any(|record| {
                    record.kind == Kind::TelemetrySink && record.data["error"] == json!("no room")
                })
            }),
            "the holder returned, and the replay of what it held failed: its record is a tail now"
        );
        end_turn(&observer, 2, &history(4));
        assert!(
            wait_until(Duration::from_secs(5), || histories_under(&whole_root)
                .len()
                == 2),
            "the second history, a delta, is dispatched: the healthy sink wrote it, the holder holds it behind its tail"
        );
        let second = histories_under(&whole_root)[1].0;
        assert!(
            wait_until(Duration::from_secs(5), || {
                handle.history_delivered_seq() == Some(second)
            }),
            "and its delivery is confirmed to the observer: the baseline the third history builds on is the second's end, not the first's"
        );
        end_turn(&observer, 3, &history(6));
        assert!(
            wait_until(Duration::from_secs(5), || histories_under(&whole_root)
                .len()
                == 3),
            "and the third, a delta over the second, is held behind it"
        );
        assert_eq!(
            histories_under(&stumbled_root).len(),
            1,
            "the holder's files hold the first history alone: it holds the other two"
        );
        for _ in 0..70 {
            let _taken = handle.record(trailing_turn_end());
        }
        assert!(
            wait_until(Duration::from_secs(5), || {
                records_under(&whole_root)
                    .iter()
                    .filter(|record| record.kind == Kind::TurnEnd && record.turn.is_none())
                    .count()
                    >= 71
            }),
            "every record dispatched: the holder's list overflowed the bound and set the held histories aside"
        );
        assert!(
            handle.totals().dropped >= 2,
            "the histories set aside are in the drop figure: {:?}",
            handle.totals()
        );
        failing.store(false, std::sync::atomic::Ordering::SeqCst);
        assert!(
            wait_until(Duration::from_secs(5), || {
                records_under(&stumbled_root)
                    .iter()
                    .filter(|record| record.kind == Kind::TurnEnd && record.turn.is_none())
                    .count()
                    >= 1
            }),
            "the holder writes again: what its list still holds lands in its fresh staging file"
        );
        end_turn(&observer, 4, &history(8));
        assert!(
            wait_until(Duration::from_secs(5), || {
                histories_under(&whole_root).len() == 4
                    && histories_under(&stumbled_root).len() == 2
            }),
            "the fourth history reached both sinks"
        );
        let whole_histories = histories_under(&whole_root);
        let stumbled_histories = histories_under(&stumbled_root);
        let resets = |histories: &[(u64, bool)]| {
            histories
                .iter()
                .map(|(_, whole)| *whole)
                .collect::<Vec<_>>()
        };
        assert_eq!(
            resets(&whole_histories),
            [true, false, false, true],
            "the healthy sink's files hold all four, the fourth whole: the recorder told the observer the second was lost"
        );
        assert_eq!(
            resets(&stumbled_histories),
            [true, true],
            "the holder's files hold the first and the fourth, both whole: the deltas over the history it lost were never written against it"
        );
        assert_eq!(
            stumbled_histories[1].0, whole_histories[3].0,
            "and the fourth history is the same record in both"
        );
        assert_eq!(
            history_builds_on(&whole_root, whole_histories[2].0),
            Some(4),
            "the third history is a delta from the second's end: the one the holder lost is the one it builds on"
        );
        let report = handle.shutdown(Duration::from_secs(5));
        assert!(report.flushed, "the recorder drains: {report:?}");
        drop(join);
    }

    #[test]
    fn a_history_a_sink_failed_to_write_makes_the_next_history_whole() {
        // A file sink whose disk is gone fails the first history outright —
        // not a loss on its own time, a batch the recorder saw refused. The
        // observer's baseline had advanced on the queue's acceptance of
        // that record; the next turn would write a delta over a prefix no
        // file holds. The recorder says what reached no sink, and the next
        // history is whole; once a history lands, the delta path is back.
        let (clock, _control) = ManualClock::shared();
        let inner = Arc::new(RecordingSink::new("disk"));
        let fails = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let options = TelemetryOptions {
            policy: ContentPolicy {
                detail: Detail::Full,
                capture: ALL.into_iter().collect(),
            },
            snapshot_secs: 0,
            ..TelemetryOptions::defaults()
        };
        let (handle, join) = Recorder::spawn_for_test(
            &options,
            vec![Box::new(FailsOnce {
                inner: SharedSink(Arc::clone(&inner)),
                fails: Arc::clone(&fails),
            })],
            Arc::clone(&clock),
            None,
        );
        let observer = TelemetryObserver::with_clock(handle.clone(), clock);
        observer.on_turn_start(&turn_start());
        turn_end_by_hand(&observer, 1, true, &history(2));
        // The sink took its one failure on the history, and a barrier — a
        // `turn.end` no turn claims — has reached the sink behind it: the failed
        // batch is dealt with and the note stands. The test must not take it.
        assert!(
            wait_until(Duration::from_secs(5), || {
                !fails.load(std::sync::atomic::Ordering::SeqCst)
            }),
            "the sink took its one failure on the history"
        );
        assert_eq!(
            handle.record(Parts {
                kind: Kind::TurnEnd,
                turn: None,
                call_id: None,
                span: None,
                data: json!({}),
            }),
            crate::record::Recorded::Queued,
            "a barrier record"
        );
        assert!(
            wait_until(Duration::from_secs(5), || {
                inner
                    .records()
                    .iter()
                    .any(|record| record.kind == Kind::TurnEnd && record.turn.is_none())
            }),
            "the barrier reached the sink: {:?}",
            inner
                .records()
                .iter()
                .map(|record| record.kind)
                .collect::<Vec<_>>()
        );
        observer.on_turn_start(&turn_start());
        turn_end_by_hand(&observer, 2, true, &history(3));
        wait_until(Duration::from_secs(5), || {
            inner
                .records()
                .iter()
                .any(|record| record.kind == Kind::TurnHistory)
        });
        observer.on_turn_start(&turn_start());
        turn_end_by_hand(&observer, 3, true, &history(4));
        let records = recorded(&handle, &inner);
        if let Some(join) = join {
            join.join().expect("the recorder exits");
        }
        let histories = of_kind(&records, Kind::TurnHistory);
        assert_eq!(
            histories.len(),
            2,
            "the first was lost, two landed: {records:?}"
        );
        assert_eq!(
            histories[0].data["reset"],
            json!(true),
            "the history after the loss is whole: {histories:?}"
        );
        assert_eq!(
            histories[0].data["messages"].as_array().map(Vec::len),
            Some(3),
            "the whole history as it stood: {histories:?}"
        );
        assert_eq!(
            histories[1].data["reset"],
            json!(false),
            "and the delta path is back once one landed: {histories:?}"
        );
    }

    /// A sink whose first history fails outright; every batch after is taken.
    ///
    /// As a file sink's does with its disk gone: the failure is the first
    /// `turn.history` alone, so the chain after it is tested against a
    /// baseline that never landed.
    struct FailsOnce {
        inner: SharedSink,
        fails: Arc<std::sync::atomic::AtomicBool>,
    }

    impl crate::sink::Sink for FailsOnce {
        fn name(&self) -> &'static str {
            self.inner.name()
        }
        fn accepts(&self, kind: Kind) -> bool {
            self.inner.accepts(kind)
        }
        fn write_batch(&mut self, records: &[Record]) -> Result<(), crate::sink::SinkError> {
            let a_history = records
                .iter()
                .any(|record| record.kind == Kind::TurnHistory);
            if a_history && self.fails.swap(false, std::sync::atomic::Ordering::SeqCst) {
                return Err(crate::sink::SinkError::Io("disk gone".to_string()));
            }
            self.inner.write_batch(records)
        }
        fn flush(&mut self) -> Result<(), crate::sink::SinkError> {
            self.inner.flush()
        }
        fn rekey(&mut self, session: Option<uuid::Uuid>) -> Result<(), crate::sink::SinkError> {
            self.inner.rekey(session)
        }
        fn finish(&mut self) -> Result<(), crate::sink::SinkError> {
            self.inner.finish()
        }
        fn refused(&self) -> u64 {
            self.inner.refused()
        }
        fn export(&self) -> Option<&ContentPolicy> {
            self.inner.export()
        }
    }

    /// A sink that says what the HTTP batcher would: it can lose a batch on its own time.
    ///
    /// Every other answer is the shared sink's own; only
    /// [`Sink::may_lose_batches`] is `true`, so the observer writes every
    /// history whole against it.
    struct Lossy(SharedSink);

    impl crate::sink::Sink for Lossy {
        fn name(&self) -> &'static str {
            self.0.name()
        }
        fn accepts(&self, kind: Kind) -> bool {
            self.0.accepts(kind)
        }
        fn write_batch(&mut self, records: &[Record]) -> Result<(), crate::sink::SinkError> {
            self.0.write_batch(records)
        }
        fn flush(&mut self) -> Result<(), crate::sink::SinkError> {
            self.0.flush()
        }
        fn rekey(&mut self, session: Option<uuid::Uuid>) -> Result<(), crate::sink::SinkError> {
            self.0.rekey(session)
        }
        fn finish(&mut self) -> Result<(), crate::sink::SinkError> {
            self.0.finish()
        }
        fn may_lose_batches(&self) -> bool {
            true
        }
    }

    #[test]
    fn a_dropped_history_record_leaves_the_baseline_untrusted() {
        // A queue of two slots, filled, and a sink blocked inside its
        // batch: the queue is full when the first turn end offers its
        // records, and the history record is turned away. The baseline must
        // not then claim the prefix is on record — the next turn writes the
        // whole history again, a reset a reader can follow, instead of a
        // delta over a gap. Two slots, not one, so the second turn's own
        // two records both fit once the recorder drains, whatever the
        // scheduling: a one-slot queue would turn the second away too, and
        // the pin would fail for the wrong reason.
        let (clock, _control) = ManualClock::shared();
        let gate = Arc::new(Gate::default());
        let sink = Arc::new(RecordingSink::with_behaviour(
            "blocked",
            Behaviour::Block(Arc::clone(&gate)),
        ));
        let options = TelemetryOptions {
            policy: ContentPolicy {
                detail: Detail::Full,
                capture: ALL.into_iter().collect(),
            },
            queue: 2,
            snapshot_secs: 0,
            ..TelemetryOptions::defaults()
        };
        let (handle, join) = Recorder::spawn_for_test(
            &options,
            vec![Box::new(SharedSink(Arc::clone(&sink)))],
            Arc::clone(&clock),
            None,
        );
        let observer = TelemetryObserver::with_clock(handle.clone(), clock);
        let filler = |kind: Kind| Parts {
            kind,
            turn: None,
            call_id: None,
            span: None,
            data: json!({}),
        };
        let _taken = handle.record(filler(Kind::SessionOpen));
        assert!(
            wait_until(Duration::from_secs(5), || sink.batches() == 1),
            "the recorder is inside the sink's batch, holding the first record"
        );
        for kind in [Kind::SessionClose, Kind::ProcessSignal] {
            assert_eq!(
                handle.record(filler(kind)),
                Recorded::Queued,
                "the two slots take the fillers and are then full"
            );
        }
        observer.on_turn_start(&turn_start());
        turn_end_by_hand(&observer, 1, true, &history(2));
        gate.open();
        assert!(
            wait_until(Duration::from_secs(5), || sink.records().len() >= 3),
            "the fillers are written once the gate opens: {:?}",
            sink.records()
        );
        turn_end_by_hand(&observer, 2, true, &history(3));
        let records = recorded(&handle, &sink);
        if let Some(join) = join {
            join.join().expect("the recorder exits");
        }
        let histories = of_kind(&records, Kind::TurnHistory);
        assert_eq!(
            histories.len(),
            1,
            "the first turn's history was turned away by the full queue, and only that one: {records:?}"
        );
        assert_eq!(
            of_kind(&records, Kind::TurnEnd).len(),
            1,
            "the first turn's end was turned away too; the second's landed"
        );
        assert_eq!(
            histories[0].data["reset"],
            json!(true),
            "and the next turn starts over rather than delta over the gap: {histories:?}"
        );
        assert_eq!(
            histories[0].data["messages"].as_array().map(Vec::len),
            Some(3),
            "the whole history, message for message"
        );
    }

    #[test]
    fn a_denying_verdict_records_the_decision_and_the_denied_call() {
        let (observer, handle, sink, _clock) = observer_at(Detail::Full, &ALL);
        observer.on_gate_decision(&gate_decision(GateVerdict::Deny));
        let records = recorded(&handle, &sink);
        let decision = of_kind(&records, Kind::PermissionDecision);
        let denied = of_kind(&records, Kind::ToolDenied);
        assert_eq!(decision.len(), 1, "one decision record");
        assert_eq!(denied.len(), 1, "and one denied record");
        let data = &decision[0].data;
        for field in [
            "call_id",
            "tool",
            "args_digest",
            "verdict",
            "rule_id",
            "rule_source",
            "matched_pattern",
            "reason",
            "ts",
        ] {
            assert!(data.get(field).is_some(), "{field} is carried: {data}");
        }
        assert_eq!(
            data["verdict"],
            json!("deny"),
            "the verdict as the engine spells it"
        );
        assert_eq!(
            data["rule_source"],
            json!("middleware"),
            "and the rule's source"
        );
        assert_eq!(
            decision[0].call_id.as_deref(),
            Some("call_7"),
            "the decision is tied to the call"
        );
        assert_eq!(
            denied[0].data["tool"],
            json!("Bash"),
            "the denied record names the tool"
        );
        assert_eq!(denied[0].call_id.as_deref(), Some("call_7"), "and the call");
    }

    #[test]
    fn an_allowing_verdict_records_the_decision_alone() {
        let (observer, handle, sink, _clock) = observer_at(Detail::Full, &ALL);
        observer.on_gate_decision(&gate_decision(GateVerdict::Allow));
        let records = recorded(&handle, &sink);
        assert_eq!(
            of_kind(&records, Kind::PermissionDecision).len(),
            1,
            "an allow records the decision alone"
        );
        assert_eq!(
            of_kind(&records, Kind::ToolDenied).len(),
            0,
            "and no denial"
        );
    }

    #[test]
    fn reset_clears_the_turn_state_but_not_the_sequence() {
        // After a reset the next turn is a fresh first turn — its history
        // a reset again — while the records keep counting from where the
        // sequence stood.
        let (observer, handle, sink, _clock) = observer_at(Detail::Full, &ALL);
        turn_end_by_hand(&observer, 1, true, &history(2));
        turn_end_by_hand(&observer, 2, true, &history(3));
        let baseline_before_reset = observer.state().history.len;
        LoopObserver::reset(&observer);
        turn_end_by_hand(&observer, 3, true, &history(3));
        let records = recorded(&handle, &sink);
        let histories = of_kind(&records, Kind::TurnHistory);
        assert_eq!(histories.len(), 3, "one history per turn end");
        assert_eq!(
            histories[2].data["reset"],
            json!(true),
            "the baseline was cleared"
        );
        assert!(
            baseline_before_reset > 0,
            "the baseline was set before the reset"
        );
        let seqs: Vec<u64> = records.iter().map(|record| record.seq).collect();
        assert!(
            seqs.windows(2).all(|w| w[0] < w[1]),
            "the sequence runs on: {seqs:?}"
        );
    }

    #[test]
    fn an_off_handle_leaves_the_clock_unread_even_for_a_delta() {
        // `delta` is the one callback that reads the clock before it takes
        // the state lock; over an off handle it returns at the `is_on`
        // check before either, and the clock is never read.
        let (clock, control) = ManualClock::shared();
        let observer = TelemetryObserver::with_clock(TelemetryHandle::disabled(), clock);
        observer.on_text_delta(&text_delta("a"));
        observer.on_thinking_delta(&thinking_delta("t"));
        assert_eq!(
            control.reads(),
            0,
            "no reading of the clock over an off handle"
        );
    }

    #[tokio::test]
    async fn an_off_handle_is_silent_through_a_real_run() {
        // Every callback the engine alone drives — `on_turn_end` and
        // `on_tool_post` among them — over a disabled handle: no reading of
        // the clock, which any of them would have asked for had it taken
        // the lock, and nothing to record.
        let (clock, control) = ManualClock::shared();
        let observer = Arc::new(TelemetryObserver::with_clock(
            TelemetryHandle::disabled(),
            clock,
        ));
        mock_run(
            MockApiClient::new("test-model").with_responses(vec![tool_turn(), text_turn()]),
            observer,
        )
        .await;
        assert_eq!(
            control.reads(),
            0,
            "no engine-built callback reads the clock over an off handle"
        );
    }

    /// One step the property test takes.
    ///
    /// Each step is one move the generated run makes on the history — append a
    /// message, rewrite one in place, or fail the turn — and the property reads
    /// the records the observer produced for it.
    #[derive(Debug, Clone)]
    enum Step {
        Append(usize),
        RewriteAt(usize),
        Fail,
    }

    #[test]
    fn deltas_and_resets_reconstruct_every_history() {
        // For any sequence of appends of one to four messages, rewrites of
        // any message — the first, the last, or one between — and failed
        // turns, the history records — a reset, or `from` after the
        // previous one — concatenate back to the history at each turn end,
        // message for message. The three steps are drawn one in three, the
        // rewrite index from the whole of `usize`, so every position of a
        // history is reachable. Driven on `history_delta` directly: the
        // same function the callback calls, over the baseline it keeps.
        let step = prop_oneof![
            any::<u8>().prop_map(|byte| Step::Append((byte as usize % 4) + 1)),
            any::<usize>().prop_map(Step::RewriteAt),
            Just(Step::Fail),
        ];
        let strategy = proptest::collection::vec(step, 1..32);
        proptest::proptest!(|(steps in strategy)| {
            let mut history: Vec<Message> = Vec::new();
            let mut baseline = HistoryBaseline::default();
            let mut reconstructed: Vec<Value> = Vec::new();
            let mut next_id = 0_usize;
            for step in steps {
                let success = !matches!(step, Step::Fail);
                match step {
                    Step::Append(n) => {
                        for _ in 0..n {
                            history.push(Message::user(format!("message {next_id}")));
                            next_id = next_id.saturating_add(1);
                        }
                    }
                    Step::RewriteAt(at) if !history.is_empty() => {
                        let index = at.rem_euclid(history.len());
                        history[index] = Message::user(format!("rewritten {next_id}"));
                        next_id = next_id.saturating_add(1);
                    }
                    Step::RewriteAt(_) | Step::Fail => {}
                }
                if success {
                    let all = ContentPolicy::with_default_capture(Detail::Full);
                    let (data, next) = history_delta(&history, &baseline, &all, false);
                    let messages = data["messages"].as_array().cloned().unwrap_or_default();
                    if data["reset"] == json!(true) {
                        reconstructed = messages;
                    } else {
                        let from = usize::try_from(data["from"].as_u64().unwrap_or(0)).unwrap_or(usize::MAX);
                        reconstructed.truncate(from);
                        reconstructed.extend(messages);
                    }
                    baseline = next;
                    let expected: Vec<Value> = history.iter().map(spelled).collect();
                    prop_assert_eq!(&reconstructed, &expected);
                }
            }
        });
    }

    #[test]
    fn a_configured_rule_is_named_as_itself_on_the_decision() {
        // A configured rule's id rides inside the reason the model reads;
        // the decision record carries it under its own key, read off the
        // shared prefix — and carries nothing under that key for a denial
        // the mode itself made.
        let (observer, handle, sink, _clock) = observer_at(Detail::Full, &ALL);
        let mut denied = gate_decision(GateVerdict::Deny);
        denied.decision.rule_id = "dch-permission-gate".to_string();
        denied.decision.reason = Some("denied by configured rule no-bash".to_string());
        observer.on_gate_decision(&denied);
        observer.on_gate_decision(&gate_decision(GateVerdict::Deny));
        let records = recorded(&handle, &sink);
        let decisions = of_kind(&records, Kind::PermissionDecision);
        assert_eq!(decisions.len(), 2, "{records:?}");
        assert_eq!(
            decisions[0].data["configured_rule"],
            json!("no-bash"),
            "the id beside the reason: {decisions:?}"
        );
        assert_eq!(
            decisions[0].data["reason"],
            json!("denied by configured rule no-bash"),
            "the reason stays as spelled"
        );
        assert_eq!(
            decisions[1].data["configured_rule"],
            serde_json::Value::Null,
            "a mode's own denial names no configured rule: {decisions:?}"
        );
    }
}
