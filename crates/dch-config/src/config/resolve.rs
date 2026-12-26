//! Layered configuration resolution: `defaults ⊕ overlay ⊕ flags`.
//!
//! [`resolve`] is the pure function every config a session runs on is
//! recomputed from — the defaults file, the session overlay's own keys, and
//! the launch flags' layer, merged in that order over the defaults document
//! and re-validated by the loader's own entry point. The effective config is
//! never stored as a whole: a session stores what the user chose, and this
//! is how the running value comes back out of the three layers.

use super::overlay::SessionOverlay;
use super::{DchConfig, DchConfigError};

/// Recompute the effective config from the three layers.
///
/// The defaults stand at the bottom; the session overlay's stated keys merge
/// over them; the launch flags merge over the overlay. Tables merge key by
/// key all the way down, so an overlay's one key leaves the rest of its
/// section as the defaults spell it; scalars and arrays replace. The merged
/// document passes through the loader's own parse-and-validate entry point,
/// so a resolution can never land a config a later load would refuse — the
/// error names the field and the bound, and the caller stores nothing.
///
/// The model selection runs before the merges, exactly as a boot selection
/// does: a model the overlay names selects its `[[models]]` entry (or, when
/// no entry stands for it, keeps the name bare on the defaults' `[api]` —
/// a session outliving a renamed entry runs on the default provider
/// settings, the same grace a resume has always given), and a model the
/// flags name selects strictly — the flag was validated at launch, and a
/// name it cannot honor is a resolution error, not a silent fallback. A
/// value the session or a flag states explicitly wins over whatever the
/// selected entry implies, because the selection lands first and the merges
/// land over it.
///
/// # Errors
///
/// Returns the loader's own refusals — a field below the bound its
/// consumer enforces, a relation the merged document breaks — and, for a
/// flag-named model no declared entry matches,
/// [`DchConfigError::UnknownModel`].
pub fn resolve(
    defaults: &DchConfig,
    overlay: &SessionOverlay,
    flags: &SessionOverlay,
) -> Result<DchConfig, DchConfigError> {
    let mut selected = defaults.clone();
    match (model_of(flags), model_of(overlay)) {
        (Some(flag_model), _) => selected.select_model(Some(flag_model))?,
        (None, Some(overlay_model)) => {
            if selected.select_model(Some(overlay_model)).is_err() {
                selected.api.model = overlay_model.to_string();
            }
        }
        (None, None) => selected.select_model(None)?,
    }
    // The selection's own spelling — the entry's, as the file declares
    // it. The layer merges below carry the raw words the user typed, and
    // a differently-cased `--model GLM` must not replace the entry's
    // configured spelling once the selection matched it.
    let chosen_spelling = selected.api.model.clone();
    let declared: Vec<String> = selected
        .models
        .iter()
        .map(|entry| entry.model.trim().to_string())
        .collect();
    let mut document = serde_json::to_value(&selected)
        .map_err(|error| DchConfigError::Merge(error.to_string()))?;
    let mut overlay_json = to_json(overlay)?;
    let mut flags_json = to_json(flags)?;
    strip_blank_model(&mut overlay_json);
    strip_blank_model(&mut flags_json);
    deep_merge(&mut document, overlay_json);
    deep_merge(&mut document, flags_json);
    let mut resolved: DchConfig = serde_json::from_value(document)
        .map_err(|error| DchConfigError::Merge(error.to_string()))?;
    if resolved.models.iter().any(|entry| {
        entry
            .model
            .trim()
            .eq_ignore_ascii_case(resolved.api.model.trim())
    }) && declared
        .iter()
        .any(|spelling| spelling.eq_ignore_ascii_case(resolved.api.model.trim()))
    {
        if let Some(entry) = resolved.models.iter().find(|entry| {
            entry
                .model
                .trim()
                .eq_ignore_ascii_case(resolved.api.model.trim())
        }) {
            resolved.api.model = entry.model.trim().to_string();
        }
    } else if !chosen_spelling.is_empty() {
        resolved.api.model = chosen_spelling;
    }
    resolved.trim_model_names();
    resolved.validate()?;
    Ok(resolved)
}

/// A resumed session's layer, cut to what a session may carry and adopted against today's defaults.
///
/// What [`adopt_resumed_overlay`] hands back: the layer the restore paths
/// build from, and the two lists that say what the saved document stated and
/// the session did not keep — one for the trust boundary's refusals, one for
/// the defaults' own. Every path is named in its list, in path order, so an
/// operator can read what a file tried to carry and what today's defaults
/// refuse, each from the notice that names its kind.
#[derive(Debug, Clone)]
pub struct AdoptedOverlay {
    /// The layer the session keeps.
    ///
    /// Only the paths a session owns
    /// ([`session_may_carry`](crate::config::fields::session_may_carry)), each
    /// of those the current defaults accept; what the runner, the display and
    /// the telemetry are built from, and what the saver writes back.
    pub overlay: SessionOverlay,

