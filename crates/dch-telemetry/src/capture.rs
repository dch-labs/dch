//! The tool capture: a bounded store the capture middleware fills around
//! each tool call and the observer drains when the result arrives.
//!
//! The engine's tool-result callback carries the result's hash and never
//! its text, so the text is taken one layer up — by a middleware in the
//! dispatch pipeline, keyed by call id — and handed over at the result.
//! Nothing here reads the policy: the observer decides what to write, and
//! the recorder scrubs and caps it like every other string.

use std::collections::{HashMap, VecDeque};
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex, PoisonError};

use loopctl::message::{ToolContent, ToolContentPart};
use loopctl::middleware::{ToolDispatchContext, ToolDispatchResult, ToolMiddleware, ToolPipeline};
use serde_json::Value;

/// The most calls the store holds at once; the oldest leaves first.
///
/// A call whose result never arrives — abandoned with the run, or never
/// dispatched by a middleware above the capture that refused it — would
/// otherwise hold its entry for the run's length. The bound keeps a long session's worth of them to a fixed cost,
/// and a result the observer comes for too late finds nothing and says so
/// by its hash alone.
pub const STORE_BOUND: usize = 256;

/// What one call left in the store, from its input to its result.
///
/// Written twice — the input as the dispatch begins, the result as it
/// ends — and read once, by the observer at the result's callback.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Captured {
    /// The turn the call was made in.
    ///
    /// The engine's own number, as the dispatch context carried it.
    pub turn: usize,

    /// The tool's name as the engine spells it.
    ///
    /// The registry's own name, the one the call's record carries too.
    pub tool: String,

    /// The serialized input's length in bytes.
    ///
    /// The input itself is not kept: the observer already has it from the
    /// call's own callback, gated on the same class.
    pub input_bytes: usize,

    /// The result's text, once the call returned; absent until then.
    ///
    /// The content flattened to text and cut at the capture's ceiling; the
    /// recorder scrubs and caps it again before any sink sees it.
    pub result: Option<String>,

    /// The stored result's length in bytes.
    ///
    /// The text as kept, so a result cut at the ceiling reports the cut
    /// length; zero until a result is stored.
    pub result_bytes: usize,

    /// Whether the tool reported the call as failed.
    ///
    /// The dispatch result's own flag, kept so the record can say a text
    /// was an error's without reading it.
    pub is_error: bool,
}

/// The store's entries: the calls by id, and the order they arrived in.
///
/// The map answers a take; the order decides which call the bound evicts,
/// since a map's own order is nothing a reader should rely on.
#[derive(Debug, Default)]
struct Entries {
    /// The calls by their id.
    ///
    /// Keyed by the call id the model gave, so a result finds its call.
    calls: HashMap<String, Captured>,

    /// The call ids in arrival order, oldest first.
    ///
    /// What the bound evicts by: the front is the oldest call.
    order: VecDeque<String>,
}

impl Entries {
    /// Put one call's entry in, evicting the oldest when the bound is
    /// reached.
    ///
    /// A call already present keeps its place in the order, so a retry
    /// never costs another call its entry.
    fn insert(&mut self, call_id: &str, captured: Captured) {
        if !self.calls.contains_key(call_id) {
            if self.calls.len() >= STORE_BOUND
                && let Some(oldest) = self.order.pop_front()
            {
                self.calls.remove(&oldest);
            }
            self.order.push_back(call_id.to_string());
        }
        self.calls.insert(call_id.to_string(), captured);
    }
}

/// The capture store: one entry per tool call, from its input to its
/// result, shared between the capture middleware and the observer.
///
/// Both sides run on the engine's thread, one before and after the tool,
/// the other at the result's callback, so the store is a short mutex and
/// never a channel: the observer's `take` is a lookup and a removal, and
/// nothing waits on anything.
#[derive(Debug, Default)]
pub struct CaptureStore {
    entries: Mutex<Entries>,
}

