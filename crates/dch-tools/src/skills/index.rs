//! The index of a session's skills: where each came from, and which one wins a name.
//!
//! Discovery fills an index from several roots; the index decides what the
//! session sees. Two rules live here and nowhere else. Precedence: on a name
//! collision the user's own skill beats the repository's, and within a scope
//! the native `.dch` root beats the cross-client ones, so a cloned repository
//! can never shadow a skill the user installed for themselves. And hiding: a
//! skill the model may not invoke is still indexed — `/skill` reaches it — but
//! absent from the catalog and from the tool's enum.

use std::collections::BTreeMap;
use std::path::PathBuf;

/// The scope a skill was discovered under.
///
/// The first component of precedence — a user's own skill outranks a repository's, which outranks a listed directory's — and declared in that order, lowest first, so the derived ordering and [`SkillSource::precedence`] cannot disagree.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum SkillScope {
    /// A root listed in `[skills] dirs`.
    ///
    /// Skills the user pointed at explicitly; the lowest of the three scopes.
    Extra,

    /// A root under the working directory or one of its ancestors up to the git root.
    ///
    /// Skills a repository ships, found by convention from where the session works — the only always-in-context content a repository can author.
    Project,

    /// A root under the user's home directory.
    ///
    /// Skills the user installed for themselves, present in every session on the machine.
    User,
}

/// Which conventional directory name a root was found under.
///
/// The second component of precedence, within a scope: the native name outranks the cross-client ones, which outrank a listed directory. Declared in that order, lowest first, so the derived ordering and [`SkillSource::precedence`] cannot disagree.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum RootLabel {
    /// A root from `[skills] dirs`.
    ///
    /// Lowest within a scope: a listed directory names a place, not a convention.
    Listed,

    /// `.claude/skills` — scanned for compatibility with the largest installed base.
    ///
    /// Skills installed by other tools land here; dch reads them where they are rather than asking for a copy.
    Claude,

    /// `.agents/skills` — the cross-client convention.
    ///
    /// The directory the standard's implementor guide asks every client to scan.
    Agents,

    /// `.dch/skills` — the native location, highest precedence within a scope.
    ///
    /// Where a skill written for dch alone lives.
    Dch,
}

/// The root a skill was found under.
///
/// Everything [`SkillSource::precedence`] needs, and enough for `/skills` to say where a skill came from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkillSource {
    /// Project, user, or listed.
    ///
    /// The scope; the first component of precedence.
    pub scope: SkillScope,

    /// Which conventional directory, or `Listed`.
    ///
    /// The label; the second component of precedence.
    pub label: RootLabel,

    /// The skills root directory (for example `/work/repo/.agents/skills`).
    ///
    /// The directory that was scanned, as the host built it.
    pub root: PathBuf,

    /// Distance from the workdir for project roots (0 is the workdir itself); 0 for other scopes.
    ///
    /// The third component, inverted: nearer the workdir outranks farther, so a subdirectory's skill wins over the repository root's.
    pub depth: u8,
}

impl SkillSource {
    /// The precedence of this source: higher wins a name collision.
    ///
    /// Compared as a tuple — scope first (`Extra` < `Project` < `User`), then
    /// label (`Listed` < `Claude` < `Agents` < `Dch`), then nearness to the
    /// workdir, expressed as the distance inverted so that nearer sorts
    /// higher. The first two components are the enums' own declaration
    /// order, so a sort by them and this ranking are the same order.
    #[must_use]
    pub fn precedence(&self) -> (u8, u8, u8) {
        (
            self.scope as u8,
            self.label as u8,
            u8::MAX.saturating_sub(self.depth),
        )
    }
}

