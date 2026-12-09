//! The wire tap: the bytes of every provider exchange, as records.
//!
//! [`WireRecorder`] is the `WireTap` dch installs on loopctl's clients — the
//! seam the `wire-tap` feature opens — and turns what it sees into the
//! three `model.wire_*` records: the request head and body as they left,
//! the response's head, and the body as it arrived, streamed frames
//! coalesced. It gates itself twice, on the policy's `wire` class and on
//! the kind's detail, before anything is built; credential headers and
//! key-like query values are redacted upstream before they reach it, a
//! `Bearer` token or a bare `sk-` key in a body is removed here, and the
//! recorder's scrub runs on whatever is queued — the redaction of last
//! resort.

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use loopctl::provider::wire::{
    WireChunk, WireExchange, WireExchangeId, WireHeader, WireRequestHead, WireResponseHead, WireTap,
};
use regex::Regex;
use serde_json::{Map, Value, json};

use crate::config::Capture;
use crate::handle::TelemetryHandle;
use crate::record::{Kind, Parts};
use crate::redact::BARE_KEY_PATTERN;

/// How long a chunk window stays open.
///
/// Closed by the first chunk after it, never by a timer of its own.
const CHUNK_WINDOW: Duration = Duration::from_millis(250);

/// The most one `model.wire_chunk` record carries.
///
/// In bytes of frame text; a frame past it is written in pieces.
const CHUNK_BYTES: usize = 4096;

/// Whether `byte` can be part of a credential after its prefix.
///
/// The characters both patterns admit; anything else — a quote, a space,
/// a newline — ends the credential, so a prefix whose run reaches the
/// buffer's end may continue in the next frame, and one followed by such a
/// byte is complete here. The same set as the patterns, so a hold and a
/// scrub always agree on where a credential ends.
fn credential_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || b"._~+/=-".contains(&byte)
}

/// A `Bearer` token's shape.
///
/// The scheme, a space, then sixteen or more token characters — the
/// `b64token` grammar, letters and digits beside `-._~+/` and `=` — so a
/// token of dot-separated segments, a JWT's three, is matched whole. A
/// pattern that stopped at the first dot scrubbed the first segment and
/// left the rest of the token in the record.
const BEARER_PATTERN: &str = r"Bearer [A-Za-z0-9._~+/=-]{16,}";

/// The most a flush holds back as a possible credential.
///
/// No credential is this long; a run of credential bytes that reaches past
/// it is text — a frame of one character repeated, a base64 blob — and is
/// emitted, scrubbed by the patterns, with only the last of it still held
/// for a prefix that may start there. Without the bound, a frame whose
/// bytes were all credential bytes stayed in the buffer for the whole
/// exchange while later frames extended it, and every flush walked it again
/// under the tap's one lock.
const MAX_CREDENTIAL_BYTES: usize = 8192;

/// What a credential scrubbed here reads as.
///
/// Lower case, to stand apart from upstream's `[REDACTED]` of a header or a
/// query value: that one never had a value to show, this one had one.
const REDACTED: &str = "[redacted]";

/// The response headers whose values a record keeps, by prefix.
///
/// The rate-limit family. With [`RESPONSE_VALUE_NAMES`], the whole of what
/// a response record shows of its headers: every other name is recorded
/// with a `null` value — the header's presence, never its content.
const RESPONSE_VALUE_PREFIXES: [&str; 1] = ["x-ratelimit-"];
const RESPONSE_VALUE_NAMES: [&str; 3] = ["retry-after", "x-request-id", "request-id"];

/// The wire tap dch installs, writing the three wire records.
///
/// Built over a live handle, whose field cap bounds a body; installed on a
/// runner builder with `with_wire_tap` and on the title request's client
/// by the binary. A handle whose policy does not capture the `wire` class,
/// or whose detail is below `Full`, makes a tap that writes nothing.
pub struct WireRecorder {
    /// The handle every wire record goes through.
    ///
    /// Cheap to clone, and the only way out: the tap never touches a sink
    /// or the recorder thread, and with a disabled handle it writes nothing.
    handle: TelemetryHandle,

    /// The longest body the tap keeps, in bytes.
    ///
    /// The handle's field cap as it stood when the tap was built; a request
    /// body over it is cut back to a character boundary and marked.
    max_field_bytes: usize,

    /// The `Bearer` token pattern, compiled once.
    ///
    /// `None` only if the constant pattern failed to compile, which leaves
    /// a token in a body to the recorder's scrub.
    bearer: Option<Regex>,

    /// The bare provider-key pattern, compiled once.
    ///
    /// `None` only if the constant pattern failed to compile; the recorder's
    /// own set carries the same pattern besides.
    bare_key: Option<Regex>,

    /// The coalescer's per-exchange state.
    ///
    /// Keyed by the exchange's id; an exchange without one has nothing
    /// pending.
    exchanges: Mutex<HashMap<WireExchangeId, ExchangeState>>,
}

/// One exchange's pending chunk record.
///
/// The frames since the last flush, under the event name the record will
/// carry, with the window's opening time.
struct ExchangeState {
    /// The frames buffered since the last flush.
    ///
    /// Raw frame bytes, as they arrived — a held tail of the last flush among
    /// them; made text and scrubbed at the flush, whole, before any split.
    buffer: Vec<u8>,
    /// The SSE event name the pending record carries.
    ///
    /// The latest frame's name: a window holds frames of one kind in
    /// practice, and a reader sees the name the frames had.
    event: String,
    /// How many frames opened in the pending window.
    ///
    /// The record's `coalesced` figure, repeated on every piece of a split
    /// window; a reader counts an exchange's frames over its records with
    /// `piece == 0`.
    frames: usize,
    /// When the pending window opened, with its first frame.
    ///
    /// `None` while nothing is pending; the next frame after
    /// [`CHUNK_WINDOW`] from it flushes the window first.
    opened: Option<Instant>,
    /// Whether an oversized credential was dropped at its place and its
    /// continuation is being dropped.
    ///
    /// Set when a flush redacted a run past [`MAX_CREDENTIAL_BYTES`]; the
    /// credential's further bytes — every credential byte until one that
    /// ends it — are dropped as they arrive, so a token the bound could not
    /// hold whole is never written as a fragment the patterns cannot see.
    suppressing: bool,
}

