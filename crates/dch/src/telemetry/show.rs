//! The telemetry verbs' output: one session's timeline with a summary per
//! record, the totals under it, and the listing — all pure functions of the
//! records the reader hands back, so a pin needs neither a process, a file
//! nor a clock. The verbs that print them are here too: they read the
//! default sink's root unless told otherwise, and exit.
//!
//! The timeline never prints content: each record's line carries its offset,
//! its kind, its turn and the numbers and identifiers its kind is known
//! for, by the per-kind table below — a string outside that table is
//! withheld on principle, since a model failure's words or a question's
//! text could carry anything. `--telemetry-full` adds what the file holds,
//! as JSON, and the file holds only what the policy admitted.

use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::time::Duration;

use chrono::FixedOffset;
use dch_telemetry::read::{self, ReadOutcome};
use dch_telemetry::{Kind, Record};
use serde_json::Value;

use crate::args::{ListCount, SessionRef};

/// What a timeline shows beyond the records themselves.
///
/// The verbs' modifiers: the kind filter and `--telemetry-full`.
#[derive(Debug, Clone)]
pub(crate) struct ShowOptions {
    /// The kinds to show, as the catalog spells them; `None` for every kind.
    ///
    /// As `--telemetry-kind` gave them; the totals never see the filter.
    pub kinds: Option<Vec<String>>,

    /// Whether each shown record's `data` follows its line as indented JSON.
    ///
    /// `--telemetry-full`: the file's content, as the scrubber left it.
    pub full: bool,
}

/// What the header says about the session, beyond what its records say.
///
/// The heading, the size, the torn count and the zone.
#[derive(Debug, Clone)]
pub(crate) struct About {
    /// The heading: `session <id>` or `pending <name>`.
    ///
    /// The listing's id, or a pending name with its marker.
    pub title: String,

    /// The bytes of the session's files.
    ///
    /// Measured by the verb that read it.
    pub bytes: u64,

    /// How many torn lines the read reported.
    ///
    /// Printed in the header when it is not zero.
    pub torn_lines: usize,

    /// The zone the header's wall time is written in.
    ///
    /// The local zone for the verbs; a fixed one for the golden.
    pub offset: FixedOffset,
}

/// How wide the kind column is: the catalog's longest name.
///
/// A constant of the catalog, so a reader's eye can scan the column.
fn kind_width() -> usize {
    Kind::ALL
        .iter()
        .map(|kind| kind.name().len())
        .max()
        .unwrap_or(0)
}

/// Whether the options show `record`.
///
/// Every record without a filter; only the named kinds with one.
fn shows(options: &ShowOptions, record: &Record) -> bool {
    match &options.kinds {
        None => true,
        Some(kinds) if kinds.is_empty() => true,
        Some(kinds) => kinds.iter().any(|kind| kind == record.kind.name()),
    }
}

/// The timeline: two header lines, one line per record, a gap marker where
/// the sequence jumps, and each record's `data` under its line under
/// `--telemetry-full`.
///
/// Offsets are seconds from the start of the record's own process, the
/// clock restarting where a resumed file's second process begins (a `seq`
/// that restarts, or a monotonic time that goes backwards), right-aligned
/// to the widest; the turn, right-aligned to its widest, when the record has
/// one; then the kind's summary.
pub(crate) fn render(records: &[Record], options: &ShowOptions, about: &About) -> String {
    let mut out = render_lines(records, options, about).join("\n");
    out.push('\n');
    out
}

/// The timeline as its lines: two header lines, a blank one, then one line
/// per record with a gap marker where the sequence jumps, and — under
/// `--telemetry-full` — each record's `data` as indented JSON under its line.
///
/// The page is the header, a blank line, and then one line per record; the
/// tail prints the page once and the rest in stretches, so the lines are the
/// unit, not the string.
pub(crate) fn render_lines(
    records: &[Record],
    options: &ShowOptions,
    about: &About,
) -> Vec<String> {
    let mut lines = header(records, about);
    lines.push(String::new());
    lines.extend(timeline_lines(records, options, 0));
    lines
}

/// The timeline's lines from the `from`-th record on.
///
/// A line per shown record, a marker where `seq` skips, and under
/// `--telemetry-full` each record's `data` as indented JSON under its line.
/// The clock and the columns are those of the whole `records`, so a stretch
/// printed later lines up with the page it follows; and a gap is read from
/// the records themselves — never counted on the page — so the marker is
/// right wherever the stretch starts.
pub(crate) fn timeline_lines(
    records: &[Record],
    options: &ShowOptions,
    from: usize,
) -> Vec<String> {
    let kind_width = kind_width();
    let offsets = offsets(records);
    let offset_width = offsets
        .iter()
        .map(|ms| offset_text(*ms).len())
        .max()
        .unwrap_or(0);
    let turn_width = records
        .iter()
        .filter_map(|record| record.turn)
        .map(|turn| turn.to_string().len())
        .max()
        .unwrap_or(0);
    let mut lines = Vec::new();
    let mut previous = from.checked_sub(1).and_then(|index| records.get(index));
    for (index, record) in records.iter().enumerate().skip(from) {
        if let Some(before) = previous
            && record.seq > before.seq.saturating_add(1)
        {
            let gap = record.seq.saturating_sub(before.seq).saturating_sub(1);
            lines.push(format!("… {gap} records dropped …"));
        }
        previous = Some(record);
        if !shows(options, record) {
            continue;
        }
        let turn = record
            .turn
            .map_or_else(String::new, |turn| format!(" {turn:>turn_width$}"));
        lines.push(format!(
            "{:>offset_width$}  {:<kind_width$}{turn}  {}",
            offset_text(offsets.get(index).copied().unwrap_or(0)),
            record.kind.name(),
            summary(record)
        ));
        if options.full {
            let data = expanded_for_full(record);
            for line in serde_json::to_string_pretty(&data)
                .unwrap_or_else(|_| "{}".to_owned())
                .lines()
            {
                lines.push(format!("    {line}"));
            }
        }
    }
    lines
}

/// The two header lines: the session, and when it opened under what.
///
/// The title, then the opening time, the mode, the version and the size.
fn header(records: &[Record], about: &About) -> Vec<String> {
    let mut clauses = Vec::new();
    if let Some(first) = records.first() {
        let opened = first.ts.with_timezone(&about.offset);
        clauses.push(format!("opened {}", opened.format("%Y-%m-%d %H:%M:%S %z")));
    }
    if let Some(open) = records
        .iter()
        .find(|record| record.kind == Kind::SessionOpen)
    {
        clauses.push(text_of(&open.data, "mode").unwrap_or("?").to_owned());
        clauses.push(format!(
            "dch {}",
            text_of(&open.data, "dch_version").unwrap_or("?")
        ));
        if let Some(pid) = number_of(&open.data, "pid") {
            clauses.push(format!("pid {pid}"));
        }
    }
    clauses.push(format!("{} records", thousands(records.len() as u64)));
    clauses.push(size(about.bytes));
    if about.torn_lines > 0 {
        let plural = if about.torn_lines == 1 { "" } else { "s" };
        clauses.push(format!("{} torn line{plural}", about.torn_lines));
    }
    vec![
        format!("dch telemetry — {}", about.title),
        clauses.join(" · "),
    ]
}

/// Each record's offset from its own process's start, in milliseconds.
///
/// The base resets where a new process begins in the file: a `seq` that
/// does not advance, or a monotonic time that goes backwards — both of
/// which every new recorder does and no same-process gap can. The wall clock
/// plays no part; a negative difference is clamped to zero.
fn offsets(records: &[Record]) -> Vec<u64> {
    let mut base: Option<u64> = None;
    let mut previous_seq = 0_u64;
    let mut out = Vec::with_capacity(records.len());
    for record in records {
        let restart = match base {
            None => true,
            Some(base) => record.seq <= previous_seq || record.mono_ns < base,
        };
        if restart {
            base = Some(record.mono_ns);
        }
        previous_seq = record.seq;
        let start = base.unwrap_or(record.mono_ns);
        out.push(record.mono_ns.saturating_sub(start) / 1_000_000);
    }
    out
}

/// `+0.012s`: the offset's text, three decimals.
///
/// Seconds and milliseconds from the process's first record.
fn offset_text(ms: u64) -> String {
    format!("+{}.{:03}s", ms / 1_000, ms % 1_000)
}

/// One record's summary: the per-kind table, by area.
///
/// One function per area over the per-kind table; a kind with no entry falls to the numbers-only default.
fn summary(record: &Record) -> String {
    let data = &record.data;
    match record.kind {
        Kind::SessionOpen
        | Kind::SessionConfig
        | Kind::SessionResume
        | Kind::SessionSwitch
        | Kind::SessionClose
        | Kind::ProcessSignal => session_line(record.kind, data),
        Kind::RunStart | Kind::RunEnd | Kind::TurnStart | Kind::TurnEnd | Kind::TurnHistory => {
            run_line(record.kind, data)
        }
        Kind::CompactionPre
        | Kind::CompactionDone
        | Kind::CompactionFailed
        | Kind::CompactionManual => compaction_line(record.kind, data),
        Kind::Fallback | Kind::ModelSwitch | Kind::TransportFallback => {
            switch_line(record.kind, data)
        }
        Kind::BudgetWarn | Kind::LoopDetected | Kind::ConvergenceDetected | Kind::ToolSurface => {
            notice_line(record.kind, data)
        }
        Kind::ModelRequestShape
        | Kind::ModelStream
        | Kind::ModelFailure
        | Kind::ModelAttemptReset
        | Kind::ModelResponse
        | Kind::ModelTextDelta
        | Kind::ModelThinkingDelta
        | Kind::ModelWire
        | Kind::ModelWireRequest
        | Kind::ModelWireResponse
        | Kind::ModelWireChunk
        | Kind::ModelAux => model_line(record.kind, data),
        Kind::GuardRepetition | Kind::ToolCall | Kind::ToolResult | Kind::ToolDenied => {
            tool_line(record.kind, data)
        }
        Kind::PermissionDecision
        | Kind::PermissionMode
        | Kind::PermissionAsk
        | Kind::PermissionAnswer => permission_line(record.kind, data),
        Kind::GuardRedaction
        | Kind::GuardWriteTarget
        | Kind::QueueEnqueue
        | Kind::QueueEdit
        | Kind::QueueRefused
        | Kind::QuestionAsked
        | Kind::QuestionAnswered
        | Kind::TodoNudge
        | Kind::ProviderChanged => guard_line(record.kind, data),
        Kind::QueueDrain | Kind::TuiInput => default_line(data),
        Kind::TuiFrame | Kind::TuiDraw | Kind::TuiBake | Kind::TuiResize => {
            tui_line(record.kind, data)
        }
        Kind::TraceSpan | Kind::TraceEvent => trace_line(record.kind, data),
        Kind::MetricsSnapshot => metrics_line(data),
        Kind::TelemetryDropped | Kind::TelemetrySink => telemetry_line(record.kind, data),
    }
}

/// The session's own records.
///
/// `session.*` and `process.signal`: modes, versions, ids, counts and exits.
fn session_line(kind: Kind, data: &Value) -> String {
    let mut parts = Vec::new();
    match kind {
        Kind::SessionOpen => {
            push_text(&mut parts, data, "mode");
            push_id(&mut parts, data, "dch_version", "dch");
            push_text(&mut parts, data, "pid");
            push_id(&mut parts, data, "resumed", "resumed");
        }
        Kind::SessionConfig => {
            if !push_id(&mut parts, data, "path", "path") {
                parts.push("default configuration".to_owned());
            }
        }
        Kind::SessionResume => {
            push_text(&mut parts, data, "messages");
            push_text(&mut parts, data, "source");
            push_text(&mut parts, data, "model");
        }
        Kind::SessionSwitch => {
            push_id(&mut parts, data, "from", "from");
            push_id(&mut parts, data, "to", "to");
        }
        Kind::SessionClose => {
            push_text(&mut parts, data, "exit");
            push_text(&mut parts, data, "queued");
            push_text(&mut parts, data, "dropped");
            push_text(&mut parts, data, "sink_errors");
            push_text(&mut parts, data, "elapsed_ms");
        }
        Kind::ProcessSignal => {
            push_text(&mut parts, data, "signal");
            push_text(&mut parts, data, "phase");
            if data.get("forced").and_then(Value::as_bool) == Some(true) {
                parts.push("forced".to_owned());
            }
        }
        _ => {}
    }
    join(&parts)
}

/// The run's and the turns' records.
///
/// `run.*` and `turn.*`: outcomes, durations, token sums and the prompt's length.
fn run_line(kind: Kind, data: &Value) -> String {
    let mut parts = Vec::new();
    match kind {
        Kind::RunEnd => {
            push_text(&mut parts, data, "success");
            push_text(&mut parts, data, "total_turns");
            push_text(&mut parts, data, "duration_ms");
        }
        Kind::TurnStart => {
            let chars = number_of(data, "query_chars")
                .or_else(|| text_of(data, "query").map(|query| query.chars().count() as u64));
            if let Some(chars) = chars {
                parts.push(format!("{} chars", thousands(chars)));
            }
        }
        Kind::TurnEnd => {
            push_text(&mut parts, data, "success");
            push_text(&mut parts, data, "duration_ms");
            if let Some(tokens) = token_sum(data) {
                parts.push(format!("{} tok", thousands(tokens)));
            }
            push_text(&mut parts, data, "cost_usd_micro");
        }
        Kind::TurnHistory => {
            let reset = data.get("reset").and_then(Value::as_bool) == Some(true);
            let messages = match data.get("messages") {
                Some(Value::Array(messages)) => Some(messages.len() as u64),
                _ => number_of(data, "messages"),
            };
            if let Some(messages) = messages {
                let mark = if reset { "reset  " } else { "+" };
                parts.push(format!("{mark}{messages} messages"));
            }
        }
        _ => {}
    }
    join(&parts)
}

/// The compactions' records: the reason and the token counts; the engine's
/// error text is withheld.
///
/// The reason is the engine's own fixed word; an error text is withheld on every compaction that carries one.
fn compaction_line(kind: Kind, data: &Value) -> String {
    let mut parts = Vec::new();
    if !push_text(&mut parts, data, "reason") {
        push_text(&mut parts, data, "outcome");
    }
    match kind {
        Kind::CompactionPre | Kind::CompactionFailed => {
            push_text(&mut parts, data, "tokens_before");
        }
        Kind::CompactionDone => {
            if let (Some(before), Some(after)) = (
                number_of(data, "tokens_before"),
                number_of(data, "tokens_after"),
            ) {
                parts.push(format!("{} → {} tok", thousands(before), thousands(after)));
            }
            push_text(&mut parts, data, "stage");
        }
        _ => {}
    }
    if matches!(kind, Kind::CompactionFailed | Kind::CompactionManual)
        && data.get("error").is_some_and(|error| !error.is_null())
    {
        parts.push("error withheld".to_owned());
    }
    join(&parts)
}

/// A fallback or a switch: from and to.
///
/// `fallback`, `model.switch` and `transport.fallback`.
fn switch_line(kind: Kind, data: &Value) -> String {
    let mut parts = Vec::new();
    match kind {
        Kind::Fallback | Kind::ModelSwitch => {
            push_text(&mut parts, data, "from");
            push_text(&mut parts, data, "to");
        }
        Kind::TransportFallback => {
            push_text(&mut parts, data, "turn");
        }
        _ => {}
    }
    join(&parts)
}

/// The engine's notices: dimensions, counts and actions; a pattern is withheld.
///
/// `budget.warn`, `loop.detected`, `convergence.detected` and `tool.surface`.
fn notice_line(kind: Kind, data: &Value) -> String {
    let mut parts = Vec::new();
    match kind {
        Kind::BudgetWarn => {
            push_text(&mut parts, data, "dimension");
            if let (Some(spent), Some(limit)) = (number_of(data, "spent"), number_of(data, "limit"))
            {
                parts.push(format!("{spent}/{limit}"));
            }
        }
        Kind::LoopDetected => {
            push_text(&mut parts, data, "repetitions");
        }
        Kind::ConvergenceDetected => {
            push_text(&mut parts, data, "action");
        }
        Kind::ToolSurface => {
            for (mark, key) in [("+", "added"), ("-", "removed"), ("~", "changed")] {
                if let Some(Value::Array(items)) = data.get(key) {
                    parts.push(format!("{mark}{}", items.len()));
                }
            }
        }
        _ => {}
    }
    join(&parts)
}

/// The path and query of a wire URL, as a reader scans for it.
///
/// The host stays out of the line: the route is what tells two requests
/// apart. A URL without a path is shown whole.
fn path_of(url: &str) -> &str {
    url.split_once("://")
        .and_then(|(_, rest)| rest.find('/').map(|path| &rest[path..]))
        .unwrap_or(url)
}

/// The record's data for `--telemetry-full`, a wire body expanded.
///
/// A wire request's `body` and a chunk's `data` are stored as JSON strings,
/// which the generic printing would show escaped on one line; when the
/// string parses as JSON it is printed in place as the JSON it is, and
/// left raw when it does not — a frame's `data:` line, a provider's plain
/// text. Every other record prints as it is stored.
fn expanded_for_full(record: &Record) -> Value {
    if !matches!(record.kind, Kind::ModelWireRequest | Kind::ModelWireChunk) {
        return record.data.clone();
    }
    let mut data = record.data.clone();
    for key in ["body", "data"] {
        let Some(Value::String(text)) = data.get(key) else {
            continue;
        };
        if let Ok(parsed) = serde_json::from_str::<Value>(text)
            && let Some(object) = data.as_object_mut()
        {
            object.insert(key.to_owned(), parsed);
        }
    }
    data
}

