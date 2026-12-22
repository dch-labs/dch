//! The `tracing` layer that lifts events and spans into records.
//!
//! Emitters speak `tracing`, and [`RelayLayer`] is the ear: a layer the binary
//! installs beside the log layer, admitted by target and level, turning
//! each admitted event into one record and each admitted span into an
//! open-and-close pair with the fields recorded inside it — save a carrier
//! span, whose fields ride the event it was opened around.

use std::fmt::Debug;
use std::time::Instant;

use serde_json::{Map, Value, json};
use tracing::field::{Field, Visit};
use tracing::span::{Attributes, Id, Record};
use tracing::{Event, Level, Metadata, Subscriber, subscriber::Interest};
use tracing_subscriber::layer::{Context, Layer};
use tracing_subscriber::registry::LookupSpan;

use crate::config::{Capture, ContentPolicy, Detail};
use crate::handle::TelemetryHandle;
use crate::record::{Kind, Parts, stand_in};

/// The target prefixes the relay admits.
///
/// Everything dch emits rides `dch::`, and the engine's own spans and
/// forensics ride loopctl's targets; `loopctl::metrics` is deliberately
/// absent, since the metrics layer owns it. `dch::telemetry` is among them,
/// so a skipped sink's kind-tagged record reaches the run's own file; the
/// recorder's and the sinks' per-write fault logs ride `dch_telemetry::…`
/// targets instead, which no entry admits — a relayed record of a failing
/// write would be the next failing write.
const ADMITTED_TARGETS: [&str; 7] = [
    "dch::",
    "dch_loop::",
    "dch_tools::",
    "dch_tui::",
    "loopctl::engine",
    "loopctl::provider::forensics",
    "loopctl::compact",
];

/// The target whose events are the loop's todo reminder.
///
/// The reminder's events carry no `kind` field; the relay lifts the whole
/// target into `todo.nudge` records — the message and the `undone` count
/// as the loop emits them — because the messages are fixed phrases, not
/// content.
const TODO_NUDGE_TARGET: &str = "dch_loop::todo_nudge";

/// The target whose events are the provider's forensic record.
///
/// loopctl's provider emits its request id and rate-limit state here at
/// `DEBUG`; the relay lifts the whole target into `model.wire` records
/// because those events carry no `kind` field of their own.
const FORENSICS_TARGET: &str = "loopctl::provider::forensics";

/// The target whose spans carry an event's content.
///
/// `dch::model` is the request shape's target, an event a `DEBUG` log
/// prints with its every field; the prompt that record is gated on rides
/// a span opened around the event instead, since a log layer formats
/// events and never a span's fields. Such a span is no place and no record:
/// the relay writes none for it and names it in no path, and folds its
/// fields, behind the prompt gate, into the record of the event it carries.
const CARRIER_TARGET: &str = "dch::model";

/// The fields that hold the operator's words to the model.
///
/// Dropped unless the policy captures [`Capture::Prompts`]; the emitters
/// cannot ask the policy themselves, so the relay asks for them.
const PROMPT_FIELDS: [&str; 2] = ["system_prompt", "query"];

/// What the relay keeps about a span between its open and its close.
///
/// Held in the span's registry extensions: the name and target for the
/// two records, the fields as last recorded, and the reading the close
/// measures its duration from.
#[derive(Debug)]
struct SpanState {
    /// The span's name, as `tracing` spells it.
    ///
    /// What both of the span's records carry under `name`, and what a
    /// reader's span path is joined from.
    name: &'static str,

    /// The span's target.
    ///
    /// The module path, or the override the emitter gave, written on the
    /// record as the emitter to blame.
    target: &'static str,

    /// The fields as last recorded.
    ///
    /// Filled at the opening and folded at every `record` after it, behind
    /// the prompt gate; the close writes them as they stand.
    fields: Map<String, Value>,

    /// When the span opened, for the close's duration.
    ///
    /// A monotonic reading taken at `on_new_span`; the close measures its
    /// `duration_ms` from it.
    started: Instant,
}

/// The `tracing` layer that turns admitted events and spans into records
/// through a [`TelemetryHandle`].
///
/// Built by the binary once the configuration is known and installed with
/// the handle the recorder gave it; the policy is read once here, since
/// a recorder's policy does not change under it. A disabled handle makes
/// the layer inert at the event: its `admits` answers no for every
/// target, so no field is ever formatted for it — `enabled` only lets the
/// stack go on, and the callsite is still answered `sometimes`, as
/// [`Layer::register_callsite`] explains.
pub struct RelayLayer {
    /// The handle every lifted record goes through.
    ///
    /// A clone, held for the layer's life; a disabled handle admits nothing.
    handle: TelemetryHandle,

    /// The policy read once at construction.
    ///
    /// A copy of the handle's: a recorder's policy does not change under the
    /// layer, so the field gates read it without asking the handle per event.
    policy: ContentPolicy,
}

impl RelayLayer {
    /// The layer over `handle`, reading its policy once.
    ///
    /// A recorder's policy does not change under it, so the layer holds
    /// the copy it read at construction and no event pays for a second
    /// read; a disabled handle yields a layer that admits nothing.
    #[must_use]
    pub fn new(handle: TelemetryHandle) -> Self {
        let policy = handle.policy();
        Self { handle, policy }
    }

    /// Whether an event or span at this metadata becomes a record.
    ///
    /// The two rules every admission runs: the target is one the relay
    /// admits, and the level is at or below the detail's ceiling. A live
    /// handle is the precondition for both.
    fn admits(&self, metadata: &Metadata<'_>) -> bool {
        self.handle.is_on()
            && target_admitted(metadata.target())
            && level_admitted(self.policy.detail, *metadata.level())
    }

    /// Offer one record, after the policy's own check on its kind.
    ///
    /// The kind's floor and content class are the recorder's decision; the
    /// check runs on the already-built `data`, so a refused kind allocates
    /// nothing further. The span path goes into the envelope's `span`,
    /// the one place a reader looks for it on every relayed kind.
    fn offer(&self, kind: Kind, data: Value, span: Option<&str>) {
        if !self.handle.records(kind) {
            return;
        }
        let _taken = self.handle.record(Parts {
            kind,
            turn: None,
            call_id: None,
            span,
            data,
        });
    }

