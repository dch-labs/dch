//! The settable configuration surface behind `/set`, `/unset`, `/setg`,
//! `/unsetg`, and `/config`.
//!
//! The composer lets a value be overridden for the running session — or made
//! the default it starts from — without hand-editing the config file. Every
//! editable value is named here by one key spelling — the same words [`KEYS`]
//! offers for completion, what `/config` prints, and what the value commands
//! accept — so the commands and `Tab` all speak one vocabulary and cannot
//! drift apart.
//!
//! Setting goes through serde, exactly as the config file does: a scalar parses
//! as its type, an enum as its renamed string (`verbosity = "verbose"` reads the
//! same way `verbose` is typed after `/set verbosity`). Reusing the config's own
//! (de)serialization is what keeps the accepted spellings identical to the file
//! format — the command cannot accept a word the file would reject, or reject
//! one the file would take.
//!
//! Structured values (the `[[models]]` profiles, the MCP server list, role
//! overrides) are *not* settable one-key at a time and are deliberately absent:
//! they are edited as blocks in the file, and a partial single-key write could
//! leave one half of a profile out of step with the other. Three scalar
//! leaves are deliberately absent too: `[runner] role` (edited beside its
//! overrides block), `[api] azure_resource` (part of the provider's own
//! block), and `[runner] unsafe_paths` (the operator-only containment
//! opt-out, fixed at runner construction) — as are the `[telemetry]`
//! recorder's tuning leaves (`max_field_bytes`, `queue`, `flush_ms`,
//! `snapshot_secs`), its `capture` list and its `[[telemetry.sinks]]`
//! tables, which the file edits as a block; only the detail level is
//! settable here. The table is exhaustive over the keys the surface
//! takes, not over the file's every leaf.
//!
//! Theme spellings are the one value this module stores without checking: the
//! palette registry is the terminal crate's, so the host that owns one
//! validates the spelling and folds it to the registry key before storing
//! the value. Every other bound — the numeric floors, the ladders, the enum
//! vocabularies — is checked here against the loader's own lists, and the
//! layered resolution re-runs the loader's own validation over the merged
//! document, so nothing a later load would refuse is ever accepted.

use serde::de::DeserializeOwned;

use super::DchConfig;
use super::api::{ApiType, REASONING_EFFORT_WIRE_NAMES, is_reasoning_effort};
use super::display::{
    CaretDisplay, DiffLayout, DiffPalette, PathStyle, StripPosition, StripStyle, Verbosity,
};
use super::permissions::PermissionMode;
use super::runner::CompactorSelection;
use super::runner::TURN_TIMEOUT_FLOOR_SECS;
use super::skills::{MIN_BODY_BYTES, MIN_CATALOG_CHARS};
use super::telemetry::{DetailConfig, LOG_LEVEL_NAMES, is_log_level};

/// How a changed value takes effect, so the command can tell the user
/// honestly.
///
/// The classification the value commands' notices read: it separates the
/// values the running panel can adopt from the ones a rebuild moves and the
/// ones only a fresh start reads, so the wording can name when a change
/// lands instead of implying a liveness nothing delivers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Live {
    /// The running panel can adopt it now — applied to its own state.
    ///
    /// The nine display keys the panel re-reads: the theme and the
    /// verbosity, from caches the setters re-bake; the caret, the strip
    /// positions and styles, the path style, the diff layout and palette,
    /// and the copier, straight off the config each render — so the change
    /// shows on the next draw and `/unset`'s restore does too.
    Display,

    /// The permission gate reads it per dispatch — the shared cell moves.
    ///
    /// The one shared-cell value: the running gate re-reads the mode on
    /// every tool dispatch, so the change lands on the spot even mid-run,
    /// and the loop's own rebuild carries it because the session's overlay
    /// records the mode beside it.
    Shared,

    /// The loop rebuilds on it now, carrying the conversation.
    ///
    /// Read at construction — by the loop, the HTTP client, or a spawned
    /// process — so the change lands through the same runner rebuild a
    /// `/mode` or `/model` move takes: the conversation carried, the
    /// lanes re-attached, and a failed build leaves the old value standing.
    Rebuild,

    /// Nothing running reads it; it applies at the next launch of this session.
    ///
    /// The process-class leaves — logging and terminal setup the process
    /// owns before any session starts — are stored with the session and
    /// read when dch starts, so the notice says so rather than implying
    /// the running process re-wired itself.
    NextLaunch,
}

/// The keys the value commands accept and `/config` lists, in display order.
///
/// The names are the leaf fields grouped by their config section; they are the
/// whole vocabulary of the value commands.
pub const KEYS: &[&str] = &[
    "model",
    "base_url",
    "api_type",
    "max_tokens",
    "context_window",
    "request_timeout_secs",
    "fallback_model",
    "reasoning_effort",
    "prompt_cache",
    "api_key",
    "verbosity",
    "theme",
    "no_color",
    "strip_position",
    "strip_style",
    "path_style",
    "diff_layout",
    "diff_palette",
    "mouse_capture",
    "caret_display",
    "copy_command",
    "max_turns",
    "turn_timeout_secs",
    "auto_compact",
    "compact_threshold",
    "compactor",
    "permission_mode",
    "parallel_tool_dispatch",
    "read_max_lines",
    "read_max_bytes",
    "max_tool_output_chars",
    "log_level",
    "json_logs",
    "telemetry_detail",
    "redact_secrets",
    "skills_enabled",
    "skills_project",
    "skills_user",
    "skills_max_catalog_chars",
    "skills_max_body_bytes",
];

/// The value keys a saved session may not carry: the operator's alone, whatever wrote them.
///
/// Each is in the value vocabulary, and `/set` on a live session refuses it and
/// names `/setg`, the operator's own door — because each is the process's
/// authority rather than the loop's own behaviour: the credential the provider
/// is called with, the endpoint it is sent to, the command a copy runs through
/// a shell, the redaction switch every tracing subscriber reads, and the logging
/// and telemetry setup the process owns before any session starts. A session
/// file restating one of them on resume would hand a saved document the
/// launch's own authority — the operator's key sent to a host the file chose, a
/// command run under the operator's account — so [`session_may_carry`] refuses
/// it before anything is built from the layer.
pub const OPERATOR_ONLY: &[&str] = &[
    "api_key",
    "base_url",
    "copy_command",
    "redact_secrets",
    "log_level",
    "json_logs",
    "telemetry_detail",
];

