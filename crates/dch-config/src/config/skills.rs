//! The `[skills]` section: how dch reads the Agent Skills standard.
//!
//! Seven knobs decide where skills are looked for, whether they are looked for
//! at all, which names are hidden, and how much of the system prompt and of
//! one tool result they may spend. Every one has a default, so a configuration
//! without the section behaves exactly like one that spells the defaults out.

use crate::DchConfigError;

/// The floor for [`SkillsConfig::max_catalog_chars`].
///
/// Under a thousand characters the fixed guidance alone crowds out the
/// entries, so the cap would hide skills by name rather than shorten what
/// they say about themselves.
pub const MIN_CATALOG_CHARS: usize = 1_000;

/// The floor for [`SkillsConfig::max_body_bytes`].
///
/// A kilobyte is one paragraph; a cap below it leaves every real skill cut to a footer or refused outright when its wrapper cannot fit — the outcomes the budget exists to avoid.
pub const MIN_BODY_BYTES: usize = 1_024;

/// The shipped catalog budget, in characters.
///
/// The reference corpus of nineteen public skills fills it with shortened
/// descriptions — the graded shortening spends words before it ever spends a
/// name. A budget proportional to the context window would be fairer; the
/// configuration layer does not know the window, so the flat figure stands.
pub const DEFAULT_MAX_CATALOG_CHARS: usize = 8_000;

/// The shipped body budget, in bytes: 128 kibibytes.
///
/// The largest skill in the reference corpus is 115 KB, and the standard's
/// own guidance is a fraction of that, so every public skill fits under it
/// while one activation stays bounded. This is the tool's own cut; a result
/// is still subject to `[runner] max_tool_output_chars` like every tool
/// result, so an activation larger than that ceiling (65,536 characters by
/// default) is cut again downstream after the tool has made its own cut.
pub const DEFAULT_MAX_BODY_BYTES: usize = 128 * 1_024;

/// Agent Skills settings, in the `[skills]` section.
///
/// Skills are read from conventional directories — `.dch/skills`,
/// `.agents/skills`, `.claude/skills` under the working directory and its
/// ancestors up to the git root, and the same three under the home directory
/// — and from every directory in `dirs`. An absent section, or one present
/// with no keys, is the defaults.
#[derive(Debug, Clone, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
#[serde(default)]
pub struct SkillsConfig {
    /// The master switch.
    ///
    /// `false` skips discovery, the catalog, and the `Skill` tool entirely —
    /// the session runs as though the standard did not exist, at no cost.
    pub enabled: bool,

    /// Scan the conventional roots under the working directory up to the git root.
    ///
    /// `.dch/skills`, `.agents/skills` and `.claude/skills` under the workdir and each of its ancestors to and including the git root — the only always-in-context content a repository can author; a user who does not want a repository's skills turns this off.
    pub project: bool,

    /// Scan the same three directory names under the home directory.
    ///
    /// The user's own skills, present in every session on the machine.
    pub user: bool,

    /// Additional skills roots; each entry is scanned as a root.
    ///
    /// Every entry must be absolute: a relative root would resolve against
    /// whatever directory a session starts in, so one configuration would
    /// mean different skills in different sessions.
    pub dirs: Vec<std::path::PathBuf>,

    /// Skill names hidden from the session, whatever their source.
    ///
    /// Matched against the invocation name after it is resolved; a name that
    /// matches nothing is listed as having done nothing.
    pub disable: Vec<String>,

    /// The most bytes the `## Skill` catalog may occupy in the system prompt.
    ///
    /// Descriptions shorten in passes before any skill drops to its name;
    /// every name appears for as long as the names alone fit. At least
    /// [`MIN_CATALOG_CHARS`].
    pub max_catalog_chars: usize,

    /// The most bytes of one skill body or bundled file the `Skill` tool returns.
    ///
    /// An activation over it keeps its wrapper and loses the tail of its
    /// body, with a footer naming the cap; a wrapper the cap cannot hold is
    /// an error naming the figures. The dispatch's `[runner]
    /// max_tool_output_chars` ceiling still applies to the result like every
    /// tool result. At least [`MIN_BODY_BYTES`].
    pub max_body_bytes: usize,
}

impl Default for SkillsConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            project: true,
            user: true,
            dirs: Vec::new(),
            disable: Vec::new(),
            max_catalog_chars: DEFAULT_MAX_CATALOG_CHARS,
            max_body_bytes: DEFAULT_MAX_BODY_BYTES,
        }
    }
}