/// One discovered skill: everything the catalog, the tool, and `/skills` need.
///
/// Built by discovery from one `SKILL.md` and the place it was found; read by the catalog fragment, the tool's schema and activation, and the TUI's listing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkillMeta {
    /// The invocation key: the frontmatter `name`, or the directory name when the file named nothing usable.
    ///
    /// What the model spells in a `Skill` call and the user types after `/skill`; the index's key.
    pub name: String,

    /// `description` with `when_to_use` appended, sanitised for the prompt.
    ///
    /// Already the first-body-line fallback when the file had none; the one line the model matches a task against, and what the catalog prints under `description:`.
    pub description: String,

    /// Absolute path of the skill directory (the parent of `SKILL.md`), as discovered.
    ///
    /// The spelling a user reads and types — `/skills` shows it, and `${CLAUDE_SKILL_DIR}` carries it into the body; the files themselves resolve against [`canonical_dir`](Self::canonical_dir).
    pub skill_dir: PathBuf,

    /// Canonical path of `SKILL.md` at discovery; the dedupe key for symlinked directories.
    ///
    /// Two roots reaching one skill through a symlink index it once; the location the catalog shows.
    pub canonical_md: PathBuf,

    /// The skill directory's canonical path at discovery: the containment anchor.
    ///
    /// Every bundled-file path resolves against this directory and every opened skill file's handle is verified to lie inside it, so a directory relinked elsewhere since discovery is refused rather than followed. Recorded once, at discovery, and never recomputed: the anchor is where the skill was when it was read, not where a link may point now.
    pub canonical_dir: PathBuf,

    /// Scope and root this skill was discovered under.
    ///
    /// Decides a name collision and names the skill's origin to the user.
    pub source: SkillSource,

    /// Optional `license` frontmatter.
    ///
    /// Kept as the file wrote it and never interpreted; `/skills` lists name, scope, source and detail, not this.
    pub license: Option<String>,

    /// Optional `compatibility` frontmatter, shown to the model as environment requirements.
    ///
    /// Sanitised like the description, because it enters the prompt.
    pub compatibility: Option<String>,

    /// Raw `allowed-tools`, surfaced for the user; never enforced.
    ///
    /// A skill cannot pre-approve anything the session's permission mode would ask about.
    pub allowed_tools: Option<String>,

    /// False when `disable-model-invocation` is set: hidden from the catalog and the tool.
    ///
    /// The skill stays indexed, so `/skill` reaches it.
    pub model_invocable: bool,

    /// False when `user-invocable` is set to false: hidden from `/skill`.
    ///
    /// The model can still load it.
    pub user_invocable: bool,

    /// `argument-hint`, the text `/skills <name>` prints beside the skill.
    ///
    /// Completion offers names only; the hint is a Claude Code extension dch passes through to the listing.
    pub argument_hint: Option<String>,

    /// The `arguments` list from the frontmatter.
    ///
    /// The names a body's `$name` placeholders resolve against, positionally, when a user supplies arguments; empty when the file declared none, and a `$word` outside the list is left as written.
    pub arguments: Vec<String>,
}

/// The session's skill set, keyed by invocation name, in alphabetical order.
///
/// Filled by discovery, read by the tool and the catalog; the `BTreeMap` makes every listing — catalog, enum, `/skills` — the same order.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SkillIndex {
    /// The skills by invocation name.
    ///
    /// The `BTreeMap`'s order — alphabetical by name — is the order of every listing, the catalog and the schema enum alike.
    skills: BTreeMap<String, SkillMeta>,
}

impl SkillIndex {
    /// Insert `skill`; on a name collision the higher-precedence source wins.
    ///
    /// Returns the skill that did **not** stay — the previously indexed one
    /// when the newcomer outranks it, the newcomer when it does not — so the
    /// caller can report the shadowing. Equal precedence keeps the first
    /// insertion: hosts emit roots lowest-precedence-first and in a stable
    /// order, so the root listed first in `[skills] dirs` wins among equals,
    /// whatever order the map would visit them in.
    pub fn insert(&mut self, skill: SkillMeta) -> Option<SkillMeta> {
        match self.skills.get(&skill.name) {
            None => {
                self.skills.insert(skill.name.clone(), skill);
                None
            }
            Some(existing) if existing.source.precedence() >= skill.source.precedence() => {
                Some(skill)
            }
            Some(_) => self.skills.insert(skill.name.clone(), skill),
        }
    }

    /// Look a skill up by its invocation name.
    ///
    /// Hidden skills are found too; the callers decide what a hidden skill may do.
    #[must_use]
    pub fn get(&self, name: &str) -> Option<&SkillMeta> {
        self.skills.get(name)
    }

    /// Take `name` out of the index, returning the skill it held.
    ///
    /// Discovery's undo when a file it indexed through a lower-precedence alias is reached again under a higher one: the alias's entry goes, whatever name the directory fallback gave it, and the higher-precedence reading takes its place.
    pub fn remove(&mut self, name: &str) -> Option<SkillMeta> {
        self.skills.remove(name)
    }

    /// Every skill in alphabetical order by name.
    ///
    /// Hidden ones included; the catalog filters, this does not.
    pub fn iter(&self) -> impl Iterator<Item = &SkillMeta> {
        self.skills.values()
    }

