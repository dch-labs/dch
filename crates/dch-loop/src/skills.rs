//! Where a session's skills come from: the roots, the scan, and what the runner keeps.
//!
//! [`skill_roots`] turns the configuration, the workdir, and the home directory
//! into the roots discovery scans — lowest precedence first, so the index's
//! "higher wins" keeps the right skill and reports the other. [`discover_skills`]
//! runs the scan under the configuration's switches: nothing at all when the
//! section is off, nothing shown when a `[permissions]` rule denies the tool
//! (hide, don't block), descriptions scrubbed when redaction is on. The result
//! is the [`SkillWiring`] a runner is built with: one index both of its
//! registries share, and the diagnostics its hosts show the user. Discovery
//! never fails a session — a missing root is empty and a malformed skill is a
//! line in the log.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use dch_config::DchConfig;
use dch_tools::skills::MAX_ENTRIES;
use dch_tools::skills::MAX_FILE_BYTES;
use dch_tools::skills::MAX_RESOURCE_ENTRIES;
use dch_tools::skills::{
    DescriptionFilter, DiscoverOptions, NoFilter, RootLabel, SkillDiagnostic, SkillIndex,
    SkillRoot, SkillScope, SkillSource, SkillToolOptions, discover,
};
use loopctl::middleware::SecretPatternSet;

/// The conventional skills directories under a project directory, lowest precedence first.
///
/// The names other clients read too, so a repository's skills are found wherever they were installed from; the native `.dch` name ranks highest within the directory.
const PROJECT_ROOT_NAMES: [(&str, RootLabel); 3] = [
    (".claude/skills", RootLabel::Claude),
    (".agents/skills", RootLabel::Agents),
    (".dch/skills", RootLabel::Dch),
];

/// The conventional skills directories under the home directory, lowest precedence first.
///
/// The same three names as the project's, under the home directory; a user's own skills, present in every session on the machine.
const USER_ROOT_NAMES: [(&str, RootLabel); 3] = [
    (".claude/skills", RootLabel::Claude),
    (".agents/skills", RootLabel::Agents),
    (".dch/skills", RootLabel::Dch),
];

/// What a runner keeps of the scan.
///
/// The index is shared by both legs of the twin registries and by the catalog;
/// the rest is what the hosts tell the user — the TUI's startup notice and
/// `/skills`, headless logging.
#[derive(Debug, Clone)]
pub(crate) struct SkillWiring {
    /// The session's skills after precedence and `disable`; empty when the section is off.
    ///
    /// The one index both registry legs and the catalog were built from.
    pub index: Arc<SkillIndex>,

    /// Every warning and error discovery reported, in scan order.
    ///
    /// What the hosts show the user: the startup notice, `/skills`, the log.
    pub diagnostics: Vec<SkillDiagnostic>,

    /// The `disable` names that matched a real skill, sorted.
    ///
    /// A name that disabled nothing is left out, so the list is exactly what took effect.
    pub disabled: Vec<String>,

    /// Whether a `[permissions]` rule denies the `Skill` tool, withholding the catalog.
    ///
    /// The case a host explains to the user: skills may exist on disk, and the session shows none because the user said so.
    pub denied_by_rule: bool,
}

impl SkillWiring {
    /// The wiring of a session that shows no skills, for whatever reason the caller names.
    ///
    /// The section off, or the tool denied: no index, nothing to report, and the one flag that says why.
    fn empty(denied_by_rule: bool) -> Self {
        Self {
            index: Arc::new(SkillIndex::default()),
            diagnostics: Vec::new(),
            disabled: Vec::new(),
            denied_by_rule,
        }
    }
}

/// The caps the `Skill` tool runs under, read from `[skills]`.
///
/// The two budgets the section configures; the resource listing keeps its shipped cap.
#[must_use]
pub(crate) fn tool_options(config: &DchConfig) -> SkillToolOptions {
    SkillToolOptions {
        max_catalog_chars: config.skills.max_catalog_chars,
        max_body_bytes: config.skills.max_body_bytes,
        max_resource_entries: MAX_RESOURCE_ENTRIES,
    }
}

