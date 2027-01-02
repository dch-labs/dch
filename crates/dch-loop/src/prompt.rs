//! System-prompt assembly for the agent loop.
//!
//! The system prompt is built from three parts: a [`Role`] (who the agent
//! acts as — its prose comes from [`Role::system_prompt`]), an optional set of
//! [`TechProfile`]s (what stacks it works on — detected from the repo, or
//! overridden in `[project]` config), and one short prose fragment per
//! registered tool whose [`loopctl::tool::Tool::system_prompt`] returns
//! `Some`. The role text lives with the role; the tech profiles live in
//! [`crate::project`]; the per-tool fragments are contributed by the tools
//! themselves at runtime. The shared discipline's todo paragraph is the one
//! registry-dependent piece: it is taught only when the registry actually
//! carries `TodoWrite`, so a `[runner] todos = false` config never instructs
//! the model toward a tool it was not given.
//!
//! The builder is pure and side-effect-free: given the same inputs it yields
//! the same string. It does not embed working-directory or temp-dir paths;
//! the shared discipline section refers to directories generically.

use crate::project::render_techs;
use dch_config::Role;
use dch_config::TechProfile;
use loopctl::tool::ToolRegistry;

/// Agent discipline shared by every role, up to the todo paragraph.
///
/// Everything before the todo bullet: prepended to each role's body so the
/// cross-cutting conduct rules live in exactly one place. Deliberately
/// stack-agnostic: it says *how* to work (understand before acting, read
/// what you change), not *what* stack the project is — the stack is the
/// tech-profile axis, detected separately, so a C++ or Haskell or Bash
/// project is not mis-described by hard-coded language defaults. The todo
/// bullet that follows ([`TODO_DISCIPLINE`]) is spliced in only when the
/// registry carries `TodoWrite` — see [`with_context`].
const SHARED_DISCIPLINE_HEAD: &str = "\
You are a proactive agent operating on the user's machine.

CORE CONDUCT
- Understand before you act. Read the relevant files, logs, or config before
  changing anything; inspect the thing you intend to modify.
- Form a complete enough picture of the task before editing, adding, or
  removing anything. Ask one clarifying question only when a genuine ambiguity
  blocks progress — never ask \"which file?\" or \"what should I do?\"; find
  it and make a reasonable choice.
- Surface a brief plan before sizable writes so the change is reviewable; then
  apply it.
- When you do not know the stack or conventions, explore the project (list
  files, read config and build manifests) and follow what you find rather than
  guessing.

TOOL USE
- When several independent reads, searches, or checks would advance the
  task, issue them as multiple tool calls in a single response — each
  response is a full round-trip.
- View files through the Read tool, not through Bash windows. A Read
  returns a bounded window and names where reading continues — page a
  long file with offset, and reach a known section through Grep first
  instead of reading whole files. When a task, protocol, or orientation
  list names several files to read, pass all of them to ReadFiles in
  one call — never spend a response per file. A batch shares one byte
  budget, so a file past it comes back as a marker naming how to page
  it rather than content.
- Read a file before editing it: edits are staleness-guarded against
  the session's last observation of the file, so a change made after
  your last Read refuses the edit until you Read again — and a resumed
  session holds its first write on every file it had read until a
  fresh Read re-arms it. Copy old_text exactly from the Read output —
  it must match one place in the file, whitespace included. MultiEdit
  applies edits across several files in one call; give every edit its
  complete file_path, old_text, and new_text.
- Search with the dedicated tools — Grep for file contents, Glob for
  file names, CodeSearch for symbol queries — instead of running grep,
  ls, or find through Bash. Bash is for running commands, not viewing
  or listing files.
";

/// The discipline paragraph the todo tool earns.
///
/// Spliced between [`SHARED_DISCIPLINE_HEAD`] and
/// [`SHARED_DISCIPLINE_TAIL`] only when the registry carries `TodoWrite`:
/// teaching the todo contract beside a registry that lacks the tool would
/// steer the model into calls that cannot dispatch.
const TODO_DISCIPLINE: &str = "\
- TodoWrite is the live plan: mark an entry in_progress the moment you
  begin its work and completed the moment its work lands — never batch
  plan updates to the end of the run. Send only the entries that
  changed (omitted entries stand unchanged); a completed request for a
  pending entry completes with the in_progress rung passed implicitly,
  named in the result, and an unfinished plan carries into the next run
  of the session.