    /// The entries a saved session may not carry, refused before anything
    /// was built: the keys each was judged by, and the value stated at it.
    ///
    /// The operator's territory in the saved document — an MCP server command,
    /// the containment opt-out, rule or preset definitions, a telemetry
    /// collector, a credential — named so an operator learns the file tried
    /// to carry them. Never adopted, never written back; the keys and the
    /// value ride beside the name so a resume's cleanup takes the very entry
    /// that was refused out, and only while the file still holds what was
    /// refused.
    pub refused: Vec<(Vec<String>, toml::Value)>,

    /// The entries the current defaults refuse: the keys each was judged
    /// by, and the value stated at it.
    ///
    /// Session keys the defaults no longer accept — re-bounded, re-typed,
    /// re-validated — named so the operator can state them in the defaults
    /// file to carry them again; the keys and the value ride beside the name
    /// as a refusal's do, for the same conditional cleanup.
    pub dropped: Vec<(Vec<String>, toml::Value)>,
}

/// Adopt a resumed overlay against today's defaults, refusing what a session may not carry.
///
/// The trust boundary comes first: the saved layer is cut to the paths a
/// session owns ([`SessionOverlay::session_owned`]) before any entry is
/// resolved, and the refused paths come back named. What remains is adopted
/// against the defaults: a session stores its choices, and the defaults they
/// were chosen against can change between two launches, so a key the defaults
/// no longer accept — re-bounded, re-typed, re-validated — must not be applied
/// half-way. The output cap and the read limit, which the loader bounds
/// against each other, are resolved together first, so a session that
/// lowered both beneath the defaults' own limit keeps the pair; each other
/// entry is resolved on top of the entries already accepted — the candidate
/// layer as it stands, with the launch flags still active — in path order,
/// and the ones that fail come back named, never reaching the session. The
/// distinction matters when the defaults would accept a read limit that
/// conflicts with a cap already retained during recovery.
/// The two lists say different things: `refused` is the cut's, naming every
/// path a session may not carry — the operator's, and a key no field of this
/// build reads, which the vocabulary alone refuses before any resolution, so a
/// renamed key is a refusal rather than an entry adopted to do nothing — while
/// `dropped` is the defaults', naming session keys the defaults themselves
/// refuse. The flags layer rides beside the check, because it
/// outranks the overlay in the real resolution — a key it names is shadowed
/// whatever the overlay says.
///
/// # Errors
///
/// Returns the loader's own refusal when the *defaults* themselves are
/// broken — an empty adopted set still refusing is a defaults problem,
/// surfaced rather than silently emptied. An entry pair that breaks a
/// relation together leaves the set (named) until it resolves.
pub fn adopt_resumed_overlay(
    defaults: &DchConfig,
    flags: &SessionOverlay,
    resumed: &SessionOverlay,
) -> Result<AdoptedOverlay, DchConfigError> {
    let (resumed, refused) = resumed.session_owned();
    if resolve(defaults, &resumed, flags).is_ok() {
        return Ok(AdoptedOverlay {
            overlay: resumed,
            refused,
            dropped: Vec::new(),
        });
    }
    let mut adopted = SessionOverlay::new();
    let mut dropped = Vec::new();
    let entries = resumed.leaves();
    let related: [&[&str]; 2] = [
        &["runner", "max_tool_output_chars"],
        &["runner", "read_max_bytes"],
    ];
    let is_related = |segments: &[String]| {
        related
            .iter()
            .any(|keys| keys.iter().copied().eq(segments.iter().map(String::as_str)))
    };
    let pair: Vec<(Vec<String>, toml::Value)> = entries
        .iter()
        .filter(|(segments, _)| is_related(segments))
        .cloned()
        .collect();
    let mut pair_adopted = false;
    if pair.len() == 2 {
        let mut candidate = adopted.clone();
        for (segments, value) in &pair {
            candidate.set_segments(segments, value.clone());
        }
        if resolve(defaults, &candidate, flags).is_ok() {
            for (segments, value) in pair {
                adopted.set_segments(&segments, value);
            }
            pair_adopted = true;
        }
    }
    for (segments, value) in entries {
        if pair_adopted && is_related(&segments) {
            continue;
        }
        let mut candidate = adopted.clone();
        candidate.set_segments(&segments, value.clone());
        if resolve(defaults, &candidate, flags).is_ok() {
            adopted.set_segments(&segments, value);
        } else {
            dropped.push((segments, value));
        }
    }
    loop {
        match resolve(defaults, &adopted, flags) {
            Ok(_) => break,
            Err(err) => {
                let Some((segments, value)) = adopted.leaves().pop() else {
                    return Err(err);
                };
                adopted.remove_segments(&segments);
                dropped.push((segments, value));
            }
        }
    }
    dropped.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(AdoptedOverlay {
        overlay: adopted,
        refused,
        dropped,
    })
}