/// Whether a saved session may carry the layer entry at `path`.
///
/// The session's trust boundary, read by both restore paths before the runner or
/// the telemetry is built: a session owns its model selection, its display keys,
/// its loop limits, its permission mode, and a preset *selection* — the value
/// vocabulary's paths, save the operator-only leaves
/// ([`OPERATOR_ONLY`]) — and nothing else. Every other path a saved document
/// states is the operator's territory: an MCP server command, the containment
/// opt-out, rule or preset definitions for the gate, a telemetry collector, a
/// credential. Such an entry is refused on resume and never written back by a
/// save, so a session file cannot hand a launch authority the command vocabulary
/// withholds even from the operator's own `/set`. The path is read by its
/// printed spelling, which suits a vocabulary path; a saved document's own keys
/// are judged by [`session_may_carry_segments`], which this is.
#[must_use]
pub fn session_may_carry(path: &str) -> bool {
    session_may_carry_segments(&path.split('.').map(str::to_string).collect::<Vec<_>>())
}

/// Whether a saved session may carry the entry a document states at `segments`, one per key.
///
/// The trust boundary read the way a document spells it: a vocabulary path
/// matches only keys stated one within the other, `display` holding `theme`, so
/// a quoted key at a document's root that spells a path — `"display.theme"`,
/// which a file may carry and the vocabulary never writes — is a stranger to
/// the vocabulary and refused like any other, never admitted as the nested path
/// it prints like. The segments are joined only when a notice names the refusal.
#[must_use]
pub fn session_may_carry_segments(segments: &[String]) -> bool {
    if segments == ["permissions", "preset"] {
        return true;
    }
    KEYS.iter()
        .filter(|key| !OPERATOR_ONLY.contains(key))
        .any(|key| {
            self::path(key).is_some_and(|path| {
                path.split('.')
                    .map(str::to_string)
                    .eq(segments.iter().cloned())
            })
        })
}

/// Whether the value is secret and must be masked when displayed.
///
/// Only `api_key` today: `/config`'s survey and the restore notices print
/// bullets for it, never the value, so a shoulder-surfer or a shared
/// screenshot learns nothing.
#[must_use]
pub fn is_secret(key: &str) -> bool {
    key == "api_key"
}

/// How setting `key` takes effect, or `None` when `key` is not settable.
///
/// A display value — the theme and the verbosity and their kin — can be
/// pushed into a running session, because those are the fields the panel
/// itself re-reads. The permission mode moves through the shared cell the
/// gate re-reads. Everything else is read at construction or process
/// startup; the construction class lands through a runner rebuild with the
/// conversation carried, and the process class is stored for the next
/// launch. The model is classified here as a rebuild, though the value
/// commands route it through the `/model` lane before this table is
/// consulted — the classification keeps `/config`'s footer honest about a
/// key whose change does move the loop.
#[must_use]
pub fn live(key: &str) -> Option<Live> {
    match key {
        "theme" | "verbosity" | "caret_display" | "diff_layout" | "diff_palette"
        | "strip_position" | "strip_style" | "path_style" | "copy_command" => Some(Live::Display),
        "permission_mode" => Some(Live::Shared),
        "log_level" | "json_logs" | "telemetry_detail" | "mouse_capture" | "no_color" => {
            Some(Live::NextLaunch)
        }
        _ if is_key(key) => Some(Live::Rebuild),
        _ => None,
    }
}

/// The dotted config path a settable key writes, or `None` when it names none.
///
/// The command vocabulary spells leaf names (`theme`, `compact_threshold`);
/// the overlay and the merged document are the file's own shape, where the
/// same value lives at `display.theme` and the flat
/// `runner.compact_threshold`. One mapping serves every route a
/// key takes between the two spellings — a session overlay's entries, the
/// `/config` marks, and the defaults file's single-key edit all walk this
/// table, so a key cannot move in one place and stand still in another.
#[must_use]
pub fn path(key: &str) -> Option<&'static str> {
    Some(match key {
        "model" => "api.model",
        "base_url" => "api.base_url",
        "api_type" => "api.api_type",
        "max_tokens" => "api.max_tokens",
        "context_window" => "api.context_window",
        "request_timeout_secs" => "api.request_timeout_secs",
        "fallback_model" => "api.fallback_model",
        "reasoning_effort" => "api.reasoning_effort",
        "prompt_cache" => "api.prompt_cache",
        "api_key" => "api.api_key",
        "verbosity" => "display.verbosity",
        "theme" => "display.theme",
        "no_color" => "display.no_color",
        "strip_position" => "display.strip_position",
        "strip_style" => "display.strip_style",
        "path_style" => "display.path_style",
        "diff_layout" => "display.diff_layout",
        "diff_palette" => "display.diff_palette",
        "mouse_capture" => "display.mouse_capture",
        "caret_display" => "display.caret_display",
        "copy_command" => "display.copy_command",
        "max_turns" => "runner.max_turns",
        "turn_timeout_secs" => "runner.turn_timeout_secs",
        "auto_compact" => "runner.auto_compact",
        "compact_threshold" => "runner.compact_threshold",
        "compactor" => "runner.compactor",
        "permission_mode" => "runner.permission_mode",
        "parallel_tool_dispatch" => "runner.parallel_tool_dispatch",
        "read_max_lines" => "runner.read_max_lines",
        "read_max_bytes" => "runner.read_max_bytes",
        "max_tool_output_chars" => "runner.max_tool_output_chars",
        "log_level" => "telemetry.level",
        "json_logs" => "telemetry.json_logs",
        "telemetry_detail" => "telemetry.detail",
        "redact_secrets" => "security.redact_secrets",
        "skills_enabled" => "skills.enabled",
        "skills_project" => "skills.project",
        "skills_user" => "skills.user",
        "skills_max_catalog_chars" => "skills.max_catalog_chars",
        "skills_max_body_bytes" => "skills.max_body_bytes",
        _ => return None,
    })
}

/// Whether two effective configs differ in what a runner is built from.
///
/// The comparison behind every rebuild decision, on the display's side and
/// the driver's: the two configs are compared as documents with every key
/// that does not reach runner construction taken out — the display keys,
/// which the panel applies itself, the keys that apply at the next launch,
/// which no rebuild can move, and the permission mode, which the gate reads
/// from its shared cell on every dispatch. What remains is the construction
/// keys and everything the command vocabulary does not cover, so a model
/// profile, an MCP server or a role override edited by hand counts, and a
/// hand edit of the mouse or log settings does not. Documents that fail to
/// serialize count as differing: no config of this loader's own making fails
/// to, and a missed rebuild is the costlier error.
#[must_use]
pub fn runner_inputs_differ(previous: &DchConfig, next: &DchConfig) -> bool {
    match (runner_inputs_of(previous), runner_inputs_of(next)) {
        (Some(before), Some(after)) => before != after,
        (None, _) | (_, None) => true,
    }
}

