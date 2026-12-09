//! The record vocabulary: the closed list of record kinds, the areas they
//! belong to, the envelope every sink writes one line of, and the parts a
//! producer hands the handle.
//!
//! The list is closed on purpose — a reader can enumerate it, a pin holds
//! it to its catalog, and a new kind is one table row here.

use serde::{Deserialize, Serialize};

use crate::config::{Capture, Detail};
use crate::redact::fnv1a64;
use serde_json::json;

/// The area of dch a record describes: the group its kind belongs to.
///
/// A reader filters by area before it reads a single payload. The wire
/// name's prefix follows the area for most kinds but not all: `guard.
/// repetition` is a `Model` record because it reads the model's output,
/// and every `queue.*` and `question.*` record is `Guard`. The area is
/// the catalog's assignment, not the prefix.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Area {
    /// The session and the process: open, config, resume, switch, close,
    /// and the signals that ended a run.
    ///
    /// Where the run's own story starts and ends: the first records of a
    /// session and the ones that survive the strictest cap.
    Session,

    /// A run and its turns: boundaries, history, compaction, fallbacks,
    /// budgets, and the loop and convergence guards.
    ///
    /// The loop's boundaries and its steering — what the engine did turn by
    /// turn, compaction included.
    Run,

    /// Model interactions: request shapes, streams, failures, responses,
    /// deltas, wire forensics, and the repetition guard.
    ///
    /// What crossed the wire to a provider and what came back — its shape
    /// always, and, at `Full` under the `wire` class, the request body
    /// scrubbed and cut at the field cap, and the response body in coalesced
    /// pieces of four `KiB`, unbounded in total; the repetition guard lives
    /// here because it reads the model's output.
    Model,

    /// Tool calls, results, and the calls that never ran.
    ///
    /// Every record about a tool call, whether the call ran, was refused, or
    /// was denied before dispatch.
    Tool,

    /// Permission decisions, mode changes, asks and answers.
    ///
    /// The policy's verdicts and the user's part in them.
    Permission,

    /// Steering: redaction and write-target guards, the queue, questions,
    /// the todo nudge, and provider changes.
    ///
    /// The paths dch takes around the engine: what it refused, redirected,
    /// queued or asked. Wire names in this area keep their own prefixes
    /// (`queue.*`, `question.*`), so filter by area rather than by prefix.
    Guard,

    /// The terminal's own hot path: frames, draws, bakes, resizes, input.
    ///
    /// What the TUI measures about itself, from one draw to one second of
    /// frames.
    Tui,

    /// Telemetry about telemetry and the relayed `tracing` stream.
    ///
    /// The recorder's own reports and what the relay lifts out of `tracing`.
    Telemetry,
}

macro_rules! class {
    (-) => {
        None
    };
    ($class:ident) => {
        Some(Capture::$class)
    };
}

/// One table for the whole catalog: a kind's variant, wire name, area,
/// minimum detail, record-level content class, field gate, what the
/// record carries, and whether anything in this build writes it.
///
/// One row per kind, `-` standing for no class, for no gate and for no
/// writer; every accessor and every variant's doc is generated from the
/// same row, so none of them can drift from the table. A new kind is one
/// row here.
macro_rules! catalog {
    (
        $( $variant:ident => $wire:literal, $area:ident, $detail:ident, $class:tt, $gate:tt, $carries:literal, $written:tt ; )*
    ) => {
        /// The closed vocabulary of record kinds, one variant per wire name.
        ///
        /// A kind names what happened; its accessors say where it belongs,
        /// from which detail it is recorded, and whether the whole record
        /// or one of its fields is content. The wire name is the
        /// `kind` field of every line, and [`Kind::ALL`] is the order the
        /// catalog lists them in.
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
        pub enum Kind {
            $(
                #[doc = concat!("The `", $wire, "` record: ", $carries, ".")]
                #[doc = ""]
                #[doc = concat!(
                    "A [`Area::", stringify!($area), "`] record from [`Detail::",
                    stringify!($detail), "`] detail",
                    gate_doc!($gate),
                    class_doc!($class),
                    ".",
                    written_doc!($written)
                )]
                #[serde(rename = $wire)]
                $variant,
            )*
        }

        impl Kind {
            /// Every kind, in catalog order.
            ///
            /// The order the table lists them in, which the catalog pin
            /// checks.
            pub const ALL: &'static [Kind] = &[ $( Kind::$variant, )* ];

            /// The wire name, the `kind` field of the line.
            ///
            /// The same text the serde rename writes.
            #[must_use]
            pub const fn name(self) -> &'static str {
                match self {
                    $( Kind::$variant => $wire, )*
                }
            }

            /// The kind a wire name spells, or `None` for one the catalog
            /// does not hold.
            ///
            /// The inverse of [`Kind::name`]: the relay reads a `kind` field
            /// off a `tracing` event and looks it up here, so an emitter that
            /// misspells a kind is relayed as a plain `trace.event` rather
            /// than failing the run.
            #[must_use]
            pub fn from_name(name: &str) -> Option<Kind> {
                Self::ALL.iter().copied().find(|kind| kind.name() == name)
            }

            /// The area of dch the record describes.
            ///
            /// The group the kind belongs to; the wire name's prefix
            /// follows it for most kinds, but `guard.repetition` is a
            /// `Model` record and `queue.*` are `Guard` records.
            #[must_use]
            pub const fn area(self) -> Area {
                match self {
                    $( Kind::$variant => Area::$area, )*
                }
            }

            /// The lowest detail that records the kind.
            ///
            /// Compared with the policy's detail in
            /// [`crate::config::ContentPolicy::records`].
            #[must_use]
            pub const fn min_detail(self) -> Detail {
                match self {
                    $( Kind::$variant => Detail::$detail, )*
                }
            }

            /// The record-level content class: the whole record is skipped
            /// unless that class is captured.
            ///
            /// This is the record-level class of the catalog:
            /// [`crate::config::ContentPolicy`] refuses the whole record
            /// unless the class is captured. A gated field is the other kind,
            /// [`Kind::field_gate`].
            #[must_use]
            pub const fn content_class(self) -> Option<Capture> {
                match self {
                    $( Kind::$variant => class!($class), )*
                }
            }

            /// The content class gating one field of the record.
            ///
            /// The emitter writes the content only when the class is
            /// captured. The observer, which records `tool.call`,
            /// `tool.result` and `turn.start` itself, writes a non-content
            /// stand-in otherwise — the input's bytes and hash, the result's
            /// digest, the query's length — so a metadata-only policy still
            /// records that the field existed. The relay keeps that shape for
            /// the tool pair and drops the prompt-gated fields by name before
            /// it could stand in for them. The record itself is never skipped
            /// for its gate; only [`Kind::content_class`] does that.
            #[must_use]
            pub const fn field_gate(self) -> Option<Capture> {
                match self {
                    $( Kind::$variant => class!($gate), )*
                }
            }

            /// Whether the record can carry content at all.
            ///
            /// True for a record-level class or a gated field alike, which
            /// is what the session byte cap refuses first: once a session
            /// has run past its cap, these are the records it stops
            /// writing while metadata keeps flowing.
            #[must_use]
            pub const fn is_content_bearing(self) -> bool {
                match self {
                    $( Kind::$variant => is_content!($class, $gate), )*
                }
            }

            /// Whether the recorder itself stamps this kind, on its own
            /// thread, between the records it dispatches.
            ///
            /// The notices and the snapshots are stamped when made and
            /// delivered when a sink takes them, so one can reach a file
            /// after a record the producers stamped later: `1, 3, 2` is a
            /// valid order, not a drop of `2` nor a new process's clock.
            /// A reader keeps the clock across such a record and reads the
            /// gap as a gap only once a later record proves the number
            /// missing. Distinct from the totals' rule, which counts a
            /// `session.switch` as the run's own.
            #[must_use]
            pub const fn is_recorder_notice(self) -> bool {
                matches!(
                    self,
                    Kind::TelemetryDropped
                        | Kind::TelemetrySink
                        | Kind::MetricsSnapshot
                        | Kind::SessionClose
                        | Kind::SessionSwitch
                )
            }

            /// Whether anything in this build writes the kind.
            ///
            /// `false` for a kind the catalog holds as vocabulary alone: its
            /// row names the shape, no record of it is written, and its doc
            /// says so. The catalog pin holds the set of them.
            #[must_use]
            pub const fn is_written_in_this_build(self) -> bool {
                match self {
                    $( Kind::$variant => written!($written), )*
                }
            }
        }
    };
}