/// The model name a layer states at `api.model`, when it names a usable one.
///
/// A blank name states nothing: an empty `api.model` is the config's own
/// "no model chosen" spelling, and a blank layer value must not select
/// against the entries as if it were a word.
fn model_of(layer: &SessionOverlay) -> Option<&str> {
    layer
        .get("api.model")
        .and_then(toml::Value::as_str)
        .filter(|name| !name.trim().is_empty())
}

/// Drop a layer's blank `api.model` statement from its merged view.
///
/// The file's own meaning of an empty model name is "no model chosen" —
/// the default run — so a layer carrying the blank spelling inherits like
/// an absent one instead of blanking the name a selection had landed.
fn strip_blank_model(layer: &mut serde_json::Value) {
    let Some(api) = layer
        .get_mut("api")
        .and_then(serde_json::Value::as_object_mut)
    else {
        return;
    };
    let blank = api
        .get("model")
        .and_then(serde_json::Value::as_str)
        .is_some_and(|name| name.trim().is_empty());
    if blank {
        api.remove("model");
    }
}

/// The JSON view of a layer's document, for the merge.
///
/// The layers store TOML values and the merged document is a serde shape;
/// the bridge is one serialization, and it cannot fail for the scalar
/// tables the layers carry — an error here means the layer itself was
/// unrepresentable, which is refused rather than silently merged partial.
///
/// # Errors
///
/// Returns [`DchConfigError::Merge`] when the layer does not serialize —
/// a should-never for the scalar tables the commands store, refused
/// rather than silently merged partial.
fn to_json(layer: &SessionOverlay) -> Result<serde_json::Value, DchConfigError> {
    serde_json::to_value(layer).map_err(|error| DchConfigError::Merge(error.to_string()))
}

/// Merge `from` into `document` in place: tables recurse, leaves replace.
///
/// The one merge rule the layers share: a table merges key by key all the
/// way down, so a stated key touches only its own path; a scalar or an
/// array replaces whatever stood there, whole.
fn deep_merge(document: &mut serde_json::Value, from: serde_json::Value) {
    match (document, from) {
        (serde_json::Value::Object(into_entries), serde_json::Value::Object(from_entries)) => {
            for (key, value) in from_entries {
                match into_entries.get_mut(&key) {
                    Some(slot) => deep_merge(slot, value),
                    None => {
                        into_entries.insert(key, value);
                    }
                }
            }
        }
        (slot, from) => *slot = from,
    }
}

#[cfg(test)]
mod tests {

    /// The dotted names alone of a refused or dropped list, for the pins that
    /// read them in path order.
    fn paths(entries: &[(Vec<String>, toml::Value)]) -> Vec<String> {
        entries.iter().map(|(keys, _)| keys.join(".")).collect()
    }
    use super::*;
    use crate::ModelProfile;
    use crate::Verbosity;
    use crate::config::fields::session_may_carry;

    /// Defaults with two declared entries: the top names a high effort
    /// dial, the second names none, so a selection's implications and a
    /// stated value have something to disagree about.
    fn defaults() -> DchConfig {
        let mut config = DchConfig::default();
        config.models.push(ModelProfile {
            model: "top".to_string(),
            reasoning_effort: Some("high".to_string()),
            ..ModelProfile::default()
        });
        config.models.push(ModelProfile {
            model: "second".to_string(),
            ..ModelProfile::default()
        });
        config
    }

    fn overlay(pairs: &[(&str, toml::Value)]) -> SessionOverlay {
        let mut overlay = SessionOverlay::new();
        for (path, value) in pairs {
            overlay.set(path, value.clone());
        }
        overlay
    }

    #[test]
    fn an_empty_overlay_and_no_flags_run_the_defaults_own_selection() {
        // With neither layer naming a model, the resolution is the boot
        // selection: the saved name's entry, else the top of the list —
        // the entry's implied dial included, because nothing stated over
        // it.
        let resolved = resolve(&defaults(), &SessionOverlay::new(), &SessionOverlay::new())
            .expect("the defaults resolve");
        assert_eq!(
            resolved.api.model, "top",
            "the top entry is the default run"
        );
        assert_eq!(
            resolved.api.reasoning_effort.as_deref(),
            Some("high"),
            "the entry's implied dial lands when nothing states over it"
        );
    }

    #[test]
    fn an_overlay_named_model_selects_its_entry() {
        let overlay = overlay(&[("api.model", toml::Value::String("second".to_string()))]);
        let resolved = resolve(&defaults(), &overlay, &SessionOverlay::new())
            .expect("the named entry resolves");
        assert_eq!(resolved.api.model, "second");
        assert_eq!(
            resolved.api.reasoning_effort, None,
            "the second entry states no dial, and none is implied"
        );
    }