/// The config as a document with every key outside runner construction removed.
///
/// The form [`runner_inputs_differ`] compares: serialized whole, then every
/// key whose class is not `Rebuild` taken out by its dotted path, so what
/// remains is exactly what a runner is built from. `None` when the config
/// does not serialize, which no config of this loader's own making fails
/// to; the comparison then reads the pair as differing.
fn runner_inputs_of(config: &DchConfig) -> Option<toml::Value> {
    let mut document = toml::Value::try_from(config).ok()?;
    for key in KEYS {
        if !matches!(live(key), Some(Live::Rebuild))
            && let Some(path) = path(key)
        {
            remove_dotted(&mut document, path);
        }
    }
    Some(document)
}

/// Take the leaf at a dotted `path` out of a document.
///
/// Walks the parent tables by name and removes the leaf from the one that
/// holds it; a parent missing on the way, or one that is not a table,
/// ends the walk with nothing removed. The tables along the way stay,
/// emptied or not — both documents of a comparison are stripped the same
/// way, so an emptied table on one side has its twin on the other.
fn remove_dotted(document: &mut toml::Value, path: &str) {
    let segments: Vec<&str> = path.split('.').collect();
    let Some((leaf, parents)) = segments.split_last() else {
        return;
    };
    let mut cursor = document;
    for parent in parents {
        let Some(next) = cursor.get_mut(parent) else {
            return;
        };
        if !next.is_table() {
            return;
        }
        cursor = next;
    }
    if let toml::Value::Table(table) = cursor {
        table.remove(*leaf);
    }
}

/// The fixed values a key accepts, as completion offers them.
///
/// Enum keys spell their variants and boolean keys spell their two
/// words — the same spellings [`parse_value`] accepts and the config file
/// documents, so what a completion offers is always pasteable. Keys
/// whose values are free-form (names, numbers, secrets) carry no
/// fixed vocabulary to offer and answer `None`.
#[must_use]
pub fn value_candidates(key: &str) -> Option<&'static [&'static str]> {
    Some(match key {
        "api_type" => &[
            "ollama",
            "openai",
            "anthropic",
            "gemini",
            "deepseek",
            "grok",
            "azure",
            "moonshot",
            "zai",
            "bedrock",
            "self_hosted",
        ],
        "verbosity" => &["quiet", "normal", "verbose"],
        "log_level" => &LOG_LEVEL_NAMES,
        "telemetry_detail" => &["off", "lifecycle", "full", "trace"],
        "strip_position" => &["composer", "top"],
        "strip_style" => &[
            "breathe",
            "sweep",
            "bounce",
            "travel",
            "snake",
            "worm",
            "worm_long",
            "off",
            "glow",
        ],
        "path_style" => &["full", "relative"],
        "diff_layout" => &["side-by-side", "inline"],
        "diff_palette" => &["classic", "soft", "blue-orange"],
        "compactor" => &["truncating", "qa", "structured", "rolling"],
        "permission_mode" => &["auto", "read_only", "interactive"],
        "no_color"
        | "mouse_capture"
        | "auto_compact"
        | "prompt_cache"
        | "parallel_tool_dispatch"
        | "json_logs"
        | "redact_secrets"
        | "skills_enabled"
        | "skills_project"
        | "skills_user" => &["true", "false"],
        _ => return None,
    })
}

/// The current value of `key` rendered as the file would spell it, or `None`.
///
/// Scalars render as their literals, enums as their renamed strings,
/// and an absent optional as the word `unset` — the shape `/config`
/// prints, and a display word only: [`parse_value`] refuses it for the optional
/// string keys rather than storing it; `/unset` and `/unsetg` are the
/// commands that clear, each in its own scope. `None` means the key names
/// no settable value.
#[must_use]
pub fn get(config: &DchConfig, key: &str) -> Option<String> {
    let rendered: String = match key {
        "model" => config.api.model.clone(),
        "base_url" => config.api.base_url.clone(),
        "api_type" => name_of(&config.api.api_type),
        "max_tokens" => config.api.max_tokens.to_string(),
        "context_window" => opt_render(config.api.context_window),
        "request_timeout_secs" => config.api.request_timeout_secs.to_string(),
        "fallback_model" => opt_render(config.api.fallback_model.as_ref()),
        "reasoning_effort" => opt_render(config.api.reasoning_effort.as_ref()),
        "prompt_cache" => config.api.prompt_cache.to_string(),
        "api_key" => opt_render(config.api.api_key.as_deref()),
        "verbosity" => name_of(&config.display.verbosity),
        "theme" => config.display.theme.clone(),
        "no_color" => config.display.no_color.to_string(),
        "strip_position" => name_of(&config.display.strip_position),
        "strip_style" => name_of(&config.display.strip_style),
        "path_style" => name_of(&config.display.path_style),
        "diff_layout" => name_of(&config.display.diff_layout),
        "diff_palette" => name_of(&config.display.diff_palette),
        "mouse_capture" => config.display.mouse_capture.to_string(),
        "caret_display" => name_of(&config.display.caret_display),
        "copy_command" => opt_render(config.display.copy_command.as_ref()),
        "max_turns" => config.runner.max_turns.to_string(),
        "turn_timeout_secs" => config.runner.turn_timeout_secs.to_string(),
        "auto_compact" => config.runner.compaction.auto_compact.to_string(),
        "compact_threshold" => config.runner.compaction.compact_threshold.to_string(),
        "compactor" => name_of(&config.runner.compactor),
        "permission_mode" => name_of(&config.runner.permission_mode),
        "parallel_tool_dispatch" => config.runner.parallel_tool_dispatch.to_string(),
        "read_max_lines" => config.runner.read_max_lines.to_string(),
        "read_max_bytes" => config.runner.read_max_bytes.to_string(),
        "max_tool_output_chars" => config.runner.max_tool_output_chars.to_string(),
        "log_level" => config.telemetry.level.clone(),
        "telemetry_detail" => name_of(&config.telemetry.detail),
        "json_logs" => config.telemetry.json_logs.to_string(),
        "redact_secrets" => config.security.redact_secrets.to_string(),
        "skills_enabled" => config.skills.enabled.to_string(),
        "skills_project" => config.skills.project.to_string(),
        "skills_user" => config.skills.user.to_string(),
        "skills_max_catalog_chars" => config.skills.max_catalog_chars.to_string(),
        "skills_max_body_bytes" => config.skills.max_body_bytes.to_string(),
        _ => return None,
    };
    Some(rendered)
}