    /// Names the model may load, sorted — the catalog order and the schema enum order.
    ///
    /// The one list both the `## Skill` fragment and the tool's `enum` are built from, so they cannot disagree.
    #[must_use]
    pub fn model_invocable_names(&self) -> Vec<String> {
        self.iter()
            .filter(|skill| skill.model_invocable)
            .map(|skill| skill.name.clone())
            .collect()
    }

    /// Whether any skill is model-invocable.
    ///
    /// Gates the catalog: an index with nothing to offer the model renders no section. The tool's registration is wider — any indexed skill may have its bundled files read — so it keys on whether the index is empty at all.
    #[must_use]
    pub fn has_model_invocable(&self) -> bool {
        self.iter().any(|skill| skill.model_invocable)
    }

    /// Every indexed name, sorted — the schema's enum order.
    ///
    /// The user-only skills included: a skill the user activated with `/skill` may have its bundled files read through `resource`, so the model must be able to name it, while the catalog — [`model_invocable_names`](Self::model_invocable_names) — keeps offering only what the model may load on its own initiative.
    #[must_use]
    pub fn all_names(&self) -> Vec<String> {
        self.iter().map(|skill| skill.name.clone()).collect()
    }

    /// How many skills the index holds, hidden ones included.
    ///
    /// For the discovery report's counts.
    #[must_use]
    pub fn len(&self) -> usize {
        self.skills.len()
    }

