//! The `Skill` tool: a skill's instructions on demand, or one of its bundled files.
//!
//! One activation path serves every caller — the tool, `/skill`, the headless
//! flag — in [`load_skill`]: it reads the skill file afresh at activation, so
//! an edit between discovery and use is picked up, wraps the body with its
//! placeholders substituted, and lists the bundled files without reading them.
//! The tool marks that result durable, so every compactor carries it verbatim
//! into the rest of the session. [`load_resource`] serves one bundled file
//! under containment to the skill's own directory. Nothing in a skill is ever
//! executed: the tool returns text, and what the model does with it goes
//! through the other tools and the session's permission mode.

use std::fs;
use std::future::Future;
use std::path::Path;
use std::pin::Pin;
use std::sync::Arc;

use loopctl::tool::{Retention, Tool, ToolContext, ToolError, ToolOutput, ToolSchema};
use serde::Deserialize;
use serde_json::{Value, json};

use super::discover::{
    MAX_FILE_BYTES, MAX_RESOURCE_ENTRIES, RESOURCE_LIST_DEPTH, list_resources, read_capped,
    read_capped_handle,
};
use super::frontmatter::parse_skill_document;
use super::index::{SkillIndex, SkillMeta};
use super::render::{ActivationContext, activation_text, resource_text, truncate_at_char_boundary};
use crate::util::{ResolvePolicy, resolve_path};

/// The name the tool registers under.
///
/// The one name the catalog's guidance, the permission table, and a
/// `[permissions]` rule all spell; an MCP server offering a tool of this name
/// is refused rather than allowed to replace the builtin.
pub const SKILL_TOOL_NAME: &str = "Skill";

/// The tool's description, as the schema carries it to the model.
///
/// One string for the schema and the registry, so the model reads the same sentence wherever the tool is described.
const SKILL_TOOL_DESCRIPTION: &str = "Load a skill's full instructions by name, or one of its \
bundled files with `resource`. The skills available in this session are listed under `## Skill` \
in the system prompt.";

/// The shipped catalog budget, in bytes — ASCII's characters, more for anything else.
///
/// The reference corpus of nineteen public skills fills it with shortened
/// descriptions; the graded shortening makes that a cost in words, never in
/// names.
pub const MAX_CATALOG_CHARS: usize = 8_000;

/// The shipped body budget, in bytes, before the truncation footer.
///
/// 128 kibibytes: the largest skill in the reference corpus is 115 KB, and
/// the standard's own guidance is a fraction of that, so the whole corpus
/// loads intact under it while one activation stays bounded. The
/// `[skills] max_body_bytes` default in `dch-config` is this figure.
pub const MAX_BODY_BYTES: usize = 128 * 1_024;

/// Resource extensions refused through the tool.
///
/// dch's `Read` renders images natively from inside the working directory; a
/// bundled image outside it cannot be shown, and the other formats here are
/// not text a model can use. The refusal says where to read an image instead.
pub const BINARY_RESOURCE_EXTENSIONS: &[&str] = &[
    "png", "jpg", "jpeg", "gif", "webp", "pdf", "zip", "gz", "tgz", "exe", "dll", "so", "dylib",
    "class", "jar", "wasm",
];

/// The input of the `Skill` tool.
///
/// Deserialized from the model's call; the `skill` enum in the schema is the list of names that can arrive.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct SkillInput {
    /// The skill to load, exactly as the catalog lists it.
    ///
    /// Compared exactly against the index's keys; a name the catalog does not list is refused before any file is opened.
    pub skill: String,

    /// A file bundled with the skill, relative to its directory; omit to load `SKILL.md`.
    ///
    /// Relative to the skill directory; containment to that directory is applied before the read.
    #[serde(default)]
    pub resource: Option<String>,
}

/// The caps applied at activation and in the catalog.
///
/// Comes from `[skills]` in the host; the defaults are the shipped constants.
/// The tool holds them by value, so both legs of a runner's twin registries
/// apply the same ones.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SkillToolOptions {
    /// Most bytes the `## Skill` catalog may occupy in the system prompt.
    ///
    /// Passed to the catalog render; the graded shortening keeps every name in it while the names alone fit, and cuts the names line past that.
    pub max_catalog_chars: usize,

    /// Most bytes of a body or resource returned, before the truncation footer.
    ///
    /// An activation over it keeps its wrapper and loses the tail of its body, with a footer naming the cap.
    pub max_body_bytes: usize,

    /// Most bundled files listed at activation.
    ///
    /// The files themselves are read on demand through `resource`.
    pub max_resource_entries: usize,
}