/// Parse a command value for `key` into the TOML value the document stores.
///
/// The one authority over what a typed word means: the value parses exactly as
/// the config file parses it — numbers bare, booleans as their two words,
/// enums through serde's own renaming — and the loader-refused bounds (the
/// `turn_timeout_secs` floor, the `read_max_bytes` / `max_tool_output_chars`
/// relation, the reasoning-effort ladder and the `log_level` vocabulary) are
/// enforced identically here, because a value the next load would reject may
/// never be stored. The bounds the loader would only quietly rewrite — an
/// out-of-range `compact_threshold` clamps, an unresolvable theme spelling
/// falls back — are refused here so a stored value cannot be one the next
/// start would silently substitute away. The optional string keys refuse the
/// literal word `unset`: it is [`get`]'s display spelling for absence, and
/// storing it would both render identically to absence and shadow whatever
/// the absence stood for; `/unset` and `/unsetg` are the commands that
/// clear, each in its own scope.
///
/// The overlay stores what this returns verbatim, and the resolution reads
/// the same value back out of the merged document — neither re-parses, so
/// the two can never disagree about a word one accepts and the other
/// refuses. The relation checks that need a
/// whole document (`read_max_bytes` against `max_tool_output_chars`) read the
/// config this parse is bound for — the caller hands the config the value
/// will land on, so the check sees the other side of the relation as it will
/// actually stand.
///
/// # Errors
///
/// Returns a message naming the field and why it was refused when `key` is not
/// a settable value or `value` does not parse into the field's type or past
/// its bound.
pub fn parse_value(context: &DchConfig, key: &str, value: &str) -> Result<toml::Value, String> {
    parse_value_with(context, key, value, Relations::Checked)
}

/// Parse one value with the relations between fields left to the document.
///
/// The `/setg` door: a default is written into a file that may have been
/// edited by hand since the session loaded its defaults, so a relation the
/// cached config would refuse — a read ceiling the file lowered under a
/// cap the user now writes — is the file's to hold. Type, bounds and the
/// enum vocabularies still apply here; the pair is checked by the whole
/// document's own validation under the file lock, whose refusal names the
/// field.
///
/// # Errors
///
/// Returns a message naming the field and why it was refused when `value`
/// does not parse into the field's type or past its bound.
pub fn parse_value_deferring_relations(
    context: &DchConfig,
    key: &str,
    value: &str,
) -> Result<toml::Value, String> {
    parse_value_with(context, key, value, Relations::Deferred)
}

/// The configuration's pair of coupled runner limits, for judging a
/// session layer the way a value parse judges one value.
///
/// `read_max_bytes` must not exceed `max_tool_output_chars` unless the cap
/// is `0`, the rule a value parse enforces; a session layer is judged against the pair
/// as it effectively stands — the layer's own value where it states one of
/// them, the configuration's where it does not — so a saver carrying the
/// pair can judge a merged layer at the write, where two edits each valid
/// against the configuration they saw can meet into a pair neither chose.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RunnerCoupling {
    /// The file-read byte limit the configuration states.
    ///
    /// The ceiling a layer's own `runner.read_max_bytes` replaces where it
    /// states one; otherwise the value the pair is judged with.
    pub read_max_bytes: usize,

    /// The tool-output cap the configuration states, `0` for no cap.
    ///
    /// The cap a layer's own `runner.max_tool_output_chars` replaces where
    /// it states one; a cap of `0` leaves the read limit unbounded, as the
    /// loader reads it.
    pub max_tool_output_chars: usize,
}

impl RunnerCoupling {
    /// The pair as `config` states it.
    ///
    /// Read from a resolved configuration: the baseline a saver's writes
    /// judge a merged session layer against, where the layer states one of
    /// the pair and leaves the other to the configuration. Taken from the
    /// layer below the session overlay
    /// ([`below_overlay`](Self::below_overlay)), never from the effective
    /// configuration: a value the overlay states is the layer's to judge,
    /// and a launch-time override unset since must not linger as the
    /// fallback.
    #[must_use]
    pub fn of(config: &DchConfig) -> Self {
        Self {
            read_max_bytes: config.runner.read_max_bytes,
            max_tool_output_chars: config.runner.max_tool_output_chars,
        }
    }

    /// The pair as the configuration below the session overlay states it:
    /// the defaults under the flags, the overlay left out.
    ///
    /// The fallback a session layer's unset key stands at, as the loader
    /// reads it at a resume — the layer's own value where it states one, and
    /// this where it does not. Resolved without the overlay; a defaults and
    /// flags that do not resolve alone answer the defaults' own pair, the
    /// full resolution having been judged where it was built.
    #[must_use]
    pub fn below_overlay(defaults: &DchConfig, flags: &super::overlay::SessionOverlay) -> Self {
        super::resolve::resolve(defaults, &super::overlay::SessionOverlay::new(), flags)
            .map_or_else(|_| Self::of(defaults), |config| Self::of(&config))
    }
}

/// The dotted spellings of the coupled pair as a session layer states them.
///
/// The keys a saver looks its marks of the pair up by, in the layer's own
/// spelling; the read limit first, the cap second, which is the order a
/// write drops them in when the pair it meets is broken.
pub const COUPLED_KEYS: [&str; 2] = ["runner.read_max_bytes", "runner.max_tool_output_chars"];

/// Whether a session layer's coupled pair breaks its rule as the layer
/// effectively stands over `coupling`.
///
/// Read as the loader would read the pair at a resume: each key the layer
/// states as a whole number is the effective value, and one it does not
/// state is the configuration's. The rule is the parse's: the read limit
/// above a cap that is not `0`.
#[must_use]
pub fn coupled_pair_broken(
    overlay: &super::overlay::SessionOverlay,
    coupling: RunnerCoupling,
) -> bool {
    let stated = |key: &str| {
        overlay
            .get(key)
            .and_then(toml::Value::as_integer)
            .and_then(|value| usize::try_from(value).ok())
    };
    let read = stated("runner.read_max_bytes").unwrap_or(coupling.read_max_bytes);
    let cap = stated("runner.max_tool_output_chars").unwrap_or(coupling.max_tool_output_chars);
    cap != 0 && read > cap
}

