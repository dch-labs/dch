//! CLI argument parsing for the `dch` binary.
//!
//! [`Args`] is the parsed input — flags and values only. It does not load
//! configuration, open sessions, or choose a run mode; those consume the
//! parsed struct downstream.

use std::path::PathBuf;

use clap::Parser;

/// How much of the session listing to show.
///
/// The `--list-sessions` flag's optional value: absent means the
/// recent default, a number widens the window, `all` removes it —
/// one type so the flag's parsing, the listing's cap, and the
/// truncated-table footer all agree on what was asked for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ListCount {
    /// The most recent N sessions.
    ///
    /// The newest-first listing keeps its head — the sessions a
    /// user is most likely reaching for — and reports how many
    /// older ones stayed hidden.
    Count(usize),

    /// Every saved session.
    ///
    /// No cap and no footer: the table runs as long as the history
    /// does.
    All,
}

/// Parse a `--list-sessions` value: a positive count or `all`.
///
/// # Errors
///
/// Refuses anything that is neither a positive whole number nor
/// `all` (case-insensitive) — clap surfaces the message as the
/// flag's usage error.
fn parse_list_count(value: &str) -> Result<ListCount, String> {
    if value.eq_ignore_ascii_case("all") {
        return Ok(ListCount::All);
    }
    match value.parse::<usize>() {
        Ok(count) if count > 0 => Ok(ListCount::Count(count)),
        _ => Err(format!("expected a positive count or 'all', got '{value}'")),
    }
}

/// Which recorded session a telemetry verb names.
///
/// An adopted session by its id, or one still staged under `pending/` by the
/// name the listing prints for it — `<pid>-<started-ms>`, with the `.<n>` the
/// sink adds for a process's later staging. Until a run names a session its
/// id does not exist, so the verbs take either.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionRef {
    /// An adopted session, by its id.
    ///
    /// A `run.start` named it; its directory is the id.
    Session(uuid::Uuid),

    /// A session staged under `pending/`, by its staging directory's name.
    ///
    /// No run has named it yet; the name is the listing's.
    Pending(String),
}

/// Parse a `--telemetry-show` or `--telemetry-tail` value: a session id or a
/// pending instance's name.
///
/// # Errors
///
/// Refuses anything that is neither a uuid nor `<digits>-<digits>` with an
/// optional `.<digits>` — clap surfaces the message as the flag's usage
/// error, before any file is read.
fn parse_session_ref(value: &str) -> Result<SessionRef, String> {
    if let Ok(id) = value.parse::<uuid::Uuid>() {
        return Ok(SessionRef::Session(id));
    }
    if is_instance_name(value) {
        return Ok(SessionRef::Pending(value.to_owned()));
    }
    Err(format!(
        "expected a session id or a pending instance name (<pid>-<started-ms>), got '{value}'"
    ))
}

/// Whether `text` spells a staging directory's name: `<pid>-<started-ms>`,
/// optionally with the sink's `.<n>` for a later staging of the process.
///
/// Digits only, one dash, and the sink's `.<n>` allowed after the started time.
fn is_instance_name(text: &str) -> bool {
    let Some((pid, rest)) = text.split_once('-') else {
        return false;
    };
    let digits = |part: &str| !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit());
    if !digits(pid) {
        return false;
    }
    match rest.split_once('.') {
        None => digits(rest),
        Some((started, counter)) => digits(started) && digits(counter) && !counter.contains('.'),
    }
}