/// The model's records: names, counts and durations; every text is withheld.
///
/// `model.*`: the model's name, token figures, durations and outcomes.
fn model_line(kind: Kind, data: &Value) -> String {
    let mut parts = Vec::new();
    match kind {
        Kind::ModelRequestShape => {
            push_text(&mut parts, data, "model");
            if let Some(tools) = text_of(data, "tools") {
                let n = tools.split(',').filter(|tool| !tool.is_empty()).count();
                parts.push(format!("{n} tools"));
            }
            push_text(&mut parts, data, "system_prompt_chars");
        }
        Kind::ModelStream => {
            push_text(&mut parts, data, "model");
            if let (Some(input), Some(output)) = (token_of(data, "input"), token_of(data, "output"))
            {
                parts.push(format!("{} → {} tok", thousands(input), thousands(output)));
            }
            if let Some(ms) = number_of(data, "ttft_ms").or_else(|| number_of(data, "ttfd_ms")) {
                parts.push(format!("ttfd {}", duration(ms)));
            }
        }
        Kind::ModelFailure => {
            push_text(&mut parts, data, "model");
            parts.push("failure".to_owned());
            if data.get("error").is_some_and(|error| !error.is_null()) {
                parts.push("error withheld".to_owned());
            }
        }
        Kind::ModelAttemptReset => {
            push_text(&mut parts, data, "attempt");
        }
        Kind::ModelResponse | Kind::ModelTextDelta | Kind::ModelThinkingDelta => {
            let text = ["text", "thinking"]
                .iter()
                .find_map(|key| text_of(data, key));
            if let Some(text) = text {
                parts.push(format!("{} chars", thousands(text.chars().count() as u64)));
            }
            if let Some(input) = token_of(data, "input") {
                parts.push(format!("{} in", thousands(input)));
            }
            if let Some(output) = token_of(data, "output") {
                parts.push(format!("{} out", thousands(output)));
            }
        }
        Kind::ModelWire => {
            push_id(&mut parts, data, "request_id", "");
            push_text(&mut parts, data, "rate_limit_remaining");
        }
        Kind::ModelWireRequest => {
            push_text(&mut parts, data, "method");
            if let Some(url) = text_of(data, "url") {
                parts.push(path_of(url).to_owned());
            }
            if let Some(bytes) = number_of(data, "body_bytes") {
                parts.push(size(bytes));
            }
        }
        Kind::ModelWireResponse => {
            if let Some(status) = number_of(data, "status") {
                parts.push(status.to_string());
            }
            if let Some(ms) = number_of(data, "ttfb_ms") {
                parts.push(duration(ms));
            }
        }
        Kind::ModelWireChunk => {
            match text_of(data, "event") {
                Some("") | None => parts.push("body".to_owned()),
                Some(event) => parts.push(event.to_owned()),
            }
            if let Some(frames) = number_of(data, "coalesced").filter(|frames| *frames > 1) {
                parts.push(format!("×{frames}"));
            }
            if let (Some(piece), Some(pieces)) =
                (number_of(data, "piece"), number_of(data, "pieces"))
                && pieces > 1
            {
                parts.push(format!("part {}/{pieces}", piece.saturating_add(1)));
            }
            if let Some(bytes) = number_of(data, "data_bytes") {
                parts.push(size(bytes));
            }
        }
        Kind::ModelAux => {
            push_text(&mut parts, data, "purpose");
            push_text(&mut parts, data, "outcome");
            push_text(&mut parts, data, "duration_ms");
            push_text(&mut parts, data, "chars");
            push_text(&mut parts, data, "window");
            push_text(&mut parts, data, "source");
        }
        _ => {}
    }
    join(&parts)
}

/// The tool's records: names, ids, lengths, durations and verdicts.
///
/// `tool.call`, `tool.result`, `tool.denied` and `guard.repetition`.
fn tool_line(kind: Kind, data: &Value) -> String {
    let mut parts = Vec::new();
    match kind {
        Kind::GuardRepetition => {
            push_text(&mut parts, data, "period_bytes");
            push_text(&mut parts, data, "repeats");
        }
        Kind::ToolCall => {
            push_text(&mut parts, data, "tool");
            push_id(&mut parts, data, "call_id", "");
            match data.get("input") {
                Some(Value::Object(input)) => parts.push(format!("{} fields", input.len())),
                _ => {
                    push_text(&mut parts, data, "input_bytes");
                }
            }
        }
        Kind::ToolResult => {
            push_text(&mut parts, data, "tool");
            push_id(&mut parts, data, "call_id", "");
            parts.push(
                if data.get("is_error").and_then(Value::as_bool) == Some(true) {
                    "error".to_owned()
                } else {
                    "ok".to_owned()
                },
            );
            push_text(&mut parts, data, "duration_ms");
            push_text(&mut parts, data, "result_bytes");
        }
        Kind::ToolDenied => {
            push_id(&mut parts, data, "call_id", "");
            push_text(&mut parts, data, "verdict");
        }
        _ => {}
    }
    join(&parts)
}

/// The permission's records: tools, modes, verdicts and rules; the reason
/// is prose and is withheld.
///
/// The reason is prose and stays out; the rule names are the gate's own.
fn permission_line(kind: Kind, data: &Value) -> String {
    let mut parts = Vec::new();
    match kind {
        Kind::PermissionDecision => {
            push_text(&mut parts, data, "tool");
            push_text(&mut parts, data, "verdict");
            if !push_text(&mut parts, data, "configured_rule")
                && !push_text(&mut parts, data, "rule_id")
            {
                push_text(&mut parts, data, "rule_source");
            }
        }
        Kind::PermissionMode => {
            push_text(&mut parts, data, "from");
            push_text(&mut parts, data, "to");
        }
        Kind::PermissionAsk => {
            push_text(&mut parts, data, "tool");
            push_text(&mut parts, data, "mode");
            if let Some(fields) = text_of(data, "fields") {
                let n = fields.split(',').filter(|field| !field.is_empty()).count();
                parts.push(format!("{n} fields"));
            }
        }
        Kind::PermissionAnswer => {
            push_text(&mut parts, data, "resolution");
            push_text(&mut parts, data, "latency_ms");
            push_text(&mut parts, data, "remembered");
        }
        _ => {}
    }
    join(&parts)
}

/// The guards' and the queue's records: the queue's kinds and lengths, the
/// guards' actions and targets — never the text.
///
/// The queue's `input` is the queued input's kind, never a tool's input; a guard's target is a path or a word its emitter chose to name.
fn guard_line(kind: Kind, data: &Value) -> String {
    let mut parts = Vec::new();
    match kind {
        Kind::GuardRedaction => {
            push_text(&mut parts, data, "action");
            push_text(&mut parts, data, "target");
        }
        Kind::GuardWriteTarget => {
            push_text(&mut parts, data, "target");
            push_text(&mut parts, data, "target_kind");
        }
        Kind::QueueEnqueue => {
            push_text(&mut parts, data, "input");
            push_text(&mut parts, data, "chars");
        }
        Kind::QueueEdit => {
            push_text(&mut parts, data, "index");
            push_text(&mut parts, data, "chars");
        }
        Kind::QueueRefused => {
            push_text(&mut parts, data, "reason");
        }
        Kind::QuestionAsked => {
            push_text(&mut parts, data, "count");
        }
        Kind::QuestionAnswered => {
            push_text(&mut parts, data, "count");
            push_text(&mut parts, data, "answered");
            push_text(&mut parts, data, "latency_ms");
        }
        Kind::TodoNudge => {
            push_text(&mut parts, data, "message");
            push_text(&mut parts, data, "undone");
        }
        Kind::ProviderChanged => {
            push_text(&mut parts, data, "from");
            push_text(&mut parts, data, "to");
            push_text(&mut parts, data, "model");
        }
        _ => {}
    }
    join(&parts)
}

/// The relay's records: a span's phase, name and duration; an event's level
/// and target — the message and the fields are withheld.
///
/// A span's `fields` and an event's message and fields stay out, since the relay lifts whatever the engine logged.
fn trace_line(kind: Kind, data: &Value) -> String {
    let mut parts = Vec::new();
    match kind {
        Kind::TraceSpan => {
            push_text(&mut parts, data, "phase");
            push_text(&mut parts, data, "name");
            push_text(&mut parts, data, "duration_ms");
        }
        Kind::TraceEvent => {
            push_text(&mut parts, data, "level");
            push_text(&mut parts, data, "target");
        }
        _ => {}
    }
    join(&parts)
}

/// The telemetry's own notices: the counts; an error text is withheld.
///
/// `telemetry.dropped` and `telemetry.sink`.
fn telemetry_line(kind: Kind, data: &Value) -> String {
    match kind {
        Kind::TelemetrySink => {
            let mut parts = Vec::new();
            push_text(&mut parts, data, "event");
            push_text(&mut parts, data, "sink");
            if data.get("error").is_some_and(|error| !error.is_null()) {
                parts.push("error withheld".to_owned());
            }
            join(&parts)
        }
        Kind::TelemetryDropped => default_line(data),
        _ => join(&[]),
    }
}

/// The terminal's own records: a second of frames, a draw, a bake, a resize.
///
/// `tui.frame` by its draws, its worst draw and its cycle p95 — the input
/// p95 only when the second took input; `tui.draw` its duration and the
/// arm that asked for it; `tui.bake` its duration, the rows it baked and
/// the cause noted at its invalidation; `tui.resize` the new size.
fn tui_line(kind: Kind, data: &Value) -> String {
    match kind {
        Kind::TuiFrame => {
            let mut parts = vec![
                format!("{} draws", thousands(number_of(data, "draws").unwrap_or(0))),
                format!(
                    "worst {}",
                    duration(number_of(data, "worst_draw_ms").unwrap_or(0))
                ),
                format!(
                    "cycle p95 {}",
                    duration(number_of(data, "cycle_p95_ms").unwrap_or(0))
                ),
            ];
            if let Some(input) = number_of(data, "input_p95_ms") {
                parts.push(format!("input p95 {}", duration(input)));
            }
            join(&parts)
        }
        Kind::TuiDraw => {
            let mut parts = vec![duration(number_of(data, "took_ms").unwrap_or(0))];
            push_text(&mut parts, data, "cause");
            join(&parts)
        }
        Kind::TuiBake => {
            let mut parts = vec![duration(number_of(data, "duration_ms").unwrap_or(0))];
            parts.push(format!(
                "{} rows",
                thousands(number_of(data, "rows").unwrap_or(0))
            ));
            push_text(&mut parts, data, "cause");
            join(&parts)
        }
        Kind::TuiResize => format!(
            "{}×{}",
            thousands(number_of(data, "cols").unwrap_or(0)),
            thousands(number_of(data, "rows").unwrap_or(0))
        ),
        _ => join(&[]),
    }
}

/// A snapshot's own figures.
///
/// `metrics.snapshot` by the series its `dch` block holds, and the records
/// and drops its `telemetry` block names.
fn metrics_line(data: &Value) -> String {
    let series = data
        .get("dch")
        .and_then(|dch| dch.get("series"))
        .and_then(Value::as_array)
        .map_or(0, |series| u64::try_from(series.len()).unwrap_or(u64::MAX));
    let figure = |key: &str| {
        data.get("telemetry")
            .and_then(|own| own.get(key))
            .and_then(Value::as_u64)
            .unwrap_or(0)
    };
    join(&[
        format!("{} series", thousands(series)),
        format!("records {}", thousands(figure("records"))),
        format!("dropped {}", thousands(figure("dropped"))),
    ])
}

/// A kind with no table entry: its numeric and boolean fields, and nothing
/// else — a string the table does not name never prints.
///
/// The net over a kind this build does not know yet: a new kind prints numbers until its row is written.
fn default_line(data: &Value) -> String {
    let mut parts = Vec::new();
    if let Value::Object(fields) = data {
        for (key, value) in fields {
            match value {
                Value::Number(n) => {
                    if let Some(whole) = n.as_u64() {
                        parts.push(format!("{key} {}", thousands(whole)));
                    }
                }
                Value::Bool(b) => parts.push(format!("{key} {b}")),
                _ => {}
            }
        }
    }
    join(&parts)
}

/// `lines` as one page: joined by newlines and ended by one.
///
/// The shape every verb prints — the listing, and the timeline with its
/// totals under it.
fn page(lines: &[String]) -> String {
    let mut out = lines.join("\n");
    out.push('\n');
    out
}

/// The totals as their lines: a block per subject, each omitted when its
/// records are absent — records by kind, runs and turns with outcomes,
/// tokens by direction and cost, the wall time, the terminal's own frames,
/// the tools, the permissions, the telemetry's own. Percentiles are
/// nearest-rank over the samples.
///
/// Lines, so the show and the tail share them; the verbs print them under
/// the timeline, and the golden pins the shape.
pub(crate) fn stats_lines(records: &[Record]) -> Vec<String> {
    let mut lines = records_block(records);
    if records.iter().any(|r| r.kind == Kind::RunEnd) {
        lines.extend(runs_block(records));
    }
    if records.iter().any(|r| r.kind == Kind::TurnEnd) {
        lines.extend(turns_block(records));
        lines.extend(tokens_block(records));
    }
    lines.extend(wall_block(records));
    if records.iter().any(|r| r.kind == Kind::TuiFrame) {
        lines.extend(frames_block(records));
    }
    if records.iter().any(|r| r.kind == Kind::ToolResult) {
        lines.extend(tools_block(records));
    }
    if records.iter().any(|r| {
        matches!(
            r.kind,
            Kind::PermissionDecision | Kind::PermissionAsk | Kind::PermissionAnswer
        )
    }) {
        lines.extend(permissions_block(records));
    }
    if records.iter().any(|r| {
        matches!(
            r.kind,
            Kind::TelemetryDropped | Kind::TelemetrySink | Kind::SessionClose
        )
    }) {
        lines.extend(telemetry_block(records));
    }
    lines
}

/// Records by kind, in catalog order, the kinds the file holds.
///
/// Every kind present, with its count.
fn records_block(records: &[Record]) -> Vec<String> {
    let mut lines = vec![format!("records   {}", thousands(records.len() as u64))];
    let mut by_kind = Vec::new();
    for kind in Kind::ALL {
        let n = records.iter().filter(|r| r.kind == *kind).count();
        if n > 0 {
            by_kind.push(format!("{} {n}", kind.name()));
        }
    }
    if !by_kind.is_empty() {
        lines.push(format!("by kind   {}", by_kind.join("  ")));
    }
    lines
}

/// Runs and their outcomes.
///
/// `run.end` by its `success`.
fn runs_block(records: &[Record]) -> Vec<String> {
    let ends: Vec<&Record> = records.iter().filter(|r| r.kind == Kind::RunEnd).collect();
    let ok = ends.iter().filter(|r| success(r)).count();
    vec![format!(
        "runs      {}  · ok {ok}  · error {}",
        ends.len(),
        ends.len().saturating_sub(ok)
    )]
}

/// Turns, their outcomes and their mean duration.
///
/// `turn.end` by its `success`, with the mean of the durations.
fn turns_block(records: &[Record]) -> Vec<String> {
    let ends: Vec<&Record> = records.iter().filter(|r| r.kind == Kind::TurnEnd).collect();
    let ok = ends.iter().filter(|r| success(r)).count();
    let total: u64 = ends
        .iter()
        .filter_map(|r| number_of(&r.data, "duration_ms"))
        .sum();
    let mean = match u64::try_from(ends.len()) {
        Ok(count) if count > 0 => total.checked_div(count).unwrap_or(0),
        _ => 0,
    };
    vec![format!(
        "turns     {}  · ok {ok}  · error {}  · mean {}",
        ends.len(),
        ends.len().saturating_sub(ok),
        duration(mean)
    )]
}

/// Tokens by direction, from the turn ends' usage objects, and the cost.
///
/// The `tokens` objects summed by key; the cost in micro-dollars.
fn tokens_block(records: &[Record]) -> Vec<String> {
    let mut sums = std::collections::BTreeMap::<&str, u64>::new();
    let mut cost = 0_u64;
    for record in records.iter().filter(|r| r.kind == Kind::TurnEnd) {
        if let Some(Value::Object(tokens)) = record.data.get("tokens") {
            for (key, value) in tokens {
                if let Some(n) = value.as_u64() {
                    let sum = sums.get(key.as_str()).copied().unwrap_or(0);
                    sums.insert(key.as_str(), sum.saturating_add(n));
                }
            }
        }
        if let Some(micro) = number_of(&record.data, "cost_usd_micro") {
            cost = cost.saturating_add(micro);
        }
    }
    let parts: Vec<String> = sums
        .iter()
        .map(|(key, n)| format!("{key} {}", thousands(*n)))
        .collect();
    vec![format!(
        "tokens    {}  cost {}",
        parts.join("  "),
        dollars(cost)
    )]
}

/// The wall time from the first record to the last, by their `ts_us`.
///
/// Not `mono_ns`: a resumed file holds two clocks.
fn wall_block(records: &[Record]) -> Vec<String> {
    match (records.first(), records.last()) {
        (Some(first), Some(last)) => vec![format!(
            "wall      {}",
            duration(last.ts_us.saturating_sub(first.ts_us) / 1_000)
        )],
        _ => Vec::new(),
    }
}

/// The tool calls: overall, then per tool — calls, errors, p50 and max.
///
/// Nearest-rank percentiles over the `duration_ms` samples.
fn tools_block(records: &[Record]) -> Vec<String> {
    let results: Vec<&Record> = records
        .iter()
        .filter(|r| r.kind == Kind::ToolResult)
        .collect();
    let mut lines = vec![format!("tools     {}", tool_figures(&results))];
    let mut tools: Vec<&str> = results
        .iter()
        .filter_map(|r| text_of(&r.data, "tool"))
        .collect();
    tools.sort_unstable();
    tools.dedup();
    for tool in tools {
        let own: Vec<&Record> = results
            .iter()
            .copied()
            .filter(|r| text_of(&r.data, "tool") == Some(tool))
            .collect();
        lines.push(format!("  {tool:<8}{}", tool_figures(&own)));
    }
    lines
}

/// One tool's — or all tools' — calls, errors and durations.
///
/// One row's figures, shared by the overall and the per-tool lines.
fn tool_figures(results: &[&Record]) -> String {
    let errors = results
        .iter()
        .filter(|r| r.data.get("is_error").and_then(Value::as_bool) == Some(true))
        .count();
    let samples: Vec<u64> = results
        .iter()
        .filter_map(|r| number_of(&r.data, "duration_ms"))
        .collect();
    format!(
        "calls {}  errors {errors}  p50 {}  max {}",
        results.len(),
        duration(percentile(&samples, 50)),
        duration(samples.iter().copied().max().unwrap_or(0))
    )
}

/// The permission decisions by verdict, the asks, the answers and their latency.
///
/// `permission.decision` by verdict, and the answers' `latency_ms`.
fn permissions_block(records: &[Record]) -> Vec<String> {
    let mut verdicts = std::collections::BTreeMap::<&str, usize>::new();
    for record in records
        .iter()
        .filter(|r| r.kind == Kind::PermissionDecision)
    {
        if let Some(verdict) = text_of(&record.data, "verdict") {
            let seen = verdicts.entry(verdict).or_insert(0);
            *seen = seen.saturating_add(1);
        }
    }
    let decisions: usize = verdicts.values().sum();
    let by_verdict: Vec<String> = verdicts.iter().map(|(v, n)| format!("{v} {n}")).collect();
    let asks = records
        .iter()
        .filter(|r| r.kind == Kind::PermissionAsk)
        .count();
    let answers: Vec<&Record> = records
        .iter()
        .filter(|r| r.kind == Kind::PermissionAnswer)
        .collect();
    let latency: Vec<u64> = answers
        .iter()
        .filter_map(|r| number_of(&r.data, "latency_ms"))
        .collect();
    vec![format!(
        "permissions  decisions {decisions}  {}  asks {asks}  answers {}  ask p50 {}  max {}",
        by_verdict.join("  "),
        answers.len(),
        duration(percentile(&latency, 50)),
        duration(latency.iter().copied().max().unwrap_or(0))
    )]
}