/// The roots a session scans, lowest precedence first.
///
/// Listed directories come first, in the order listed — they tie on
/// precedence, and the index keeps the first read of a tie, so the first
/// listed wins a collision among them; then the project's conventional roots
/// from the git root down to the workdir, each directory offering
/// `.claude/skills`, `.agents/skills`, `.dch/skills` in that order, `depth`
/// counting the directory's distance from the workdir; then the home
/// directory's three. A `.git` at the home directory itself — a dotfiles
/// repository — is not a project root, so the user's own roots stay user
/// roots for a workdir inside it. Without a git root the workdir alone is a
/// project root. The list is finally sorted by [`SkillSource::precedence`]
/// with the highest precedence first, so the discovery entry budget is spent
/// from the top down: a lower-precedence root can never take the room a
/// higher one needs, however many skills it holds. The index's "higher wins,
/// first read wins a tie" rules read the same either way. Because the label
/// outranks the depth the directories interleave by label; the sort is
/// stable, so roots of equal precedence — the listed directories above all —
/// keep the order they were built in.
#[must_use]
pub(crate) fn skill_roots(
    config: &DchConfig,
    workdir: &Path,
    home: Option<PathBuf>,
) -> Vec<SkillRoot> {
    let mut roots = Vec::new();
    for dir in &config.skills.dirs {
        roots.push(SkillRoot {
            source: SkillSource {
                scope: SkillScope::Extra,
                label: RootLabel::Listed,
                root: dir.clone(),
                depth: 0,
            },
        });
    }
    if config.skills.project {
        let top = git_root(workdir)
            .filter(|root| home.as_ref().is_none_or(|home| root != home))
            .unwrap_or_else(|| workdir.to_path_buf());
        let chain = ancestors_between(workdir, &top);
        let farthest = chain.len().saturating_sub(1);
        for (index, dir) in chain.iter().enumerate() {
            let depth = u8::try_from(farthest.saturating_sub(index)).unwrap_or(u8::MAX);
            for (name, label) in PROJECT_ROOT_NAMES {
                roots.push(SkillRoot {
                    source: SkillSource {
                        scope: SkillScope::Project,
                        label,
                        root: dir.join(name),
                        depth,
                    },
                });
            }
        }
    }
    if config.skills.user
        && let Some(home) = home
    {
        for (name, label) in USER_ROOT_NAMES {
            roots.push(SkillRoot {
                source: SkillSource {
                    scope: SkillScope::User,
                    label,
                    root: home.join(name),
                    depth: 0,
                },
            });
        }
    }
    roots.sort_by_key(|root| std::cmp::Reverse(root.source.precedence()));
    roots
}

/// The directories from `top` down to `workdir`, farthest first.
///
/// Walks up from the workdir until the top is met; when the top is not an
/// ancestor of the workdir (a symlinked path, say), the walk stops at the
/// filesystem root rather than looping.
fn ancestors_between(workdir: &Path, top: &Path) -> Vec<PathBuf> {
    let mut chain: Vec<PathBuf> = Vec::new();
    for dir in workdir.ancestors() {
        chain.push(dir.to_path_buf());
        if dir == top || dir.parent().is_none() {
            break;
        }
    }
    chain.reverse();
    chain
}

/// The git root at or above `workdir`: the nearest directory holding `.git`.
///
/// A linked worktree's `.git` is a file naming the real gitdir, so a file
/// counts exactly as a directory does; `None` when no ancestor holds one. The
/// caller decides whether the root found is the project's —
/// [`skill_roots`] refuses the home directory, whose `.git` is a dotfiles
/// repository and not a project.
#[must_use]
pub(crate) fn git_root(workdir: &Path) -> Option<PathBuf> {
    workdir
        .ancestors()
        .find(|dir| dir.join(".git").exists())
        .map(Path::to_path_buf)
}