impl CaptureStore {
    /// An empty store, holding no call.
    ///
    /// Shared between one capture middleware and one observer as an `Arc`,
    /// both made by the same attach.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Note a call's input as the dispatch begins.
    ///
    /// A retried call replaces its own earlier entry, since the engine
    /// reuses the call id; the entry is then waiting for its result.
    pub fn record_input(&self, call_id: &str, turn: usize, tool: &str, input: &Value) {
        let spelled = input.to_string();
        self.locked().insert(
            call_id,
            Captured {
                turn,
                tool: tool.to_string(),
                input_bytes: spelled.len(),
                result: None,
                result_bytes: 0,
                is_error: false,
            },
        );
    }

    /// Note a call's result as the dispatch ends.
    ///
    /// The text is the content flattened and cut at the capture's ceiling,
    /// as the middleware keeps it; a call the store no longer holds — one
    /// evicted while the tool ran — is left unrecorded rather than
    /// resurrected, since its input's turn and tool are gone with it.
    pub fn record_result(&self, call_id: &str, result: &str, is_error: bool) {
        let mut entries = self.locked();
        if let Some(captured) = entries.calls.get_mut(call_id) {
            captured.result = Some(result.to_string());
            captured.result_bytes = result.len();
            captured.is_error = is_error;
        }
    }

    /// Take a call's entry away, once.
    ///
    /// The observer's read at the result's callback: a second ask for the
    /// same call finds nothing, so a result is written once however many
    /// times the callback might fire.
    pub fn take(&self, call_id: &str) -> Option<Captured> {
        let mut entries = self.locked();
        entries.order.retain(|id| id != call_id);
        entries.calls.remove(call_id)
    }

    /// How many calls the store holds, results taken and pending alike.
    ///
    /// Never past [`STORE_BOUND`]; the figure a test reads to see the bound
    /// hold.
    #[must_use]
    pub fn len(&self) -> usize {
        self.locked().calls.len()
    }

    /// Whether the store holds no call.
    ///
    /// True of a fresh store and of one every entry of which was taken.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// The entries, a poisoned lock notwithstanding.
    ///
    /// The store is rebuilt from the next call's input, as every other
    /// guarded state in the crate is; a panic in the middleware must not
    /// take the run down with it.
    fn locked(&self) -> std::sync::MutexGuard<'_, Entries> {
        self.entries.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// The middleware that fills the store around each tool call.
///
/// Registered by the binary on every runner it builds, beside the
/// observer that drains the store; it never alters the call, its input or
/// its result, and it sees what the pipeline hands it — the output as the
/// layers inside returned it.
pub struct CaptureMiddleware {
    /// The store the middleware fills.
    ///
    /// Shared with the observer that drains it, as the one attach made them.
    store: Arc<CaptureStore>,

    /// The most bytes of a result's text the capture keeps.
    ///
    /// The host's figure: the binary gives four of the recorder's field
    /// caps, so the recorder's marker describes a text the capture kept whole.
    ceiling: usize,
}

impl CaptureMiddleware {
    /// The middleware over `store`, keeping at most `ceiling` bytes of a
    /// result's text.
    ///
    /// The ceiling is the host's to set: the binary gives it four of the
    /// recorder's field caps, so the recorder's marker points into a text
    /// the capture kept whole.
    #[must_use]
    pub fn new(store: Arc<CaptureStore>, ceiling: usize) -> Self {
        Self { store, ceiling }
    }
}

impl ToolMiddleware for CaptureMiddleware {
    fn name(&self) -> &'static str {
        "telemetry-capture"
    }

    /// Record the call on both sides of the tool and pass everything
    /// through unchanged.
    ///
    /// The input before the inner pipeline runs, the result after it
    /// returns; the call id is read before the await since the context
    /// moves into the pipeline, and the result is returned as it came.
    fn dispatch<'a>(
        &'a self,
        ctx: &'a mut ToolDispatchContext,
        next: &'a ToolPipeline,
    ) -> Pin<Box<dyn Future<Output = ToolDispatchResult> + Send + 'a>> {
        Box::pin(async move {
            let call_id = ctx.call_id.clone();
            self.store
                .record_input(&call_id, ctx.turn_number, &ctx.tool_name, &ctx.input);
            let result = next.dispatch(ctx).await;
            let kept = content_prefix(&result.output, self.ceiling);
            self.store.record_result(&call_id, &kept, result.is_error);
            result
        })
    }
}

