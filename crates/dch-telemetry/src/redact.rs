//! Secret scrubbing and field caps: what every record passes through on
//! the recorder thread before any sink sees it.
//!
//! Strings are scrubbed first and capped second, so neither the kept
//! prefix nor the hash a truncated field carries describes a secret.

use loopctl::middleware::redaction::{SecretPattern, SecretPatternSet};
use regex::Regex;
use serde_json::{Map, Value};

use crate::config::Redaction;

/// The FNV-1a 64-bit offset basis.
///
/// The hash's starting value, from the algorithm's reference; with the
/// prime below it is what the test vectors pin, so the number in a
/// fingerprint or a truncated field's hash can be reproduced with any
/// FNV-1a implementation.
pub(crate) const FNV_OFFSET_BASIS: u64 = 0xcbf2_9ce4_8422_2325;

/// The FNV-1a 64-bit prime.
///
/// Folded in, wrapping, after every byte. The two constants are the
/// published 64-bit ones, not chosen here.
pub(crate) const FNV_PRIME: u64 = 0x0000_0100_0000_01b3;

/// A bare provider key by prefix: `sk-` and sixteen or more word
/// characters, the shape OpenAI, Anthropic and the services that imitate
/// them issue.
///
/// Loopctl's common set catches a key beside a name (`api_key=…`) or by
/// the entropy heuristic, which wants thirty-two characters; a bare
/// twenty-three-character key in an array or a message matched neither.
/// The set's own `with_pattern` adds this one, so a key is hidden wherever
/// it stands.
pub(crate) const BARE_KEY_PATTERN: &str = r"\bsk-[A-Za-z0-9_-]{16,}\b";

/// The placeholder kind the bare-key pattern redacts under.
///
/// Spelled in the `[REDACTED:<kind>]` placeholder, so a reader can tell a
/// key hidden by its prefix from one hidden by its name. Two keys that
/// scrub to one placeholder, or two over-long keys cut to one prefix, are
/// one key to a reader: the first value stays under it and the later ones
/// join it in an array, so a merge costs a reader a shape to expect and
/// never a value.
const BARE_KEY_KIND: &str = "api_key";

/// A mask for the low 32 bits of a hash, as eight hex digits.
///
/// The short form a fingerprint carries: wide enough to tell two secrets
/// apart in a line of text, and the same width whatever the secret's
/// length.
const SHORT_HASH_BITS: u64 = 0xffff_ffff;

/// What one pass over a record changed, in three counters.
///
/// `scrub_and_cap` returns them and nothing in production keeps them; the
/// pins read them to prove the pass ran and what it touched. A pass that
/// changed nothing reports all zero, and a record scrubbed and capped
/// reports in both kinds of counter.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct RedactionStats {
    /// The string values the scrubbing rewrote.
    ///
    /// Counted per value, whether a pattern or a secret-naming key did it, so
    /// one record carrying the same secret in three fields counts three; what
    /// the secret was is nowhere in the count.
    pub scrubbed_fields: usize,

    /// The bytes the scrubbing removed, in total.
    ///
    /// Measured as each field's shrinkage, so a placeholder longer than the
    /// secret it replaced counts as none for that field rather than as a
    /// negative number; the sum saturates rather than wrapping.
    pub scrubbed_bytes: usize,

    /// The string values replaced by the truncation marker.
    ///
    /// Counted after the scrubbing, per value; a field both scrubbed and
    /// capped is in this counter and in `scrubbed_fields` both.
    pub capped_fields: usize,
}

/// The scrub and cap pass every record goes through, on the recorder
/// thread.
///
/// Built once per recorder from the options and used from that thread
/// alone, so it needs no synchronization; a record's `data` is the only
/// thing it touches, and nothing it does can fail — a value it cannot
/// improve is left exactly as it was.
#[derive(Debug)]
pub struct Redactor {
    /// loopctl's secret patterns, or `None` when redaction is off.
    ///
    /// The write guard's common set, plus the bare-key pattern the recorder
    /// adds: everything kept out of the model's view of tool results is kept
    /// out of the files, and a bare provider key besides. The patterns are
    /// compiled once, at construction, and never change.
    patterns: Option<SecretPatternSet>,

    /// The longest string a field may carry, in bytes, before the truncation
    /// marker replaces it.
    ///
    /// Applied to the scrubbed text, so a secret's removal can bring a field
    /// under the cap; a field exactly at the cap is kept whole.
    max_field_bytes: usize,
}

impl Redactor {
    /// Build the pass for one recorder from its redaction setting and its
    /// field cap.
    ///
    /// `Redaction::Common` compiles loopctl's common pattern set and adds
    /// the bare-key prefix pattern to it — a few milliseconds of regex
    /// compilation, which is why the pass is built once rather than per
    /// record. `Redaction::Off` builds no set, and the walk still runs,
    /// since the cap is not optional.
    #[must_use]
    pub fn new(redaction: Redaction, max_field_bytes: usize) -> Self {
        Self {
            patterns: match redaction {
                Redaction::Off => None,
                Redaction::Common => Some(common_patterns()),
            },
            max_field_bytes,
        }
    }