/// Discover the session's skills under the configuration, reading user-level roots under `home`.
///
/// The seam [`crate::runner::RunnerBuilder::build`] calls, with the home the
/// host named or the platform's own; tests pass a home of their own so none
/// reaches the user's machine. `enabled = false` is the empty wiring at no
/// cost. A `[permissions]` rule denying the `Skill` tool is the empty wiring
/// with `denied_by_rule` set and one `info` line — the catalog is withheld,
/// never the session. Otherwise the roots are scanned with the configuration's
/// `disable` list and the shipped bounds, under a scrubbing filter when
/// `security.redact_secrets` is on (the system prompt bypasses dispatch-time
/// redaction), and every scope, the root count, and every diagnostic is logged.
#[must_use]
pub(crate) fn discover_skills(
    config: &DchConfig,
    workdir: &Path,
    home: Option<PathBuf>,
) -> SkillWiring {
    if !config.skills.enabled {
        return SkillWiring::empty(false);
    }
    if crate::permission::skill_tool_denied(&crate::permission::config_rules(config)) {
        tracing::info!(
            target: "dch::skills",
            "a [permissions] rule denies the Skill tool; the skills catalog is withheld for this session"
        );
        return SkillWiring::empty(true);
    }
    let roots = skill_roots(config, workdir, home);
    let disabled = config.skills.disable.clone();
    let options = DiscoverOptions {
        disabled: &disabled,
        max_file_bytes: MAX_FILE_BYTES,
        max_entries: MAX_ENTRIES,
        max_resource_entries: MAX_RESOURCE_ENTRIES,
    };
    let report = if config.security.redact_secrets {
        discover(&roots, &options, &ScrubbingFilter::default())
    } else {
        discover(&roots, &options, &NoFilter)
    };
    for scope in [SkillScope::Project, SkillScope::User, SkillScope::Extra] {
        let count = report
            .index
            .iter()
            .filter(|skill| skill.source.scope == scope)
            .count();
        if count > 0 {
            tracing::info!(target: "dch::skills", scope = ?scope, count, "skills discovered");
        }
    }
    tracing::info!(
        target: "dch::skills",
        roots = report.scanned_roots,
        skills = report.index.len(),
        "skills discovery finished"
    );
    for diagnostic in &report.diagnostics {
        tracing::warn!(
            target: "dch::skills",
            severity = ?diagnostic.severity,
            path = %diagnostic.path.display(),
            "{}",
            diagnostic.message
        );
    }
    SkillWiring {
        index: Arc::new(report.index),
        diagnostics: report.diagnostics,
        disabled: report.disabled,
        denied_by_rule: false,
    }
}

/// The description filter that scrubs secret-shaped strings before they reach the prompt.
///
/// Wraps the same pattern set `dch` scrubs tool results and session files with,
/// so a description carrying a credential is masked in the catalog exactly as it
/// would be in a tool result.
#[derive(Debug)]
struct ScrubbingFilter {
    /// The secret shapes the filter recognises.
    ///
    /// The common set loopctl ships; every description and compatibility note is matched against it before it is sanitised, so a secret-shaped value never reaches the catalog.
    patterns: SecretPatternSet,
}

impl Default for ScrubbingFilter {
    fn default() -> Self {
        Self {
            patterns: SecretPatternSet::default_common(),
        }
    }
}