/// A dispatch result's content flattened to text, no further than `ceiling`.
///
/// Multipart content joins its text parts with newlines, and an image
/// stands in as a named placeholder, so a reader can tell the record holds
/// everything the tool returned and what shape it had. The display
/// capture's own flattening, kept apart because the crates may not share
/// it. Only the prefix within `ceiling` is ever built: a plain text is
/// borrowed and cut, and a multipart is joined part by part until the
/// budget runs out, so a result far over the ceiling — megabytes from a
/// tool that does not know better — is never copied whole to keep a few
/// kilobytes of it.
fn content_prefix(content: &ToolContent, ceiling: usize) -> String {
    match content {
        ToolContent::Text(text) => cut_at(text, ceiling).to_owned(),
        ToolContent::Multipart(parts) => {
            let mut kept = String::new();
            for (index, part) in parts.iter().enumerate() {
                let separator = usize::from(index > 0);
                if kept.len().saturating_add(separator) >= ceiling {
                    break;
                }
                if index > 0 {
                    kept.push('\n');
                }
                let shown = match part {
                    ToolContentPart::Text { text } => text.as_str(),
                    ToolContentPart::Image { .. } => "[image]",
                };
                let remaining = ceiling.saturating_sub(kept.len());
                kept.push_str(cut_at(shown, remaining));
                if shown.len() > remaining {
                    // A part clipped or unfittable ends the join: a later
                    // part appended after it would make the kept text no
                    // prefix of the whole, which a reader compares it with.
                    break;
                }
            }
            kept
        }
    }
}

