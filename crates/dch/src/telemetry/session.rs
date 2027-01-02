//! The session envelope's opening records: who ran what, and how the run
//! was configured.
//!
//! Three records, written once per process right after `configure` stands the
//! recorder. `session.open` names the mode, the process, the arguments with
//! the task and the resume id redacted, and the host facts under the `env`
//! gate. `session.config` carries the effective configuration with every
//! secret fingerprinted before the record is offered, and every URL reduced
//! to its scheme and authority. `session.resume` names
//! the session a `--resume` continued, when one did. The run's own records
//! follow them; `session.switch` and `session.close` are the recorder's own.

use dch_telemetry::redact::Redactor;
use dch_telemetry::{Capture, Kind, Parts, Redaction, TelemetryHandle};
use serde_json::{Map, Value, json};
use uuid::Uuid;

use crate::args::Args;
use crate::resume::ResumeOutcome;

/// The mode the process runs in, as `session.open` names it.
///
/// Known to `configure` by which entry point built the instance, and
/// written to the record as its wire spelling.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Mode {
    /// The terminal session.
    ///
    /// The interactive path: prompts answered until the user quits.
    Tui,

    /// One run, one answer, an exit code.
    ///
    /// The scripted path: a task in, the final answer on stdout, the exit
    /// code out.
    Headless,
}

impl Mode {
    /// The wire spelling of the mode.
    ///
    /// The word the record's `mode` field carries.
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Tui => "tui",
            Self::Headless => "headless",
        }
    }
}

/// Write `session.open`: the mode, the process, the redacted arguments and
/// the host facts.
///
/// Written before any `run.start` names a session, so the record stages with
/// the rest and is adopted into the session's file: a reader opening the file
/// sees who ran what before the run's story. In `argv` the task text and the
/// resume id are replaced by markers naming what they stand for — the task
/// text itself only when `prompts` is captured — and the host facts sit
/// under one `env` object only when `env` is. A run that never starts leaves
/// this record in `pending/`, adopted by nothing; the day-old reclamation
/// removes it. Nothing is written on a disabled handle.
pub(crate) fn open(
    handle: &TelemetryHandle,
    mode: Mode,
    args: &Args,
    resumed: Option<Uuid>,
    instance: Option<&str>,
) {
    if !handle.records(Kind::SessionOpen) {
        return;
    }
    let policy = handle.policy();
    let mut data = identity(mode, resumed);
    // The staging instance the file sink files this run's records under
    // while it stages, the pid and its start in Unix milliseconds: the
    // name of the pending directory a tail follows, and what an adoption
    // is matched by when the staged file is still empty — a pid alone
    // would match any earlier session of the same process.
    data.insert("instance".to_string(), json!(instance));
    let arguments = argv_redacted(args, std::env::args_os(), policy.captures(Capture::Prompts));
    data.insert("argv".to_string(), Value::Array(arguments));
    if policy.captures(Capture::Env) {
        data.insert("env".to_string(), host());
    }
    let _taken = handle.record(Parts {
        kind: Kind::SessionOpen,
        turn: None,
        call_id: None,
        span: None,
        data: Value::Object(data),
    });
}

/// Who ran what: the mode, the process and its parent, the build, and the
/// session resumed, if any.
///
/// The facts no setting changes, each named outright; `argv` and the host
/// facts are added by [`open`] under their own gates.
fn identity(mode: Mode, resumed: Option<Uuid>) -> Map<String, Value> {
    let mut data = Map::new();
    data.insert("mode".to_string(), json!(mode.name()));
    data.insert("pid".to_string(), json!(std::process::id()));
    data.insert("ppid".to_string(), json!(ppid()));
    data.insert("dch_version".to_string(), json!(env!("CARGO_PKG_VERSION")));
    data.insert("resumed".to_string(), json!(resumed));
    data
}

/// The parent's process id, where the platform names it.
///
/// Unix reads it from the kernel; elsewhere nothing names it, and the
/// record carries `null`.
#[cfg(unix)]
fn ppid() -> Option<u32> {
    // SAFETY: `getppid` takes no argument and reads only the kernel's own
    // record of the calling process.
    let ppid = unsafe { libc::getppid() };
    u32::try_from(ppid).ok()
}

/// The parent's process id, where the platform names it.
///
/// The platform has no call for it here, so the record carries `null`.
#[cfg(not(unix))]
fn ppid() -> Option<u32> {
    None
}