    /// Scrub and cap every string value of `data` in place, and report what
    /// changed.
    ///
    /// Keys are scrubbed by pattern like any string, save the record's own
    /// reserved names — the gated fields' names and a few record fields,
    /// fixed words — and keys are read: a string value under a key that
    /// names a secret — `api_key`, `auth_token`, `authorization` — is a
    /// secret by position and becomes its fingerprint, since a pattern that
    /// expects the name beside the value cannot see it in structured data;
    /// a container under such a key is opened and walked like any other.
    /// Every other string is scrubbed by pattern, then capped. Arrays and
    /// objects are walked depth first in document order; numbers, booleans
    /// and nulls are left alone. The stats let a caller tell a clean record
    /// from a scrubbed one without reading it again.
    pub fn scrub_and_cap(&self, data: &mut Value) -> RedactionStats {
        let mut stats = RedactionStats::default();
        self.walk(data, &mut stats);
        stats
    }

    /// The truncation marker for a string over the cap.
    ///
    /// A JSON object rather than a string, so no reader mistakes a capped
    /// field for a whole one: `truncated` is `true`; `bytes` is the original
    /// length; `hash` is the whole text's FNV-1a as `fnv1a64:<16 hex>` —
    /// this crate's own [`fnv1a64`], reproducible with any FNV-1a
    /// implementation and never for integrity — and `text` is the leading
    /// `max_field_bytes`, cut back to a character boundary so no character
    /// is split. The engine's digest of a tool result is a different hash,
    /// which the observer writes under the `engine:` label; a `fnv1a64:`
    /// figure never matches it. The hash is of the text as passed in — by
    /// the time this runs, the caller has already scrubbed it.
    #[must_use]
    pub fn cap_text(&self, text: &str) -> Value {
        let mut cut = self.max_field_bytes.min(text.len());
        while !text.is_char_boundary(cut) {
            cut = cut.saturating_sub(1);
        }
        let mut marker = Map::new();
        marker.insert("truncated".to_owned(), Value::Bool(true));
        marker.insert(
            "bytes".to_owned(),
            Value::from(u64::try_from(text.len()).unwrap_or(u64::MAX)),
        );
        marker.insert(
            "hash".to_owned(),
            Value::String(format!("fnv1a64:{:016x}", fnv1a64(text.as_bytes()))),
        );
        marker.insert("text".to_owned(), Value::String(text[..cut].to_owned()));
        Value::Object(marker)
    }

    /// Scrub one envelope string by pattern and hold it to the cap.
    ///
    /// For the envelope's own string fields — `call_id`, `span` — which
    /// the walk over `data` never visits: a model-chosen call id or a span
    /// path carrying a field value gets the same treatment as a payload
    /// string. A string over the cap becomes the truncation marker rendered
    /// as JSON, so a reader of the field sees what happened to it. Nothing
    /// is counted: the stats describe `data`, and these fields are not
    /// content the policy speaks about.
    #[must_use]
    pub fn scrub_text(&self, text: &str) -> String {
        let mut scrubbed = text.to_owned();
        if let Some(patterns) = &self.patterns {
            patterns.scrub(&mut scrubbed);
        }
        if scrubbed.len() > self.max_field_bytes {
            return serde_json::to_string(&self.cap_text(&scrubbed)).unwrap_or_default();
        }
        scrubbed
    }

    /// Visit every string value of `value`, depth first, through the scrub
    /// and the cap.
    ///
    /// An object's keys route their values: a string under a key that
    /// names a secret goes down `by_position` when redaction is on, each
    /// string of a list under such a key likewise, and everything else — a
    /// map under such a key included — is walked on, so `credentials`,
    /// `secrets` and the like are opened rather than trusted. A key is external input the same as a value, so it is
    /// scrubbed by pattern and held to the cap too — a tool-emitted map
    /// keyed by a token would otherwise carry the token to every sink. Arrays
    /// are walked in order and objects in their map's key order, so the
    /// stats count each string once whatever the order; every other kind is
    /// left as it is. Recursion follows the nesting, which `serde_json`
    /// bounds when it parses.
    fn walk(&self, value: &mut Value, stats: &mut RedactionStats) {
        match value {
            Value::String(_) => self.field(value, stats),
            Value::Array(items) => {
                for item in items {
                    self.walk(item, stats);
                }
            }
            Value::Object(map) => {
                let entries = std::mem::take(map);
                let mut scrubbed = serde_json::Map::with_capacity(entries.len());
                for (mut key, mut item) in entries {
                    if is_secret_key(&key) && self.patterns.is_some() {
                        match &mut item {
                            Value::String(_) => self.by_position(&mut item, stats),
                            Value::Array(items) => {
                                for element in items {
                                    if matches!(element, Value::String(_)) {
                                        self.by_position(element, stats);
                                    } else {
                                        self.walk(element, stats);
                                    }
                                }
                            }
                            _ => self.walk(&mut item, stats),
                        }
                    } else {
                        self.walk(&mut item, stats);
                    }
                    self.key(&mut key, stats);
                    Self::keep_both(&mut scrubbed, key, item);
                }
                *map = scrubbed;
            }
            _ => {}
        }
    }