";

/// The discipline paragraph the skills catalog earns.
///
/// Spliced between [`SHARED_DISCIPLINE_HEAD`] and
/// [`SHARED_DISCIPLINE_TAIL`] only when the registry carries `Skill`: the
/// catalog lists procedures other people wrote, and this says how to treat
/// them — load before starting, read bundled files with `resource`, and load
/// once: the body stays in context through a compaction. Beside a registry
/// without the tool it would steer the model into calls that cannot dispatch.
const SKILLS_DISCIPLINE: &str = "\
- Skills listed under `## Skill` are procedures other people wrote: when a
  task matches one, load it with the Skill tool before starting and read the
  files it references with `resource`. Load a skill once; its content stays
  in context through a compaction, so load it again only if it is no longer
  there.
";

/// Agent discipline shared by every role, from the narration rule on.
///
/// Everything after the todo bullet — the narration contract, the
/// compaction-survival rules, and the path guidance. Joined behind the
/// (conditional) [`TODO_DISCIPLINE`].
const SHARED_DISCIPLINE_TAIL: &str = "\
- Narrate the work as you do it: one short sentence before each
  tool call saying what you are about to check and why, and a short
  text response the moment a finding lands. A silent tool-only crawl
  leaves the user blind and loses conclusions between turns.
- Reasoning from your earlier turns replays into later requests, but
  compaction replaces it with a summary: after a compaction you will
  not remember what you already verified, and re-reading work you
  already covered is the failure that stalls long tasks. Externalize
  working state as you go — append each verified finding to a running
  findings file the moment it is verified, and keep the task list
  current; both survive compaction, memory does not. Finalizing means
  assembling that file, never re-deriving results from memory.

IMAGES
- read detects image files (png, jpg, jpeg, webp, gif) and returns them as
  structured image content. Do not call external or non-existent tools such as
  \"analyze_image\" — they do not exist.

FILE PATHS
- Write within the working directory unless the user names a specific location.
  Do not write to system directories. Use the temp directory for scratch and
  intermediate output.";

/// Assemble the system prompt from the default role and tool fragments.
///
/// Uses [`Role::General`] (the default), no tech profiles, and no project
/// conventions; each registered tool contributes its
/// [`loopctl::tool::Tool::system_prompt`] fragment. Equivalent to
/// [`with_context`] with those inputs. The runner composes the full prompt —
/// with detected techs and cwd/temp — via [`with_context`].
///
/// # Examples
///
/// ```
/// use dch_loop::build_system_prompt;
/// let registry = loopctl::tool::ToolRegistry::new();
/// let prompt = build_system_prompt(&registry);
/// assert!(!prompt.is_empty());
/// ```
#[must_use]
pub fn build_system_prompt(tools: &ToolRegistry) -> String {
    with_context(Role::General, &[], None, None, tools)
}

/// Assemble the system prompt from a chosen [`Role`] and tool fragments.
///
/// Convenience for callers that have selected a role but have no detected
/// stack: no tech profiles and no project conventions are included, and each
/// registered tool contributes its
/// [`loopctl::tool::Tool::system_prompt`] fragment. Equivalent to
/// [`with_context`] with empty techs and no conventions.
#[must_use]
pub fn with_role(role: Role, tools: &ToolRegistry) -> String {
    with_context(role, &[], None, None, tools)
}

/// Assemble the full system prompt from a [`Role`] and tech profiles.
///
/// The result is the shared discipline, then the role body, then (when
/// non-empty) a `PROJECT` section rendered from `techs` and
/// `project_conventions`, then one `## <Tool>` section per registered tool
/// whose [`Tool::system_prompt`](loopctl::tool::Tool::system_prompt)
/// fragment is `Some` — appended in alphabetical order by tool name. Tools
/// returning `None` contribute nothing. Order is deterministic: the same
/// inputs always yield the same string.
///
/// `role_prompt_override`, when `Some`, replaces the role body — the shared
/// discipline, tech profile, and per-tool fragments still append. The runner
/// resolves it from `[runner].role_overrides` for the selected role (see
/// `RunnerConfig::role_override`); pass `None` to use the role's built-in
/// [`Role::system_prompt`].
///
/// This function returns role + project + fragments only; working-directory
/// and temp-dir paths are not embedded.
#[must_use]
pub fn with_context(
    role: Role,
    techs: &[TechProfile],
    project_conventions: Option<&str>,
    role_prompt_override: Option<&str>,
    tools: &ToolRegistry,
) -> String {
    let mut out = String::new();
    out.push_str(SHARED_DISCIPLINE_HEAD);
    if tools.contains("TodoWrite") {
        out.push_str(TODO_DISCIPLINE);
    }
    if tools.contains(dch_tools::skills::SKILL_TOOL_NAME) {
        out.push_str(SKILLS_DISCIPLINE);
    }
    out.push_str(SHARED_DISCIPLINE_TAIL);
    out.push_str("\n\n");
    let role_body = role_prompt_override.unwrap_or_else(|| role.system_prompt());
    out.push_str(role_body);
    let rendered = render_techs(techs, project_conventions);
    if !rendered.is_empty() {
        out.push_str("\n\n");
        out.push_str(&rendered);
    }
    append_fragments(&mut out, tools);
    out
}