    /// The record an admitted event becomes: its kind, and `data` shaped
    /// by that kind, with the enclosing span path beside them.
    ///
    /// A `kind` field the catalog knows names the record, and the field is
    /// consumed into the envelope; one it does not know stays among the
    /// fields, so a misspelling is visible in the record it becomes — the
    /// `trace.event` every other event takes, carrying its level, target
    /// and message. A forensics event becomes `model.wire`. The span path
    /// travels in the envelope for every shape, and in `data` for
    /// `trace.event` alone, whose shape names it. A kind's gated field meets
    /// its class here too — a tool call's `input` without `tool_io` leaves
    /// its bytes and hash in place — since the kind is known only once the
    /// fields have been read. A carrier span around the event, on the
    /// event's own target, adds its fields to the record as the event's
    /// own — gated when the span recorded them.
    fn lift<S: Subscriber + for<'lookup> LookupSpan<'lookup>>(
        &self,
        event: &Event<'_>,
        ctx: &Context<'_, S>,
    ) -> (Kind, Value, String) {
        let mut fields = Map::new();
        event.record(&mut Fields {
            fields: &mut fields,
            policy: &self.policy,
        });
        let metadata = event.metadata();
        let carried = ctx
            .event_scope(event)
            .and_then(|mut scope| scope.next())
            .filter(|span| carries(span.metadata().target()))
            .and_then(|span| {
                span.extensions()
                    .get::<SpanState>()
                    .map(|state| state.fields.clone())
            })
            .filter(|_| carries(metadata.target()));
        fields.extend(carried.unwrap_or_default());
        let named = fields
            .get("kind")
            .and_then(|kind| kind.as_str())
            .and_then(Kind::from_name);
        if let Some(kind) = named {
            fields.remove("kind");
            if let Some((field, class)) = gated_field(kind)
                && !self.policy.captures(class)
                && let Some(value) = fields.remove(field)
            {
                stand_in(&mut fields, field, &value);
            }
        }
        let span = span_path(ctx, event);
        match named {
            Some(kind) => (kind, Value::Object(fields), span),
            None if metadata.target().starts_with(FORENSICS_TARGET) => {
                (Kind::ModelWire, Value::Object(fields), span)
            }
            None if metadata.target().starts_with(TODO_NUDGE_TARGET) => {
                (Kind::TodoNudge, Value::Object(fields), span)
            }
            None => (Kind::TraceEvent, trace_event(metadata, fields, &span), span),
        }
    }

    /// The `trace.span` record for one phase of a span's life.
    ///
    /// `open` carries the name, the target and the fields the span was
    /// created with; `close` carries the fields as last recorded and the
    /// duration the span's own reading measures. The envelope's span is
    /// the chain of spans around the one being written, so a reader can
    /// place `agent.turn` inside `agent.run`.
    fn span_record(&self, phase: &str, state: &SpanState, duration_ms: Option<u64>, parents: &str) {
        let mut data = Map::new();
        data.insert("phase".to_string(), Value::String(phase.to_string()));
        data.insert("name".to_string(), Value::String(state.name.to_string()));
        data.insert(
            "target".to_string(),
            Value::String(state.target.to_string()),
        );
        if let Some(duration_ms) = duration_ms {
            data.insert("duration_ms".to_string(), json!(duration_ms));
        }
        data.insert("fields".to_string(), Value::Object(state.fields.clone()));
        self.offer(
            Kind::TraceSpan,
            Value::Object(data),
            (!parents.is_empty()).then_some(parents),
        );
    }
}

impl<S: Subscriber + for<'lookup> LookupSpan<'lookup>> Layer<S> for RelayLayer {
    /// Answer whether a callsite may ever be recorded: always `sometimes`.
    ///
    /// The interest a callsite is given is cached for the whole process, and
    /// `never` would silence it for every other subscriber the process
    /// holds — a test binary's thread-local capture beside a registry with
    /// this layer, for one. So the layer never says `never`: every event asks
    /// [`Self::on_event`], the same two rules read once more, and an
    /// unadmitted one is dropped there before any field is formatted.
    fn register_callsite(&self, _metadata: &'static Metadata<'static>) -> Interest {
        Interest::sometimes()
    }

    /// Whether an event is enabled for the stack this layer sits in:
    /// always.
    ///
    /// A layered subscriber asks its outer layers first and switches an
    /// event off for all of them when one answers `false` here. A refusal
    /// from this layer would silence every layer above it for every target
    /// it does not admit — loopctl's metrics layer, which listens to
    /// `loopctl::metrics` alone, lost its own events that way. Admission is
    /// settled in [`Self::on_event`], the two rules read at the event,
    /// before any field is formatted; this answer only lets the stack go
    /// on, so a sibling layer keeps its own targets.
    fn enabled(&self, _metadata: &Metadata<'_>, _ctx: Context<'_, S>) -> bool {
        true
    }

    /// Record a span's opening: its `trace.span` open record, and the state
    /// its close will measure from, kept in the span's own extensions.
    ///
    /// A span the relay does not admit is left alone, and has no state for
    /// a later record or close to find; the fields go through the same
    /// prompt gate as an event's. A carrier is admitted for its state
    /// alone, for the event inside it to read, and opens no record.
    fn on_new_span(&self, attrs: &Attributes<'_>, id: &Id, ctx: Context<'_, S>) {
        if !self.admits(attrs.metadata()) {
            return;
        }
        let metadata = attrs.metadata();
        let mut state = SpanState {
            name: metadata.name(),
            target: metadata.target(),
            fields: Map::new(),
            started: Instant::now(),
        };
        attrs.record(&mut Fields {
            fields: &mut state.fields,
            policy: &self.policy,
        });
        if !carries(metadata.target()) {
            self.span_record("open", &state, None, &parent_chain(attrs, &ctx));
        }
        if let Some(span) = ctx.span(id) {
            span.extensions_mut().insert(state);
        }
    }

    /// Fold the fields a span records after its opening into the state its
    /// close will write, behind the same gates.
    ///
    /// A span the relay never opened has no state here and records nothing.
    fn on_record(&self, id: &Id, values: &Record<'_>, ctx: Context<'_, S>) {
        if let Some(span) = ctx.span(id)
            && let Some(state) = span.extensions_mut().get_mut::<SpanState>()
        {
            values.record(&mut Fields {
                fields: &mut state.fields,
                policy: &self.policy,
            });
        }
    }

    /// Lift one admitted event into its record.
    ///
    /// The kind its `kind` field names, or the shape its target gives it,
    /// offered through the handle with the span path in the envelope; an
    /// unadmitted event is not read at all.
    fn on_event(&self, event: &Event<'_>, ctx: Context<'_, S>) {
        if !self.admits(event.metadata()) {
            return;
        }
        let (kind, data, span) = self.lift(event, &ctx);
        self.offer(kind, data, (!span.is_empty()).then_some(span.as_str()));
    }

    /// Record a span's close: the duration since its opening, the fields as
    /// last recorded, and the chain of spans around it.
    ///
    /// The chain is read the way the opening read it, so a span's two
    /// records name the same parents. A carrier closes to nothing: its
    /// fields rode the event, and a lifetime of no span is no duration.
    fn on_close(&self, id: Id, ctx: Context<'_, S>) {
        if let Some(span) = ctx.span(&id)
            && let Some(state) = span.extensions_mut().get_mut::<SpanState>()
        {
            if carries(state.target) {
                return;
            }
            let duration_ms = u64::try_from(state.started.elapsed().as_millis()).unwrap_or(0);
            let mut chain: Vec<String> = places(span.scope().from_root()).collect();
            chain.pop();
            let parents = chain.join(" > ");
            self.span_record("close", state, Some(duration_ms), &parents);
        }
    }
}