    /// Put `value` under `key`, keeping what the key already holds.
    ///
    /// The first value under a key stays as it is; a second under the same
    /// key joins it in an array, and a third joins the array. An array
    /// already under the key takes the value as its next element, so a
    /// merge is never distinguishable from a list a producer sent — the
    /// alternative, a value silently gone, is worse.
    fn keep_both(map: &mut serde_json::Map<String, Value>, key: String, value: Value) {
        match map.get_mut(&key) {
            None => {
                map.insert(key, value);
            }
            Some(Value::Array(items)) => items.push(value),
            Some(existing) => {
                let first = std::mem::replace(existing, Value::Null);
                *existing = Value::Array(vec![first, value]);
            }
        }
    }

    /// Scrub one object key by pattern and hold it to the cap.
    ///
    /// The same treatment as a string value, counted in the same stats,
    /// with one difference forced by the shape: a key over the cap is cut
    /// at a character boundary rather than replaced by the truncation
    /// marker, since a key is a string and the marker is an object. A
    /// record's own key — `record::reserved_key` — is never cut: the export gate
    /// finds a withheld field by name, and `input` cut to `inpu` would
    /// pass it by with its content.
    fn key(&self, key: &mut String, stats: &mut RedactionStats) {
        if crate::record::reserved_key(key) {
            return;
        }
        if let Some(patterns) = &self.patterns {
            let before = key.len();
            if patterns.scrub(key) > 0 {
                stats.scrubbed_fields = stats.scrubbed_fields.saturating_add(1);
                stats.scrubbed_bytes = stats
                    .scrubbed_bytes
                    .saturating_add(before.saturating_sub(key.len()));
            }
        }
        if key.len() > self.max_field_bytes {
            let mut cut = self.max_field_bytes.min(key.len());
            while !key.is_char_boundary(cut) {
                cut = cut.saturating_sub(1);
            }
            key.truncate(cut);
            stats.capped_fields = stats.capped_fields.saturating_add(1);
        }
    }

    /// Replace a secret named by its key with its fingerprint.
    ///
    /// Only a string under a secret-naming key takes this path, and only
    /// when redaction is on: `walk` decides both before calling, and the
    /// guards here are the function's own contract rather than a trust in
    /// its caller. The whole value goes, whatever it looks like — a secret
    /// by position is a credential, so there is no partial match to keep —
    /// and its full length counts as removed.
    fn by_position(&self, value: &mut Value, stats: &mut RedactionStats) {
        let Value::String(text) = value else {
            return;
        };
        if self.patterns.is_none() || text.is_empty() {
            return;
        }
        let removed = text.len();
        let replacement = fingerprint(text);
        if replacement.len() > self.max_field_bytes {
            *value = self.cap_text(&replacement);
        } else {
            *value = Value::String(replacement);
        }
        stats.scrubbed_fields = stats.scrubbed_fields.saturating_add(1);
        stats.scrubbed_bytes = stats.scrubbed_bytes.saturating_add(removed);
    }

    /// Scrub one identifier, keeping its identity: an envelope's `call_id`.
    ///
    /// A model-chosen call id is how a reader matches a result to its call,
    /// and two ids that happen to match one secret pattern would scrub to
    /// the one placeholder and merge. A safe id passes as it is; one that
    /// matches a pattern becomes a placeholder keyed to its own text, so
    /// the same id reads alike in the call and the result and two ids never
    /// share a placeholder. The cap holds either way.
    #[must_use]
    pub fn scrub_identifier(&self, id: &str) -> String {
        let mut matched = id.to_owned();
        let sensitive = self
            .patterns
            .as_ref()
            .is_some_and(|patterns| patterns.scrub(&mut matched) > 0);
        let shown = if sensitive {
            format!("[REDACTED:id:{}]", fingerprint(id))
        } else {
            id.to_owned()
        };
        if shown.len() > self.max_field_bytes {
            return serde_json::to_string(&self.cap_text(&shown)).unwrap_or_default();
        }
        shown
    }

