//! A subscriber for pins that read what a module tells the telemetry relay.
//!
//! The relay itself lives in the telemetry crate; a pin that needs to see
//! an emitter's event keeps it here instead, on the calling thread, for as
//! long as the returned guard stands.

use std::sync::{Arc, Mutex};

/// One event as the subscriber kept it.
///
/// The event's target and its fields, every value as the recording spelled
/// it — strings verbatim, numbers and debug text in their own forms — kept
/// so a pin can read what an emitter told the relay without the relay.
#[derive(Debug, Clone)]
pub struct Captured {
    /// The `dch::` area the event was emitted on.
    ///
    /// The target the emitter's macro named, verbatim, which is how a pin
    /// tells one emitter's events from another's.
    target: String,

    /// The fields in recording order, each with its name.
    ///
    /// Pairs of a field's name and its value as text, in the order the
    /// recording visited them; a pin reads one by name or scans them all.
    fields: Vec<(String, String)>,
}

impl Captured {
    /// The record kind the event named, when it named one.
    ///
    /// Reads the `kind` field, which the path events carry; an event the
    /// relay lifts whole — a todo nudge, a wire forensics line — has none
    /// and answers `None`.
    #[must_use]
    pub fn kind(&self) -> Option<&str> {
        self.field("kind")
    }

    /// The event's target.
    ///
    /// The `dch::` area the emitter named, as kept at recording time.
    #[must_use]
    pub fn target(&self) -> &str {
        &self.target
    }

    /// A field's value by name.
    ///
    /// The first field of that name in recording order, as text; `None`
    /// when the event carried no field of that name.
    #[must_use]
    pub fn field(&self, name: &str) -> Option<&str> {
        self.fields
            .iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.as_str())
    }

    /// Every recorded value, in order.
    ///
    /// The values alone, in recording order and without their names, for a
    /// pin that scans them all.
    pub fn values(&self) -> impl Iterator<Item = &str> {
        self.fields.iter().map(|(_, value)| value.as_str())
    }
}

/// The events kept so far, on the calling thread.
///
/// A pin's own record of what the emitters it drove told the subscriber,
/// held behind a mutex because `tracing` hands an event over on the
/// recording thread while the pin reads from its own.
#[derive(Debug, Default)]
pub struct Recorder {
    /// The events in the order they arrived.
    ///
    /// Behind a lock because a subscriber must be `Send + Sync` to stand
    /// as a thread's default, and the lock lets the pin read a snapshot
    /// while recording goes on; a poisoned lock is taken rather than
    /// propagated, since one panicking test must not silence the pins that
    /// follow it.
    events: Mutex<Vec<Captured>>,

    /// The spans in the order they opened, each with the fields it was
    /// created with.
    ///
    /// Behind the same lock's discipline as the events: a span's opening
    /// fields are what a pin reads to know what an emitter put on a span
    /// rather than on an event.
    spans: Mutex<Vec<Captured>>,
}