/// The terminal's own, over the `tui.frame` records the file holds.
///
/// The seconds of drawing as the spans between consecutive records by
/// `mono_ns`, the first of a process from its own first record; the draws
/// per second of drawing over that span; and the worst draw, the worst
/// cycle p95 and the worst input p95 over every record. A maximum over the
/// file, so an idle second before a draw counts at its length rather than
/// as one, and the input figure rides only when a record carries one. The
/// clock's origin moves where a new process begins in the file, as
/// `offsets` reads it, so a resumed file's second process counts its
/// drawing from its own opening record, never from the one before it.
fn frames_block(records: &[Record]) -> Vec<String> {
    let mut base: Option<u64> = None;
    let mut previous_seq = 0_u64;
    let mut previous_ms = 0_u64;
    let mut drawing_ms = 0_u64;
    let mut count = 0_u64;
    let mut draws = 0_u64;
    let mut worst = 0_u64;
    let mut cycle_p95 = 0_u64;
    let mut input_p95: Option<u64> = None;
    for record in records {
        let restart = match base {
            None => true,
            Some(base) => record.seq <= previous_seq || record.mono_ns < base,
        };
        if restart {
            base = Some(record.mono_ns);
        }
        previous_seq = record.seq;
        let at_ms = millis(record.mono_ns);
        if !restart {
            drawing_ms = drawing_ms.saturating_add(at_ms.saturating_sub(previous_ms));
        }
        previous_ms = at_ms;
        if record.kind != Kind::TuiFrame {
            continue;
        }
        count = count.saturating_add(1);
        draws = draws.saturating_add(number_of(&record.data, "draws").unwrap_or(0));
        worst = worst.max(number_of(&record.data, "worst_draw_ms").unwrap_or(0));
        cycle_p95 = cycle_p95.max(number_of(&record.data, "cycle_p95_ms").unwrap_or(0));
        if let Some(input) = number_of(&record.data, "input_p95_ms") {
            input_p95 = Some(input_p95.map_or(input, |seen| seen.max(input)));
        }
    }
    let tenths = draws
        .checked_mul(10_000)
        .and_then(|scaled| scaled.checked_div(drawing_ms))
        .unwrap_or(0);
    let input = input_p95.map_or_else(String::new, |input| {
        format!("  input p95 {}", duration(input))
    });
    vec![format!(
        "frames    {} records  {}.{} s of drawing  mean {}.{:01} draws/s  worst {}  cycle p95 {}{input}",
        thousands(count),
        drawing_ms / 1_000,
        (drawing_ms / 100) % 10,
        tenths / 10,
        tenths % 10,
        duration(worst),
        duration(cycle_p95)
    )]
}

/// A monotonic reading in nanoseconds, as whole milliseconds.
///
/// Truncating, and only for the frame block's spans and figures, which the
/// reader prints in milliseconds.
fn millis(nanos: u64) -> u64 {
    nanos / 1_000_000
}

/// The telemetry's own: drops by reason, sink errors, and the close's totals.
///
/// `telemetry.dropped` by reason, the sink notices that are failures — a
/// sink's `failed` or `disabled` event, never its `capped` one, which is
/// the session cap's drop and already among the reasons — and
/// `session.close`'s totals.
fn telemetry_block(records: &[Record]) -> Vec<String> {
    let mut drops = std::collections::BTreeMap::<&str, u64>::new();
    for record in records.iter().filter(|r| r.kind == Kind::TelemetryDropped) {
        if let Value::Object(fields) = &record.data {
            for (key, value) in fields {
                if let Some(n) = value.as_u64() {
                    let sum = drops.get(key.as_str()).copied().unwrap_or(0);
                    drops.insert(key.as_str(), sum.saturating_add(n));
                }
            }
        }
    }
    let sink_errors = u64::try_from(
        records
            .iter()
            .filter(|r| {
                r.kind == Kind::TelemetrySink
                    && matches!(text_of(&r.data, "event"), Some("failed" | "disabled"))
            })
            .count(),
    )
    .unwrap_or(u64::MAX);
    let close = records.iter().find(|r| r.kind == Kind::SessionClose);
    let exit = close
        .and_then(|r| text_of(&r.data, "exit"))
        .unwrap_or("open");
    let queued = close
        .and_then(|r| number_of(&r.data, "queued"))
        .unwrap_or(0);
    let dropped: Vec<String> = drops.iter().map(|(k, n)| format!("{k} {n}")).collect();
    vec![format!(
        "telemetry  dropped {}  {}  sink errors {sink_errors}  exit {exit}  queued {}",
        drops.values().sum::<u64>(),
        dropped.join("  "),
        thousands(queued)
    )]
}

/// The nearest-rank `p`-th percentile of `samples`; 0 when there are none.
///
/// The `ceil(p·n/100)`-th sample, counted from one.
fn percentile(samples: &[u64], p: u64) -> u64 {
    let mut sorted = samples.to_vec();
    sorted.sort_unstable();
    if sorted.is_empty() {
        return 0;
    }
    let count = u64::try_from(sorted.len()).unwrap_or(u64::MAX);
    let rank = p.saturating_mul(count).div_ceil(100).clamp(1, count);
    sorted
        .get(usize::try_from(rank.saturating_sub(1)).unwrap_or(usize::MAX))
        .copied()
        .unwrap_or(0)
}

/// `1,234`: a number with thousands separators.
///
/// No dependency: the commas go in by hand, three digits at a time.
fn thousands(n: u64) -> String {
    let digits = n.to_string();
    let mut out = String::with_capacity(digits.len().saturating_add(digits.len() / 3));
    for (index, digit) in digits.chars().enumerate() {
        if index > 0 && digits.len().saturating_sub(index).is_multiple_of(3) {
            out.push(',');
        }
        out.push(digit);
    }
    out
}

/// `65 ms` under a second, `0.86 s` beyond.
///
/// Two decimals beyond, from the milliseconds.
fn duration(ms: u64) -> String {
    if ms < 1_000 {
        format!("{ms} ms")
    } else {
        format!("{}.{:02} s", ms / 1_000, (ms % 1_000) / 10)
    }
}

/// `4.2 KB`, `1.8 MB`: a byte count in binary units, one decimal.
///
/// Rounded to the nearest tenth, in integer arithmetic; a tenth that rounds
/// up to ten carries into the whole, and a whole that carries up to the next
/// tier's unit moves into it — so no size reads `1022.10 KB`, and a byte
/// under a megabyte reads `1.0 MB`, not `1024.0 KB`.
fn size(bytes: u64) -> String {
    const KB: u64 = 1024;
    const MB: u64 = 1024 * KB;
    const GB: u64 = 1024 * MB;
    let tenths = |n: u64, unit: u64| {
        n.checked_rem(unit)
            .unwrap_or(0)
            .saturating_mul(10)
            .saturating_add(unit / 2)
            .checked_div(unit)
            .unwrap_or(0)
    };
    let tier = |n: u64, unit: u64| {
        let (carry, tenth) = match tenths(n, unit) {
            10 => (1, 0),
            tenth => (0, tenth),
        };
        (
            n.checked_div(unit).unwrap_or(0).saturating_add(carry),
            tenth,
        )
    };
    if bytes < KB {
        return format!("{bytes} B");
    }
    let tiers: [(u64, &str); 3] = [(KB, "KB"), (MB, "MB"), (GB, "GB")];
    let start = tiers
        .iter()
        .position(|(unit, _)| bytes < unit.saturating_mul(1024))
        .unwrap_or(tiers.len());
    for (unit, suffix) in tiers.iter().skip(start) {
        let (whole, tenth) = tier(bytes, *unit);
        // A carry that fills the tier's unit moves up to the next one.
        if whole >= 1024 && *unit != GB {
            continue;
        }
        return format!("{whole}.{tenth} {suffix}");
    }
    let (whole, tenth) = tier(bytes, GB);
    format!("{whole}.{tenth} GB")
}

/// `$0.000123`: micro-dollars as a decimal, exactly.
///
/// The records' own unit, printed to the digit.
fn dollars(micro: u64) -> String {
    format!("${}.{:06}", micro / 1_000_000, micro % 1_000_000)
}

/// The text under `key`, when it is a string.
///
/// `None` for a number, a bool or a missing key.
fn text_of<'a>(data: &'a Value, key: &str) -> Option<&'a str> {
    data.get(key).and_then(Value::as_str)
}

/// The whole number under `key`.
///
/// `None` for a float, a string or a missing key.
fn number_of(data: &Value, key: &str) -> Option<u64> {
    data.get(key).and_then(Value::as_u64)
}

/// The token figure under `tokens.<key>`, or a top-level number of that name.
///
/// The turn ends carry tokens under `tokens`; a delta record carries them at the top.
fn token_of(data: &Value, key: &str) -> Option<u64> {
    data.get("tokens")
        .and_then(|tokens| tokens.get(key))
        .and_then(Value::as_u64)
        .or_else(|| number_of(data, key))
}

/// The summed tokens of a usage object.
///
/// `None` when the record carries no usage object.
fn token_sum(data: &Value) -> Option<u64> {
    data.get("tokens")
        .and_then(|tokens| tokens.as_object())
        .map(|tokens| {
            tokens
                .values()
                .filter_map(Value::as_u64)
                .fold(0_u64, u64::saturating_add)
        })
}

/// Whether a run or turn ended well.
///
/// A record without `success` counts as ended well.
fn success(record: &Record) -> bool {
    record.data.get("success").and_then(Value::as_bool) != Some(false)
}

/// How the per-kind table spells `key`'s value: a string as itself, a
/// number by its key's unit; nothing pushed when the field is absent or is
/// neither — so a missing field omits its clause.
///
/// A bool prints as its key, except `success`, which prints as the outcome it names.
fn push_text(parts: &mut Vec<String>, data: &Value, key: &str) -> bool {
    let Some(value) = data.get(key) else {
        return false;
    };
    let clause = match value {
        Value::String(text) => Some(text.clone()),
        Value::Number(n) => n.as_u64().map(|n| number_clause(key, n)),
        Value::Bool(flag) => Some(match key {
            "success" if *flag => "ok".to_owned(),
            "success" => "error".to_owned(),
            _ => format!("{key} {flag}"),
        }),
        _ => None,
    };
    match clause {
        Some(clause) => {
            parts.push(clause);
            true
        }
        None => false,
    }
}

/// A number under `key`, in its key's unit.
///
/// Durations, sizes, costs and counts by their key; a bare figure otherwise.
fn number_clause(key: &str, n: u64) -> String {
    match key {
        "pid" | "attempt" => format!("{key} {n}"),
        "duration_ms" | "elapsed_ms" | "latency_ms" => duration(n),
        "input_bytes" | "period_bytes" | "result_bytes" => size(n),
        "tokens_before" => format!("{} tok", thousands(n)),
        "system_prompt_chars" => format!("{} prompt chars", thousands(n)),
        "query_chars" | "chars" => format!("{} chars", thousands(n)),
        "cost_usd_micro" => dollars(n),
        "total_turns" => format!("{} turns", thousands(n)),
        "queued" => format!("{} queued", thousands(n)),
        "dropped" => format!("{} dropped", thousands(n)),
        "sink_errors" => format!("{} sink errors", thousands(n)),
        "undone" | "repeats" | "remembered" | "messages" | "repetitions" => format!("{n} {key}"),
        "count" => format!("{n} asked"),
        "answered" => format!("{n} answered"),
        "rate_limit_remaining" => format!("{n} rate limit remaining"),
        _ => thousands(n),
    }
}

/// Push `key`'s id as `label <id>`, when it is a string.
///
/// With an empty label the id stands bare — a call id names itself.
fn push_id(parts: &mut Vec<String>, data: &Value, key: &str, label: &str) -> bool {
    match text_of(data, key) {
        Some(text) => {
            parts.push(if label.is_empty() {
                text.to_owned()
            } else {
                format!("{label} {text}")
            });
            true
        }
        None => false,
    }
}

/// The clauses joined by two spaces, or a dash when there are none.
///
/// Two spaces between clauses, so the eye can tell them apart.
fn join(parts: &[String]) -> String {
    if parts.is_empty() {
        "—".to_owned()
    } else {
        parts.join("  ")
    }
}

/// The complete lines of `text` after `seen` bytes, and the new `seen`: the
/// offset after the last complete line, so a torn tail is read again.
///
/// A `seen` past the file's end means the file was replaced by a shorter one
/// — a rotation — and the whole of it is judged again.
///
/// The tail's poller feeds each tick's file text through here: a line the
/// writer has not finished yields nothing this tick and is judged when its
/// newline arrives.
fn fresh(seen: usize, text: &str) -> (&str, usize) {
    let Some(rest) = text.get(seen..) else {
        // More seen than the file holds: a shorter file has taken the live
        // file's place, and its whole content is new.
        return fresh(0, text);
    };
    match rest.rfind('\n') {
        Some(end) => (&rest[..=end], seen.saturating_add(end).saturating_add(1)),
        None => ("", seen),
    }
}

/// The complete lines of a file read as bytes: through its last newline,
/// as text.
///
/// The tail after the last newline is left out — a line the writer may not
/// have finished, possibly cut inside a character — so a tick never fails
/// on it; a complete line that is not UTF-8 is read with replacement
/// characters and judged by the reader as not JSON, counted torn.
fn complete_text(bytes: &[u8]) -> String {
    let end = bytes
        .iter()
        .rposition(|&byte| byte == b'\n')
        .map_or(0, |at| at.saturating_add(1));
    String::from_utf8_lossy(bytes.get(..end).unwrap_or_default()).into_owned()
}

/// The telemetry root: the flag's, else the `telemetry` directory under the
/// configuration directory — the default file sink's root.
///
/// The sink's own rule, reversed: the flag's directory when given, else the default sink's.
pub(crate) fn telemetry_root(dir: Option<&Path>) -> PathBuf {
    dir.map_or_else(
        || dch_config::config_dir().join("telemetry"),
        Path::to_path_buf,
    )
}

/// Report `message` on stderr and exit 1.
///
/// The verbs' one way out on an error.
fn fail(message: &str) -> ! {
    crate::signals::report(message);
    std::process::exit(1);
}

/// Write `text` to stdout whole, or exit 1 saying why.
///
/// To a locked stdout; a broken pipe ends the verb with its reason.
fn print(text: &str) {
    let stdout = std::io::stdout();
    if let Err(error) = stdout.lock().write_all(text.as_bytes()) {
        fail(&format!("dch: cannot print the telemetry: {error}"));
    }
}

/// The local zone's offset, or UTC when the local time is unknown.
///
/// The verbs' header time; the golden passes its own.
fn local_offset() -> FixedOffset {
    *chrono::Local::now().offset()
}

/// How many of `total` sessions the list shows, and how many it hides.
///
/// `All` shows every one; a count shows that many, and hides the rest —
/// none, when fewer than the count exist.
fn list_window(total: usize, limit: ListCount) -> (usize, usize) {
    let keep = match limit {
        ListCount::All => total,
        ListCount::Count(count) => count.min(total),
    };
    (keep, total.saturating_sub(keep))
}

/// `--telemetry-list`: one line per session, newest first, the pending ones
/// after them; exit 0 even when nothing has recorded.
///
/// An absent root is an empty list: nothing has recorded yet.
pub(crate) fn run_list(root: &Path, limit: ListCount) -> ! {
    let offset = local_offset();
    let entries = match read::sessions(root) {
        Ok(entries) => entries,
        Err(error) => fail(&format!(
            "dch: cannot list the telemetry under {}: {error}",
            root.display()
        )),
    };
    let pending = match read::read_pending(root) {
        Ok(pending) => pending,
        Err(error) => fail(&format!(
            "dch: cannot list the pending telemetry under {}: {error}",
            root.display()
        )),
    };
    let (keep, hidden) = list_window(entries.len(), limit);
    let mut lines = Vec::new();
    for entry in entries.iter().take(keep) {
        lines.push(entry_line(
            &entry.id.to_string(),
            read::read_session(&entry.dir).as_ref(),
            entry.bytes,
            offset,
        ));
    }
    for entry in &pending {
        let bytes = std::fs::metadata(entry.dir.join("events.jsonl")).map_or(0, |meta| meta.len());
        lines.push(format!(
            "pending  {}",
            list_line(&entry.name, &entry.outcome, bytes, offset)
        ));
    }
    if hidden > 0 {
        lines.push(format!(
            "… and {hidden} more — `dch --telemetry-list all` shows them"
        ));
    }
    if !lines.is_empty() {
        print(&page(&lines));
    }
    std::process::exit(0);
}

/// One listed session's line: its listing line, or why it cannot be read.
///
/// A session whose file the reader refuses is listed as unreadable with the
/// reason, never as a session of zero records.
fn entry_line(
    id: &str,
    outcome: Result<&ReadOutcome, &read::ReadError>,
    bytes: u64,
    offset: FixedOffset,
) -> String {
    match outcome {
        Ok(outcome) => list_line(id, outcome, bytes, offset),
        Err(error) => format!("{id}  unreadable: {error}"),
    }
}

/// One listing line: the id, when it opened, its mode, its record count, its size.
///
/// Fixed columns, one read per session.
fn list_line(id: &str, outcome: &ReadOutcome, bytes: u64, offset: FixedOffset) -> String {
    let mode = outcome
        .records
        .iter()
        .find(|r| r.kind == Kind::SessionOpen)
        .and_then(|r| text_of(&r.data, "mode"))
        .unwrap_or("—");
    let opened = outcome.records.first().map_or_else(
        || "—".to_owned(),
        |r| {
            r.ts.with_timezone(&offset)
                .format("%Y-%m-%d %H:%M")
                .to_string()
        },
    );
    format!(
        "{id:<40}  {opened}  {mode:<9}  {} records  {}",
        thousands(outcome.records.len() as u64),
        size(bytes)
    )
}

/// What a reference resolved to under the root.
///
/// The three answers a verb's resolution has: a session it can show, no
/// session by that name, or a session whose file the reader refuses — the
/// last kept apart from the first absence so the verb says which it met.
#[derive(Debug)]
enum Located {
    /// The session's directory, its heading and its records.
    ///
    /// Read whole: every events file parsed, the torn lines counted.
    Found(PathBuf, String, ReadOutcome),

    /// No session by that name.
    ///
    /// No directory under the root, or one without an events file: the
    /// reference is spelled wrong or nothing recorded under it.
    Missing,

    /// The session is there, and its file is one the reader refuses.
    ///
    /// The reader's reason rides along for the message.
    Unreadable(read::ReadError),
}