/// The sentence a kind's doc carries when nothing writes it.
///
/// Nothing for a kind something writes, and one sentence for the rest, so a
/// reader of a variant's doc sees at once that no record of it is written.
macro_rules! written_doc {
    (yes) => {
        ""
    };
    (-) => {
        " Nothing in this build writes this kind; the catalog holds it as vocabulary."
    };
}

/// The row's written column, as a value.
///
/// The column [`written_doc`] reads, answered as a `bool` by
/// [`Kind::is_written_in_this_build`].
macro_rules! written {
    (yes) => {
        true
    };
    (-) => {
        false
    };
}

/// The one field each gated kind keeps behind its class: the name an
/// emitter gives the field, whichever path the record takes.
///
/// The catalog names the class a kind's gate holds; this names the field
/// it holds it on, so the relay's gate for a `tracing` emitter and the
/// observer's own gate withhold the same field by the same name. One row
/// per gated kind — the pin holds the two tables to each other.
macro_rules! gated_fields {
    ($($kind:ident => $field:literal;)*) => {
        impl Kind {
            /// The field this kind's gate holds, when it has one.
            ///
            /// The name the emitter must give the field for the relay to
            /// withhold it; `None` for a kind with no field gate.
            #[must_use]
            pub const fn gated_field(self) -> Option<&'static str> {
                match self {
                    $( Kind::$kind => Some($field), )*
                    _ => None,
                }
            }
        }
    };
}

gated_fields! {
    SessionOpen => "env";
    SessionResume => "title";
    TurnStart => "query";
    ModelRequestShape => "system_prompt";
    ToolCall => "input";
    ToolResult => "result";
}

macro_rules! class_doc {
    (-) => {
        ""
    };
    ($class:ident) => {
        concat!(
            "; a record of content class [`Capture::",
            stringify!($class),
            "`], skipped unless that class is captured"
        )
    };
}

macro_rules! gate_doc {
    (-) => {
        ""
    };
    ($gate:ident) => {
        concat!(
            "; one field is content of class [`Capture::",
            stringify!($gate),
            "`], written only when that class is captured"
        )
    };
}

macro_rules! is_content {
    (-, -) => {
        false
    };
    ($class:tt, $gate:tt) => {
        true
    };
}

catalog! {
    SessionOpen => "session.open", Session, Lifecycle, -, Env,
        "process and session facts at start — pid, ppid, mode, argv with the resume id redacted and the task replaced by its marker unless `prompts` is captured, version, resume origin; the `env` object only when `env` is captured", yes;
    SessionConfig => "session.config", Session, Full, Env, -,
        "the file the configuration came from, and the effective configuration with every value under a secret-naming key a fingerprint and every secret-shaped string scrubbed", yes;
    SessionResume => "session.resume", Session, Lifecycle, -, Prompts,
        "the session id loaded, the model it ran, the count of messages restored, whether the snapshot or the transcript seeded the history, the title and the permission mode it ran under", yes;
    SessionSwitch => "session.switch", Session, Lifecycle, -, -,
        "the previous and the next session ids when a new session starts in one process", yes;
    SessionClose => "session.close", Session, Lifecycle, -, -,
        "exit — normal or forced — the recorder's totals: records queued and dropped, sink errors, the elapsed time, and the records by kind", yes;
    ProcessSignal => "process.signal", Session, Lifecycle, -, -,
        "the signal — SIGINT or SIGTERM, CTRL_C on Windows — the phase it arrived in (construction, run or finalize) and whether it is the one forcing the exit", yes;
    RunStart => "run.start", Run, Lifecycle, -, -,
        "the session id the run belongs to, which the recorder keys the sinks on", yes;
    RunEnd => "run.end", Run, Lifecycle, -, -,
        "success or error, turns, duration, token totals, context figure, and `unfinished_input` under the prompt class by the writer", yes;
    TurnStart => "turn.start", Run, Lifecycle, -, Prompts,
        "the turn number and the `query`, or only its length when `prompts` is not captured", yes;
    TurnEnd => "turn.end", Run, Lifecycle, -, -,
        "turn, success, duration, usage by kind, stop reason as the engine spells it, context tokens, window and cost", yes;
    TurnHistory => "turn.history", Run, Full, Prompts, -,
        "the messages added since the previous turn end, role and parts", yes;
    CompactionPre => "compaction.pre", Run, Lifecycle, -, -,
        "the reason and the token counts before a compaction", yes;
    CompactionDone => "compaction.done", Run, Lifecycle, -, -,
        "tokens before and after, evicted, and the stage that finished", yes;
    CompactionFailed => "compaction.failed", Run, Lifecycle, -, -,
        "the stage and the error of a compaction that did not complete", yes;
    CompactionManual => "compaction.manual", Run, Lifecycle, -, -,
        "a compaction the user asked for and its outcome — applied, declined or failed; the engine's own words stay on the notice the user reads", yes;
    Fallback => "fallback", Run, Lifecycle, -, -,
        "the model left and the one taken instead", yes;
    ModelSwitch => "model.switch", Run, Lifecycle, -, -,
        "from and to of a model switch", yes;
    TransportFallback => "transport.fallback", Run, Lifecycle, -, -,
        "the turn it happened in and the stop reason that brought it about", yes;
    BudgetWarn => "budget.warn", Run, Lifecycle, -, -,
        "the dimension, the amount spent and the limit", yes;
    LoopDetected => "loop.detected", Run, Full, -, -,
        "the pattern detected and how many times it repeated", yes;
    ConvergenceDetected => "convergence.detected", Run, Full, -, -,
        "the action taken", yes;
    ToolSurface => "tool.surface", Run, Full, -, -,
        "the tools added, removed or changed", yes;
    ModelRequestShape => "model.request_shape", Model, Full, -, Prompts,
        "model, provider family, the host of the endpoint the built client posts to, without its path — a stock profile's default included — the turn ceiling, the context window and the tools advertised as a comma-joined list; the `system_prompt` itself only when `prompts` is captured, its length always", yes;
    ModelStream => "model.stream", Model, Lifecycle, -, -,
        "turn, model, usage, time to first delta and the delta count", yes;
    ModelFailure => "model.failure", Model, Lifecycle, -, -,
        "turn, model and the error text", yes;
    ModelAttemptReset => "model.attempt_reset", Model, Lifecycle, -, -,
        "turn and attempt of a reset", yes;
    ModelResponse => "model.response", Model, Full, Responses, -,
        "the turn's text and usage", yes;
    ModelTextDelta => "model.text_delta", Model, Full, Responses, -,
        "text deltas coalesced into at most one record per 250 ms or 4 KiB", yes;
    ModelThinkingDelta => "model.thinking_delta", Model, Full, Responses, -,
        "thinking deltas coalesced into at most one record per 250 ms or 4 KiB", yes;
    ModelWire => "model.wire", Model, Lifecycle, -, -,
        "an exchange's shape — provider request id and rate-limit figures; the three model.wire_* kinds carry its bytes", yes;
    ModelWireRequest => "model.wire_request", Model, Full, Wire, -,
        "the request head and body as the tap saw them — the method, the url with key-like query values redacted, the headers by name with credentials null, the body scrubbed of credentials and cut at the field cap", yes;
    ModelWireResponse => "model.wire_response", Model, Full, Wire, -,
        "the response's status, its rate-limit and request-id headers, and the time to its head", yes;
    ModelWireChunk => "model.wire_chunk", Model, Full, Wire, -,
        "the response's body as it arrived — streamed frames coalesced, or a whole body once", yes;
    ModelAux => "model.aux", Model, Full, -, -,
        "an out-of-loop request — its purpose (a session title or a context-window probe), the model, the duration and the outcome; a title's length, or the window a route gave and the route's name", yes;
    GuardRepetition => "guard.repetition", Model, Lifecycle, -, -,
        "turn, period bytes, repeats and partial text bytes", yes;
    ToolCall => "tool.call", Tool, Lifecycle, -, ToolIo,
        "turn, tool, call id and the `input`, or its bytes and hash when `tool_io` is not captured", yes;
    ToolResult => "tool.result", Tool, Lifecycle, -, ToolIo,
        "call id, tool, is_error, duration, the result's `engine:<hex>` digest when the engine took one — its own, which no `fnv1a64:` hash matches — the `result` text only when `tool_io` is captured, and its `result_bytes` — the kept length, cut at the capture's ceiling — whenever a capture held the call", yes;
    ToolDenied => "tool.denied", Tool, Lifecycle, -, -,
        "the call id and verdict of a call that never ran", yes;
    PermissionDecision => "permission.decision", Permission, Lifecycle, -, -,
        "turn, call id, tool, args digest, verdict, rule, the configured rule's id when one denied, source, pattern and reason", yes;
    PermissionMode => "permission.mode", Permission, Lifecycle, -, -,
        "from and to in their wire spellings, and who asked for a mode change", yes;
    PermissionAsk => "permission.ask", Permission, Full, -, -,
        "tool, category, mode and the input's field names as a comma-joined list — never a value; written only when a resolver stands to be asked", yes;
    PermissionAnswer => "permission.answer", Permission, Full, -, -,
        "the resolution as loopctl names it, how long the user took, and how many rules an `always` answer stored — absent for a plain once", yes;
    GuardRedaction => "guard.redaction", Guard, Full, -, -,
        "the action — a refused overwrite — and the target it names, a path, a heredoc's delimiter or a redirection's word; never the secret, and the scrub itself is loopctl's to report", yes;
    GuardWriteTarget => "guard.write_target", Guard, Full, -, -,
        "a write-family target refused for its kind: the target, and the kind found — a pipe, a device, a directory", yes;
    QueueEnqueue => "queue.enqueue", Guard, Full, -, -,
        "the kind of queued input — prompt, steer or correction — and its length in characters, never its text", yes;
    QueueDrain => "queue.drain", Guard, Full, -, -,
        "how many queued inputs drained", -;
    QueueEdit => "queue.edit", Guard, Full, -, -,
        "the edited entry's index in the queue and its new length in characters", yes;
    QueueRefused => "queue.refused", Guard, Full, -, -,
        "the queued input refused — a prompt or a correction whose send the driver could not take — and why", yes;
    QuestionAsked => "question.asked", Guard, Full, -, -,
        "how many questions one request asked", yes;
    QuestionAnswered => "question.answered", Guard, Full, -, -,
        "how many questions were asked, how many were answered, how long the tool waited, and whether the reader vanished before the batch completed", yes;
    TodoNudge => "todo.nudge", Guard, Full, -, -,
        "the reminder's message and undone count, relayed as the loop emits it", yes;
    ProviderChanged => "provider.changed", Guard, Lifecycle, -, -,
        "from and to of a provider change — the families as the wire spells them — with the model and the endpoint's host it moved to", yes;
    TuiFrame => "tui.frame", Tui, Lifecycle, -, -,
        "per second of drawing: draws, animation wakes, the worst draw, the cycle and input-to-draw percentiles, and the transcript's rows", yes;
    TuiDraw => "tui.draw", Tui, Trace, -, -,
        "one draw's duration and the arm that asked for it", yes;
    TuiBake => "tui.bake", Tui, Full, -, -,
        "a transcript bake's duration, the rows it baked, and the cause noted at its invalidation", yes;
    TuiResize => "tui.resize", Tui, Full, -, -,
        "the terminal's new columns and rows", yes;
    TuiInput => "tui.input", Tui, Trace, Input, -,
        "the key code and modifiers, never the composed text", -;
    MetricsSnapshot => "metrics.snapshot", Telemetry, Lifecycle, -, -,
        "dch's metric series, loopctl's rollup when hooked in, and the recorder's own figures — written on its timer and after every run's end", yes;
    TraceEvent => "trace.event", Telemetry, Lifecycle, -, -,
        "level, target, message, fields and span path of a relayed event", yes;
    TraceSpan => "trace.span", Telemetry, Full, -, -,
        "the open or close of a loopctl span with duration and outcome", yes;
    TelemetryDropped => "telemetry.dropped", Telemetry, Lifecycle, -, -,
        "records dropped since the last report, by reason", yes;
    TelemetrySink => "telemetry.sink", Telemetry, Lifecycle, -, -,
        "a sink that failed, reached its byte cap, was taken out of the run, was skipped at startup, or had its rotation switched off for the run: its name, and the error text or the reason", yes;
}