/// Whether a value parse checks the relations between fields.
///
/// The two doors into [`parse_value_with`]: a session's `/set` checks the
/// limit pair against the effective config the value lands on, and a
/// `/setg` defers the pair to the file, which may have been edited by
/// hand since the session loaded its defaults. Type, bounds and the
/// vocabularies apply through both.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Relations {
    /// The pair is checked against the config the value will land on.
    ///
    /// The session's door: the config is the one the value takes effect
    /// in at once, so a cap under its own read ceiling is refused here,
    /// naming the other side of the relation as it stands.
    Checked,

    /// The pair is left to the document's own validation.
    ///
    /// The file's door: the whole document is validated under the file
    /// lock when it is written, and that refusal names the field — a
    /// cached figure would blame a value the write never touches.
    Deferred,
}

/// Parse one value for `key`, the relations checked or deferred as asked.
///
/// The one body behind both doors: the unset word, the type and bound of
/// each key, the enum vocabularies, and — checked or not — the limit pair.
///
/// # Errors
///
/// Returns a message naming the field and why it was refused when `key`
/// is not a settable value or `value` does not parse into the field's
/// type or past its bound.
fn parse_value_with(
    context: &DchConfig,
    key: &str,
    value: &str,
    relations: Relations,
) -> Result<toml::Value, String> {
    if value == "unset" && matches!(key, "api_key" | "fallback_model" | "copy_command") {
        return Err(format!(
            "{key}: `unset` is the display word for an absent value, not a \
             storable one — drop a session override with /unset {key}, or a default \
             with /unsetg {key}"
        ));
    }
    let integer = |raw: u64, field: &str| -> Result<toml::Value, String> {
        let signed = i64::try_from(raw)
            .map_err(|_| format!("{field}: {raw} is out of the range a config value holds"))?;
        Ok(toml::Value::Integer(signed))
    };
    let whole = |field: &str| -> Result<u64, String> {
        let parsed: usize = parse::<usize>(field, value)?;
        u64::try_from(parsed)
            .map_err(|_| format!("{field}: {parsed} is out of the range a config value holds"))
    };
    match key {
        "model" => Ok(toml::Value::String(value.to_string())),
        "base_url" | "fallback_model" | "api_key" | "copy_command" | "theme" => {
            Ok(toml::Value::String(value.to_string()))
        }
        "api_type" => parsed_enum::<ApiType>(key, value),
        "max_tokens" => integer(u64::from(parse::<u32>(key, value)?), key),
        "context_window" | "request_timeout_secs" => integer(parse::<u64>(key, value)?, key),
        "reasoning_effort" => {
            if !is_reasoning_effort(value) {
                return Err(format!(
                    "reasoning_effort must be one of {} (in rung order), not {value:?}",
                    REASONING_EFFORT_WIRE_NAMES.join(", ")
                ));
            }
            Ok(toml::Value::String(value.to_string()))
        }
        "prompt_cache"
        | "no_color"
        | "mouse_capture"
        | "auto_compact"
        | "parallel_tool_dispatch"
        | "json_logs"
        | "redact_secrets"
        | "skills_enabled"
        | "skills_project"
        | "skills_user" => Ok(toml::Value::Boolean(parse::<bool>(key, value)?)),
        "skills_max_catalog_chars" => {
            let chars = whole(key)?;
            if chars < u64::try_from(MIN_CATALOG_CHARS).unwrap_or(u64::MAX) {
                return Err(format!(
                    "skills_max_catalog_chars must be at least {MIN_CATALOG_CHARS}, not {chars}"
                ));
            }
            integer(chars, key)
        }
        "skills_max_body_bytes" => {
            let bytes = whole(key)?;
            if bytes < u64::try_from(MIN_BODY_BYTES).unwrap_or(u64::MAX) {
                return Err(format!(
                    "skills_max_body_bytes must be at least {MIN_BODY_BYTES}, not {bytes}"
                ));
            }
            integer(bytes, key)
        }
        "verbosity" => parsed_enum::<Verbosity>(key, value),
        "strip_position" => parsed_enum::<StripPosition>(key, value),
        "strip_style" => parsed_enum::<StripStyle>(key, value),
        "path_style" => parsed_enum::<PathStyle>(key, value),
        "diff_layout" => parsed_enum::<DiffLayout>(key, value),
        "diff_palette" => parsed_enum::<DiffPalette>(key, value),
        "caret_display" => parsed_enum::<CaretDisplay>(key, value),
        "max_turns" | "read_max_lines" => integer(whole(key)?, key),
        "turn_timeout_secs" => {
            let timeout = parse::<u64>(key, value)?;
            if timeout < TURN_TIMEOUT_FLOOR_SECS {
                return Err(format!(
                    "turn_timeout_secs must be at least {TURN_TIMEOUT_FLOOR_SECS}, not {timeout}"
                ));
            }
            integer(timeout, key)
        }
        "compact_threshold" => {
            let threshold = parse::<u8>(key, value)?;
            if threshold > 100 {
                return Err(format!(
                    "compact_threshold must be 0..=100, not {threshold}"
                ));
            }
            Ok(toml::Value::Integer(i64::from(threshold)))
        }
        "compactor" => parsed_enum::<CompactorSelection>(key, value),
        "permission_mode" => parsed_enum::<PermissionMode>(key, value),
        "read_max_bytes" => {
            let ceiling = whole(key)?;
            let cap = context.runner.max_tool_output_chars;
            if relations == Relations::Checked
                && cap != 0
                && ceiling > u64::try_from(cap).unwrap_or(u64::MAX)
            {
                return Err(format!(
                    "read_max_bytes must not exceed max_tool_output_chars = {cap}, not {ceiling}"
                ));
            }
            integer(ceiling, key)
        }
        "max_tool_output_chars" => {
            let cap = whole(key)?;
            let ceiling = context.runner.read_max_bytes;
            if relations == Relations::Checked
                && cap != 0
                && u64::try_from(ceiling).unwrap_or(u64::MAX) > cap
            {
                return Err(format!(
                    "max_tool_output_chars must be 0 (no cap) or at least read_max_bytes = \
                     {ceiling}, not {cap}"
                ));
            }
            integer(cap, key)
        }
        "log_level" => {
            if !is_log_level(value) {
                return Err(format!(
                    "log_level must be one of {}, not {value:?}",
                    LOG_LEVEL_NAMES.join(", ")
                ));
            }
            Ok(toml::Value::String(value.to_string()))
        }
        "telemetry_detail" => parsed_enum::<DetailConfig>(key, value),
        _ => Err(format!("no such setting: {key}")),
    }
}

