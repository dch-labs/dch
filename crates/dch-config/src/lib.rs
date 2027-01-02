//! TOML configuration loading for `dch`.
//!
//! [`DchConfig`] is the root table; every section type is re-exported
//! here, so consumers import from the crate root alone.

#![warn(missing_docs)]
// Tests assert on internals and fixtures: panicking helpers,
// `unwrap` and `expect` on states the fixture itself built, and
// docs-free test fns are the test canon, so the denied-lint set
// stands down for the whole crate under `cfg(test)` — one
// justification, in one place, instead of one per module.
#![cfg_attr(
    test,
    allow(
        clippy::arithmetic_side_effects,
        clippy::expect_used,
        clippy::indexing_slicing,
        clippy::let_underscore_must_use,
        clippy::missing_errors_doc,
        clippy::missing_panics_doc,
        clippy::panic,
        clippy::unwrap_used,
    )
)]

mod config;

pub use self::config::api::{
    ApiConfig, ApiType, FALLBACK_CONTEXT_WINDOW, REASONING_EFFORT_WIRE_NAMES, is_reasoning_effort,
};
pub use self::config::defaults::{WrittenDefaults, remove_default, set_default};
pub use self::config::display::{
    CaretDisplay, DiffLayout, DiffPalette, DisplayConfig, PathStyle, SplashColors, StripPosition,
    StripStyle, Verbosity,
};
pub use self::config::fields;
pub use self::config::mcp::{McpConfig, McpServerConfig};
pub use self::config::models::ModelProfile;
pub use self::config::overlay::SessionOverlay;
pub use self::config::permissions::{
    MatcherParts, PermissionMode, PermissionRuleConfig, PermissionRuleOutcome, PermissionsConfig,
    SharedPermissionMode,
};
pub use self::config::project::{ProjectConfig, TechProfile};
pub use self::config::resolve::{AdoptedOverlay, adopt_resumed_overlay, resolve};
pub use self::config::runner::{
    CompactorSelection, Role, RoleOverride, RunnerConfig, TURN_TIMEOUT_FLOOR_SECS,
    check_repetition_min_period_bytes,
};
pub use self::config::security::SecurityConfig;
pub use self::config::skills::{
    DEFAULT_MAX_BODY_BYTES, DEFAULT_MAX_CATALOG_CHARS, MIN_BODY_BYTES, MIN_CATALOG_CHARS,
    SkillsConfig,
};
pub use self::config::telemetry::{
    CAPTURE_CONFIG_ALL, CaptureConfig, DetailConfig, LOG_LEVEL_NAMES, LangfuseTracesConfig,
    LogsConfig, MetricsModeConfig, ProtocolConfig, SinkConfig, TelemetryConfig,
    is_credential_header, is_log_level, require_secure_url, require_secure_url_from,
};
pub use self::config::{
    DchConfig, DchConfigError, LoadedConfig, config_dir, defaults_hash, home_dir,
};

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;

    /// Collect the qualified knob paths a serialized value carries,
    /// descending tables and arrays of tables.
    ///
    /// A path is the chain of keys from the root, dot-separated, with
    /// `[]` where the walk entered an array: `api.model`,
    /// `models[].model`, `runner.role_overrides[].prompt`. Sections,
    /// their fields, and the fields inside each array entry all count,
    /// so a nested field the surface walk never saw is demanded like
    /// any other — and a field in one table cannot stand in for its
    /// namesake in another. The paths held as arrays are returned
    /// beside the names, so a sample's headers qualify the same way.
    fn collect_knobs(value: &serde_json::Value) -> (Vec<String>, BTreeSet<String>) {
        let (mut names, mut arrays) = (Vec::new(), BTreeSet::new());
        walk_knobs(value, &mut Vec::new(), &mut names, &mut arrays);
        (names, arrays)
    }

    /// The recursion behind [`collect_knobs`], carrying the path so far.
    ///
    /// An object contributes each key as a dotted path and descends; an
    /// array records its own path and marks the segment with `[]` so the
    /// entries inside are spelled the way the sweep expects them.
    fn walk_knobs(
        value: &serde_json::Value,
        path: &mut Vec<String>,
        names: &mut Vec<String>,
        arrays: &mut BTreeSet<String>,
    ) {
        match value {
            serde_json::Value::Object(table) => {
                for (key, inner) in table {
                    path.push(key.clone());
                    names.push(path.join("."));
                    walk_knobs(inner, path, names, arrays);
                    path.pop();
                }
            }
            serde_json::Value::Array(entries) => {
                if path.is_empty() {
                    return;
                }
                arrays.insert(path.join("."));
                if let Some(last) = path.last_mut() {
                    last.push_str("[]");
                }
                for entry in entries {
                    walk_knobs(entry, path, names, arrays);
                }
                if let Some(last) = path.last_mut() {
                    last.truncate(last.len() - 2);
                }
            }
            _ => {}
        }
    }

    /// The knob paths the sample spells as configuration keys.
    ///
    /// A line counts only in TOML's key spellings — a `[section]` or
    /// `[[array]]` header, and a `key =` assignment under the header in
    /// force — commented or not; each documents the path it spells and
    /// every table above it, with `[]` after each inner segment `arrays`
    /// holds as an array, so a header names the path the walk does. A
    /// prose mention satisfies none of these, which is the teeth the
    /// sweep exists for. An inline table documents the key it is
    /// assigned to: its inner names are a map's entries, not knobs of
    /// the schema.
    fn documented_paths(sample: &str, arrays: &BTreeSet<String>) -> BTreeSet<String> {
        let mut documented = BTreeSet::new();
        let mut table = Vec::new();
        for line in sample.lines() {
            let trimmed = line.trim();
            let spelled = trimmed.strip_prefix("# ").unwrap_or(trimmed);
            if let Some(header) = spelled.strip_prefix('[') {
                // `[table]` and `[[array]]` alike: the brackets are
                // trimmed off both ends, the dots name the path
                let header = header.trim_end_matches(']').trim_start_matches('[');
                table = split_path(header);
                record_path(&mut documented, arrays, &table);
                continue;
            }
            let Some((key, _)) = spelled.split_once('=') else {
                continue;
            };
            let mut path = table.clone();
            path.extend(split_path(key));
            if !path.iter().any(String::is_empty) {
                record_path(&mut documented, arrays, &path);
            }
        }
        documented
    }

    /// A dotted TOML path, split into trimmed segments.
    ///
    /// Whitespace around the dots is not part of a key, so a header or
    /// assignment spelled with padding still names the path it spells.
    fn split_path(dotted: &str) -> Vec<String> {
        dotted
            .split('.')
            .map(|segment| segment.trim().to_string())
            .collect()
    }

    /// Mark `path` and every table above it as documented.
    ///
    /// Each prefix is recorded once, in the spelling the walk gives a key
    /// at that depth: `[]` after every inner segment `arrays` holds as an
    /// array, plain otherwise — a prefix's plain spelling serves only to
    /// look `arrays` up. A `[[telemetry.sinks]]` header thus documents
    /// `telemetry.sinks` plainly, and a `# type = …` line under it as
    /// `telemetry.sinks[].type`, exactly the names the walk collects.
    fn record_path(documented: &mut BTreeSet<String>, arrays: &BTreeSet<String>, path: &[String]) {
        for depth in 1..=path.len() {
            let (mut plain, mut qualified) = (Vec::new(), Vec::new());
            for (position, segment) in path.iter().enumerate().take(depth) {
                plain.push(segment.clone());
                // the final segment names the knob itself, so an
                // array's own key keeps its plain spelling
                let inner = position + 1 < depth && arrays.contains(&plain.join("."));
                qualified.push(if inner {
                    format!("{segment}[]")
                } else {
                    segment.clone()
                });
            }
            documented.insert(qualified.join("."));
        }
    }

    /// Knobs of `config` the sample never spells as a key in their own
    /// table.
    ///
    /// The report drives the example-config sweep: an empty list is
    /// the passing verdict, and each entry names a knob whose
    /// documentation is missing or merely prose.
    fn undocumented_knobs(sample: &str, config: &DchConfig) -> Vec<String> {
        let rendered = serde_json::to_value(config).expect("the config serializes");
        let (mut names, arrays) = collect_knobs(&rendered);
        names.sort();
        names.dedup();
        let documented = documented_paths(sample, &arrays);
        names
            .into_iter()
            .filter(|name| !documented.contains(name))
            .collect()
    }

    /// Whether the sample spells `path` — a qualified knob path — as a
    /// key in its own table.
    fn documents(sample: &str, config: &DchConfig, path: &str) -> bool {
        let rendered = serde_json::to_value(config).expect("the config serializes");
        let (_, arrays) = collect_knobs(&rendered);
        documented_paths(sample, &arrays).contains(path)
    }

    /// The default config plus one role override, one technology, one
    /// model entry, and one sink of each type.
    ///
    /// The default's nested tables are empty, so a walk of it sees
    /// `role_overrides` but never the fields inside an entry; the
    /// fixture contributes those names mechanically — the telemetry
    /// sinks included, so the sweep demands every sink's keys.
    fn config_with_nested_entries() -> DchConfig {
        let mut config = DchConfig::default();
        config.runner.role_overrides.push(RoleOverride {
            role: Role::Coding,
            prompt: "plan the work".to_string(),
        });
        config.project.techs.push(TechProfile {
            language: "rust".to_string(),
            build: Some("cargo build".to_string()),
            test: None,
            lint: None,
            conventions: None,
        });
        config.models.push(ModelProfile {
            model: "a-hosted-model".to_string(),
            ..ModelProfile::default()
        });
        config.telemetry.sinks = vec![
            SinkConfig::File {
                dir: None,
                rotate_mb: 64,
                keep_sessions: 50,
                max_session_mb: 256,
            },
            SinkConfig::Http {
                url: "https://logs.example.internal/dch/v1/events".to_string(),
                headers_env: std::collections::BTreeMap::default(),
                batch_records: 500,
                batch_secs: 5,
                timeout_secs: 10,
                capture: Vec::new(),
            },
            SinkConfig::Otlp {
                endpoint: "http://localhost:4318".to_string(),
                protocol: ProtocolConfig::Http,
                metrics: MetricsModeConfig::Pipeline,
                service_name: "dch".to_string(),
                logs: LogsConfig::On,
                headers_env: std::collections::BTreeMap::default(),
                capture: Vec::new(),
            },
            SinkConfig::Langfuse {
                host: Some("https://cloud.langfuse.com".to_string()),
                traces: LangfuseTracesConfig::Otel,
            },
        ];
        config
    }

    #[test]
    fn the_knob_walk_descends_into_nested_tables() {
        let fixture = config_with_nested_entries();
        let without_nested = concat!(
            "# [[runner.role_overrides]]\n",
            "# role = \"coding\"\n",
            "# [[project.techs]]\n",
            "# language = \"rust\"\n",
        );
        let report = undocumented_knobs(without_nested, &fixture);
        for nested in [
            "runner.role_overrides[].prompt",
            "project.techs[].build",
            "project.techs[].test",
            "project.techs[].lint",
            "project.techs[].conventions",
        ] {
            assert!(
                report.iter().any(|name| name == nested),
                "the walk demands the nested `{nested}` a flat sweep never saw: {report:?}"
            );
        }
        let with_nested = concat!(
            "# [[runner.role_overrides]]\n",
            "# role = \"coding\"\n",
            "# prompt = \"plan the work\"\n",
            "# [[project.techs]]\n",
            "# language = \"rust\"\n",
            "# build = \"cargo build\"\n",
            "# test = \"cargo test\"\n",
            "# lint = \"cargo clippy\"\n",
            "# conventions = \"none\"\n",
        );
        let report = undocumented_knobs(with_nested, &fixture);
        for nested in [
            "runner.role_overrides[].prompt",
            "project.techs[].build",
            "project.techs[].test",
            "project.techs[].lint",
            "project.techs[].conventions",
        ] {
            assert!(
                !report.iter().any(|name| name == nested),
                "a key-shaped `{nested} =` line under its own table documents the knob: {report:?}"
            );
        }
    }

    #[test]
    fn a_prose_mention_does_not_count_as_documenting_a_knob() {
        let prose = "# raise compact_threshold when sessions run long\n";
        let report = undocumented_knobs(prose, &DchConfig::default());
        assert!(
            report.iter().any(|name| name == "runner.compact_threshold"),
            "a prose mention is not a key-shaped spelling: {report:?}"
        );
        let keyed = "[runner]\n# compact_threshold = 80\n";
        let report = undocumented_knobs(keyed, &DchConfig::default());
        assert!(
            !report.iter().any(|name| name == "runner.compact_threshold"),
            "the key-shaped spelling under its table documents the knob: {report:?}"
        );
    }

    #[test]
    fn a_field_in_one_table_does_not_document_its_namesake_in_another() {
        // Knobs are qualified paths: `[api] model` is not `[[models]]`
        // model, and the project-wide `conventions` is not a
        // technology's. A sample that spells one must still owe the
        // other, or the sweep would pass an example that quietly
        // dropped a profile field.
        let sample = concat!(
            "[api]\n",
            "model = \"qwen\"\n",
            "# [[models]]\n",
            "# api_type = \"anthropic\"\n",
            "[project]\n",
            "conventions = \"none\"\n",
        );
        let report = undocumented_knobs(sample, &config_with_nested_entries());
        for owed in ["models[].model", "project.techs[].conventions"] {
            assert!(
                report.iter().any(|name| name == owed),
                "the namesake in another table does not document `{owed}`: {report:?}"
            );
        }
        for spelled in ["api.model", "models[].api_type", "project.conventions"] {
            assert!(
                !report.iter().any(|name| name == spelled),
                "`{spelled}` is spelled under its own table: {report:?}"
            );
        }
    }

    #[test]
    fn the_example_lists_every_capture_class_the_loader_accepts() {
        // The example's "Any of" list is the value set a config author
        // builds on: it names every class the loader accepts, and nothing
        // the loader refuses. Read as a list and checked both ways against
        // the type, so a class added on one side and not the other fails.
        let sample =
            std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/../../example.config"))
                .expect("example.config is readable");
        // The list wraps in the example: "Any" ends one comment line and
        // "of:" opens the next, so the names are read off that second line.
        let any_of = sample
            .lines()
            .find(|line| line.trim_start().starts_with("# of: \""))
            .and_then(|line| {
                let start = line.find('"')?;
                let end = line.rfind('.')?;
                Some(line[start..end].to_owned())
            })
            .expect("the Any of line");
        let listed: Vec<&str> = any_of
            .split(',')
            .map(|name| name.trim().trim_matches('"'))
            .collect();
        let expected = [
            "prompts",
            "responses",
            "tool_io",
            "deltas",
            "input",
            "env",
            "wire",
        ];
        assert_eq!(listed, expected, "the list as the example spells it");
        let every: Vec<String> = CAPTURE_CONFIG_ALL
            .iter()
            .map(|class| {
                serde_json::to_value(class)
                    .unwrap_or_default()
                    .as_str()
                    .unwrap_or_default()
                    .to_string()
            })
            .collect();
        assert_eq!(
            every, listed,
            "the enum's own classes, spelled as the example lists them"
        );
        for name in listed {
            let parsed: CaptureConfig = serde_json::from_value(serde_json::json!(name))
                .unwrap_or_else(|error| panic!("{name} parses as a class: {error}"));
            assert_eq!(
                serde_json::to_value(parsed).unwrap_or_default(),
                serde_json::json!(name),
                "{name} round-trips to its own spelling"
            );
        }
    }

    #[test]
    fn the_config_reference_says_one_thing_of_every_export_sink() {
        // The example's sink preamble and the config reference's own enum
        // doc both say the three export sinks are built in the default
        // build, and neither calls one unbuilt — one sentence written for
        // every export sink at the start, which the exporters have outgrown
        // one by one while the overview stayed behind.
        let sample =
            std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/../../example.config"))
                .expect("example.config is readable");
        let reference = include_str!("config/telemetry.rs");
        // The reference is raw source: its doc lines are read without their
        // `///` and `//!` markers, as rustdoc would render them.
        let one_line = |text: &str| {
            text.lines()
                .map(|line| {
                    line.trim_start_matches("///")
                        .trim_start_matches("//!")
                        .trim()
                })
                .collect::<Vec<_>>()
                .join(" ")
        };
        let (sample, reference) = (one_line(&sample), one_line(reference));
        for (name, text) in [
            ("example.config", &sample),
            ("config/telemetry.rs", &reference),
        ] {
            for stale in [
                "not built in this build",
                "skipped as unsupported.",
                "accepted and not built",
                "accepted and validated at load",
            ] {
                assert!(
                    !text.contains(stale),
                    "{name} still calls a built sink unbuilt: {stale:?}"
                );
            }
        }
        assert!(
            sample.contains("The http, otlp and langfuse sinks below are built in this build"),
            "the example's preamble: {sample}"
        );
        assert!(
            reference.contains(
                "an `otlp` sink and a `langfuse` sink are built in the binary's default build"
            ),
            "the reference's enum doc: {reference}"
        );
    }

    #[test]
    fn the_example_config_documents_every_configured_knob() {
        let path = concat!(env!("CARGO_MANIFEST_DIR"), "/../../example.config");
        let sample = std::fs::read_to_string(path).expect("example.config is readable");
        toml::from_str::<DchConfig>(&sample).expect("example.config parses as a config");
        let report = undocumented_knobs(&sample, &config_with_nested_entries());
        assert!(
            report.is_empty(),
            "every knob the walk can see must appear as a key in its own table: {report:?}"
        );
        // reasoning_effort skip-serializes when unset, so the walk
        // cannot see it; its presence is asserted by path.
        assert!(
            documents(
                &sample,
                &config_with_nested_entries(),
                "api.reasoning_effort"
            ),
            "example.config must document the `reasoning_effort` knob under `[api]`"
        );
    }

    #[test]
    fn test_default_config() {
        let c = DchConfig::default();
        assert_eq!(c.api.model, "");
        assert_eq!(c.api.api_type, ApiType::Ollama);
        assert_eq!(c.api.max_tokens, 32_000);
        assert_eq!(c.api.request_timeout_secs, 120);
        assert_eq!(c.display.verbosity, Verbosity::Normal);
        assert_eq!(c.display.theme, "dch");
        assert_eq!(c.runner.max_turns, 200);
        assert_eq!(c.runner.turn_timeout_secs, 300);
        assert_eq!(c.runner.compaction.compact_threshold, 80);
        assert_eq!(c.runner.compactor, CompactorSelection::Qa);
        assert_eq!(c.runner.permission_mode, PermissionMode::Auto);
        assert_eq!(
            c.telemetry.level, "off",
            "telemetry's level is off until asked"
        );
        assert!(c.security.redact_secrets);
    }

    #[test]
    fn an_unknown_reasoning_effort_fails_the_load_naming_the_ladder() {
        // The ladder is a construction contract: an unknown rung kills
        // client construction at startup, so the loader refuses it
        // here — for the `[api]` value and for a `[[models]]` entry's
        // own override, either spelling of the same brick — naming the
        // rungs that exist. The write-through's gate reads the same
        // list, so what /set may write, the loader accepts.
        let err = DchConfig::from_toml_str("[api]\nmodel = \"m\"\nreasoning_effort = \"hihg\"\n")
            .expect_err("a typo is not a rung");
        let message = err.to_string();
        assert!(
            message.contains("hihg") && message.contains("xhigh"),
            "the refusal names the value and the ladder: {message}"
        );
        let err = DchConfig::from_toml_str(
            "[api]\nmodel = \"base\"\n\n[[models]]\nmodel = \"m\"\nreasoning_effort = \"turbo\"\n",
        )
        .expect_err("an entry's override rides the same ladder");
        assert!(
            err.to_string().contains("turbo"),
            "the entry refusal names the value: {err}"
        );
        DchConfig::from_toml_str("[api]\nmodel = \"m\"\nreasoning_effort = \"xhigh\"\n")
            .expect("every rung of the ladder parses");
    }

    #[test]
    fn the_example_config_parses_to_the_recorded_document() {
        // The parse is pinned to a recorded rendering: the file is read
        // through the real loader and written back out, so a change to
        // the schema, to a default, or to the file itself surfaces as a
        // diff against the record instead of a silent shift. To
        // re-record, write what the loaded config's `to_toml_string`
        // returns into the fixture.
        let path = concat!(env!("CARGO_MANIFEST_DIR"), "/../../example.config");
        let sample = std::fs::read_to_string(path).expect("example.config is readable");
        let config = DchConfig::from_toml_str(&sample).expect("example.config loads as a config");
        assert_eq!(
            config
                .to_toml_string()
                .expect("the loaded config serializes"),
            include_str!("example.config.parsed.toml"),
            "example.config must parse to the recorded document"
        );
    }
}
