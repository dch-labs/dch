//! Construction of the builtin tool registry.

use std::sync::Arc;

use loopctl::tool::ToolRegistry;
use loopctl::tool::builtin::fs::ContentValidator;
use loopctl::tool::builtin::fs::EditTool;
use loopctl::tool::builtin::fs::FileSession;
use loopctl::tool::builtin::fs::FileSource;
use loopctl::tool::builtin::fs::FileViewerTool;
use loopctl::tool::builtin::fs::MultiEditTool;
use loopctl::tool::builtin::fs::WriteTool;
use loopctl::tool::builtin::read::ReadTool;

use crate::ask::AskTool;
use crate::bash::BashTool;
use crate::code_search::CodeSearchInput;
use crate::glob::GlobInput;
use crate::grep::GrepInput;
use crate::jobs::JobsTool;
use crate::linter::LintGate;
use crate::lsp_tool::LspTool;
use crate::read_files::ReadFilesTool;
use crate::submit::SubmitTool;
use crate::todo::TodoTool;
use crate::tree::TreeInput;
use crate::webfetch::WebFetchTool;

/// Window ceilings the read family applies to one file view.
///
/// Both the single-file `Read` tool and every file inside a `ReadFiles`
/// batch share these ceilings, so a batched read and the per-file read
/// it replaces cost the same context per file. The defaults fit a long
/// documentation file in one call, which keeps an orientation over a
/// mandated doc list from spending a model round-trip per paging
/// continuation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReadWindows {
    /// Maximum lines one file view may return.
    ///
    /// Beyond this the view is cut with a marker naming the continuation
    /// offset. The underlying builder floors values below 1 to 1.
    pub max_lines: usize,

    /// Maximum bytes of joined, line-numbered output one file view may
    /// return.
    ///
    /// The real bound — it cuts long-line content a line ceiling cannot;
    /// the underlying builder floors values below 1 to 1.
    pub max_bytes: usize,

    /// Byte ceiling on one `ReadFiles` call's joined output.
    ///
    /// One budget serves the whole batch rather than one per file, so a
    /// multi-file read cannot hand back more than a single tool result
    /// is meant to carry. `0` means unbudgeted: every file in the batch
    /// is served.
    pub max_batch_bytes: usize,
}

impl Default for ReadWindows {
    fn default() -> Self {
        Self {
            max_lines: 1200,
            max_bytes: DEFAULT_READ_MAX_BYTES,
            max_batch_bytes: DEFAULT_MAX_BATCH_BYTES,
        }
    }
}

/// The shipped default per-file read ceiling, kept under the batch budget.
///
/// Forty-eight kibibytes sits deliberately below the sixty-four of
/// `DEFAULT_MAX_BATCH_BYTES`: one file must never exhaust the budget its
/// whole batch shares, so the order of the pair is load-bearing. Raise the
/// per-file bound past the batch budget and the guarantee inverts
/// silently — every file stays individually coherent while every batch
/// degrades to its longest file plus budget markers.
const DEFAULT_READ_MAX_BYTES: usize = 49_152;

/// The shipped default batch budget, matching the conversation's ceiling on
/// one tool result.
///
/// One budget serves one result, so a batch can never outspend the single
/// reads it replaces. This is the larger half of the pair with
/// `DEFAULT_READ_MAX_BYTES` above, and the pair's order is what keeps
/// every file of a batch reachable: the largest served file still costs
/// less than the budget, so it cannot spend what the files behind it need.
const DEFAULT_MAX_BATCH_BYTES: usize = 65_536;

impl ReadWindows {
    /// Build a `ReadTool` over the session's file source under these
    /// windows.
    ///
    /// The one construction path every read-family registration goes
    /// through, so the single-file tool, the batched tool, and any future
    /// reader cannot drift apart on window size. The offset-only default
    /// page matches the line ceiling, keeping successive windows the same
    /// size as a fresh read.
    #[must_use]
    fn session_reader(self, session: &FileSession) -> ReadTool<FileSource> {
        ReadTool::new(FileSource::new(session.clone()))
            .with_max_lines(self.max_lines)
            .with_max_bytes(self.max_bytes)
            .with_default_offset_limit(self.max_lines)
    }
}

/// Build a [`ToolRegistry`] populated with every builtin tool.
///
/// The filesystem family arrives from loopctl, wired through
/// `session`: its working directory, containment policy, and baseline
/// map govern `read`, `Write`, `Edit`, `MultiEdit`, and `FileViewer`
/// alike, and dch's `LintGate` holds the syntax bar on every writing
/// tool — a bar the model can lift per call with the family's
/// `skip_linter` flag. Downstream callers (the runner) invoke this once
/// for the engine registry and again for the dispatch pipeline's core,
/// so the two positions agree by construction. The read family serves
/// its file views under the passed [`ReadWindows`] ceilings. The
/// interaction-only `AskUserQuestion` registers here; a composition
/// with no one to ask (a headless run) builds from
/// [`non_interactive_registry`] instead.
#[must_use]
pub fn builtin_registry(session: &FileSession, windows: ReadWindows) -> ToolRegistry {
    compose_registry(session, windows, true, true)
}

/// Build the builtin registry without the interaction-only tools.
///
/// The non-interactive composition: `AskUserQuestion` is absent —
/// there is no user to ask, so the model is never offered a call that
/// could only fail — while every other builtin registers exactly as
/// [`builtin_registry`] registers it. The engine's advertised tools
/// and the dispatch core built from this registry agree by
/// construction, the same way the full composition's do.
#[must_use]
pub fn non_interactive_registry(session: &FileSession, windows: ReadWindows) -> ToolRegistry {
    compose_registry(session, windows, false, true)
}