/// Whether `key` names a settable value.
///
/// Membership in [`KEYS`] — the one vocabulary the value commands,
/// `/config`, and `Tab` completion all share.
#[must_use]
pub fn is_key(key: &str) -> bool {
    KEYS.contains(&key)
}

/// Parse an enum value through serde's own renaming.
///
/// The value is quoted and handed to the enum's `Deserialize`, then spelled
/// back through the enum's own `Serialize`, so what lands in the document is
/// exactly the word the file carries — never a second spelling to keep in
/// step.
///
/// # Errors
///
/// Returns serde's message, prefixed with the key, when `value` does not
/// deserialize into `T`.
fn parsed_enum<T>(key: &str, value: &str) -> Result<toml::Value, String>
where
    T: DeserializeOwned + serde::Serialize,
{
    let parsed = parse::<T>(key, value)?;
    Ok(toml::Value::String(name_of(&parsed)))
}

/// Parse a scalar or enum value the way the config file would.
///
/// Numbers and bools parse from their literal text; an enum parses from a
/// quoted string so serde applies the enum's own `rename_all` — the accepted
/// spellings are exactly the file's.
///
/// # Errors
///
/// Returns serde's message, prefixed with the key, when `value` does not
/// deserialize into `T`.
fn parse<T>(key: &str, value: &str) -> Result<T, String>
where
    T: DeserializeOwned,
{
    let jsonish = match value {
        "true" | "false" => value.to_string(),
        other if looks_numeric(other) => other.to_string(),
        other => format!("\"{other}\""),
    };
    serde_json::from_str::<T>(&jsonish).map_err(|err| format!("{key}: {err}"))
}

/// Whether `text` looks like a JSON number (a leading digit or sign).
///
/// The parser's disambiguator: a numeric-looking value parses bare
/// while anything else is quoted, so an enum named `42` could still be
/// spelled — a number is read as a number because nothing else reads
/// that way.
fn looks_numeric(text: &str) -> bool {
    matches!(text.as_bytes().first(), Some(b'0'..=b'9' | b'-'))
}

/// Render an enum by the string its config field serializes to.
///
/// Round-trips through serde's own serialization so the accepted
/// spelling is whatever `rename_all` produced — the same word the file
/// carries, never a second spelling to keep in step.
fn name_of<T>(value: &T) -> String
where
    T: serde::Serialize,
{
    serde_json::to_value(value)
        .ok()
        .map_or_default(|value| match value.as_str() {
            Some(text) => text.to_string(),
            None => value.to_string(),
        })
}