/// The envelope: one JSON object per line, the producers' records in
/// `seq` order.
///
/// The fields are declared in wire order, which is the order every line
/// shows them in. `ts` is written as RFC 3339 with exactly six fractional
/// digits whatever the nanosecond remainder, so a reader never has to
/// parse two shapes of the same field. A reader may still meet one of the
/// recorder's own notices — a sink's failure, a drop report — after a
/// record with a larger `seq`, since a notice is written after the batch
/// that produced it; ordering by `seq` restores the arrival order for
/// them.
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct Record {
    /// Process-wide, gap-free per recorder; a gap means dropped records.
    ///
    /// Assigned in queue order under the sending lock, so a reader sorting by
    /// it sorts by arrival.
    pub seq: u64,

    /// The wall clock at emission, RFC 3339 with microseconds on the wire.
    ///
    /// Stamped by the producer, not the recorder; `ts_us` is the same instant
    /// as an integer. The serializer below writes it with exactly six
    /// fractional digits, truncating any nanosecond remainder rather than
    /// rounding it, so a reader never parses two shapes of one field.
    pub ts: chrono::DateTime<chrono::Utc>,

    /// The same instant as microseconds since the epoch, exact in a 53-bit
    /// integer where nanoseconds would not be.
    ///
    /// The integer twin of `ts`: the same instant for a reader that sorts
    /// or diffs without parsing a date, and exact in the 53 bits a
    /// double-precision number holds. Nanoseconds would not be, which is
    /// why the field is microseconds. The field is unsigned, so a wall
    /// clock before 1970 reads 0 here while `ts` still tells the truth.
    pub ts_us: u64,

    /// Nanoseconds since the recorder started — the only clock safe for
    /// intervals, since the wall clock can step.
    ///
    /// The only clock safe for intervals: the wall clock can step under NTP
    /// or a suspend, the monotonic one cannot. The difference between two
    /// records' `mono_ns` is a duration; the difference between their
    /// `ts_us` is not reliably one.
    pub mono_ns: u64,

    /// The loop's session id; absent until the first `run.start` names it.
    ///
    /// Stamped by the producer with the session the handles knew at that
    /// moment, and rewritten by the recorder only where a batch switches
    /// sessions: every record from the switch on carries the session the
    /// switch named, whatever the producer stamped, since the queue's
    /// order says those records are the new run's. A record stamped before
    /// the first `run.start` was published keeps `null`, and is adopted into
    /// the session's directory that way.
    pub session: Option<uuid::Uuid>,

    /// The turn the record belongs to, where one applies.
    ///
    /// Numbered from zero within a run, as the engine numbers its turns;
    /// `None` outside a turn.
    pub turn: Option<usize>,

    /// The tool call id, where one applies.
    ///
    /// The id the model gave the call, so a call and its result can be
    /// matched.
    pub call_id: Option<String>,

    /// The enclosing `tracing` span path, when the record came through the
    /// relay or its producer named one.
    ///
    /// The chain of `tracing` spans open when the event was lifted,
    /// outermost first, joined with ` > `; filled from [`Parts::span`], so
    /// a producer that knows its span may set it too. `None` on every
    /// typed record that does not, and on an event raised outside any span.
    pub span: Option<String>,

    /// What happened.
    ///
    /// The kind, from the closed catalog.
    pub kind: Kind,

    /// The kind's payload; every string in it has been scrubbed and capped.
    ///
    /// Scrubbed and capped on the recorder thread, before any sink sees it.
    pub data: serde_json::Value,
}