impl SkillsConfig {
    /// Check the caps and the roots against their floors.
    ///
    /// Each failure names the key, the value, and the bound, in the voice of
    /// the runner's checks, so a user reading the message knows what to
    /// change. Called from `DchConfig::validate` after the permissions and
    /// before the telemetry.
    ///
    /// # Errors
    ///
    /// [`DchConfigError::Invalid`] for a cap under its floor or a relative
    /// entry in `dirs`.
    pub fn validate(&self) -> Result<(), DchConfigError> {
        if self.max_catalog_chars < MIN_CATALOG_CHARS {
            return Err(DchConfigError::Invalid(format!(
                "skills.max_catalog_chars = {} is below the {MIN_CATALOG_CHARS}-character floor: \
                 the catalog's own guidance costs most of that, so a smaller cap would hide \
                 skills by name instead of shortening their descriptions",
                self.max_catalog_chars
            )));
        }
        if self.max_body_bytes < MIN_BODY_BYTES {
            return Err(DchConfigError::Invalid(format!(
                "skills.max_body_bytes = {} is below the {MIN_BODY_BYTES}-byte floor: every real \
                 skill is larger than a kilobyte, so a smaller cap would truncate each one into \
                 its own footer",
                self.max_body_bytes
            )));
        }
        for dir in &self.dirs {
            if !dir.is_absolute() {
                return Err(DchConfigError::Invalid(format!(
                    "skills.dirs entry {:?} is not an absolute path: a relative root resolves \
                     against whatever directory a session starts in, so the same configuration \
                     would mean different skills in different sessions",
                    dir.display()
                )));
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::DchConfig;

    #[test]
    fn skills_section_absent_is_default() {
        let c = DchConfig::from_toml_str("").expect("the empty document loads");
        assert_eq!(c.skills, SkillsConfig::default());
    }

    #[test]
    fn skills_present_but_empty_is_default() {
        let c = DchConfig::from_toml_str("[skills]\n").expect("an empty section loads");
        assert_eq!(
            c.skills,
            SkillsConfig::default(),
            "the section's presence alone configures nothing"
        );
    }

    #[test]
    fn skills_round_trips_through_toml() {
        let text = "[skills]\nenabled = false\nproject = false\nuser = true\ndirs = [\"/opt/skills\"]\ndisable = [\"pdf\", \"x\"]\nmax_catalog_chars = 4_096\nmax_body_bytes = 65_536\n";
        let c = DchConfig::from_toml_str(text).expect("loads");
        assert!(!c.skills.enabled);
        assert!(!c.skills.project);
        assert_eq!(c.skills.dirs, vec![std::path::PathBuf::from("/opt/skills")]);
        assert_eq!(c.skills.disable, vec!["pdf".to_owned(), "x".to_owned()]);
        assert_eq!(c.skills.max_catalog_chars, 4_096);
        assert_eq!(c.skills.max_body_bytes, 65_536);
        let written = c.to_toml_string().expect("serializes");
        let back = DchConfig::from_toml_str(&written).expect("reloads");
        assert_eq!(
            back.skills, c.skills,
            "a fully set section survives the round trip"
        );
    }

    #[test]
    fn skills_defaults_render_every_key() {
        let written = DchConfig::default().to_toml_string().expect("serializes");
        for key in [
            "[skills]",
            "enabled = true",
            "project = true",
            "user = true",
            "dirs = []",
            "disable = []",
        ] {
            assert!(written.contains(key), "{key} missing from:\n{written}");
        }
        assert!(written.contains(&format!("max_catalog_chars = {DEFAULT_MAX_CATALOG_CHARS}")));
        assert!(written.contains(&format!("max_body_bytes = {DEFAULT_MAX_BODY_BYTES}")));
    }

    #[test]
    fn skills_rejects_relative_dir() {
        let err = DchConfig::from_toml_str("[skills]\ndirs = [\"rel\"]\n").expect_err("refused");
        let message = err.to_string();
        assert!(
            message.contains("skills.dirs")
                && message.contains("\"rel\"")
                && message.contains("absolute"),
            "{message}"
        );
    }

    #[test]
    fn skills_rejects_caps_below_the_floor() {
        let catalog =
            DchConfig::from_toml_str("[skills]\nmax_catalog_chars = 999\n").expect_err("refused");
        let message = catalog.to_string();
        assert!(
            message.contains("skills.max_catalog_chars = 999") && message.contains("1000"),
            "{message}"
        );
        let body =
            DchConfig::from_toml_str("[skills]\nmax_body_bytes = 1023\n").expect_err("refused");
        let message = body.to_string();
        assert!(
            message.contains("skills.max_body_bytes = 1023") && message.contains("1024"),
            "{message}"
        );
        assert!(
            DchConfig::from_toml_str("[skills]\nmax_catalog_chars = 1000\nmax_body_bytes = 1024\n")
                .is_ok(),
            "the floors themselves are allowed"
        );
    }

    #[test]
    fn skills_defaults_clear_the_floors_and_the_reference_corpus() {
        let defaults = SkillsConfig::default();
        assert!(
            defaults.max_body_bytes >= 115 * 1_024,
            "a body budget under the corpus's largest skill: {}",
            defaults.max_body_bytes
        );
        assert!(defaults.max_body_bytes >= MIN_BODY_BYTES);
        assert!(defaults.max_catalog_chars >= MIN_CATALOG_CHARS);
        defaults
            .validate()
            .expect("the shipped defaults pass their own floors");
    }
}