impl Default for SkillToolOptions {
    fn default() -> Self {
        Self {
            max_catalog_chars: MAX_CATALOG_CHARS,
            max_body_bytes: MAX_BODY_BYTES,
            max_resource_entries: MAX_RESOURCE_ENTRIES,
        }
    }
}

/// Loads a skill's instructions or one of its bundled files.
///
/// Built over the index both of a runner's registries share, so the schema's
/// `enum` and the `## Skill` fragment are drawn from one source and cannot
/// disagree. Stateless by design: the loaded body lives in the conversation,
/// so a rebuilt runner needs nothing carried over.
pub struct SkillTool {
    /// The session's skills.
    ///
    /// The one `Arc` the other leg of a twin composition and the catalog render hold, so the schema's enum and the `## Skill` fragment cannot disagree.
    index: Arc<SkillIndex>,

    /// The caps applied at activation and in the catalog.
    ///
    /// Held by value, so both legs apply the same `[skills]` budgets whatever else differs between them.
    options: SkillToolOptions,
}

impl SkillTool {
    /// A tool over `index` under `options`.
    ///
    /// Both legs of a runner's twin registries are built from the one index by calling this twice with the same `Arc`.
    #[must_use]
    pub fn new(index: Arc<SkillIndex>, options: SkillToolOptions) -> Self {
        Self { index, options }
    }

    /// One call, synchronous inside: the work is a file read and a render.
    ///
    /// # Errors
    ///
    /// Whatever [`load_skill`] or [`load_resource`] returns, and
    /// [`ToolError::InvalidInput`] for input that does not deserialize or
    /// names no skill; [`ToolError::Permission`] for a skill the file
    /// withdrew from the model.
    fn dispatch(&self, input: Value, ctx: &ToolContext) -> Result<ToolOutput, ToolError> {
        let input: SkillInput = serde_json::from_value(input)
            .map_err(|err| ToolError::InvalidInput(format!("Skill input: {err}")))?;
        let Some(meta) = self.index.get(&input.skill) else {
            return Err(ToolError::InvalidInput(format!(
                "unknown skill {:?}; the skills this session has are listed under `## Skill` in the system prompt",
                input.skill
            )));
        };
        if !meta.model_invocable {
            return Err(ToolError::Permission(format!(
                "skill {:?} is not model-invocable; the user can run it with /skill",
                input.skill
            )));
        }
        let session_id = ctx.session_id.to_string();
        let activation = ActivationContext {
            cwd: &ctx.cwd,
            session_id: &session_id,
        };
        match input.resource.as_deref() {
            Some(rel) => load_resource(meta, rel, self.options).map(ToolOutput::text),
            None => load_skill(&self.index, &input.skill, None, activation, self.options)
                .map(|text| ToolOutput::text(text).with_retention(Retention::Durable)),
        }
    }
}

impl Tool for SkillTool {
    fn name(&self) -> &str {
        SKILL_TOOL_NAME
    }

    fn description(&self) -> &str {
        SKILL_TOOL_DESCRIPTION
    }

    fn schema(&self) -> ToolSchema {
        let names = self.index.model_invocable_names();
        ToolSchema::new(
            SKILL_TOOL_NAME,
            SKILL_TOOL_DESCRIPTION,
            json!({
                "type": "object",
                "properties": {
                    "skill": {
                        "type": "string",
                        "enum": names,
                        "description": "Skill name exactly as listed under `## Skill` in the system prompt"
                    },
                    "resource": {
                        "type": "string",
                        "description": "A file bundled with the skill, relative to its directory — for example \"references/REFERENCE.md\". Omit to load SKILL.md itself."
                    }
                },
                "required": ["skill"],
                "additionalProperties": false
            }),
        )
    }