/// The process arguments with the task text and the resume id replaced.
///
/// Each occurrence is replaced wherever it appears among `argv`: the task
/// by a marker naming its length — or by the text itself when `prompts` is
/// captured — and the resume id by its marker, in every spelling the process
/// might carry it: alone, glued to its flag as `--resume=<id>`, upper-cased
/// or without hyphens. A flag value identical to
/// the task text is replaced too; clap does not hand back which argument was
/// which, and a marker standing for too much is the cheaper error. An
/// argument that is not Unicode — a path, through clap's `PathBuf` parsers
/// — is spelled as `to_string_lossy` spells it: the record is written and
/// the run goes on, where `std::env::args` would have ended it.
fn argv_redacted(
    args: &Args,
    arguments: impl IntoIterator<Item = std::ffi::OsString>,
    prompts: bool,
) -> Vec<Value> {
    let task = args.task.as_deref();
    let resume = args.resume.map(|id| id.to_string());
    let same_resume = |argument: &str| {
        let Some(resume) = resume.as_deref() else {
            return false;
        };
        let given = argument
            .rsplit_once('=')
            .map_or(argument, |(_, value)| value);
        let fold = |text: &str| {
            let lower = text.to_ascii_lowercase();
            let bare = lower.strip_prefix("urn:uuid:").unwrap_or(&lower);
            bare.replace(['-', '{', '}'], "")
        };
        fold(given) == fold(resume)
    };
    arguments
        .into_iter()
        .map(|argument| {
            let argument = argument.to_string_lossy();
            if task == Some(argument.as_ref()) {
                return if prompts {
                    Value::String(argument.into_owned())
                } else {
                    Value::String(format!("<task: {} chars>", argument.chars().count()))
                };
            }
            if same_resume(argument.as_ref()) {
                return Value::String("<resume id>".to_string());
            }
            Value::String(argument.into_owned())
        })
        .collect()
}

/// The host facts as the process sees them: the hostname, the directory,
/// the user, and the terminal variables that are set.
///
/// Each read from the system at the moment the record is written; a fact
/// the system does not give is left out, not guessed.
fn host() -> Value {
    let terminal = [
        ("term", "TERM"),
        ("term_program", "TERM_PROGRAM"),
        ("colorterm", "COLORTERM"),
        ("tmux", "TMUX"),
    ]
    .map(|(key, name)| (key, std::env::var(name).ok()));
    let user = std::env::var("USER")
        .or_else(|_| std::env::var("LOGNAME"))
        .ok();
    let cwd = std::env::current_dir()
        .ok()
        .map(|dir| dir.display().to_string());
    host_from(&terminal, hostname(), user, cwd)
}

/// The `env` object from its facts, each member present only when known.
///
/// Split from the reading so a pin can hand it facts without a process
/// environment.
fn host_from(
    terminal: &[(&str, Option<String>)],
    hostname: Option<String>,
    user: Option<String>,
    cwd: Option<String>,
) -> Value {
    let mut env = Map::new();
    for (key, value) in [("hostname", hostname), ("user", user), ("cwd", cwd)] {
        if let Some(value) = value {
            env.insert(key.to_string(), Value::String(value));
        }
    }
    for (key, value) in terminal {
        if let Some(value) = value {
            env.insert((*key).to_string(), Value::String(value.clone()));
        }
    }
    Value::Object(env)
}

/// The machine's hostname, where the platform names it.
///
/// Read through `gethostname` into a buffer as long as the call asks,
/// cut at its terminating byte; a failed call names nothing.
#[cfg(unix)]
fn hostname() -> Option<String> {
    let mut buffer = [0_u8; 256];
    // SAFETY: the buffer is as long as `gethostname` asks and outlives the
    // call, which writes at most that many bytes and never reads the buffer.
    let failed = unsafe { libc::gethostname(buffer.as_mut_ptr().cast(), buffer.len()) } != 0;
    if failed {
        return None;
    }
    let end = buffer
        .iter()
        .position(|byte| *byte == 0)
        .unwrap_or(buffer.len());
    let bytes = buffer.get(..end)?;
    String::from_utf8(bytes.to_vec()).ok()
}

/// The machine's hostname, where the platform names it.
///
/// The platform has no call for it here, so the record leaves it out.
#[cfg(not(unix))]
fn hostname() -> Option<String> {
    None
}

/// Write `session.config`: the effective configuration with every value under
/// a secret-naming key fingerprinted, and the file it came from.
///
/// The configuration as [`scrubbed_configuration`] leaves it, run before the
/// record is offered, so no secret enters the queue; a recorder whose own
/// redaction is on scrubs again at dispatch. The scrub is the record's, not
/// the redaction's: `[security] redact_secrets = false` and `--no-redact`
/// govern the records' content, while the configuration's copy is scrubbed
/// under the common redaction whatever they say — every value under a
/// secret-naming key a fingerprint, every secret-shaped string scrubbed — so
/// a credential belongs under a secret-naming key, which the record shows
/// as a fingerprint and never as itself. The record's class is `env`, so it
/// is written only when `env` is captured, and nothing is written on a
/// disabled handle.
pub(crate) fn config(
    handle: &TelemetryHandle,
    config: &dch_config::DchConfig,
    path: Option<&std::path::Path>,
) {
    if !handle.records(Kind::SessionConfig) {
        return;
    }
    let Some(value) = scrubbed_configuration(config, handle.max_field_bytes()) else {
        return;
    };
    let _taken = handle.record(Parts {
        kind: Kind::SessionConfig,
        turn: None,
        call_id: None,
        span: None,
        data: json!({
            "path": path.map(|path| path.display().to_string()),
            "config": value,
        }),
    });
}