/// Resolve a session reference under `root`.
///
/// A session by its id lives under the root; a pending one under `pending/`
/// by its instance name. Absent is [`Located::Missing`]; present with a file
/// the reader refuses is [`Located::Unreadable`] with the reason — never
/// `Missing`, which would send the operator looking for a session that
/// exists. A directory that holds events files the reader cannot read is
/// unreadable, not missing, whatever the reader's reason says.
fn find(root: &Path, reference: &SessionRef) -> Located {
    let (dir, title) = match reference {
        SessionRef::Session(id) => (root.join(id.to_string()), format!("session {id}")),
        SessionRef::Pending(name) => (root.join("pending").join(name), format!("pending {name}")),
    };
    match read::read_session(&dir) {
        Ok(outcome) => Located::Found(dir, title, outcome),
        Err(error) => match events_paths_checked(&dir) {
            Ok(files) if files.is_empty() => Located::Missing,
            Ok(_) => Located::Unreadable(error),
            Err(listing) if listing.kind() == std::io::ErrorKind::NotFound => Located::Missing,
            Err(listing) => {
                Located::Unreadable(read::ReadError::Io(format!("{}: {listing}", dir.display())))
            }
        },
    }
}

/// Resolve a session reference for a verb, or exit 1 saying which case failed.
///
/// The session's directory, its heading and its records when found; the
/// missing-session message when absent, and the unreadable one when its file
/// is refused — the verb ends naming the truth of the case.
fn locate(root: &Path, reference: &SessionRef) -> (PathBuf, String, ReadOutcome) {
    match find(root, reference) {
        Located::Found(dir, title, outcome) => (dir, title, outcome),
        Located::Missing => fail(&no_telemetry(reference, root)),
        Located::Unreadable(error) => fail(&unreadable(reference, root, &error)),
    }
}

/// The missing-session message, as the verb documents it.
///
/// The reference as given, and the root as resolved.
fn no_telemetry(reference: &SessionRef, root: &Path) -> String {
    let spelled = match reference {
        SessionRef::Session(id) => id.to_string(),
        SessionRef::Pending(name) => name.clone(),
    };
    format!(
        "dch: no telemetry for session {spelled} under {}",
        root.display()
    )
}

/// The unreadable-session message.
///
/// The session is there and its file cannot be read: the reference, the
/// root, and the reader's reason — never "no telemetry", which would send
/// the operator looking for a session that exists.
fn unreadable(reference: &SessionRef, root: &Path, error: &read::ReadError) -> String {
    let spelled = match reference {
        SessionRef::Session(id) => id.to_string(),
        SessionRef::Pending(name) => name.clone(),
    };
    format!(
        "dch: cannot read the telemetry for session {spelled} under {}: {error}",
        root.display()
    )
}

/// The bytes of a session's events files, or 0 when they cannot be measured.
///
/// Only the events files count; anything else in the directory does not.
fn bytes_of(dir: &Path) -> u64 {
    events_paths(dir)
        .into_iter()
        .filter_map(|path| std::fs::metadata(path).ok())
        .map(|meta| meta.len())
        .sum()
}

/// The events files of `dir` by the sink's spelling, the live file last.
///
/// The reader's rule, spelled again for the bytes and the tail. A directory
/// that cannot be listed holds nothing, as far as this spelling is
/// concerned; the listing's own error is [`events_paths_checked`]'s to
/// answer.
fn events_paths(dir: &Path) -> Vec<PathBuf> {
    events_paths_checked(dir).unwrap_or_default()
}

/// The events files of `dir` by the sink's spelling, the live file last, or
/// the listing's error.
///
/// The distinction `find` needs: a session whose directory stands but
/// cannot be listed is unreadable, not missing.
///
/// # Errors
///
/// The OS's reason when `dir` cannot be read as a directory.
fn events_paths_checked(dir: &Path) -> std::io::Result<Vec<PathBuf>> {
    let mut parts: Vec<(u64, PathBuf)> = Vec::new();
    let mut live = None;
    {
        for entry in std::fs::read_dir(dir)?.flatten() {
            let path = entry.path();
            let name = path.file_name().and_then(|name| name.to_str());
            match name {
                Some("events.jsonl") => live = Some(path),
                Some(name) => {
                    if let Some(number) = part_number(name) {
                        parts.push((number, path));
                    }
                }
                None => {}
            }
        }
    }
    parts.sort_by_key(|(number, _)| *number);
    let mut files: Vec<PathBuf> = parts.into_iter().map(|(_, path)| path).collect();
    files.extend(live);
    Ok(files)
}

/// A rotated part's number, when `name` spells one: `events.<digits>.jsonl`.
///
/// A file the sink rotated out.
fn part_number(name: &str) -> Option<u64> {
    name.strip_prefix("events.")?
        .strip_suffix(".jsonl")?
        .parse()
        .ok()
}

/// `--telemetry-show`: the timeline and the totals of one session, then exit 0.
///
/// Exit 0 once printed; a missing session never gets here.
pub(crate) fn run_show(root: &Path, reference: &SessionRef, options: &ShowOptions) -> ! {
    let (dir, title, outcome) = locate(root, reference);
    let about = About {
        title,
        bytes: bytes_of(&dir),
        torn_lines: outcome.torn_lines,
        offset: local_offset(),
    };
    let mut lines = render_lines(&outcome.records, options, &about);
    lines.push(String::new());
    lines.extend(stats_lines(&outcome.records));
    if outcome.unknown_kinds > 0 {
        lines.push(format!(
            "… {} records of kinds this build does not know, skipped",
            outcome.unknown_kinds
        ));
    }
    print(&page(&lines));
    std::process::exit(0);
}

/// The tail's state across ticks: what it has shown and how far.
///
/// Each tick reads the last file from where the last one stopped.
struct Follow {
    /// The directory being read.
    ///
    /// The adopted session's, or the pending one's until a run adopts it.
    dir: PathBuf,

    /// The records shown so far, for the clock and the gaps.
    ///
    /// Extended each tick, so the clock and the gaps cover the whole session.
    records: Vec<Record>,

    /// The bytes of the last file already judged.
    ///
    /// The offset after the last complete line read.
    shown_bytes: usize,

    /// Whether the session has closed.
    ///
    /// Set when a `session.close` arrives; the tick that sees it ends the follow.
    closed: bool,

    /// The root, for the search when a pending session is adopted.
    ///
    /// The adopted sessions are listed under it by `ts_us` and `seq`.
    root: PathBuf,

    /// The pending instance's name, while a pending session is followed.
    ///
    /// `None` once adopted, or from the start for a session by id.
    pending: Option<String>,

    /// How many ticks the session's directory has had no live file.
    ///
    /// Counted for a pending session whose staging directory went, and for a
    /// session by id whose directory another process reclaimed; a tick that
    /// finds a file resets it, and at the patience the session is lost.
    gone_for: usize,

    /// The reference the verb was given, for the lost message.
    ///
    /// The pending one until an adoption, the session's id after it.
    reference: SessionRef,

    /// The first line of the live file as last judged.
    ///
    /// A rotation keeps the live file's name and changes its content from
    /// the first line on, so the first line — not the name — is what tells
    /// a new file from the one whose bytes were counted. `None` until the
    /// follow has looked once.
    head: Option<String>,
}

/// What one tick of the follow found.
///
/// The verb ends on `Closed` with exit 0 and on `Lost` with the missing-session message,
/// and fails on `Unreadable`, naming the file.
#[derive(Debug, PartialEq, Eq)]
enum Tick {
    /// The session is still being written.
    ///
    /// Keep polling.
    Open,

    /// The session closed; the follow ends well.
    ///
    /// A `session.close` record was read.
    Closed,

    /// The session's directory went and is not coming back.
    ///
    /// A pending session's, after the patience with no adoption found, or a
    /// session by id's, reclaimed; the reference names it, for the message.
    Lost(SessionRef),

    /// The live file cannot be read.
    ///
    /// The path and the reader's reason, for the message: a failed read is
    /// not a closed session, and the verb fails naming the cause.
    Unreadable(String),
}

impl Follow {
    /// Read what is new and print it; say how the session stands.
    ///
    /// Each tick reads the live file — `events.jsonl`, the one the sink
    /// writes now — as bytes, through its last newline, from where the last
    /// tick stopped: a line the writer has not finished is left for the
    /// next tick, cut inside a character or not, and the new records' lines
    /// are printed with the clock of the whole session. A different first
    /// line means a new live file: the directory is listed again, and every
    /// part is read in turn — the one whose first line is the head the
    /// follow took, from the offset it had on the live file, and any
    /// written since, from their start — so two rotations between ticks
    /// lose no record either. A part or the live file the reader refuses
    /// fails the tick, naming the file. A tick that catches the rotation
    /// between the rename and the recreate sees no live file and waits for
    /// the next one. A pending session's directory that went is looked for
    /// among the adopted sessions by the staged file's first record, and the
    /// follow re-attaches there; a session by id whose directory went is
    /// given the same patience, and then each is lost, naming its reference.
    fn tick(&mut self, options: &ShowOptions, out: &mut Vec<String>) -> Tick {
        let files = events_paths(&self.dir);
        let Some(live) = files
            .iter()
            .find(|path| path.file_name().is_some_and(|name| name == "events.jsonl"))
        else {
            return self.gone(options, out);
        };
        let bytes = match std::fs::read(live) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return self.stand();
            }
            Err(error) => {
                return Tick::Unreadable(format!("{}: {error}", live.display()));
            }
        };
        let text = complete_text(&bytes);
        self.gone_for = 0;
        let head = text.lines().next().unwrap_or_default().to_owned();
        if self.head.as_deref() != Some(head.as_str()) {
            for part in events_paths(&self.dir)
                .iter()
                .filter(|path| path.as_path() != live)
            {
                if let Err(error) = self.read_part(part, options, out) {
                    return Tick::Unreadable(format!("{}: {error}", part.display()));
                }
            }
            self.shown_bytes = 0;
            self.head = Some(head);
        }
        if let Err(error) = self.read_live(live, &text, options, out) {
            return Tick::Unreadable(format!("{}: {error}", live.display()));
        }
        self.stand()
    }

    /// Judge `text`, the live file's content, from `shown_bytes` on.
    ///
    /// The new complete lines are parsed and their records printed.
    ///
    /// # Errors
    ///
    /// The reader's reason for a line it refuses, which fails the tick.
    fn read_live(
        &mut self,
        live: &Path,
        text: &str,
        options: &ShowOptions,
        out: &mut Vec<String>,
    ) -> Result<(), read::ReadError> {
        let (complete, next_seen) = fresh(self.shown_bytes, text);
        let parsed = dch_telemetry::read::parse_part(live, complete)?;
        self.shown_bytes = next_seen;
        if !parsed.records.is_empty() {
            self.print_new(parsed.records, options, out);
        }
        Ok(())
    }

    /// Read one part of a rotation, and print what it holds.
    ///
    /// The part whose first line is the head the follow took is the file
    /// that was live: it is read from the offset the follow had on it, so
    /// what was written after the last tick prints once. Any other part was
    /// written entirely between ticks and is read from its start. The offset
    /// moves with the part, for the part after it; the live file starts
    /// over at zero.
    ///
    /// # Errors
    ///
    /// The reader's reason for a line it refuses: a part is a finished file,
    /// and its bad line is not a torn one; the OS's, when it cannot be read.
    fn read_part(
        &mut self,
        part: &Path,
        options: &ShowOptions,
        out: &mut Vec<String>,
    ) -> Result<(), read::ReadError> {
        let bytes = std::fs::read(part)
            .map_err(|error| read::ReadError::Io(format!("{}: {error}", part.display())))?;
        let text = complete_text(&bytes);
        let from = match self.head.as_deref() {
            Some(head) if text.lines().next() == Some(head) => self.shown_bytes,
            _ => 0,
        };
        let (complete, next_seen) = fresh(from, &text);
        let parsed = dch_telemetry::read::parse_part(part, complete)?;
        self.shown_bytes = next_seen;
        if !parsed.records.is_empty() {
            self.print_new(parsed.records, options, out);
        }
        Ok(())
    }

    /// No live file: look for an adoption, or count the absence.
    ///
    /// A pending session's directory may have gone into an adoption; a
    /// session by id has had its directory reclaimed, and after the patience
    /// it is lost.
    fn gone(&mut self, options: &ShowOptions, out: &mut Vec<String>) -> Tick {
        let pending = self.pending.clone();
        if let Some(name) = pending {
            return self.follow_adoption(&name, options, out);
        }
        self.gone_for = self.gone_for.saturating_add(1);
        if self.gone_for >= ADOPTION_PATIENCE {
            return Tick::Lost(self.reference.clone());
        }
        Tick::Open
    }

    /// Whether the session stands open or has closed.
    ///
    /// By the `closed` flag, set when a close record was read.
    fn stand(&self) -> Tick {
        if self.closed {
            Tick::Closed
        } else {
            Tick::Open
        }
    }

    /// A pending session's directory is gone: find the session a run adopted
    /// it into — the one whose records hold the staged file's first record,
    /// by `ts_us` and `seq` — and continue there past what was shown.
    ///
    /// Adoption renames the staged file into the session's directory or
    /// appends its bytes to a resumed session's file, so the staged records
    /// are the first stretch of the new file or a stretch inside it; either
    /// way the first staged record is in there, whole. The adopted records
    /// decide whether the session has already closed. A directory gone
    /// without an adoption is a reclamation: after a short patience the
    /// session is lost, and the verb ends naming the pending reference.
    fn follow_adoption(
        &mut self,
        name: &str,
        options: &ShowOptions,
        out: &mut Vec<String>,
    ) -> Tick {
        let Some(first) = self.records.first() else {
            return Tick::Lost(SessionRef::Pending(name.to_owned()));
        };
        let adopted = read::sessions(&self.root)
            .unwrap_or_default()
            .into_iter()
            .find_map(|entry| {
                let outcome = read::read_session(&entry.dir).ok()?;
                let at = outcome
                    .records
                    .iter()
                    .position(|record| record.ts_us == first.ts_us && record.seq == first.seq)?;
                Some((entry.id, entry.dir, outcome.records, at))
            });
        let Some((id, dir, records, at)) = adopted else {
            self.gone_for = self.gone_for.saturating_add(1);
            if self.gone_for >= ADOPTION_PATIENCE {
                return Tick::Lost(SessionRef::Pending(name.to_owned()));
            }
            return Tick::Open;
        };
        let shown = self.records.len();
        out.push(format!("adopted as {id}"));
        self.dir = dir;
        self.pending = None;
        self.reference = SessionRef::Session(id);
        self.gone_for = 0;
        self.records = records;
        self.closed = ends_closed(&self.records);
        self.shown_bytes = self.bytes_through(self.records.len());
        self.head = events_paths(&self.dir)
            .pop()
            .and_then(|last| std::fs::read_to_string(last).ok())
            .and_then(|text| text.lines().next().map(str::to_owned));
        self.print_from(at.saturating_add(shown), options, out);
        self.stand()
    }

    /// The bytes of the live file through its `count`-th record.
    ///
    /// `count` indexes the session's records across its files in order, as
    /// the reader counts them: a line the reader takes as torn or as an
    /// unknown kind is no record, and its bytes ride with the lines before
    /// the next. The files before the live one are counted the same way;
    /// zero when `count` stops before the live file, since then the whole
    /// of it is new. One newline per line, as the sink writes them.
    fn bytes_through(&self, count: usize) -> usize {
        let files = events_paths(&self.dir);
        let Some((live, earlier)) = files.split_last() else {
            return 0;
        };
        let mut remaining = count;
        for part in earlier {
            let Ok(text) = std::fs::read_to_string(part) else {
                return 0;
            };
            let records = dch_telemetry::read::parse_part(part, &text)
                .map_or(0, |parsed| parsed.records.len());
            if remaining <= records {
                return 0;
            }
            remaining = remaining.saturating_sub(records);
        }
        let Ok(text) = std::fs::read_to_string(live) else {
            return 0;
        };
        bytes_through_records(live, &text, remaining)
    }

    /// Print the lines of records from `from` on, with the whole session's clock.
    ///
    /// Rendered record by record by [`timeline_lines`] from the whole
    /// timeline's columns, so a tick prints exactly what it gained — never a
    /// line of the page before it, and never one record less.
    fn print_from(&self, from: usize, options: &ShowOptions, out: &mut Vec<String>) {
        out.extend(timeline_lines(&self.records, options, from));
    }

    /// Append `records` and print their lines.
    ///
    /// And note a close among them.
    fn print_new(&mut self, records: Vec<Record>, options: &ShowOptions, out: &mut Vec<String>) {
        let before = self.records.len();
        self.records.extend(records);
        self.print_from(before, options, out);
        self.closed = ends_closed(&self.records);
    }
}

/// Whether the records end closed: the last of the session's opens and
/// closes is a close.
///
/// A resumed file holds two processes' records in one sequence — a close
/// from the first, then the second's `session.open` — and the reader's
/// clock restarts there; the follow does too, ending only on a close that
/// nothing has reopened.
fn ends_closed(records: &[Record]) -> bool {
    let mut closed = false;
    for record in records {
        match record.kind {
            Kind::SessionOpen => closed = false,
            Kind::SessionClose => closed = true,
            _ => {}
        }
    }
    closed
}

/// The bytes of `text` through its `count`-th record.
///
/// Counted as the reader counts records: every complete line's bytes count,
/// and a line counts as a record when the reader takes it as one.
fn bytes_through_records(path: &Path, text: &str, count: usize) -> usize {
    let mut bytes = 0_usize;
    let mut records = 0_usize;
    for line in text.split_inclusive('\n') {
        bytes = bytes.saturating_add(line.len());
        if dch_telemetry::read::parse_part(path, line).is_ok_and(|parsed| parsed.records.len() == 1)
        {
            records = records.saturating_add(1);
            if records >= count {
                break;
            }
        }
    }
    bytes
}

/// How many ticks a gone staging directory is given before its session is
/// declared lost: the 200 ms poll, times twenty-five — five seconds.
///
/// An adoption's rename and its first write can straddle a tick or two; a
/// reclamation never writes again.
const ADOPTION_PATIENCE: usize = 25;