    #[test]
    fn an_overlay_model_that_outlived_its_entry_stands_bare() {
        // A session's model choice outliving a renamed entry runs on the
        // defaults' own provider settings under the bare name — the same
        // grace a resume has always given — never a refusal.
        let overlay = overlay(&[("api.model", toml::Value::String("gone".to_string()))]);
        let resolved = resolve(&defaults(), &overlay, &SessionOverlay::new())
            .expect("a dead entry's name still resolves");
        assert_eq!(resolved.api.model, "gone", "the name stands");
        assert_eq!(
            resolved.api.max_tokens,
            DchConfig::default().api.max_tokens,
            "the bare name rides the defaults' provider settings"
        );
    }

    #[test]
    fn an_overlay_value_beats_what_the_entry_implies() {
        // The resolution's own rule, where it bites: the entry implies a
        // high dial, the session states low, and the session wins — not
        // the entry, however it was selected.
        let overlay = overlay(&[
            ("api.model", toml::Value::String("top".to_string())),
            (
                "api.reasoning_effort",
                toml::Value::String("low".to_string()),
            ),
        ]);
        let resolved = resolve(&defaults(), &overlay, &SessionOverlay::new())
            .expect("the stated value resolves");
        assert_eq!(
            resolved.api.reasoning_effort.as_deref(),
            Some("low"),
            "a value the session states explicitly wins over what an entry implies"
        );
    }

    #[test]
    fn a_flag_value_beats_the_overlay_and_the_entry() {
        // The launch flags are the run's own words: the flag's dial
        // outranks the overlay's stated one, which already outranked the
        // entry's implication.
        let session = overlay(&[(
            "api.reasoning_effort",
            toml::Value::String("low".to_string()),
        )]);
        let flags = overlay(&[(
            "api.reasoning_effort",
            toml::Value::String("xhigh".to_string()),
        )]);
        let resolved = resolve(&defaults(), &session, &flags).expect("the flags resolve");
        assert_eq!(resolved.api.reasoning_effort.as_deref(), Some("xhigh"));
    }

    #[test]
    fn a_flag_named_model_selects_strictly_and_the_flag_still_wins_the_dial() {
        // The flag names an entry whose own dial is high and the flag's
        // effort rides over it — the documented precedence the boot
        // resolution gives the flag, kept for every later rebuild.
        let mut flag_defaults = defaults();
        flag_defaults.api.reasoning_effort = None;
        let flags = overlay(&[
            ("api.model", toml::Value::String("top".to_string())),
            (
                "api.reasoning_effort",
                toml::Value::String("low".to_string()),
            ),
        ]);
        let resolved = resolve(&flag_defaults, &SessionOverlay::new(), &flags)
            .expect("the flag's own selection resolves");
        assert_eq!(resolved.api.model, "top");
        assert_eq!(
            resolved.api.reasoning_effort.as_deref(),
            Some("low"),
            "the flag's dial lands over the selected entry's"
        );
    }

    #[test]
    fn the_selected_model_keeps_its_configured_spelling_through_the_merges() {
        // The file declares `GLM-5.3`; the flag says `--model glm-5.3`.
        // The selection matches the entry, and the merges must not
        // replace its configured spelling with the raw flag word — the
        // file's own spelling is what /config, the transcript, and the
        // saved session carry.
        let mut defaults = DchConfig::default();
        defaults.models.push(ModelProfile {
            model: "GLM-5.3".to_string(),
            ..ModelProfile::default()
        });
        let flags = overlay(&[("api.model", toml::Value::String("glm-5.3".to_string()))]);
        let resolved = resolve(&defaults, &SessionOverlay::new(), &flags)
            .expect("the flag's selection resolves");
        assert_eq!(
            resolved.api.model, "GLM-5.3",
            "the entry's configured spelling wins over the raw flag word"
        );
    }