    /// Whether the index holds nothing at all.
    ///
    /// True before discovery runs and after it finds nothing.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.skills.is_empty()
    }

    /// The catalog under `max_chars`, or `None` when nothing is model-invocable.
    ///
    /// The one render the system prompt sees; the fragment's shape is
    /// [`crate::skills::render::catalog_fragment`]'s.
    #[must_use]
    pub fn render_catalog(&self, max_chars: usize) -> Option<String> {
        crate::skills::render::catalog_fragment(&self.invocable_refs(), max_chars)
    }

    /// The model-invocable skills as references, in catalog order.
    ///
    /// The slice [`crate::skills::render::catalog_fragment`] takes.
    fn invocable_refs(&self) -> Vec<&SkillMeta> {
        self.iter().filter(|skill| skill.model_invocable).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn meta(name: &str, source: SkillSource) -> SkillMeta {
        SkillMeta {
            name: name.to_owned(),
            description: String::new(),
            skill_dir: source.root.clone(),
            canonical_md: source.root.join("SKILL.md"),
            canonical_dir: source.root.clone(),
            source,
            license: None,
            compatibility: None,
            allowed_tools: None,
            model_invocable: true,
            user_invocable: true,
            argument_hint: None,
            arguments: Vec::new(),
        }
    }

    fn source(scope: SkillScope, label: RootLabel, depth: u8) -> SkillSource {
        SkillSource {
            scope,
            label,
            root: std::path::PathBuf::from(format!("/roots/{scope:?}-{label:?}-{depth}")),
            depth,
        }
    }

    #[test]
    fn index_user_beats_project_nearest_beats_farther() {
        let mut index = SkillIndex::default();
        assert!(
            index
                .insert(meta("x", source(SkillScope::Project, RootLabel::Agents, 0)))
                .is_none()
        );
        let shadowed = index
            .insert(meta("x", source(SkillScope::User, RootLabel::Claude, 0)))
            .expect("the project skill is the loser");
        assert_eq!(shadowed.source.scope, SkillScope::Project);
        assert_eq!(
            index.get("x").map(|s| s.source.scope),
            Some(SkillScope::User)
        );

        let mut index = SkillIndex::default();
        let far = source(SkillScope::Project, RootLabel::Agents, 2);
        let near = source(SkillScope::Project, RootLabel::Agents, 0);
        assert!(index.insert(meta("y", far)).is_none());
        let shadowed = index
            .insert(meta("y", near))
            .expect("the farther root is the loser");
        assert_eq!(shadowed.source.depth, 2);
        assert_eq!(index.get("y").map(|s| s.source.depth), Some(0));

        let mut index = SkillIndex::default();
        assert!(
            index
                .insert(meta("z", source(SkillScope::Project, RootLabel::Agents, 0)))
                .is_none()
        );
        let shadowed = index
            .insert(meta("z", source(SkillScope::Project, RootLabel::Dch, 0)))
            .expect("the cross-client root is the loser");
        assert_eq!(shadowed.source.label, RootLabel::Agents);
        assert_eq!(index.get("z").map(|s| s.source.label), Some(RootLabel::Dch));
    }

    #[test]
    fn index_equal_precedence_keeps_the_first_insertion() {
        let mut index = SkillIndex::default();
        let first = meta(
            "x",
            SkillSource {
                root: PathBuf::from("/first"),
                ..source(SkillScope::Extra, RootLabel::Listed, 0)
            },
        );
        let second = meta(
            "x",
            SkillSource {
                root: PathBuf::from("/second"),
                ..source(SkillScope::Extra, RootLabel::Listed, 0)
            },
        );
        assert_eq!(
            first.source.precedence(),
            second.source.precedence(),
            "the two must tie for the test to mean anything"
        );
        assert!(index.insert(first).is_none());
        let loser = index.insert(second).expect("the second is the loser");
        assert_eq!(loser.skill_dir, PathBuf::from("/second"));
        assert_eq!(
            index.get("x").map(|s| s.skill_dir.clone()),
            Some(PathBuf::from("/first"))
        );
    }

    #[test]
    fn scope_and_label_order_agree_with_precedence() {
        let scopes = [SkillScope::Extra, SkillScope::Project, SkillScope::User];
        for (low, high) in scopes.iter().zip(scopes.iter().skip(1)) {
            assert!(low < high, "declaration order: {low:?} < {high:?}");
            assert!(
                source(*low, RootLabel::Dch, 0).precedence()
                    < source(*high, RootLabel::Dch, 0).precedence()
            );
        }
        let labels = [
            RootLabel::Listed,
            RootLabel::Claude,
            RootLabel::Agents,
            RootLabel::Dch,
        ];
        for (low, high) in labels.iter().zip(labels.iter().skip(1)) {
            assert!(low < high, "declaration order: {low:?} < {high:?}");
            assert!(
                source(SkillScope::User, *low, 0).precedence()
                    < source(SkillScope::User, *high, 0).precedence()
            );
        }
    }

    #[test]
    fn index_hides_opted_out_from_catalog_and_enum() {
        let mut index = SkillIndex::default();
        let mut hidden = meta("hidden", source(SkillScope::User, RootLabel::Dch, 0));
        hidden.model_invocable = false;
        index.insert(hidden);
        index.insert(meta("shown", source(SkillScope::User, RootLabel::Dch, 0)));
        assert_eq!(index.model_invocable_names(), vec!["shown".to_owned()]);
        assert!(index.get("hidden").is_some(), "still reachable for /skill");
        assert!(index.has_model_invocable());
        let catalog = index.render_catalog(8_000).expect("one invocable skill");
        assert!(catalog.contains("shown") && !catalog.contains("hidden"));
    }

    #[test]
    fn every_indexed_name_is_offered_to_the_schema_in_alphabetical_order() {
        let mut index = SkillIndex::default();
        let mut hidden = meta("user-only", source(SkillScope::User, RootLabel::Dch, 0));
        hidden.model_invocable = false;
        index.insert(hidden);
        index.insert(meta("alpha", source(SkillScope::User, RootLabel::Dch, 0)));
        assert_eq!(
            index.all_names(),
            vec!["alpha".to_owned(), "user-only".to_owned()],
            "the schema's enum names every skill a resource read may name, hidden ones included"
        );
    }

    #[test]
    fn index_without_invocable_skills_renders_no_catalog() {
        let mut index = SkillIndex::default();
        let mut hidden = meta("hidden", source(SkillScope::User, RootLabel::Dch, 0));
        hidden.model_invocable = false;
        index.insert(hidden);
        assert!(!index.has_model_invocable());
        assert_eq!(index.render_catalog(8_000), None);
        assert_eq!(index.len(), 1);
        assert!(!index.is_empty());
    }

    #[test]
    fn precedence_ranks_scope_then_label_then_nearness() {
        assert!(
            source(SkillScope::User, RootLabel::Claude, 9).precedence()
                > source(SkillScope::Project, RootLabel::Dch, 0).precedence()
        );
        assert!(
            source(SkillScope::Project, RootLabel::Dch, 9).precedence()
                > source(SkillScope::Project, RootLabel::Agents, 0).precedence()
        );
        assert!(
            source(SkillScope::Extra, RootLabel::Listed, 0).precedence()
                < source(SkillScope::Project, RootLabel::Claude, 9).precedence()
        );
    }
}