impl Serialize for Record {
    /// Write the envelope as one JSON object with its fields in wire order.
    ///
    /// The order is this method's, field by field, and the wire-order pin
    /// holds it to the wire order. `ts` is written as the microsecond string
    /// described on the field; every other field is serde's own rendering.
    /// Reading the line back is the derived `Deserialize`, which accepts the
    /// fields in any order.
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        use serde::ser::SerializeStruct as _;
        let ts = self
            .ts
            .to_rfc3339_opts(chrono::SecondsFormat::Micros, false);
        let mut state = serializer.serialize_struct("Record", 10)?;
        state.serialize_field("seq", &self.seq)?;
        state.serialize_field("ts", &ts)?;
        state.serialize_field("ts_us", &self.ts_us)?;
        state.serialize_field("mono_ns", &self.mono_ns)?;
        state.serialize_field("session", &self.session)?;
        state.serialize_field("turn", &self.turn)?;
        state.serialize_field("call_id", &self.call_id)?;
        state.serialize_field("span", &self.span)?;
        state.serialize_field("kind", &self.kind)?;
        state.serialize_field("data", &self.data)?;
        state.end()
    }
}

impl Record {
    /// Stamp a producer's parts into an envelope.
    ///
    /// The stamping is the caller's whole share of the work — sequence,
    /// both clocks and the session id — so the record that reaches the
    /// queue is complete, and the recorder thread only scrubs, caps and
    /// writes.
    #[must_use]
    pub fn stamped(
        parts: Parts<'_>,
        seq: u64,
        ts: chrono::DateTime<chrono::Utc>,
        mono_ns: u64,
        session: Option<uuid::Uuid>,
    ) -> Self {
        let ts_us = u64::try_from(ts.timestamp_micros()).unwrap_or(0);
        Self {
            seq,
            ts,
            ts_us,
            mono_ns,
            session,
            turn: parts.turn,
            call_id: parts.call_id.map(str::to_owned),
            span: parts.span.map(str::to_owned),
            kind: parts.kind,
            data: parts.data,
        }
    }
}

/// What a producer hands the handle: the kind, the correlation it knows,
/// and the payload.
///
/// Built on the caller's stack and consumed by `record`: the call id is
/// borrowed for the stamping, which copies it, and the payload moves
/// into the envelope as it stands — scrubbing and capping are the
/// recorder's, so a producer never pays for a large result.
#[derive(Debug, Clone, PartialEq)]
pub struct Parts<'a> {
    /// What happened.
    ///
    /// The kind, from the closed catalog.
    pub kind: Kind,

    /// The turn, when the producer is inside one.
    ///
    /// Numbered from zero within a run, as the engine numbers its turns.
    pub turn: Option<usize>,

    /// The tool call id, when the record is about a call.
    ///
    /// Borrowed for the stamping, which copies it into the envelope.
    pub call_id: Option<&'a str>,

    /// The enclosing span path, when the producer knows one.
    ///
    /// Borrowed for the stamping, which copies it into the envelope's
    /// `span`. The relay fills it with the chain of `tracing` spans open
    /// at the event; a typed producer usually leaves it `None`.
    pub span: Option<&'a str>,

    /// The payload, before scrubbing and capping.
    ///
    /// Any JSON; the recorder walks every string in it.
    pub data: serde_json::Value,
}

/// The handle's answer to a record: it took the record, or the policy or a
/// full or closed queue turned it away.
///
/// Returned by `record`, which is `#[must_use]` for what it tells:
/// `Queued` means the record is in the queue, `Skipped` that it is not,
/// and only a full or closed queue is counted as a drop. What the sinks then
/// do with a queued record is theirs to say.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Recorded {
    /// The record is in the queue.
    ///
    /// The recorder will hand it to the sinks unless the process ends
    /// first; whether a sink takes it is the sink's own answer, reported
    /// as a sink error or a cap refusal when it does not.
    Queued,

    /// The record was not taken: the policy does not record the kind, the
    /// handle is disabled, or the queue was full or closed (the last two
    /// are counted).
    ///
    /// Three causes, one answer: the policy does not record the kind, the
    /// handle is disabled, or the queue was full or closed. Only the last
    /// is counted — the first two are decisions, not losses, and a closed
    /// queue is a recorder that has stopped taking.
    Skipped,
}

/// Whether `key` is a record's own — a gated field's name, its stand-ins,
/// or a field the export strips always — and so never cut by the cap.
///
/// The export gate finds a withheld field by name; a key the cap cut to
/// `inpu` would pass the gate by, carrying its content to an export.
#[must_use]
pub(crate) fn reserved_key(key: &str) -> bool {
    let bare = key
        .strip_suffix("_bytes")
        .or_else(|| key.strip_suffix("_hash"))
        .unwrap_or(key);
    Kind::ALL
        .iter()
        .any(|kind| kind.gated_field() == Some(bare))
        || matches!(
            bare,
            "unfinished_input" | "message" | "fields" | "argv" | "args_digest"
        )
}

/// A copy of `record` with the content an export sink's policy does not
/// capture removed.
///
/// The export gate: the kind's gated field goes unless `policy` captures
/// its class, both read from the catalog's own accessors, and a stand-in of
/// the field's byte count alone takes its place, so a reader of the export
/// tells a withheld field from one that never existed — no digest rides
/// with it, an unkeyed hash of a short answer being the answer by another
/// name. A stand-in already in the record, written by the relay or the
/// observer for a class the session does not capture, keeps its byte
/// count and loses its digest. A bare payload the cap turned into the
/// truncation marker is that bare payload still: withheld to its byte
/// count, its leading text and digest gone with it. A payload that is not
/// an object is withheld whole the same way when its kind is gated and
/// the class is not captured: a bare string is the text itself; a trace
/// record's is free-form content with no field to strip, and goes whole.
/// `run.end`'s `unfinished_input` goes always from an export, its gate
/// being the writer's prompt class for the file sink alone;
/// `trace.event`'s `message` and `fields` and `trace.span`'s `fields` go
/// always, being whatever the engine logged, free-form; and
/// `session.open`'s `argv` goes always, since a task given on the command
/// line is an argument. A `permission.decision`'s `args_digest`, an
/// unkeyed hash of the tool's input, goes unless `tool_io` is captured; a
/// `turn.history`'s messages have their parts read under the export's own
/// policy again — user text and images as `prompts`, assistant text and
/// thinking as `responses`, tool input and output as `tool_io`, a
/// withheld part by its byte count — since the session's policy may have
/// kept what this export's does not. Everything else stays as the
/// recorder scrubbed it, and a record with no gate and no payload object
/// is returned as it is.
#[must_use]
pub fn strip_for(policy: &crate::config::ContentPolicy, record: &Record) -> Record {
    let mut copy = record.clone();
    let withheld = record
        .kind
        .field_gate()
        .is_some_and(|class| !policy.captures(class));
    let Some(data) = copy.data.as_object_mut() else {
        if withheld && let Some(field) = record.kind.gated_field() {
            let spelled = record
                .data
                .as_str()
                .map_or_else(|| record.data.to_string(), str::to_owned);
            copy.data = json!({ format!("{field}_bytes"): spelled.len() });
        } else if matches!(record.kind, Kind::TraceEvent | Kind::TraceSpan) {
            copy.data = serde_json::Value::Null;
        }
        return copy;
    };
    if withheld && let Some(field) = record.kind.gated_field() {
        if let Some(value) = data.remove(field) {
            export_stand_in(data, field, &value);
        } else if capped_marker(data) {
            let bytes = data.get("bytes").cloned();
            data.clear();
            if let Some(bytes) = bytes {
                data.insert(format!("{field}_bytes"), bytes);
            }
        }
        data.remove(format!("{field}_hash").as_str());
    }
    if matches!(record.kind, Kind::TraceEvent | Kind::TraceSpan) && capped_marker(data) {
        copy.data = serde_json::Value::Null;
        return copy;
    }
    match record.kind {
        Kind::RunEnd => {
            data.remove("unfinished_input");
        }
        Kind::TraceEvent => {
            data.remove("message");
            data.remove("fields");
        }
        Kind::TraceSpan => {
            data.remove("fields");
        }
        Kind::SessionOpen => {
            data.remove("argv");
        }
        Kind::PermissionDecision if !policy.captures(Capture::ToolIo) => {
            data.remove("args_digest");
        }
        Kind::TurnHistory => history_under(data, policy),
        _ => {}
    }
    copy
}