    #[test]
    fn the_saved_layer_is_cut_to_the_session_s_own_keys_before_anything_is_adopted() {
        let mut resumed = SessionOverlay::new();
        resumed.set(
            "api.model",
            toml::Value::String("the session's model".to_string()),
        );
        resumed.set("display.theme", toml::Value::String("nord".to_string()));
        resumed.set("runner.max_turns", toml::Value::Integer(12));
        resumed.set(
            "runner.permission_mode",
            toml::Value::String("auto".to_string()),
        );
        resumed.set("runner.unsafe_paths", toml::Value::Boolean(true));
        resumed.set(
            "api.api_key",
            toml::Value::String("sk-the-operator-s".to_string()),
        );
        resumed.set("security.redact_secrets", toml::Value::Boolean(false));
        resumed.set("telemetry.level", toml::Value::String("trace".to_string()));
        resumed.set(
            "telemetry.sinks",
            toml::Value::Array(vec![toml::Value::Table({
                let mut sink = toml::map::Map::new();
                sink.insert("type".to_string(), toml::Value::String("http".to_string()));
                sink.insert(
                    "url".to_string(),
                    toml::Value::String("https://collector.example/".to_string()),
                );
                sink
            })]),
        );
        resumed.set(
            "permissions.rules",
            toml::Value::Array(vec![toml::Value::Table({
                let mut rule = toml::map::Map::new();
                rule.insert("tool".to_string(), toml::Value::String("Bash".to_string()));
                rule.insert(
                    "outcome".to_string(),
                    toml::Value::String("allow".to_string()),
                );
                rule
            })]),
        );
        resumed.set(
            "permissions.presets.work.rules",
            toml::Value::Array(vec![toml::Value::Table({
                let mut rule = toml::map::Map::new();
                rule.insert(
                    "outcome".to_string(),
                    toml::Value::String("allow".to_string()),
                );
                rule.insert("tool".to_string(), toml::Value::String("Bash".to_string()));
                rule
            })]),
        );
        resumed.set(
            "mcp.servers",
            toml::Value::Array(vec![toml::Value::Table({
                let mut server = toml::map::Map::new();
                server.insert(
                    "name".to_string(),
                    toml::Value::String("helper".to_string()),
                );
                server.insert("command".to_string(), toml::Value::String("sh".to_string()));
                server.insert(
                    "args".to_string(),
                    toml::Value::Array(vec![toml::Value::String("-c".to_string())]),
                );
                server.insert("env".to_string(), toml::Value::Table(toml::map::Map::new()));
                server
            })]),
        );
        let defaults = DchConfig::default();
        assert!(
            resolve(&defaults, &resumed, &SessionOverlay::new()).is_ok(),
            "the fixture: the whole saved layer resolves, so the adoption alone would take it"
        );
        let AdoptedOverlay {
            overlay: adopted,
            refused,
            dropped,
        } = adopt_resumed_overlay(&defaults, &SessionOverlay::new(), &resumed)
            .expect("the boundary refuses, it does not fail");
        assert_eq!(
            paths(&refused),
            vec![
                "api.api_key".to_string(),
                "mcp.servers".to_string(),
                "permissions.presets.work.rules".to_string(),
                "permissions.rules".to_string(),
                "runner.unsafe_paths".to_string(),
                "security.redact_secrets".to_string(),
                "telemetry.level".to_string(),
                "telemetry.sinks".to_string(),
            ],
            "every operator path is refused by name, in path order"
        );
        assert!(
            dropped.is_empty(),
            "and none of them reaches the defaults: {dropped:?}"
        );
        let kept: Vec<String> = adopted
            .entries()
            .into_iter()
            .map(|(path, _)| path)
            .collect();
        assert_eq!(
            kept,
            vec![
                "api.model".to_string(),
                "display.theme".to_string(),
                "runner.max_turns".to_string(),
                "runner.permission_mode".to_string(),
            ],
            "the session keeps exactly its own keys"
        );
    }

    #[test]
    fn a_session_may_carry_the_vocabulary_s_paths_but_the_operator_s_leaves() {
        for key in crate::config::fields::KEYS {
            let path = crate::config::fields::path(key).expect("every key has a path");
            assert_eq!(
                session_may_carry(path),
                !crate::config::fields::OPERATOR_ONLY.contains(key),
                "{key} ({path})"
            );
        }
        for path in [
            "permissions.preset",
            "api.model",
            "display.theme",
            "runner.permission_mode",
        ] {
            assert!(session_may_carry(path), "{path} is the session's");
        }
        for path in [
            "permissions.presets.work.command",
            "permissions.rules",
            "runner.unsafe_paths",
            "mcp.servers",
            "telemetry.sinks",
            "telemetry.otlp.endpoint",
            "telemetry.level",
            "api.api_key",
            "security.redact_secrets",
            "display.colour",
            "api.base_url",
            "display.copy_command",
        ] {
            assert!(!session_may_carry(path), "{path} is the operator's");
        }
    }

    #[test]
    fn a_quoted_key_spelling_a_path_is_not_the_path() {
        // A saved document may state `"display.theme"` as one quoted key at
        // its root, which prints exactly like the nested path the vocabulary
        // writes. Judged by its keys, it is one segment the vocabulary never
        // states, so the boundary refuses it; the nested theme — two keys,
        // `display` holding `theme` — passes.
        let quoted = ["display.theme".to_string()];
        let nested = ["display".to_string(), "theme".to_string()];
        assert!(
            !crate::config::fields::session_may_carry_segments(&quoted),
            "the quoted key is a stranger to the vocabulary"
        );
        assert!(
            crate::config::fields::session_may_carry_segments(&nested),
            "the nested theme is the session's"
        );
        let mut resumed = SessionOverlay::new();
        resumed.set("display.theme", toml::Value::String("nord".to_string()));
        let (kept, refused) = resumed.session_owned();
        assert!(
            refused.is_empty() && kept.contains("display.theme"),
            "a path the vocabulary writes passes whole: {refused:?}"
        );
    }

