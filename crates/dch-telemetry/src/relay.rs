//! The `tracing` layer that lifts events and spans into records.
//!
//! The crates that emit path events may not depend on this one, so they
//! speak `tracing`, and [`RelayLayer`] is the ear: a layer the binary
//! installs beside the log layer, admitted by target and level, turning
//! each admitted event into one record and each admitted span into an
//! open-and-close pair with the fields recorded inside it.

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
use crate::record::{Kind, Parts};

/// The target prefixes the relay admits.
///
/// Everything dch emits rides `dch::`, and the engine's own spans and
/// forensics ride loopctl's targets; `loopctl::metrics` is deliberately
/// absent, since the metrics layer owns it.
const ADMITTED_TARGETS: [&str; 7] = [
    "dch::",
    "dch_loop::",
    "dch_tools::",
    "dch_tui::",
    "loopctl::engine",
    "loopctl::provider::forensics",
    "loopctl::compact",
];

/// The target whose events are the provider's forensic record.
///
/// loopctl's provider emits its request id and rate-limit state here at
/// `DEBUG`; the relay lifts the whole target into `model.wire` records
/// because those events carry no `kind` field of their own.
const FORENSICS_TARGET: &str = "loopctl::provider::forensics";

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
    name: &'static str,
    target: &'static str,
    fields: Map<String, Value>,
    started: Instant,
}