#[derive(Debug, Clone, Parser)]
#[command(
    name = "dch",
    version,
    about = "A terminal-based agentic coding assistant built on loopctl",
    long_about = None
)]
/// dch — a terminal-based agentic coding assistant built on loopctl.
///
/// A task argument (`dch "fix the bug"`), a piped stdin
/// (`echo "fix the bug" | dch`), or both selects the single-run
/// non-interactive mode — with both, the pipe is the context and the
/// task the instruction, delivered as one labeled prompt; with
/// neither, launches the interactive TUI. `--resume`/
/// `--list-sessions` manage sessions. Run-mode selection happens in
/// `main`, not here; this struct is only the parsed input.
pub struct Args {
    /// The task for a single non-interactive run.
    ///
    /// A non-empty value is the instruction the run answers; when
    /// stdin is piped, its output is delivered with it as context —
    /// piped body first, task last — so `ip a | dch "what is my ip"`
    /// reaches the agent whole. An empty value defers to stdin alone,
    /// exactly like omitting the argument with stdin piped. Composes
    /// with `--resume` — a task plus a session id continues that
    /// session headless.
    #[arg(
        value_name = "TASK",
        conflicts_with_all = ["list_sessions"],
        help_heading = "Mode"
    )]
    pub task: Option<String>,

    /// Resume a previously saved session by id.
    ///
    /// The id is validated here — a malformed value is a parse error rather
    /// than a later load failure. Long-only: a 36-character id has no useful
    /// short form. Combines with a task argument, a piped stdin, or both
    /// (context and instruction) to resume headless, and with neither to
    /// resume in the TUI.
    #[arg(
        long,
        value_name = "SESSION_ID",
        value_parser = clap::value_parser!(uuid::Uuid),
        conflicts_with_all = ["list_sessions"],
        help_heading = "Sessions"
    )]
    pub resume: Option<uuid::Uuid>,

    /// Print known sessions and exit.
    ///
    /// Newest first, limited by default to the ten most recent —
    /// enough to find what was just closed without paging past a
    /// long history. A value widens it: a count
    /// (`--list-sessions 30`) or `all` for everything.
    #[arg(
        long,
        value_name = "COUNT|all",
        value_parser = parse_list_count,
        num_args = 0..=1,
        default_missing_value = "10",
        help_heading = "Sessions"
    )]
    pub list_sessions: Option<ListCount>,

    /// Continue the most recently saved session.
    ///
    /// Resolves to whatever session was saved last, sparing the
    /// `--list-sessions` and `--resume <id>` round trip. Composes
    /// like `--resume`: with a task argument, a piped stdin, or both
    /// it continues headless, with neither in the TUI. No saved
    /// session exists means a fresh start with a note.
    #[arg(
        long = "continue",
        action = clap::ArgAction::SetTrue,
        help_heading = "Sessions",
        conflicts_with_all = ["resume", "list_sessions"]
    )]
    pub continue_session: Option<bool>,

    /// Override the configured theme.
    ///
    /// The override is applied when configuration is consumed, not here; an
    /// unknown name is the display layer's concern.
    #[arg(long, value_name = "NAME", help_heading = "Display")]
    pub theme: Option<String>,

    /// Use a configured model instead of the default one.
    ///
    /// With `[[models]]` entries in the config this *selects*: the matching
    /// entry brings its own base URL, provider type, credential, and limits,
    /// and a name matching none of them is a startup error listing the
    /// configured models. A name of only whitespace is refused the same
    /// way — it names nothing, and silently running the default entry
    /// would leave the user believing a named profile served the run.
    /// With no entries the name simply replaces
    /// `[api] model`, keeping the configured endpoint and credentials — and
    /// nothing is validated here, so an unknown model surfaces at the first
    /// API call.
    #[arg(long, short = 'm', value_name = "MODEL", help_heading = "Display")]
    pub model: Option<String>,

    /// Config-facing switches, flattened into [`Args`].
    ///
    /// The flags a run can layer over the loaded config file — an
    /// alternate path, a contained-paths opt-out — grouped so the
    /// top-level struct stays a small bag of mode flags while each
    /// switch keeps its own help heading and docs.
    #[command(flatten)]
    pub config: ConfigArgs,

    /// Raise verbosity one step per occurrence.
    ///
    /// How verbosity combines with `--quiet` is resolved when configuration
    /// is applied, not here.
    #[arg(short = 'v', long, action = clap::ArgAction::Count, help_heading = "Output")]
    pub verbose: u8,

    /// Decrease verbosity.
    ///
    /// Like `--verbose`, the combination is resolved when configuration is
    /// applied, not here.
    #[arg(short = 'q', long, help_heading = "Output")]
    pub quiet: bool,

    /// Write a JSON completion status to this path when a headless run
    /// finishes.
    ///
    /// Ignored outside headless mode. The path is kept exactly as given and
    /// is created on exit, so a not-yet-existing path is not an error here.
    #[arg(
        long,
        value_name = "PATH",
        value_parser = clap::value_parser!(PathBuf),
        help_heading = "Mode"
    )]
    pub done_file: Option<PathBuf>,

    /// Override the configured permission mode for this run.
    ///
    /// Sets how the permission gate treats side-effecting tools:
    /// `auto` runs everything without confirmation, `read-only` allows
    /// read-only tools and blocks the rest, and `interactive` asks
    /// before each uncovered side-effecting call. The TUI asks through
    /// an approval overlay; a headless run denies whatever it cannot
    /// ask about. The retired `plan` and `accept-edits` spellings still
    /// parse, migrated with a warning (`plan` becomes `read-only`,
    /// `accept-edits` becomes `interactive`). Overrides
    /// `[runner] permission_mode`; without the flag the configured
    /// value (default `auto`) stands.
    #[arg(
        long,
        value_name = "MODE",
        value_parser = parse_permission_mode,
        help_heading = "Mode"
    )]
    pub permission_mode: Option<CliPermissionMode>,

    /// Select a `[permissions.presets.<name>]` bundle for this run.
    ///
    /// Overrides the config's own selection. The preset's rules join the
    /// config layer, evaluated ahead of remembered approvals.
    #[arg(long, value_name = "NAME")]
    pub permissions_preset: Option<String>,

    /// Record this run with the flight recorder at `DETAIL`, into a file.
    ///
    /// Alone, `--telemetry` means `full`: the run's story — its turns, the
    /// model's responses, the tool calls with their input and results under
    /// the captured classes — with the engine's spans and the admitted
    /// `debug` events relayed into the same file, written as JSONL under the
    /// telemetry directory. `--telemetry=lifecycle`,
    /// `=full` or `=trace` names a level; `off` is refused, as the flag
    /// exists to record. It overrides `[telemetry] detail` and, when
    /// the configuration lists no sink, guarantees a file sink. Read a
    /// session back with `--telemetry-show`, follow one with
    /// `--telemetry-tail`.
    #[arg(
        long,
        value_name = "DETAIL",
        num_args = 0..=1,
        require_equals = true,
        default_missing_value = "full",
        value_parser = parse_telemetry_detail,
        help_heading = "Telemetry"
    )]
    pub telemetry: Option<dch_config::DetailConfig>,

    /// List the recorded telemetry sessions and exit.
    ///
    /// Newest first, one line each — the id, when it was opened, its mode
    /// and its record count — limited by default to the ten most recent; a
    /// value widens it: a count (`--telemetry-list 30`) or `all` for every
    /// one. The sessions still staged under `pending/` follow, marked
    /// `pending`. An empty root is the answer "nothing", exit 0.
    #[arg(
        long,
        value_name = "COUNT|all",
        value_parser = parse_list_count,
        num_args = 0..=1,
        default_missing_value = "10",
        help_heading = "Telemetry",
        conflicts_with_all = ["telemetry_show", "telemetry_tail", "list_sessions", "resume", "task", "continue_session"]
    )]
    pub telemetry_list: Option<ListCount>,

    /// Print one recorded session's timeline and totals, and exit.
    ///
    /// The session by its id, or by the `pending` name the listing prints
    /// for one no run has adopted yet. One line per record — its offset,
    /// kind, turn and the numbers the kind carries — and never content:
    /// `--telemetry-full` adds each record's `data` as JSON under its line.
    /// `--telemetry-kind` narrows the timeline; the totals always cover the
    /// whole session. Read the file back with `--telemetry-show`.
    #[arg(
        long,
        value_name = "SESSION",
        value_parser = parse_session_ref,
        help_heading = "Telemetry",
        conflicts_with_all = ["telemetry_tail", "telemetry_list", "list_sessions", "resume", "task", "continue_session"]
    )]
    pub telemetry_show: Option<SessionRef>,

    /// Follow one recorded session as it is written, until it closes or
    /// Ctrl+C.
    ///
    /// The timeline as it stands, then each new record as its line
    /// completes, every 200 ms; it ends on the session's close or on
    /// Ctrl+C, exit 0 either way. A `pending` session is followed through
    /// its adoption into the session a run names, and `adopted as <id>`
    /// says which.
    #[arg(
        long,
        value_name = "SESSION",
        value_parser = parse_session_ref,
        help_heading = "Telemetry",
        conflicts_with_all = ["telemetry_show", "telemetry_list", "list_sessions", "resume", "task", "continue_session"]
    )]
    pub telemetry_tail: Option<SessionRef>,

    /// Show only these kinds in a telemetry timeline; repeatable.
    ///
    /// Each value is a record kind as the catalog spells it (`tool.call`,
    /// `run.end`); the timeline shows the named kinds alone, and the totals
    /// still cover the whole session.
    #[arg(
        long,
        value_name = "KIND",
        action = clap::ArgAction::Append,
        help_heading = "Telemetry"
    )]
    pub telemetry_kind: Vec<String>,

    /// Print each shown record's `data` as JSON under its line.
    ///
    /// What the file holds, and nothing more: each record's `data` as the
    /// recorder wrote it — scrubbed and capped before the file saw it, unless
    /// `--no-redact` is in force, under which only `session.config` is
    /// scrubbed.
    #[arg(long, help_heading = "Telemetry")]
    pub telemetry_full: bool,

    /// The telemetry root to read, when the file sink was not the default
    /// one.
    ///
    /// Default: the `telemetry` directory under the configuration directory.
    /// A `[[telemetry.sinks]]` entry whose `dir` names another root is the
    /// operator's to name here.
    #[arg(long, value_name = "PATH", help_heading = "Telemetry")]
    pub telemetry_dir: Option<PathBuf>,
}