impl ExchangeState {
    fn new(event: &str) -> Self {
        Self {
            buffer: Vec::new(),
            event: event.to_owned(),
            frames: 0,
            opened: None,
            suppressing: false,
        }
    }
}

impl WireRecorder {
    /// A tap over `handle`, capping a body at the handle's field cap.
    ///
    /// The cap is read once, at the build: the handle's at that moment.
    #[must_use]
    pub fn new(handle: TelemetryHandle) -> Self {
        let max_field_bytes = handle.max_field_bytes();
        Self {
            handle,
            max_field_bytes,
            bearer: Regex::new(BEARER_PATTERN).ok(),
            bare_key: Regex::new(BARE_KEY_PATTERN).ok(),
            exchanges: Mutex::new(HashMap::new()),
        }
    }

    /// Whether a record of `kind` may be written.
    ///
    /// The policy captures the `wire` class and the detail admits the kind —
    /// the recorder's policy, fixed for its life, read before every record so
    /// nothing is built or queued for a kind it does not admit.
    fn gated(&self, kind: Kind) -> bool {
        self.handle.policy().captures(Capture::Wire) && self.handle.records(kind)
    }

    /// The bytes as text.
    ///
    /// Lossy UTF-8, a `Bearer` token and a bare `sk-` key removed; the
    /// recorder's scrub runs on the result besides.
    fn text(&self, bytes: &[u8]) -> String {
        let lossy = String::from_utf8_lossy(bytes);
        let mut scrubbed = lossy.into_owned();
        if let Some(bearer) = &self.bearer {
            scrubbed = bearer
                .replace_all(&scrubbed, format!("Bearer {REDACTED}"))
                .into_owned();
        }
        if let Some(bare_key) = &self.bare_key {
            scrubbed = bare_key.replace_all(&scrubbed, REDACTED).into_owned();
        }
        scrubbed
    }

    /// `text` cut to the field cap at a character boundary.
    ///
    /// Answered with whether it was cut.
    fn capped(&self, text: String) -> (String, bool) {
        if text.len() <= self.max_field_bytes {
            return (text, false);
        }
        let mut end = self.max_field_bytes;
        while !text.is_char_boundary(end) {
            end = end.saturating_sub(1);
        }
        (text[..end].to_owned(), true)
    }

    /// Queue one wire record.
    ///
    /// The span entered at the moment rides by name alone — the tap sees
    /// the innermost entered span, not the chain the relay reads from the
    /// registry; the exchange id joins an exchange's records either way.
    fn queue(&self, kind: Kind, data: Value) {
        let span = tracing::Span::current();
        let span_name = (!span.is_none())
            .then(|| span.metadata().map(|metadata| metadata.name().to_owned()))
            .flatten();
        let _recorded = self.handle.record(Parts {
            kind,
            turn: None,
            call_id: None,
            span: span_name.as_deref(),
            data,
        });
    }