/// The follow a tail starts from: the page's records, and the offset and
/// head a live file read after the page gives.
///
/// The offset is taken through the page's last record rather than the live
/// file's end, so a line the writer completes between the page's read and
/// this one is read by the first tick, not skipped as already shown; the
/// head is the live file's first line, the rotation marker the ticks
/// compare against. A rotation landing in that same window is the one
/// residual: its old live file's tail is read by the ticks only if the
/// head still differs, which it then does not, and that tail is lost.
fn follow_from_page(
    dir: PathBuf,
    records: Vec<Record>,
    reference: SessionRef,
    root: &Path,
) -> Follow {
    let live = events_paths(&dir).pop();
    let head = live
        .as_deref()
        .and_then(|path| std::fs::read(path).ok())
        .map(|bytes| complete_text(&bytes))
        .and_then(|text| text.lines().next().map(str::to_owned));
    let pending = match &reference {
        SessionRef::Pending(name) => Some(name.clone()),
        SessionRef::Session(_) => None,
    };
    let mut follow = Follow {
        dir,
        records,
        shown_bytes: 0,
        closed: false,
        root: root.to_path_buf(),
        pending,
        gone_for: 0,
        reference,
        head,
    };
    follow.shown_bytes = follow.bytes_through(follow.records.len());
    follow
}