/// The configuration as the crate's scrubber leaves it under the common
/// redaction, whatever the recorder runs: every URL-shaped string,
/// `base_url` included, reduced to its scheme and authority, its path and
/// query gone — first, on the whole value — and then every string under a
/// secret-naming key a fingerprint, every bare provider key one too, and
/// every over-long field capped.
///
/// The reduction comes first because the cap keeps a prefix: a
/// credentialed URL longer than the cap would keep its userinfo up to the
/// cut, with the `@` gone, and the reduction would then take that prefix
/// for a host and write it — the user, as the record's `base_url` — where
/// the whole URL reduced is short enough to stand.
///
/// `None` when the configuration does not serialize, said on the debug log
/// and written nowhere.
#[must_use]
fn scrubbed_configuration(config: &dch_config::DchConfig, max_field_bytes: usize) -> Option<Value> {
    let mut value = match serde_json::to_value(config) {
        Ok(value) => value,
        Err(error) => {
            tracing::debug!(
                target: "dch::telemetry",
                %error,
                "the configuration did not serialize for session.config"
            );
            return None;
        }
    };
    reduce_urls(&mut value);
    project_mcp_servers(&mut value);
    Redactor::new(Redaction::Common, max_field_bytes).scrub_and_cap(&mut value);
    Some(value)
}

/// Reduce every MCP server's table to what a reader of the record needs.
///
/// A server's arguments and environment carry credentials by position — a
/// token after `--token`, a key under `API_KEY` — and the scrub, seeing
/// the argument alone, has no name to tell it by; a value that matches no
/// pattern would ride the record. So the arguments go, counted; the
/// environment goes, its names kept; the name and the command stay.
fn project_mcp_servers(value: &mut Value) {
    let Some(servers) = value
        .get_mut("mcp")
        .and_then(|mcp| mcp.get_mut("servers"))
        .and_then(Value::as_array_mut)
    else {
        return;
    };
    for server in servers.iter_mut() {
        let Value::Object(fields) = server else {
            continue;
        };
        if let Some(Value::Array(args)) = fields.remove("args") {
            fields.insert("args_count".to_string(), Value::from(args.len() as u64));
        }
        if let Some(Value::Object(env)) = fields.remove("env") {
            let names: Vec<Value> = env.keys().map(|key| Value::String(key.clone())).collect();
            fields.insert("env_keys".to_string(), Value::Array(names));
        }
    }
}

/// Reduce every URL-shaped string in `value` to its scheme and authority.
///
/// A `base_url` can carry a credential in its userinfo — `https://user:secret@host/v1`
/// — and neither its key nor its value names a secret, so the scrub leaves it
/// whole. What a reader of the record needs of an endpoint is its scheme and
/// its host: the userinfo, the path and the query go, from every string in
/// the configuration that is shaped like a URL.
fn reduce_urls(value: &mut Value) {
    match value {
        Value::String(text) => {
            if let Some(reduced) = scheme_and_authority(text) {
                *text = reduced;
            }
        }
        Value::Array(items) => items.iter_mut().for_each(reduce_urls),
        Value::Object(fields) => fields.values_mut().for_each(reduce_urls),
        Value::Null | Value::Bool(_) | Value::Number(_) => {}
    }
}

/// `scheme://host[:port]` of a string shaped like an HTTP(S) URL, when it is.
///
/// The authority ends at the first path, query or fragment marker; whatever
/// precedes an `@` in it is userinfo and goes.
fn scheme_and_authority(text: &str) -> Option<String> {
    let (scheme, rest) = text.trim_start().split_once("://")?;
    if !scheme.eq_ignore_ascii_case("http") && !scheme.eq_ignore_ascii_case("https") {
        return None;
    }
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    let host = authority
        .rsplit_once('@')
        .map_or(authority, |(_, host)| host);
    Some(format!("{scheme}://{host}"))
}