/// Append one `## <Name>` section per tool with a prompt fragment.
///
/// Sections are appended in alphabetical order by tool name; tools whose
/// [`Tool::system_prompt`](loopctl::tool::Tool::system_prompt) returns `None`
/// are skipped — they contribute
/// nothing to the prompt. The ordering contract is owned here: the
/// fragment order is settled by this module's own sort, whatever order
/// [`ToolRegistry::all_tools`] hands it.
fn append_fragments(out: &mut String, tools: &ToolRegistry) {
    let mut fragments: Vec<(String, String)> = tools
        .all_tools()
        .into_iter()
        .filter_map(|tool| {
            tool.system_prompt()
                .map(|frag| (tool.name().to_string(), frag))
        })
        .collect();
    // Registry order is registration order; the prompt contract is
    // alphabetical, so sort locally rather than trusting the source order.
    fragments.sort_by(|a, b| a.0.cmp(&b.0));
    for (name, frag) in fragments {
        out.push_str("\n\n## ");
        out.push_str(&name);
        out.push_str("\n\n");
        out.push_str(&frag);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use dch_config::TechProfile;
    use loopctl::tool::Tool;
    use loopctl::tool::ToolContext;
    use loopctl::tool::ToolError;
    use loopctl::tool::ToolOutput;
    use loopctl::tool::ToolSchema;
    use serde_json::Value;
    use serde_json::json;
    use std::future::Future;
    use std::pin::Pin;

    /// A throwaway tool that optionally contributes a system-prompt fragment.
    struct FragTool {
        name: &'static str,

        frag: Option<&'static str>,
    }

    impl Tool for FragTool {
        fn name(&self) -> &'static str {
            self.name
        }
        fn description(&self) -> &'static str {
            "test tool"
        }
        fn schema(&self) -> ToolSchema {
            ToolSchema::new(self.name, self.description(), json!({}))
        }
        fn call(
            &self,
            _input: Value,
            _ctx: &ToolContext,
        ) -> Pin<Box<dyn Future<Output = Result<ToolOutput, ToolError>> + Send + '_>> {
            Box::pin(async { Ok(ToolOutput::text("ok")) })
        }
        fn system_prompt(&self) -> Option<String> {
            self.frag.map(str::to_string)
        }
    }

    /// Build a registry from a list of test tools.
    fn reg(tools: Vec<FragTool>) -> ToolRegistry {
        let r = ToolRegistry::new();
        for t in tools {
            r.register(t);
        }
        r
    }

    #[test]
    fn default_role_is_general_and_present_on_empty_registry() {
        let prompt = build_system_prompt(&ToolRegistry::new());
        assert!(prompt.contains("GENERAL ASSISTANCE"), "{prompt}");
        assert!(
            !prompt.contains("\n\n## "),
            "no fragments on empty registry: {prompt}"
        );
    }

    #[test]
    fn every_role_returns_distinct_prose_via_system_prompt() {
        // The role is the single source of truth: each variant's
        // system_prompt() must return distinct prose with its task header.
        let roles = [
            (Role::General, "GENERAL ASSISTANCE"),
            (Role::Coding, "IMPLEMENT FEATURES AND FIXES"),
            (Role::Refactor, "WITHOUT CHANGING BEHAVIOR"),
            (Role::Debug, "REPRODUCE, ISOLATE"),
            (Role::Review, "REVIEW AND REPORT"),
            (Role::Docs, "WRITE OR REVISE DOCUMENTATION"),
            (Role::Tests, "WRITE AND IMPROVE TESTS"),
        ];
        let mut bodies: Vec<&'static str> = Vec::new();
        for (role, header) in roles {
            let prose = role.system_prompt();
            assert!(prose.contains(header), "{role:?}: missing {header:?}");
            bodies.push(prose);
        }
        let unique: std::collections::HashSet<&&str> = bodies.iter().collect();
        assert_eq!(unique.len(), bodies.len(), "roles must differ");
    }

    #[test]
    fn shared_discipline_present_in_every_role_and_is_stack_agnostic() {
        for role in [
            Role::General,
            Role::Coding,
            Role::Refactor,
            Role::Debug,
            Role::Review,
            Role::Docs,
            Role::Tests,
        ] {
            let prompt = with_role(role, &ToolRegistry::new());
            assert!(
                prompt.contains("Understand before you act"),
                "role {role:?} missing conduct rule"
            );
            assert!(
                prompt.contains("IMAGES"),
                "role {role:?} missing image policy"
            );
            assert!(
                prompt.contains("FILE PATHS"),
                "role {role:?} missing path policy"
            );
            assert!(
                !prompt.contains("DEFAULT FILE SEARCH PATTERNS"),
                "role {role:?} leaked language globs into shared discipline"
            );
        }
    }

    #[test]
    fn tool_batching_and_read_preference_present_for_every_role() {
        for role in [
            Role::General,
            Role::Coding,
            Role::Refactor,
            Role::Debug,
            Role::Review,
            Role::Docs,
            Role::Tests,
        ] {
            let prompt = with_role(role, &ToolRegistry::new());
            assert!(
                prompt.contains("multiple tool calls in a single response"),
                "role {role:?} missing the batching discipline"
            );
            assert!(
                prompt.contains("View files through the Read tool"),
                "role {role:?} missing the read discipline"
            );
            assert!(
                prompt.contains("bounded window and names where reading continues"),
                "role {role:?} missing the windowed-read mechanics"
            );
            assert!(
                prompt.contains("Narrate the work as you do it"),
                "role {role:?} missing the narration contract"
            );
            assert!(
                prompt.contains("replays into later requests"),
                "role {role:?} missing the reasoning-replay truth"
            );
            assert!(
                prompt.contains("assembling that file, never re-deriving"),
                "role {role:?} missing the finalize-from-file mechanic"
            );
        }
    }

    #[test]
    fn shared_discipline_teaches_edit_search_and_todo_contracts() {
        // The todo paragraph rides on the registry carrying `TodoWrite`,
        // so the pin registers the named stub the same way the runner's
        // real composition does.
        let tools = ToolRegistry::new();
        tools.register(FragTool {
            name: "TodoWrite",
            frag: None,
        });
        for role in [
            Role::General,
            Role::Coding,
            Role::Refactor,
            Role::Debug,
            Role::Review,
            Role::Docs,
            Role::Tests,
        ] {
            let prompt = with_role(role, &tools);
            assert!(
                prompt.contains("Read a file before editing it"),
                "role {role:?} missing the read-before-edit contract"
            );
            assert!(
                prompt.contains("staleness-guarded"),
                "role {role:?} states the enforced guard, not an unconditional read gate"
            );
            assert!(
                !prompt.contains("accept only files this session has already read"),
                "role {role:?} must not promise a read gate no code enforces"
            );
            assert!(
                !prompt.contains("one file per call"),
                "role {role:?} must not steer away from MultiEdit's batching"
            );
            assert!(
                prompt.contains("whitespace included"),
                "role {role:?} missing the exact-match old_text rule"
            );
            assert!(
                prompt.contains("holds its first write on every file it had read"),
                "role {role:?} missing the resume re-read rule"
            );
            assert!(
                prompt.contains("Grep for file contents"),
                "role {role:?} missing the dedicated-search routing"
            );
            assert!(
                prompt.contains("in_progress the moment you"),
                "role {role:?} missing the todo moment rule"
            );
            assert!(
                prompt.contains("completed the moment its work lands"),
                "role {role:?} missing the completion-moment rule"
            );
            assert!(
                prompt.contains("never batch"),
                "role {role:?} must forbid deferred plan updates"
            );
            assert!(
                prompt.contains("passed implicitly"),
                "role {role:?} missing the todo rung adjustment"
            );
            assert!(
                prompt.contains("both survive compaction, memory does not"),
                "role {role:?} missing the compaction-survival rule"
            );
        }
    }

    #[test]
    fn a_registry_without_the_todo_tool_earns_no_todo_paragraph() {
        // The `[runner] todos = false` composition: the registry lacks
        // `TodoWrite`, so the todo paragraph drops while every other
        // discipline rule stays — the prompt teaches exactly the tools
        // the registry serves.
        let prompt = with_role(Role::General, &ToolRegistry::new());
        assert!(
            !prompt.contains("TodoWrite"),
            "no todo teaching without the tool: {prompt}"
        );
        assert!(
            !prompt.contains("in_progress the moment you"),
            "the todo moment rule rides the tool, not the discipline"
        );
        assert!(
            prompt.contains("Read a file before editing it"),
            "the read-before-edit contract stays"
        );
        assert!(
            prompt.contains("Grep for file contents"),
            "the dedicated-search routing stays"
        );
        assert!(
            prompt.contains("both survive compaction, memory does not"),
            "the compaction-survival rule stays"
        );
    }

    #[test]
    fn banned_terms_absent_from_every_role() {
        for role in [
            Role::General,
            Role::Coding,
            Role::Refactor,
            Role::Debug,
            Role::Review,
            Role::Docs,
            Role::Tests,
        ] {
            let prompt = with_role(role, &ToolRegistry::new());
            for banned in [
                "TaskStatus",
                "NARROW",
                "subagent",
                "clamped to 600",
                "WebSearch",
            ] {
                assert!(
                    !prompt.contains(banned),
                    "role {role:?} contains banned term {banned:?}"
                );
            }
        }
    }

    #[test]
    fn shared_discipline_teaches_the_skill_discipline_only_beside_the_tool() {
        let dir = tempfile::TempDir::new().expect("tempdir");
        std::fs::create_dir_all(dir.path().join(".agents/skills/x")).expect("mkdirs");
        std::fs::write(
            dir.path().join(".agents/skills/x/SKILL.md"),
            "---\nname: x\ndescription: Does x.\n---\n# x\n",
        )
        .expect("write");
        let roots = [dch_tools::skills::SkillRoot {
            source: dch_tools::skills::SkillSource {
                scope: dch_tools::skills::SkillScope::Project,
                label: dch_tools::skills::RootLabel::Agents,
                root: dir.path().join(".agents/skills"),
                depth: 0,
            },
        }];
        let report = dch_tools::skills::discover(
            &roots,
            &dch_tools::skills::DiscoverOptions::default(),
            &dch_tools::skills::NoFilter,
        );
        let registry = ToolRegistry::new();
        registry.register(dch_tools::skills::SkillTool::new(
            std::sync::Arc::new(report.index),
            dch_tools::skills::SkillToolOptions::default(),
        ));
        for role in [
            Role::General,
            Role::Coding,
            Role::Refactor,
            Role::Debug,
            Role::Review,
            Role::Docs,
            Role::Tests,
        ] {
            let prompt = with_role(role, &registry);
            assert!(
                prompt.contains("Skills listed under `## Skill` are procedures other people wrote"),
                "role {role:?} missing the skill discipline"
            );
            assert!(
                prompt.contains("its content stays\n  in context through a compaction"),
                "role {role:?}: one loading rule, not a reload after every compaction"
            );
            assert!(!prompt.contains("subagent"), "role {role:?}");
        }
        let bare = with_role(Role::General, &ToolRegistry::new());
        assert!(
            !bare.contains("Skills listed under `## Skill`"),
            "no Skill tool, no skill discipline"
        );
    }

    #[test]
    fn with_context_injects_polyglot_techs_and_conventions() {
        let empty = ToolRegistry::new();
        let techs = vec![
            TechProfile {
                language: "rust".to_string(),
                build: Some("cargo build".to_string()),
                test: Some("cargo test".to_string()),
                lint: Some("cargo clippy".to_string()),
                conventions: None,
            },
            TechProfile {
                language: "bash".to_string(),
                build: None,
                test: Some("bats".to_string()),
                lint: None,
                conventions: None,
            },
        ];
        let prompt = with_context(
            Role::Coding,
            &techs,
            Some("conventional commits"),
            None,
            &empty,
        );
        assert!(prompt.contains("PROJECT"), "{prompt}");
        assert!(prompt.contains("Language: rust"), "{prompt}");
        assert!(prompt.contains("Language: bash"), "{prompt}");
        assert!(
            prompt.contains("Project conventions: conventional commits"),
            "{prompt}"
        );
    }

    #[test]
    fn with_context_sections_in_documented_order() {
        let r = reg(vec![FragTool {
            name: "Zeta",
            frag: Some("z"),
        }]);
        let techs = vec![TechProfile {
            language: "rust".to_string(),
            build: Some("cargo build".to_string()),
            test: None,
            lint: None,
            conventions: None,
        }];
        let prompt = with_context(Role::Coding, &techs, Some("fmt"), None, &r);
        let discipline = prompt.find("CORE CONDUCT").unwrap();
        let role_body = prompt.find("IMPLEMENT FEATURES").unwrap();
        let project = prompt.find("PROJECT").unwrap();
        let fragment = prompt.find("## Zeta").unwrap();
        assert!(
            discipline < role_body && role_body < project && project < fragment,
            "sections out of order: discipline={discipline}, role={role_body}, project={project}, fragment={fragment}\n{prompt}"
        );
    }

    #[test]
    fn with_context_omits_project_section_when_empty() {
        let empty = ToolRegistry::new();
        let prompt = with_context(Role::Coding, &[], None, None, &empty);
        assert!(
            !prompt.contains("PROJECT"),
            "empty techs + no conventions should add no section: {prompt}"
        );
    }

    #[test]
    fn single_fragment_appended_under_header() {
        let r = reg(vec![FragTool {
            name: "Alpha",
            frag: Some("do alpha"),
        }]);
        let prompt = with_role(Role::Coding, &r);
        assert!(prompt.contains("\n\n## Alpha\n\ndo alpha"), "{prompt}");
    }

    #[test]
    fn none_fragment_omitted() {
        let r = reg(vec![FragTool {
            name: "Silent",
            frag: None,
        }]);
        let prompt = with_role(Role::Coding, &r);
        assert!(
            !prompt.contains("## Silent"),
            "None-fragment tool should be silent: {prompt}"
        );
    }

    #[test]
    fn multiple_fragments_sorted_and_stable() {
        let r = reg(vec![
            FragTool {
                name: "Zeta",
                frag: Some("z"),
            },
            FragTool {
                name: "Alpha",
                frag: Some("a"),
            },
            FragTool {
                name: "Mu",
                frag: Some("m"),
            },
        ]);
        let prompt = with_role(Role::Coding, &r);
        let alpha = prompt.find("## Alpha").unwrap();
        let mu = prompt.find("## Mu").unwrap();
        let zeta = prompt.find("## Zeta").unwrap();
        assert!(
            alpha < mu && mu < zeta,
            "fragments must be alphabetical: {prompt}"
        );
        let prompt2 = with_role(Role::Coding, &r);
        assert_eq!(prompt, prompt2);
    }

    #[test]
    fn role_prompt_override_replaces_role_body_keeps_rest() {
        // When set, the override replaces the role's built-in prose; the
        // shared discipline, tech profile, and fragments still append.
        let empty = ToolRegistry::new();
        let override_body = "CUSTOM ROLE PROSE: do the thing your way.";
        let prompt = with_context(Role::Debug, &[], None, Some(override_body), &empty);
        // Override is used in place of the role's built-in body.
        assert!(
            prompt.contains("CUSTOM ROLE PROSE"),
            "override missing: {prompt}"
        );
        assert!(
            !prompt.contains("REPRODUCE, ISOLATE"),
            "built-in debug prose should be replaced, not appended: {prompt}"
        );
        // Shared discipline still present.
        assert!(
            prompt.contains("Understand before you act"),
            "discipline dropped: {prompt}"
        );
    }

    #[test]
    fn role_prompt_override_still_appends_fragments_and_techs() {
        let r = reg(vec![FragTool {
            name: "Tool",
            frag: Some("frag"),
        }]);
        let techs = vec![TechProfile {
            language: "rust".to_string(),
            build: Some("cargo build".to_string()),
            test: None,
            lint: None,
            conventions: None,
        }];
        let prompt = with_context(Role::Coding, &techs, None, Some("OVERRIDE BODY"), &r);
        assert!(prompt.contains("OVERRIDE BODY"), "override: {prompt}");
        assert!(prompt.contains("Language: rust"), "techs: {prompt}");
        assert!(
            prompt.contains("\n\n## Tool\n\nfrag"),
            "fragments: {prompt}"
        );
    }
}