/// Parse one `--telemetry` spelling onto [`dch_config::DetailConfig`].
///
/// The configuration's own spellings, less `off`: the flag exists to
/// record, and a spelling that records nothing would be a typo that
/// costs the run its telemetry in silence.
///
/// # Errors
///
/// `off`, and any spelling the configuration's own detail does not
/// know; the message names what was written.
fn parse_telemetry_detail(text: &str) -> Result<dch_config::DetailConfig, String> {
    if text == "off" {
        return Err("off is not a recording level; one of lifecycle, full, trace".to_string());
    }
    text.parse()
        .map_err(|_| format!("unknown detail level {text:?}"))
}

/// Parse one `--permission-mode` spelling onto [`CliPermissionMode`],
/// migrating the retired ones.
///
/// The current spellings are `auto`, `read-only`, and `interactive`.
/// The retired spellings still parse — `plan` maps to `read-only`
/// (same behavior, new name) and `accept-edits` maps to
/// `interactive` (edits now prompt unless a rule allows them) — each
/// with a warning naming the migration, so a stale script announces
/// its update instead of silently changing meaning.
///
/// # Errors
///
/// Returns the clap-shaped message naming the valid spellings for a
/// value none of them matches.
fn parse_permission_mode(spelling: &str) -> Result<CliPermissionMode, String> {
    let (mode, migrated) = match spelling {
        "auto" => (CliPermissionMode::Auto, false),
        "read-only" | "read_only" => (CliPermissionMode::ReadOnly, false),
        "interactive" => (CliPermissionMode::Interactive, false),
        "plan" => (CliPermissionMode::ReadOnly, true),
        "accept-edits" | "accept_edits" => (CliPermissionMode::Interactive, true),
        other => {
            return Err(format!(
                "invalid value '{other}' for '--permission-mode <MODE>'\n  \
                 [possible values: auto, read-only, interactive]"
            ));
        }
    };
    if migrated {
        crate::signals::report(&format!(
            "dch: --permission-mode = {spelling:?} is retired and was applied as \
             {mode:?} — update the spelling"
        ));
    }
    Ok(mode)
}