/// Write `session.resume`: the session a `--resume` continued, what it
/// restored, and from where.
///
/// `messages` is the count the outcome restored; `source` says whether the
/// machine snapshot or the display transcript seeded the history; the
/// permission mode the session ran under comes as the outcome has it. The
/// remembered permission rules are not in the record: the TUI restores them
/// from the session file on its own.
///
/// The title is the model's words, composed from the resumed session's first
/// prompt: it rides only when `prompts` is captured, and its length rides
/// otherwise — the run's shape without its words, at every other policy.
/// Nothing is written on a disabled handle.
pub(crate) fn resume(handle: &TelemetryHandle, outcome: &ResumeOutcome) {
    if !handle.records(Kind::SessionResume) {
        return;
    }
    let title = if handle.policy().captures(Capture::Prompts) {
        json!({ "title": outcome.title })
    } else {
        json!({ "title_chars": outcome.title.as_ref().map(|title| title.chars().count()) })
    };
    let mut data = json!({
        "session": outcome.session_id,
        "model": outcome.model,
        "messages": outcome.messages.len(),
        "source": if outcome.machine.is_some() { "machine" } else { "transcript" },
        "machine_compactions": outcome.machine_compactions,
        "permission_mode": outcome.permission_mode,
    });
    if let (Some(fields), Some(title)) = (data.as_object_mut(), title.as_object()) {
        fields.extend(title.clone());
    }
    let _taken = handle.record(Parts {
        kind: Kind::SessionResume,
        turn: None,
        call_id: None,
        span: None,
        data,
    });
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use chrono::Utc;
    use clap::Parser as _;
    use dch_config::DchConfig;
    use dch_telemetry::config::FileSinkOptions;
    use dch_telemetry::{Capture, ContentPolicy, Detail, FileSink, Recorder, TelemetryOptions};
    use dch_tui::TuiMessage;

    use super::*;

    /// The options a staged recorder runs with: `detail` with `capture`.
    fn options_at(detail: Detail, capture: &[Capture]) -> TelemetryOptions {
        TelemetryOptions {
            policy: ContentPolicy {
                detail,
                capture: capture.iter().copied().collect(),
            },
            snapshot_secs: 0,
            ..TelemetryOptions::defaults()
        }
    }

    /// Run `body` over a recorder on a file sink in a temporary root, at
    /// `detail` with `capture`, and return what it staged.
    fn staged<R>(
        detail: Detail,
        capture: &[Capture],
        body: impl FnOnce(&TelemetryHandle) -> R,
    ) -> (R, Vec<dch_telemetry::Record>) {
        staged_over(options_at(detail, capture), body)
    }

    /// Run `body` over a recorder on a file sink in a temporary root with
    /// these `options`, and return what it staged.
    fn staged_over<R>(
        options: TelemetryOptions,
        body: impl FnOnce(&TelemetryHandle) -> R,
    ) -> (R, Vec<dch_telemetry::Record>) {
        let dir = tempfile::tempdir().expect("a tempdir");
        let root = dir.path().join("telemetry");
        let file = FileSinkOptions {
            dir: Some(root.clone()),
            ..FileSinkOptions::new("session".to_string())
        };
        let sink = FileSink::new(&file, dir.path()).expect("the file sink opens");
        let (handle, join) = Recorder::spawn(options, vec![Box::new(sink)], None);
        let out = body(&handle);
        let report = handle.shutdown(Duration::from_secs(5));
        assert!(
            report.flushed,
            "the recorder confirms its figures: {report:?}"
        );
        drop(join);
        let path = root.join("pending").join("session").join("events.jsonl");
        let text = std::fs::read_to_string(&path).expect("the staged file reads");
        let records = text
            .lines()
            .map(|line| serde_json::from_str(line).expect("a record per line"))
            .collect();
        (out, records)
    }

    /// Whether `text` is a fingerprint as the scrubber writes one: eight hex
    /// digits keyed by the process, and not a character of the secret.
    fn is_fingerprint(text: &str) -> bool {
        text.len() == 8 && text.chars().all(|c| c.is_ascii_hexdigit())
    }

    /// The one record of `kind` the recorder staged.
    fn one(records: &[dch_telemetry::Record], kind: Kind) -> &dch_telemetry::Record {
        let found = records
            .iter()
            .filter(|record| record.kind == kind)
            .collect::<Vec<_>>();
        assert_eq!(found.len(), 1, "one {kind:?} record: {records:?}");
        found[0]
    }

    /// A session a run resumed: one restored message, a machine snapshot.
    fn resumed_outcome() -> ResumeOutcome {
        ResumeOutcome {
            session_id: Uuid::parse_str("00000000-0000-0000-0000-000000000002").expect("a uuid"),
            model: "test-model".to_string(),
            messages: vec![TuiMessage::User {
                text: "earlier".to_string(),
                timestamp: Utc::now(),
                steered: false,
                unsent: false,
            }],
            machine: Some(Vec::new()),
            tokens: crate::session::SessionTokens::default(),
            machine_compactions: 2,
            title: Some("earlier work".to_string()),
            naming_subject: None,
            permission_mode: Some(dch_config::PermissionMode::default()),
            overlay: dch_config::SessionOverlay::new(),
            history: Vec::new(),
            defaults_hash: None,
            saved_at: chrono::Utc::now(),
        }
    }

    /// Flags parsed from the given words after the program name.
    fn flags(words: &[&str]) -> Args {
        let mut all = vec!["dch"];
        all.extend_from_slice(words);
        Args::try_parse_from(all).expect("the flags parse")
    }

    /// A configuration from the given TOML, the rest at its defaults.
    fn config_from(toml: &str) -> DchConfig {
        DchConfig::from_toml_str(toml).expect("the configuration parses")
    }

    const ALL: [Capture; 6] = [
        Capture::Prompts,
        Capture::Responses,
        Capture::ToolIo,
        Capture::Deltas,
        Capture::Input,
        Capture::Env,
    ];

    #[test]
    fn session_open_names_the_mode_version_pid_and_resume() {
        // The mode, the build, the process and the session resumed are named
        // outright; `argv` is the process's own arguments as strings, each
        // redacted as the next pins state.
        let args = flags(&["--resume", "00000000-0000-0000-0000-000000000001"]);
        let ((), records) = staged(Detail::Lifecycle, &ALL, |handle| {
            open(
                handle,
                Mode::Headless,
                &args,
                args.resume,
                Some("7-1700000000000"),
            );
        });
        let open = one(&records, Kind::SessionOpen);
        assert_eq!(open.data["mode"], json!("headless"), "{}", open.data);
        assert_eq!(
            open.data["dch_version"],
            json!(env!("CARGO_PKG_VERSION")),
            "the build"
        );
        assert_eq!(open.data["pid"], json!(std::process::id()), "the process");
        #[cfg(unix)]
        assert!(open.data["ppid"].is_u64(), "the parent is named on unix");
        assert_eq!(
            open.data["resumed"],
            json!("00000000-0000-0000-0000-000000000001"),
            "the session resumed"
        );
        let listed = open.data["argv"].as_array().expect("argv is an array");
        assert_eq!(
            listed.len(),
            std::env::args().count(),
            "one entry per process argument: {listed:?}"
        );
        assert!(
            listed.iter().all(Value::is_string),
            "each as it came: {listed:?}"
        );
    }

    #[test]
    fn argv_replaces_the_task_and_the_resume_id_with_markers() {
        // The task text and the resume id are replaced wherever they appear
        // among the arguments — the task by a marker naming its length, the
        // id by its marker — and a flag value equal to the task is replaced
        // too.
        let args = flags(&[
            "--resume",
            "00000000-0000-0000-0000-000000000001",
            "--model",
            "do the thing",
            "do the thing",
        ]);
        let redacted = argv_redacted(
            &args,
            [
                "dch",
                "--resume",
                "00000000-0000-0000-0000-000000000001",
                "--model",
                "do the thing",
                "do the thing",
            ]
            .map(std::ffi::OsString::from),
            false,
        );
        assert_eq!(
            redacted,
            vec![
                json!("dch"),
                json!("--resume"),
                json!("<resume id>"),
                json!("--model"),
                json!("<task: 12 chars>"),
                json!("<task: 12 chars>"),
            ],
            "the markers stand in, the flag value alike"
        );
    }

    #[test]
    fn argv_keeps_the_task_text_when_prompts_is_captured() {
        let args = flags(&["do the thing"]);
        let redacted = argv_redacted(
            &args,
            ["dch", "do the thing"].map(std::ffi::OsString::from),
            true,
        );
        assert_eq!(
            redacted,
            vec![json!("dch"), json!("do the thing")],
            "the text itself stands in its marker"
        );
    }

    #[test]
    fn the_resume_id_is_redacted_in_every_spelling_it_was_given() {
        // clap takes the id glued to its flag, and the parser accepts it in
        // any case and without hyphens: each lands in `argv` as given, and
        // the canonical `to_string` compared against it missed every one.
        // The redaction strips a flag prefix, drops the separators and folds
        // the case; an argument that only resembles the id is left alone.
        let args = flags(&["--resume=00000000-0000-0000-0000-000000000001"]);
        for given in [
            "--resume=00000000-0000-0000-0000-000000000001",
            "00000000000000000000000000000001",
            "00000000-0000-0000-0000-000000000001",
            "urn:uuid:00000000-0000-0000-0000-000000000001",
            "urn:uuid:00000000000000000000000000000001",
        ] {
            let redacted =
                argv_redacted(&args, ["dch", given].map(std::ffi::OsString::from), false);
            assert_eq!(
                redacted,
                vec![json!("dch"), json!("<resume id>")],
                "as given: {given}"
            );
        }
        let split = argv_redacted(
            &args,
            [
                "dch",
                "--resume",
                "urn:uuid:00000000-0000-0000-0000-000000000001",
            ]
            .map(std::ffi::OsString::from),
            false,
        );
        assert_eq!(
            split,
            vec![json!("dch"), json!("--resume"), json!("<resume id>")],
            "the flag and the URN-spelled id as two arguments"
        );
        let resembling = argv_redacted(
            &args,
            ["dch", "00000000-0000-0000-0000-000000000002"].map(std::ffi::OsString::from),
            false,
        );
        assert_eq!(
            resembling,
            vec![json!("dch"), json!("00000000-0000-0000-0000-000000000002")],
            "another id is not this one"
        );
    }

    #[cfg(unix)]
    #[test]
    fn an_argument_that_is_not_unicode_is_spelled_lossily_not_panicked() {
        // A path with a byte UTF-8 cannot name is a legal argument — clap's
        // `PathBuf` parsers take it — and the record spells it as
        // `to_string_lossy` does, the run going on where `std::env::args`
        // would have ended it.
        use std::os::unix::ffi::OsStringExt as _;
        let args = flags(&[]);
        let redacted = argv_redacted(
            &args,
            [std::ffi::OsString::from_vec(vec![b'/', 0xFF])],
            false,
        );
        assert_eq!(
            redacted,
            vec![json!("/\u{FFFD}")],
            "the lossy spelling: {redacted:?}"
        );
    }

    #[test]
    fn the_tui_mode_is_spelled_tui() {
        // The wire spelling of the TUI's mode, as a reader of the envelope
        // builds on it; the headless one is pinned beside the open's other
        // fields.
        let args = flags(&[]);
        let ((), records) = staged(Detail::Lifecycle, &[], |handle| {
            open(handle, Mode::Tui, &args, None, Some("7-1700000000000"));
        });
        assert_eq!(
            one(&records, Kind::SessionOpen).data["mode"],
            json!("tui"),
            "spelled on the wire"
        );
    }

    #[test]
    fn session_open_hides_host_fields_unless_env_is_captured() {
        // At `full` without `env` the record carries no host facts at all;
        // with the class, the object holds each fact only as the process
        // knows it. (`lifecycle` captures no class, so the gate is proven
        // where the other classes are captured and this one is not.)
        let args = flags(&[]);
        let ((), without) = staged(
            Detail::Full,
            &[Capture::Prompts, Capture::ToolIo],
            |handle| open(handle, Mode::Headless, &args, None, Some("7-1700000000000")),
        );
        assert!(
            one(&without, Kind::SessionOpen).data.get("env").is_none(),
            "no env object without the class, the others captured"
        );
        let ((), with) = staged(Detail::Full, &[Capture::Env], |handle| {
            open(handle, Mode::Headless, &args, None, Some("7-1700000000000"));
        });
        let env = &one(&with, Kind::SessionOpen).data["env"];
        assert!(env.is_object(), "the env object: {env}");
        assert!(env["cwd"].is_string(), "the directory is known: {env}");
        #[cfg(unix)]
        assert!(env["hostname"].is_string(), "the hostname is known: {env}");

        let terminal = [("term", Some("xterm".to_string())), ("tmux", None)];
        let env = host_from(
            &terminal,
            Some("host".to_string()),
            None,
            Some("/tmp".to_string()),
        );
        assert_eq!(
            env,
            json!({ "hostname": "host", "cwd": "/tmp", "term": "xterm" }),
            "a member present only when its fact is known"
        );
    }

    #[test]
    fn session_config_fingerprints_every_secret_by_position() {
        // An API key, a key inside an export sink's URL and an Authorization
        // entry in a sink's `headers_env`: none of the three strings appears
        // anywhere in the record; each position holds a fingerprint.
        let configuration = config_from(concat!(
            "[api]\napi_key = \"sk-live-0123456789abcdef\"\n",
            "[[telemetry.sinks]]\ntype = \"http\"\n",
            "url = \"https://collector.test/v1/logs?key=sk-live-fedcba9876543210\"\n",
            "headers_env = { Authorization = \"DCH_EXPORT_TOKEN\" }\n",
        ));
        let ((), records) = staged(Detail::Full, &ALL, |handle| {
            config(
                handle,
                &configuration,
                Some(std::path::Path::new("/home/you/.dch/config.toml")),
            );
        });
        let record = one(&records, Kind::SessionConfig);
        let text = record.data.to_string();
        for secret in [
            "sk-live-0123456789abcdef",
            "sk-live-fedcba9876543210",
            "DCH_EXPORT_TOKEN",
        ] {
            assert!(!text.contains(secret), "no secret in the record: {secret}");
        }
        assert_eq!(
            record.data["path"],
            json!("/home/you/.dch/config.toml"),
            "the file it came from"
        );
        let key = record.data["config"]["api"]["api_key"]
            .as_str()
            .expect("a fingerprint where the key was");
        assert!(is_fingerprint(key), "the key's fingerprint: {key}");
        let header = record.data["config"]["telemetry"]["sinks"][0]["headers_env"]["Authorization"]
            .as_str()
            .expect("a fingerprint where the header's variable was");
        assert!(is_fingerprint(header), "fingerprinted by its key: {header}");
        let url = record.data["config"]["telemetry"]["sinks"][0]["url"]
            .as_str()
            .expect("the url");
        assert!(
            !url.contains("sk-live-"),
            "the bare key inside the url is scrubbed: {url}"
        );
    }

    #[test]
    fn session_config_is_scrubbed_before_it_is_offered() {
        // The value handed to the recorder already carries no secret: the
        // scrub runs before the record is queued, so nothing sensitive sits
        // in the queue even briefly — the recorder's own scrub at dispatch
        // is a second belt when its redaction is on, and the configuration
        // has this one alone when it is off.
        let config = config_from(concat!(
            "[api]\napi_key = \"sk-live-0123456789abcdef\"\n",
            "[[telemetry.sinks]]\ntype = \"http\"\n",
            "url = \"https://collector.test/v1/logs?key=sk-live-fedcba9876543210\"\n",
            "headers_env = { Authorization = \"DCH_EXPORT_TOKEN\" }\n",
        ));
        let value = scrubbed_configuration(&config, 65_536).expect("the configuration serializes");
        let text = value.to_string();
        for secret in [
            "sk-live-0123456789abcdef",
            "sk-live-fedcba9876543210",
            "DCH_EXPORT_TOKEN",
        ] {
            assert!(
                !text.contains(secret),
                "no secret before the offer: {secret}"
            );
        }
        let key = value["api"]["api_key"].as_str().expect("a fingerprint");
        assert!(is_fingerprint(key), "the key's fingerprint: {key}");
    }

    #[test]
    fn session_config_carries_an_mcp_servers_argument_count_and_environment_names_only() {
        // A server's arguments and environment carry credentials by position,
        // under no name the scrub could tell: they go from the record, the
        // arguments counted and the environment's names kept, whatever the
        // recorder's redaction, since this reduction runs before the offer.
        let config = config_from(concat!(
            "[[mcp.servers]]\nname = \"files\"\ncommand = \"files-mcp\"\n",
            "args = [\"--token\", \"s3cret-token-value\"]\n",
            "env = { FILES_API_KEY = \"env-secret-value\" }\n",
        ));
        let value = scrubbed_configuration(&config, 65_536).expect("the configuration serializes");
        let text = value.to_string();
        assert!(
            !text.contains("s3cret-token-value") && !text.contains("env-secret-value"),
            "neither the argument nor the environment's value: {text}"
        );
        let server = &value["mcp"]["servers"][0];
        assert_eq!(server["name"], json!("files"), "the name stays");
        assert_eq!(server["command"], json!("files-mcp"), "the command stays");
        assert_eq!(
            server["args_count"],
            json!(2),
            "the arguments, counted: {server}"
        );
        assert!(server.get("args").is_none(), "and not themselves: {server}");
        assert_eq!(
            server["env_keys"],
            json!(["FILES_API_KEY"]),
            "the environment by its names: {server}"
        );
        assert!(server.get("env").is_none(), "not its values: {server}");
    }

    #[test]
    fn a_base_url_with_leading_whitespace_still_loses_its_credentials() {
        // A configured value with a leading space is still a URL to the
        // client; the reduction reads it as one, and the userinfo goes.
        let config = config_from(concat!(
            "[api]\napi_key = \"dummy\"\n",
            "base_url = \" https://user:swordfish@api.example.test/v1\"\n",
        ));
        let value = scrubbed_configuration(&config, 65_536).expect("the configuration serializes");
        assert_eq!(
            value["api"]["base_url"],
            json!("https://api.example.test"),
            "scheme and host alone, as without the space: {}",
            value["api"]["base_url"]
        );
    }

    #[test]
    fn session_config_fingerprints_the_secrets_whatever_the_redaction() {
        // `redact_secrets = false` — and `--no-redact` — switch the
        // recorder's redaction off, and the record still carries no secret:
        // the pre-offer fingerprint runs under the common redaction
        // whatever the recorder runs, so at dispatch, with nothing left to
        // scrub, the key is already a fingerprint.
        let configuration = config_from("[api]\napi_key = \"sk-live-0123456789abcdef\"\n");
        let options = TelemetryOptions {
            redaction: Redaction::Off,
            ..options_at(Detail::Full, &ALL)
        };
        let ((), records) = staged_over(options, |handle| config(handle, &configuration, None));
        let record = one(&records, Kind::SessionConfig);
        assert!(
            !record.data.to_string().contains("sk-live-0123456789abcdef"),
            "no secret under a recorder that redacts nothing: {}",
            record.data
        );
        let key = record.data["config"]["api"]["api_key"]
            .as_str()
            .expect("a fingerprint where the key was");
        assert!(is_fingerprint(key), "the key's fingerprint: {key}");
    }

    #[test]
    fn session_config_keeps_non_secret_values_verbatim() {
        let configuration = config_from(concat!(
            "[api]\n",
            "base_url = \"https://api.example.test/v1\"\n",
            "model = \"test-model\"\n",
        ));
        let ((), records) = staged(Detail::Full, &ALL, |handle| {
            config(handle, &configuration, None);
        });
        let record = one(&records, Kind::SessionConfig);
        assert_eq!(
            record.data["path"],
            Value::Null,
            "the default file, said as null"
        );
        assert_eq!(
            record.data["config"]["api"]["base_url"],
            json!("https://api.example.test"),
            "the base URL's scheme and host — a credential can ride in its userinfo, so the path goes with it"
        );
        assert_eq!(
            record.data["config"]["api"]["model"],
            json!("test-model"),
            "the model verbatim"
        );
        assert_eq!(
            record.data["config"]["telemetry"]["dir"],
            Value::Null,
            "the default directory, said as null"
        );
    }

    #[test]
    fn the_resumed_title_rides_only_when_prompts_is_captured() {
        // The title is the model's words from the first prompt: at every
        // policy that withholds prompts the record carries its length, and
        // with the class it carries the words themselves.
        let outcome = resumed_outcome();
        let ((), records) = staged(Detail::Full, &[], |handle| resume(handle, &outcome));
        let record = one(&records, Kind::SessionResume);
        assert_eq!(
            record.data["title"],
            Value::Null,
            "no title without the class"
        );
        assert_eq!(
            record.data["title_chars"],
            json!("earlier work".chars().count()),
            "its length: \"earlier work\""
        );
        let prompts = [Capture::Prompts];
        let ((), records) = staged(Detail::Full, &prompts, |handle| resume(handle, &outcome));
        let record = one(&records, Kind::SessionResume);
        assert_eq!(
            record.data["title"],
            json!("earlier work"),
            "the title with the class"
        );
        assert!(
            record.data.get("title_chars").is_none(),
            "and no length beside it"
        );
    }

    #[test]
    fn a_credentialed_base_url_is_reduced_to_its_host() {
        // The userinfo of a URL is a credential the scrub cannot see — the
        // key is `base_url` and the value names no secret. The record keeps
        // the scheme and the host, which is what a reader needs, and nothing
        // of the user or the password.
        let config = config_from(
            "[api]\nmodel = \"m\"\napi_type = \"openai\"\nbase_url = \"https://user:swordfish@example.internal:8443/v1?x=1\"\n",
        );
        let value = scrubbed_configuration(&config, 65_536).expect("the configuration serializes");
        assert_eq!(
            value["api"]["base_url"],
            json!("https://example.internal:8443"),
            "the scheme and the authority, the port kept"
        );
        let text = serde_json::to_string(&value).expect("serializes");
        assert!(!text.contains("swordfish"), "the password is gone: {text}");
        assert!(!text.contains("user:"), "and the user: {text}");
    }

    #[test]
    fn a_credentialed_url_past_the_cap_is_reduced_before_it_is_capped() {
        // A credentialed URL longer than the cap, its `@` beyond the bytes
        // the cap keeps: the URL is reduced first, on the whole of it, and
        // what the cap sees is the scheme and the host — short enough to
        // stand whole. Capped first, the prefix kept the userinfo without
        // its `@`, the reduction took that for the host, and the user — and
        // a hash of the unreduced URL — reached the record.
        let user = "u".repeat(300);
        let config = config_from(&format!(
            "[api]\nmodel = \"m\"\napi_type = \"openai\"\nbase_url = \"https://{user}:swordfish@example.internal:8443/v1\"\n"
        ));
        let value = scrubbed_configuration(&config, 256).expect("the configuration serializes");
        assert_eq!(
            value["api"]["base_url"],
            json!("https://example.internal:8443"),
            "the scheme and the authority, the port kept"
        );
        let text = serde_json::to_string(&value).expect("serializes");
        assert!(!text.contains("swordfish"), "the password is gone: {text}");
        assert!(!text.contains("uuu"), "and the user, however long: {text}");
    }

    #[test]
    fn a_braced_resume_id_is_masked_like_the_plain_one() {
        // The id's parser accepts the braced form, and an argument spelling
        // it that way names the same id: it is masked in the argv like the
        // plain one, glued to its flag or apart.
        let args = flags(&["--resume", "00000000-0000-0000-0000-000000000001"]);
        let redacted = argv_redacted(
            &args,
            [
                "dch",
                "--resume={00000000-0000-0000-0000-000000000001}",
                "{00000000-0000-0000-0000-000000000001}",
                "--resume",
                "{00000000-0000-0000-0000-000000000002}",
            ]
            .map(std::ffi::OsString::from),
            false,
        );
        assert_eq!(
            redacted,
            vec![
                json!("dch"),
                json!("<resume id>"),
                json!("<resume id>"),
                json!("--resume"),
                json!("{00000000-0000-0000-0000-000000000002}"),
            ],
            "the braced forms of the resumed id are masked; another id is not"
        );
    }

    #[test]
    fn session_resume_records_the_resumed_session() {
        // A resumed control names the session, the model, the count of
        // restored messages and the source; a machine snapshot and a
        // transcript are told apart. A process that resumed nothing has no
        // outcome to pass, and writes nothing.
        let outcome = resumed_outcome();
        let ((), records) = staged(Detail::Lifecycle, &[], |handle| resume(handle, &outcome));
        let record = one(&records, Kind::SessionResume);
        assert_eq!(
            record.data["session"],
            json!(outcome.session_id),
            "{}",
            record.data
        );
        assert_eq!(record.data["model"], json!("test-model"), "the model");
        assert_eq!(record.data["messages"], json!(1), "the count restored");
        assert_eq!(
            record.data["source"],
            json!("machine"),
            "a snapshot seeded the history"
        );
        assert_eq!(record.data["machine_compactions"], json!(2), "its count");
        assert_eq!(
            record.data["title"],
            Value::Null,
            "no title without the prompt class"
        );
        assert_eq!(
            record.data["title_chars"],
            json!("earlier work".chars().count()),
            "its length instead"
        );
        assert_eq!(
            record.data["permission_mode"],
            serde_json::to_value(outcome.permission_mode).expect("the mode serializes"),
            "the permission mode the session ran under"
        );

        let transcript = ResumeOutcome {
            machine: None,
            ..outcome
        };
        let ((), records) = staged(Detail::Lifecycle, &[], |handle| resume(handle, &transcript));
        assert_eq!(
            one(&records, Kind::SessionResume).data["source"],
            json!("transcript"),
            "without a snapshot, the display transcript is the source"
        );
    }

    #[test]
    fn nothing_is_written_on_a_disabled_handle() {
        let handle = TelemetryHandle::disabled();
        let args = flags(&[]);
        open(&handle, Mode::Tui, &args, None, Some("7-1700000000000"));
        config(&handle, &DchConfig::default(), None);
        resume(&handle, &resumed_outcome());
        // Each of the three asks the handle first, as the observer does, and
        // builds nothing; the handle stays disabled.
        assert!(!handle.is_on(), "and the handle stays disabled");
    }
}