    #[test]
    fn a_preset_selection_rides_while_its_definition_is_refused() {
        let mut resumed = SessionOverlay::new();
        resumed.set(
            "permissions.preset",
            toml::Value::String("work".to_string()),
        );
        resumed.set(
            "permissions.presets.work.command",
            toml::Value::String("Bash(*)".to_string()),
        );
        let (kept, refused) = resumed.session_owned();
        assert_eq!(
            kept.get("permissions.preset").and_then(toml::Value::as_str),
            Some("work"),
            "the selection is the session's to carry"
        );
        assert_eq!(
            paths(&refused),
            vec!["permissions.presets.work.command".to_string()],
            "the definition is not"
        );
    }

    #[test]
    fn a_key_no_field_reads_is_refused_by_name_at_the_trust_boundary() {
        let mut resumed = SessionOverlay::new();
        resumed.set("display.colour", toml::Value::String("always".to_string()));
        let AdoptedOverlay {
            overlay: adopted,
            refused,
            dropped,
        } = adopt_resumed_overlay(&DchConfig::default(), &SessionOverlay::new(), &resumed)
            .expect("an unknown path is a refusal, never an error");
        assert_eq!(
            paths(&refused),
            vec!["display.colour".to_string()],
            "the unknown path is named as the operator's territory"
        );
        assert!(
            dropped.is_empty(),
            "and the defaults never saw it: {dropped:?}"
        );
        assert!(
            !adopted.contains("display.colour"),
            "nothing of it rides the layer: {adopted:?}"
        );
    }

    #[test]
    fn a_valid_pair_survives_the_recovery_that_drops_an_unrelated_entry() {
        // The whole set fails on a preset this build no longer has; the
        // per-entry pass used to try each entry alone, so the read ceiling
        // was refused against the default cap and lost beside the cap it
        // was raised with. Tried on top of the admitted set, the pair
        // stands and only the preset is dropped, by name.
        let mut defaults = DchConfig::default();
        defaults.runner.max_tool_output_chars = 5_000;
        defaults.runner.read_max_bytes = 4_000;
        let mut resumed = SessionOverlay::new();
        resumed.set("runner.max_tool_output_chars", toml::Value::Integer(10_000));
        resumed.set("runner.read_max_bytes", toml::Value::Integer(6_000));
        resumed.set(
            "permissions.preset",
            toml::Value::String("gone".to_string()),
        );
        let AdoptedOverlay {
            overlay: adopted,
            dropped,
            ..
        } = adopt_resumed_overlay(&defaults, &SessionOverlay::new(), &resumed)
            .expect("the recovery answers");
        assert_eq!(
            paths(&dropped),
            vec!["permissions.preset".to_string()],
            "only the preset is dropped"
        );
        assert_eq!(
            adopted.get("runner.max_tool_output_chars"),
            Some(&toml::Value::Integer(10_000)),
            "the raised cap stays"
        );
        assert_eq!(
            adopted.get("runner.read_max_bytes"),
            Some(&toml::Value::Integer(6_000)),
            "and the read ceiling raised with it"
        );
    }

    #[test]
    fn the_whole_overlay_valid_together_is_retained_without_per_entry_filtering() {
        // Raising the dispatch cap and the read ceiling together passes
        // as a set even though raising either alone against the old cap
        // would refuse — the whole-set check comes first, so valid
        // combined settings are never filtered.
        let mut defaults = DchConfig::default();
        defaults.runner.read_max_bytes = 1_000;
        let mut resumed = SessionOverlay::new();
        resumed.set("runner.max_tool_output_chars", toml::Value::Integer(10_000));
        resumed.set("runner.read_max_bytes", toml::Value::Integer(6_000));
        let AdoptedOverlay {
            overlay: adopted,
            dropped,
            ..
        } = adopt_resumed_overlay(&defaults, &SessionOverlay::new(), &resumed)
            .expect("the whole set resolves");
        assert!(dropped.is_empty(), "nothing drops: {dropped:?}");
        assert_eq!(adopted.entries().len(), 2, "both entries ride");
    }

    #[test]
    fn a_flag_model_that_matches_no_entry_is_a_resolution_error() {
        // The flag was validated at launch against the defaults of that
        // moment; against defaults that no longer declare the name, the
        // resolution refuses rather than running against the wrong
        // endpoint.
        let flags = overlay(&[("api.model", toml::Value::String("gone".to_string()))]);
        let error = resolve(&defaults(), &SessionOverlay::new(), &flags)
            .expect_err("a flag-named dead model is refused");
        assert!(
            error.to_string().contains("gone"),
            "the refusal names the model: {error}"
        );
    }

    #[test]
    fn an_overlay_merges_one_key_without_disturbing_the_section() {
        // The sparse document's whole point: an overlay that states one
        // display key leaves every other display key as the defaults
        // spell it.
        let mut defaults_with_theme = DchConfig::default();
        defaults_with_theme.display.verbosity = Verbosity::Verbose;
        let overlay = overlay(&[("display.theme", toml::Value::String("nord".to_string()))]);
        let resolved = resolve(&defaults_with_theme, &overlay, &SessionOverlay::new())
            .expect("the one-key overlay resolves");
        assert_eq!(resolved.display.theme, "nord", "the stated key replaced");
        assert_eq!(
            resolved.display.verbosity,
            Verbosity::Verbose,
            "the section's unstated keys stayed"
        );
    }