/// The chain of spans a span being opened sits in, root first.
///
/// The parent the span names explicitly, when it names one — a span built
/// for another task may be created while a different scope is current, and
/// its parent is the one it was given, not the one on the creating thread's
/// stack. Without an explicit parent the current scope is the parent, by
/// `tracing`'s own rule. The same chain [`RelayLayer::on_close`] reads from
/// the span's own scope, so a span's open and close records agree.
fn parent_chain<S: Subscriber + for<'lookup> LookupSpan<'lookup>>(
    attrs: &Attributes<'_>,
    ctx: &Context<'_, S>,
) -> String {
    let chain: Vec<String> = match attrs.parent().and_then(|id| ctx.span(id)) {
        Some(parent) => places(parent.scope().from_root()).collect(),
        None if attrs.is_contextual() => ctx.lookup_current().map_or_else(Vec::new, |current| {
            places(current.scope().from_root()).collect()
        }),
        None => Vec::new(),
    };
    chain.join(" > ")
}

/// The names of the spans along `scope`, root first, the carriers left out.
///
/// The one rule for every path the relay writes: a carrier span is where
/// content rides, not where a record happened, so no reader's path names
/// it, whether it is the span being written or one around it.
fn places<'a, S: Subscriber + for<'lookup> LookupSpan<'lookup>>(
    scope: tracing_subscriber::registry::ScopeFromRoot<'a, S>,
) -> impl Iterator<Item = String> + 'a {
    scope
        .filter(|span| !carries(span.metadata().target()))
        .map(|span| span.name().to_string())
}

/// The path of enclosing span names, root first, joined with ` > `.
///
/// Read from the registry at the event: the spans the emitter entered,
/// whoever admitted them, so a record names the run and the turn it
/// happened in; empty for an event with no enclosing span.
fn span_path<S: Subscriber + for<'lookup> LookupSpan<'lookup>>(
    ctx: &Context<'_, S>,
    event: &Event<'_>,
) -> String {
    ctx.event_scope(event).map_or_else(String::new, |scope| {
        places(scope.from_root()).collect::<Vec<_>>().join(" > ")
    })
}

/// Whether a target is one the relay admits.
///
/// A prefix match, so a crate's whole target tree is one entry and
/// loopctl's engine spans keep their sub-targets; `loopctl::metrics`
/// matches none and so stays the metrics layer's alone.
fn target_admitted(target: &str) -> bool {
    ADMITTED_TARGETS
        .iter()
        .any(|prefix| target.starts_with(prefix))
}

/// Whether a span on this target carries an event's content.
///
/// A prefix match, read the way [`target_admitted`] reads its own: every
/// span on the model's target is a carrier, and a span under any other
/// target is a place, whatever it holds.
fn carries(target: &str) -> bool {
    target.starts_with(CARRIER_TARGET)
}

/// The highest level a detail relays.
///
/// `Lifecycle` keeps `INFO` and above, `Full` the engine's `DEBUG`,
/// `Trace` everything; `Off` keeps nothing.
fn ceiling(detail: Detail) -> Option<Level> {
    match detail {
        Detail::Off => None,
        Detail::Lifecycle => Some(Level::INFO),
        Detail::Full => Some(Level::DEBUG),
        Detail::Trace => Some(Level::TRACE),
    }
}

/// Whether a level is at or below the detail's ceiling.
///
/// The second admission rule after the target: the engine's `DEBUG`
/// forensics are kept at `full` and dropped at `lifecycle`, where an
/// `INFO` or louder still lands, as a `trace.event` when the event names no
/// catalog kind.
fn level_admitted(detail: Detail, level: Level) -> bool {
    ceiling(detail).is_some_and(|ceiling| level <= ceiling)
}

/// The `trace.event` shape: level, target, the lifted message, the other
/// fields, and the span path.
///
/// The record for an event that named no kind the catalog knows and rode
/// no special target: the whole event as it stood — a `kind` field it did
/// name, unrecognised, stays among the fields — with its message lifted
/// beside the rest. The span path is repeated here because the shape
/// names it; the envelope carries it for every kind.
fn trace_event(metadata: &Metadata<'_>, mut fields: Map<String, Value>, span: &str) -> Value {
    let message = fields.remove("message").unwrap_or(Value::Null);
    json!({
        "level": metadata.level().as_str(),
        "target": metadata.target(),
        "message": message,
        "fields": Value::Object(fields),
        "span": span,
    })
}

/// Whether a field is one the prompt gate governs.
///
/// The two names the emitters use for the operator's words; a span's
/// `query` is the prompt with steering injected, which is why spans are
/// gated the same as events.
fn is_prompt_field(name: &str) -> bool {
    PROMPT_FIELDS.contains(&name)
}

/// The field a kind's catalog gate holds, with the class that gates it.
///
/// Both from the catalog: the gate's class and the field's name are one
/// table there, so every gated kind a `tracing` emitter can name meets its
/// gate here — all six, not the tool pair alone — and the observer,
/// which gates the records it writes itself, withholds the same field by
/// the same name.
fn gated_field(kind: Kind) -> Option<(&'static str, Capture)> {
    kind.gated_field().zip(kind.field_gate())
}

/// The visitor that turns an event's or a span's fields into a JSON object.
///
/// Strings, bools and the four number widths land as themselves; anything
/// else lands as its `Debug` spelling; the prompt fields land only when
/// the policy captures prompts.
struct Fields<'a> {
    /// The object the visitor fills.
    ///
    /// One entry per field the event or the span carries, less the prompt
    /// fields the policy withholds.
    fields: &'a mut Map<String, Value>,

    /// The policy the prompt gate reads.
    ///
    /// The layer's copy, for the one field-dropping rule the visitor owns.
    policy: &'a ContentPolicy,
}

impl Fields<'_> {
    /// Put one field, behind the prompt gate.
    ///
    /// The one place a field is dropped by its name alone: a prompt field
    /// the policy does not capture never enters the object, so the scrubber
    /// on the recorder thread never sees it either. A kind's own gated
    /// field is dropped in [`RelayLayer::lift`], where the kind is known.
    fn put(&mut self, field: &Field, value: Value) {
        if is_prompt_field(field.name()) && !self.policy.captures(Capture::Prompts) {
            return;
        }
        self.fields.insert(field.name().to_string(), value);
    }
}

impl Visit for Fields<'_> {
    fn record_str(&mut self, field: &Field, value: &str) {
        self.put(field, Value::String(value.to_string()));
    }

    fn record_bool(&mut self, field: &Field, value: bool) {
        self.put(field, Value::Bool(value));
    }

    fn record_i64(&mut self, field: &Field, value: i64) {
        self.put(field, json!(value));
    }

    fn record_u64(&mut self, field: &Field, value: u64) {
        self.put(field, json!(value));
    }

    fn record_i128(&mut self, field: &Field, value: i128) {
        self.put(
            field,
            wide(value, i64::try_from(value).ok().map(Value::from)),
        );
    }

    fn record_u128(&mut self, field: &Field, value: u128) {
        self.put(
            field,
            wide(value, u64::try_from(value).ok().map(Value::from)),
        );
    }

    fn record_f64(&mut self, field: &Field, value: f64) {
        let value = serde_json::Number::from_f64(value)
            .map_or_else(|| Value::String(format!("{value:?}")), Value::Number);
        self.put(field, value);
    }

    fn record_debug(&mut self, field: &Field, value: &dyn Debug) {
        self.put(field, Value::String(format!("{value:?}")));
    }
}