impl Recorder {
    /// Every event kept so far, oldest first.
    ///
    /// A snapshot: the events are cloned out under the lock, so the pin
    /// reads a stable vector while recording may go on.
    #[must_use]
    pub fn events(&self) -> Vec<Captured> {
        self.events
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// The events that named `kind`, oldest first.
    ///
    /// The subset of [`Recorder::events`] whose `kind` field equals the
    /// argument — the usual way a pin asks for one emitter's events.
    #[must_use]
    pub fn of_kind(&self, kind: &str) -> Vec<Captured> {
        self.events()
            .into_iter()
            .filter(|event| event.kind() == Some(kind))
            .collect()
    }

    /// Every span opened so far with the fields it was created with, oldest first.
    ///
    /// A snapshot, as [`Recorder::events`]: the span's target and the
    /// fields its macro named, and nothing recorded into it after it
    /// opened — the opening is where an emitter states a span's content.
    #[must_use]
    pub fn spans(&self) -> Vec<Captured> {
        self.spans
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }
}

/// A dispatcher every capture registers once and nothing drops.
///
/// The interest a callsite is given at its first hit is cached for the
/// whole process, and `tracing` takes it from the calling thread's own
/// default while one dispatcher is registered — so a test that drove an
/// emitter with no subscriber would answer `never` for that callsite, and
/// silence it for every later pin on every thread. The anchor is
/// registered by its construction — `Dispatch::new` enters the registry —
/// and kept in the static for the process, so the list is read from the
/// first capture on; every dispatcher's answer is in the AND, the anchor's
/// `always` and each recorder's own — `always` too, since a recorder's
/// `enabled` is true and the trait's default derives the answer from it.
static ANCHOR: std::sync::OnceLock<tracing::Dispatch> = std::sync::OnceLock::new();

/// The anchor's subscriber.
///
/// Interested in every callsite and recording nothing: its only office is
/// to be registered, so the registry's interest decisions are read from a
/// list rather than from the calling thread's single default.
struct Anchor;

impl tracing::Subscriber for Anchor {
    fn register_callsite(
        &self,
        _metadata: &'static tracing::Metadata<'static>,
    ) -> tracing::subscriber::Interest {
        tracing::subscriber::Interest::always()
    }

    fn enabled(&self, _metadata: &tracing::Metadata<'_>) -> bool {
        false
    }

    fn new_span(&self, _span: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        tracing::span::Id::from_u64(1)
    }

    fn record(&self, _span: &tracing::span::Id, _values: &tracing::span::Record<'_>) {}

    fn record_follows_from(&self, _span: &tracing::span::Id, _follows: &tracing::span::Id) {}

    fn event(&self, _event: &tracing::Event<'_>) {}

    fn enter(&self, _span: &tracing::span::Id) {}

    fn exit(&self, _span: &tracing::span::Id) {}
}

/// Keep every event the calling thread emits until the guard drops.
///
/// The anchor registered first, so the recorder's registration makes the
/// registry plural and every later interest decision reads the list; the
/// recorder registered, the callsites' interest is rebuilt once more so a
/// callsite first hit while nothing was alive is answered again.
///
/// A current-thread tool: the default is the thread's own, so a task
/// `tokio::spawn`ed under the guard records only on a `new_current_thread`
/// runtime — the shape `#[tokio::test]` builds, and the only one the pins
/// here run on — where the task runs on the capturing thread. A
/// multi-thread runtime's workers carry no default, and an event first
/// emitted there reaches no recorder.
pub fn capture() -> (Arc<Recorder>, tracing::subscriber::DefaultGuard) {
    ANCHOR.get_or_init(|| tracing::Dispatch::new(Anchor));
    let recorder = Arc::new(Recorder::default());
    let guard = tracing::subscriber::set_default(Arc::clone(&recorder));
    tracing::callsite::rebuild_interest_cache();
    (recorder, guard)
}

impl tracing::Subscriber for Recorder {
    fn enabled(&self, _metadata: &tracing::Metadata<'_>) -> bool {
        true
    }

    fn new_span(&self, span: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        let mut spans = self
            .spans
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        spans.push(Captured {
            target: span.metadata().target().to_string(),
            fields: Vec::new(),
        });
        if let Some(kept) = spans.last_mut() {
            span.record(&mut Fields(&mut kept.fields));
        }
        tracing::span::Id::from_u64(1)
    }

    fn record(&self, _span: &tracing::span::Id, _values: &tracing::span::Record<'_>) {}

    fn record_follows_from(&self, _span: &tracing::span::Id, _follows: &tracing::span::Id) {}

    fn event(&self, event: &tracing::Event<'_>) {
        let mut events = self
            .events
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        events.push(Captured {
            target: event.metadata().target().to_string(),
            fields: Vec::new(),
        });
        let Some(kept) = events.last_mut() else {
            return;
        };
        event.record(&mut Fields(&mut kept.fields));
    }

    fn enter(&self, _span: &tracing::span::Id) {}

    fn exit(&self, _span: &tracing::span::Id) {}
}

/// The field visitor.
///
/// Keeps each value as the recording spelled it — a string verbatim, a
/// number or a debug value in its own text form — under its field's name,
/// so a pin reads what the emitter wrote rather than a re-rendering.
struct Fields<'a>(&'a mut Vec<(String, String)>);

impl tracing::field::Visit for Fields<'_> {
    fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
        self.put(field, value.to_string());
    }