    /// The headers as a record carries them.
    ///
    /// Every name; the value only where `keep` says so, `null` for the rest
    /// and for a redacted header.
    fn headers<F>(headers: &[(&str, WireHeader<'_>)], keep: F) -> Map<String, Value>
    where
        F: Fn(&str) -> bool,
    {
        headers
            .iter()
            .map(|(name, value)| {
                let shown = match value {
                    WireHeader::Value(bytes) if keep(name) => {
                        Value::String(String::from_utf8_lossy(bytes).into_owned())
                    }
                    WireHeader::Redacted | WireHeader::Value(_) => Value::Null,
                };
                ((*name).to_owned(), shown)
            })
            .collect()
    }

    /// Write the pending chunk record of `exchange`.
    ///
    /// In pieces of at most [`CHUNK_BYTES`] of text, each carrying its `piece`
    /// of `pieces` and the window's `coalesced`; `hold` keeps the bytes from
    /// [`hold_from`] pending for the next window, so a credential that straddles
    /// two frames is scrubbed whole there. Nothing pending writes nothing.
    fn flush(&self, exchange: WireExchangeId, state: &mut ExchangeState, hold: bool) {
        let cut = if hold {
            match hold_from(&state.buffer) {
                Hold::From(cut) => cut,
                Hold::Oversized(prefix_at) => {
                    if let Some(before) = state.buffer.get(..prefix_at) {
                        self.write_pieces(exchange, state, before);
                    }
                    self.write_pieces(exchange, state, REDACTED.as_bytes());
                    state.buffer.clear();
                    state.frames = 0;
                    state.suppressing = true;
                    state.opened = None;
                    return;
                }
            }
        } else {
            state.buffer.len()
        };
        if let Some(pending) = state.buffer.get(..cut)
            && !pending.is_empty()
        {
            self.write_pieces(exchange, state, pending);
            state.buffer.drain(..cut);
            state.frames = 0;
        }
        state.opened = None;
    }

    /// Queue `pending` as the chunk record's pieces, scrubbed.
    ///
    /// In pieces of at most [`CHUNK_BYTES`], each carrying its piece of the
    /// whole and the window's `coalesced` figure.
    fn write_pieces(&self, exchange: WireExchangeId, state: &ExchangeState, pending: &[u8]) {
        let text = self.text(pending);
        let pieces = split_pieces(&text);
        let total = pieces.len();
        for (index, piece) in pieces.into_iter().enumerate() {
            self.queue(
                Kind::ModelWireChunk,
                json!({
                    "exchange": exchange.0,
                    "event": state.event,
                    "data_bytes": piece.len(),
                    "data": piece,
                    "coalesced": state.frames,
                    "piece": index,
                    "pieces": total,
                }),
            );
        }
    }
}

/// What a flush does with its dangling prefix.
///
/// A credential within the bound is held for the next window; one past it
/// is redacted at its place and dropped, its continuation with it.
#[derive(Debug, PartialEq, Eq)]
enum Hold {
    /// Hold the tail from this offset.
    ///
    /// The credential straddles the cut, and the next window scrubs it
    /// whole with what follows it.
    From(usize),
    /// The credential at this offset is longer than [`MAX_CREDENTIAL_BYTES`].
    ///
    /// Redact its place and drop it.
    Oversized(usize),
}

/// Where a flush's held tail starts in `buffer`.
///
/// At the earliest `sk-` or `Bearer ` prefix in the whole buffer whose run
/// of credential bytes reaches the buffer's end — the prefix and whatever
/// follows it in the next frame are scrubbed together, however long the
/// credential already is: a token of several hundred characters is cut
/// hundreds of bytes after its prefix, and a hold that looked only a short
/// way back would scrub the head of it in one window and write its tail
/// verbatim in the next. The earliest of the two, so a credential that
/// carries a second prefix (`Bearer sk-…`) is held from its own start and
/// the scrubber sees it whole — never the fragment before the later prefix
/// sent on its own, too short for its pattern. A prefix followed by a byte
/// that ends a credential is complete here and flushed, scrubbed by the
/// patterns; at the end when no prefix dangles — nothing held.
///
/// A run past [`MAX_CREDENTIAL_BYTES`] is no credential, and is not cut
/// inside the prefix either — a cut there wrote `B` and left `earer ` for
/// the next window, a fragment no pattern knows. It is reported oversized,
/// and the flush marks its place and drops it.
///
/// One pass: the trailing run of credential bytes is found from the end,
/// and a prefix dangles exactly when it ends at or inside that run — every
/// byte after it is a credential byte, by the run's own definition —
/// so each prefix is sought once over the range where it could end there,
/// and no suffix is walked again for each match.
fn hold_from(buffer: &[u8]) -> Hold {
    let held = dangling_from(buffer);
    if buffer.len().saturating_sub(held) > MAX_CREDENTIAL_BYTES {
        return Hold::Oversized(held);
    }
    Hold::From(held)
}

/// Where the dangling prefix's hold starts in `buffer`, unbounded.
///
/// At the earliest prefix whose run of credential bytes reaches the end;
/// [`hold_from`] bounds what it returns, so a run longer than any
/// credential is held only in part.
fn dangling_from(buffer: &[u8]) -> usize {
    const PREFIXES: [&[u8]; 2] = [b"sk-", b"Bearer "];
    let mut run_start = buffer.len();
    while run_start > 0
        && buffer
            .get(run_start.saturating_sub(1))
            .is_some_and(|&byte| credential_byte(byte))
    {
        run_start = run_start.saturating_sub(1);
    }
    PREFIXES
        .into_iter()
        .filter_map(|prefix| {
            let first = run_start.saturating_sub(prefix.len());
            let last = buffer.len().saturating_sub(prefix.len());
            (first..=last)
                .find(|&at| buffer.get(at..at.saturating_add(prefix.len())) == Some(prefix))
        })
        .min()
        .unwrap_or(buffer.len())
}

/// `text` in pieces of at most [`CHUNK_BYTES`].
///
/// Cut at character boundaries; a text within the bound is one piece.
fn split_pieces(text: &str) -> Vec<&str> {
    let mut pieces = Vec::new();
    let mut rest = text;
    while !rest.is_empty() {
        let mut end = rest.len().min(CHUNK_BYTES);
        while !rest.is_char_boundary(end) {
            end = end.saturating_sub(1);
        }
        let (piece, tail) = rest.split_at(end);
        pieces.push(piece);
        rest = tail;
    }
    pieces
}

impl WireTap for WireRecorder {
    fn on_request(&self, exchange: WireExchangeId, head: WireRequestHead<'_>) {
        if !self.gated(Kind::ModelWireRequest) {
            return;
        }
        let (body, body_truncated) = self.capped(self.text(head.body));
        self.queue(
            Kind::ModelWireRequest,
            json!({
                "exchange": exchange.0,
                "method": head.method,
                "url": head.url,
                "headers": Self::headers(&head.headers, |_| true),
                "body_bytes": head.body.len(),
                "body": body,
                "body_truncated": body_truncated,
            }),
        );
    }

    fn on_response(&self, exchange: WireExchangeId, head: WireResponseHead<'_>) {
        if !self.gated(Kind::ModelWireResponse) {
            return;
        }
        let keep = |name: &str| {
            let name = name.to_ascii_lowercase();
            RESPONSE_VALUE_PREFIXES
                .iter()
                .any(|prefix| name.starts_with(prefix))
                || RESPONSE_VALUE_NAMES.contains(&name.as_str())
        };
        self.queue(
            Kind::ModelWireResponse,
            json!({
                "exchange": exchange.0,
                "status": head.status,
                "headers": Self::headers(&head.headers, keep),
                "ttfb_ms": u64::try_from(head.latency.as_millis()).unwrap_or(u64::MAX),
            }),
        );
    }

    fn on_chunk(&self, exchange: WireExchangeId, chunk: WireChunk<'_>) {
        if !self.gated(Kind::ModelWireChunk) {
            return;
        }
        let mut exchanges = self
            .exchanges
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let state = exchanges
            .entry(exchange)
            .or_insert_with(|| ExchangeState::new(chunk.event));
        let now = Instant::now();
        let late = state
            .opened
            .is_some_and(|opened| now.duration_since(opened) >= CHUNK_WINDOW);
        if late {
            self.flush(exchange, state, true);
        }
        if state.opened.is_none() {
            state.opened = Some(now);
        }
        if state.suppressing {
            match chunk.data.iter().position(|&byte| !credential_byte(byte)) {
                None => return,
                Some(at) => {
                    state.suppressing = false;
                    if let Some(kept) = chunk.data.get(at..) {
                        state.buffer.extend_from_slice(kept);
                    }
                }
            }
        } else {
            state.buffer.extend_from_slice(chunk.data);
        }
        chunk.event.clone_into(&mut state.event);
        state.frames = state.frames.saturating_add(1);
        if state.buffer.len() >= CHUNK_BYTES {
            self.flush(exchange, state, true);
        }
    }

    fn on_exchange_end(&self, exchange: WireExchangeId, _summary: WireExchange) {
        let mut exchanges = self
            .exchanges
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(mut state) = exchanges.remove(&exchange) else {
            return;
        };
        if self.gated(Kind::ModelWireChunk) {
            self.flush(exchange, &mut state, false);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{ContentPolicy, Detail};
    use crate::test_support::{RecordingSink, SharedSink};
    use loopctl::provider::wire::WireOutcome;
    use std::sync::Arc;
    use std::time::Duration;

    /// A live handle over `policy`, its records landing in `sink`.
    fn handle_over(policy: ContentPolicy, sink: &Arc<RecordingSink>) -> TelemetryHandle {
        let options = crate::config::TelemetryOptions {
            policy,
            flush_ms: 1,
            ..crate::config::TelemetryOptions::defaults()
        };
        let (handle, _join) = crate::recorder::Recorder::spawn(
            options,
            vec![Box::new(SharedSink(Arc::clone(sink)))],
            None,
        );
        handle
    }

    /// A policy listing the wire class alone, at `detail`.
    fn wire_policy(detail: Detail) -> ContentPolicy {
        ContentPolicy {
            detail,
            capture: [Capture::Wire].into_iter().collect(),
        }
    }

    /// A tap over a fresh handle on a fresh sink, with `policy`.
    /// A tap over a recorder with redaction off: the wire's own scrubber
    /// is all that stands between a credential and the sink.
    fn tap_unredacted(
        policy: ContentPolicy,
    ) -> (WireRecorder, TelemetryHandle, Arc<RecordingSink>) {
        let sink = Arc::new(RecordingSink::new("kept"));
        let handle = crate::recorder::Recorder::spawn(
            crate::config::TelemetryOptions {
                policy,
                redaction: crate::config::Redaction::Off,
                flush_ms: 1,
                ..crate::config::TelemetryOptions::defaults()
            },
            vec![Box::new(SharedSink(Arc::clone(&sink)))],
            None,
        )
        .0;
        (WireRecorder::new(handle.clone()), handle, sink)
    }

    fn tap_over(policy: ContentPolicy) -> (WireRecorder, TelemetryHandle, Arc<RecordingSink>) {
        let sink = Arc::new(RecordingSink::new("kept"));
        let handle = handle_over(policy, &sink);
        (WireRecorder::new(handle.clone()), handle, sink)
    }

    /// The sink's records once the recorder has shut down.
    fn records_of(
        handle: &TelemetryHandle,
        sink: &Arc<RecordingSink>,
    ) -> Vec<crate::record::Record> {
        let _report = handle.shutdown(Duration::from_secs(5));
        sink.records()
    }

    /// The exchange's end, as a success.
    fn ended() -> WireExchange {
        WireExchange {
            bytes_out: 0,
            bytes_in: 0,
            duration: Duration::ZERO,
            outcome: WireOutcome::Succeeded,
        }
    }

    fn exchange(n: u64) -> WireExchangeId {
        WireExchangeId(n)
    }

    fn value(name: &'static str, bytes: &'static [u8]) -> (&'static str, WireHeader<'static>) {
        (name, WireHeader::Value(bytes))
    }

    /// A whole run of the four callbacks: a post, its head, two frames, the end.
    fn drive(tap: &WireRecorder, exchange: WireExchangeId) {
        tap.on_request(
            exchange,
            WireRequestHead {
                method: "POST",
                url: std::borrow::Cow::Borrowed("https://api.example/v1/chat/completions"),
                headers: vec![("authorization", WireHeader::Redacted)],
                body: br#"{"model":"m"}"#,
            },
        );
        tap.on_response(
            exchange,
            WireResponseHead {
                status: 200,
                headers: vec![],
                latency: Duration::from_millis(5),
            },
        );
        tap.on_chunk(
            exchange,
            WireChunk {
                event: "delta",
                data: b"data: {\"t\":\"a\"}\n\n",
            },
        );
        tap.on_chunk(
            exchange,
            WireChunk {
                event: "delta",
                data: b"data: {\"t\":\"b\"}\n\n",
            },
        );
        tap.on_exchange_end(exchange, ended());
    }

    #[test]
    fn a_request_becomes_one_wire_request_record_with_its_body() {
        // One request head: one record with the method, the url as passed,
        // the body's text, its true size and no cut — and, past the handle's
        // field cap, the body cut at the cap with the cut and the true size
        // both said.
        let (tap, handle, sink) = tap_over(wire_policy(Detail::Full));
        let body = br#"{"model":"test-model","stream":true}"#;
        tap.on_request(
            exchange(1),
            WireRequestHead {
                method: "POST",
                url: std::borrow::Cow::Borrowed("https://api.example/v1/chat/completions"),
                headers: vec![],
                body,
            },
        );
        let large: Vec<u8> = std::iter::repeat_n(b'x', 100 * 1024).collect();
        tap.on_request(
            exchange(2),
            WireRequestHead {
                method: "POST",
                url: std::borrow::Cow::Borrowed("https://api.example/v1/chat/completions"),
                headers: vec![],
                body: &large,
            },
        );
        let records = records_of(&handle, &sink);
        let kinds: Vec<Kind> = records.iter().map(|record| record.kind).collect();
        assert_eq!(
            kinds,
            vec![Kind::ModelWireRequest, Kind::ModelWireRequest],
            "{records:#?}"
        );
        assert_eq!(
            records[0].data["body"],
            r#"{"model":"test-model","stream":true}"#
        );
        assert_eq!(records[0].data["body_bytes"], json!(body.len()));
        assert_eq!(records[0].data["body_truncated"], json!(false));
        assert_eq!(records[0].data["method"], json!("POST"));
        assert_eq!(records[0].data["exchange"], json!(1));
        assert_eq!(
            records[1].data["body_truncated"],
            json!(true),
            "past the cap"
        );
        assert_eq!(
            records[1].data["body_bytes"],
            json!(large.len()),
            "the true size"
        );
        assert_eq!(
            records[1].data["body"].as_str().map(str::len),
            Some(handle.max_field_bytes()),
            "cut at the cap: {}",
            handle.max_field_bytes()
        );
    }

    #[test]
    fn a_bearer_token_in_a_body_is_removed_before_queueing() {
        // A `Bearer` token in a body — one carrying a bare `sk-` key and one
        // of any sixteen word characters — is gone before the record is
        // queued, whatever the recorder's scrub would make of the rest.
        let (tap, handle, sink) = tap_over(wire_policy(Detail::Full));
        let body = br#"{"api_key":"Bearer sk-live-0123456789abcdef","other":"Bearer abcdef0123456789abcdef"}"#;
        tap.on_request(
            exchange(1),
            WireRequestHead {
                method: "POST",
                url: std::borrow::Cow::Borrowed("https://api.example/v1/x"),
                headers: vec![],
                body,
            },
        );
        let records = records_of(&handle, &sink);
        let text = records[0].data["body"].as_str().unwrap_or_default();
        assert!(
            !text.contains("sk-live-0123456789abcdef") && !text.contains("abcdef0123456789abcdef"),
            "neither token: {text}"
        );
        assert!(
            text.contains("Bearer [redacted]"),
            "the scheme kept, the token gone: {text}"
        );
    }

    #[test]
    fn a_redacted_header_is_recorded_by_name_only() {
        // A request's redacted header is a name with a `null` value and a
        // plain one carries its value; a response keeps every name and the
        // values of the rate-limit, retry and request-id families alone.
        let (tap, handle, sink) = tap_over(wire_policy(Detail::Full));
        tap.on_request(
            exchange(1),
            WireRequestHead {
                method: "POST",
                url: std::borrow::Cow::Borrowed("https://api.example/v1/x"),
                headers: vec![
                    ("authorization", WireHeader::Redacted),
                    value("content-type", b"application/json"),
                ],
                body: b"{}",
            },
        );
        tap.on_response(
            exchange(1),
            WireResponseHead {
                status: 200,
                headers: vec![
                    value("x-request-id", b"req_1"),
                    value("x-ratelimit-remaining", b"9"),
                    value("retry-after", b"3"),
                    value("content-type", b"application/json"),
                    ("set-cookie", WireHeader::Redacted),
                ],
                latency: Duration::from_millis(412),
            },
        );
        let records = records_of(&handle, &sink);
        assert_eq!(records.len(), 2, "{records:#?}");
        let request = &records[0].data["headers"];
        assert_eq!(request["authorization"], Value::Null, "{request}");
        assert_eq!(
            request["content-type"],
            json!("application/json"),
            "{request}"
        );
        let response = &records[1];
        assert_eq!(response.kind, Kind::ModelWireResponse);
        assert_eq!(response.data["status"], json!(200));
        assert_eq!(response.data["ttfb_ms"], json!(412));
        let headers = &response.data["headers"];
        assert_eq!(headers["x-request-id"], json!("req_1"), "{headers}");
        assert_eq!(headers["x-ratelimit-remaining"], json!("9"), "{headers}");
        assert_eq!(headers["retry-after"], json!("3"), "{headers}");
        assert_eq!(
            headers["content-type"],
            Value::Null,
            "a name, never a value: {headers}"
        );
        assert_eq!(headers["set-cookie"], Value::Null, "{headers}");
    }

    #[test]
    fn wire_chunks_are_coalesced_by_time_and_size() {
        // Many small frames inside one window are one record, counted; a
        // frame past the bound is written at once in pieces of the bound
        // with the event repeated; and a frame after the window's deadline
        // flushes the one before it.
        let (tap, handle, sink) = tap_over(wire_policy(Detail::Full));
        let frame = b"data: {\"t\":\"x\"}\n\n";
        for _ in 0..100 {
            tap.on_chunk(
                exchange(1),
                WireChunk {
                    event: "delta",
                    data: frame,
                },
            );
        }
        tap.on_exchange_end(exchange(1), ended());

        let big: Vec<u8> = std::iter::repeat_n(b'a', 9 * 1024).collect();
        tap.on_chunk(
            exchange(2),
            WireChunk {
                event: "big",
                data: &big,
            },
        );
        tap.on_exchange_end(exchange(2), ended());

        tap.on_chunk(
            exchange(3),
            WireChunk {
                event: "delta",
                data: frame,
            },
        );
        std::thread::sleep(CHUNK_WINDOW + Duration::from_millis(20));
        tap.on_chunk(
            exchange(3),
            WireChunk {
                event: "delta",
                data: frame,
            },
        );
        tap.on_exchange_end(exchange(3), ended());

        let records = records_of(&handle, &sink);
        let chunks: Vec<&crate::record::Record> = records
            .iter()
            .filter(|record| record.kind == Kind::ModelWireChunk)
            .collect();
        let shape: Vec<(u64, &str, u64, u64, u64, u64)> = chunks
            .iter()
            .map(|record| {
                (
                    record.data["exchange"].as_u64().unwrap_or(0),
                    record.data["event"].as_str().unwrap_or_default(),
                    record.data["data_bytes"].as_u64().unwrap_or(0),
                    record.data["coalesced"].as_u64().unwrap_or(0),
                    record.data["piece"].as_u64().unwrap_or(0),
                    record.data["pieces"].as_u64().unwrap_or(0),
                )
            })
            .collect();
        assert_eq!(
            shape,
            vec![
                (1, "delta", 1700, 100, 0, 1),
                (2, "big", 4096, 1, 0, 3),
                (2, "big", 4096, 1, 1, 3),
                (2, "big", 1024, 1, 2, 3),
                (3, "delta", 17, 1, 0, 1),
                (3, "delta", 17, 1, 0, 1),
            ],
            "{records:#?}"
        );
        assert_eq!(chunks[0].data["data"].as_str().map(str::len), Some(1700));
    }

    #[test]
    fn wire_records_need_the_wire_class() {
        // At `Full` without the wire class, and at `Lifecycle` with it, the
        // tap sees every callback — the exchange's end included — and writes
        // nothing. (The policy is the recorder's, fixed for its life: a class
        // dropped between a chunk and the end has no path in this build, so
        // the end's gate is proven here only as "never admitted".)
        for policy in [
            ContentPolicy::with_default_capture(Detail::Full),
            wire_policy(Detail::Lifecycle),
        ] {
            let (tap, handle, sink) = tap_over(policy);
            drive(&tap, exchange(1));
            let records = records_of(&handle, &sink);
            assert!(
                records.is_empty(),
                "nothing without the class at full: {records:#?}"
            );
        }
        let (tap, handle, sink) = tap_over(wire_policy(Detail::Full));
        drive(&tap, exchange(1));
        let records = records_of(&handle, &sink);
        let kinds: Vec<Kind> = records.iter().map(|record| record.kind).collect();
        assert_eq!(
            kinds,
            vec![
                Kind::ModelWireRequest,
                Kind::ModelWireResponse,
                Kind::ModelWireChunk
            ],
            "with the class: the head, the response, the frames as one record"
        );
    }

    #[test]
    fn a_chunk_record_is_flushed_at_exchange_end() {
        // Two frames inside the window, then the end: the record is there
        // once the recorder has shut down, with no time having passed — the
        // end flushed it, not a timer.
        let (tap, handle, sink) = tap_over(wire_policy(Detail::Full));
        tap.on_chunk(
            exchange(1),
            WireChunk {
                event: "delta",
                data: b"data: a\n\n",
            },
        );
        tap.on_chunk(
            exchange(1),
            WireChunk {
                event: "delta",
                data: b"data: b\n\n",
            },
        );
        tap.on_exchange_end(exchange(1), ended());
        let records = records_of(&handle, &sink);
        let [chunk] = records.as_slice() else {
            panic!("one record: {records:#?}")
        };
        assert_eq!(chunk.kind, Kind::ModelWireChunk);
        assert_eq!(chunk.data["coalesced"], json!(2), "{chunk:#?}");
        assert_eq!(chunk.data["data"], json!("data: a\n\ndata: b\n\n"));
    }
    #[test]
    fn a_credential_straddling_two_frames_is_scrubbed_whole_across_a_time_flush() {
        // A key split across two frames with the window's deadline between
        // them: the time flush holds the prefix back, the next window scrubs
        // the whole key, and no record carries either half.
        let (tap, handle, sink) = tap_over(wire_policy(Detail::Full));
        let head = format!("data: {{\"k\":\"{}sk-live-012345678", "a".repeat(20));
        tap.on_chunk(
            exchange(1),
            WireChunk {
                event: "delta",
                data: head.as_bytes(),
            },
        );
        std::thread::sleep(CHUNK_WINDOW + Duration::from_millis(20));
        let tail = "9abcdef0123\"}\n\n";
        tap.on_chunk(
            exchange(1),
            WireChunk {
                event: "delta",
                data: tail.as_bytes(),
            },
        );
        tap.on_exchange_end(exchange(1), ended());
        let records = records_of(&handle, &sink);
        let joined: String = of_text(&records);
        assert!(
            !joined.contains("sk-live-012345678") && !joined.contains("0123456789abcdef"),
            "no half of the key: {records:#?}"
        );
        assert_eq!(
            joined,
            format!("data: {{\"k\":\"{}[redacted]\"}}\n\n", "a".repeat(20)),
            "the frames reassembled, the key whole and gone: {records:#?}"
        );
    }

    #[test]
    fn a_credential_straddling_two_frames_across_the_size_bound_is_scrubbed_whole() {
        // The same at the size bound: a frame past the bound is written at
        // once, but its tail from the key's prefix stays pending, so the key
        // the next frame completes is scrubbed whole in the following record.
        let (tap, handle, sink) = tap_over(wire_policy(Detail::Full));
        let mut frame = "a".repeat(4090);
        frame.push_str("sk-live-012345678");
        tap.on_chunk(
            exchange(1),
            WireChunk {
                event: "delta",
                data: frame.as_bytes(),
            },
        );
        tap.on_chunk(
            exchange(1),
            WireChunk {
                event: "delta",
                data: b"9abcdef0123\n\n",
            },
        );
        tap.on_exchange_end(exchange(1), ended());
        let records = records_of(&handle, &sink);
        let joined: String = of_text(&records);
        assert!(
            !joined.contains("sk-live-012345678") && !joined.contains("0123456789abcdef"),
            "no half of the key: {records:#?}"
        );
        assert_eq!(
            joined,
            format!("{}[redacted]\n\n", "a".repeat(4090)),
            "the frame, then the whole key gone: {records:#?}"
        );
    }

    #[test]
    fn a_credential_holding_a_second_prefix_is_held_from_its_own_start() {
        // `Bearer sk-…` carries two prefixes and both dangle; the hold is
        // from the earlier one, so a mid-stream flush queues only what
        // precedes the whole credential and the scrubber sees it in one
        // piece — never the fragment before the later prefix sent on its
        // own, too short for its pattern.
        let (tap, handle, sink) = tap_over(wire_policy(Detail::Full));
        tap.on_chunk(
            exchange(1),
            WireChunk {
                event: "delta",
                data: b"data: Bearer sk-live-0123456789abcd",
            },
        );
        std::thread::sleep(CHUNK_WINDOW + Duration::from_millis(20));
        tap.on_chunk(
            exchange(1),
            WireChunk {
                event: "delta",
                data: b"\n\n",
            },
        );
        tap.on_exchange_end(exchange(1), ended());
        let records = records_of(&handle, &sink);
        let chunks: Vec<&crate::record::Record> = records
            .iter()
            .filter(|record| record.kind == Kind::ModelWireChunk)
            .collect();
        assert_eq!(
            chunks[0].data["data"],
            json!("data: "),
            "the mid-stream flush queued only what precedes the credential: {records:#?}"
        );
        assert_eq!(
            of_text(&records),
            "data: Bearer [redacted]\n\n",
            "the credential whole in one window, and gone: {records:#?}"
        );
    }

    #[test]
    fn a_flush_that_holds_everything_keeps_the_frame_count() {
        // A window that ends in a dangling prefix is held whole by a time
        // flush — nothing is queued — and the frames it held stay counted
        // for the flush that does report them.
        let (tap, handle, sink) = tap_over(wire_policy(Detail::Full));
        let held = format!("sk-{}", "a".repeat(60));
        tap.on_chunk(
            exchange(1),
            WireChunk {
                event: "delta",
                data: held.as_bytes(),
            },
        );
        std::thread::sleep(CHUNK_WINDOW + Duration::from_millis(20));
        tap.on_chunk(
            exchange(1),
            WireChunk {
                event: "delta",
                data: b"\n\n",
            },
        );
        tap.on_exchange_end(exchange(1), ended());
        let records = records_of(&handle, &sink);
        let chunks: Vec<&crate::record::Record> = records
            .iter()
            .filter(|record| record.kind == Kind::ModelWireChunk)
            .collect();
        assert_eq!(
            chunks.len(),
            1,
            "the held-only flush queued nothing: {records:#?}"
        );
        assert_eq!(
            chunks[0].data["coalesced"],
            json!(2),
            "both frames counted on the one record: {records:#?}"
        );
    }

    #[test]
    fn a_bare_key_in_a_body_and_a_frame_is_removed_before_queueing() {
        // A bare `sk-` key with no scheme before it — in a request body and in
        // a frame — is removed by the first scrub on its own, apart from the
        // `Bearer` shape: the record holds `[redacted]` in its place and
        // never the key.
        let (tap, handle, sink) = tap_over(wire_policy(Detail::Full));
        tap.on_request(
            exchange(1),
            WireRequestHead {
                method: "POST",
                url: std::borrow::Cow::Borrowed("https://api.example/v1/x"),
                headers: vec![],
                body: br#"{"token":"sk-live-0123456789abcdef"}"#,
            },
        );
        tap.on_chunk(
            exchange(2),
            WireChunk {
                event: "delta",
                data: b"data: {\"k\":\"sk-prod-00deadbeefcafe00\"}\n\n",
            },
        );
        tap.on_exchange_end(exchange(2), ended());
        let records = records_of(&handle, &sink);
        let joined = format!(
            "{}{}",
            records[0].data["body"].as_str().unwrap_or_default(),
            of_text(&records)
        );
        assert!(
            !joined.contains("sk-live-0123456789abcdef")
                && !joined.contains("sk-prod-00deadbeefcafe00"),
            "neither bare key: {records:#?}"
        );
        assert!(
            joined.matches("[redacted]").count() >= 2,
            "the bare shape's own marker, twice: {joined}"
        );
    }

    /// The chunk records' text, concatenated in order.
    fn of_text(records: &[crate::record::Record]) -> String {
        records
            .iter()
            .filter(|record| record.kind == Kind::ModelWireChunk)
            .filter_map(|record| record.data["data"].as_str())
            .collect()
    }

    #[test]
    fn a_credential_prefix_is_held_whole_however_long_the_token() {
        // The hold reaches the whole buffer: a prefix hundreds of bytes
        // before the cut is held for the next window, so a long token is
        // scrubbed whole; a prefix at the very end waits for its token; a
        // complete credential, ended by a quote or a newline, is flushed
        // now and scrubbed by the patterns; a buffer with no dangling
        // prefix holds nothing.
        let token = "a".repeat(300);
        let head = "{\"authorization\": \"";
        let window = format!("{head}Bearer {token}");
        assert_eq!(
            hold_from(window.as_bytes()),
            Hold::From(head.len()),
            "the prefix 300 bytes before the cut: the token is held whole"
        );
        let bare = format!("key=sk-{}", "b".repeat(300));
        assert_eq!(
            hold_from(bare.as_bytes()),
            Hold::From(4),
            "a bare key likewise"
        );
        assert_eq!(
            hold_from(b"Bearer "),
            Hold::From(0),
            "a prefix at the very end waits"
        );
        assert_eq!(
            hold_from(b"sk-"),
            Hold::From(0),
            "a prefix alone holds nothing yet"
        );
        let complete = format!("{head}Bearer {token}\", \"x\": 1}}");
        assert_eq!(
            hold_from(complete.as_bytes()),
            Hold::From(complete.len()),
            "a credential ended by a quote is complete here"
        );
        let ended_by_newline = format!("x: Bearer {token}\ny: z");
        assert_eq!(
            hold_from(ended_by_newline.as_bytes()),
            Hold::From(ended_by_newline.len()),
            "a credential ended by a newline is complete here"
        );
        assert_eq!(
            hold_from(b"nothing to hold"),
            Hold::From(b"nothing to hold".len()),
            "text with no credential in it is complete as it stands"
        );
    }

    #[test]
    fn a_long_bearer_token_split_far_past_its_prefix_is_scrubbed_whole() {
        // A response frame of nine KiB whose `Bearer ` token of three
        // hundred characters starts 3,900 bytes in, split across two
        // callbacks: the first window's cut at 4,096 falls 189 bytes into
        // the token, far past any short look-back. The head of the token is
        // not scrubbed alone in one window with its tail written verbatim
        // in the next — the prefix is held across the callback and the
        // whole token scrubbed as one. A quote ends the token, and the
        // ordinary text after it is written in pieces of its own, so the
        // trailing data is never mistaken for the token's tail.
        let (tap, handle, sink) = tap_over(wire_policy(Detail::Full));
        let token = "a".repeat(300);
        let mut frame: Vec<u8> = std::iter::repeat_n(b'p', 3_900).collect();
        frame.extend_from_slice(format!("Bearer {}", &token[..150]).as_bytes());
        tap.on_response(
            exchange(1),
            WireResponseHead {
                status: 200,
                headers: vec![],
                latency: Duration::from_millis(5),
            },
        );
        tap.on_chunk(
            exchange(1),
            WireChunk {
                event: "delta",
                data: &frame,
            },
        );
        let mut rest: Vec<u8> = format!("{}\"", &token[150..]).into_bytes();
        rest.extend(std::iter::repeat_n(b'p', 9 * 1024));
        tap.on_chunk(
            exchange(1),
            WireChunk {
                event: "delta",
                data: &rest,
            },
        );
        tap.on_exchange_end(exchange(1), ended());
        let records = records_of(&handle, &sink);
        let pieces: Vec<&str> = records
            .iter()
            .filter(|record| record.kind == Kind::ModelWireChunk)
            .filter_map(|record| record.data["data"].as_str())
            .collect();
        assert!(
            pieces.len() >= 3,
            "the head, the token's window, and the trailing text in pieces: {pieces:?}"
        );
        let leak = "a".repeat(24);
        for piece in &pieces {
            assert!(
                !piece.contains(leak.as_str()),
                "no run of the token rides a piece verbatim: {piece}"
            );
        }
        assert_eq!(
            pieces
                .iter()
                .filter(|piece| piece.contains("Bearer [redacted]"))
                .count(),
            1,
            "the whole token scrubbed as one, in one piece: {pieces:?}"
        );
        let trailing: String = pieces.concat();
        assert!(
            trailing.ends_with(&"p".repeat(4_096)),
            "the text after the token is written as it came: {} bytes",
            trailing.len()
        );
    }

    #[test]
    fn a_bearer_token_of_dot_separated_segments_is_scrubbed_whole_in_a_body_and_a_frame() {
        // The token grammar is `b64token`: a JWT's three dot-separated
        // segments are one token. The body scrub and the streaming hold
        // agree on that — before, both stopped at the first dot and the
        // signature segment rode the record — across a size flush that
        // cuts the token in its last segment, as across the body.
        let (tap, handle, sink) = tap_over(wire_policy(Detail::Full));
        let token = "eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxMjM0NTY3ODkwIn0.c2lnbmF0dXJlLXNlZ21lbnQ";
        let body = format!(
            r#"{{"authorization": "Bearer {token}", "x": "Bearer sk-live.0123456789abcdef"}}"#
        );
        tap.on_request(
            exchange(1),
            WireRequestHead {
                method: "POST",
                url: std::borrow::Cow::Borrowed("https://api.example/v1/x"),
                headers: vec![],
                body: body.as_bytes(),
            },
        );
        let mut head: Vec<u8> = std::iter::repeat_n(b'p', 4_096).collect();
        head.extend_from_slice(format!("data: Bearer {}", &token[..60]).as_bytes());
        let tail = format!("{}\"\n\ndata: [DONE]\n\n", &token[60..]);
        tap.on_response(
            exchange(2),
            WireResponseHead {
                status: 200,
                headers: vec![],
                latency: Duration::from_millis(5),
            },
        );
        tap.on_chunk(
            exchange(2),
            WireChunk {
                event: "delta",
                data: &head,
            },
        );
        tap.on_chunk(
            exchange(2),
            WireChunk {
                event: "delta",
                data: tail.as_bytes(),
            },
        );
        tap.on_exchange_end(exchange(2), ended());
        let records = records_of(&handle, &sink);
        let text = serde_json::to_string(&records).expect("serializable");
        for fragment in [
            "c2lnbmF0dXJl",
            "lLXNlZ21lbnQ",
            "0123456789abcdef",
            "eyJzdWIiOiIxMjM0NTY3ODkwIn0",
        ] {
            assert!(
                !text.contains(fragment),
                "no segment of a token rides: {fragment} in {text}"
            );
        }
        assert!(
            records[0].data["body"]
                .as_str()
                .is_some_and(|body| body.matches("Bearer [redacted]").count() == 2),
            "both tokens of the body scrubbed whole: {}",
            records[0].data["body"]
        );
    }

    #[test]
    fn an_oversized_credential_is_redacted_at_its_place_and_its_continuation_dropped() {
        // `Bearer ` and 8,186 credential bytes: one more than any credential
        // may be, with no byte ending it in the frame. The run is not held
        // past the bound — no flush walks it again — and not cut inside the
        // prefix either: before, the first flush wrote `B`, and at the
        // exchange's end the buffer began `earer `, a fragment no pattern
        // knows, and under a recorder with redaction off the whole token
        // reached the sink. Now the credential's place is marked as the
        // scrubber marks one, the run is dropped, and its continuation —
        // every credential byte of the next frame until one that ends it —
        // is dropped with it; the delimiter and what follows are written.
        let (tap, handle, sink) = tap_unredacted(wire_policy(Detail::Full));
        tap.on_response(
            exchange(1),
            WireResponseHead {
                status: 200,
                headers: vec![],
                latency: Duration::from_millis(5),
            },
        );
        let mut frame = b"Bearer ".to_vec();
        frame.extend(std::iter::repeat_n(b'a', MAX_CREDENTIAL_BYTES));
        tap.on_chunk(
            exchange(1),
            WireChunk {
                event: "delta",
                data: &frame,
            },
        );
        let held = tap
            .exchanges
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&exchange(1))
            .map_or(0, |state| state.buffer.len());
        assert_eq!(held, 0, "the run is dropped, not held: {held} bytes");
        let mut tail = vec![b'9'; 100];
        tail.extend_from_slice(b"\", \"x\": 1}\n");
        tap.on_chunk(
            exchange(1),
            WireChunk {
                event: "delta",
                data: &tail,
            },
        );
        tap.on_exchange_end(exchange(1), ended());
        let records = records_of(&handle, &sink);
        let text: String = records
            .iter()
            .filter(|record| record.kind == Kind::ModelWireChunk)
            .filter_map(|record| record.data["data"].as_str())
            .collect();
        assert!(
            text.contains(REDACTED),
            "the credential's place is marked as a scrubbed one is: {text:?}"
        );
        assert!(
            !text.contains("earer"),
            "no fragment of the prefix goes out: {text:?}"
        );
        for run in ["a".repeat(40), "9".repeat(40)] {
            assert!(
                !text.contains(run.as_str()),
                "no stretch of the token reaches the sink: {text:?}"
            );
        }
        assert!(
            text.contains("\", \"x\": 1}\n"),
            "the delimiter and what follows it are written: {text:?}"
        );
    }
}