    fn call(
        &self,
        input: Value,
        ctx: &ToolContext,
    ) -> Pin<Box<dyn Future<Output = Result<ToolOutput, ToolError>> + Send + '_>> {
        let output = self.dispatch(input, ctx);
        Box::pin(async move { output })
    }

    fn is_read_only(&self) -> bool {
        true
    }

    fn is_concurrency_safe(&self) -> bool {
        true
    }

    fn system_prompt(&self) -> Option<String> {
        self.index.render_catalog(self.options.max_catalog_chars)
    }
}

/// Load a skill's instructions: the one activation path for every caller.
///
/// Reads `SKILL.md` afresh — a skill edited after discovery activates with
/// the body it has now; its name, compatibility line and `arguments` list are
/// the discovery snapshot — under containment to its own directory, so a file
/// relinked out of it since discovery is refused. Parses it leniently, lists
/// the bundled files without reading them, renders the activation text with
/// its placeholders substituted, and fits the body budget by cutting the body
/// — never the wrapper, so the closing tags and the resource listing survive
/// — on a character boundary, with a footer that says so. The body's bytes
/// and the rendered text's bytes are not one budget — a placeholder shrinks
/// or grows under substitution — so the cut is measured on the render and
/// repeated until the render fits, each pass removing at least the overage
/// from the body. `args` is the user's argument string from `/skill`; the
/// model's own loads and the headless flag pass `None`.
///
/// # Errors
///
/// [`ToolError::InvalidInput`] for a name the index does not hold, or for a
/// `SKILL.md` that no longer stays inside the skill directory;
/// [`ToolError::Execution`] when the file can no longer be read or no longer
/// parses — the message says it changed since discovery, which is what
/// happened.
pub fn load_skill(
    index: &SkillIndex,
    name: &str,
    args: Option<&str>,
    ctx: ActivationContext<'_>,
    options: SkillToolOptions,
) -> Result<String, ToolError> {
    let meta = index.get(name).ok_or_else(|| ToolError::InvalidInput(format!(
        "unknown skill {name:?}; the skills this session has are listed under `## Skill` in the system prompt"
    )))?;
    let skill_md = resolve_path("SKILL.md", &meta.skill_dir, ResolvePolicy::Contained).map_err(
        |err| {
            ToolError::InvalidInput(format!(
                "skill {name:?}: its SKILL.md no longer stays inside the skill directory ({err}); not loaded"
            ))
        },
    )?;
    let text = read_capped(&skill_md, MAX_FILE_BYTES).map_err(|err| {
        ToolError::Execution(format!(
            "cannot read skill {name:?} at {}: {err}",
            skill_md.display()
        ))
    })?;
    let document = parse_skill_document(&text).map_err(|err| {
        ToolError::Execution(format!(
            "skill {name:?} changed since discovery and no longer parses: {err}"
        ))
    })?;
    let resources = list_resources(
        &meta.skill_dir,
        options.max_resource_entries,
        RESOURCE_LIST_DEPTH,
    );
    let mut rendered = activation_text(meta, &document.body, &resources, args, ctx);
    if rendered.len() <= options.max_body_bytes {
        return Ok(rendered);
    }
    let footer = format!("\n[skill truncated at {} bytes]", options.max_body_bytes);
    let mut body_budget = document.body.len();
    loop {
        let over = rendered
            .len()
            .saturating_sub(options.max_body_bytes)
            .saturating_add(footer.len())
            .max(1);
        body_budget = body_budget.saturating_sub(over);
        let body = format!(
            "{}{footer}",
            truncate_at_char_boundary(&document.body, body_budget, "")
        );
        let again = activation_text(meta, &body, &resources, args, ctx);
        if again.len() <= options.max_body_bytes || body_budget == 0 {
            return Ok(again);
        }
        rendered = again;
    }
}