    fn record_bool(&mut self, field: &tracing::field::Field, value: bool) {
        self.put(field, value.to_string());
    }

    fn record_i64(&mut self, field: &tracing::field::Field, value: i64) {
        self.put(field, value.to_string());
    }

    fn record_u64(&mut self, field: &tracing::field::Field, value: u64) {
        self.put(field, value.to_string());
    }

    fn record_f64(&mut self, field: &tracing::field::Field, value: f64) {
        self.put(field, value.to_string());
    }

    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
        self.put(field, format!("{value:?}"));
    }
}

impl Fields<'_> {
    /// Keep one field under its name.
    ///
    /// Every `record_*` of the visitor ends here: the name as the field
    /// spells it, the value as text, appended in visiting order.
    fn put(&mut self, field: &tracing::field::Field, value: String) {
        self.0.push((field.name().to_string(), value));
    }
}
#[cfg(test)]
mod tests {
    use super::capture;

    #[test]
    fn a_callsite_first_hit_on_a_bare_thread_is_still_recorded_by_a_live_capture() {
        // The interest a callsite is given at its first hit is cached for
        // the whole process, and a singular registry takes it from the
        // calling thread's own default. So a callsite first hit on a thread
        // with no subscriber would be cached `never` — and a capture alive
        // on another thread would never see its own later emission there.
        // The anchor keeps the registry plural, so the interest is read from
        // the list instead, and the live capture records what it should.
        // Run alone, this is the anchor's proof; under a parallel binary
        // other captures may keep the registry plural without it.
        fn emit() {
            tracing::debug!(target: "dch::event_capture", kind = "pin.probe", "one callsite");
        }
        let (recorder, _guard) = capture();
        let bare = std::thread::spawn(emit);
        bare.join().expect("the bare thread emits and ends");
        emit();
        let kept = recorder.of_kind("pin.probe");
        assert_eq!(
            kept.len(),
            1,
            "the live capture's own emission at a callsite first hit elsewhere: {kept:?}"
        );
    }

    #[test]
    fn a_span_is_kept_with_the_fields_it_opened_with() {
        // A span is no event, and the events stay the events': the pin that
        // asks where an emitter put its content reads the span's opening
        // fields here and finds nothing of it among the events.
        let (recorder, _guard) = capture();
        let span = tracing::debug_span!(
            target: "dch::event_capture",
            "pin.carrier",
            prompt = "kept on the span"
        );
        drop(span);
        let spans = recorder.spans();
        assert_eq!(spans.len(), 1, "the span, kept: {spans:?}");
        assert_eq!(spans[0].target(), "dch::event_capture", "{spans:?}");
        assert_eq!(
            spans[0].field("prompt"),
            Some("kept on the span"),
            "with the fields it opened with: {spans:?}"
        );
        assert!(
            recorder.events().is_empty(),
            "and nothing of it as an event: {:?}",
            recorder.events()
        );
    }

    #[tokio::test]
    async fn an_event_inside_a_spawned_task_is_recorded_while_the_capture_stands() {
        // `#[tokio::test]` is a current-thread runtime: the task runs on
        // the thread whose default is the recorder, so the event it emits
        // is kept — the shape every pin that captures through a spawn
        // relies on, and the limit the helper's doc names: on a
        // multi-thread runtime the worker threads carry no default.
        let (recorder, _guard) = capture();
        tokio::spawn(async {
            tracing::debug!(
                target: "dch::event_capture",
                kind = "pin.spawned",
                "from a task"
            );
        })
        .await
        .expect("the task ends");
        assert_eq!(
            recorder.of_kind("pin.spawned").len(),
            1,
            "recorded on the capturing thread: {:?}",
            recorder.events()
        );
    }
}