impl DescriptionFilter for ScrubbingFilter {
    fn apply(&self, text: &str) -> String {
        let mut out = text.to_owned();
        self.patterns.scrub(&mut out);
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The default configuration with its `[skills]` section replaced by `toml`'s.
    fn config_with(toml: &str) -> DchConfig {
        let mut config = DchConfig::default();
        let parsed = DchConfig::from_toml_str(toml).expect("the fragment loads");
        config.skills = parsed.skills;
        config
    }

    fn mkdirs(path: &Path) {
        std::fs::create_dir_all(path).expect("mkdirs");
    }

    #[test]
    fn skill_roots_walks_ancestors_to_git_root_inclusive() {
        let tmp = tempfile::tempdir().expect("tempdir");
        mkdirs(&tmp.path().join(".git"));
        mkdirs(&tmp.path().join("a/b"));
        let workdir = tmp.path().join("a/b");
        let roots = skill_roots(&DchConfig::default(), &workdir, None);
        assert_eq!(roots.len(), 9, "three directories, three names each");
        let git_root = tmp.path();
        let middle = tmp.path().join("a");
        let expected = [
            (workdir.join(".dch/skills"), 0),
            (middle.join(".dch/skills"), 1),
            (git_root.join(".dch/skills"), 2),
            (workdir.join(".agents/skills"), 0),
            (middle.join(".agents/skills"), 1),
            (git_root.join(".agents/skills"), 2),
            (workdir.join(".claude/skills"), 0),
            (middle.join(".claude/skills"), 1),
            (git_root.join(".claude/skills"), 2),
        ];
        for (root, (path, depth)) in roots.iter().zip(expected) {
            assert_eq!(root.source.root, path);
            assert_eq!(root.source.depth, depth);
            assert_eq!(root.source.scope, SkillScope::Project);
        }
    }

    #[test]
    fn skill_roots_treat_a_worktree_git_file_as_a_root() {
        let tmp = tempfile::tempdir().expect("tempdir");
        std::fs::write(
            tmp.path().join(".git"),
            "gitdir: /elsewhere/.git/worktrees/x\n",
        )
        .expect("a pointer file");
        let roots = skill_roots(&DchConfig::default(), tmp.path(), None);
        assert_eq!(roots.len(), 3, "the worktree root is the git root");
    }

    #[test]
    fn skill_roots_without_git_scans_the_workdir_only() {
        let tmp = tempfile::tempdir().expect("tempdir");
        mkdirs(&tmp.path().join("deep"));
        let roots = skill_roots(&DchConfig::default(), &tmp.path().join("deep"), None);
        assert_eq!(roots.len(), 3);
        assert!(
            roots
                .iter()
                .all(|r| r.source.root.starts_with(tmp.path().join("deep")))
        );
        assert_eq!(roots[0].source.depth, 0);
    }

    #[test]
    fn skill_roots_honour_the_config_switches() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let home = tmp.path().join("home");
        mkdirs(&home);
        let no_project = config_with("[skills]\nproject = false\n");
        let roots = skill_roots(&no_project, tmp.path(), Some(home.clone()));
        assert_eq!(roots.len(), 3);
        assert!(roots.iter().all(|r| r.source.scope == SkillScope::User));
        assert_eq!(roots[0].source.root, home.join(".dch/skills"));

        let no_user = config_with("[skills]\nuser = false\n");
        let roots = skill_roots(&no_user, tmp.path(), Some(home));
        assert!(roots.iter().all(|r| r.source.scope != SkillScope::User));

        let listed = config_with(
            "[skills]\nproject = false\nuser = false\ndirs = [\"/opt/a\", \"/opt/b\"]\n",
        );
        let roots = skill_roots(&listed, tmp.path(), None);
        assert_eq!(roots.len(), 2);
        assert_eq!(
            roots[0].source.root,
            PathBuf::from("/opt/a"),
            "listed order: the first listed is read first and wins a tie"
        );
        assert_eq!(roots[1].source.root, PathBuf::from("/opt/b"));
        assert!(roots.iter().all(|r| r.source.label == RootLabel::Listed && r.source.scope == SkillScope::Extra));

        let home_none = DchConfig::default();
        assert!(
            skill_roots(&home_none, tmp.path(), None)
                .iter()
                .all(|r| r.source.scope != SkillScope::User)
        );
    }

    #[test]
    fn skill_roots_order_is_highest_precedence_first() {
        let tmp = tempfile::tempdir().expect("tempdir");
        mkdirs(&tmp.path().join(".git"));
        mkdirs(&tmp.path().join("sub"));
        let config = config_with("[skills]\ndirs = [\"/opt/a\", \"/opt/b\"]\n");
        let home = tmp.path().join("home");
        let roots = skill_roots(&config, &tmp.path().join("sub"), Some(home.clone()));
        let expected = [
            (home.join(".dch/skills"), SkillScope::User),
            (home.join(".agents/skills"), SkillScope::User),
            (home.join(".claude/skills"), SkillScope::User),
            (tmp.path().join("sub/.dch/skills"), SkillScope::Project),
            (tmp.path().join(".dch/skills"), SkillScope::Project),
            (tmp.path().join("sub/.agents/skills"), SkillScope::Project),
            (tmp.path().join(".agents/skills"), SkillScope::Project),
            (tmp.path().join("sub/.claude/skills"), SkillScope::Project),
            (tmp.path().join(".claude/skills"), SkillScope::Project),
            (PathBuf::from("/opt/a"), SkillScope::Extra),
            (PathBuf::from("/opt/b"), SkillScope::Extra),
        ];
        assert_eq!(roots.len(), expected.len(), "{roots:?}");
        for (root, (path, scope)) in roots.iter().zip(expected) {
            assert_eq!(root.source.root, path);
            assert_eq!(root.source.scope, scope, "{}", root.source.root.display());
        }
    }