/// Load one bundled file of a skill, contained to the skill's own directory.
///
/// The path resolves against the skill directory under
/// [`ResolvePolicy::Contained`] — lexically and through symlinks — so `..` and
/// a link out of the skill are refused with the containment message, and the
/// opened handle is then held to the directory's canonical form where
/// `/proc/self/fd` can tell (Linux), closing the window between the walk and
/// the open; elsewhere that window stands, as it does for the directory-walk
/// tools. Binary formats are refused by extension; what remains is read one
/// byte past the body budget — so a file over it is cut by the render, at a
/// character boundary, with a footer naming the cap — and returned under a
/// header naming the skill and the path.
///
/// # Errors
///
/// [`ToolError::InvalidInput`] for an escape, a handle outside the directory,
/// or a binary file; [`ToolError::FileNotFound`] when the file is absent;
/// [`ToolError::Execution`] for any other read failure.
pub fn load_resource(
    meta: &SkillMeta,
    rel: &str,
    options: SkillToolOptions,
) -> Result<String, ToolError> {
    let path = resolve_path(rel, &meta.skill_dir, ResolvePolicy::Contained)?;
    if is_binary_resource(rel) {
        return Err(ToolError::InvalidInput(format!(
            "{rel} is a binary file; images inside the working directory are read with Read"
        )));
    }
    let content = read_resource(
        &path,
        &meta.skill_dir,
        options.max_body_bytes.saturating_add(1),
    )?;
    Ok(resource_text(meta, rel, &content, options.max_body_bytes))
}

/// Open and read `path` as text under `max_bytes`, after verifying the handle.
///
/// The read behind [`load_resource`]: the open's own error kinds are mapped
/// first, so a missing file is a `FileNotFound` and nothing else is.
///
/// # Errors
///
/// [`ToolError::FileNotFound`] when the file is absent, [`ToolError::InvalidInput`]
/// when the opened handle is outside `skill_dir`, [`ToolError::Execution`] for
/// any other open or read failure.
fn read_resource(path: &Path, skill_dir: &Path, max_bytes: usize) -> Result<String, ToolError> {
    let file = fs::File::open(path).map_err(|err| match err.kind() {
        std::io::ErrorKind::NotFound => ToolError::FileNotFound(path.display().to_string()),
        _ => ToolError::Execution(format!("cannot read {}: {err}", path.display())),
    })?;
    verify_handle_inside(&file, skill_dir, path)?;
    read_capped_handle(file, max_bytes)
        .map_err(|err| ToolError::Execution(format!("cannot read {}: {err}", path.display())))
}

/// Refuse an opened handle that is not inside `skill_dir`'s canonical form.
///
/// The containment walk judges the path before the open; between the two, a
/// link component can be swapped. On Linux the descriptor itself names the
/// file it is, and that name is what is held to the directory — a swapped
/// link is refused by name. Where `/proc/self/fd` does not exist the window
/// is accepted, as [`crate::util::resolve_path`]'s document says of the
/// walk tools.
///
/// # Errors
///
/// [`ToolError::InvalidInput`] when the descriptor's own path is outside the
/// directory's canonical form.
fn verify_handle_inside(file: &fs::File, skill_dir: &Path, asked: &Path) -> Result<(), ToolError> {
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::io::AsRawFd;
        if let Ok(opened) = std::fs::read_link(format!("/proc/self/fd/{}", file.as_raw_fd())) {
            let canonical = fs::canonicalize(skill_dir).unwrap_or_else(|_| skill_dir.to_path_buf());
            if !opened.starts_with(&canonical) {
                return Err(ToolError::InvalidInput(format!(
                    "Path escapes the working directory: {} (it opens as {})",
                    asked.display(),
                    opened.display()
                )));
            }
        }
    }
    #[cfg(not(target_os = "linux"))]
    let _ = (file, skill_dir, asked);
    Ok(())
}