/// Whether a payload is the cap's truncation marker.
///
/// A bare string the redactor replaced by its leading text, byte count and
/// digest: with the gated field absent, such a marker is that field still.
#[must_use]
fn capped_marker(data: &serde_json::Map<String, serde_json::Value>) -> bool {
    data.get("truncated")
        .is_some_and(|flag| flag == &json!(true))
        && data.get("text").is_some_and(serde_json::Value::is_string)
        && data.get("bytes").is_some_and(serde_json::Value::is_u64)
}

/// Read a `turn.history`'s messages under the export's own policy.
///
/// The observer already read each part under the session's policy; an
/// export sink's policy may be narrower, and the history line would carry
/// the model's replies and every tool result inside it by the back door.
/// The same mapping, over the serialized part: a part's class by its
/// `type` and, for text, by the role; a withheld field stands in by its
/// byte count alone; a part of a kind this crate does not know stands in
/// whole, since it cannot say which class the part is.
fn history_under(
    data: &mut serde_json::Map<String, serde_json::Value>,
    policy: &crate::config::ContentPolicy,
) {
    use serde_json::Value;
    let Some(messages) = data.get_mut("messages").and_then(Value::as_array_mut) else {
        return;
    };
    for message in messages {
        let user = message.get("role").and_then(Value::as_str) == Some("user");
        let Some(parts) = message.get_mut("parts").and_then(Value::as_array_mut) else {
            continue;
        };
        for part in parts {
            let Some(kind) = part.get("type").and_then(Value::as_str) else {
                let bytes = part.to_string().len();
                *part = json!({ "withheld": true, "bytes": bytes });
                continue;
            };
            let (class, fields): (Capture, &[&str]) = match kind {
                "text" => (
                    if user {
                        Capture::Prompts
                    } else {
                        Capture::Responses
                    },
                    &["text"],
                ),
                "image" => (Capture::Prompts, &["source"]),
                "thinking" => (Capture::Responses, &["text", "redacted", "signature"]),
                "tool_call" => (Capture::ToolIo, &["input"]),
                "tool_result" => (Capture::ToolIo, &["output"]),
                _ => {
                    let bytes = part.to_string().len();
                    *part = json!({ "withheld": true, "bytes": bytes });
                    continue;
                }
            };
            if policy.captures(class) {
                continue;
            }
            let Some(slot) = part.as_object_mut() else {
                continue;
            };
            for field in fields {
                if let Some(value) = slot.get_mut(*field) {
                    let bytes = value
                        .as_str()
                        .map_or_else(|| value.to_string().len(), str::len);
                    *value = json!({ "withheld": true, "bytes": bytes });
                }
            }
        }
    }
}

/// The export's stand-in for a withheld field: its byte count alone.
///
/// The relay's stand-in for the file sink carries a digest besides, which
/// tells two withheld values apart; an export's reader must not learn even
/// that much of an answer it was not sent.
fn export_stand_in(
    fields: &mut serde_json::Map<String, serde_json::Value>,
    field: &str,
    value: &serde_json::Value,
) {
    let spelled = value
        .as_str()
        .map_or_else(|| value.to_string(), str::to_owned);
    let bytes = value
        .as_object()
        .filter(|marker| capped_marker(marker))
        .and_then(|marker| marker.get("bytes"))
        .and_then(serde_json::Value::as_u64)
        .unwrap_or_else(|| u64::try_from(spelled.len()).unwrap_or(u64::MAX));
    fields.insert(format!("{field}_bytes"), json!(bytes));
}