/// The `tracing` layer that turns admitted events and spans into records
/// through a [`TelemetryHandle`].
///
/// Built by the binary once the configuration is known and installed with
/// the handle the recorder gave it; the policy is read once here, since
/// a recorder's policy does not change under it. A disabled handle makes
/// the layer inert at the callsite: it answers `never` for every target.
pub struct RelayLayer {
    handle: TelemetryHandle,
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
    /// `trace.event` alone, whose shape names it.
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
        let named = fields
            .get("kind")
            .and_then(|kind| kind.as_str())
            .and_then(Kind::from_name);
        if named.is_some() {
            fields.remove("kind");
        }
        let span = span_path(ctx, event);
        match named {
            Some(kind) => (kind, Value::Object(fields), span),
            None if metadata.target().starts_with(FORENSICS_TARGET) => {
                (Kind::ModelWire, Value::Object(fields), span)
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
    fn register_callsite(&self, metadata: &'static Metadata<'static>) -> Interest {
        if self.admits(metadata) {
            Interest::sometimes()
        } else {
            Interest::never()
        }
    }

    fn enabled(&self, metadata: &Metadata<'_>, _ctx: Context<'_, S>) -> bool {
        self.admits(metadata)
    }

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
        self.span_record("open", &state, None, &parent_chain(attrs, &ctx));
        if let Some(span) = ctx.span(id) {
            span.extensions_mut().insert(state);
        }
    }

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

    fn on_event(&self, event: &Event<'_>, ctx: Context<'_, S>) {
        if !self.admits(event.metadata()) {
            return;
        }
        let (kind, data, span) = self.lift(event, &ctx);
        self.offer(kind, data, (!span.is_empty()).then_some(span.as_str()));
    }

    fn on_close(&self, id: Id, ctx: Context<'_, S>) {
        if let Some(span) = ctx.span(&id)
            && let Some(state) = span.extensions_mut().get_mut::<SpanState>()
        {
            let duration_ms = u64::try_from(state.started.elapsed().as_millis()).unwrap_or(0);
            let mut chain: Vec<String> = span
                .scope()
                .from_root()
                .map(|outer| outer.name().to_string())
                .collect();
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
        Some(parent) => parent
            .scope()
            .from_root()
            .map(|span| span.name().to_string())
            .collect(),
        None => ctx.lookup_current().map_or_else(Vec::new, |current| {
            current
                .scope()
                .from_root()
                .map(|span| span.name().to_string())
                .collect()
        }),
    };
    chain.join(" > ")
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
        scope
            .from_root()
            .map(|span| span.name().to_string())
            .collect::<Vec<_>>()
            .join(" > ")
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
/// forensics are kept at `full` and dropped at `lifecycle`, where a
/// `WARN` still lands.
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

/// The visitor that turns an event's or a span's fields into a JSON object.
///
/// Strings, bools and the four number widths land as themselves; anything
/// else lands as its `Debug` spelling; the prompt fields land only when
/// the policy captures prompts.
struct Fields<'a> {
    fields: &'a mut Map<String, Value>,
    policy: &'a ContentPolicy,
}

impl Fields<'_> {
    /// Put one field, behind the prompt gate.
    ///
    /// The one place a field is dropped: a prompt field the policy does
    /// not capture never enters the object, so the scrubber on the
    /// recorder thread never sees it either.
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
fn wide(value: impl Debug, fits: Option<Value>) -> Value {
    fits.unwrap_or_else(|| Value::String(format!("{value:?}")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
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
            Recorder::spawn(options, vec![Box::new(SharedSink(Arc::clone(&sink)))]);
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
        assert_eq!(lifted[0].data["bytes"], json!(3));
        assert_eq!(
            lifted[0].span.as_deref(),
            Some("agent.run"),
            "the path is the envelope's, the one place a reader looks"
        );
        assert!(
            lifted[0].data.get("span").is_none(),
            "and not repeated in the data: {lifted:?}"
        );
        assert_eq!(lifted[0].data["message"], json!("a value was redacted"));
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
        assert_eq!(lifted[0].span.as_deref(), Some("agent.run"));
        assert_eq!(lifted[0].data["level"], json!("WARN"));
        assert_eq!(lifted[0].data["target"], json!("dch::guard"));
        assert_eq!(lifted[0].data["message"], json!("a gate held"));
        assert_eq!(lifted[0].data["fields"]["count"], json!(2));
        assert_eq!(lifted[0].data["span"], json!("agent.run"));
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
            json!("170141183460469231731687303715884105727")
        );
        assert_eq!(lifted[0].data["ratio"], json!("NaN"));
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
            json!("the operator's words")
        );
        assert_eq!(
            opened[1].data["fields"]["system_prompt"],
            json!("the system prompt"),
            "recorded into the span after it opened"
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
        assert_eq!(lifted[0].data["request_id"], json!("req-7"));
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
        assert_eq!(spans[0].data["phase"], json!("open"));
        assert_eq!(spans[1].data["phase"], json!("close"));
        assert_eq!(spans[1].data["name"], json!("agent.run"));
        assert_eq!(spans[1].data["fields"]["outcome"], json!("ok"));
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
        assert_eq!(kept[0].data["model"], json!("m"));

        let (handle, sink) = recorder_at(Detail::Full, &[Capture::Prompts]);
        let captured = relayed(&handle, &sink, event);
        let kept = of_kind(&captured, Kind::GuardRedaction);
        assert_eq!(kept[0].data["query"], json!("the operator's words"));
        assert_eq!(kept[0].data["system_prompt"], json!("the system prompt"));
    }

    #[test]
    fn an_unrelated_target_is_never_enabled() {
        let (handle, sink) = recorder_at(Detail::Full, &[]);
        let layer = RelayLayer::new(handle.clone());
        tracing::subscriber::with_default(registry().with(layer), || {
            assert!(!tracing::enabled!(target: "some::other", Level::DEBUG));
            assert!(tracing::enabled!(target: "dch::guard", Level::DEBUG));
            assert!(tracing::enabled!(target: "dch_loop::todo_nudge", Level::DEBUG));
            assert!(!tracing::enabled!(target: "loopctl::metrics", Level::DEBUG));
        });
        let _report = handle.shutdown(Duration::from_secs(2));
        assert!(sink.records().is_empty(), "nothing was offered");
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
        assert_eq!(opened[0].data["message"], json!("loud"));
    }

    #[test]
    fn a_disabled_handle_makes_the_relay_inert() {
        let layer = RelayLayer::new(TelemetryHandle::default());
        tracing::subscriber::with_default(registry().with(layer), || {
            assert!(!tracing::enabled!(target: "dch::guard", Level::WARN));
            assert!(!tracing::enabled!(target: "dch_loop::todo_nudge", Level::DEBUG));
            assert!(!tracing::enabled!(target: "loopctl::engine", Level::INFO));
            assert!(!tracing::enabled!(target: "loopctl::provider::forensics", Level::DEBUG));
        });

        let (handle, sink) = recorder_at(Detail::Full, &[]);
        let live = RelayLayer::new(handle.clone());
        tracing::subscriber::with_default(registry().with(live), || {
            assert!(tracing::enabled!(target: "dch::guard", Level::DEBUG));
            assert!(!tracing::enabled!(target: "some::other", Level::DEBUG));
        });
        let _report = handle.shutdown(Duration::from_secs(2));
        assert!(sink.records().is_empty(), "nothing was offered");
    }

    #[test]
    fn kind_from_name_is_the_inverse_of_name() {
        for kind in Kind::ALL {
            assert_eq!(Kind::from_name(kind.name()), Some(*kind));
        }
        assert_eq!(Kind::from_name("no.such.kind"), None);
        assert_eq!(Kind::from_name(""), None);
    }
}