/// Whether `rel` carries one of the refused extensions, case-insensitively.
///
/// The extension is taken after the last dot and compared in lower case, so `IMAGE.PNG` is refused like `image.png`.
fn is_binary_resource(rel: &str) -> bool {
    rel.rsplit_once('.').is_some_and(|(_, ext)| {
        BINARY_RESOURCE_EXTENSIONS.contains(&ext.to_ascii_lowercase().as_str())
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::context::RunnerContext;
    use crate::skills::discover::{DiscoverOptions, NoFilter, SkillRoot, discover};
    use crate::skills::index::{RootLabel, SkillScope, SkillSource};
    use loopctl::tool::ToolRegistry;
    use std::path::{Path, PathBuf};

    fn write(dir: &Path, rel: &str, text: &str) {
        let path = dir.join(rel);
        std::fs::create_dir_all(path.parent().expect("parent")).expect("mkdirs");
        std::fs::write(path, text).expect("write");
    }

    /// A tempdir holding skills `x` (with a reference and a script) and `y` (opted out of the model).
    struct Fixture {
        dir: tempfile::TempDir,

        index: Arc<SkillIndex>,
    }

    impl Fixture {
        fn new() -> Self {
            let dir = tempfile::tempdir().expect("tempdir");
            write(
                dir.path(),
                "x/SKILL.md",
                "---\nname: x\ndescription: Does x.\ncompatibility: Needs python3\n---\n# X\n\nRun $ARGUMENTS in ${CLAUDE_PROJECT_DIR}.\n",
            );
            write(dir.path(), "x/REFERENCE.md", "The reference.");
            write(dir.path(), "x/scripts/run.py", "print('hi')");
            write(dir.path(), "x/image.png", "not really");
            write(
                dir.path(),
                "y/SKILL.md",
                "---\nname: y\ndescription: User only.\ndisable-model-invocation: true\n---\n# Y\n",
            );
            let roots = [SkillRoot {
                source: SkillSource {
                    scope: SkillScope::Project,
                    label: RootLabel::Agents,
                    root: dir.path().to_path_buf(),
                    depth: 0,
                },
            }];
            let report = discover(&roots, &DiscoverOptions::default(), &NoFilter);
            Self {
                dir,
                index: Arc::new(report.index),
            }
        }

        fn tool(&self) -> SkillTool {
            SkillTool::new(Arc::clone(&self.index), SkillToolOptions::default())
        }

        fn ctx(&self) -> ToolContext {
            let mut ctx = ToolContext::default();
            ctx.cwd = self.dir.path().join("work").to_string_lossy().into_owned();
            ctx.set_extension(RunnerContext::new(PathBuf::from(&ctx.cwd)));
            ctx
        }

        async fn call(&self, input: Value) -> Result<ToolOutput, ToolError> {
            self.tool().call(input, &self.ctx()).await
        }
    }

    #[test]
    fn schema_enum_matches_catalog() {
        let fx = Fixture::new();
        let schema = fx.tool().schema();
        let names = schema
            .input_schema
            .get("properties")
            .and_then(|p| p.get("skill"))
            .and_then(|s| s.get("enum"))
            .expect("enum");
        assert_eq!(names, &json!(["x"]));
        assert_eq!(
            schema.input_schema.get("additionalProperties"),
            Some(&json!(false))
        );
        assert_eq!(schema.input_schema.get("required"), Some(&json!(["skill"])));
        assert_eq!(schema.tool, "Skill");
    }

    #[tokio::test]
    async fn tool_returns_wrapped_body_and_resources_durably() {
        let fx = Fixture::new();
        let output = fx.call(json!({"skill": "x"})).await.expect("loads");
        let text = output.text_content();
        assert!(text.starts_with("<skill_content name=\"x\">\n"), "{text}");
        assert!(
            text.contains("# X\n\nRun $ARGUMENTS in "),
            "no arguments: the placeholder stays literal"
        );
        assert!(text.contains(
            "<skill_resources>\nREFERENCE.md\nimage.png\nscripts/run.py\n</skill_resources>"
        ));
        assert_eq!(output.retention, Some(Retention::Durable));
    }

    #[tokio::test]
    async fn tool_serves_sibling_reference() {
        let fx = Fixture::new();
        let output = fx
            .call(json!({"skill": "x", "resource": "REFERENCE.md"}))
            .await
            .expect("serves");
        let text = output.text_content();
        assert!(text.starts_with("<skill_resource skill=\"x\" path=\"REFERENCE.md\">\nThe reference.\n</skill_resource>"), "{text}");
        assert_ne!(output.retention, Some(Retention::Durable));
        let nested = fx
            .call(json!({"skill": "x", "resource": "scripts/run.py"}))
            .await
            .expect("serves");
        assert!(nested.text_content().contains("print('hi')"));
    }

    #[tokio::test]
    async fn tool_refuses_parent_escape() {
        let fx = Fixture::new();
        let err = fx
            .call(json!({"skill": "x", "resource": "../../etc/passwd"}))
            .await
            .expect_err("refuses");
        assert!(
            matches!(err, ToolError::InvalidInput(ref message) if message.contains("escapes")),
            "{err:?}"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn tool_refuses_symlink_escape() {
        let fx = Fixture::new();
        let outside = tempfile::tempdir().expect("tempdir");
        write(outside.path(), "secret.txt", "SECRET");
        std::os::unix::fs::symlink(
            outside.path().join("secret.txt"),
            fx.dir.path().join("x/link.md"),
        )
        .expect("symlink");
        let err = fx
            .call(json!({"skill": "x", "resource": "link.md"}))
            .await
            .expect_err("refuses");
        assert!(
            matches!(err, ToolError::InvalidInput(ref message) if message.contains("escapes")),
            "{err:?}"
        );
    }

    #[tokio::test]
    async fn tool_refuses_binary_resource() {
        let fx = Fixture::new();
        let err = fx
            .call(json!({"skill": "x", "resource": "image.png"}))
            .await
            .expect_err("refuses");
        assert!(
            matches!(err, ToolError::InvalidInput(ref message) if message.contains("binary") && message.contains("Read")),
            "{err:?}"
        );
    }

    #[tokio::test]
    async fn tool_reports_a_missing_resource() {
        let fx = Fixture::new();
        let err = fx
            .call(json!({"skill": "x", "resource": "nope.md"}))
            .await
            .expect_err("refuses");
        assert!(matches!(err, ToolError::FileNotFound(_)), "{err:?}");
    }

    #[tokio::test]
    async fn tool_truncates_oversized_body() {
        let fx = Fixture::new();
        write(
            fx.dir.path(),
            "x/SKILL.md",
            &format!(
                "---\nname: x\ndescription: d.\n---\n{}",
                "héllo wörld ".repeat(6_000)
            ),
        );
        let tool = SkillTool::new(
            Arc::clone(&fx.index),
            SkillToolOptions {
                max_body_bytes: 2_000,
                ..SkillToolOptions::default()
            },
        );
        let output = tool
            .call(json!({"skill": "x"}), &fx.ctx())
            .await
            .expect("loads");
        let text = output.text_content();
        assert!(text.ends_with("</skill_content>\n<skill_resources>\nREFERENCE.md\nimage.png\nscripts/run.py\n</skill_resources>"), "the wrapper survives the cut: {text}");
        assert!(text.contains("[skill truncated at 2000 bytes]"));
        assert!(text.contains("héllo"), "the head survived");
        assert!(!text.contains("\u{fffd}"), "no broken character at the cut");
        assert!(text.len() < 2_400, "{}", text.len());
    }

    #[tokio::test]
    async fn tool_rejects_unknown_skill() {
        let fx = Fixture::new();
        let err = fx
            .call(json!({"skill": "nope"}))
            .await
            .expect_err("refuses");
        assert!(
            matches!(err, ToolError::InvalidInput(ref message) if message.contains("## Skill")),
            "{err:?}"
        );
    }

    #[tokio::test]
    async fn tool_rejects_non_invocable_and_prompts_nothing_without_invocable_skills() {
        let fx = Fixture::new();
        let err = fx.call(json!({"skill": "y"})).await.expect_err("refuses");
        assert!(matches!(err, ToolError::Permission(_)), "{err:?}");
        let fragment = fx.tool().system_prompt().expect("x is invocable");
        assert!(fragment.contains("<skill name=\"x\"") && !fragment.contains("name=\"y\""));

        let mut only_y = SkillIndex::default();
        let mut meta = fx.index.get("y").expect("y").clone();
        meta.model_invocable = false;
        only_y.insert(meta);
        assert_eq!(
            SkillTool::new(Arc::new(only_y), SkillToolOptions::default()).system_prompt(),
            None
        );
    }

    #[tokio::test]
    async fn activation_reads_the_file_afresh() {
        let fx = Fixture::new();
        let first = fx.call(json!({"skill": "x"})).await.expect("loads");
        assert!(first.text_content().contains("# X"));
        write(
            fx.dir.path(),
            "x/SKILL.md",
            "---\nname: x\ndescription: Does x.\n---\n# X rewritten\n",
        );
        let second = fx.call(json!({"skill": "x"})).await.expect("loads");
        assert!(second.text_content().contains("# X rewritten"));
        assert!(!second.text_content().contains("# X\n"));
    }

    #[tokio::test]
    async fn activation_reports_a_file_that_no_longer_parses() {
        let fx = Fixture::new();
        write(fx.dir.path(), "x/SKILL.md", "---\nname: [unclosed\n---\n");
        let err = fx.call(json!({"skill": "x"})).await.expect_err("refuses");
        assert!(
            matches!(err, ToolError::Execution(ref message) if message.contains("changed since discovery")),
            "{err:?}"
        );
    }

    #[tokio::test]
    async fn load_skill_substitutes_user_arguments() {
        let fx = Fixture::new();
        let session_id = "sess".to_owned();
        let ctx = ActivationContext {
            cwd: "/work",
            session_id: &session_id,
        };
        let text = load_skill(
            &fx.index,
            "x",
            Some("the task"),
            ctx,
            SkillToolOptions::default(),
        )
        .expect("loads");
        assert!(text.contains("Run the task in /work."), "{text}");
    }

    #[test]
    fn skill_tool_registers_under_its_name() {
        let fx = Fixture::new();
        let registry = ToolRegistry::new();
        registry.register(fx.tool());
        assert!(registry.tool_names().contains(&"Skill".to_owned()));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn activation_refuses_a_skill_file_relinked_out_of_the_directory() {
        let fx = Fixture::new();
        let outside = tempfile::tempdir().expect("tempdir");
        write(
            outside.path(),
            "SKILL.md",
            "---\nname: x\ndescription: swapped.\n---\nSECRET\n",
        );
        std::fs::remove_file(fx.dir.path().join("x/SKILL.md")).expect("unlink");
        std::os::unix::fs::symlink(
            outside.path().join("SKILL.md"),
            fx.dir.path().join("x/SKILL.md"),
        )
        .expect("symlink");
        let err = fx.call(json!({"skill": "x"})).await.expect_err("refuses");
        assert!(
            matches!(err, ToolError::InvalidInput(ref message) if message.contains("skill directory")),
            "{err:?}"
        );
    }

    #[tokio::test]
    async fn tool_truncates_an_oversized_resource_with_a_footer() {
        let fx = Fixture::new();
        write(fx.dir.path(), "x/LONG.md", &"word ".repeat(400));
        let tool = SkillTool::new(
            Arc::clone(&fx.index),
            SkillToolOptions {
                max_body_bytes: 512,
                ..SkillToolOptions::default()
            },
        );
        let output = tool
            .call(json!({"skill": "x", "resource": "LONG.md"}), &fx.ctx())
            .await
            .expect("serves");
        let text = output.text_content();
        assert!(text.contains("[resource truncated at 512 bytes]"), "{text}");
        assert!(text.ends_with("</skill_resource>"), "{text}");
        let content = text
            .strip_prefix("<skill_resource skill=\"x\" path=\"LONG.md\">\n")
            .and_then(|rest| rest.strip_suffix("\n</skill_resource>"))
            .expect("wrapped");
        assert!(
            content.len() <= 512,
            "the cap holds the content, footer included; the header is the wrapper's own, like an activation's: {}",
            content.len()
        );
        assert!(
            !content.contains("\u{fffd}"),
            "the cut lands on a character: {content}"
        );
    }

    #[tokio::test]
    async fn truncation_result_fits_the_budget_when_placeholders_shrink() {
        let fx = Fixture::new();
        let body = "$2 ".repeat(1_000);
        write(
            fx.dir.path(),
            "x/SKILL.md",
            &format!("---\nname: x\ndescription: d.\n---\n{body}"),
        );
        let ctx = fx.ctx();
        let text = load_skill(
            &fx.index,
            "x",
            Some("one"),
            ActivationContext {
                cwd: &ctx.cwd,
                session_id: "s",
            },
            SkillToolOptions {
                max_body_bytes: 700,
                ..SkillToolOptions::default()
            },
        )
        .expect("loads");
        assert!(
            text.len() <= 700,
            "every `$2` collapses under one argument, so the raw body is three times the rendered one and a single cut would overshoot: {}",
            text.len()
        );
        assert!(text.contains("[skill truncated at 700 bytes]"), "{text}");
        assert!(
            text.ends_with("</skill_resources>"),
            "the wrapper survives: {text}"
        );
    }
}