    #[test]
    fn the_entry_budget_is_spent_from_the_highest_precedence_root_down() {
        let tmp = tempfile::tempdir().expect("tempdir");
        mkdirs(&tmp.path().join(".git"));
        let home = tmp.path().join("home");
        for (root, name) in [
            (home.join(".dch/skills"), "x"),
            (tmp.path().join(".dch/skills"), "a"),
            (tmp.path().join(".dch/skills"), "b"),
        ] {
            mkdirs(&root.join(name));
            std::fs::write(
                root.join(name).join("SKILL.md"),
                format!(
                    "---\nname: {name}\ndescription: from {} .\n---\n",
                    root.display()
                ),
            )
            .expect("write");
        }
        let roots = skill_roots(&DchConfig::default(), tmp.path(), Some(home));
        let options = DiscoverOptions {
            disabled: &[],
            max_file_bytes: MAX_FILE_BYTES,
            max_entries: 2,
            max_resource_entries: MAX_RESOURCE_ENTRIES,
        };
        let report = discover(&roots, &options, &NoFilter);
        assert!(
            report.index.get("x").is_some(),
            "the user's skill is read before the project's fillers spend the budget: {:?}",
            report.index.all_names()
        );
        assert!(
            report.index.get("a").is_some(),
            "the first project skill fits"
        );
        assert!(
            report.index.get("b").is_none(),
            "the budget ran out at the project root, not before it"
        );
        assert!(
            report
                .diagnostics
                .iter()
                .any(|d| d.message.contains("more than 2 skills found")),
            "{:?}",
            report.diagnostics
        );
    }

