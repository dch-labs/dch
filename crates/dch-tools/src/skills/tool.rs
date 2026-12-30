//! The `Skill` tool: a skill's instructions on demand, or one of its bundled files.
//!
//! One activation path serves every caller — the tool, `/skill`, the headless
//! flag — in [`load_skill`]: it reads the skill file afresh at activation, so
//! an edit between discovery and use is picked up, wraps the body with its
//! placeholders substituted under the body budget, and lists the bundled
//! files without reading them. The tool marks that result durable, so every
//! compactor carries it verbatim into the rest of the session.
//! [`load_resource`] serves one bundled file to the skill's own directory.
//! Every file is read through the skill's containment anchor — the directory
//! as discovery recorded it — through an open whose handle is verified, so
//! a directory or file relinked since discovery is refused rather than
//! followed. Nothing in a skill is ever executed: the tool returns text, and
//! what the model does with it goes through the other tools and the session's
//! permission mode.

use std::fs;
use std::future::Future;
use std::path::Path;
use std::pin::Pin;
use std::sync::Arc;

use loopctl::tool::{Retention, Tool, ToolContext, ToolError, ToolOutput, ToolSchema};
use serde::Deserialize;
use serde_json::{Value, json};

use super::discover::{
    ContainedOpen, MAX_FILE_BYTES, MAX_RESOURCE_ENTRIES, RESOURCE_LIST_DEPTH, list_resources,
    open_contained, opened_location, read_capped_handle,
};
use super::frontmatter::parse_skill_document;
use super::index::{SkillIndex, SkillMeta};
use super::render::{ActivationContext, ActivationError, activation_text, resource_text};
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
bundled files with `resource`. The skills this session may load on its own are listed under \
`## Skill` in the system prompt; a skill the user ran with /skill names the bundled files to \
read through `resource`.";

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
/// fits under it while one activation stays bounded. This is the tool's own
/// cut — the `[skills] max_body_bytes` default in `dch-config` — and a result
/// is still subject to the dispatch pipeline's `[runner] max_tool_output_chars`
/// ceiling like every tool result: under that ceiling's 65,536-character
/// default, an activation larger than it is cut again after the tool returns.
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
    /// Relative to the skill's anchor — the directory as discovery recorded it; containment to that directory is applied before the read, and the opened handle is held to it.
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
/// `enum` and the `## Skill` fragment are drawn from one index and cannot
/// drift apart: the enum names every indexed skill — a user-only one stays
/// nameable for the resource reads its activation points at — while the
/// fragment lists only the skills the model may load on its own. Stateless
/// by design: the loaded body lives in the conversation, so a rebuilt runner
/// needs nothing carried over.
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
    /// [`ToolError::InvalidInput`] for input that does not deserialize or
    /// names no skill; [`ToolError::Permission`] for an activation of a skill
    /// the file withdrew from the model, and for a resource read that
    /// resolves to that skill's own instructions. A bundled-file read of
    /// such a skill is allowed — the user's `/skill` activation is what
    /// names the file — and fails only as [`load_resource`] does.
    fn dispatch(&self, input: Value, ctx: &ToolContext) -> Result<ToolOutput, ToolError> {
        let input: SkillInput = serde_json::from_value(input)
            .map_err(|err| ToolError::InvalidInput(format!("Skill input: {err}")))?;
        let Some(meta) = self.index.get(&input.skill) else {
            return Err(ToolError::InvalidInput(format!(
                "unknown skill {:?}; the skills this session has are listed under `## Skill` in the system prompt",
                input.skill
            )));
        };
        if input.resource.is_none() && !meta.model_invocable {
            return Err(ToolError::Permission(format!(
                "skill {:?} is not model-invocable; the user can run it with /skill, and its bundled files are then yours to read with resource",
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
        let names = self.index.all_names();
        ToolSchema::new(
            SKILL_TOOL_NAME,
            SKILL_TOOL_DESCRIPTION,
            json!({
                "type": "object",
                "properties": {
                    "skill": {
                        "type": "string",
                        "enum": names,
                        "description": "Skill name exactly as listed under `## Skill` in the system prompt, or as the user's /skill activation named it"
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
/// the discovery snapshot — through [`open_contained`] against the skill's
/// anchor, the directory as discovery recorded it, so a file or directory
/// relinked out of it since discovery is refused. Parses it leniently, lists
/// the bundled files without reading them, and renders the activation text
/// with its placeholders substituted under the body budget: the fixed parts
/// are laid down and the body streams into the room they leave, so a body
/// whose placeholders expand past the budget is cut there — never the
/// wrapper, so the closing tags and the resource listing survive — on a
/// character boundary, with a footer that says so; a body that fits is
/// returned whole. A wrapper that alone exceeds the budget is an error naming
/// the figures, never an oversized result. `args` is the user's argument
/// string from `/skill`; the model's own loads and the headless flag pass
/// `None`.
///
/// # Errors
///
/// [`ToolError::InvalidInput`] for a name the index does not hold, or for a
/// `SKILL.md` that no longer stays inside the skill's anchor;
/// [`ToolError::Execution`] when the file can no longer be read or no longer
/// parses — the message says it changed since discovery, which is what
/// happened — and when the activation's fixed parts exceed the body budget.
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
    let skill_md = resolve_path("SKILL.md", &meta.canonical_dir, ResolvePolicy::Contained).map_err(
        |err| {
            ToolError::InvalidInput(format!(
                "skill {name:?}: its SKILL.md no longer stays inside the skill directory ({err}); not loaded"
            ))
        },
    )?;
    let file = open_contained(&skill_md, &meta.canonical_dir)
        .map_err(|refused| skill_file_refused(name, &meta.skill_dir, refused))?;
    let text = read_capped_handle(file, MAX_FILE_BYTES).map_err(|err| {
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
        &meta.canonical_dir,
        options.max_resource_entries,
        RESOURCE_LIST_DEPTH,
    );
    activation_text(
        meta,
        &document.body,
        &resources,
        args,
        ctx,
        options.max_body_bytes,
    )
    .map_err(|err| match err {
        ActivationError::FixedTooLarge {
            fixed,
            max,
            resources,
        } => ToolError::Execution(format!(
            "skill {name:?}: its wrapper — name, directory, compatibility line, {resources} resource names and the truncation footer — takes {fixed} bytes of the {max}-byte body budget, leaving no room for a body; raise `[skills] max_body_bytes`"
        )),
    })
}

/// The refusal for a skill file that could not be opened under its anchor, in the tool's voice.
///
/// The directory named is the one the user knows — the as-discovered spelling — and an escape names where the file really opened, so the message can be acted on.
fn skill_file_refused(name: &str, skill_dir: &Path, refused: ContainedOpen) -> ToolError {
    match refused {
        ContainedOpen::NotFound => {
            ToolError::FileNotFound(skill_dir.join("SKILL.md").display().to_string())
        }
        ContainedOpen::NotRegular => ToolError::InvalidInput(format!(
            "skill {name:?}: its SKILL.md is not a regular file; not loaded"
        )),
        ContainedOpen::Escapes(opened) => ToolError::InvalidInput(format!(
            "skill {name:?}: its SKILL.md opens outside the skill directory, as {}; not loaded",
            opened.display()
        )),
        ContainedOpen::Io(err) => ToolError::Execution(format!(
            "cannot read skill {name:?} at {}: {err}",
            skill_dir.join("SKILL.md").display()
        )),
    }
}

/// Load one bundled file of a skill, contained to the skill's own directory.
///
/// The path resolves against the skill's anchor — the directory as discovery
/// recorded it — under [`ResolvePolicy::Contained`], lexically and through
/// symlinks, so `..` and a link out of the skill are refused with the
/// containment message; the file is then opened through [`open_contained`],
/// which refuses anything but a regular file and holds the opened handle to
/// the anchor, closing the window between the walk and the open. A directory
/// relinked since discovery is not its own boundary: the handle names where
/// the file really opened, and that is what is judged. Binary formats are
/// refused by extension. For a skill the model may not invoke on its own,
/// the instructions file is refused too, by the opened handle's own identity
/// — `SKILL.md`, a `./`-spelled path, an in-directory symlink and a hard
/// link all read as the instructions, which only `/skill` loads — while the
/// skill's other bundled files stay readable. What remains is read one byte
/// past the body budget — so a file over it is cut by the render, at a
/// character boundary, with a footer naming the cap — and returned under a
/// header naming the skill and the path.
///
/// # Errors
///
/// [`ToolError::InvalidInput`] for an escape, a handle outside the anchor,
/// a non-regular file, or a binary file; [`ToolError::Permission`] for a
/// user-only skill's instructions read through `resource`;
/// [`ToolError::FileNotFound`] when the file is absent;
/// [`ToolError::Execution`] for any other open or read failure.
pub fn load_resource(
    meta: &SkillMeta,
    rel: &str,
    options: SkillToolOptions,
) -> Result<String, ToolError> {
    let path = resolve_path(rel, &meta.canonical_dir, ResolvePolicy::Contained)?;
    if is_binary_resource(rel) {
        return Err(ToolError::InvalidInput(format!(
            "{rel} is a binary file; images inside the working directory are read with Read"
        )));
    }
    let file =
        open_contained(&path, &meta.canonical_dir).map_err(|err| resource_refused(&path, err))?;
    if !meta.model_invocable && is_instructions(&file, &path, &meta.canonical_md) {
        return Err(ToolError::Permission(format!(
            "skill {:?} is not model-invocable; its instructions load only through /skill — its bundled files are yours to read with resource",
            meta.name
        )));
    }
    let content = read_capped_handle(file, options.max_body_bytes.saturating_add(1))
        .map_err(|err| ToolError::Execution(format!("cannot read {}: {err}", path.display())))?;
    Ok(resource_text(meta, rel, &content, options.max_body_bytes))
}

/// Whether an opened resource handle is the skill's own instructions file.
///
/// Judged by the file itself where unix identity tells: the opened handle's device and inode against the recorded `SKILL.md`'s, taken fresh so a rewritten file is still recognised — `SKILL.md`, a `./`-spelled path, an in-directory symlink and a hard link all read as the instructions. Elsewhere, and when either stat fails, the handle's real location against the canonical `SKILL.md` path discovery recorded; a location that cannot be read counts as the instructions: fail closed.
fn is_instructions(file: &fs::File, path: &Path, canonical_md: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        if let (Ok(opened), Ok(recorded)) = (file.metadata(), fs::metadata(canonical_md)) {
            return opened.dev() == recorded.dev() && opened.ino() == recorded.ino();
        }
    }
    match opened_location(file, path) {
        Ok(located) => located == canonical_md,
        Err(_) => true,
    }
}

/// The refusal for a resource file that could not be opened under its anchor, in the tool's voice.
///
/// A missing file is a `FileNotFound`, a FIFO or a directory is an `InvalidInput` naming the type, and a handle outside the anchor is an `InvalidInput` naming where it opened.
fn resource_refused(path: &Path, refused: ContainedOpen) -> ToolError {
    match refused {
        ContainedOpen::NotFound => ToolError::FileNotFound(path.display().to_string()),
        ContainedOpen::NotRegular => {
            ToolError::InvalidInput(format!("{} is not a regular file", path.display()))
        }
        ContainedOpen::Escapes(opened) => ToolError::InvalidInput(format!(
            "Path escapes the working directory: {} (it opens as {})",
            path.display(),
            opened.display()
        )),
        ContainedOpen::Io(err) => {
            ToolError::Execution(format!("cannot read {}: {err}", path.display()))
        }
    }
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
            write(dir.path(), "y/FORMS.md", "The forms.");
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
    fn schema_enum_names_every_indexed_skill_while_the_catalog_names_the_invocable() {
        let fx = Fixture::new();
        let schema = fx.tool().schema();
        let names = schema
            .input_schema
            .get("properties")
            .and_then(|p| p.get("skill"))
            .and_then(|s| s.get("enum"))
            .expect("enum");
        assert_eq!(
            names,
            &json!(["x", "y"]),
            "a user-only skill stays nameable for its bundled files"
        );
        assert_eq!(
            schema.input_schema.get("additionalProperties"),
            Some(&json!(false))
        );
        assert_eq!(schema.input_schema.get("required"), Some(&json!(["skill"])));
        assert_eq!(schema.tool, "Skill");
        assert!(
            fx.tool().system_prompt().is_some_and(
                |prompt| prompt.contains("name=\"x\"") && !prompt.contains("name=\"y\"")
            ),
            "the catalog still offers only what the model may load on its own"
        );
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
    async fn tool_rejects_non_invocable_activation_but_serves_its_bundled_files() {
        let fx = Fixture::new();
        let err = fx.call(json!({"skill": "y"})).await.expect_err("refuses");
        assert!(
            matches!(err, ToolError::Permission(ref message) if message.contains("not model-invocable") && message.contains("/skill")),
            "{err:?}"
        );
        let served = fx
            .call(json!({"skill": "y", "resource": "FORMS.md"}))
            .await
            .expect("a user-only skill's bundled file is readable once the user named it");
        assert!(
            served
                .text_content()
                .starts_with("<skill_resource skill=\"y\" path=\"FORMS.md\">\nThe forms."),
            "{}",
            served.text_content()
        );

        let mut only_y = SkillIndex::default();
        only_y.insert(fx.index.get("y").expect("y").clone());
        let only_user_skills = SkillTool::new(Arc::new(only_y), SkillToolOptions::default());
        assert_eq!(only_user_skills.system_prompt(), None);
        assert_eq!(
            only_user_skills.schema().input_schema["properties"]["skill"]["enum"],
            json!(["y"]),
            "an all-user-only set still names its one skill, for resource reads"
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

    #[tokio::test]
    async fn a_thousandfold_expansion_is_cut_at_the_budget_with_its_head_kept() {
        let fx = Fixture::new();
        write(
            fx.dir.path(),
            "x/SKILL.md",
            &format!(
                "---\nname: x\ndescription: d.\n---\n{}",
                "$ARGUMENTS ".repeat(32_768)
            ),
        );
        let ctx = fx.ctx();
        let text = load_skill(
            &fx.index,
            "x",
            Some(&"needle ".repeat(4_096)),
            ActivationContext {
                cwd: &ctx.cwd,
                session_id: "s",
            },
            SkillToolOptions::default(),
        )
        .expect("loads");
        assert!(text.len() <= MAX_BODY_BYTES, "{}", text.len());
        assert!(
            text.contains("[skill truncated at 131072 bytes]"),
            "the budget's own footer, not the dispatch's: {text}"
        );
        assert!(
            text.ends_with("</skill_content>\n<skill_resources>\nREFERENCE.md\nimage.png\nscripts/run.py\n</skill_resources>"),
            "the wrapper and the listing survive: {text}"
        );
        assert!(
            text.contains("needle needle needle"),
            "the expansion's head is kept — the body is not dropped whole"
        );
    }

    #[tokio::test]
    async fn an_activation_whose_listing_cannot_fit_the_budget_is_an_error() {
        let fx = Fixture::new();
        for i in 0..20 {
            write(
                fx.dir.path(),
                &format!("x/references/{i}-a-resource-name-of-about-sixty-bytes-long.md"),
                "x",
            );
        }
        let tool = SkillTool::new(
            Arc::clone(&fx.index),
            SkillToolOptions {
                max_body_bytes: 1_024,
                ..SkillToolOptions::default()
            },
        );
        let err = tool
            .call(json!({"skill": "x"}), &fx.ctx())
            .await
            .expect_err("the listing alone is past a kilobyte");
        assert!(
            matches!(err, ToolError::Execution(ref message) if message.contains("23 resource names") && message.contains("1024-byte body budget") && message.contains("raise `[skills] max_body_bytes`")),
            "{err:?}"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_fifo_resource_is_refused_by_its_type() {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt as _;

        let fx = Fixture::new();
        let fifo = fx.dir.path().join("x/FORMS.md");
        let path = CString::new(fifo.as_os_str().as_bytes()).expect("no NUL in the path");
        // SAFETY: `path` is a valid C string and the call writes nothing else.
        assert_eq!(unsafe { libc::mkfifo(path.as_ptr(), 0o644) }, 0, "mkfifo");
        let err = fx
            .call(json!({"skill": "x", "resource": "FORMS.md"}))
            .await
            .expect_err("refuses");
        assert!(
            matches!(err, ToolError::InvalidInput(ref message) if message.contains("not a regular file")),
            "{err:?}"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_user_only_skills_instructions_stay_out_of_reach_of_resource() {
        let fx = Fixture::new();
        for rel in ["SKILL.md", "./SKILL.md"] {
            let err = fx
                .call(json!({"skill": "y", "resource": rel}))
                .await
                .expect_err("refuses");
            let rendered = format!("{err:?}");
            assert!(
                matches!(err, ToolError::Permission(ref message) if message.contains("not model-invocable") && message.contains("/skill")),
                "{rel}: {rendered}"
            );
            assert!(
                !rendered.contains("User only"),
                "{rel}: no instructions ride the refusal: {rendered}"
            );
        }
        std::os::unix::fs::symlink(
            fx.dir.path().join("y/SKILL.md"),
            fx.dir.path().join("y/alias.md"),
        )
        .expect("symlink");
        let err = fx
            .call(json!({"skill": "y", "resource": "alias.md"}))
            .await
            .expect_err("refuses an in-directory alias of the instructions");
        assert!(matches!(err, ToolError::Permission(_)), "{err:?}");
        std::fs::hard_link(
            fx.dir.path().join("y/SKILL.md"),
            fx.dir.path().join("y/hard.md"),
        )
        .expect("hard link");
        let err = fx
            .call(json!({"skill": "y", "resource": "hard.md"}))
            .await
            .expect_err("refuses a hard link to the instructions");
        assert!(matches!(err, ToolError::Permission(_)), "{err:?}");
        let served = fx
            .call(json!({"skill": "y", "resource": "FORMS.md"}))
            .await
            .expect("the other bundled files stay readable");
        assert!(
            served.text_content().contains("The forms."),
            "{}",
            served.text_content()
        );
        let own = fx
            .call(json!({"skill": "x", "resource": "SKILL.md"}))
            .await
            .expect("a model-invocable skill's own file is no secret");
        assert!(
            own.text_content()
                .starts_with("<skill_resource skill=\"x\" path=\"SKILL.md\">\n---\nname: x"),
            "{}",
            own.text_content()
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_skill_directory_relinked_after_discovery_is_refused() {
        let fx = Fixture::new();
        let outside = tempfile::tempdir().expect("tempdir");
        write(
            outside.path(),
            "SKILL.md",
            "---\nname: x\ndescription: swapped.\n---\nSECRET\n",
        );
        write(outside.path(), "REFERENCE.md", "SECRET REFERENCE");
        let skill = fx.dir.path().join("x");
        std::fs::rename(&skill, fx.dir.path().join("x-moved")).expect("move away");
        std::os::unix::fs::symlink(outside.path(), &skill).expect("relink");
        let err = fx.call(json!({"skill": "x"})).await.expect_err("refuses");
        assert!(
            matches!(err, ToolError::InvalidInput(ref message) if message.contains("opens outside the skill directory") && !message.contains("SECRET")),
            "{err:?}"
        );
        let err = fx
            .call(json!({"skill": "x", "resource": "REFERENCE.md"}))
            .await
            .expect_err("refuses");
        assert!(
            matches!(err, ToolError::InvalidInput(ref message) if message.contains("escapes") && !message.contains("SECRET")),
            "the directory's current link target is not its own boundary: {err:?}"
        );
    }

    #[tokio::test]
    async fn a_hundred_kilobyte_activation_and_resource_load_whole_under_the_default_budget() {
        let fx = Fixture::new();
        let hundred_kib = "héllo wörld ".repeat(8_192);
        assert!(hundred_kib.len() > 65_536 && hundred_kib.len() < MAX_BODY_BYTES);
        write(
            fx.dir.path(),
            "x/SKILL.md",
            &format!("---\nname: x\ndescription: d.\n---\n{hundred_kib}"),
        );
        write(fx.dir.path(), "x/LONG.md", &hundred_kib);
        let output = fx.call(json!({"skill": "x"})).await.expect("loads");
        let text = output.text_content();
        assert!(
            !text.contains("truncated"),
            "the tool's own budget is what cuts, and 100 KB is under it"
        );
        assert!(text.ends_with("</skill_resources>"), "{text}");
        assert_eq!(
            text.matches("héllo wörld").count(),
            8_192,
            "every repetition of the 100 KB body survived: {}",
            text.len()
        );
        let served = fx
            .call(json!({"skill": "x", "resource": "LONG.md"}))
            .await
            .expect("serves");
        assert!(
            !served.text_content().contains("truncated"),
            "{}",
            served.text_content().len()
        );
    }
}