/// The `--permission-mode` value set, mapped onto the config mode.
///
/// A CLI-side enum so clap stays out of `dch-config`; the [`From`]
/// impl below maps each variant onto the matching
/// [`dch_config::PermissionMode`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CliPermissionMode {
    /// Run every side-effecting action without confirmation.
    ///
    /// The default posture when nothing overrides it: reads, edits,
    /// shell, network, and unknown tools all execute as asked.
    Auto,

    /// Allow read-only tools; block every other category.
    ///
    /// The explore-only mode — writes, shell, network, meta, and
    /// unknown tools come back to the model as denials naming this
    /// mode, so it plans instead of acting.
    ReadOnly,

    /// Ask before every uncovered side-effecting call.
    ///
    /// Reads run free; the user's answers record into the two
    /// remembered lists (always allow, always deny), so each kind of
    /// work is decided once.
    Interactive,
}

impl From<CliPermissionMode> for dch_config::PermissionMode {
    fn from(mode: CliPermissionMode) -> Self {
        match mode {
            CliPermissionMode::Auto => Self::Auto,
            CliPermissionMode::ReadOnly => Self::ReadOnly,
            CliPermissionMode::Interactive => Self::Interactive,
        }
    }
}

/// The config-facing switches, flattened into [`Args`].
///
/// One group so the top-level struct stays a small bag of mode flags; the
/// individual flags keep their own help headings and docs.
#[derive(Debug, Clone, Parser)]
pub struct ConfigArgs {
    /// Path to an alternate config file.
    ///
    /// Overrides the default `~/.dch` lookup. Points at a file, not a
    /// directory, and is kept exactly as given — relative paths resolve
    /// against the process's current directory when the file is loaded.
    #[arg(
        long = "config",
        value_name = "PATH",
        value_parser = clap::value_parser!(PathBuf),
        help_heading = "Config"
    )]
    pub config_path: Option<PathBuf>,

    /// Override the configured thinking budget for this run.
    ///
    /// One of `none`, `minimal`, `low`, `medium`, `high`, `xhigh`, or
    /// `max`, riding the provider's native effort parameter — the
    /// OpenAI `reasoning_effort` label verbatim, the Anthropic
    /// `budget_tokens` ladder. `none` is the explicit off; overriding
    /// with it beats a configured default the same as any level.
    /// Overrides `[api] reasoning_effort`; without the flag the
    /// configured value (default unset, provider defaults) stands.
    #[arg(
        long,
        value_name = "LEVEL",
        value_parser = ["none", "minimal", "low", "medium", "high", "xhigh", "max"],
        help_heading = "Config"
    )]
    pub reasoning_effort: Option<String>,

    /// Let file tools reach paths outside the working directory for this
    /// run.
    ///
    /// Forces `[runner] unsafe_paths` on, overriding a `false` (or absent)
    /// config value; the flag cannot revoke a config-level opt-out. File
    /// tools can then read, write, and scan system paths (`/etc/nginx`,
    /// `/home/you/.ssh`, `/var/log`); paths are used verbatim and `~` is
    /// not expanded — use it when the task reaches outside the project
    /// directory. The default keeps every file tool confined to the working
    /// directory.
    #[arg(long, help_heading = "Config")]
    pub unsafe_paths: bool,

    /// Load a skill before the task runs; repeatable.
    ///
    /// Each name is one `/skills` lists: its instructions are rendered the way
    /// the `Skill` tool renders them and placed before the task text in the
    /// first turn — ahead of the first task submitted in an interactive
    /// session, exactly as in a headless run — so the model starts with the
    /// procedure in context. A name the session does not have, or one the
    /// user may not invoke, ends the launch on the configuration error with
    /// the available names listed — never a session that silently proceeds
    /// without the skill.
    #[arg(
        long = "skill",
        value_name = "NAME",
        help_heading = "Config",
        help = "Load a skill before the task runs; repeatable. The name is the one /skills lists"
    )]
    pub skill: Vec<String>,

    /// Disable secrets redaction for this run.
    ///
    /// Overrides a `true` (or absent) config value: tool output and tool
    /// input summaries keep any credentials the redacting pass would mask,
    /// on screen, in the saved session file, and in the telemetry records,
    /// whose scrubbing follows the same setting — except `session.config`,
    /// whose copy of the configuration is always scrubbed: a value under a
    /// secret-naming key a fingerprint, a secret-shaped string masked, so a
    /// credential belongs under a secret-naming key. The flag cannot turn
    /// redaction back on when the config disables it — re-enable there.
    #[arg(long, help_heading = "Config")]
    pub no_redact: bool,
}