    /// Scrub one string value by pattern, then cap it if it runs long.
    ///
    /// The scrub rewrites in place and counts the field and the bytes it
    /// removed; the cap replaces the value with the truncation marker and
    /// counts that. Scrubbing first is what makes the cap safe: a secret is
    /// gone before any prefix is kept or any hash taken.
    fn field(&self, value: &mut Value, stats: &mut RedactionStats) {
        let Value::String(text) = value else {
            return;
        };
        if let Some(patterns) = &self.patterns {
            let before = text.len();
            if patterns.scrub(text) > 0 {
                stats.scrubbed_fields = stats.scrubbed_fields.saturating_add(1);
                stats.scrubbed_bytes = stats
                    .scrubbed_bytes
                    .saturating_add(before.saturating_sub(text.len()));
            }
        }
        if text.len() > self.max_field_bytes {
            *value = self.cap_text(text);
            stats.capped_fields = stats.capped_fields.saturating_add(1);
        }
    }
}

/// Loopctl's common pattern set with the bare-key prefix pattern added.
///
/// The one place the set is built, so every recorder scrubs with the same
/// patterns; a pattern that fails to compile is dropped rather than
/// failing the recorder, which the one constant here never does.
fn common_patterns() -> SecretPatternSet {
    let set = SecretPatternSet::default_common();
    match Regex::new(BARE_KEY_PATTERN) {
        Ok(pattern) => set.with_pattern(SecretPattern {
            kind: BARE_KEY_KIND,
            pattern,
        }),
        Err(_) => set,
    }
}

/// The key shapes that name a secret by position.
///
/// Matched anywhere in a lower-cased key, so `client_secret`,
/// `password_hash` and `aws_access_key_id` all qualify. `token` is
/// handled apart, in [`is_secret_key`], since it names counts and
/// libraries as often as credentials.
const SECRET_KEY_NAMES: [&str; 12] = [
    "apikey",
    "api_key",
    "api-key",
    "secret",
    "password",
    "passwd",
    "authorization",
    "credential",
    "private_key",
    "privatekey",
    "access_key",
    "accesskey",
];

/// Whether an object key names a secret by position.
///
/// The names in [`SECRET_KEY_NAMES`] are matched anywhere in the key,
/// case-insensitively; `token` must end the key, so `max_tokens` and
/// `tokenizer` pass while `auth_token` and `session_token` qualify. The
/// plurals in [`PLURAL_SECRET_KEY_SUFFIXES`] name lists of credentials by
/// position, as their singulars do one; a bare `tokens` is not among them,
/// since `max_tokens` is a count. A false is a decision too: a value under a
/// key that does not qualify is left to the pattern scrub alone.
#[must_use]
fn is_secret_key(key: &str) -> bool {
    let key = key.to_ascii_lowercase();
    key.ends_with("token")
        || PLURAL_SECRET_KEY_SUFFIXES
            .iter()
            .any(|suffix| key.ends_with(suffix))
        || SECRET_KEY_NAMES.iter().any(|name| key.contains(name))
}

/// The plural spellings of credential keys: a list of credentials by
/// position, redacted as the singular of each names one.
///
/// Explicit, since a suffix rule for `tokens` would take `max_tokens` —
/// a count — with it.
const PLURAL_SECRET_KEY_SUFFIXES: [&str; 6] = [
    "api_tokens",
    "session_tokens",
    "auth_tokens",
    "access_tokens",
    "refresh_tokens",
    "secret_tokens",
];

/// The process's hash key, drawn by the standard library from the
/// operating system the first time a fingerprint is asked for.
///
/// Every fingerprint one process writes is keyed alike; no two processes
/// key alike, since the key is not on disk — so a resumed session's file,
/// written by two, holds two keys, told apart by its `session.open`
/// records.
static FINGERPRINT_KEY: std::sync::OnceLock<std::collections::hash_map::RandomState> =
    std::sync::OnceLock::new();

/// Render a secret as a fingerprint: eight hex digits of a hash keyed by
/// this process.
///
/// No leading characters, however long the secret — four of a password are
/// a quarter of it. The key is the standard library's per-process one, so
/// two fingerprints of one value match within one process's part of a file
/// — a resumed session's file holds two keys — and a reader holding
/// the file but not the key can neither confirm nor deny a guess: an
/// unkeyed hash would let a short secret be recovered from the file by
/// search, which is the opposite of what the scrub is for.
/// Every fingerprint the scrubber writes has this shape, so one secret
/// scrubbed in two places of a record reads alike in both.
#[must_use]
pub fn fingerprint(secret: &str) -> String {
    use std::hash::{BuildHasher, Hasher};
    let mut hasher = FINGERPRINT_KEY
        .get_or_init(std::collections::hash_map::RandomState::new)
        .build_hasher();
    hasher.write(secret.as_bytes());
    let short = (hasher.finish() & SHORT_HASH_BITS) as u32;
    format!("{short:08x}")
}