/// Render an optional scalar: its value or `unset` when absent.
///
/// The word the file's omission spells — what `/config` shows for a
/// value the file never set, and the shape the display uses for keys
/// whose absence is itself a setting.
fn opt_render<T>(value: Option<T>) -> String
where
    T: serde::Serialize,
{
    match value {
        Some(value) => {
            serde_json::to_value(value)
                .ok()
                .map_or_default(|value| match value.as_str() {
                    Some(text) => text.to_string(),
                    None => value.to_string(),
                })
        }
        None => "unset".to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::DchConfig;

    #[test]
    fn every_key_has_a_live_class_a_path_and_a_renderer() {
        let config = DchConfig::default();
        for key in KEYS {
            assert!(
                live(key).is_some(),
                "{key} should be classed for how it takes effect"
            );
            assert!(is_key(key), "{key} is in the command vocabulary");
            assert!(
                path(key).is_some(),
                "{key} should name its dotted config path"
            );
            assert!(
                get(&config, key).is_some(),
                "{key} should render a current value"
            );
        }
    }

    #[test]
    fn every_path_names_a_section_the_config_actually_has() {
        // The overlay stores the file's own shape; a path that names no
        // section of the document would write a key no load could read
        // back. Each path's first segment must be one of DchConfig's
        // fields, spelled as it serializes.
        for key in KEYS {
            let spelled = path(key).expect("every key has a path");
            let section = spelled.split('.').next().expect("a non-empty path");
            let rendered = serde_json::to_value(DchConfig::default()).expect("serializes");
            assert!(
                rendered.get(section).is_some(),
                "{key}'s path {spelled:?} names no section the config carries"
            );
        }
    }

    #[test]
    fn the_settings_screen_reads_and_writes_the_detail_setting() {
        let config = DchConfig::default();
        assert_eq!(
            get(&config, "telemetry_detail").as_deref(),
            Some("off"),
            "the default detail reads as off"
        );
        let parsed = parse_value(&config, "telemetry_detail", "full").expect("full is a level");
        assert_eq!(
            parsed,
            toml::Value::String("full".to_string()),
            "the parse writes the level the loader would have read"
        );
        let err = parse_value(&config, "telemetry_detail", "everything")
            .expect_err("an unknown level is refused");
        assert!(
            err.contains("everything"),
            "the refusal names the value: {err}"
        );
        assert_eq!(
            value_candidates("telemetry_detail"),
            Some(&["off", "lifecycle", "full", "trace"][..]),
            "the screen offers every level the file accepts"
        );
        assert_eq!(
            live("telemetry_detail"),
            Some(Live::NextLaunch),
            "the detail is process state, read when dch starts"
        );
    }

    #[test]
    fn a_scalar_parses_as_its_document_value() {
        let config = DchConfig::default();
        assert_eq!(
            parse_value(&config, "verbosity", "verbose").expect("verbose parses"),
            toml::Value::String("verbose".to_string()),
        );
        assert_eq!(
            parse_value(&config, "max_turns", "64").expect("64 parses"),
            toml::Value::Integer(64),
        );
        assert_eq!(
            parse_value(&config, "auto_compact", "false").expect("false parses"),
            toml::Value::Boolean(false),
        );
        assert_eq!(
            parse_value(&config, "caret_display", "static").expect("static parses"),
            toml::Value::String("static".to_string()),
            "a static caret parses as the file's own spelling"
        );
        assert_eq!(
            get(&DchConfig::default(), "api_key").as_deref(),
            Some("unset"),
            "an absent key renders as unset, like every other optional leaf"
        );
    }

    #[test]
    fn an_enum_parses_only_in_the_files_own_spelling() {
        let defaults = DchConfig::default();
        for key in [
            "api_type",
            "verbosity",
            "strip_position",
            "strip_style",
            "path_style",
            "diff_layout",
            "diff_palette",
            "compactor",
            "permission_mode",
        ] {
            let spelling = get(&defaults, key).expect("every enum key renders its default");
            let parsed = parse_value(&defaults, key, &spelling)
                .unwrap_or_else(|err| panic!("{key} accepts {spelling}: {err}"));
            assert_eq!(
                parsed,
                toml::Value::String(spelling),
                "{key} settles on the file's own spelling"
            );
        }
        assert!(
            parse_value(&defaults, "diff_layout", "Inline").is_err(),
            "a display-cased spelling is refused, not folded"
        );
        assert!(
            parse_value(&defaults, "diff_palette", "Soft").is_err(),
            "a display-cased palette spelling is refused, not folded"
        );
    }

    #[test]
    fn runner_inputs_ignore_the_keys_no_rebuild_can_move() {
        // The comparison keeps what a runner is built from: a display key,
        // a next-launch key and the permission mode move nothing, while a
        // construction key and a table the vocabulary does not cover do.
        let before = DchConfig::default();
        let mut after = DchConfig::default();
        after.display.theme = "nord".to_string();
        after.display.mouse_capture = !before.display.mouse_capture;
        after.telemetry.json_logs = !before.telemetry.json_logs;
        after.runner.permission_mode = PermissionMode::ReadOnly;
        assert!(
            !runner_inputs_differ(&before, &after),
            "display, next-launch and mode keys are not runner inputs"
        );
        after.runner.max_turns = before.runner.max_turns.saturating_add(1);
        assert!(
            runner_inputs_differ(&before, &after),
            "a construction key is"
        );
        let before = DchConfig::default();
        let mut after = DchConfig::default();
        after.mcp.servers.push(crate::config::mcp::McpServerConfig {
            name: "extra".to_string(),
            command: "npx".to_string(),
            args: Vec::new(),
            env: std::collections::BTreeMap::new(),
            tools: None,
        });
        assert!(
            runner_inputs_differ(&before, &after),
            "and so is a table the command vocabulary does not cover"
        );
    }

    #[test]
    fn a_parse_deferring_the_pair_leaves_it_to_the_document() {
        // The /setg door: a cap the cached config would refuse against its
        // own read ceiling parses when the pair is deferred — the file may
        // have been edited by hand since the session loaded, and the whole
        // document's validation under the lock decides. Type, bounds and
        // the vocabularies still apply.
        let mut config = DchConfig::default();
        config.runner.max_tool_output_chars = 60_000;
        config.runner.read_max_bytes = 60_000;
        assert!(
            parse_value(&config, "max_tool_output_chars", "50000").is_err(),
            "the checked parse refuses a cap under the cached read ceiling"
        );
        let deferred = parse_value_deferring_relations(&config, "max_tool_output_chars", "50000")
            .expect("the deferred parse leaves the pair to the document");
        assert_eq!(deferred, toml::Value::Integer(50_000));
        assert!(
            parse_value_deferring_relations(&config, "max_tool_output_chars", "fifty thousand")
                .is_err(),
            "type still applies"
        );
        assert!(
            parse_value_deferring_relations(&config, "compact_threshold", "150").is_err(),
            "a threshold past one hundred is refused though the pair is deferred"
        );
        assert_eq!(
            parse_value_deferring_relations(&config, "theme", "nord")
                .expect("an unrelated key parses as the checked one does"),
            parse_value(&config, "theme", "nord").expect("the checked parse takes it")
        );
    }

    #[test]
    fn a_log_level_the_loader_refuses_is_refused_here_too() {
        // `level` became a loader-refused bound: a value used to persist,
        // announce "saved", and the next start then failed validation
        // over it. The gate shares the loader's own vocabulary.
        let config = DchConfig::default();
        let refused = parse_value(&config, "log_level", "infoo")
            .expect_err("the loader refuses this spelling; the command must refuse it here");
        assert!(
            refused.contains("log_level")
                && refused.contains("off, trace, debug, info, warn, error"),
            "the refusal names the field and the spellings: {refused}"
        );
        for level in LOG_LEVEL_NAMES {
            parse_value(&config, "log_level", level)
                .expect("every spelling the loader takes, the command takes");
        }
        assert_eq!(
            value_candidates("log_level"),
            Some(LOG_LEVEL_NAMES.as_slice()),
            "and the screen offers the same vocabulary"
        );
    }

    #[test]
    fn a_turn_timeout_below_the_loaders_floor_is_refused() {
        // The stored value may never be one the next load refuses: a
        // value below the floor used to persist, announce "applies next
        // session", and brick that session at startup. The gate mirrors
        // the loader's own floor.
        let config = DchConfig::default();
        let refused = parse_value(&config, "turn_timeout_secs", "60")
            .expect_err("the loader refuses this value; the command must refuse it here");
        assert!(
            refused.contains("turn_timeout_secs") && refused.contains("120"),
            "the refusal names the field and the floor: {refused}"
        );
        parse_value(&config, "turn_timeout_secs", "120")
            .expect("the floor itself parses — the bound is inclusive");
    }

    #[test]
    fn a_read_ceiling_above_the_output_cap_is_refused_in_both_directions() {
        // One relation, two doors: raising the read ceiling past the
        // dispatch cap is refused, and so is lowering the cap under the
        // standing ceiling — either mutation leaves a config the loader
        // rejects, so neither may be stored.
        let mut config = DchConfig::default();
        config.runner.max_tool_output_chars = 50_000;
        let refused = parse_value(&config, "read_max_bytes", "60000")
            .expect_err("a whole-file view the cap would always cut is no setting at all");
        assert!(
            refused.contains("read_max_bytes") && refused.contains("max_tool_output_chars"),
            "the refusal names both sides of the relation: {refused}"
        );

        let refused = parse_value(&config, "max_tool_output_chars", "1000")
            .expect_err("a cap under the standing ceiling strands every whole-file read");
        assert!(
            refused.contains("max_tool_output_chars") && refused.contains("read_max_bytes"),
            "the refusal names both sides of the relation: {refused}"
        );
        parse_value(&config, "max_tool_output_chars", "0")
            .expect("zero is the explicit no-cap spelling and always stands");
    }

    #[test]
    fn threshold_over_one_hundred_is_refused() {
        let config = DchConfig::default();
        assert!(
            parse_value(&config, "compact_threshold", "150").is_err(),
            "a threshold past one hundred is refused though the type accepts it"
        );
    }

    #[test]
    fn an_off_ladder_reasoning_effort_is_refused() {
        // A typo'd rung used to persist and announce "applies next
        // session", and the next start died at client construction. The
        // gate reads the same ladder list the loader validates.
        let config = DchConfig::default();
        let refused = parse_value(&config, "reasoning_effort", "hihg")
            .expect_err("a typo is not a rung of the ladder");
        assert!(
            refused.contains("reasoning_effort")
                && refused.contains("hihg")
                && refused.contains("xhigh"),
            "the refusal names the field, the value, and the ladder: {refused}"
        );
        parse_value(&config, "reasoning_effort", "medium").expect("a rung parses");
    }

    #[test]
    fn an_unknown_key_is_not_settable() {
        let config = DchConfig::default();
        assert!(
            parse_value(&config, "nope", "x").is_err(),
            "an unknown key parses no value"
        );
        assert!(
            get(&config, "nope").is_none(),
            "an unknown key renders no value"
        );
        assert!(!is_key("nope"), "an unknown key is not in the vocabulary");
        assert_eq!(path("nope"), None, "an unknown key names no dotted path");
    }

    #[test]
    fn display_side_keys_classify_display_and_the_mode_moves_through_its_cell() {
        // The honest split the notices speak from: keys the renderer
        // answers classify Display — including the strip pair, the place
        // row's spelling, and the copier the live arm rebuilds — the mode
        // is the one shared-cell value, and the process leaves are the
        // five that wait for the next start.
        for key in [
            "theme",
            "verbosity",
            "caret_display",
            "diff_layout",
            "diff_palette",
            "strip_position",
            "strip_style",
            "path_style",
            "copy_command",
        ] {
            assert_eq!(live(key), Some(Live::Display), "{key} renders live");
        }
        assert_eq!(
            live("permission_mode"),
            Some(Live::Shared),
            "the mode moves through the shared cell the gate re-reads"
        );
        for key in [
            "log_level",
            "json_logs",
            "telemetry_detail",
            "mouse_capture",
        ] {
            assert_eq!(
                live(key),
                Some(Live::NextLaunch),
                "{key} waits for dch to start"
            );
        }
        assert_eq!(
            live("no_color"),
            Some(Live::NextLaunch),
            "color is terminal setup, not a render read"
        );
        assert_eq!(
            live("max_turns"),
            Some(Live::Rebuild),
            "the turn cap is read at construction, so its change rides a rebuild"
        );
        assert_eq!(
            live("compactor"),
            Some(Live::Rebuild),
            "the compactor selection is read at construction, so it rides a rebuild"
        );
    }

    #[test]
    fn settable_keys_include_the_skills_scalars() {
        for key in [
            "skills_enabled",
            "skills_project",
            "skills_user",
            "skills_max_catalog_chars",
            "skills_max_body_bytes",
        ] {
            assert!(is_key(key), "{key} is settable");
            assert!(path(key).is_some(), "{key} names a path");
        }
        assert!(!is_key("skills_dirs"), "the lists are read-only");
        assert!(!is_key("skills_disable"), "the lists are read-only");

        let config = DchConfig::default();
        assert_eq!(get(&config, "skills_enabled").as_deref(), Some("true"));
        assert_eq!(
            get(&config, "skills_max_body_bytes").as_deref(),
            Some("131072")
        );
        assert_eq!(
            parse_value(&config, "skills_enabled", "false").expect("a bool"),
            toml::Value::Boolean(false)
        );
        assert_eq!(
            parse_value(&config, "skills_max_catalog_chars", "4096").expect("a whole number"),
            toml::Value::Integer(4096)
        );
        let refused =
            parse_value(&config, "skills_max_catalog_chars", "abc").expect_err("not a number");
        assert!(refused.contains("skills_max_catalog_chars"), "{refused}");
        let low =
            parse_value(&config, "skills_max_body_bytes", "1023").expect_err("under the floor");
        assert!(low.contains("1024"), "{low}");
        let high = parse_value(&config, "skills_max_body_bytes", "1024").expect("the floor itself");
        assert_eq!(high, toml::Value::Integer(1024));
    }

    #[test]
    fn every_boolean_key_offers_its_two_words() {
        // The keys whose parse arm reads a bool: a completion for any of
        // them offers exactly the two spellings the arm accepts, so the
        // table and the setter cannot drift apart one key at a time.
        for key in [
            "no_color",
            "mouse_capture",
            "auto_compact",
            "prompt_cache",
            "parallel_tool_dispatch",
            "json_logs",
            "redact_secrets",
            "skills_enabled",
            "skills_project",
            "skills_user",
        ] {
            assert!(KEYS.contains(&key), "{key} is a settable key");
            assert_eq!(
                value_candidates(key),
                Some(&["true", "false"][..]),
                "{key} offers its two words"
            );
        }
    }

    #[test]
    fn the_compactor_completion_offers_every_configured_spelling() {
        // `rolling` is a selection the config parses and the runner
        // wires — example.config documents all four — so the
        // completion owes it too: a table one short would teach the
        // picker to avoid a spelling the setter accepts.
        assert_eq!(
            value_candidates("compactor"),
            Some(&["truncating", "qa", "structured", "rolling"][..]),
            "the completion table and the config's vocabulary stay one list"
        );
    }

    #[test]
    fn parse_value_returns_the_document_shape_the_overlay_stores() {
        // The overlay stores values spelled as the file spells them, so a
        // parsed value must be the TOML-native shape — a string for a
        // string key, an integer for a numeric one, a boolean for a flag —
        // and the same parse must refuse what the set refuses.
        let config = DchConfig::default();
        assert_eq!(
            parse_value(&config, "theme", "nord").expect("nord parses"),
            toml::Value::String("nord".to_string()),
        );
        assert_eq!(
            parse_value(&config, "max_turns", "42").expect("42 parses"),
            toml::Value::Integer(42),
        );
        assert_eq!(
            parse_value(&config, "auto_compact", "true").expect("true parses"),
            toml::Value::Boolean(true),
        );
        assert!(
            parse_value(&config, "max_turns", "seven").is_err(),
            "a number key takes the file's digits, not a spelled-out count"
        );
        assert!(
            parse_value(&config, "verbosity", "loud").is_err(),
            "an enum takes the file's own spellings only"
        );
        assert!(
            parse_value(&config, "nope", "x").is_err(),
            "an unknown key parses no value"
        );
        assert_eq!(
            parse_value(&config, "api_key", "unset").expect_err("the display word is refused"),
            "api_key: `unset` is the display word for an absent value, not a \
             storable one — drop a session override with /unset api_key, or a default \
             with /unsetg api_key",
        );
    }

    #[test]
    fn the_secret_key_is_flagged() {
        assert!(
            is_secret("api_key"),
            "the key that carries a credential is masked"
        );
        assert!(!is_secret("model"), "the model name is not a secret");
    }
}