/// A 128-bit figure as a JSON number when it fits in 64 bits, else as its
/// decimal spelling.
///
/// A `tracing` field's 128-bit integer arrives as its `Debug` text beside
/// the value the relay could parse; that value is a JSON number only where
/// a reader's 64-bit integers hold it, and a string otherwise, so no figure
/// is ever rounded to fit.
fn wide(value: impl Debug, fits: Option<Value>) -> Value {
    fits.unwrap_or_else(|| Value::String(format!("{value:?}")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::redact::fnv1a64;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    use tracing_subscriber::prelude::*;
    use tracing_subscriber::registry;

    use crate::config::TelemetryOptions;
    use crate::recorder::Recorder;
    use crate::test_support::{RecordingSink, SharedSink};

    /// A recorder at `detail` with the given classes, and the sink it
    /// writes to; the layer is built over the same handle.
    fn recorder_at(detail: Detail, capture: &[Capture]) -> (TelemetryHandle, Arc<RecordingSink>) {
        let policy = ContentPolicy {
            detail,
            capture: capture.iter().copied().collect(),
        };
        let options = TelemetryOptions {
            policy,
            snapshot_secs: 0,
            ..TelemetryOptions::defaults()
        };
        let sink = Arc::new(RecordingSink::new("relay"));
        let (handle, _join) =
            Recorder::spawn(options, vec![Box::new(SharedSink(Arc::clone(&sink)))], None);
        (handle, sink)
    }

    /// Run `body` under a registry carrying the relay, then drain the
    /// recorder and return what the sink holds.
    fn relayed<R>(
        handle: &TelemetryHandle,
        sink: &Arc<RecordingSink>,
        body: impl FnOnce() -> R,
    ) -> Vec<crate::Record> {
        let layer = RelayLayer::new(handle.clone());
        tracing::subscriber::with_default(registry().with(layer), body);
        let _report = handle.shutdown(Duration::from_secs(2));
        sink.records()
    }

    /// The records of one kind.
    fn of_kind(records: &[crate::Record], kind: Kind) -> Vec<&crate::Record> {
        records
            .iter()
            .filter(|record| record.kind == kind)
            .collect()
    }

    #[test]
    fn the_file_sinks_own_fault_log_is_relayed_by_no_record() {
        // The file sink says a part it cannot measure at its own fault
        // target, which the relay does not admit: the record of a failing
        // scan is never the next failing batch. A kind-tagged warning on
        // `dch::telemetry` beside it still is relayed — the path a skipped
        // sink's record takes into the run's file.
        let (handle, sink) = recorder_at(Detail::Full, &[]);
        let dir = tempfile::tempdir().expect("a session directory");
        let part = dir.path().join("events.0001.jsonl");
        std::fs::write(&part, b"{}").expect("a part");
        let records = relayed(&handle, &sink, || {
            let scanned = crate::sink::file::parts_bytes_with(dir.path(), |path| {
                drop(std::fs::remove_file(path));
            });
            assert!(scanned.is_none(), "the incomplete scan answers None");
            tracing::warn!(
                target: "dch::telemetry",
                kind = "telemetry.sink",
                sink = "http",
                reason = "a probe",
                "a configured sink is skipped"
            );
        });
        let lifted = of_kind(&records, Kind::TraceEvent);
        assert!(
            lifted.is_empty(),
            "the sink's own fault log is relayed by no record: {lifted:?}"
        );
        assert_eq!(
            of_kind(&records, Kind::TelemetrySink).len(),
            1,
            "a kind-tagged telemetry warning still is: {records:?}"
        );
    }

    #[test]
    fn the_relay_lifts_a_dch_event_into_its_named_record() {
        let (handle, sink) = recorder_at(Detail::Full, &[]);
        let records = relayed(&handle, &sink, || {
            let span = tracing::info_span!(target: "loopctl::engine", "agent.run");
            let _entered = span.enter();
            tracing::debug!(
                target: "dch::guard",
                kind = "guard.redaction",
                bytes = 3,
                "a value was redacted"
            );
        });
        let lifted = of_kind(&records, Kind::GuardRedaction);
        assert_eq!(lifted.len(), 1, "one record: {records:?}");
        assert_eq!(
            lifted[0].data["bytes"],
            json!(3),
            "the field rides the record as it was"
        );
        assert_eq!(
            lifted[0].span.as_deref(),
            Some("agent.run"),
            "the path is the envelope's, the one place a reader looks"
        );
        assert!(
            lifted[0].data.get("span").is_none(),
            "and not repeated in the data: {lifted:?}"
        );
        assert_eq!(
            lifted[0].data["message"],
            json!("a value was redacted"),
            "and the message is lifted beside the fields"
        );
    }

    #[test]
    fn the_relay_lifts_an_unnamed_event_into_a_trace_event() {
        // The catch-all for every admitted event that names no kind: the
        // whole event as it stood — level, target, the lifted message, the
        // other fields — with the span path in the envelope and, because
        // the shape names it, in the data too.
        let (handle, sink) = recorder_at(Detail::Full, &[]);
        let records = relayed(&handle, &sink, || {
            let span = tracing::info_span!(target: "loopctl::engine", "agent.run");
            let _entered = span.enter();
            tracing::warn!(target: "dch::guard", count = 2, "a gate held");
        });
        let lifted = of_kind(&records, Kind::TraceEvent);
        assert_eq!(lifted.len(), 1, "one record: {records:?}");
        assert_eq!(
            lifted[0].span.as_deref(),
            Some("agent.run"),
            "the span path is the envelope's"
        );
        assert_eq!(
            lifted[0].data["level"],
            json!("WARN"),
            "the level as tracing spells it"
        );
        assert_eq!(
            lifted[0].data["target"],
            json!("dch::guard"),
            "and the target"
        );
        assert_eq!(
            lifted[0].data["message"],
            json!("a gate held"),
            "the message lifted out of the fields"
        );
        assert_eq!(
            lifted[0].data["fields"]["count"],
            json!(2),
            "the other fields kept"
        );
        assert_eq!(
            lifted[0].data["span"],
            json!("agent.run"),
            "and the span path repeated where the shape names it"
        );
    }

    #[test]
    fn a_misspelled_kind_is_relayed_as_a_trace_event_that_keeps_the_name() {
        // A `kind` the catalog does not know does not name the record; it
        // stays among the fields of the `trace.event` the event becomes,
        // so the misspelling can be seen and fixed rather than vanishing.
        let (handle, sink) = recorder_at(Detail::Full, &[]);
        let records = relayed(&handle, &sink, || {
            tracing::warn!(target: "dch::guard", kind = "guard.redactoin", "misspelt");
        });
        let lifted = of_kind(&records, Kind::TraceEvent);
        assert_eq!(
            lifted.len(),
            1,
            "the event becomes a trace.event: {records:?}"
        );
        assert_eq!(
            lifted[0].data["fields"]["kind"],
            json!("guard.redactoin"),
            "the misspelling stays visible"
        );
        assert_eq!(lifted[0].span, None, "raised outside any span");
    }

    #[test]
    fn a_wide_integer_lands_as_its_decimal_spelling_and_a_non_finite_float_as_its_name() {
        // Neither fits a JSON number: the one too wide for 64 bits and the
        // one with no finite value both keep their spelling on the record
        // instead of being nulled.
        let (handle, sink) = recorder_at(Detail::Full, &[]);
        let records = relayed(&handle, &sink, || {
            tracing::info!(
                target: "dch::guard",
                kind = "guard.redaction",
                wide = 170_141_183_460_469_231_731_687_303_715_884_105_727_i128,
                ratio = f64::NAN,
                "figures"
            );
        });
        let lifted = of_kind(&records, Kind::GuardRedaction);
        assert_eq!(lifted.len(), 1, "one record: {records:?}");
        assert_eq!(
            lifted[0].data["wide"],
            json!("170141183460469231731687303715884105727"),
            "a figure past 64 bits lands as its decimal spelling"
        );
        assert_eq!(
            lifted[0].data["ratio"],
            json!("NaN"),
            "a non-finite float lands as its name"
        );
    }

    #[test]
    fn the_prompt_gate_holds_for_span_fields_as_for_event_fields() {
        // A span's `query` is the prompt with steering injected; the gate
        // applies when the span opens and when a field is recorded into it
        // later, as it applies to an event.
        let spans = |handle: &TelemetryHandle, sink: &Arc<RecordingSink>| {
            relayed(handle, sink, || {
                let span = tracing::debug_span!(
                    target: "loopctl::engine",
                    "agent.turn",
                    query = "the operator's words",
                    system_prompt = tracing::field::Empty
                );
                let _entered = span.enter();
                span.record("system_prompt", "the system prompt");
            })
        };
        // One recorder, read once: a second `spans` over the same handle
        // would record nothing, the first having shut the recorder down,
        // and assert on the first run's records.
        let (handle, sink) = recorder_at(Detail::Full, &[Capture::Responses]);
        let withheld = spans(&handle, &sink);
        let opened = of_kind(&withheld, Kind::TraceSpan);
        let fields: Vec<serde_json::Value> = opened
            .iter()
            .map(|record| record.data["fields"].clone())
            .collect();
        assert_eq!(
            fields,
            vec![json!({}), json!({})],
            "no prompt in the open or the close"
        );
        assert!(
            opened[1].span.is_none(),
            "a root span's envelope span is empty"
        );

        let (handle, sink) = recorder_at(Detail::Full, &[Capture::Prompts]);
        let captured = spans(&handle, &sink);
        let opened = of_kind(&captured, Kind::TraceSpan);
        assert_eq!(
            opened[0].data["fields"]["query"],
            json!("the operator's words"),
            "the span's query is gated like an event's"
        );
        assert_eq!(
            opened[1].data["fields"]["system_prompt"],
            json!("the system prompt"),
            "recorded into the span after it opened"
        );
    }

    #[test]
    fn a_carrier_span_s_fields_ride_the_event_it_carries_and_no_record_of_its_own() {
        // The request shape's prompt rides a span on the event's target,
        // opened around the event: a log layer formats events alone, so the
        // text never reaches a `DEBUG` log. The relay folds the span's
        // fields into the event's record behind the prompt gate, writes no
        // `trace.span` pair for it, and names it in no path.
        let shape = |handle: &TelemetryHandle, sink: &Arc<RecordingSink>| {
            relayed(handle, sink, || {
                let carrier = tracing::debug_span!(
                    target: "dch::model",
                    "model.request_prompt",
                    system_prompt = "the system prompt"
                );
                let _entered = carrier.enter();
                tracing::debug!(
                    target: "dch::model",
                    kind = "model.request_shape",
                    model = "m",
                    system_prompt_chars = 17usize,
                );
            })
        };
        let (handle, sink) = recorder_at(Detail::Full, &[Capture::Prompts]);
        let captured = shape(&handle, &sink);
        let lifted = of_kind(&captured, Kind::ModelRequestShape);
        assert_eq!(lifted.len(), 1, "one record: {captured:?}");
        assert_eq!(
            lifted[0].data["system_prompt"],
            json!("the system prompt"),
            "the carrier's field rides the event's record: {lifted:?}"
        );
        assert_eq!(
            lifted[0].data["model"],
            json!("m"),
            "the event's own fields beside it: {lifted:?}"
        );
        assert_eq!(
            lifted[0].data["system_prompt_chars"],
            json!(17),
            "{lifted:?}"
        );
        assert!(
            lifted[0].span.is_none(),
            "the carrier is no place: the record's path stays empty: {lifted:?}"
        );
        assert!(
            of_kind(&captured, Kind::TraceSpan).is_empty(),
            "and the carrier has no record of its own: {captured:?}"
        );

        let (handle, sink) = recorder_at(Detail::Full, &[]);
        let withheld = shape(&handle, &sink);
        let lifted = of_kind(&withheld, Kind::ModelRequestShape);
        assert_eq!(lifted.len(), 1, "the record still is: {withheld:?}");
        assert!(
            lifted[0].data.get("system_prompt").is_none(),
            "behind the prompt gate, as an event's own field would be: {lifted:?}"
        );
        assert_eq!(
            lifted[0].data["system_prompt_chars"],
            json!(17),
            "the length is metadata, and rides: {lifted:?}"
        );
    }

    #[test]
    fn a_carrier_is_no_link_in_a_span_s_path() {
        // An engine span opened inside a carrier, and an event inside that:
        // the engine span's pair and the event's record name the engine's
        // chain alone, the carrier around them being no place.
        let (handle, sink) = recorder_at(Detail::Full, &[]);
        let records = relayed(&handle, &sink, || {
            let carrier = tracing::debug_span!(target: "dch::model", "model.request_prompt");
            let _entered = carrier.enter();
            let run = tracing::info_span!(target: "loopctl::engine", "agent.run");
            let _in_run = run.enter();
            tracing::debug!(
                target: "dch::guard",
                kind = "guard.redaction",
                bytes = 3,
                "a value was redacted"
            );
        });
        let lifted = of_kind(&records, Kind::GuardRedaction);
        assert_eq!(lifted.len(), 1, "{records:?}");
        assert_eq!(
            lifted[0].span.as_deref(),
            Some("agent.run"),
            "the engine's span alone: {lifted:?}"
        );
        let opened = of_kind(&records, Kind::TraceSpan);
        assert_eq!(opened.len(), 2, "the engine span's pair alone: {records:?}");
        assert!(
            opened[0].span.is_none(),
            "and the carrier is no parent: {opened:?}"
        );
    }

    #[test]
    fn a_span_with_an_explicit_parent_names_that_parent_whatever_scope_is_current() {
        // A span built for another task names its parent explicitly and is
        // created while a different scope is current; its open record
        // carries the parent it was given — the chain its close record
        // reads from its own scope — so the two records agree.
        let (handle, sink) = recorder_at(Detail::Full, &[]);
        let records = relayed(&handle, &sink, || {
            let current = tracing::info_span!(target: "loopctl::engine", "agent.run");
            let _in_current = current.enter();
            let parent = tracing::info_span!(target: "loopctl::engine", "agent.turn");
            let child = tracing::debug_span!(
                target: "loopctl::engine",
                parent: parent.id(),
                "agent.tool"
            );
            let _in_child = child.enter();
        });
        let tool: Vec<&crate::Record> = of_kind(&records, Kind::TraceSpan)
            .into_iter()
            .filter(|record| record.data["name"] == json!("agent.tool"))
            .collect();
        assert_eq!(tool.len(), 2, "an open and a close: {records:?}");
        // The parent's own chain, root to the parent — `agent.turn` was
        // created under `agent.run` — and not the current scope alone,
        // which would read `agent.run` without the turn.
        for record in &tool {
            assert_eq!(
                record.span.as_deref(),
                Some("agent.run > agent.turn"),
                "the parent the span was given, with that parent's own chain"
            );
        }
    }

    #[test]
    fn a_span_explicitly_rooted_is_its_own_root_whatever_scope_is_current() {
        // A span the macro roots explicitly (`parent: None`) while
        // `agent.run` is current: the current scope is not inferred as its
        // parent, and its open record reads the same empty chain its close
        // does — where the inference once wrote `agent.run` on the open
        // alone.
        let (handle, sink) = recorder_at(Detail::Full, &[]);
        let records = relayed(&handle, &sink, || {
            let current = tracing::info_span!(target: "loopctl::engine", "agent.run");
            let _in_current = current.enter();
            let rooted = tracing::debug_span!(
                target: "loopctl::engine",
                parent: None,
                "agent.turn"
            );
            let _in_rooted = rooted.enter();
        });
        let turn: Vec<&crate::Record> = of_kind(&records, Kind::TraceSpan)
            .into_iter()
            .filter(|record| record.data["name"] == json!("agent.turn"))
            .collect();
        assert_eq!(turn.len(), 2, "an open and a close: {records:?}");
        for record in &turn {
            assert!(
                record.span.is_none(),
                "a rooted span's chain is empty on both records: {record:?}"
            );
        }
    }

    #[test]
    fn a_span_record_carries_the_chain_of_spans_around_it() {
        // `agent.turn` opened inside `agent.run`: the turn's records name
        // the run in their envelope, and the run's own, at the root, name
        // nothing.
        let (handle, sink) = recorder_at(Detail::Full, &[]);
        let records = relayed(&handle, &sink, || {
            let run = tracing::info_span!(target: "loopctl::engine", "agent.run");
            let _in_run = run.enter();
            let turn = tracing::info_span!(target: "loopctl::engine", "agent.turn");
            let _in_turn = turn.enter();
        });
        let spans = of_kind(&records, Kind::TraceSpan);
        assert_eq!(spans.len(), 4, "an open and a close for each: {records:?}");
        for record in spans
            .iter()
            .filter(|record| record.data["name"] == json!("agent.turn"))
        {
            assert_eq!(record.span.as_deref(), Some("agent.run"), "{record:?}");
        }
        for record in spans
            .iter()
            .filter(|record| record.data["name"] == json!("agent.run"))
        {
            assert_eq!(record.span, None, "{record:?}");
        }
    }

    #[test]
    fn the_relay_lifts_a_forensics_event_into_model_wire() {
        // The forensics events are DEBUG, so only a `Full` ceiling lets
        // them through; `model.wire`'s own floor of `Lifecycle` is not
        // what decides it.
        let (handle, sink) = recorder_at(Detail::Full, &[]);
        let records = relayed(&handle, &sink, || {
            tracing::debug!(
                target: "loopctl::provider::forensics",
                request_id = "req-7",
                rate_limit_remaining = 5,
                rate_limit_limit = 100,
                rate_limit_reset = 7,
                "response headers"
            );
        });
        let lifted = of_kind(&records, Kind::ModelWire);
        assert_eq!(lifted.len(), 1, "one record: {records:?}");
        assert_eq!(
            lifted[0].data["request_id"],
            json!("req-7"),
            "the forensics event's request id rides the record"
        );
        for field in [
            "rate_limit_remaining",
            "rate_limit_limit",
            "rate_limit_reset",
        ] {
            assert!(lifted[0].data.get(field).is_some(), "{field} is carried");
        }
    }

    #[test]
    fn the_relay_writes_span_open_and_close_with_the_duration() {
        let (handle, sink) = recorder_at(Detail::Full, &[]);
        let records = relayed(&handle, &sink, || {
            let span = tracing::debug_span!(
                target: "loopctl::engine",
                "agent.run",
                outcome = tracing::field::Empty
            );
            let _entered = span.enter();
            span.record("outcome", "ok");
            std::thread::sleep(Duration::from_millis(30));
        });
        let spans = of_kind(&records, Kind::TraceSpan);
        assert_eq!(spans.len(), 2, "an open and a close: {records:?}");
        assert_eq!(
            spans[0].data["phase"],
            json!("open"),
            "the open phase first"
        );
        assert_eq!(spans[1].data["phase"], json!("close"), "then the close");
        assert_eq!(
            spans[1].data["name"],
            json!("agent.run"),
            "of the span that closed"
        );
        assert_eq!(
            spans[1].data["fields"]["outcome"],
            json!("ok"),
            "with the outcome loopctl recorded on it"
        );
        let duration = spans[1].data["duration_ms"].as_u64().expect("a number");
        assert!(
            duration >= 20,
            "the controlled time is measured: {duration}"
        );
    }

    #[test]
    fn the_relay_drops_a_prompt_field_unless_prompts_are_captured() {
        let event = || {
            tracing::debug!(
                target: "dch::guard",
                kind = "guard.redaction",
                query = "the operator's words",
                system_prompt = "the system prompt",
                model = "m"
            );
        };
        let (handle, sink) = recorder_at(Detail::Full, &[Capture::Responses]);
        let withheld = relayed(&handle, &sink, event);
        let kept = of_kind(&withheld, Kind::GuardRedaction);
        assert_eq!(kept.len(), 1, "the record itself is kept: {withheld:?}");
        assert!(kept[0].data.get("query").is_none(), "no query");
        assert!(
            kept[0].data.get("system_prompt").is_none(),
            "no system prompt"
        );
        assert_eq!(
            kept[0].data["model"],
            json!("m"),
            "an ungated field is kept"
        );

        let (handle, sink) = recorder_at(Detail::Full, &[Capture::Prompts]);
        let captured = relayed(&handle, &sink, event);
        let kept = of_kind(&captured, Kind::GuardRedaction);
        assert_eq!(
            kept[0].data["query"],
            json!("the operator's words"),
            "the query kept when prompts are captured"
        );
        assert_eq!(
            kept[0].data["system_prompt"],
            json!("the system prompt"),
            "and the system prompt"
        );
    }

    #[test]
    fn a_tool_field_is_dropped_unless_tool_io_is_captured() {
        // The observer gates the tool records it writes itself; a `tracing`
        // emitter naming the same kinds must meet the same gate in the relay,
        // with the same stand-ins, or the content would leave by the second
        // path ungated.
        let (handle, sink) =
            recorder_at(Detail::Lifecycle, &[Capture::Prompts, Capture::Responses]);
        let records = relayed(&handle, &sink, || {
            tracing::info!(
                target: "dch::tools",
                kind = "tool.call",
                tool = "Bash",
                call_id = "call_1",
                input = json!({ "command": "echo hi" }).to_string(),
                "a tool call"
            );
            tracing::info!(
                target: "dch::tools",
                kind = "tool.result",
                tool = "Bash",
                call_id = "call_1",
                result = "hi".to_string(),
                "a tool result"
            );
        });
        let call = of_kind(&records, Kind::ToolCall);
        let result = of_kind(&records, Kind::ToolResult);
        assert_eq!(call.len(), 1, "{records:?}");
        assert_eq!(result.len(), 1, "and one result record");
        assert!(call[0].data.get("input").is_none(), "no input: {call:?}");
        assert!(
            call[0].data["input_bytes"].as_u64().is_some_and(|n| n > 0),
            "its bytes instead: {call:?}"
        );
        // The emitter passed the input as its own JSON text, 21 bytes; the
        // observer hashes the same text for the same call, so the figures
        // must agree — not the 27 bytes a re-encoded string would take.
        assert_eq!(call[0].data["input_bytes"], json!(21), "{call:?}");
        let expected = format!("fnv1a64:{:016x}", fnv1a64(br#"{"command":"echo hi"}"#));
        assert_eq!(
            call[0].data["input_hash"],
            json!(expected),
            "and its hash: {call:?}"
        );
        assert!(
            result[0].data.get("result").is_none(),
            "no result: {result:?}"
        );

        let (handle, sink) = recorder_at(Detail::Full, &[Capture::Prompts, Capture::ToolIo]);
        let records = relayed(&handle, &sink, || {
            tracing::info!(
                target: "dch::tools",
                kind = "tool.call",
                tool = "Bash",
                call_id = "call_1",
                input = json!({ "command": "echo hi" }).to_string(),
                "a tool call"
            );
        });
        let call = of_kind(&records, Kind::ToolCall);
        assert_eq!(call.len(), 1, "{records:?}");
        assert!(
            call[0].data["input"].is_string(),
            "with tool_io captured at full the field is kept: {call:?}"
        );
        assert!(
            call[0].data.get("input_bytes").is_none(),
            "no stand-in once the field is kept"
        );
    }

    #[test]
    fn a_relayed_tool_call_at_lifecycle_carries_the_stand_ins_whatever_is_captured() {
        // The level is the run's shape without its words on the relay's
        // path too: `tool_io` listed, and still the input is withheld at
        // `lifecycle`, with the observer's stand-ins in its place.
        let (handle, sink) = recorder_at(Detail::Lifecycle, &[Capture::ToolIo]);
        let records = relayed(&handle, &sink, || {
            tracing::info!(
                target: "dch::tools",
                kind = "tool.call",
                tool = "Bash",
                call_id = "call_1",
                input = json!({ "command": "echo hi" }).to_string(),
                "a tool call"
            );
        });
        let call = of_kind(&records, Kind::ToolCall);
        assert_eq!(call.len(), 1, "{records:?}");
        assert!(
            call[0].data.get("input").is_none(),
            "tool_io listed, and still withheld at lifecycle: {call:?}"
        );
        assert_eq!(
            call[0].data["input_bytes"],
            json!(21),
            "its bytes instead: {call:?}"
        );
    }

    #[test]
    fn a_kindless_warning_is_recorded_at_lifecycle_and_a_debug_event_is_not() {
        // The relay admits an `INFO` or louder on an admitted target at
        // `lifecycle`, and an event that names no catalog kind becomes a
        // `trace.event` there; the engine's `DEBUG` forensics wait for
        // `full`.
        let (handle, sink) = recorder_at(Detail::Lifecycle, &[]);
        let records = relayed(&handle, &sink, || {
            tracing::warn!(target: "dch::guard", "a kind-less warning");
            tracing::debug!(target: "dch::guard", "a kind-less debug line");
        });
        let events = of_kind(&records, Kind::TraceEvent);
        assert_eq!(events.len(), 1, "the warning alone: {records:?}");
        assert_eq!(
            events[0].data["message"],
            json!("a kind-less warning"),
            "as a trace.event at lifecycle: {events:?}"
        );
    }

    #[test]
    fn every_gated_kind_a_tracing_emitter_names_meets_its_gate() {
        // The gate is the catalog's, not a tool pair: a `session.open`
        // event's `env` passes only when its class is captured and leaves
        // the stand-in otherwise, while a field no gate names passes as it
        // is — and a `permission.ask` event gates nothing at all: its
        // record carries the input's field names, which are not content,
        // whatever the classes captured.
        let (handle, sink) = recorder_at(Detail::Full, &[]);
        let records = relayed(&handle, &sink, || {
            tracing::info!(
                target: "dch::permission",
                kind = "permission.ask",
                tool = "Bash",
                fields = "command,timeout",
                "an ask"
            );
            tracing::info!(
                target: "dch::session",
                kind = "session.open",
                env = json!({ "HOME": "/home/you" }).to_string(),
                "a session opens"
            );
        });
        let ask = of_kind(&records, Kind::PermissionAsk);
        assert_eq!(ask.len(), 1, "{records:?}");
        assert_eq!(
            ask[0].data["tool"],
            json!("Bash"),
            "an ungated field passes"
        );
        assert_eq!(
            ask[0].data["fields"],
            json!("command,timeout"),
            "the field names pass without tool_io: {ask:?}"
        );
        assert!(
            ask[0].data.get("values_hash").is_none() && ask[0].data.get("values").is_none(),
            "no stand-in for a field the ask never sends: {ask:?}"
        );
        let open = of_kind(&records, Kind::SessionOpen);
        assert_eq!(open.len(), 1, "{records:?}");
        assert!(
            open[0].data.get("env").is_none(),
            "no env uncaptured: {open:?}"
        );
        assert!(open[0].data["env_bytes"].is_u64(), "its stand-in: {open:?}");

        let (handle, sink) = recorder_at(Detail::Full, &[Capture::Env]);
        let records = relayed(&handle, &sink, || {
            tracing::info!(
                target: "dch::session",
                kind = "session.open",
                env = json!({ "HOME": "/home/you" }).to_string(),
                "a session opens"
            );
        });
        let open = of_kind(&records, Kind::SessionOpen);
        assert_eq!(open.len(), 1, "{records:?}");
        assert_eq!(
            open[0].data["env"],
            json!(json!({ "HOME": "/home/you" }).to_string()),
            "with env captured the field is kept: {open:?}"
        );
    }

    /// Counts how many times it was displayed: the probe for whether a
    /// field was ever formatted.
    struct Counter(Arc<AtomicUsize>);

    impl std::fmt::Display for Counter {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            self.0.fetch_add(1, Ordering::Relaxed);
            f.write_str("step")
        }
    }

    #[test]
    fn an_unrelated_target_is_dropped_and_never_vetoes_the_stack() {
        // The relay switches no callsite off: a `false` from `enabled`
        // disables an event for every layer above it in a stack, which is
        // how loopctl's metrics layer lost its own target. An unadmitted
        // event reaches `on_event` and is dropped there, before any of its
        // fields is formatted; an admitted one is read and offered.
        let (handle, sink) = recorder_at(Detail::Full, &[]);
        let layer = RelayLayer::new(handle.clone());
        let unrelated = Arc::new(AtomicUsize::new(0));
        let metrics_target = Arc::new(AtomicUsize::new(0));
        let guard = Arc::new(AtomicUsize::new(0));
        tracing::subscriber::with_default(registry().with(layer), || {
            assert!(
                tracing::enabled!(target: "some::other", Level::DEBUG),
                "the relay vetoes no target: the stack stays enabled"
            );
            tracing::debug!(target: "some::other", step = %Counter(Arc::clone(&unrelated)));
            tracing::debug!(
                target: "loopctl::metrics",
                step = %Counter(Arc::clone(&metrics_target))
            );
            tracing::debug!(
                target: "dch::guard",
                kind = "guard.redaction",
                step = %Counter(Arc::clone(&guard))
            );
        });
        let _report = handle.shutdown(Duration::from_secs(2));
        assert_eq!(
            unrelated.load(Ordering::Relaxed),
            0,
            "an unrelated target's field is never formatted"
        );
        assert_eq!(
            metrics_target.load(Ordering::Relaxed),
            0,
            "the metrics target is the metrics layer's alone: the relay drops it unread"
        );
        assert_eq!(guard.load(Ordering::Relaxed), 1, "a dch target's field is");
        let records = sink.records();
        assert_eq!(records.len(), 1, "the dch::guard event alone: {records:?}");
    }

    #[test]
    fn the_relay_honours_the_policy_ceiling() {
        let (handle, sink) = recorder_at(Detail::Lifecycle, &[]);
        let records = relayed(&handle, &sink, || {
            tracing::debug!(target: "dch::telemetry", kind = "session.open", "quiet");
            tracing::warn!(target: "dch::telemetry", kind = "session.open", "loud");
        });
        let opened = of_kind(&records, Kind::SessionOpen);
        assert_eq!(opened.len(), 1, "the WARN alone: {records:?}");
        assert_eq!(
            opened[0].data["message"],
            json!("loud"),
            "the WARN alone is relayed at lifecycle"
        );
    }

    #[test]
    fn a_disabled_handle_makes_the_relay_inert() {
        // Over a disabled handle no event is read, whatever its target or
        // level — not a WARN on a dch target, not the engine's spans, not
        // its forensics — while the stack stays enabled for its other
        // layers; over a live one the same holds for an unrelated target.
        let formatted = Arc::new(AtomicUsize::new(0));
        let layer = RelayLayer::new(TelemetryHandle::default());
        tracing::subscriber::with_default(registry().with(layer), || {
            assert!(
                tracing::enabled!(target: "dch::guard", Level::WARN),
                "the stack stays enabled for its other layers"
            );
            tracing::warn!(target: "dch::guard", step = %Counter(Arc::clone(&formatted)));
            tracing::debug!(target: "loopctl::engine", step = %Counter(Arc::clone(&formatted)));
            tracing::debug!(
                target: "loopctl::provider::forensics",
                step = %Counter(Arc::clone(&formatted))
            );
        });
        assert_eq!(
            formatted.load(Ordering::Relaxed),
            0,
            "a disabled handle reads nothing"
        );

        let (handle, sink) = recorder_at(Detail::Full, &[]);
        let live = RelayLayer::new(handle.clone());
        let unrelated = Arc::new(AtomicUsize::new(0));
        tracing::subscriber::with_default(registry().with(live), || {
            assert!(
                tracing::enabled!(target: "dch::guard", Level::DEBUG),
                "DEBUG at full is admitted"
            );
            tracing::debug!(target: "dch::guard", "admitted");
            tracing::debug!(target: "some::other", step = %Counter(Arc::clone(&unrelated)));
        });
        let _report = handle.shutdown(Duration::from_secs(2));
        assert_eq!(
            unrelated.load(Ordering::Relaxed),
            0,
            "an unrelated target is dropped unread"
        );
        assert_eq!(
            sink.records().len(),
            1,
            "the admitted event alone: {:?}",
            sink.records()
        );
    }

    #[test]
    fn kind_from_name_is_the_inverse_of_name() {
        for kind in Kind::ALL {
            assert_eq!(
                Kind::from_name(kind.name()),
                Some(*kind),
                "every wire name round-trips"
            );
        }
        assert_eq!(
            Kind::from_name("no.such.kind"),
            None,
            "an unknown name is no kind"
        );
        assert_eq!(Kind::from_name(""), None, "nor an empty one");
    }

    #[test]
    fn a_todo_nudge_event_becomes_a_todo_nudge_record() {
        // The loop's reminder events carry no `kind`; the relay lifts the
        // target into `todo.nudge`, the fixed-phrase message and the undone
        // count riding as the loop emitted them.
        let (handle, sink) = recorder_at(Detail::Full, &[]);
        let records = relayed(&handle, &sink, || {
            tracing::debug!(
                target: "dch_loop::todo_nudge",
                undone = 2,
                "end-of-run follow-up offered"
            );
        });
        let lifted = of_kind(&records, Kind::TodoNudge);
        assert_eq!(lifted.len(), 1, "one record: {records:?}");
        assert_eq!(
            lifted[0].data["message"],
            json!("end-of-run follow-up offered"),
            "the message rides: {lifted:?}"
        );
        assert_eq!(lifted[0].data["undone"], json!(2), "{lifted:?}");
    }

    #[test]
    fn the_relay_never_caches_a_callsite_away() {
        // The interest a callsite gets is the process's, not the layer's: a
        // `never` here would silence the callsite for every other subscriber
        // the process holds — the dch-tui pins' thread-local captures among
        // them. Every callsite is `sometimes`; the rules run at the event.
        static QUIET: tracing::callsite::DefaultCallsite =
            tracing::callsite::DefaultCallsite::new(&QUIET_META);
        static QUIET_META: tracing::Metadata<'static> = tracing::metadata!(
            name: "quiet",
            target: "dch::queue",
            level: tracing::Level::DEBUG,
            fields: &["kind"],
            callsite: &QUIET,
            kind: tracing::metadata::Kind::EVENT
        );
        static LOUD: tracing::callsite::DefaultCallsite =
            tracing::callsite::DefaultCallsite::new(&LOUD_META);
        static LOUD_META: tracing::Metadata<'static> = tracing::metadata!(
            name: "loud",
            target: "dch::queue",
            level: tracing::Level::INFO,
            fields: &["kind"],
            callsite: &LOUD,
            kind: tracing::metadata::Kind::EVENT
        );
        let (handle, _sink) = recorder_at(Detail::Lifecycle, &[]);
        let layer = RelayLayer::new(handle);
        let quiet = Layer::<registry::Registry>::register_callsite(&layer, &QUIET_META);
        assert!(
            quiet.is_sometimes() && !quiet.is_never(),
            "an unadmitted callsite is never cached away: {quiet:?}"
        );
        assert!(
            Layer::<registry::Registry>::register_callsite(&layer, &LOUD_META).is_sometimes(),
            "an admitted one too"
        );
    }

    #[test]
    fn a_content_event_is_admitted_as_a_trace_event() {
        // `dch::content` is a `dch::` target like the rest: an event on it
        // with no catalog kind is a `trace.event`, admitted and lifted —
        // the target the content spans will ride later.
        let (handle, sink) = recorder_at(Detail::Full, &[]);
        let records = relayed(&handle, &sink, || {
            tracing::debug!(target: "dch::content", turns = 1, "a content note");
        });
        let lifted = of_kind(&records, Kind::TraceEvent);
        assert_eq!(lifted.len(), 1, "one record: {records:?}");
        assert_eq!(
            lifted[0].data["target"],
            json!("dch::content"),
            "the target rides: {lifted:?}"
        );
    }
}