/// Parse the process's command-line arguments into [`Args`].
///
/// Thin wrapper over [`Args::parse`]. On parse failure clap prints a
/// formatted error to stderr and exits non-zero; on `--help`/`--version` it
/// prints and exits 0.
#[must_use]
pub fn parse_args() -> Args {
    Args::parse()
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::CommandFactory as _;
    use clap::error::ErrorKind;

    fn parse(args: &[&str]) -> Result<Args, clap::Error> {
        Args::try_parse_from(std::iter::once("dch").chain(args.iter().copied()))
    }

    #[test]
    fn skill_flag_parses_repeatedly() {
        let args = parse(&["--skill", "pdf", "--skill", "xlsx", "hi"]).expect("parses");
        assert_eq!(args.config.skill, vec!["pdf".to_owned(), "xlsx".to_owned()]);
        let bare = parse(&["hi"]).expect("parses");
        assert!(bare.config.skill.is_empty(), "no flag, no skills");
    }

    #[test]
    fn bare_invocation_yields_all_defaults() {
        let args = parse(&[]).unwrap();
        assert_eq!(args.task, None);
        assert_eq!(args.resume, None);
        assert_eq!(args.list_sessions, None);
        assert_eq!(args.theme, None);
        assert_eq!(args.model, None);
        assert_eq!(args.config.config_path, None);
        assert!(!args.config.unsafe_paths);
        assert_eq!(args.verbose, 0);
        assert!(!args.quiet);
        assert_eq!(args.done_file, None);
        assert_eq!(args.telemetry, None, "and no telemetry unless asked");
    }

    #[test]
    fn the_telemetry_flag_names_a_level_and_refuses_off() {
        // Alone the flag means `full`; a level is named with `=`; `off`
        // and an unknown word are refused by name, since a spelling that
        // records nothing would cost the run its telemetry in silence.
        assert_eq!(
            parse(&["--telemetry"]).unwrap().telemetry,
            Some(dch_config::DetailConfig::Full),
            "the bare flag records at full"
        );
        assert_eq!(
            parse(&["--telemetry=trace"]).unwrap().telemetry,
            Some(dch_config::DetailConfig::Trace),
            "a detail word is taken as spelled"
        );
        assert_eq!(
            parse(&["--telemetry=lifecycle"]).unwrap().telemetry,
            Some(dch_config::DetailConfig::Lifecycle),
            "and lifecycle is one of the words"
        );
        let off = parse(&["--telemetry=off"]).unwrap_err();
        assert!(
            off.to_string().contains("off is not a recording level"),
            "the error names the refused word: {off}"
        );
        let junk = parse(&["--telemetry=everything"]).unwrap_err();
        assert!(
            junk.to_string().contains("everything"),
            "and the unknown one: {junk}"
        );
    }

    #[test]
    fn task_argument_captures_the_inline_task() {
        let args = parse(&["fix the bug"]).unwrap();
        assert_eq!(args.task, Some("fix the bug".to_string()));
    }

    #[test]
    fn an_empty_task_argument_parses_and_defers_to_stdin() {
        // The prompt resolver treats `Some("")` as "read the task from
        // stdin", so the parser must hand an empty positional through
        // verbatim rather than normalizing it to absence.
        let args = parse(&[""]).unwrap();
        assert_eq!(args.task, Some(String::new()));
    }

    #[test]
    fn the_task_argument_conflicts_with_the_listing_verb() {
        let err = parse(&["t", "--list-sessions"]).unwrap_err();
        assert_eq!(
            err.kind(),
            ErrorKind::ArgumentConflict,
            "a task cannot combine with the listing verb: {err}"
        );
    }

    #[test]
    fn continue_parses_and_conflicts_with_resume() {
        let args = parse(&["--continue"]).unwrap();
        assert!(args.continue_session.is_some());
        assert_eq!(args.resume, None);

        assert!(
            parse(&[
                "--continue",
                "--resume",
                "05ce48c6-34cd-4d03-b68c-e5d54cc6f62c"
            ])
            .is_err(),
            "--continue and --resume are mutually exclusive"
        );
    }

    #[test]
    fn the_task_argument_composes_with_resume() {
        let id = uuid::Uuid::new_v4();
        let args = parse(&["fix the tests", "--resume", &id.to_string()]).unwrap();
        assert_eq!(args.task, Some("fix the tests".to_string()));
        assert_eq!(args.resume, Some(id));
    }

    #[test]
    fn resume_conflicts_with_the_listing_verb() {
        let id = uuid::Uuid::new_v4();
        let err = parse(&["--resume", &id.to_string(), "--list-sessions"]).unwrap_err();
        assert_eq!(
            err.kind(),
            ErrorKind::ArgumentConflict,
            "resuming and listing cannot combine: {err}"
        );
    }

    #[test]
    fn resume_parses_a_valid_uuid() {
        let id = uuid::Uuid::new_v4();
        let args = parse(&["--resume", &id.to_string()]).unwrap();
        assert_eq!(args.resume, Some(id));
    }

    #[test]
    fn list_sessions_flag_parses() {
        let args = parse(&["--list-sessions"]).unwrap();
        assert_eq!(args.list_sessions, Some(ListCount::Count(10)));
        let args = parse(&["--list-sessions", "3"]).unwrap();
        assert_eq!(args.list_sessions, Some(ListCount::Count(3)));
        let args = parse(&["--list-sessions", "all"]).unwrap();
        assert_eq!(args.list_sessions, Some(ListCount::All));
        assert!(
            parse(&["--list-sessions", "0"]).is_err(),
            "zero is not a count"
        );
        assert!(
            parse(&["--list-sessions", "many"]).is_err(),
            "junk is refused"
        );
    }

    #[test]
    fn theme_override_parses() {
        let args = parse(&["--theme", "dracula"]).unwrap();
        assert_eq!(args.theme, Some("dracula".to_string()));
    }

    #[test]
    fn every_long_flag_is_documented_in_the_readme() {
        let readme =
            std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/../../README.md"))
                .expect("README.md is readable");
        let mut flags = Vec::new();
        for arg in Args::command().get_arguments() {
            if let Some(long) = arg.get_long()
                && !matches!(long, "help" | "version")
            {
                flags.push(format!("--{long}"));
            }
        }
        assert!(!flags.is_empty(), "the sweep must cover the flag surface");
        for flag in &flags {
            assert!(
                readme.contains(flag.as_str()),
                "README.md must document the `{flag}` flag"
            );
        }
    }

    #[test]
    fn a_session_reference_parses_a_uuid_or_a_pending_name() {
        let id = "98276523-dbf9-4f9a-be98-4a8e9b8b75c0";
        assert_eq!(
            parse(&["--telemetry-show", id]).unwrap().telemetry_show,
            Some(SessionRef::Session(id.parse().unwrap())),
            "a uuid is an adopted session"
        );
        for pending in ["90904-1764294612345", "90904-1764294612345.2"] {
            assert_eq!(
                parse(&["--telemetry-tail", pending])
                    .unwrap()
                    .telemetry_tail,
                Some(SessionRef::Pending(pending.to_owned())),
                "a staging directory's name, {pending}, is a pending session"
            );
        }
        for junk in [
            "90904",
            "90904-abc",
            "90904-1764294612345.",
            "90904-1764294612345.2.3",
            "90904-1764294612345-7",
        ] {
            let error = parse(&["--telemetry-show", junk]).unwrap_err();
            assert_eq!(
                error.kind(),
                clap::error::ErrorKind::ValueValidation,
                "{junk} is neither a session id nor a pending name"
            );
        }
        // A value with a leading dash never reaches the parser: clap's own
        // unknown-argument error, still a usage error, still exit 2.
        let error = parse(&["--telemetry-show", "-1764294612345"]).unwrap_err();
        assert_eq!(
            error.kind(),
            clap::error::ErrorKind::UnknownArgument,
            "a leading dash is clap's unknown argument, never a reference"
        );
    }

    #[test]
    fn two_verbs_together_are_a_usage_error() {
        let id = "98276523-dbf9-4f9a-be98-4a8e9b8b75c0";
        let pairs: [&[&str]; 9] = [
            &["--telemetry-show", id, "--telemetry-tail", id],
            &["--telemetry-list", "--telemetry-show", id],
            &["--telemetry-tail", id, "--telemetry-list", "3"],
            &["say hi", "--telemetry-show", id],
            &["--resume", id, "--telemetry-list"],
            &["--list-sessions", "--telemetry-tail", id],
            &["--continue", "--telemetry-list"],
            &["--continue", "--telemetry-show", id],
            &["--continue", "--telemetry-tail", id],
        ];
        for pair in pairs {
            let error = parse(pair).unwrap_err();
            assert_eq!(
                error.kind(),
                clap::error::ErrorKind::ArgumentConflict,
                "{pair:?} is clap's conflict, before any path is touched"
            );
        }
        // The listing's shape is `--list-sessions`': absent count means ten.
        assert_eq!(
            parse(&["--telemetry-list"]).unwrap().telemetry_list,
            Some(ListCount::Count(10)),
            "alone, the listing means the ten most recent"
        );
        assert_eq!(
            parse(&["--telemetry-list", "3"]).unwrap().telemetry_list,
            Some(ListCount::Count(3)),
            "a count widens the window"
        );
        assert_eq!(
            parse(&["--telemetry-list", "all"]).unwrap().telemetry_list,
            Some(ListCount::All),
            "`all` removes the cap"
        );
        // The modifiers stand beside a verb and default to nothing.
        let args = parse(&[
            "--telemetry-show",
            id,
            "--telemetry-kind",
            "tool.call",
            "--telemetry-kind",
            "run.end",
            "--telemetry-full",
            "--telemetry-dir",
            "/tmp/elsewhere",
        ])
        .unwrap();
        assert_eq!(args.telemetry_kind, ["tool.call", "run.end"], "appendable");
        assert!(args.telemetry_full, "the flag was given");
        assert_eq!(
            args.telemetry_dir,
            Some(PathBuf::from("/tmp/elsewhere")),
            "the root is taken as given"
        );
        let plain = parse(&[]).unwrap();
        assert!(
            plain.telemetry_kind.is_empty() && !plain.telemetry_full,
            "no kind filter and no full output unless asked for"
        );
        assert_eq!(
            plain.telemetry_dir, None,
            "the default root without the flag"
        );
        assert_eq!(plain.telemetry_list, None, "no verb unless asked");
        assert_eq!(plain.telemetry_show, None, "no show unless asked");
        assert_eq!(plain.telemetry_tail, None, "no tail unless asked");
    }

    #[test]
    fn reasoning_effort_flag_parses_each_level_and_refuses_junk() {
        for level in ["none", "minimal", "low", "medium", "high", "xhigh", "max"] {
            let args = parse(&["--reasoning-effort", level]).unwrap();
            assert_eq!(args.config.reasoning_effort.as_deref(), Some(level));
        }
        assert!(
            parse(&["--reasoning-effort", "turbo"]).is_err(),
            "an unknown level is refused at the CLI, not at construction"
        );
    }

    #[test]
    fn model_parses_via_both_spellings() {
        let long = parse(&["--model", "gpt-4o"]).unwrap();
        let short = parse(&["-m", "gpt-4o"]).unwrap();
        assert_eq!(long.model, Some("gpt-4o".to_string()));
        assert_eq!(short.model, Some("gpt-4o".to_string()));
    }

    #[test]
    fn config_path_is_kept_relative_and_uncanonicalized() {
        let args = parse(&["--config", "./x.toml"]).unwrap();
        assert_eq!(args.config.config_path, Some(PathBuf::from("./x.toml")));
    }

    #[test]
    fn unsafe_paths_flag_parses_and_defaults_absent() {
        assert!(!parse(&[]).unwrap().config.unsafe_paths);
        assert!(parse(&["--unsafe-paths"]).unwrap().config.unsafe_paths);
    }

    #[test]
    fn no_redact_flag_parses_and_defaults_absent() {
        assert!(!parse(&[]).unwrap().config.no_redact);
        assert!(parse(&["--no-redact"]).unwrap().config.no_redact);
    }

    #[test]
    fn verbose_parses_via_both_spellings_and_counts() {
        assert_eq!(parse(&["--verbose"]).unwrap().verbose, 1);
        assert_eq!(parse(&["-v"]).unwrap().verbose, 1);
        assert_eq!(
            parse(&["-vv"]).unwrap().verbose,
            2,
            "a repeated flag steps a level"
        );
        assert_eq!(
            parse(&["-v", "--verbose"]).unwrap().verbose,
            2,
            "spellings mix"
        );
    }

    #[test]
    fn quiet_parses_via_both_spellings() {
        assert!(parse(&["--quiet"]).unwrap().quiet);
        assert!(parse(&["-q"]).unwrap().quiet);
    }

    #[test]
    fn done_file_parses() {
        let args = parse(&["--done-file", "out.json"]).unwrap();
        assert_eq!(args.done_file, Some(PathBuf::from("out.json")));
    }

    #[test]
    fn flags_compose_in_any_order() {
        let args = parse(&["--model", "m", "t", "-v", "--done-file", "d"]).unwrap();
        assert_eq!(args.model, Some("m".to_string()));
        assert_eq!(args.task, Some("t".to_string()));
        assert_eq!(args.verbose, 1);
        assert_eq!(args.done_file, Some(PathBuf::from("d")));
    }

    #[test]
    fn resume_rejects_a_malformed_uuid() {
        let err = parse(&["--resume", "not-a-uuid"]).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::ValueValidation);
        assert!(
            err.render().to_string().contains("not-a-uuid"),
            "the error must name the bad value: {err}"
        );
    }

    #[test]
    fn unknown_flag_is_rejected() {
        let err = parse(&["--bogus"]).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::UnknownArgument);
    }

    #[test]
    fn model_without_a_value_is_rejected() {
        let err = parse(&["--model"]).unwrap_err();
        assert!(
            err.render().to_string().contains("value is required"),
            "a missing value must be a loud error: {err}"
        );
    }

    #[test]
    fn theme_without_a_value_is_rejected() {
        let err = parse(&["--theme"]).unwrap_err();
        assert!(
            err.render().to_string().contains("value is required"),
            "{err}"
        );
    }

    #[test]
    fn help_lists_every_flag_and_the_version_line() {
        let err = parse(&["--help"]).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::DisplayHelp);
        let help = err.render().to_string();
        for flag in [
            "TASK",
            "--resume",
            "--list-sessions",
            "--theme",
            "--model",
            "--config",
            "--unsafe-paths",
            "--verbose",
            "--quiet",
            "--done-file",
            "--permission-mode",
            "--version",
        ] {
            assert!(help.contains(flag), "help must mention {flag}:\n{help}");
        }
    }

    #[test]
    fn help_teaches_the_live_mode_spellings_not_the_retired_postures() {
        let err = parse(&["--help"]).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::DisplayHelp);
        // clap wraps at its own width, so the assertions run against a
        // whitespace-flattened rendering — a phrase split across lines
        // still matches, a phrase that is gone cannot.
        let help = err
            .render()
            .to_string()
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        for spelling in ["auto", "read-only", "interactive"] {
            assert!(
                help.contains(spelling),
                "help must teach the live spelling {spelling}:\n{help}"
            );
        }
        assert!(
            help.contains("still parse, migrated with a warning"),
            "the retired spellings are taught as a migration aside:\n{help}"
        );
        assert!(
            !help.contains("`plan` allows"),
            "the retired plan posture must not be taught as current:\n{help}"
        );
        assert!(
            !help.contains("additionally auto-applies file edits"),
            "the retired accept-edits posture must not be taught as current:\n{help}"
        );
        assert!(
            !help.contains("every action, reads included"),
            "interactive no longer asks before reads:\n{help}"
        );
    }

    #[test]
    fn version_prints_the_crate_version() {
        let err = parse(&["--version"]).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::DisplayVersion);
        assert!(
            err.render().to_string().contains(env!("CARGO_PKG_VERSION")),
            "version output must carry the crate version: {err}"
        );
    }

    #[test]
    fn permission_mode_parses_the_three_live_values_and_migrates_the_retired_pair() {
        assert_eq!(
            parse(&["--permission-mode", "auto"])
                .unwrap()
                .permission_mode,
            Some(CliPermissionMode::Auto)
        );
        assert_eq!(
            parse(&["--permission-mode", "read-only"])
                .unwrap()
                .permission_mode,
            Some(CliPermissionMode::ReadOnly)
        );
        assert_eq!(
            parse(&["--permission-mode", "interactive"])
                .unwrap()
                .permission_mode,
            Some(CliPermissionMode::Interactive)
        );
        // The retired spellings still parse, mapped to their replacements.
        assert_eq!(
            parse(&["--permission-mode", "plan"])
                .unwrap()
                .permission_mode,
            Some(CliPermissionMode::ReadOnly),
            "plan migrates to read-only"
        );
        assert_eq!(
            parse(&["--permission-mode", "accept-edits"])
                .unwrap()
                .permission_mode,
            Some(CliPermissionMode::Interactive),
            "accept-edits migrates to interactive"
        );
        assert_eq!(parse(&[]).unwrap().permission_mode, None);
    }

    #[test]
    fn permission_mode_rejects_unknown_values() {
        let err = parse(&["--permission-mode", "yolo"]).unwrap_err();
        assert!(
            err.to_string().contains("read-only"),
            "the error must list the valid spellings: {err}"
        );
    }
}