/// Build either builtin composition with the todo tool gated.
///
/// The parameterized forms behind [`builtin_registry`] and
/// [`non_interactive_registry`], which are this function at
/// `todos = true`. `todos = false` omits `TodoWrite` — the one
/// registration the `[runner] todos` switch turns off — and changes
/// nothing else, so the interactive and dispatch gates compose
/// independently: whatever the two flags select, both registry legs
/// a runner serves build through this one function and stay
/// identical by construction.
#[must_use]
pub fn builtin_registry_with(
    session: &FileSession,
    windows: ReadWindows,
    todos: bool,
) -> ToolRegistry {
    compose_registry(session, windows, true, todos)
}

/// The non-interactive composition with the todo tool gated.
///
/// [`non_interactive_registry`] at `todos = false` — the headless
/// composition a `[runner] todos = false` config serves. Everything
/// but the todo tool's presence matches [`builtin_registry_with`]
/// with the same `todos` value.
#[must_use]
pub fn non_interactive_registry_with(
    session: &FileSession,
    windows: ReadWindows,
    todos: bool,
) -> ToolRegistry {
    compose_registry(session, windows, false, todos)
}

/// The shared construction every registry composition routes through.
///
/// `ask` gates the one interaction-only registration and `todos` the
/// todo tool; everything else is identical between the compositions,
/// so each omission is provably the only difference its flag makes.
fn compose_registry(
    session: &FileSession,
    windows: ReadWindows,
    ask: bool,
    todos: bool,
) -> ToolRegistry {
    let lint: Arc<dyn ContentValidator> = Arc::new(LintGate);
    let registry = ToolRegistry::new();
    let reader = windows.session_reader(session);
    registry.register(reader.clone());
    registry.register(ReadFilesTool::new(reader, windows.max_batch_bytes));
    registry.register(BashTool);
    registry.register(JobsTool);
    registry.register(WriteTool::new().with_validator(Arc::clone(&lint)));
    registry.register(EditTool::new().with_validator(Arc::clone(&lint)));
    registry.register(MultiEditTool::new().with_validator(Arc::clone(&lint)));
    registry.register(FileViewerTool);
    registry.register(GlobInput::default());
    registry.register(GrepInput::default());
    registry.register(CodeSearchInput::default());
    registry.register(TreeInput::default());
    if todos {
        registry.register(TodoTool);
    }
    registry.register(WebFetchTool);
    if ask {
        registry.register(AskTool);
    }
    registry.register(LspTool);
    registry.register(SubmitTool);
    registry
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builtin_registry_composition_is_deterministic() {
        // The runner hands one registry to the engine and builds the dispatch
        // pipeline's core from a second construction of this function; both
        // positions must expose the identical tool set and schemas, so two
        // constructions must agree exactly.
        let session = FileSession::new(std::path::PathBuf::from("."));
        let first = builtin_registry(&session, ReadWindows::default());
        let second = builtin_registry(&session, ReadWindows::default());

        let first_schemas: Vec<_> = first
            .all_tools()
            .into_iter()
            .map(|tool| serde_json::to_string(&tool.schema()).expect("schema serializes"))
            .collect();
        let second_schemas: Vec<_> = second
            .all_tools()
            .into_iter()
            .map(|tool| serde_json::to_string(&tool.schema()).expect("schema serializes"))
            .collect();
        assert_eq!(
            first_schemas, second_schemas,
            "registries must agree in order"
        );
        assert!(!first_schemas.is_empty(), "registry must not be empty");
    }

    #[test]
    fn non_interactive_registry_omits_only_the_ask_tool() {
        // The headless composition: every builtin still registers, the
        // one interaction-only tool does not — and the omission is the
        // only difference between the two compositions.
        let session = FileSession::new(std::path::PathBuf::from("."));
        let full: Vec<String> = builtin_registry(&session, ReadWindows::default())
            .all_tools()
            .into_iter()
            .map(|tool| tool.name().to_string())
            .collect();
        let bare: Vec<String> = non_interactive_registry(&session, ReadWindows::default())
            .all_tools()
            .into_iter()
            .map(|tool| tool.name().to_string())
            .collect();
        assert!(
            full.iter().any(|name| name == "AskUserQuestion"),
            "the full composition offers the ask tool"
        );
        assert!(
            !bare.contains(&"AskUserQuestion".to_string()),
            "the non-interactive composition omits it"
        );
        let mut expected = full;
        expected.retain(|name| name != "AskUserQuestion");
        assert_eq!(bare, expected, "nothing else is omitted");
    }

    #[test]
    fn todos_false_omits_only_the_todo_tool() {
        // The `[runner] todos = false` composition: the todo tool drops
        // out of both compositions and nothing else moves — the gate is
        // the one difference its flag makes, in either interactive mode.
        let session = FileSession::new(std::path::PathBuf::from("."));
        for (label, with, without) in [
            (
                "interactive",
                builtin_registry(&session, ReadWindows::default()),
                builtin_registry_with(&session, ReadWindows::default(), false),
            ),
            (
                "headless",
                non_interactive_registry(&session, ReadWindows::default()),
                non_interactive_registry_with(&session, ReadWindows::default(), false),
            ),
        ] {
            let names = |registry: &ToolRegistry| {
                registry
                    .all_tools()
                    .into_iter()
                    .map(|tool| tool.name().to_string())
                    .collect::<Vec<_>>()
            };
            let (on, off) = (names(&with), names(&without));
            assert!(
                on.contains(&"TodoWrite".to_string()),
                "{label}: the todos-on composition offers the todo tool"
            );
            let mut expected = on;
            expected.retain(|name| name != "TodoWrite");
            assert_eq!(
                off, expected,
                "{label}: todos = false omits the todo tool and nothing else"
            );
        }
    }
}