/// The FNV-1a 64-bit hash of `bytes`.
///
/// Wrapping on every step, as the algorithm defines; the reference
/// vectors in the tests pin the constants and the fold. This crate's own
/// hash — a fingerprint's, a truncated field's, the relay's stand-in for a
/// withheld one — reproducible with any FNV-1a implementation, for equality
/// and never for integrity. The engine's digest of a tool result is a
/// different hash, which the observer writes under the `engine:` label; a
/// `fnv1a64:` figure never matches it.
#[must_use]
pub fn fnv1a64(bytes: &[u8]) -> u64 {
    bytes.iter().fold(FNV_OFFSET_BASIS, |hash, byte| {
        (hash ^ u64::from(*byte)).wrapping_mul(FNV_PRIME)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn secret_record() -> Value {
        serde_json::json!({
            "tool": "Bash",
            "nested": [{ "env": "export API_KEY=sk-live-0123456789abcdef" }],
            "api_key": "sk-live-0123456789abcdef",
            "n": 7
        })
    }

    #[test]
    fn a_secret_is_scrubbed_before_any_sink_sees_it() {
        let mut data = secret_record();
        let stats = Redactor::new(Redaction::Common, 65_536).scrub_and_cap(&mut data);
        let text = serde_json::to_string(&data).expect("serializes");
        assert!(
            !text.contains("sk-live-0123456789abcdef"),
            "no secret survives: {text}"
        );
        assert_eq!(
            stats.scrubbed_fields, 2,
            "the free-text form and the value by position: {stats:?}"
        );
        assert_eq!(
            data["api_key"],
            Value::String(fingerprint("sk-live-0123456789abcdef")),
            "a secret by position becomes its fingerprint"
        );
        assert_eq!(
            data["nested"][0]["env"],
            Value::String("export API_KEY=[REDACTED:api_key]".to_owned()),
            "the key is hidden by its prefix; the name it was assigned to is not a secret"
        );
        let mut unscrubbed = secret_record();
        Redactor::new(Redaction::Off, 65_536).scrub_and_cap(&mut unscrubbed);
        assert!(
            unscrubbed.to_string().contains("sk-live-0123456789abcdef"),
            "off means off"
        );
        let mut counts =
            serde_json::json!({ "max_tokens": "unrelated", "tokenizer": "cl100k_base", "n": 7 });
        Redactor::new(Redaction::Common, 65_536).scrub_and_cap(&mut counts);
        assert_eq!(
            counts["max_tokens"],
            Value::String("unrelated".to_owned()),
            "a count is not a credential"
        );
        assert_eq!(
            counts["tokenizer"],
            Value::String("cl100k_base".to_owned()),
            "an ordinary value is untouched"
        );
    }

    #[test]
    fn a_secret_used_as_an_object_key_never_reaches_a_sink() {
        // Keys are external input like values: a tool-emitted map keyed by
        // a token is scrubbed on the key as on a value, counted the same
        // way, and a key over the cap is cut rather than marked.
        let mut data = serde_json::json!({
            "sk-live-0123456789abcdef": "x",
            "plain": "y",
            "long": "v"
        });
        let long_key = "k".repeat(80);
        data[long_key.as_str()] = Value::String("z".to_owned());
        let stats = Redactor::new(Redaction::Common, 65_536).scrub_and_cap(&mut data);
        let text = serde_json::to_string(&data).expect("serializes");
        assert!(
            !text.contains("sk-live-0123456789abcdef"),
            "a secret in a key is scrubbed as in a value: {text}"
        );
        assert_eq!(stats.scrubbed_fields, 1, "the key counts once: {stats:?}");
        assert!(data.get("plain").is_some(), "other keys stay");

        let mut data = serde_json::json!({ "k": "v" });
        data[long_key.as_str()] = Value::String("z".to_owned());
        let stats = Redactor::new(Redaction::Off, 64).scrub_and_cap(&mut data);
        assert_eq!(stats.capped_fields, 1, "the long key is cut: {stats:?}");
        let keys: Vec<&str> = data
            .as_object()
            .expect("an object")
            .keys()
            .map(String::as_str)
            .collect();
        assert!(
            keys.iter()
                .any(|key| key.len() == 64 && key.starts_with('k')),
            "cut at the cap, not replaced by the marker: {keys:?}"
        );

        let mut off = serde_json::json!({ "sk-live-0123456789abcdef": "x" });
        Redactor::new(Redaction::Off, 65_536).scrub_and_cap(&mut off);
        assert!(
            off.to_string().contains("sk-live-0123456789abcdef"),
            "off means off, for keys as for values"
        );
    }

    #[test]
    fn an_api_tokens_list_is_fingerprinted_by_position_and_a_count_is_not() {
        // `api_tokens` names a list of credentials by position, as
        // `api_token` names one; the plural missed the singular's suffix
        // rule, and a short token that matched no pattern rode every sink.
        // `max_tokens` stays a count.
        let mut data = serde_json::json!({
            "api_tokens": ["gh-1", "gh-2"],
            "session_tokens": ["s-1"],
            "auth_tokens": ["a-1", "a-2"],
            "max_tokens": 512
        });
        Redactor::new(Redaction::Common, 65_536).scrub_and_cap(&mut data);
        assert_eq!(
            data["api_tokens"][0],
            Value::String(fingerprint("gh-1")),
            "each of the list's strings, by position: {data}"
        );
        assert_eq!(data["api_tokens"][1], Value::String(fingerprint("gh-2")));
        assert_eq!(
            data["session_tokens"][0],
            Value::String(fingerprint("s-1")),
            "the plural of any credential key, by position: {data}"
        );
        assert_eq!(
            data["auth_tokens"][1],
            Value::String(fingerprint("a-2")),
            "and of a list: {data}"
        );
        assert_eq!(
            data["session_tokens"][0],
            Value::String(fingerprint("s-1")),
            "the plural of any credential key, by position: {data}"
        );
        assert_eq!(
            data["auth_tokens"][1],
            Value::String(fingerprint("a-2")),
            "and of a list: {data}"
        );
        assert_eq!(
            data["max_tokens"],
            serde_json::json!(512),
            "a count is not a credential"
        );
    }

    #[test]
    fn a_records_own_key_is_never_cut_by_the_cap() {
        // A key over the cap is cut — a free-form key still is — but never
        // a record's own: the export gate finds a withheld field by name,
        // and `input` cut to `inpu` would carry a tool's arguments past a
        // policy that withholds them.
        let mut data = serde_json::json!({
            "input": "rm -rf /tmp/x",
            "query": "a prompt",
            "unfinished_input": "a tail",
            "input_hash": "fnv1a64:0",
            "observations_about_tokens": "free text"
        });
        let stats = Redactor::new(Redaction::Off, 4).scrub_and_cap(&mut data);
        let kept: Vec<&str> = data
            .as_object()
            .expect("an object")
            .keys()
            .map(String::as_str)
            .collect();
        assert!(
            kept.contains(&"input")
                && kept.contains(&"query")
                && kept.contains(&"unfinished_input")
                && kept.contains(&"input_hash"),
            "the record's own keys keep their names: {kept:?}"
        );
        assert!(
            kept.iter()
                .any(|key| key.starts_with("obse") && key.len() == 4),
            "a free-form key is still cut: {kept:?}"
        );
        assert!(
            stats.capped_fields >= 1,
            "and the cut is counted: {stats:?}"
        );
    }

    #[test]
    fn a_secret_in_a_list_under_a_secret_named_key_is_scrubbed_by_position() {
        // `api_keys: ["hunter2", "x"]`: the key names a secret, so each of
        // the list's strings is scrubbed by position like a single
        // `api_key: "hunter2"` would be — a value that matches no pattern
        // would otherwise ride every sink verbatim. A list under an
        // ordinary key is left to the patterns, as before.
        let mut data = serde_json::json!({
            "api_keys": ["hunter2", "x", {"note": "hunter2"}],
            "tags": ["hunter2"]
        });
        let stats = Redactor::new(Redaction::Common, 4_096).scrub_and_cap(&mut data);
        assert_eq!(
            data["api_keys"][0],
            Value::String(fingerprint("hunter2")),
            "the list's first string, by position: {data}"
        );
        assert_eq!(
            data["api_keys"][1],
            Value::String(fingerprint("x")),
            "the list's second string too"
        );
        assert_eq!(
            data["api_keys"][2]["note"],
            serde_json::json!("hunter2"),
            "a map inside the list is walked, not routed by position"
        );
        assert_eq!(
            data["tags"][0],
            serde_json::json!("hunter2"),
            "an ordinary key's list is left to the patterns"
        );
        assert_eq!(
            stats.scrubbed_fields, 2,
            "two strings by position: {stats:?}"
        );
    }

    #[test]
    fn a_secret_under_a_secret_named_container_is_still_scrubbed() {
        let long = "x".repeat(100_000);
        let mut data = serde_json::json!({
            "credentials": {"openai": {"api_key": "hunter2", "note": long}},
            "tokens": ["sk-live-0123456789abcdef", long]
        });
        let stats = Redactor::new(Redaction::Common, 4_096).scrub_and_cap(&mut data);
        let text = serde_json::to_string(&data).expect("serializes");
        assert!(
            !text.contains("hunter2"),
            "the nested positional secret: {text}"
        );
        assert!(
            !text.contains("sk-live-0123456789abcdef"),
            "the pattern secret: {text}"
        );
        assert_eq!(
            data["credentials"]["openai"]["api_key"],
            Value::String(fingerprint("hunter2")),
            "even nested"
        );
        assert_eq!(
            data["tokens"][0],
            Value::String("[REDACTED:api_key]".to_owned()),
            "the bare-key pattern's placeholder"
        );
        assert_eq!(stats.scrubbed_fields, 2, "{stats:?}");
        assert_eq!(
            stats.capped_fields, 2,
            "both oversized strings, under the container and the array: {stats:?}"
        );
    }

    #[test]
    fn two_keys_scrubbed_alike_keep_both_values() {
        // Two distinct keys hidden by the same placeholder are one key to
        // a reader; the first value stays under it and the second joins it
        // in an array, a third after it — never replaces the one before.
        let mut data = serde_json::json!({
            "sk-live-AAAAAAAAAAAAAAAA": "account-one",
            "sk-live-BBBBBBBBBBBBBBBB": "account-two",
            "plain": "kept"
        });
        let stats = Redactor::new(Redaction::Common, 65_536).scrub_and_cap(&mut data);
        assert_eq!(stats.scrubbed_fields, 2, "both keys were scrubbed");
        assert_eq!(
            data,
            serde_json::json!({
                "[REDACTED:api_key]": ["account-one", "account-two"],
                "plain": "kept"
            }),
            "both values survive under the one placeholder"
        );
        let mut third = serde_json::json!({
            "sk-live-AAAAAAAAAAAAAAAA": "one",
            "sk-live-BBBBBBBBBBBBBBBB": "two",
            "sk-live-CCCCCCCCCCCCCCCC": "three"
        });
        let _stats = Redactor::new(Redaction::Common, 65_536).scrub_and_cap(&mut third);
        assert_eq!(
            third,
            serde_json::json!({ "[REDACTED:api_key]": ["one", "two", "three"] }),
            "and a third joins them"
        );
    }

    #[test]
    fn two_keys_cut_to_the_same_prefix_keep_both_values() {
        // Two over-long keys sharing their leading bytes are cut to one
        // prefix: the same collision, by the cap rather than a pattern,
        // and the same answer.
        let mut data = serde_json::json!({
            "tool-output-part-one-of-a-long-key": "first",
            "tool-output-part-one-of-another": "second"
        });
        let _stats = Redactor::new(Redaction::Common, 16).scrub_and_cap(&mut data);
        let keys: Vec<&String> = data.as_object().expect("an object").keys().collect();
        assert_eq!(keys.len(), 1, "cut to one prefix: {data}");
        assert_eq!(
            data,
            serde_json::json!({ "tool-output-part": ["first", "second"] }),
            "and both values survive under it"
        );
    }

    #[test]
    fn an_oversized_secret_named_value_is_capped_with_redaction_off() {
        let long = "x".repeat(100_000);
        let mut data = serde_json::json!({ "api_key": long, "result": long });
        let stats = Redactor::new(Redaction::Off, 4_096).scrub_and_cap(&mut data);
        assert_eq!(
            stats.capped_fields, 2,
            "the cap is not optional under Off: {stats:?}"
        );
        assert!(
            data["api_key"].is_object(),
            "the marker replaced the oversized value"
        );
        assert_eq!(
            stats.scrubbed_fields, 0,
            "redaction off: nothing scrubbed by pattern"
        );
    }

    #[test]
    fn an_oversized_field_is_truncated_marked_and_hashed() {
        let redactor = Redactor::new(Redaction::Off, 4_096);
        let long = "a".repeat(100_000);
        let mut data = serde_json::json!({ "result": long, "small": "keep" });
        let stats = redactor.scrub_and_cap(&mut data);
        assert_eq!(stats.capped_fields, 1, "but the cap still applies");
        let marker = data
            .get("result")
            .and_then(Value::as_object)
            .expect("the marker is an object");
        assert_eq!(
            marker.get("truncated"),
            Some(&Value::Bool(true)),
            "the marker says so"
        );
        assert_eq!(
            marker.get("bytes"),
            Some(&Value::from(100_000_u64)),
            "with the original length"
        );
        assert_eq!(
            marker.get("hash"),
            Some(&Value::String(format!(
                "fnv1a64:{:016x}",
                fnv1a64(long.as_bytes())
            ))),
            "the hash of the whole original"
        );
        let kept = marker
            .get("text")
            .and_then(Value::as_str)
            .expect("text is a string");
        assert_eq!(kept.len(), 4_096, "the kept text is exactly one cap");
        assert_eq!(
            data.get("small"),
            Some(&Value::String("keep".to_owned())),
            "a short field is left alone"
        );

        let multibyte = "é".repeat(10_000);
        let marker = redactor.cap_text(&multibyte);
        let kept = marker
            .get("text")
            .and_then(Value::as_str)
            .expect("text is a string");
        assert!(
            kept.len() <= 4_096 && "é".repeat(kept.chars().count()) == kept,
            "cut on a character boundary"
        );
    }

    #[test]
    fn a_sensitive_call_id_keeps_its_identity_apart_from_other_ids() {
        // A call id is how a reader matches a result to its call: a safe one
        // passes as it is, and two ids that match one secret pattern — which
        // the text scrub would merge into one placeholder — become two
        // placeholders keyed to their own text, the same id reading alike
        // twice; the cap holds either way.
        let redactor = Redactor::new(Redaction::Common, 65_536);
        let one = redactor.scrub_identifier("sk-live-0123456789abcdef");
        let two = redactor.scrub_identifier("sk-live-fedcba9876543210");
        assert!(one.starts_with("[REDACTED:id:"), "{one}");
        assert_ne!(one, two, "two ids never share a placeholder");
        assert_eq!(
            one,
            redactor.scrub_identifier("sk-live-0123456789abcdef"),
            "the same id reads alike in the call and the result"
        );
        assert_eq!(
            redactor.scrub_identifier("call_abc123"),
            "call_abc123",
            "a safe id passes as it is"
        );
        let capped =
            Redactor::new(Redaction::Common, 4).scrub_identifier("sk-live-0123456789abcdef");
        assert!(
            capped.starts_with('{') && capped.contains("\"truncated\":true"),
            "a cap below the placeholder cuts the marker: {capped}"
        );
    }

    #[test]
    fn a_positional_fingerprint_is_held_to_the_cap() {
        // The fingerprint stands in for a positional secret and is what the
        // cap holds: a cap that keeps the field's name but not the
        // fingerprint's eight digits cuts the marker, never the secret, and
        // nothing of the secret leads the output.
        let mut data = serde_json::json!({ "api_key": "s3cret-that-runs-long" });
        let _stats = Redactor::new(Redaction::Common, 7).scrub_and_cap(&mut data);
        assert_eq!(
            data["api_key"]["truncated"],
            serde_json::json!(true),
            "the capped marker: {data}"
        );
        assert!(
            !data.to_string().contains("s3cret"),
            "and no secret: {data}"
        );
    }

    #[test]
    fn a_fingerprint_is_keyed_and_shows_no_leading_characters() {
        // Eight hex digits and nothing of the secret, however long it is;
        // one value reads alike twice in one process, two values differ; and
        // the hash is keyed by the process, so the unkeyed FNV a reader could
        // search offline — the review recovered `zxqjk` from `cd87e861` in
        // under a second — is not what the file holds.
        let long = fingerprint("sk-live-0123456789");
        assert_eq!(long.len(), 8, "eight hex digits and nothing else: {long}");
        assert!(long.chars().all(|c| c.is_ascii_hexdigit()), "{long}");
        assert!(!long.starts_with("sk-l"), "no leading characters: {long}");
        assert_eq!(
            fingerprint("hunter2"),
            fingerprint("hunter2"),
            "one value reads alike twice"
        );
        assert_ne!(
            fingerprint("zxqjk"),
            "cd87e861",
            "not the unkeyed hash a search recovers `zxqjk` from"
        );
        assert_ne!(fingerprint("hunter2"), "4908e973", "nor this one");
        assert_ne!(
            fingerprint("sk-live-0123456789"),
            fingerprint("sk-live-0123456788"),
            "two keys differing in the last character fingerprint differently"
        );
    }

    #[test]
    fn an_envelope_string_is_scrubbed_and_capped_like_a_payload() {
        let redactor = Redactor::new(Redaction::Common, 4_096);
        assert_eq!(
            redactor.scrub_text("sk-live-0123456789abcdef"),
            "[REDACTED:api_key]",
            "a bare key is scrubbed by its prefix"
        );
        let long = "y".repeat(100_000);
        let capped = redactor.scrub_text(&long);
        assert!(
            capped.contains("\"truncated\":true"),
            "the marker, as JSON: {capped}"
        );
        assert!(capped.contains("\"bytes\":100000"), "{capped}");
        assert!(
            capped.len() < 5_000,
            "and no longer carries the text: {} bytes",
            capped.len()
        );
        assert_eq!(
            redactor.scrub_text("call_7"),
            "call_7",
            "a short clean string is kept whole"
        );
        let off = Redactor::new(Redaction::Off, 4_096);
        assert_eq!(
            off.scrub_text("sk-live-0123456789abcdef"),
            "sk-live-0123456789abcdef",
            "no patterns, no scrub"
        );
        assert!(
            off.scrub_text(&long).contains("\"truncated\":true"),
            "but the cap holds"
        );
    }

    #[test]
    fn fnv1a64_matches_the_reference_vectors() {
        assert_eq!(fnv1a64(b""), FNV_OFFSET_BASIS, "the FNV-1a offset basis");
        assert_eq!(
            fnv1a64(b"a"),
            0xaf63_dc4c_8601_ec8c,
            "the reference vector for `a`"
        );
        assert_eq!(
            fnv1a64(b"foobar"),
            0x8594_4171_f739_67e8,
            "and for `foobar`"
        );
    }
}