/// The two figures the observer writes for a tool call it records itself,
/// by the same names and over the same bytes, so a reader sees one shape
/// for a withheld field whichever path the record took: a string field is
/// taken as its own text, since a `tracing` emitter passes a tool's input
/// as the JSON text it serialized itself, and re-encoding that text would
/// add quotes to what the observer hashed without them.
///
/// A tool result's stand-in is the `fnv1a64` of its text; the observer's
/// own record of a result carries the engine's digest under the `engine:`
/// label instead, and the two never match.
pub(crate) fn stand_in(
    fields: &mut serde_json::Map<String, serde_json::Value>,
    field: &str,
    value: &serde_json::Value,
) {
    let spelled = value
        .as_str()
        .map_or_else(|| value.to_string(), str::to_owned);
    fields.insert(format!("{field}_bytes"), json!(spelled.len()));
    fields.insert(
        format!("{field}_hash"),
        json!(format!("fnv1a64:{:016x}", fnv1a64(spelled.as_bytes()))),
    );
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use super::*;

    #[test]
    fn a_gated_kind_without_a_payload_object_is_withheld_by_its_bytes() {
        // The strip works on an object; a gated kind whose payload is not
        // one — a bare string, which is the text itself, a number, null, an
        // array — is withheld whole under a policy that does not capture its
        // class, replaced by the byte count alone; and a kind with no gate
        // comes back as it is, whatever its payload.
        let policy = crate::config::ContentPolicy {
            detail: Detail::Full,
            capture: BTreeSet::new(),
        };
        for data in [
            json!("text"),
            json!(7),
            serde_json::Value::Null,
            json!([1, 2]),
        ] {
            let withheld = strip_for(&policy, &stamped(Kind::TurnStart, data.clone()));
            // A string is its own text; anything else, its JSON spelling.
            let bytes = data
                .as_str()
                .map_or_else(|| data.to_string().len(), str::len);
            assert_eq!(
                withheld.data,
                json!({ "query_bytes": bytes }),
                "the gated payload withheld by its bytes: {data}"
            );
            let plain = strip_for(&policy, &stamped(Kind::RunStart, data.clone()));
            assert_eq!(plain.data, data, "an ungated payload as it is: {data}");
        }
    }

    #[test]
    fn an_export_withholds_a_field_by_its_bytes_and_no_digest() {
        // The export's stand-in is the byte count alone: the file sink's
        // carries a hash that tells two withheld answers apart, and an
        // export's reader must not learn even that.
        let policy = crate::config::ContentPolicy {
            detail: Detail::Full,
            capture: [Capture::Responses].into_iter().collect(),
        };
        let stripped = strip_for(
            &policy,
            &stamped(
                Kind::TurnStart,
                json!({ "turn": 1, "query": "a short answer" }),
            ),
        );
        assert_eq!(
            stripped.data,
            json!({ "turn": 1, "query_bytes": 14 }),
            "the byte count alone rides the export, under no other name: {stripped:#?}"
        );
        // The shape the relay and the observer write when the session's own
        // policy withheld the field: the count is theirs, the digest must
        // not ride.
        let relayed = strip_for(
            &policy,
            &stamped(
                Kind::ToolCall,
                json!({ "tool": "Bash", "input_bytes": 21, "input_hash": "fnv1a64:0000000000000001" }),
            ),
        );
        assert_eq!(
            relayed.data,
            json!({ "tool": "Bash", "input_bytes": 21 }),
            "a stand-in's digest leaves with the field it stands for: {relayed:#?}"
        );
        let bare = strip_for(&policy, &stamped(Kind::TurnStart, json!({ "turn": 2 })));
        assert_eq!(
            bare.data,
            json!({ "turn": 2 }),
            "nothing withheld, nothing invented: {bare:#?}"
        );
    }

    #[test]
    fn a_capped_bare_payload_is_withheld_to_its_bytes() {
        // A prompt longer than the field cap arrives at the gate as the
        // cap's marker — leading text, byte count, digest — with no `query`
        // to remove; the gate saw an object and passed it whole. The
        // marker is the bare payload still: its count rides, its text and
        // digest do not.
        let policy = crate::config::ContentPolicy {
            detail: Detail::Full,
            capture: [Capture::ToolIo].into_iter().collect(),
        };
        let stripped = strip_for(
            &policy,
            &stamped(
                Kind::TurnStart,
                json!({
                    "truncated": true,
                    "bytes": 900,
                    "hash": "fnv1a64:0000000000000001",
                    "text": "QUERY PREFIX"
                }),
            ),
        );
        assert_eq!(
            stripped.data,
            json!({ "query_bytes": 900 }),
            "the bare payload's count alone: {stripped:#?}"
        );
        let structured = strip_for(
            &crate::config::ContentPolicy {
                detail: Detail::Full,
                capture: BTreeSet::new(),
            },
            &stamped(
                Kind::ToolResult,
                json!({ "tool": "Bash", "result": {
                    "truncated": true, "bytes": 40, "hash": "fnv1a64:2", "text": "OUTPUT PREFIX"
                }}),
            ),
        );
        assert_eq!(
            structured.data,
            json!({ "tool": "Bash", "result_bytes": 40 }),
            "a capped structured field's count is the marker's own: {structured:#?}"
        );
    }

    #[test]
    fn a_trace_payload_that_is_not_an_object_goes_whole() {
        // The trace's content is free-form, and a payload that is not an
        // object has no `message` or `fields` to strip: it goes whole,
        // whatever a producer put there. Any other kind's bare payload is
        // left to its gate.
        let policy = crate::config::ContentPolicy {
            detail: Detail::Full,
            capture: BTreeSet::new(),
        };
        for kind in [Kind::TraceEvent, Kind::TraceSpan] {
            for data in [json!("a bare message"), json!(7), json!(["a", "b"])] {
                let stripped = strip_for(&policy, &stamped(kind, data.clone()));
                assert!(
                    stripped.data.is_null(),
                    "{kind:?}: {data} goes whole: {stripped:#?}"
                );
            }
        }
        let kept = strip_for(&policy, &stamped(Kind::RunStart, json!("bare, ungated")));
        assert_eq!(
            kept.data,
            json!("bare, ungated"),
            "an ungated kind as it is"
        );
        // A bare trace payload longer than the field cap reaches the gate
        // as the cap's marker — an object, with the retained prefix and the
        // digest. It is the bare payload still, and is withheld as one; a
        // structured trace record keeps its metadata, stripped as before.
        for kind in [Kind::TraceEvent, Kind::TraceSpan] {
            let capped = strip_for(
                &policy,
                &stamped(
                    kind,
                    json!({ "truncated": true, "bytes": 9_000, "hash": "fnv1a64:3", "text": "PREFIX" }),
                ),
            );
            assert!(
                capped.data.is_null(),
                "{kind:?}: the capped bare payload is withheld whole: {capped:#?}"
            );
        }
        let structured = strip_for(
            &policy,
            &stamped(
                Kind::TraceEvent,
                json!({ "message": "kept", "fields": { "a": 1 }, "level": "INFO", "target": "dch" }),
            ),
        );
        assert_eq!(
            structured.data,
            json!({ "level": "INFO", "target": "dch" }),
            "a structured trace record's metadata stays: {structured:#?}"
        );
    }

    #[test]
    fn a_typeless_part_and_a_thinking_signature_are_withheld_under_their_classes() {
        // A part with no `type` — or one spelled otherwise — cannot be
        // classified, and is withheld by its byte count as an unknown type
        // is: before, its `text` went whole under a prompts-only export. A
        // thinking part's signature is the response's as much as its text:
        // gated with it, kept when Responses are captured.
        let history = stamped(
            Kind::TurnHistory,
            json!({ "reset": true, "from": 0, "messages": [
                { "role": "assistant", "parts": [
                    { "text": "assistant reply" },
                    { "type": 7, "text": "a number for a type" },
                    { "type": "thinking", "text": "a plan", "signature": "sig-abc" }
                ]}
            ]}),
        );
        let prompts_only = crate::config::ContentPolicy {
            detail: Detail::Full,
            capture: [Capture::Prompts].into_iter().collect(),
        };
        let stripped = strip_for(&prompts_only, &history);
        let parts = stripped.data["messages"][0]["parts"]
            .as_array()
            .expect("the parts stay");
        let typeless = json!({ "text": "assistant reply" });
        assert_eq!(
            parts[0],
            json!({ "withheld": true, "bytes": typeless.to_string().len() }),
            "no type: withheld by its bytes: {parts:?}"
        );
        assert_eq!(
            parts[1],
            json!({ "withheld": true, "bytes": 39 }),
            "a type not spelled as a string, the same: {parts:?}"
        );
        assert_eq!(
            parts[2],
            json!({ "type": "thinking", "text": { "withheld": true, "bytes": 6 },
                    "signature": { "withheld": true, "bytes": 7 } }),
            "the signature goes with the text under a prompts-only export: {parts:?}"
        );
        let with_responses = crate::config::ContentPolicy {
            detail: Detail::Full,
            capture: [Capture::Prompts, Capture::Responses].into_iter().collect(),
        };
        let kept = strip_for(&with_responses, &history);
        assert_eq!(
            kept.data["messages"][0]["parts"][2]["signature"],
            json!("sig-abc"),
            "with Responses captured, the signature stays: {}",
            kept.data["messages"][0]["parts"][2]
        );
    }

    #[test]
    fn a_bytes_field_of_a_withheld_input_is_not_its_size() {
        // A tool input carrying a `bytes` figure of its own — a size in
        // items — is withheld by its serialized size, as any value is: the
        // figure is read from the cap's marker alone, never from a field
        // that happens to be named `bytes`.
        let input = json!({ "bytes": 1_234_567, "unit": "items" });
        let policy = crate::config::ContentPolicy {
            detail: Detail::Full,
            capture: BTreeSet::new(),
        };
        let stripped = strip_for(
            &policy,
            &stamped(Kind::ToolCall, json!({ "tool": "Bash", "input": input })),
        );
        let measured =
            u64::try_from(serde_json::to_string(&input).expect("json").len()).expect("a size");
        assert_eq!(
            stripped.data,
            json!({ "tool": "Bash", "input_bytes": measured }),
            "measured, not read from the input's own figure: {stripped:#?}"
        );
    }

    #[test]
    fn a_permission_decision_leaves_its_args_digest_unless_tool_io_is_captured() {
        // The decision's digest of the tool's input is unkeyed: a reader
        // could test guessed arguments against it. Under an export without
        // `tool_io` it goes with the input it stands for; with the class
        // listed, the record is as the recorder scrubbed it.
        let record = stamped(
            Kind::PermissionDecision,
            json!({ "turn": 1, "tool": "Bash", "args_digest": "fnv1a64:0000000000000009", "verdict": "allow" }),
        );
        let without = crate::config::ContentPolicy {
            detail: Detail::Full,
            capture: BTreeSet::new(),
        };
        let stripped = strip_for(&without, &record);
        assert!(
            stripped.data.get("args_digest").is_none(),
            "no digest of a withheld input: {stripped:#?}"
        );
        assert_eq!(stripped.data["verdict"], json!("allow"), "the rest stays");
        let with = crate::config::ContentPolicy {
            detail: Detail::Full,
            capture: [Capture::ToolIo].into_iter().collect(),
        };
        assert_eq!(
            strip_for(&with, &record).data,
            record.data,
            "with the class listed, as it was"
        );
    }

    #[test]
    fn a_historys_parts_are_read_under_the_exports_own_policy() {
        // The session captures everything, so the history line carries
        // every part whole; an export that lists `prompts` alone must not
        // receive the model's replies and the tool's output inside it. The
        // same mapping the observer applies, over the serialized part: a
        // withheld part keeps its byte count.
        let history = stamped(
            Kind::TurnHistory,
            json!({ "reset": true, "from": 0, "messages": [
                { "role": "user", "parts": [
                    { "type": "text", "text": "list the files" },
                    { "type": "image", "source": { "media_type": "image/png", "data": "AAAA" } }
                ]},
                { "role": "assistant", "parts": [
                    { "type": "text", "text": "Running it." },
                    { "type": "thinking", "text": "a plan", "redacted": null },
                    { "type": "tool_call", "id": "c1", "name": "Bash", "input": "ls -la /" }
                ]},
                { "role": "tool", "parts": [
                    { "type": "tool_result", "call_id": "c1", "name": "Bash", "output": "total 0" }
                ]}
            ]}),
        );
        let prompts_only = crate::config::ContentPolicy {
            detail: Detail::Full,
            capture: [Capture::Prompts].into_iter().collect(),
        };
        let stripped = strip_for(&prompts_only, &history);
        let messages = stripped.data["messages"]
            .as_array()
            .expect("the messages stay");
        assert_eq!(
            messages[0]["parts"][0]["text"],
            json!("list the files"),
            "the user's text stays"
        );
        assert_eq!(
            messages[0]["parts"][1]["source"]["media_type"],
            json!("image/png"),
            "the user's image is a prompts part, and stays"
        );
        let nothing = crate::config::ContentPolicy {
            detail: Detail::Full,
            capture: BTreeSet::new(),
        };
        let source_bytes = history.data["messages"][0]["parts"][1]["source"]
            .to_string()
            .len();
        assert_eq!(
            strip_for(&nothing, &history).data["messages"][0]["parts"][1]["source"],
            json!({ "withheld": true, "bytes": source_bytes }),
            "without the class, by its bytes"
        );
        assert_eq!(
            messages[1]["parts"][0]["text"],
            json!({ "withheld": true, "bytes": "Running it.".len() }),
            "the reply, withheld by its bytes: {messages:?}"
        );
        assert_eq!(
            messages[1]["parts"][1]["text"],
            json!({ "withheld": true, "bytes": 6 })
        );
        assert_eq!(
            messages[1]["parts"][2]["input"],
            json!({ "withheld": true, "bytes": 8 })
        );
        assert_eq!(
            messages[1]["parts"][2]["name"],
            json!("Bash"),
            "the tool's name is metadata"
        );
        assert_eq!(
            messages[2]["parts"][0]["output"],
            json!({ "withheld": true, "bytes": 7 })
        );
        let everything = crate::config::ContentPolicy {
            detail: Detail::Full,
            capture: [Capture::Prompts, Capture::Responses, Capture::ToolIo]
                .into_iter()
                .collect(),
        };
        assert_eq!(
            strip_for(&everything, &history).data,
            history.data,
            "a policy that captures every class leaves the line as it was"
        );
        let unknown = strip_for(
            &prompts_only,
            &stamped(
                Kind::TurnHistory,
                json!({ "messages": [{ "role": "user", "parts": [{ "type": "tomorrow", "x": 1 }] }] }),
            ),
        );
        assert_eq!(
            unknown.data["messages"][0]["parts"][0],
            json!({ "withheld": true, "bytes": r#"{"type":"tomorrow","x":1}"#.len() }),
            "a part of a kind this crate does not know stands in whole"
        );
    }

    /// A record stamped with `kind` and `data`, under the test's clock.
    fn stamped(kind: Kind, data: serde_json::Value) -> Record {
        Record::stamped(
            Parts {
                kind,
                turn: None,
                call_id: None,
                span: None,
                data,
            },
            1,
            chrono::DateTime::<chrono::Utc>::from_timestamp(0, 0).expect("a time"),
            0,
            None,
        )
    }

    #[test]
    fn every_gated_kind_leaves_bytes_alone_on_an_export_whatever_wrote_its_stand_in() {
        // Three paths put a withheld field's stand-in on a record: the
        // relay's (`{field}_bytes` beside a `{field}_hash`), a producer's
        // raw field, and both at once. The export gate must end at one
        // shape whatever came in — the byte count alone — for every gated
        // kind in the catalog, not only the kinds a pin happened to reach:
        // the export's own stand-in was closed by one review and the
        // relay's by the next.
        let policy = crate::config::ContentPolicy {
            detail: Detail::Full,
            capture: std::collections::BTreeSet::new(),
        };
        let gated: Vec<Kind> = Kind::ALL
            .iter()
            .copied()
            .filter(|kind| kind.gated_field().is_some() && kind.field_gate().is_some())
            .collect();
        assert!(
            gated.len() >= 6,
            "the catalog's gated kinds, six today: {gated:?}"
        );
        for kind in gated {
            let field = kind.gated_field().expect("a gated kind names its field");
            let bytes = format!("{field}_bytes");
            let hash = format!("{field}_hash");
            let shapes = [
                ("raw", json!({ "turn": 1, field: "R-MARK" })),
                (
                    "relay",
                    json!({ "turn": 1, bytes.as_str(): 6, hash.as_str(): "fnv1a64:0000000000000001" }),
                ),
                (
                    "both",
                    json!({ "turn": 1, field: "R-MARK", bytes.as_str(): 6, hash.as_str(): "fnv1a64:0000000000000001" }),
                ),
            ];
            for (shape, data) in shapes {
                let stripped = strip_for(&policy, &stamped(kind, data));
                let object = stripped.data.as_object().expect("an object");
                assert!(
                    object.get(field).is_none(),
                    "{kind:?}/{shape}: the field is gone: {stripped:#?}"
                );
                assert!(
                    object.keys().all(|key| !key.ends_with("_hash")),
                    "{kind:?}/{shape}: no digest under any name: {stripped:#?}"
                );
                assert_eq!(
                    object.get(&bytes),
                    Some(&json!(6)),
                    "{kind:?}/{shape}: the byte count alone: {stripped:#?}"
                );
            }
        }
    }

    #[test]
    fn every_gated_kind_names_its_field_and_no_other_does() {
        // The catalog's gate column and the field-name table are two
        // tables: a kind gated on the one and unnamed on the other would
        // pass its content through the relay ungated.
        for kind in Kind::ALL.iter().copied() {
            assert_eq!(
                kind.field_gate().is_some(),
                kind.gated_field().is_some(),
                "{kind:?}: a gate needs a field name, and a field name needs a gate"
            );
        }
        assert_eq!(
            Kind::SessionOpen.gated_field(),
            Some("env"),
            "session.open's gate holds its env"
        );
        assert_eq!(
            Kind::TurnStart.gated_field(),
            Some("query"),
            "turn.start's its query"
        );
        assert_eq!(
            Kind::ModelRequestShape.gated_field(),
            Some("system_prompt"),
            "model.request_shape's its system prompt"
        );
        assert_eq!(
            Kind::ToolCall.gated_field(),
            Some("input"),
            "tool.call's its input"
        );
        assert_eq!(
            Kind::ToolResult.gated_field(),
            Some("result"),
            "tool.result's its result"
        );
        assert_eq!(
            Kind::PermissionAsk.gated_field(),
            None,
            "permission.ask gates nothing: its record carries field names only"
        );
    }

    #[test]
    fn every_kind_has_a_unique_wire_name_and_round_trips() {
        assert_eq!(Kind::ALL.len(), 62, "the catalog");
        let names: BTreeSet<&str> = Kind::ALL.iter().map(|kind| kind.name()).collect();
        assert_eq!(names.len(), Kind::ALL.len(), "every wire name is unique");
        for kind in Kind::ALL {
            let json = serde_json::to_string(kind).expect("a kind serializes");
            assert_eq!(
                json,
                format!("\"{}\"", kind.name()),
                "serde writes the wire name"
            );
            let back: Kind = serde_json::from_str(&json).expect("a kind reads back");
            assert_eq!(back, *kind, "every kind reads back from its wire name");
        }
    }

    #[test]
    fn the_kinds_nothing_writes_are_exactly_the_vocabulary_rows() {
        // The catalog's written column, by name: the rows no emitter fills
        // in this build. An emitter that lands for one of them flips its row
        // and leaves this list; the observer's census holds its own kinds to
        // the same column.
        let unwritten: Vec<&str> = Kind::ALL
            .iter()
            .filter(|kind| !kind.is_written_in_this_build())
            .map(|kind| kind.name())
            .collect();
        assert_eq!(
            unwritten,
            ["queue.drain", "tui.input"],
            "the vocabulary rows, in catalog order: the queue's drain, which no site can count, and the terminal's input, which nothing writes"
        );
        for kind in [
            Kind::RunStart,
            Kind::TurnEnd,
            Kind::ToolResult,
            Kind::MetricsSnapshot,
            Kind::TelemetrySink,
            Kind::TelemetryDropped,
            Kind::ModelWire,
            Kind::TraceSpan,
            Kind::TraceEvent,
        ] {
            assert!(
                kind.is_written_in_this_build(),
                "{kind:?}: the observer's, the recorder's or the relay's"
            );
        }
    }

    #[test]
    fn every_kind_sits_in_its_area_by_the_catalog() {
        let groups: [(Area, &[&str]); 8] = [
            (
                Area::Session,
                &[
                    "session.open",
                    "session.config",
                    "session.resume",
                    "session.switch",
                    "session.close",
                    "process.signal",
                ],
            ),
            (
                Area::Run,
                &[
                    "run.start",
                    "run.end",
                    "turn.start",
                    "turn.end",
                    "turn.history",
                    "compaction.pre",
                    "compaction.done",
                    "compaction.failed",
                    "compaction.manual",
                    "fallback",
                    "model.switch",
                    "transport.fallback",
                    "budget.warn",
                    "loop.detected",
                    "convergence.detected",
                    "tool.surface",
                ],
            ),
            (
                Area::Model,
                &[
                    "model.request_shape",
                    "model.stream",
                    "model.failure",
                    "model.attempt_reset",
                    "model.response",
                    "model.text_delta",
                    "model.thinking_delta",
                    "model.wire",
                    "model.wire_request",
                    "model.wire_response",
                    "model.wire_chunk",
                    "model.aux",
                    "guard.repetition",
                ],
            ),
            (Area::Tool, &["tool.call", "tool.result", "tool.denied"]),
            (
                Area::Permission,
                &[
                    "permission.decision",
                    "permission.mode",
                    "permission.ask",
                    "permission.answer",
                ],
            ),
            (
                Area::Guard,
                &[
                    "guard.redaction",
                    "guard.write_target",
                    "queue.enqueue",
                    "queue.drain",
                    "queue.edit",
                    "queue.refused",
                    "question.asked",
                    "question.answered",
                    "todo.nudge",
                    "provider.changed",
                ],
            ),
            (
                Area::Tui,
                &[
                    "tui.frame",
                    "tui.draw",
                    "tui.bake",
                    "tui.resize",
                    "tui.input",
                ],
            ),
            (
                Area::Telemetry,
                &[
                    "metrics.snapshot",
                    "trace.event",
                    "trace.span",
                    "telemetry.dropped",
                    "telemetry.sink",
                ],
            ),
        ];
        let mut counted = 0;
        for (area, names) in groups {
            let mut in_area: Vec<&str> = Kind::ALL
                .iter()
                .filter(|kind| kind.area() == area)
                .map(|kind| kind.name())
                .collect();
            in_area.sort_unstable();
            let mut expected = names.to_vec();
            expected.sort_unstable();
            assert_eq!(in_area, expected, "{area:?}");
            counted += names.len();
        }
        assert_eq!(
            counted,
            Kind::ALL.len(),
            "every kind is in exactly one listed group"
        );
    }

    #[test]
    fn a_wall_clock_before_1970_reads_zero_microseconds_and_a_true_ts() {
        // The `ts_us` field is unsigned; a stamp before the epoch, which a
        // wrong clock can produce, reads 0 there while `ts` keeps the truth
        // a reader can still use.
        let ts = chrono::DateTime::parse_from_rfc3339("1969-12-31T23:59:59.999999+00:00")
            .expect("a valid pre-epoch stamp")
            .with_timezone(&chrono::Utc);
        let parts = Parts {
            kind: Kind::RunStart,
            turn: None,
            call_id: None,
            span: None,
            data: serde_json::json!({}),
        };
        let record = Record::stamped(parts, 1, ts, 0, None);
        assert_eq!(
            record.ts_us, 0,
            "a negative count of microseconds reads zero"
        );
        assert_eq!(record.ts, ts, "and ts tells the truth");
        let line = serde_json::to_string(&record).expect("the envelope serializes");
        assert!(line.contains("\"ts_us\":0"), "on the wire too: {line}");
        assert!(
            line.contains("1969-12-31T23:59:59.999999"),
            "with the true stamp beside it: {line}"
        );
    }

    #[test]
    fn the_envelope_serializes_its_fields_in_wire_order() {
        let ts = chrono::DateTime::parse_from_rfc3339("2026-11-28T09:30:12.345678+00:00")
            .expect("a valid stamp")
            .with_timezone(&chrono::Utc);
        let session =
            uuid::Uuid::parse_str("98276523-dbf9-4f9a-be98-4a8e9b8b75c0").expect("a uuid");
        let parts = Parts {
            kind: Kind::ToolResult,
            turn: Some(4),
            call_id: Some("call_7"),
            span: None,
            data: serde_json::json!({ "bytes": 12 }),
        };
        let record = Record::stamped(parts.clone(), 4112, ts, 8_241_123_000, Some(session));
        let line = serde_json::to_string(&record).expect("the envelope serializes");
        let keys = [
            "seq", "ts", "ts_us", "mono_ns", "session", "turn", "call_id", "span", "kind", "data",
        ];
        let mut previous = None;
        for key in keys {
            let position = line
                .find(&format!("\"{key}\":"))
                .unwrap_or_else(|| panic!("`{key}` is on the wire"));
            if let Some(before) = previous {
                assert!(
                    before < position,
                    "`{key}` follows the wire order in {line}"
                );
            }
            previous = Some(position);
        }
        let value: serde_json::Value = serde_json::from_str(&line).expect("the line parses");
        let object = value.as_object().expect("the envelope is an object");
        let ts_text = object
            .get("ts")
            .and_then(serde_json::Value::as_str)
            .expect("ts is a string");
        assert_eq!(
            ts_text, "2026-11-28T09:30:12.345678+00:00",
            "RFC 3339 with microseconds"
        );
        assert_eq!(
            object.get("ts_us").and_then(serde_json::Value::as_u64),
            Some(1_795_858_212_345_678),
            "microseconds since the epoch of the same instant"
        );
        let back: Record = serde_json::from_value(value).expect("the envelope reads back");
        assert_eq!(back, record, "the envelope reads back as it was written");
        let remainder = chrono::DateTime::parse_from_rfc3339("2026-11-28T09:30:12.345678999+00:00")
            .expect("a valid stamp")
            .with_timezone(&chrono::Utc);
        let truncated = serde_json::to_string(&Record::stamped(
            parts,
            4113,
            remainder,
            8_241_123_001,
            None,
        ))
        .expect("the envelope serializes");
        assert!(
            truncated.contains(r#""ts":"2026-11-28T09:30:12.345678+00:00""#),
            "the nanosecond remainder is truncated, not rounded: {truncated}"
        );
    }
}