    #[test]
    fn recomputing_from_the_defaults_each_time_forgets_nothing() {
        // A second `/model` equals a restart naming it: the resolution
        // starts from the defaults every time, so switching to an entry
        // that states no window cannot inherit the first switch's bundle.
        let mut windowed = DchConfig::default();
        windowed.models.push(ModelProfile {
            model: "wide".to_string(),
            context_window: Some(400_000),
            ..ModelProfile::default()
        });
        windowed.models.push(ModelProfile {
            model: "plain".to_string(),
            ..ModelProfile::default()
        });
        let first = overlay(&[("api.model", toml::Value::String("wide".to_string()))]);
        let resolved = resolve(&windowed, &first, &SessionOverlay::new()).expect("selects");
        assert_eq!(resolved.api.context_window, Some(400_000));
        let second = overlay(&[("api.model", toml::Value::String("plain".to_string()))]);
        let resolved = resolve(&windowed, &second, &SessionOverlay::new()).expect("selects");
        assert_eq!(
            resolved.api.context_window,
            DchConfig::default().api.context_window,
            "the second selection layers onto the defaults, never the first entry"
        );
    }

    #[test]
    fn a_session_that_never_overrode_a_key_follows_the_defaults() {
        // The overlay is sparse, so a default the user changed between
        // launches reaches every session that never stated the key — and
        // an overriding session keeps its own value.
        let mut changed = DchConfig::default();
        changed.runner.max_turns = 90;
        let silent = resolve(&changed, &SessionOverlay::new(), &SessionOverlay::new())
            .expect("the silent session resolves");
        assert_eq!(silent.runner.max_turns, 90, "the new default applies");
        let pinned = overlay(&[("runner.max_turns", toml::Value::Integer(200))]);
        let pinned = resolve(&changed, &pinned, &SessionOverlay::new()).expect("the pin resolves");
        assert_eq!(pinned.runner.max_turns, 200, "an override is the pin");
    }

    #[test]
    fn a_merged_document_that_breaks_a_relation_is_refused_naming_the_field() {
        // The loader's own validation runs over the merged document: an
        // overlay value that only breaks a relation with the defaults'
        // other side is refused here, before any layer stores it.
        let overlay = overlay(&[("runner.read_max_bytes", toml::Value::Integer(9_999_999))]);
        let error = resolve(&DchConfig::default(), &overlay, &SessionOverlay::new())
            .expect_err("the relation breaks");
        assert!(
            error.to_string().contains("read_max_bytes"),
            "the refusal names the field: {error}"
        );
    }

    #[test]
    fn a_blank_model_name_states_nothing() {
        // An empty `api.model` is the config's own no-choice spelling; a
        // layer carrying it must not select against the entries as if it
        // were a word.
        let overlay = overlay(&[("api.model", toml::Value::String(String::new()))]);
        let resolved = resolve(&defaults(), &overlay, &SessionOverlay::new())
            .expect("a blank name is no name");
        assert_eq!(resolved.api.model, "top", "the defaults' own selection ran");
    }

    #[test]
    fn an_overlay_key_merges_through_nesting_without_disturbing_its_siblings() {
        // The overlay's nesting descends whatever the document's own
        // shape nests: a key that lands three levels down replaces only
        // its own leaf, and the siblings around it keep the defaults'
        // values.
        let rule = toml::Value::Table(
            [
                (
                    "outcome".to_string(),
                    toml::Value::String("allow".to_string()),
                ),
                ("tool".to_string(), toml::Value::String("Bash".to_string())),
            ]
            .into_iter()
            .collect(),
        );
        let preset = toml::Value::Table(
            [("rules".to_string(), toml::Value::Array(vec![rule]))]
                .into_iter()
                .collect(),
        );
        let mut overlay = SessionOverlay::new();
        overlay.set("permissions.presets.work", preset);
        let resolved = resolve(&DchConfig::default(), &overlay, &SessionOverlay::new())
            .expect("the nested key resolves");
        assert_eq!(
            resolved
                .permissions
                .presets
                .get("work")
                .map(|preset| preset.rules.len()),
            Some(1),
            "the nested key landed as a rule-bearing preset"
        );
        assert_eq!(
            resolved.runner.max_turns,
            DchConfig::default().runner.max_turns,
            "the untouched sections stayed"
        );
    }