/// `text` cut to at most `ceiling` bytes, back to a character boundary.
///
/// The whole text when it fits; otherwise its leading bytes, cut back to
/// a boundary so no character is split — the recorder's own cut, on a
/// wider allowance, since the recorder caps the record's field again.
fn cut_at(text: &str, ceiling: usize) -> &str {
    let mut cut = ceiling.min(text.len());
    while !text.is_char_boundary(cut) {
        cut = cut.saturating_sub(1);
    }
    &text[..cut]
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use loopctl::engine::{BareLoop, Loop, RunConfig};
    use loopctl::managers::LoopManagers;
    use loopctl::middleware::ToolPipelineBuilder;
    use loopctl::testing::{MockApiClient, MockTool};
    use loopctl::tool::ToolRegistry;
    use serde_json::json;

    use super::*;
    use crate::test_support::{text_turn, tool_turn};

    fn input() -> Value {
        json!({ "command": "echo hi" })
    }

    #[test]
    fn the_capture_records_input_bytes_and_the_result_text_per_call_id() {
        // Two calls with different ids: each `take` hands back that call's
        // own entry once — its input's length from the input, its text from
        // the result — and then nothing, so a result is written once.
        let store = CaptureStore::new();
        store.record_input("call_1", 1, "Bash", &input());
        store.record_input(
            "call_2",
            1,
            "Bash",
            &json!({ "command": "echo looooooooooong" }),
        );
        store.record_result("call_1", "hi", false);
        store.record_result("call_2", "boom", true);
        let first = store.take("call_1").expect("the first call");
        assert_eq!(first.turn, 1, "the turn the call was made in");
        assert_eq!(first.tool, "Bash", "the tool's name");
        assert_eq!(
            first.input_bytes,
            input().to_string().len(),
            "the input's serialized length, taken before the tool ran"
        );
        assert_eq!(first.result.as_deref(), Some("hi"), "the result's text");
        assert_eq!(first.result_bytes, 2, "the result's length in bytes");
        assert!(!first.is_error, "a successful result is not an error");
        let second = store.take("call_2").expect("the second call");
        assert_eq!(
            second.result.as_deref(),
            Some("boom"),
            "the failed call's text is kept too"
        );
        assert!(second.is_error, "and marked as the error it was");
        assert!(
            second.input_bytes > first.input_bytes,
            "each call's own input length"
        );
        assert_eq!(store.take("call_1"), None, "taken once");
        assert_eq!(
            store.take("call_2"),
            None,
            "the second call too is taken once"
        );
        assert!(store.is_empty(), "nothing stays once every call was taken");
    }

    #[test]
    fn the_capture_store_is_bounded() {
        // Three hundred inputs and no results: the store holds the newest
        // 256 and the oldest id is gone, so a tool whose result never
        // comes cannot grow it.
        let store = CaptureStore::new();
        for index in 0..300 {
            store.record_input(&format!("call_{index}"), 1, "Bash", &input());
        }
        assert_eq!(
            store.len(),
            STORE_BOUND,
            "the store never grows past its bound"
        );
        assert_eq!(store.take("call_0"), None, "the oldest left first");
        assert_eq!(
            store.take("call_43"),
            None,
            "and so is every id before the 45th"
        );
        assert!(
            store.take("call_44").is_some(),
            "the 45th is the oldest kept"
        );
        assert!(store.take("call_299").is_some(), "the newest stays");
    }

    #[test]
    fn a_multipart_result_keeps_only_the_prefix_within_the_ceiling() {
        // Multipart content is joined part by part until the ceiling runs
        // out: the separators and the image's placeholder stand as they
        // would in the whole text, and nothing past the ceiling is built —
        // a plain text is borrowed and cut, never copied whole to keep a
        // prefix of it.
        use loopctl::message::ImageSource;
        let content = ToolContent::Multipart(vec![
            ToolContentPart::Text {
                text: "aaaa".to_owned(),
            },
            ToolContentPart::Text {
                text: "bbbb".to_owned(),
            },
            ToolContentPart::Image {
                source: ImageSource::new_base64("image/png", "AAAA"),
            },
            ToolContentPart::Text {
                text: "cccc".to_owned(),
            },
        ]);
        assert_eq!(
            content_prefix(&content, 12),
            "aaaa\nbbbb\n[i",
            "the separators, then the placeholder cut at the ceiling"
        );
        assert_eq!(
            content_prefix(&content, 1_024),
            "aaaa\nbbbb\n[image]\ncccc",
            "the whole text when it fits"
        );
        let huge = "x".repeat(1_048_576);
        let plain = ToolContent::Text(huge);
        let skipped = ToolContent::Multipart(vec![
            ToolContentPart::Text {
                text: "ab".to_owned(),
            },
            ToolContentPart::Text {
                text: "€".to_owned(),
            },
            ToolContentPart::Text {
                text: "z".to_owned(),
            },
        ]);
        assert_eq!(
            content_prefix(&skipped, 5),
            "ab\n",
            "a part too wide for what remains ends the join: nothing after it is appended"
        );
        assert_eq!(
            content_prefix(&plain, 64).len(),
            64,
            "a plain text cut to the ceiling"
        );
    }

    #[test]
    fn an_oversized_result_is_cut_at_the_capture_ceiling() {
        // A result far over the capture's ceiling is kept only up to it —
        // the ceiling is four field caps, so a 16 KiB cap keeps 64 KiB of a
        // 1 MiB result — and the cut lands on a character boundary.
        let store = Arc::new(CaptureStore::new());
        let middleware = CaptureMiddleware::new(Arc::clone(&store), 16_384 * 4);
        assert_eq!(
            middleware.name(),
            "telemetry-capture",
            "the middleware's name in the chain"
        );
        let megabyte = "x".repeat(1_048_576);
        store.record_input("call_1", 1, "Bash", &input());
        store.record_result("call_1", cut_at(&megabyte, 16_384 * 4), false);
        let kept = store
            .take("call_1")
            .expect("the call")
            .result
            .expect("the result");
        assert_eq!(kept.len(), 65_536, "four field caps, not a megabyte");
        // Three bytes each, so the ceiling falls inside a character and the
        // cut steps back to the boundary before it.
        let multibyte = "€".repeat(30_000);
        assert_eq!(
            cut_at(&multibyte, 65_536).len(),
            65_535,
            "cut back to a boundary"
        );
        assert_eq!(
            cut_at("short", 65_536),
            "short",
            "a fitting text is kept whole"
        );
    }

    #[test]
    fn a_retried_call_replaces_its_own_entry_and_an_evicted_one_is_not_resurrected() {
        // The engine reuses a call id on retry: the second input replaces
        // the first in place. A result for a call the store no longer
        // holds is dropped rather than brought back without its input.
        let store = CaptureStore::new();
        store.record_input("call_1", 1, "Bash", &input());
        store.record_input("call_1", 2, "Bash", &json!({ "command": "echo again" }));
        assert_eq!(
            store.len(),
            1,
            "the retry replaces the first input in place"
        );
        assert_eq!(
            store.take("call_1").expect("kept once").turn,
            2,
            "the retry's turn"
        );
        store.record_result("call_gone", "late", false);
        assert_eq!(
            store.take("call_gone"),
            None,
            "a result for a call the store no longer holds is dropped"
        );
        assert!(store.is_empty(), "the late result was not kept either");
    }

    #[test]
    fn multipart_content_joins_its_text_and_names_its_images() {
        // A tool's multipart result is flattened for the record: its text
        // parts in order, joined by newlines, and an image part a named
        // placeholder — the reader can tell the record holds everything the
        // tool returned and what shape it had.
        use loopctl::message::ImageSource;
        let content = ToolContent::Multipart(vec![
            ToolContentPart::Text {
                text: "the first part".to_string(),
            },
            ToolContentPart::Image {
                source: ImageSource::new_base64("image/png", "AAAA"),
            },
            ToolContentPart::Text {
                text: "the last part".to_string(),
            },
        ]);
        assert_eq!(
            content_prefix(&content, 1_024),
            "the first part\n[image]\nthe last part",
            "text parts joined, the image named"
        );
        assert_eq!(
            content_prefix(&ToolContent::Text("plain".to_string()), 1_024),
            "plain",
            "a plain text result is its own text"
        );
        assert_eq!(
            content_prefix(&ToolContent::Multipart(Vec::new()), 1_024),
            "",
            "and empty multipart content flattens to nothing"
        );
    }

    #[tokio::test]
    async fn the_middleware_keeps_at_most_its_ceiling_of_a_result_the_tool_returns() {
        // Through the engine, as the binary runs it: the middleware in the
        // pipeline with a small ceiling, and a tool whose result is far over
        // it. The dispatch is the one production site that applies the
        // ceiling, and nothing else trims the text here — no recorder, no
        // field cap — so the store holds exactly the ceiling after the run.
        let store = Arc::new(CaptureStore::new());
        let ceiling = 4_096;
        let capture = CaptureMiddleware::new(Arc::clone(&store), ceiling);
        let registry = ToolRegistry::new();
        registry.register(MockTool::new("echo", "a long result").with_result(&"x".repeat(300_000)));
        let client =
            MockApiClient::new("test-model").with_responses(vec![tool_turn(), text_turn()]);
        let mut engine = BareLoop::new_with_managers(
            Arc::new(client),
            registry,
            loopctl::config::SessionConfig::default(),
            LoopManagers::new(),
        );
        engine
            .set_pipeline(ToolPipelineBuilder::new().with_middleware(capture))
            .expect("the pipeline sets");
        let run = engine.run("say hi", &RunConfig::default()).await;
        assert!(
            run.is_ok(),
            "the run completes over the mock: {:?}",
            run.as_ref().err()
        );
        let kept = store
            .take("call_1")
            .expect("the capture holds the call")
            .result
            .expect("the result's text");
        assert_eq!(
            kept.len(),
            ceiling,
            "the dispatch cut the result at its own ceiling"
        );
    }
}