/// `--telemetry-tail`: the timeline as it stands, then each new record as
/// its line completes, every 200 ms, until the session closes or Ctrl+C.
///
/// A pending session is followed through its adoption; the tick that sees
/// the session end closed — a close with no later open, so a resumed file
/// is followed through its second process — ends the follow. The Ctrl+C
/// listener is built once and pinned across the ticks, so an interrupt that
/// lands while a tick runs is not lost to a re-registration.
pub(crate) async fn run_tail(root: &Path, reference: &SessionRef, options: &ShowOptions) -> ! {
    let (dir, title, outcome) = locate(root, reference);
    let about = About {
        title,
        bytes: bytes_of(&dir),
        torn_lines: outcome.torn_lines,
        offset: local_offset(),
    };
    print(&render(&outcome.records, options, &about));
    let mut follow = follow_from_page(dir, outcome.records, reference.clone(), root);
    if ends_closed(&follow.records) {
        std::process::exit(0);
    }
    let ctrl_c = tokio::signal::ctrl_c();
    tokio::pin!(ctrl_c);
    let mut ticker = tokio::time::interval(Duration::from_millis(200));
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            _ = &mut ctrl_c => std::process::exit(0),
            _ = ticker.tick() => {
                let mut out = Vec::new();
                let tick = follow.tick(options, &mut out);
                if !out.is_empty() {
                    out.push(String::new());
                    print(&out.join("\n"));
                }
                match tick {
                    Tick::Open => {}
                    Tick::Closed => std::process::exit(0),
                    Tick::Lost(lost) => fail(&no_telemetry(&lost, root)),
                    Tick::Unreadable(cause) => {
                        fail(&format!("dch: cannot read the telemetry: {cause}"));
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use chrono::{TimeZone as _, Utc};
    use serde_json::json;

    use super::*;
    use dch_telemetry::Parts;

    const OFFSET: i32 = 13 * 3600;

    /// The timeline and totals of [`golden_records`], as rendered in a fixed
    /// `+13:00` zone: any column change fails the pin by construction.
    const GOLDEN: &str = r#"dch telemetry — session 98276523-dbf9-4f9a-be98-4a8e9b8b75c0
opened 2025-11-28 14:50:12 +1300 · tui · dch 0.1.0 · pid 90904 · 20 records · 1.7 MB

+0.000s  session.open          tui  dch 0.1.0  pid 90904
+0.003s  session.config        path /home/dch/.config/dch/config.toml
+0.012s  run.start             —
+0.015s  turn.start           1  24 chars
+0.020s  model.request_shape  1  qwen3.8:27b  3 tools  6,912 prompt chars
+0.021s  trace.span            open  agent.turn
+0.684s  model.stream         1  qwen3.8:27b  9,773 → 64 tok  ttfd 663 ms
+0.690s  model.response       1  21 chars  9,773 in  64 out
+0.701s  tool.call            1  Read  call_7  2 fields
+0.702s  permission.ask       1  Read  interactive  2 fields
+1.902s  permission.answer    1  allow_once  1.20 s
+1.903s  permission.decision  1  Read  allow_once  user
+1.959s  tool.result          1  Read  call_7  ok  57 ms  4.2 KB
+2.063s  turn.end             1  ok  2.04 s  10,249 tok  $0.000123
+2.064s  turn.history          +2 messages
+2.065s  trace.span            close  agent.turn  2.05 s
+2.066s  todo.nudge            the plan has 2 steps undone  2 undone
+2.070s  run.end               ok  1 turns  2.05 s
+2.071s  telemetry.dropped     queue_full 3  session_cap 0
+2.072s  session.close         normal  20 queued  3 dropped  0 sink errors  2.07 s

records   20
by kind   session.open 1  session.config 1  session.close 1  run.start 1  run.end 1  turn.start 1  turn.end 1  turn.history 1  model.request_shape 1  model.stream 1  model.response 1  tool.call 1  tool.result 1  permission.decision 1  permission.ask 1  permission.answer 1  todo.nudge 1  trace.span 2  telemetry.dropped 1
runs      1  · ok 1  · error 0
turns     1  · ok 1  · error 0  · mean 2.04 s
tokens    input 9,837  output 412  cost $0.000123
wall      2.07 s
tools     calls 1  errors 0  p50 57 ms  max 57 ms
  Read    calls 1  errors 0  p50 57 ms  max 57 ms
permissions  decisions 1  allow_once 1  asks 1  answers 1  ask p50 1.20 s  max 1.20 s
telemetry  dropped 3  queue_full 3  session_cap 0  sink errors 0  exit normal  queued 20
"#;

    /// A record stamped from a millisecond offset, so clocks are fixed:
    /// the same wall instant, and `ms` milliseconds on the monotonic clock.
    fn at(seq: u64, ms: u64, kind: Kind, data: Value) -> Record {
        let ts = Utc
            .timestamp_opt(1_764_500_000, 0)
            .single()
            .unwrap_or_default();
        Record::stamped(
            Parts {
                kind,
                turn: None,
                call_id: None,
                span: None,
                data,
            },
            seq,
            ts,
            ms.saturating_mul(1_000_000),
            None,
        )
    }

    fn options(kinds: Option<&[&str]>, full: bool) -> ShowOptions {
        ShowOptions {
            kinds: kinds.map(|kinds| kinds.iter().map(std::string::ToString::to_string).collect()),
            full,
        }
    }

    /// The first line of `path`, as the follow keeps it.
    fn head_of(path: &Path) -> Option<String> {
        std::fs::read_to_string(path)
            .ok()
            .and_then(|text| text.lines().next().map(str::to_owned))
    }

    fn about() -> About {
        About {
            title: "session 98276523-dbf9-4f9a-be98-4a8e9b8b75c0".to_owned(),
            bytes: 1_800_000,
            torn_lines: 0,
            offset: FixedOffset::east_opt(OFFSET).expect("+13:00 is a fixed offset"),
        }
    }

    #[test]
    fn render_prints_one_line_per_record_without_content() {
        let prompt = "the secret instruction about the launch";
        let answer = "the model's answer with the passphrase";
        let result = "the file's contents with the API key";
        let failure = "401 Unauthorized: the key sk-live-was-here";
        let records = vec![
            at(1, 0, Kind::RunStart, json!({})),
            at(
                2,
                10,
                Kind::TurnStart,
                json!({ "turn": 1, "query": prompt, "query_chars": prompt.chars().count() as u64 }),
            ),
            at(
                3,
                20,
                Kind::ModelFailure,
                json!({ "turn": 1, "model": "m", "error": failure }),
            ),
            at(
                4,
                30,
                Kind::ToolCall,
                json!({ "turn": 1, "tool": "Read", "call_id": "call_7", "input": { "file_path": "/etc/passwd" } }),
            ),
            at(
                5,
                40,
                Kind::ToolResult,
                json!({ "turn": 1, "tool": "Read", "call_id": "call_7", "is_error": false, "duration_ms": 65, "result": result, "result_bytes": 4300 }),
            ),
            at(
                6,
                50,
                Kind::ModelResponse,
                json!({ "turn": 1, "text": answer, "input": 10, "output": 20 }),
            ),
            at(
                7,
                60,
                Kind::TurnEnd,
                json!({ "turn": 1, "success": true, "duration_ms": 860, "tokens": { "input": 9837 }, "cost_usd_micro": 123 }),
            ),
        ];
        let out = render(&records, &options(None, false), &about());
        for text in [prompt, answer, result, failure, "/etc/passwd"] {
            assert!(!out.contains(text), "no content: {text:?} leaked\n{out}");
        }
        for needle in [
            "+0.000s",
            "+0.010s",
            "run.start",
            "turn.start",
            "39 chars",
            "model.failure",
            "error withheld",
            "tool.call",
            "call_7",
            "1 fields",
            "tool.result",
            "Read",
            "ok",
            "65 ms",
            "4.2 KB",
            "model.response",
            "39 chars",
            "turn.end",
            "860 ms",
            "9,837 tok",
            "$0.000123",
        ] {
            assert!(out.contains(needle), "{needle:?} missing\n{out}");
        }
        assert_eq!(
            out.lines().filter(|line| !line.is_empty()).count(),
            2 + 7,
            "two header lines and one per record"
        );
    }

    #[test]
    fn render_marks_withheld_and_truncated_fields() {
        let records = vec![
            at(
                1,
                0,
                Kind::TurnStart,
                json!({ "turn": 1, "query_chars": 24 }),
            ),
            at(
                2,
                5,
                Kind::ToolCall,
                json!({ "turn": 1, "tool": "Bash", "call_id": "c", "input_bytes": 1200, "input_hash": "fnv1a64:ab" }),
            ),
            at(
                3,
                9,
                Kind::ToolResult,
                json!({ "turn": 1, "tool": "Bash", "call_id": "c", "is_error": false, "duration_ms": 5, "result": { "truncated": true, "bytes": 99_000, "hash": "fnv1a64:cd" }, "result_bytes": 99_000 }),
            ),
        ];
        let out = render(&records, &options(None, false), &about());
        assert!(
            out.contains("24 chars"),
            "the withheld query's stand-in: {out}"
        );
        assert!(
            out.contains("1.2 KB"),
            "the input's stand-in in bytes: {out}"
        );
        assert!(!out.contains("fnv1a64:ab"), "a hash is not printed: {out}");
        assert!(out.contains("96.7 KB"), "the result's kept length: {out}");
        let full = render(&records, &options(None, true), &about());
        assert!(
            full.contains("\"truncated\": true"),
            "the truncation object verbatim under --telemetry-full:\n{full}"
        );
    }

    #[test]
    fn render_marks_a_gap_in_the_sequence() {
        let records = vec![
            at(1, 0, Kind::RunStart, json!({})),
            at(
                2,
                5,
                Kind::TurnStart,
                json!({ "turn": 1, "query_chars": 1 }),
            ),
            at(
                5,
                9,
                Kind::TurnEnd,
                json!({ "turn": 1, "success": true, "duration_ms": 4 }),
            ),
        ];
        let out = render(&records, &options(None, false), &about());
        assert!(out.contains("… 2 records dropped …\n"), "{out}");
        assert_eq!(out.matches("records dropped").count(), 1, "{out}");
    }

    #[test]
    fn the_kind_filter_selects_records() {
        let records = vec![
            at(1, 0, Kind::RunStart, json!({})),
            at(
                2,
                5,
                Kind::ToolCall,
                json!({ "turn": 1, "tool": "Read", "call_id": "a", "input": {} }),
            ),
            at(
                3,
                6,
                Kind::ToolCall,
                json!({ "turn": 1, "tool": "Bash", "call_id": "b", "input": {} }),
            ),
            at(4, 9, Kind::TurnEnd, json!({ "turn": 1, "success": true })),
        ];
        let out = render(&records, &options(Some(&["tool.call"]), false), &about());
        assert_eq!(
            out.lines().filter(|line| !line.is_empty()).count(),
            2 + 2,
            "the header and the two calls:\n{out}"
        );
        assert!(out.contains("Read  a") && out.contains("Bash  b"), "{out}");
        assert!(
            !out.contains("run.start") && !out.contains("turn.end"),
            "only the named kind:\n{out}"
        );
    }

    #[test]
    fn full_prints_the_data_as_json_under_each_line() {
        let records = vec![at(
            1,
            0,
            Kind::QueueEdit,
            json!({ "index": 2, "chars": 30 }),
        )];
        let out = render(&records, &options(None, true), &about());
        assert!(out.contains("+0.000s  queue.edit"), "{out}");
        assert!(
            out.contains("    {\n      \"chars\": 30,\n      \"index\": 2\n    }\n"),
            "indented JSON:\n{out}"
        );
    }

    #[test]
    fn wire_records_print_one_line_each() {
        // The three wire kinds read one line each — the method and the
        // route with the body's size, the status with the time to the head,
        // the event with how many frames the record carries and their size,
        // a split window's piece named — and never the body itself; the L2
        // `model.wire` keeps its own line beside them.
        let request = summary(&at(
            1,
            0,
            Kind::ModelWireRequest,
            json!({
                "exchange": 7, "method": "POST",
                "url": "https://api.example.com/v1/chat/completions?stream=true",
                "headers": { "authorization": null, "content-type": "application/json" },
                "body_bytes": 7066, "body": "{\"model\":\"x\"}", "body_truncated": false
            }),
        ));
        assert_eq!(
            request, "POST  /v1/chat/completions?stream=true  6.9 KB",
            "the request's line"
        );
        let response = summary(&at(
            2,
            0,
            Kind::ModelWireResponse,
            json!({ "exchange": 7, "status": 200, "headers": { "x-request-id": "abc" }, "ttfb_ms": 412 }),
        ));
        assert_eq!(response, "200  412 ms", "the response's line");
        let chunk = summary(&at(
            3,
            0,
            Kind::ModelWireChunk,
            json!({ "exchange": 7, "event": "content_block_delta", "data_bytes": 1946, "data": "MARKER-CONTENT", "coalesced": 3 }),
        ));
        assert_eq!(chunk, "content_block_delta  ×3  1.9 KB", "the chunk's line");
        let whole = summary(&at(
            4,
            0,
            Kind::ModelWireChunk,
            json!({ "exchange": 9, "event": "", "data_bytes": 20, "data": "MARKER-CONTENT", "coalesced": 1, "piece": 0, "pieces": 1 }),
        ));
        assert_eq!(whole, "body  20 B", "a whole body, once, by its size");
        let piece = summary(&at(
            5,
            0,
            Kind::ModelWireChunk,
            json!({ "exchange": 10, "event": "big", "data_bytes": 4096, "data": "MARKER-CONTENT", "coalesced": 1, "piece": 1, "pieces": 3 }),
        ));
        assert_eq!(
            piece, "big  part 2/3  4.0 KB",
            "a split window's piece, named"
        );
        let shape = summary(&at(
            6,
            0,
            Kind::ModelWire,
            json!({ "request_id": "req_1", "rate_limit_remaining": "9" }),
        ));
        assert!(
            shape.contains("req_1"),
            "the L2 line stays its own: {shape}"
        );
    }

    #[test]
    fn full_prints_a_wire_body_as_json() {
        // Under `--telemetry-full` a wire body that is JSON prints as the
        // JSON it is, indented in the data's place, and a frame that is not
        // JSON prints raw; another record's data prints as stored.
        let records = vec![
            at(
                1,
                0,
                Kind::ModelWireRequest,
                json!({ "exchange": 1, "method": "POST", "url": "https://x.example/v1/chat", "body_bytes": 24, "body": "{\"model\":\"m\",\"stream\":true}", "body_truncated": false }),
            ),
            at(
                2,
                0,
                Kind::ModelWireChunk,
                json!({ "exchange": 1, "event": "message_start", "data_bytes": 12, "data": "event: ping", "coalesced": 1 }),
            ),
        ];
        let out = render(&records, &options(None, true), &about());
        assert!(
            out.contains("\"body\": {\n        \"model\": \"m\",\n        \"stream\": true"),
            "the body, as the JSON it is:\n{out}"
        );
        assert!(
            out.contains("\"data\": \"event: ping\""),
            "a frame left raw:\n{out}"
        );
        assert!(
            !out.contains("\"body\": \"{"),
            "and not escaped on one line:\n{out}"
        );
    }

    #[test]
    fn the_clock_restarts_at_the_second_session_open() {
        // A resumed file: the first process's records run to 9 s, the second
        // process's `seq` restarts at 1 and its monotonic clock near zero.
        let records = vec![
            at(
                1,
                0,
                Kind::SessionOpen,
                json!({ "mode": "tui", "dch_version": "0.1.0", "pid": 1 }),
            ),
            at(
                2,
                9_000,
                Kind::RunEnd,
                json!({ "success": true, "total_turns": 1, "duration_ms": 9000 }),
            ),
            at(
                1,
                12,
                Kind::SessionOpen,
                json!({ "mode": "tui", "dch_version": "0.1.0", "pid": 2 }),
            ),
            at(2, 15, Kind::RunStart, json!({})),
        ];
        assert_eq!(
            offsets(&records),
            [0, 9_000, 0, 3],
            "the second process starts at +0.000s"
        );
        let out = render(&records, &options(None, false), &about());
        assert!(out.contains("+0.000s  session.open"), "{out}");
        assert!(
            !out.contains("records dropped"),
            "a restarted seq is not a gap:\n{out}"
        );
    }

    #[test]
    fn the_frame_block_measures_each_process_in_its_own_clock() {
        // A resumed file: the first process draws two seconds, a second
        // apart, from its opening record; the second process's clock
        // restarts near zero, and its first frame counts from its own
        // opening record. Four seconds of drawing in all, and never the three
        // a span from the old clock's last frame would saturate to.
        let frame = |seq: u64, at_ms: u64| {
            at(
                seq,
                at_ms,
                Kind::TuiFrame,
                json!({ "draws": 10, "worst_draw_ms": 5, "cycle_p95_ms": 4 }),
            )
        };
        let records = vec![
            at(1, 0, Kind::SessionOpen, json!({})),
            frame(2, 1_000),
            frame(3, 2_000),
            at(1, 10, Kind::SessionOpen, json!({})),
            frame(2, 1_010),
            frame(3, 2_010),
        ];
        let lines = stats_lines(&records);
        let frame_line =
            "frames    4 records  4.0 s of drawing  mean 10.0 draws/s  worst 5 ms  cycle p95 4 ms";
        assert!(
            lines.iter().any(|line| line == frame_line),
            "two clocks, each drawn from its own opening record: {lines:?}"
        );
    }

    #[test]
    fn every_written_kind_has_its_summary_or_the_default() {
        let marker = json!({
            "text": "MARKER-CONTENT", "error": "MARKER-CONTENT",
            "query": "MARKER-CONTENT", "result": "MARKER-CONTENT",
            "title": "MARKER-CONTENT", "parts": "MARKER-CONTENT", "fields": { "message": "MARKER-CONTENT" },
            "pattern": "MARKER-CONTENT", "stop_reason": "MARKER-CONTENT", "error_text": "MARKER-CONTENT",
            "words": "MARKER-CONTENT", "n": 3, "ok": true,
        });
        for kind in Kind::ALL
            .iter()
            .copied()
            .filter(|k| k.is_written_in_this_build())
        {
            let empty = summary(&at(1, 0, kind, json!({})));
            assert!(!empty.is_empty(), "{kind:?}: a line");
            let line = summary(&at(1, 0, kind, marker.clone()));
            assert!(
                !line.contains("MARKER-CONTENT"),
                "{kind:?} prints a string outside the table: {line}"
            );
        }
        // The two kinds whose table names an `input` key print only the
        // queued input's kind, never a tool's input spelled as a string.
        let call = summary(&at(
            1,
            0,
            Kind::ToolCall,
            json!({ "tool": "Read", "input": "MARKER-CONTENT" }),
        ));
        assert!(!call.contains("MARKER-CONTENT"), "{call}");
        let enqueue = summary(&at(
            1,
            0,
            Kind::QueueEnqueue,
            json!({ "input": "steer", "chars": 3 }),
        ));
        assert!(
            enqueue.contains("steer  3"),
            "the queued kind is the table's: {enqueue}"
        );
        // And a relayed event's message — prose that could carry anything —
        // never prints; the reminder's message is a fixed phrase and does.
        let event = summary(&at(
            1,
            0,
            Kind::TraceEvent,
            json!({ "level": "INFO", "target": "dch::x", "message": "MARKER-CONTENT" }),
        ));
        assert!(!event.contains("MARKER-CONTENT"), "{event}");
        assert!(event.contains("INFO  dch::x"), "{event}");
    }

    #[test]
    fn stats_sum_tokens_cost_and_tools() {
        let records = vec![
            at(1, 0, Kind::RunStart, json!({})),
            at(
                2,
                10,
                Kind::TurnEnd,
                json!({ "turn": 1, "success": true, "duration_ms": 1000, "tokens": { "input": 100, "output": 50, "reasoning": 10 }, "cost_usd_micro": 1_000 }),
            ),
            at(
                3,
                20,
                Kind::TurnEnd,
                json!({ "turn": 2, "success": true, "duration_ms": 3000, "tokens": { "input": 200, "output": 150 }, "cost_usd_micro": 2_000 }),
            ),
            at(
                4,
                30,
                Kind::TurnEnd,
                json!({ "turn": 3, "success": false, "duration_ms": 2000, "tokens": { "input": 300 }, "cost_usd_micro": 3_000 }),
            ),
            at(
                5,
                40,
                Kind::ToolResult,
                json!({ "tool": "Read", "call_id": "a", "is_error": false, "duration_ms": 10 }),
            ),
            at(
                6,
                50,
                Kind::ToolResult,
                json!({ "tool": "Read", "call_id": "b", "is_error": false, "duration_ms": 30 }),
            ),
            at(
                7,
                60,
                Kind::ToolResult,
                json!({ "tool": "Bash", "call_id": "c", "is_error": true, "duration_ms": 500 }),
            ),
            at(
                8,
                70,
                Kind::ToolResult,
                json!({ "tool": "Bash", "call_id": "d", "is_error": false, "duration_ms": 100 }),
            ),
            at(
                9,
                80,
                Kind::RunEnd,
                json!({ "success": true, "total_turns": 3, "duration_ms": 6080 }),
            ),
        ];
        let out = stats_lines(&records).join("\n");
        assert!(out.contains("runs      1  · ok 1  · error 0"), "{out}");
        assert!(
            out.contains("turns     3  · ok 2  · error 1  · mean 2.00 s"),
            "{out}"
        );
        assert!(out.contains("input 600  output 200  reasoning 10"), "{out}");
        assert!(out.contains("cost $0.006000"), "{out}");
        assert!(
            out.contains("tools     calls 4  errors 1  p50 30 ms  max 500 ms"),
            "nearest-rank p50 of 10, 30, 100, 500: {out}"
        );
        assert!(
            out.contains("  Bash    calls 2  errors 1  p50 100 ms  max 500 ms"),
            "{out}"
        );
        assert!(
            out.contains("  Read    calls 2  errors 0  p50 10 ms  max 30 ms"),
            "{out}"
        );
    }

    /// One golden record: the wall clock advancing with the monotonic one,
    /// so the totals' wall time is the session's length.
    fn golden_record(
        seq: u64,
        ms: u64,
        kind: Kind,
        turn: Option<usize>,
        call_id: Option<&str>,
        data: Value,
    ) -> Record {
        // The wall clock advances with the monotonic one, so the totals'
        // wall time is the session's length.
        let ts = Utc
            .timestamp_opt(
                1_764_294_612 + i64::try_from(ms / 1_000).unwrap_or(0),
                u32::try_from((ms % 1_000).saturating_mul(1_000_000)).unwrap_or(0),
            )
            .single()
            .expect("a fixed instant");
        Record::stamped(
            Parts {
                kind,
                turn,
                call_id,
                span: None,
                data,
            },
            seq,
            ts,
            ms * 1_000_000,
            None,
        )
    }

    /// The golden's first twelve records: the session opens, one turn asks
    /// for a tool call and is allowed.
    fn golden_opening() -> Vec<Record> {
        vec![
            golden_record(
                1,
                0,
                Kind::SessionOpen,
                None,
                None,
                json!({ "mode": "tui", "dch_version": "0.1.0", "pid": 90904, "ppid": 1, "resumed": null, "argv": ["dch"] }),
            ),
            golden_record(
                2,
                3,
                Kind::SessionConfig,
                None,
                None,
                json!({ "path": "/home/dch/.config/dch/config.toml" }),
            ),
            golden_record(
                3,
                12,
                Kind::RunStart,
                None,
                None,
                json!({ "session": "98276523-dbf9-4f9a-be98-4a8e9b8b75c0" }),
            ),
            golden_record(
                4,
                15,
                Kind::TurnStart,
                Some(1),
                None,
                json!({ "turn": 1, "query_chars": 24 }),
            ),
            golden_record(
                5,
                20,
                Kind::ModelRequestShape,
                Some(1),
                None,
                json!({ "model": "qwen3.8:27b", "provider": "ollama", "base_url_host": "localhost:11434", "tools": "Bash,Read,Write", "max_turns": 40, "context_window": 131_072, "system_prompt_chars": 6912 }),
            ),
            golden_record(
                6,
                21,
                Kind::TraceSpan,
                None,
                None,
                json!({ "phase": "open", "name": "agent.turn", "target": "loopctl::engine", "fields": { "turn": "1" } }),
            ),
            golden_record(
                7,
                684,
                Kind::ModelStream,
                Some(1),
                None,
                json!({ "turn": 1, "model": "qwen3.8:27b", "tokens": { "input": 9773, "output": 64 }, "delta_count": 21, "ttft_ms": 663 }),
            ),
            golden_record(
                8,
                690,
                Kind::ModelResponse,
                Some(1),
                None,
                json!({ "turn": 1, "text": "Reading the file now.", "input": 9773, "output": 64 }),
            ),
            golden_record(
                9,
                701,
                Kind::ToolCall,
                Some(1),
                Some("call_7"),
                json!({ "turn": 1, "tool": "Read", "call_id": "call_7", "input": { "file_path": "/tmp/x", "offset": 1 } }),
            ),
            golden_record(
                10,
                702,
                Kind::PermissionAsk,
                Some(1),
                Some("call_7"),
                json!({ "tool": "Read", "category": "read", "mode": "interactive", "fields": "file_path,offset" }),
            ),
            golden_record(
                11,
                1902,
                Kind::PermissionAnswer,
                Some(1),
                Some("call_7"),
                json!({ "resolution": "allow_once", "latency_ms": 1200 }),
            ),
            golden_record(
                12,
                1903,
                Kind::PermissionDecision,
                Some(1),
                Some("call_7"),
                json!({ "turn": 1, "call_id": "call_7", "tool": "Read", "args_digest": "fnv:1", "verdict": "allow_once", "rule_id": "user", "reason": "approved" }),
            ),
        ]
    }

    /// The golden's last eight: the call's result, the turn's end, the
    /// close, and a drop notice between.
    fn golden_ending() -> Vec<Record> {
        vec![
            golden_record(
                13,
                1959,
                Kind::ToolResult,
                Some(1),
                Some("call_7"),
                json!({ "turn": 1, "tool": "Read", "call_id": "call_7", "is_error": false, "duration_ms": 57, "result": "the file", "result_bytes": 4300 }),
            ),
            golden_record(
                14,
                2063,
                Kind::TurnEnd,
                Some(1),
                None,
                json!({ "turn": 1, "success": true, "duration_ms": 2048, "tokens": { "input": 9837, "output": 412 }, "stop_reason": "end_turn", "context_tokens": 9837, "cost_usd_micro": 123 }),
            ),
            golden_record(
                15,
                2064,
                Kind::TurnHistory,
                None,
                None,
                json!({ "reset": false, "from": 12, "messages": 2 }),
            ),
            golden_record(
                16,
                2065,
                Kind::TraceSpan,
                None,
                None,
                json!({ "phase": "close", "name": "agent.turn", "target": "loopctl::engine", "duration_ms": 2050, "fields": { "turn": "1", "outcome": "ok" } }),
            ),
            golden_record(
                17,
                2066,
                Kind::TodoNudge,
                None,
                None,
                json!({ "message": "the plan has 2 steps undone", "undone": 2 }),
            ),
            golden_record(
                18,
                2070,
                Kind::RunEnd,
                None,
                None,
                json!({ "success": true, "error": null, "total_turns": 1, "duration_ms": 2058, "tokens": { "input": 9837, "output": 412 }, "context_figure": "9.8k" }),
            ),
            golden_record(
                19,
                2071,
                Kind::TelemetryDropped,
                None,
                None,
                json!({ "queue_full": 3, "session_cap": 0 }),
            ),
            golden_record(
                20,
                2072,
                Kind::SessionClose,
                None,
                None,
                json!({ "exit": "normal", "queued": 20, "dropped": 3, "sink_errors": 0, "elapsed_ms": 2072, "by_kind": {} }),
            ),
        ]
    }

    /// The golden's twenty records: one TUI session, one run, one turn with
    /// a tool call and a permission ask, fixed clocks, no content.
    fn golden_records() -> Vec<Record> {
        let mut records = golden_opening();
        records.extend(golden_ending());
        records
    }

    #[test]
    fn render_is_stable_for_a_golden() {
        let records = golden_records();
        let mut lines = render_lines(&records, &options(None, false), &about());
        lines.push(String::new());
        lines.extend(stats_lines(&records));
        let whole = page(&lines);
        assert_eq!(whole, GOLDEN, "any column change is seen here");
    }

    #[test]
    fn the_poller_retries_a_torn_last_line_until_it_completes() {
        let whole = "{\"seq\":1,\"kind\":\"x\"}\n";
        let (lines, seen) = fresh(0, whole);
        assert_eq!(lines, whole, "a complete line is returned");
        assert_eq!(seen, whole.len(), "seen through its newline");
        let torn = format!("{whole}{{\"seq\":2,\"ki");
        let (lines, seen) = fresh(seen, &torn);
        assert_eq!(lines, "", "a half line yields nothing");
        assert_eq!(seen, whole.len(), "and nothing is marked seen");
        let completed = format!("{torn}nd\":\"y\"}}\n");
        let (lines, seen) = fresh(seen, &completed);
        assert_eq!(lines, "{\"seq\":2,\"kind\":\"y\"}\n", "completed, its line");
        assert_eq!(seen, completed.len(), "seen through the completed line");
    }

    #[test]
    fn the_poller_ends_on_a_close() {
        let dir = tempfile::tempdir().expect("a tempdir");
        let path = dir.path().join("events.jsonl");
        let open = at(1, 0, Kind::RunStart, json!({}));
        let close = at(
            2,
            5,
            Kind::SessionClose,
            json!({ "exit": "normal", "queued": 2, "dropped": 0, "sink_errors": 0, "elapsed_ms": 5 }),
        );
        std::fs::write(
            &path,
            format!("{}\n", serde_json::to_string(&open).unwrap()),
        )
        .expect("written");
        let mut follow = Follow {
            dir: dir.path().to_path_buf(),
            records: vec![open.clone()],
            shown_bytes: usize::try_from(std::fs::metadata(&path).unwrap().len()).unwrap_or(0),
            closed: false,
            root: dir.path().to_path_buf(),
            pending: None,
            gone_for: 0,
            reference: SessionRef::Pending("42-7".to_owned()),
            head: head_of(&path),
        };
        let options = options(None, false);
        let mut out = Vec::new();
        assert_eq!(
            follow.tick(&options, &mut out),
            Tick::Open,
            "nothing new: still open"
        );
        std::fs::write(
            &path,
            format!(
                "{}\n{}\n",
                serde_json::to_string(&open).unwrap(),
                serde_json::to_string(&close).unwrap()
            ),
        )
        .expect("closed");
        assert_eq!(
            follow.tick(&options, &mut out),
            Tick::Closed,
            "the close ends the follow"
        );
        assert_eq!(
            follow.records.len(),
            2,
            "the close record was read before the follow ended"
        );
    }

    #[test]
    fn the_poller_follows_a_pending_session_into_its_adoption() {
        // A pending session is followed under `pending/<name>`; a run adopts
        // it — the staged bytes move into the session's directory, with the
        // run's first records after them — and the follow says where it went
        // and prints the new records from there.
        let dir = tempfile::tempdir().expect("a tempdir");
        let root = dir.path().join("telemetry");
        let name = "90904-1764294612345";
        let staged = root.join("pending").join(name);
        std::fs::create_dir_all(&staged).expect("the staging directory");
        let first = at(1, 0, Kind::SessionOpen, json!({ "mode": "tui" }));
        let second = at(2, 5, Kind::RunStart, json!({}));
        std::fs::write(
            staged.join("events.jsonl"),
            format!(
                "{}\n{}\n",
                serde_json::to_string(&first).unwrap(),
                serde_json::to_string(&second).unwrap()
            ),
        )
        .expect("staged");
        let mut follow = Follow {
            dir: staged.clone(),
            records: vec![first.clone(), second.clone()],
            shown_bytes: usize::try_from(
                std::fs::metadata(staged.join("events.jsonl"))
                    .unwrap()
                    .len(),
            )
            .unwrap_or(0),
            closed: false,
            root: root.clone(),
            pending: Some(name.to_owned()),
            gone_for: 0,
            reference: SessionRef::Pending(name.to_owned()),
            head: head_of(&staged.join("events.jsonl")),
        };
        let options = options(None, false);
        let mut out = Vec::new();
        assert_eq!(
            follow.tick(&options, &mut out),
            Tick::Open,
            "nothing new while staged"
        );
        // The adoption: the session's file is the staged bytes, then more.
        let id = uuid::Uuid::from_u128(7);
        let session = root.join(id.to_string());
        std::fs::create_dir_all(&session).expect("the session directory");
        let run = at(
            3,
            9,
            Kind::RunEnd,
            json!({ "success": true, "total_turns": 1, "duration_ms": 4 }),
        );
        std::fs::write(
            session.join("events.jsonl"),
            format!(
                "{}\n{}\n{}\n",
                serde_json::to_string(&first).unwrap(),
                serde_json::to_string(&second).unwrap(),
                serde_json::to_string(&run).unwrap()
            ),
        )
        .expect("adopted");
        std::fs::remove_dir_all(&staged).expect("the staging directory is gone");
        let mut out = Vec::new();
        follow.tick(&options, &mut out);
        assert_eq!(
            out[0], "adopted as 00000000-0000-0000-0000-000000000007",
            "the adoption is named once"
        );
        assert_eq!(
            out.len(),
            2,
            "the adoption line, then the one record the file gained — nothing re-printed: {out:?}"
        );
        assert!(
            out[1].contains("run.end"),
            "the record after the staged ones: {out:?}"
        );
        assert_eq!(follow.pending, None, "no longer pending");
        assert_eq!(follow.dir, session, "re-attached to the adopted session");
        assert_eq!(follow.records.len(), 3, "the adopted file's records, whole");
        assert_eq!(
            follow.tick(&options, &mut out),
            Tick::Open,
            "and it follows on"
        );
    }

    #[test]
    fn a_pending_session_that_vanishes_is_lost_after_a_patience() {
        // A decoy sits beside it: another session, with other records. The
        // adoption search is by the staged file's first record, so the decoy
        // is never taken for the gone session.
        let dir = tempfile::tempdir().expect("a tempdir");
        let root = dir.path().join("telemetry");
        let decoy = root.join(uuid::Uuid::from_u128(9).to_string());
        std::fs::create_dir_all(&decoy).expect("the decoy's directory");
        std::fs::write(
            decoy.join("events.jsonl"),
            format!(
                "{}\n",
                serde_json::to_string(&at(5, 777_000, Kind::SessionOpen, json!({}))).unwrap()
            ),
        )
        .expect("the decoy's record");
        let staged = root.join("pending").join("42-7");
        std::fs::create_dir_all(&staged).expect("the staging directory");
        std::fs::write(
            staged.join("events.jsonl"),
            format!(
                "{}\n",
                serde_json::to_string(&at(1, 0, Kind::SessionOpen, json!({}))).unwrap()
            ),
        )
        .expect("staged");
        let mut follow = Follow {
            dir: staged.clone(),
            records: vec![at(1, 0, Kind::SessionOpen, json!({}))],
            shown_bytes: usize::try_from(
                std::fs::metadata(staged.join("events.jsonl"))
                    .unwrap()
                    .len(),
            )
            .unwrap_or(0),
            closed: false,
            root,
            pending: Some("42-7".to_owned()),
            gone_for: 0,
            reference: SessionRef::Pending("42-7".to_owned()),
            head: head_of(&staged.join("events.jsonl")),
        };
        std::fs::remove_dir_all(&staged).expect("reclaimed");
        let options = options(None, false);
        let mut out = Vec::new();
        for _ in 0..ADOPTION_PATIENCE.saturating_sub(1) {
            assert_eq!(
                follow.tick(&options, &mut out),
                Tick::Open,
                "patience while the adoption may land"
            );
        }
        assert_eq!(
            follow.tick(&options, &mut out),
            Tick::Lost(SessionRef::Pending("42-7".to_owned())),
            "then lost, naming the pending reference"
        );
    }

    #[test]
    fn the_poller_prints_exactly_the_records_it_gains() {
        // Two records shown; two more land before the next tick. The tick
        // prints their two lines and nothing else — not the blank under the
        // header, not the last line shown again — and a marker is printed
        // only where `seq` really skips.
        let dir = tempfile::tempdir().expect("a tempdir");
        let path = dir.path().join("events.jsonl");
        let first = at(1, 0, Kind::RunStart, json!({}));
        let second = at(2, 5, Kind::TurnStart, json!({ "turn": 1 }));
        let third = at(3, 9, Kind::TurnEnd, json!({ "turn": 1 }));
        let fourth = at(4, 12, Kind::RunEnd, json!({}));
        let line = |record: &Record| format!("{}\n", serde_json::to_string(record).unwrap());
        std::fs::write(&path, format!("{}{}", line(&first), line(&second))).expect("two records");
        let options = options(None, false);
        let mut follow = Follow {
            dir: dir.path().to_path_buf(),
            records: vec![first.clone(), second.clone()],
            shown_bytes: fresh(0, &std::fs::read_to_string(&path).unwrap()).1,
            closed: false,
            root: dir.path().to_path_buf(),
            pending: None,
            gone_for: 0,
            reference: SessionRef::Pending("42-7".to_owned()),
            head: head_of(&path),
        };
        std::fs::write(
            &path,
            format!(
                "{}{}{}{}",
                line(&first),
                line(&second),
                line(&third),
                line(&fourth)
            ),
        )
        .expect("two more");
        let mut out = Vec::new();
        assert_eq!(follow.tick(&options, &mut out), Tick::Open, "still open");
        let expected = timeline_lines(&follow.records, &options, 2);
        assert_eq!(out, expected, "exactly the two new records' lines");
        assert_eq!(
            out.len(),
            2,
            "no blank, no repeated line, no marker: {out:?}"
        );
        assert!(
            out[0].contains("turn.end") && out[1].contains("run.end"),
            "the new records, in order: {out:?}"
        );
    }

    #[test]
    fn the_poller_follows_a_rotation_from_the_new_files_start() {
        // The live file is rotated away between ticks and a new one holds two
        // records before the follow next looks: the tick shows those two from
        // the new file's start — not a duplicate of the last line shown, not a
        // false marker — and the next record appended lands once.
        let dir = tempfile::tempdir().expect("a tempdir");
        let live = dir.path().join("events.jsonl");
        let rendered = |record: &Record| format!("{}\n", serde_json::to_string(record).unwrap());
        let records: Vec<Record> = (1..=5)
            .map(|seq| {
                let kind = match seq {
                    1 | 5 => Kind::RunEnd,
                    _ if seq % 2 == 0 => Kind::TurnStart,
                    _ => Kind::TurnEnd,
                };
                at(seq, seq * 3, kind, json!({}))
            })
            .collect();
        std::fs::write(
            &live,
            format!("{}{}", rendered(&records[0]), rendered(&records[1])),
        )
        .expect("the first file");
        let options = options(None, false);
        let mut follow = Follow {
            dir: dir.path().to_path_buf(),
            records: records[..2].to_vec(),
            shown_bytes: fresh(0, &std::fs::read_to_string(&live).unwrap()).1,
            closed: false,
            root: dir.path().to_path_buf(),
            pending: None,
            gone_for: 0,
            reference: SessionRef::Session(uuid::Uuid::from_u128(1)),
            head: head_of(&live),
        };
        std::fs::rename(&live, dir.path().join("events.0001.jsonl")).expect("rotated");
        std::fs::write(
            &live,
            format!("{}{}", rendered(&records[2]), rendered(&records[3])),
        )
        .expect("the new file");
        let mut out = Vec::new();
        follow.tick(&options, &mut out);
        assert_eq!(
            out.len(),
            2,
            "the new file's two records, nothing else: {out:?}"
        );
        assert!(
            !out.iter().any(|line| line.contains("records dropped")),
            "no false marker across a rotation: {out:?}"
        );
        assert_eq!(
            follow.records.len(),
            4,
            "the records accumulate across files"
        );
        std::fs::write(
            &live,
            format!(
                "{}{}{}",
                rendered(&records[2]),
                rendered(&records[3]),
                rendered(&records[4])
            ),
        )
        .expect("one more");
        out.clear();
        follow.tick(&options, &mut out);
        assert_eq!(out.len(), 1, "the appended record once: {out:?}");
        assert!(out[0].contains("run.end"), "and it is the new one: {out:?}");
    }

    #[test]
    fn a_shorter_live_file_is_judged_from_its_start() {
        let (lines, seen) = fresh(100, "{\"seq\":3}\n");
        assert_eq!(
            lines, "{\"seq\":3}\n",
            "the whole of the shorter file is new"
        );
        assert_eq!(seen, 10, "seen through its end");
        let (lines, seen) = fresh(10, "{\"seq\":3}\n");
        assert_eq!(lines, "", "nothing more at the end");
        assert_eq!(seen, 10, "and nothing marked seen twice");
    }

    #[test]
    fn a_bad_line_during_the_follow_fails_the_tick() {
        // A line the reader refuses mid-follow — a record that will not
        // deserialize, where a torn one is only counted — is not a closed
        // session: the tick says the file cannot be read, naming the path,
        // and the verb fails on it.
        let dir = tempfile::tempdir().expect("a tempdir");
        let path = dir.path().join("events.jsonl");
        let open = at(1, 0, Kind::RunStart, json!({}));
        std::fs::write(
            &path,
            format!("{}\n", serde_json::to_string(&open).unwrap()),
        )
        .expect("written");
        let mut follow = Follow {
            dir: dir.path().to_path_buf(),
            records: vec![open],
            shown_bytes: usize::try_from(std::fs::metadata(&path).unwrap().len()).unwrap_or(0),
            closed: false,
            root: dir.path().to_path_buf(),
            pending: None,
            gone_for: 0,
            reference: SessionRef::Pending("42-7".to_owned()),
            head: head_of(&path),
        };
        let mut text = std::fs::read_to_string(&path).unwrap();
        text.push_str("{\"kind\":\"run.start\",\"seq\":\"two\"}\n");
        std::fs::write(&path, &text).expect("a bad line");
        let options = options(None, false);
        let mut out = Vec::new();
        match follow.tick(&options, &mut out) {
            Tick::Unreadable(cause) => {
                assert!(
                    cause.starts_with(&path.display().to_string()),
                    "names the file: {cause}"
                );
            }
            other => panic!("a failed read is not a closed or open session: {other:?}"),
        }
        assert!(out.is_empty(), "nothing printed of a failed read: {out:?}");
    }

    #[test]
    fn a_reference_resolves_to_found_missing_or_unreadable() {
        // The verb's decision, not the formatter's: an absent session is
        // missing, a present one whose file the reader refuses is unreadable
        // with the reason, and a whole one is found with its records — so an
        // existing session is never said to have no telemetry.
        let dir = tempfile::tempdir().expect("a tempdir");
        let root = dir.path().join("telemetry");
        let id = uuid::Uuid::from_u128(7);
        let reference = SessionRef::Session(id);
        assert!(
            matches!(find(&root, &reference), Located::Missing),
            "no directory: missing"
        );
        let session = root.join(id.to_string());
        std::fs::create_dir_all(&session).expect("the session directory");
        assert!(
            matches!(find(&root, &reference), Located::Missing),
            "a directory without an events file: missing too"
        );
        std::fs::write(
            session.join("events.jsonl"),
            format!(
                "{}\n{{\"kind\":\"run.start\",\"seq\":\"two\"}}\n",
                serde_json::to_string(&at(1, 0, Kind::RunStart, json!({}))).unwrap()
            ),
        )
        .expect("a session with a line the reader refuses");
        match find(&root, &reference) {
            Located::Unreadable(read::ReadError::BadLine { line, .. }) => {
                assert_eq!(line, 2, "the refused line, not a missing session");
            }
            other => panic!("an existing session is never missing: {other:?}"),
        }
        std::fs::write(
            session.join("events.jsonl"),
            format!(
                "{}\n",
                serde_json::to_string(&at(1, 0, Kind::RunStart, json!({}))).unwrap()
            ),
        )
        .expect("a whole session");
        match find(&root, &reference) {
            Located::Found(found, title, outcome) => {
                assert_eq!(found, session, "the session's directory");
                assert!(title.starts_with("session "), "its heading: {title}");
                assert_eq!(outcome.records.len(), 1, "and its records");
            }
            other => panic!("a whole session is found: {other:?}"),
        }
    }

    #[test]
    fn an_unreadable_session_is_said_unreadable_in_the_listing_and_the_verb() {
        // A session whose file the reader refuses is listed with the reason,
        // never as a session of zero records; and the verb's message says it
        // cannot be read, never that there is no telemetry for it.
        let root = Path::new("/root");
        let error = read::ReadError::Io("events.jsonl: refused".to_owned());
        let listed = entry_line(
            "98276523-dbf9-4f9a-be98-4a8e9b8b75c0",
            Err(&error),
            0,
            about().offset,
        );
        assert!(
            listed.ends_with("unreadable: events.jsonl: refused"),
            "the listing names the reason: {listed}"
        );
        assert!(!listed.contains("0 records"), "never a count: {listed}");
        let said = unreadable(&SessionRef::Session(uuid::Uuid::from_u128(1)), root, &error);
        assert!(
            said.starts_with("dch: cannot read the telemetry for session 00000000-0000-0000-0000-000000000001 under /root: events.jsonl: refused"),
            "the verb names the session, the root and the reason: {said}"
        );
        let missing = no_telemetry(&SessionRef::Pending("42-7".to_owned()), root);
        assert!(
            missing.starts_with("dch: no telemetry for session 42-7 under /root"),
            "a missing session is still said missing: {missing}"
        );
    }

    /// A follow over a live file holding `records`, with the whole file
    /// already shown, built the way `run_tail` builds one.
    fn follow_over(dir: &Path, records: &[Record], reference: SessionRef) -> Follow {
        let live = dir.join("events.jsonl");
        let mut text = String::new();
        for record in records {
            text.push_str(&serde_json::to_string(record).expect("serializes"));
            text.push('\n');
        }
        std::fs::write(&live, &text).expect("the live file");
        Follow {
            dir: dir.to_path_buf(),
            records: records.to_vec(),
            shown_bytes: fresh(0, &text).1,
            closed: false,
            root: dir.to_path_buf(),
            pending: None,
            gone_for: 0,
            reference,
            head: head_of(&live),
        }
    }

    #[test]
    fn a_tick_inside_the_rotation_window_waits_for_the_live_file() {
        // The sink renames the live file to a part and only then recreates
        // the live one. A tick in between sees the part as the newest file;
        // it is not the live file, and reading it as one would re-print the
        // whole of it. The tick waits, and the next one reads what replaced
        // it from its start.
        let dir = tempfile::tempdir().expect("a tempdir");
        let first = at(1, 0, Kind::RunStart, json!({}));
        let second = at(2, 5, Kind::TurnEnd, json!({}));
        let mut follow = follow_over(
            dir.path(),
            &[first, second],
            SessionRef::Pending("7-1".to_owned()),
        );
        let live = dir.path().join("events.jsonl");
        std::fs::rename(&live, dir.path().join("events.0001.jsonl"))
            .expect("rotated, not yet recreated");
        let options = options(None, false);
        let mut out = Vec::new();
        assert_eq!(
            follow.tick(&options, &mut out),
            Tick::Open,
            "a part is no live file: wait"
        );
        assert!(out.is_empty(), "nothing re-printed of the part: {out:?}");
        assert_eq!(follow.records.len(), 2, "and nothing read twice");
        let third = at(3, 9, Kind::RunEnd, json!({}));
        std::fs::write(
            &live,
            format!("{}\n", serde_json::to_string(&third).unwrap()),
        )
        .expect("recreated");
        follow.tick(&options, &mut out);
        assert_eq!(out.len(), 1, "the new live file from its start: {out:?}");
        assert!(out[0].contains("run.end"), "and only its record: {out:?}");
    }

    #[test]
    fn the_records_written_before_a_rotation_are_not_lost() {
        // Records land in the live file after the last tick; the writer then
        // rotates — the live file becomes the newest part — and goes on in a
        // fresh live one. The next tick reads what the old file gained
        // before it switches, so the tail shows every record once.
        let dir = tempfile::tempdir().expect("a tempdir");
        let records: Vec<Record> = (1..=5)
            .map(|seq| {
                let kind = match seq {
                    1 => Kind::RunStart,
                    5 => Kind::RunEnd,
                    _ if seq % 2 == 0 => Kind::TurnStart,
                    _ => Kind::TurnEnd,
                };
                at(seq, seq * 3, kind, json!({}))
            })
            .collect();
        let mut follow = follow_over(
            dir.path(),
            &records[..2],
            SessionRef::Session(uuid::Uuid::from_u128(3)),
        );
        let live = dir.path().join("events.jsonl");
        let rendered = |record: &Record| format!("{}\n", serde_json::to_string(record).unwrap());
        let mut text = rendered(&records[0]);
        text.push_str(&rendered(&records[1]));
        text.push_str(&rendered(&records[2]));
        text.push_str(&rendered(&records[3]));
        std::fs::write(&live, &text).expect("two more in the old live file");
        std::fs::rename(&live, dir.path().join("events.0001.jsonl")).expect("rotated");
        std::fs::write(&live, rendered(&records[4])).expect("the new live file");
        let options = options(None, false);
        let mut out = Vec::new();
        follow.tick(&options, &mut out);
        let expected = timeline_lines(&records, &options, 2);
        assert_eq!(
            out, expected,
            "the old file's gain, then the new file's record, each once"
        );
        assert_eq!(follow.records.len(), 5, "every record arrived");
    }

    #[test]
    fn an_adoption_into_an_already_closed_session_ends_the_follow() {
        // The run that adopted the staged session finishes before the tail's
        // next tick: the adopted file already holds the close. The follow
        // re-attaches, prints what the file gained, and ends — it does not
        // wait for a close that has already been written.
        let dir = tempfile::tempdir().expect("a tempdir");
        let root = dir.path().join("telemetry");
        let name = "90904-1764294612345";
        let staged = root.join("pending").join(name);
        std::fs::create_dir_all(&staged).expect("the staging directory");
        let first = at(1, 0, Kind::SessionOpen, json!({ "mode": "tui" }));
        let run = at(
            2,
            5,
            Kind::RunEnd,
            json!({ "success": true, "total_turns": 1, "duration_ms": 4 }),
        );
        let close = at(
            3,
            9,
            Kind::SessionClose,
            json!({ "exit": "normal", "queued": 3, "dropped": 0, "sink_errors": 0, "elapsed_ms": 9 }),
        );
        std::fs::write(
            staged.join("events.jsonl"),
            format!("{}\n", serde_json::to_string(&first).unwrap()),
        )
        .expect("staged");
        let mut follow = Follow {
            dir: staged.clone(),
            records: vec![first.clone()],
            shown_bytes: fresh(
                0,
                &std::fs::read_to_string(staged.join("events.jsonl")).unwrap(),
            )
            .1,
            closed: false,
            root: root.clone(),
            pending: Some(name.to_owned()),
            gone_for: 0,
            reference: SessionRef::Pending(name.to_owned()),
            head: head_of(&staged.join("events.jsonl")),
        };
        let id = uuid::Uuid::from_u128(7);
        let session = root.join(id.to_string());
        std::fs::create_dir_all(&session).expect("the session directory");
        std::fs::write(
            session.join("events.jsonl"),
            format!(
                "{}\n{}\n{}\n",
                serde_json::to_string(&first).unwrap(),
                serde_json::to_string(&run).unwrap(),
                serde_json::to_string(&close).unwrap()
            ),
        )
        .expect("adopted and closed");
        std::fs::remove_dir_all(&staged).expect("the staging directory is gone");
        let options = options(None, false);
        let mut out = Vec::new();
        assert_eq!(
            follow.tick(&options, &mut out),
            Tick::Closed,
            "the adopted file's close ends the follow"
        );
        assert_eq!(
            out.len(),
            3,
            "the adoption, the run's end, the close: {out:?}"
        );
        assert!(
            out[2].contains("session.close"),
            "the close was printed, not skipped: {out:?}"
        );
    }

    #[test]
    fn a_session_by_id_whose_directory_vanishes_is_lost_after_a_patience() {
        // Another process's retention reclaims the session's directory while
        // it is followed. The follow gives the file the same patience a
        // pending session gets, then ends naming the reference — it does not
        // poll an empty directory for ever.
        let dir = tempfile::tempdir().expect("a tempdir");
        let open = at(1, 0, Kind::RunStart, json!({}));
        let id = uuid::Uuid::from_u128(11);
        let mut follow = follow_over(dir.path(), &[open], SessionRef::Session(id));
        std::fs::remove_file(dir.path().join("events.jsonl")).expect("the live file reclaimed");
        let options = options(None, false);
        let mut out = Vec::new();
        for _ in 0..ADOPTION_PATIENCE.saturating_sub(1) {
            assert_eq!(
                follow.tick(&options, &mut out),
                Tick::Open,
                "patience while a transient absence may pass"
            );
        }
        assert_eq!(
            follow.tick(&options, &mut out),
            Tick::Lost(SessionRef::Session(id)),
            "then lost, naming the session"
        );
    }

    #[test]
    fn an_unreadable_live_file_fails_the_tick_naming_the_file() {
        // A live file the process cannot read is neither an open session nor
        // a closed one: the tick says the file cannot be read, with its path.
        let dir = tempfile::tempdir().expect("a tempdir");
        let open = at(1, 0, Kind::RunStart, json!({}));
        let mut follow = follow_over(
            dir.path(),
            &[open],
            SessionRef::Session(uuid::Uuid::from_u128(1)),
        );
        let live = dir.path().join("events.jsonl");
        std::fs::remove_file(&live).expect("the file goes");
        std::fs::create_dir(&live)
            .expect("and a directory takes its name, which cannot be read as text");
        let options = options(None, false);
        let mut out = Vec::new();
        match follow.tick(&options, &mut out) {
            Tick::Unreadable(cause) => {
                assert!(
                    cause.starts_with(&live.display().to_string()),
                    "names the file: {cause}"
                );
            }
            other => panic!("an unreadable live file is not an open or closed session: {other:?}"),
        }
    }

    #[test]
    fn an_adoption_past_an_unknown_kind_line_shows_the_next_record_once() {
        // The resumed session's file holds a line of a kind this reader does
        // not know between the staged records. The offset after the adoption
        // counts records as the reader does, so the next record appended is
        // shown once — not twice for the unknown line's sake, and never
        // skipped.
        let dir = tempfile::tempdir().expect("a tempdir");
        let root = dir.path().join("telemetry");
        let name = "90904-1764294612345";
        let staged = root.join("pending").join(name);
        std::fs::create_dir_all(&staged).expect("the staging directory");
        let first = at(1, 0, Kind::SessionOpen, json!({ "mode": "tui" }));
        let second = at(2, 5, Kind::RunStart, json!({}));
        std::fs::write(
            staged.join("events.jsonl"),
            format!(
                "{}\n{}\n",
                serde_json::to_string(&first).unwrap(),
                serde_json::to_string(&second).unwrap()
            ),
        )
        .expect("staged");
        let mut follow = Follow {
            dir: staged.clone(),
            records: vec![first.clone(), second.clone()],
            shown_bytes: fresh(
                0,
                &std::fs::read_to_string(staged.join("events.jsonl")).unwrap(),
            )
            .1,
            closed: false,
            root: root.clone(),
            pending: Some(name.to_owned()),
            gone_for: 0,
            reference: SessionRef::Pending(name.to_owned()),
            head: head_of(&staged.join("events.jsonl")),
        };
        let id = uuid::Uuid::from_u128(7);
        let session = root.join(id.to_string());
        std::fs::create_dir_all(&session).expect("the session directory");
        let third = at(3, 9, Kind::TurnStart, json!({ "turn": 1 }));
        std::fs::write(
            session.join("events.jsonl"),
            format!(
                "{}\n{}\n{{\"kind\":\"some.future.kind\",\"seq\":0}}\n{}\n",
                serde_json::to_string(&first).unwrap(),
                serde_json::to_string(&second).unwrap(),
                serde_json::to_string(&third).unwrap()
            ),
        )
        .expect("adopted, with a line this reader does not know");
        std::fs::remove_dir_all(&staged).expect("the staging directory is gone");
        let options = options(None, false);
        let mut out = Vec::new();
        follow.tick(&options, &mut out);
        assert_eq!(
            follow.records.len(),
            3,
            "the two staged and the one after; the unknown line is no record: {out:?}"
        );
        assert_eq!(
            out.len(),
            2,
            "the adoption, then the record after the staged ones: {out:?}"
        );
        let fourth = at(4, 12, Kind::TurnEnd, json!({ "turn": 1 }));
        let mut text = std::fs::read_to_string(session.join("events.jsonl")).unwrap();
        text.push_str(&serde_json::to_string(&fourth).unwrap());
        text.push('\n');
        std::fs::write(session.join("events.jsonl"), &text).expect("one more");
        out.clear();
        follow.tick(&options, &mut out);
        assert_eq!(
            out.len(),
            1,
            "the appended record once — no re-print across the unknown line: {out:?}"
        );
        assert!(
            out[0].contains("turn.end"),
            "and it is the appended one: {out:?}"
        );
    }

    #[test]
    fn a_kind_without_a_table_row_leaves_a_float_out_of_its_line() {
        // The table's kinds leave a float out rather than round it; the
        // default line — a kind this build does not know yet — does the
        // same, so a `59.9` never reads as `0`.
        let line = default_line(&json!({ "fps": 59.9, "turns": 3, "ok": true, "note": "text" }));
        assert_eq!(
            line, "ok true  turns 3",
            "whole numbers and booleans, never a float or a string"
        );
    }

    #[test]
    fn thousands_duration_and_size_speak_their_units() {
        assert_eq!(thousands(0), "0", "nothing needs no separator");
        assert_eq!(thousands(4_112), "4,112", "one group");
        assert_eq!(thousands(1_234_567_890), "1,234,567,890", "every group");
        assert_eq!(duration(65), "65 ms", "under a second");
        assert_eq!(duration(860), "860 ms", "still under a second");
        assert_eq!(duration(12_345), "12.34 s", "seconds to two places");
        assert_eq!(size(512), "512 B", "bytes");
        assert_eq!(size(1_200), "1.2 KB", "kilobytes");
        assert_eq!(size(1_800_000), "1.7 MB", "megabytes");
        assert_eq!(
            percentile(&[10, 30, 100, 500], 50),
            30,
            "the median of four"
        );
        assert_eq!(percentile(&[], 50), 0, "nothing to measure");
        assert_eq!(
            size(1_047_528),
            "1023.0 KB",
            "a tenth rounded up to ten carries into the whole"
        );
        assert_eq!(size(1_047_500), "1022.9 KB", "and one byte less does not");
        assert_eq!(
            size(1_048_575),
            "1.0 MB",
            "a carry that fills the kilobyte moves into the megabyte"
        );
    }

    #[test]
    fn show_stats_prints_the_frame_block() {
        // Three seconds of drawing a second apart, then one idle second
        // three hundred seconds long, the file opening a second before the
        // first frame: 303.0 s of drawing at 0.3 draws/s, the worst draw and
        // the worst cycle and input p95 over every record — the idle second
        // counted at its length, not as one. And each terminal record's own
        // row in the timeline.
        let records = vec![
            at(1, 0, Kind::SessionOpen, json!({})),
            at(
                2,
                1_000,
                Kind::TuiFrame,
                json!({ "draws": 60, "worst_draw_ms": 41, "cycle_p95_ms": 18, "input_p95_ms": 12 }),
            ),
            at(
                3,
                2_000,
                Kind::TuiFrame,
                json!({ "draws": 30, "worst_draw_ms": 9, "cycle_p95_ms": 20, "input_p95_ms": 7 }),
            ),
            at(
                4,
                3_000,
                Kind::TuiFrame,
                json!({ "draws": 0, "worst_draw_ms": 0, "cycle_p95_ms": 4 }),
            ),
            at(
                5,
                303_000,
                Kind::TuiFrame,
                json!({ "draws": 10, "worst_draw_ms": 3, "cycle_p95_ms": 3 }),
            ),
        ];
        let lines = stats_lines(&records);
        let frame_line = "frames    4 records  303.0 s of drawing  mean 0.3 draws/s  worst 41 ms  cycle p95 20 ms  input p95 12 ms";
        assert!(
            lines.iter().any(|line| line == frame_line),
            "the frame block, every figure over the file: {lines:?}"
        );
        assert_eq!(
            summary(&records[1]),
            "60 draws  worst 41 ms  cycle p95 18 ms  input p95 12 ms"
        );
        assert_eq!(
            summary(&records[4]),
            "10 draws  worst 3 ms  cycle p95 3 ms",
            "no input figure for a second without it"
        );
        assert_eq!(
            summary(&at(
                6,
                0,
                Kind::TuiDraw,
                json!({ "took_ms": 12, "cause": "stream" })
            )),
            "12 ms  stream"
        );
        assert_eq!(
            summary(&at(
                7,
                0,
                Kind::TuiBake,
                json!({ "duration_ms": 8, "rows": 2000, "cause": "theme" })
            )),
            "8 ms  2,000 rows  theme"
        );
        assert_eq!(
            summary(&at(
                8,
                0,
                Kind::TuiResize,
                json!({ "cols": 120, "rows": 40 })
            )),
            "120×40"
        );
        assert_eq!(
            summary(&at(
                9,
                0,
                Kind::MetricsSnapshot,
                json!({ "dch": { "series": [{}, {}, {}] }, "telemetry": { "records": 40, "dropped": 1 } })
            )),
            "3 series  records 40  dropped 1"
        );
        let without_input = vec![
            at(
                1,
                0,
                Kind::TuiFrame,
                json!({ "draws": 5, "worst_draw_ms": 2, "cycle_p95_ms": 1 }),
            ),
            at(
                2,
                1_000,
                Kind::TuiFrame,
                json!({ "draws": 5, "worst_draw_ms": 2, "cycle_p95_ms": 1 }),
            ),
        ];
        assert_eq!(
            frames_block(&without_input),
            vec![
                "frames    2 records  1.0 s of drawing  mean 10.0 draws/s  worst 2 ms  cycle p95 1 ms"
                    .to_owned()
            ],
            "no input clause when no record carries one, and the second between two frames"
        );
    }

    #[test]
    fn a_capped_notice_is_no_sink_error_in_the_totals() {
        // The recorder's distinction kept in the one line an operator reads
        // for sink health: a session that hit its byte cap is not a broken
        // sink, so its `capped` notice leaves `sink errors` at zero while
        // the cap counts among the drops; a `failed` or `disabled` notice
        // is an error, each counted once.
        let capped = at(
            1,
            0,
            Kind::TelemetrySink,
            json!({ "sink": "file", "event": "capped", "error": "cap" }),
        );
        let line = &stats_lines(std::slice::from_ref(&capped))
            .into_iter()
            .find(|line| line.starts_with("telemetry  "))
            .expect("the telemetry line");
        assert!(
            line.contains("sink errors 0"),
            "a capped session is no sink error: {line}"
        );
        let failed = at(
            2,
            0,
            Kind::TelemetrySink,
            json!({ "sink": "http", "event": "failed", "error": "disk" }),
        );
        let disabled = at(
            3,
            0,
            Kind::TelemetrySink,
            json!({ "sink": "otlp", "event": "disabled", "error": "403" }),
        );
        let line = &stats_lines(&[capped, failed, disabled])
            .into_iter()
            .find(|line| line.starts_with("telemetry  "))
            .expect("the telemetry line");
        assert!(
            line.contains("sink errors 2"),
            "the failures alone are counted: {line}"
        );
    }

    #[test]
    fn two_rotations_between_ticks_lose_no_record() {
        // Between two ticks the writer appends to the live file, rotates it
        // into a part, fills a second live file, rotates that too, and goes
        // on in a third: the tick reads every part — the first from the
        // offset the follow had on it, the second from its start — and then
        // the new live file, so each record prints once. Reading the newest
        // part alone lost the first part's gain, silently.
        let dir = tempfile::tempdir().expect("a tempdir");
        let records: Vec<Record> = (1..=6)
            .map(|seq| {
                let kind = match seq {
                    1 => Kind::RunStart,
                    6 => Kind::RunEnd,
                    _ if seq % 2 == 0 => Kind::TurnStart,
                    _ => Kind::TurnEnd,
                };
                at(seq, seq * 3, kind, json!({}))
            })
            .collect();
        let mut follow = follow_over(
            dir.path(),
            &records[..2],
            SessionRef::Session(uuid::Uuid::from_u128(5)),
        );
        let live = dir.path().join("events.jsonl");
        let rendered = |record: &Record| format!("{}\n", serde_json::to_string(record).unwrap());
        let mut text = rendered(&records[0]);
        text.push_str(&rendered(&records[1]));
        text.push_str(&rendered(&records[2]));
        std::fs::write(&live, &text).expect("one more in the first file");
        std::fs::rename(&live, dir.path().join("events.0001.jsonl")).expect("rotated once");
        std::fs::write(
            &live,
            format!("{}{}", rendered(&records[3]), rendered(&records[4])),
        )
        .expect("the second file");
        std::fs::rename(&live, dir.path().join("events.0002.jsonl")).expect("rotated twice");
        std::fs::write(&live, rendered(&records[5])).expect("the third file");
        let options = options(None, false);
        let mut out = Vec::new();
        assert_eq!(
            follow.tick(&options, &mut out),
            Tick::Open,
            "the session is open across two rotations: {out:?}"
        );
        assert_eq!(
            out,
            timeline_lines(&records, &options, 2),
            "the first part's gain, the second part whole, the third file's record"
        );
        assert_eq!(follow.records.len(), 6, "every record arrived");
    }

    #[test]
    fn a_bad_line_in_a_rotated_part_fails_the_tick_naming_the_part() {
        // A part with a line the reader refuses — a record that will not
        // deserialize — fails the tick naming the part, as the same line in
        // the live file does; read silently, the tick went on and the
        // records after the bad line in that part were never shown.
        let dir = tempfile::tempdir().expect("a tempdir");
        let first = at(1, 0, Kind::RunStart, json!({}));
        let second = at(2, 5, Kind::TurnEnd, json!({}));
        let mut follow = follow_over(
            dir.path(),
            &[first, second],
            SessionRef::Session(uuid::Uuid::from_u128(6)),
        );
        let live = dir.path().join("events.jsonl");
        let part = dir.path().join("events.0001.jsonl");
        let mut text = std::fs::read_to_string(&live).expect("the live file");
        text.push_str("{\"kind\":\"run.start\",\"seq\":\"two\"}\n");
        text.push_str(&serde_json::to_string(&at(3, 9, Kind::TurnEnd, json!({}))).unwrap());
        text.push('\n');
        std::fs::write(&live, &text).expect("a bad line, then a record");
        std::fs::rename(&live, &part).expect("rotated");
        std::fs::write(&live, "").expect("an empty new live file");
        let options = options(None, false);
        let mut out = Vec::new();
        match follow.tick(&options, &mut out) {
            Tick::Unreadable(cause) => {
                assert!(
                    cause.contains("events.0001.jsonl"),
                    "names the part: {cause}"
                );
            }
            other => panic!("the part's bad line fails the tick, not {other:?}"),
        }
    }

    #[test]
    fn a_torn_multibyte_tail_does_not_fail_the_tick() {
        // The writer is caught mid-character: the live file ends inside a
        // multibyte sequence. Read as text, the whole read failed and the
        // follow ended unreadable; read as bytes through the last newline,
        // the complete records print and the fragment waits for the rest.
        let dir = tempfile::tempdir().expect("a tempdir");
        let first = at(1, 0, Kind::RunStart, json!({}));
        let mut follow = follow_over(
            dir.path(),
            &[first],
            SessionRef::Session(uuid::Uuid::from_u128(7)),
        );
        let live = dir.path().join("events.jsonl");
        let mut bytes = std::fs::read(&live).expect("the live file");
        bytes.extend_from_slice(
            format!(
                "{}\n",
                serde_json::to_string(&at(2, 5, Kind::TurnEnd, json!({}))).unwrap()
            )
            .as_bytes(),
        );
        bytes.extend_from_slice(b"{\"kind\":\"turn.start\",\"turn\":\"\xe2\x9c");
        std::fs::write(&live, &bytes).expect("a record, then a cut character");
        let options = options(None, false);
        let mut out = Vec::new();
        assert_eq!(follow.tick(&options, &mut out), Tick::Open, "{out:?}");
        assert_eq!(
            out.len(),
            1,
            "the complete record, not the fragment: {out:?}"
        );
        assert!(
            out[0].contains("turn.end"),
            "the completed record is the turn's end: {out:?}"
        );
        assert_eq!(
            follow.records.len(),
            2,
            "the fragment is not counted as a record"
        );
    }

    #[test]
    fn a_resumed_session_is_followed_past_its_first_process_close() {
        // A resumed file: the first process closed, the second opened and
        // writes on. Any close at all ended the follow, one tick into the
        // second process; a close nothing has reopened is the only one that
        // does.
        let dir = tempfile::tempdir().expect("a tempdir");
        let open = at(1, 0, Kind::SessionOpen, json!({ "mode": "headless" }));
        let close = at(2, 4, Kind::SessionClose, json!({ "exit": "normal" }));
        let reopened = at(
            1,
            0,
            Kind::SessionOpen,
            json!({ "mode": "headless", "resumed": "x" }),
        );
        let turn = at(2, 6, Kind::TurnEnd, json!({}));
        let mut follow = follow_over(
            dir.path(),
            &[open, close, reopened],
            SessionRef::Session(uuid::Uuid::from_u128(8)),
        );
        follow.closed = ends_closed(&follow.records);
        assert!(!follow.closed, "the reopen stands over the close");
        let live = dir.path().join("events.jsonl");
        let mut text = std::fs::read_to_string(&live).expect("the live file");
        text.push_str(&serde_json::to_string(&turn).unwrap());
        text.push('\n');
        std::fs::write(&live, &text).expect("the second process writes on");
        let options = options(None, false);
        let mut out = Vec::new();
        assert_eq!(follow.tick(&options, &mut out), Tick::Open, "{out:?}");
        assert_eq!(out.len(), 1, "the second process's record prints: {out:?}");
        let final_close = at(3, 9, Kind::SessionClose, json!({ "exit": "normal" }));
        text.push_str(&serde_json::to_string(&final_close).unwrap());
        text.push('\n');
        std::fs::write(&live, &text).expect("closed for good");
        out.clear();
        assert_eq!(
            follow.tick(&options, &mut out),
            Tick::Closed,
            "the last close ends the follow"
        );
        assert_eq!(out.len(), 1, "{out:?}");
    }

    #[test]
    fn the_tail_starts_through_the_pages_last_record() {
        // The page shows two records; a third completes before the follow's
        // first read. The offset runs through the page's last record, not to
        // the live file's end, so the first tick prints the third — read to
        // the end, it was never shown.
        let dir = tempfile::tempdir().expect("a tempdir");
        let records = [
            at(1, 0, Kind::RunStart, json!({})),
            at(2, 3, Kind::TurnEnd, json!({})),
            at(3, 6, Kind::RunEnd, json!({})),
        ];
        let live = dir.path().join("events.jsonl");
        let mut text = String::new();
        for record in &records {
            text.push_str(&serde_json::to_string(record).unwrap());
            text.push('\n');
        }
        std::fs::write(&live, &text).expect("three records on disk");
        let mut follow = follow_from_page(
            dir.path().to_path_buf(),
            records[..2].to_vec(),
            SessionRef::Session(uuid::Uuid::from_u128(9)),
            dir.path(),
        );
        assert_eq!(
            follow.shown_bytes,
            text.find(&serde_json::to_string(&records[2]).unwrap())
                .unwrap(),
            "the offset stands after the page's last record"
        );
        let options = options(None, false);
        let mut out = Vec::new();
        assert_eq!(
            follow.tick(&options, &mut out),
            Tick::Open,
            "the session is open across the rotations: {out:?}"
        );
        assert_eq!(out.len(), 1, "the record completed after the page: {out:?}");
        assert!(
            out[0].contains("run.end"),
            "the completed record is the run's end: {out:?}"
        );
    }

    #[test]
    fn a_session_directory_that_cannot_be_listed_is_unreadable_not_missing() {
        // The session's directory stands but cannot be listed — here a
        // regular file where the directory should be, which no privilege
        // reads as one. The operator is told it cannot be read, not sent
        // looking for a session that does not exist; a directory that is
        // not there at all is still missing.
        let root = tempfile::tempdir().expect("a tempdir");
        let id = uuid::Uuid::from_u128(11);
        std::fs::write(root.path().join(id.to_string()), b"not a directory")
            .expect("a file where the directory should be");
        match find(root.path(), &SessionRef::Session(id)) {
            Located::Unreadable(reason) => {
                let spelled = reason.to_string();
                assert!(!spelled.is_empty(), "the listing's reason: {spelled}");
            }
            other => panic!("unreadable, not {other:?}"),
        }
        let absent = uuid::Uuid::from_u128(12);
        assert!(
            matches!(
                find(root.path(), &SessionRef::Session(absent)),
                Located::Missing
            ),
            "a directory that is not there is missing"
        );
    }

    #[test]
    fn the_list_shows_its_count_and_hides_the_rest() {
        assert_eq!(list_window(5, ListCount::All), (5, 0), "all of them");
        assert_eq!(
            list_window(5, ListCount::Count(3)),
            (3, 2),
            "three shown, two hidden"
        );
        assert_eq!(
            list_window(2, ListCount::Count(10)),
            (2, 0),
            "a count past the end hides nothing"
        );
        assert_eq!(list_window(0, ListCount::Count(3)), (0, 0), "an empty root");
    }
}