    #[test]
    fn first_listed_dir_wins_a_collision() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let (first, second) = (tmp.path().join("a"), tmp.path().join("b"));
        for dir in [&first, &second] {
            mkdirs(&dir.join("x"));
            std::fs::write(
                dir.join("x/SKILL.md"),
                format!("---\nname: x\ndescription: from {}.\n---\n", dir.display()),
            )
            .expect("write");
        }
        let config = config_with(&format!(
            "[skills]\nproject = false\nuser = false\ndirs = [\"{}\", \"{}\"]\n",
            first.display(),
            second.display()
        ));
        let wiring = discover_skills(&config, tmp.path(), None);
        let kept = wiring.index.get("x").expect("one x");
        assert_eq!(kept.skill_dir, first.join("x"), "the first listed dir wins");
        assert!(
            wiring
                .diagnostics
                .iter()
                .any(|d| d.path == second.join("x") && d.message.contains("read first")),
            "{:?}",
            wiring.diagnostics
        );
    }

    #[test]
    fn a_git_root_at_home_keeps_user_skills_user_scoped() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let home = tmp.path().join("home");
        mkdirs(&home.join(".git"));
        mkdirs(&home.join(".agents/skills/x"));
        std::fs::write(
            home.join(".agents/skills/x/SKILL.md"),
            "---\nname: x\ndescription: the user's own.\n---\n",
        )
        .expect("write");
        let workdir = home.join("sub");
        mkdirs(&workdir);
        let roots = skill_roots(&DchConfig::default(), &workdir, Some(home.clone()));
        assert!(
            roots
                .iter()
                .filter(|r| r.source.scope == SkillScope::Project)
                .all(|r| r.source.root.starts_with(&workdir)),
            "no project root above the workdir: {roots:?}"
        );
        let wiring = discover_skills(&DchConfig::default(), &workdir, Some(home));
        assert_eq!(
            wiring.index.get("x").map(|s| s.source.scope),
            Some(SkillScope::User),
            "the user's own skill stays a user skill"
        );
    }

    #[test]
    fn discover_skills_is_empty_when_disabled() {
        let tmp = tempfile::tempdir().expect("tempdir");
        mkdirs(&tmp.path().join(".agents/skills/x"));
        std::fs::write(
            tmp.path().join(".agents/skills/x/SKILL.md"),
            "---\nname: x\ndescription: d.\n---\nb\n",
        )
        .expect("write");
        let config = config_with("[skills]\nenabled = false\n");
        let wiring = discover_skills(&config, tmp.path(), None);
        assert!(wiring.index.is_empty());
        assert!(!wiring.index.has_model_invocable());
        let on = discover_skills(&DchConfig::default(), tmp.path(), None);
        assert_eq!(on.index.model_invocable_names(), vec!["x".to_owned()]);
        assert!(on.index.has_model_invocable());
    }

    #[test]
    fn discover_skills_withholds_the_catalog_when_a_rule_denies_the_tool() {
        let tmp = tempfile::tempdir().expect("tempdir");
        mkdirs(&tmp.path().join(".dch/skills/x"));
        std::fs::write(
            tmp.path().join(".dch/skills/x/SKILL.md"),
            "---\nname: x\ndescription: d.\n---\nb\n",
        )
        .expect("write");
        let config = DchConfig::from_toml_str(
            "[[permissions.rules]]\ntool = \"Skill\"\noutcome = \"deny\"\n",
        )
        .expect("loads");
        let wiring = discover_skills(&config, tmp.path(), None);
        assert!(wiring.denied_by_rule);
        assert!(wiring.index.is_empty(), "hidden, not blocked");
        assert!(!wiring.index.has_model_invocable());
    }

    #[test]
    fn discover_skills_scrubs_secret_shapes_when_redaction_on() {
        let tmp = tempfile::tempdir().expect("tempdir");
        mkdirs(&tmp.path().join(".dch/skills/leaky"));
        std::fs::write(
            tmp.path().join(".dch/skills/leaky/SKILL.md"),
            "---\nname: leaky\ndescription: Use key AKIAIOSFODNN7EXAMPLE for uploads.\n---\nb\n",
        )
        .expect("write");
        let redacting =
            DchConfig::from_toml_str("[security]\nredact_secrets = true\n").expect("loads");
        let wiring = discover_skills(&redacting, tmp.path(), None);
        let description = wiring
            .index
            .get("leaky")
            .expect("found")
            .description
            .clone();
        assert!(
            !description.contains("AKIAIOSFODNN7EXAMPLE"),
            "{description}"
        );
        assert!(description.contains("[REDACTED:"), "{description}");

        let plain =
            DchConfig::from_toml_str("[security]\nredact_secrets = false\n").expect("loads");
        let wiring = discover_skills(&plain, tmp.path(), None);
        assert!(
            wiring
                .index
                .get("leaky")
                .expect("found")
                .description
                .contains("AKIAIOSFODNN7EXAMPLE")
        );
    }

    #[test]
    fn discover_skills_records_disabled_names_and_diagnostics() {
        let tmp = tempfile::tempdir().expect("tempdir");
        mkdirs(&tmp.path().join(".dch/skills/off"));
        mkdirs(&tmp.path().join(".dch/skills/odd"));
        std::fs::write(
            tmp.path().join(".dch/skills/off/SKILL.md"),
            "---\nname: off\ndescription: d.\n---\nb\n",
        )
        .expect("write");
        std::fs::write(
            tmp.path().join(".dch/skills/odd/SKILL.md"),
            "---\nname: other\ndescription: d.\n---\nb\n",
        )
        .expect("write");
        let config = config_with("[skills]\ndisable = [\"off\", \"ghost\"]\n");
        let wiring = discover_skills(&config, tmp.path(), None);
        assert_eq!(wiring.disabled, vec!["off".to_owned()]);
        assert!(
            wiring
                .diagnostics
                .iter()
                .any(|d| d.message.contains("differs")),
            "{:?}",
            wiring.diagnostics
        );
        assert_eq!(
            wiring.index.model_invocable_names(),
            vec!["other".to_owned()]
        );
    }

    #[test]
    fn tool_options_read_the_section() {
        let config = config_with("[skills]\nmax_catalog_chars = 4_096\nmax_body_bytes = 65_536\n");
        let options = tool_options(&config);
        assert_eq!(options.max_catalog_chars, 4_096);
        assert_eq!(options.max_body_bytes, 65_536);
        assert_eq!(options.max_resource_entries, MAX_RESOURCE_ENTRIES);
    }
}