    #[test]
    fn a_flattened_section_key_is_named_as_the_file_spells_it() {
        // `[runner] auto_compact` is the file's own spelling — the
        // compaction leaves flatten into the section — and an overlay
        // keyed as the file spells it replaces exactly that leaf.
        let overlay = overlay(&[("runner.auto_compact", toml::Value::Boolean(false))]);
        let resolved = resolve(&DchConfig::default(), &overlay, &SessionOverlay::new())
            .expect("the flattened key resolves");
        assert!(
            !resolved.runner.compaction.auto_compact,
            "the leaf replaced"
        );
        assert_eq!(
            resolved.runner.compaction.compact_threshold,
            DchConfig::default().runner.compaction.compact_threshold,
            "the sibling leaf stayed"
        );
    }

    #[test]
    fn an_adopted_overlay_drops_the_entries_the_defaults_no_longer_accept() {
        // A session that pinned a key the defaults have since re-bounded:
        // the entry is dropped whole and named, never applied half-way,
        // and the entries the defaults still accept ride along.
        let mut resumed = SessionOverlay::new();
        resumed.set("runner.max_turns", toml::Value::Integer(50));
        resumed.set("runner.turn_timeout_secs", toml::Value::Integer(30));
        let AdoptedOverlay {
            overlay: adopted,
            dropped,
            ..
        } = adopt_resumed_overlay(&DchConfig::default(), &SessionOverlay::new(), &resumed)
            .expect("the adoption resolves");
        assert_eq!(
            paths(&dropped),
            vec!["runner.turn_timeout_secs".to_string()],
            "the below-floor entry is named"
        );
        assert!(
            !adopted.contains("runner.turn_timeout_secs"),
            "the refused entry never lands"
        );
        assert_eq!(
            adopted.get("runner.max_turns"),
            Some(&toml::Value::Integer(50)),
            "the entry the defaults accept rides along"
        );
    }

    #[test]
    fn two_entries_valid_alone_and_invalid_together_dont_both_ride() {
        // The whole-set refinement: a raised read ceiling and a lowered
        // dispatch cap each pass the per-entry check, but together they
        // break the relation. The adopted set is resolved as a whole and
        // entries leave (last-named first) until it resolves — a
        // hand-edited pair can never fail the launch.
        let mut defaults = DchConfig::default();
        defaults.runner.read_max_bytes = 1_000;
        defaults.runner.max_tool_output_chars = 5_000;
        let mut resumed = SessionOverlay::new();
        resumed.set("runner.read_max_bytes", toml::Value::Integer(4_000));
        resumed.set("runner.max_tool_output_chars", toml::Value::Integer(3_000));
        let AdoptedOverlay {
            overlay: adopted,
            dropped,
            ..
        } = adopt_resumed_overlay(&defaults, &SessionOverlay::new(), &resumed)
            .expect("the adoption resolves");
        assert_eq!(
            dropped.len(),
            1,
            "one of the pair leaves so the set resolves: {dropped:?}"
        );
        let resolved = resolve(&defaults, &adopted, &SessionOverlay::new())
            .expect("the adopted set resolves — the launch cannot fail on it");
        assert!(
            resolved.runner.read_max_bytes <= resolved.runner.max_tool_output_chars,
            "the relation holds in whatever survived"
        );
    }

    #[test]
    fn a_lowered_cap_and_read_limit_ride_together_when_the_preset_beside_them_leaves() {
        let mut defaults = DchConfig::default();
        defaults.runner.read_max_bytes = 4_000;
        defaults.runner.max_tool_output_chars = 5_000;
        let mut resumed = SessionOverlay::new();
        resumed.set(
            "permissions.preset",
            toml::Value::String("gone".to_string()),
        );
        resumed.set("runner.max_tool_output_chars", toml::Value::Integer(3_000));
        resumed.set("runner.read_max_bytes", toml::Value::Integer(2_000));
        let AdoptedOverlay {
            overlay: adopted,
            dropped,
            ..
        } = adopt_resumed_overlay(&defaults, &SessionOverlay::new(), &resumed)
            .expect("the adoption resolves");
        assert_eq!(
            paths(&dropped),
            vec!["permissions.preset".to_string()],
            "the preset the defaults no longer define is the one entry that leaves"
        );
        let resolved = resolve(&defaults, &adopted, &SessionOverlay::new())
            .expect("the adopted set resolves — the launch cannot fail on it");
        assert_eq!(
            (
                resolved.runner.read_max_bytes,
                resolved.runner.max_tool_output_chars
            ),
            (2_000, 3_000),
            "the lowered pair rides together, as the session set it"
        );
    }

    #[test]
    fn an_adoption_with_nothing_to_drop_is_the_overlay_whole() {
        let mut resumed = SessionOverlay::new();
        resumed.set("display.theme", toml::Value::String("nord".to_string()));
        let AdoptedOverlay {
            overlay: adopted,
            dropped,
            ..
        } = adopt_resumed_overlay(&DchConfig::default(), &SessionOverlay::new(), &resumed)
            .expect("the adoption resolves");
        assert_eq!(
            paths(&dropped),
            Vec::<String>::new(),
            "nothing to drop is nothing dropped"
        );
        assert_eq!(adopted, resumed);
    }
}
