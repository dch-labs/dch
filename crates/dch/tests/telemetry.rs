//! The telemetry subscriber through the real binary, end to end.
//!
//! These drive the binary against a canned provider and read what it left
//! behind: the `RUST_LOG` output, byte for byte against a golden taken
//! before the subscriber changed; the quiet contract, with no file under
//! the home; the relayed spans a `--telemetry` run lands in the telemetry
//! tree, staged under `pending/` until a run names the session and then
//! adopted under it; and the JSON shape `json_logs` asks for.

// The test canon for an integration crate: fixtures built by the
// harness, asserts on states the fixture itself produced, and
// `expect` on both — the denied-lint set stands down for the crate,
// as every test file here does.
#![allow(
    clippy::expect_used,
    clippy::unwrap_used,
    clippy::panic,
    clippy::missing_panics_doc,
    clippy::indexing_slicing
)]

mod common;

use common::{CannedServer, Sandbox, sse_text_turn, sse_tool_call_turn};
use serde_json::json;
use std::time::Duration;

/// The scripted turns that make the belt speak: a plan is filed, work
/// without the runner follows, and the run ends with the plan undone.
fn belt_bodies() -> Vec<String> {
    vec![
        sse_tool_call_turn(
            "TodoWrite",
            &json!({"todos": [{"id": "only", "subject": "the work",
                               "status": "pending"}]}),
        ),
        sse_tool_call_turn("Bash", &json!({"command": "echo working"})),
        sse_text_turn("working on it"),
        sse_text_turn("noted, but not closing it"),
    ]
}

/// The belt session against the plain canned server.
fn belt_session() -> Sandbox {
    Sandbox::sse(belt_bodies())
}

/// `stderr` with what varies between runs masked: every log timestamp
/// becomes `<TS>` and every UUID-shaped token `<UUID>`.
///
/// Nothing else in a run's output varies: the targets, the messages, the
/// fields, the answer the run prints are the binary's behaviour, and that
/// is what the golden holds.
fn masked(stderr: &[u8]) -> String {
    let text = String::from_utf8_lossy(stderr);
    let mut out = String::with_capacity(text.len());
    for line in text.lines() {
        let line = mask_timestamp(line);
        let mut words = line.split(' ').map(mask_uuid).collect::<Vec<_>>().join(" ");
        if line.ends_with(' ') {
            words.push(' ');
        }
        out.push_str(&words);
        out.push('\n');
    }
    out
}

/// One word, `<UUID>` when it has the 8-4-4-4-12 hexadecimal shape.
fn mask_uuid(word: &str) -> String {
    let shaped = word.len() == 36
        && [8, 13, 18, 23]
            .iter()
            .all(|&at| word.as_bytes()[at] == b'-')
        && word
            .bytes()
            .all(|byte| byte == b'-' || byte.is_ascii_hexdigit());
    if shaped {
        "<UUID>".to_string()
    } else {
        word.to_string()
    }
}

/// One line with a leading RFC 3339 timestamp masked, if it has one.
fn mask_timestamp(line: &str) -> String {
    let bytes = line.as_bytes();
    let shaped = bytes.len() >= 27
        && bytes[4] == b'-'
        && bytes[7] == b'-'
        && bytes[10] == b'T'
        && bytes[13] == b':'
        && bytes[16] == b':'
        && bytes[19] == b'.'
        && bytes[26] == b'Z'
        && bytes[..4].iter().all(u8::is_ascii_digit);
    if shaped {
        format!("<TS>{}", &line[27..])
    } else {
        line.to_string()
    }
}

/// Whether a line is a log line: the fmt layer stamps it first.
fn is_log_line(line: &str) -> bool {
    mask_timestamp(line) != line
}

/// The run whose `RUST_LOG` output the golden holds.
fn belt_run_with_log() -> String {
    let sandbox = belt_session();
    let out = sandbox.dch_env(
        &["do the thing"],
        &[("RUST_LOG", "dch_loop::todo_nudge=debug")],
    );
    assert!(
        out.status.success(),
        "the run completes: stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    masked(&out.stderr)
}

/// Every line of the run's events file, in its session directory, parsed.
///
/// One events file under the root, in the session's own directory: the
/// file sink stages a run under `pending/<instance>/` until the observer's
/// `run.start` names the session, then adopts the file under
/// `<root>/<session id>/`. A run left staged, or a second file anywhere
/// under the root, fails the pins — they read the run's records where they
/// are, never the first file a walk finds.
fn events_under(root: &std::path::Path) -> Vec<serde_json::Value> {
    let file = session_events(root);
    let text = std::fs::read_to_string(&file).expect("the events file reads");
    text.lines()
        .map(|line| serde_json::from_str(line).expect("a record per line"))
        .collect()
}

/// The run's events file: the one `events*.jsonl` under `root`, in a
/// directory named like a session id.
///
/// Exactly one, since one run writes one file; adopted into its session's
/// directory, since `run.start` named the session. A file found only under
/// `pending/` is a run that was never adopted, and the panic names it.
fn session_events(root: &std::path::Path) -> std::path::PathBuf {
    let mut found = Vec::new();
    let mut pending = vec![root.to_path_buf()];
    while let Some(dir) = pending.pop() {
        for entry in std::fs::read_dir(&dir).expect("a readable directory") {
            let path = entry.expect("an entry").path();
            if path.is_dir() {
                pending.push(path);
            } else if path
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with("events"))
                && path.extension().is_some_and(|ext| ext == "jsonl")
            {
                found.push(path);
            }
        }
    }
    let [file] = found.as_slice() else {
        panic!(
            "exactly one events file under {}, found {found:?}",
            root.display()
        );
    };
    let dir = file.parent().expect("a directory over the file");
    let in_session = dir.parent() == Some(root)
        && dir
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| uuid::Uuid::parse_str(name).is_ok());
    assert!(
        in_session,
        "adopted into a session directory, not left staged: {}",
        file.display()
    );
    file.clone()
}

/// Every session directory's events file under `root`, in name order.
fn all_session_events(root: &std::path::Path) -> Vec<std::path::PathBuf> {
    let mut files: Vec<std::path::PathBuf> = std::fs::read_dir(root)
        .expect("a readable directory")
        .flatten()
        .map(|entry| entry.path().join("events.jsonl"))
        .filter(|path| path.is_file())
        .collect();
    files.sort();
    files
}

/// The session's events file a headless run names on its way out.
///
/// A single run ends its stderr with `dch: session <uuid>`; the file is
/// the one the sink adopted under that id, and a run that left it staged
/// fails here rather than in a walk.
fn telemetry_file(sandbox: &common::Sandbox, stderr: &[u8]) -> std::path::PathBuf {
    let text = String::from_utf8_lossy(stderr);
    let named = text
        .lines()
        .rev()
        .find(|line| line.starts_with("dch: session "))
        .expect("the run names its session");
    let id = named.trim_start_matches("dch: session ").trim();
    let file = sandbox.telemetry_dir().join(id).join("events.jsonl");
    assert!(
        file.is_file(),
        "adopted into the session's directory: {}: {text}",
        file.display()
    );
    file
}

/// The `kind` of every record in the file, in file order.
fn kinds(path: &std::path::Path) -> Vec<String> {
    std::fs::read_to_string(path)
        .expect("the events file reads")
        .lines()
        .map(|line| {
            serde_json::from_str::<serde_json::Value>(line).expect("a record per line")["kind"]
                .as_str()
                .expect("every record names its kind")
                .to_string()
        })
        .collect()
}

/// Whether `story` appears in `kinds` in order, other kinds between its
/// entries allowed.
fn in_order(kinds: &[String], story: &[&str]) -> bool {
    let mut at = 0;
    for kind in story {
        match kinds[at..].iter().position(|found| found == kind) {
            Some(found) => at = at.saturating_add(found.saturating_add(1)),
            None => return false,
        }
    }
    true
}

/// The records of one kind, in file order.
fn of_kind<'a>(records: &'a [serde_json::Value], kind: &str) -> Vec<&'a serde_json::Value> {
    records
        .iter()
        .filter(|record| record["kind"] == kind)
        .collect()
}

#[test]
fn rust_log_output_is_unchanged() {
    let stderr = belt_run_with_log();
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/telemetry-rust-log.golden");
    if std::env::var_os("DCH_RECORD_TELEMETRY_GOLDEN").is_some() {
        std::fs::write(&path, &stderr).expect("the golden is written");
        eprintln!(
            "golden recorded: {} lines, {} bytes",
            stderr.lines().count(),
            stderr.len()
        );
        return;
    }
    let golden = std::fs::read_to_string(&path).expect("the golden is on disk");
    assert_eq!(
        stderr, golden,
        "RUST_LOG output drifted from the golden; re-take it only on a \
         deliberate change to the log and say why in the commit message"
    );
}

#[test]
fn no_rust_log_and_no_flag_write_nothing_anywhere() {
    // The quiet contract end to end: with nothing asked for, the run
    // prints no log line and leaves no telemetry tree under the home —
    // not even an empty directory.
    let sandbox = belt_session();
    let out = sandbox.dch(&["do the thing"]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "the run completes: {stderr}");
    assert!(
        !stderr.lines().any(is_log_line),
        "no log line without RUST_LOG: {stderr}"
    );
    assert!(
        !sandbox.telemetry_dir().exists(),
        "no telemetry tree without a flag or a detail"
    );
}

#[test]
fn a_headless_run_writes_its_story_in_order() {
    // `--telemetry` attaches the observer: a tool turn then a text turn
    // over the scripted server lands as the run's story, the task's kinds
    // in order — the run opens, the turn starts, the tool is called and
    // answers, the turn ends and its history is written, the run ends —
    // with the sequence contiguous and the last line complete.
    let sandbox = Sandbox::sse(vec![
        sse_tool_call_turn("Bash", &json!({"command": "echo working"})),
        sse_text_turn("working on it"),
    ]);
    let out = sandbox.dch(&["--telemetry", "do the thing"]);
    assert!(
        out.status.success(),
        "the run completes: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let file = telemetry_file(&sandbox, &out.stderr);
    let records = events_under(&sandbox.telemetry_dir());
    let kinds = kinds(&file);
    assert!(
        in_order(
            &kinds,
            &[
                "run.start",
                "turn.start",
                "tool.call",
                "tool.result",
                "turn.end",
                "turn.history",
                "run.end",
            ]
        ),
        "the story in order: {kinds:?}"
    );
    let mut seqs: Vec<u64> = records
        .iter()
        .map(|record| record["seq"].as_u64().expect("a seq"))
        .collect();
    seqs.sort_unstable();
    assert!(
        seqs.windows(2).all(|pair| pair[1] - pair[0] == 1),
        "the sequence is contiguous, every number once: {seqs:?}"
    );
    eprintln!("the story, {} lines: {}", records.len(), kinds.join(" "));
    let text = std::fs::read_to_string(&file).expect("the file reads");
    assert!(text.ends_with('\n'), "the last line is complete");
    serde_json::from_str::<serde_json::Value>(text.lines().next_back().expect("a last line"))
        .expect("the last line parses");
}

#[test]
fn tool_results_in_the_file_carry_the_full_text_without_the_secret() {
    // The scripted tool reads a file holding the display capture's own
    // marker; the record carries the text around it, and the recorder has
    // scrubbed the marker before the sink saw the record.
    let sandbox = Sandbox::sse(vec![
        sse_tool_call_turn("ReadFiles", &json!({"files": ["notes.txt"]})),
        sse_text_turn("noted"),
    ]);
    std::fs::write(
        sandbox.workdir().join("notes.txt"),
        "before the marker sk-super-secret-value after the marker\n",
    )
    .expect("the file is written");
    let out = sandbox.dch(&["--telemetry", "read the notes"]);
    assert!(
        out.status.success(),
        "the run completes: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let records = events_under(&sandbox.telemetry_dir());
    let results = of_kind(&records, "tool.result");
    assert_eq!(results.len(), 1, "{records:#?}");
    let result = results[0]["data"]["result"].as_str().expect("the text");
    assert!(
        result.contains("before the marker") && result.contains("after the marker"),
        "the surrounding text: {result}"
    );
    assert!(
        !result.contains("sk-super-secret-value"),
        "the marker never reaches the file: {result}"
    );
}

#[test]
fn a_lifecycle_run_records_the_shape_and_none_of_the_words() {
    // `--telemetry=lifecycle` with the default capture list: the run's story
    // is all there, and none of its words is. The turn's query, the tool
    // call's input and the tool result's text are withheld whatever
    // `capture` lists, their lengths and hashes standing in; the `full`
    // records — the history, the response, the deltas, the spans — are
    // absent; and nowhere in the file do the prompt's words, the model's or
    // the file's appear.
    let sandbox = Sandbox::sse(vec![
        sse_tool_call_turn("ReadFiles", &json!({"files": ["notes.txt"]})),
        sse_text_turn("the model's lifecycle-marker-answer"),
    ]);
    std::fs::write(
        sandbox.workdir().join("notes.txt"),
        "the file's lifecycle-marker-content\n",
    )
    .expect("the file is written");
    let out = sandbox.dch(&[
        "--telemetry=lifecycle",
        "the prompt's lifecycle-marker-words",
    ]);
    assert!(
        out.status.success(),
        "the run completes: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let file = telemetry_file(&sandbox, &out.stderr);
    let records = events_under(&sandbox.telemetry_dir());
    let kinds = kinds(&file);
    for kind in [
        "run.start",
        "turn.start",
        "model.stream",
        "tool.call",
        "tool.result",
        "permission.decision",
        "turn.end",
        "run.end",
    ] {
        assert!(
            kinds.iter().any(|written| written == kind),
            "{kind} is in the story: {kinds:?}"
        );
    }
    for kind in [
        "turn.history",
        "model.response",
        "model.text_delta",
        "trace.span",
    ] {
        assert!(
            !kinds.iter().any(|written| written == kind),
            "{kind} is a full record, absent at lifecycle: {kinds:?}"
        );
    }
    let starts = of_kind(&records, "turn.start");
    assert_eq!(starts.len(), 2, "{records:#?}");
    for start in &starts {
        let data = &start["data"];
        assert!(data.get("query").is_none(), "no query: {data}");
        assert!(data["query_chars"].is_u64(), "its length: {data}");
    }
    let calls = of_kind(&records, "tool.call");
    assert_eq!(calls.len(), 1, "{records:#?}");
    assert!(
        calls[0]["data"].get("input").is_none(),
        "no input: {}",
        calls[0]["data"]
    );
    assert!(
        calls[0]["data"]["input_bytes"].is_u64() && calls[0]["data"]["input_hash"].is_string(),
        "its bytes and hash: {}",
        calls[0]["data"]
    );
    let results = of_kind(&records, "tool.result");
    assert_eq!(results.len(), 1, "{records:#?}");
    assert!(
        results[0]["data"].get("result").is_none(),
        "no result text: {}",
        results[0]["data"]
    );
    assert!(
        results[0]["data"]["result_hash"]
            .as_str()
            .is_some_and(|hash| hash.starts_with("engine:")),
        "the engine's digest stands in: {}",
        results[0]["data"]
    );
    let text = std::fs::read_to_string(&file).expect("the file reads");
    for marker in [
        "lifecycle-marker-words",
        "lifecycle-marker-answer",
        "lifecycle-marker-content",
    ] {
        assert!(
            !text.contains(marker),
            "no word of the run is in the file: {marker}"
        );
    }
}

#[test]
fn a_tool_result_over_the_cap_is_truncated_with_its_hash() {
    // A 200 KiB read, the read's own byte and line ceilings raised so the
    // tool returns it whole: the capture keeps it under its four-cap
    // ceiling, and the recorder caps the field — `result` is the
    // truncation marker, with the original length, the whole text's hash,
    // and the leading bytes.
    let sandbox = Sandbox::sse(vec![
        sse_tool_call_turn("ReadFiles", &json!({"files": ["big.txt"]})),
        sse_text_turn("big"),
    ]);
    // The read's own byte and line ceilings raised, and the pipeline's
    // character cap off — which also lifts the rule that the read's ceiling
    // stay under it.
    sandbox.extend_config(
        "[runner]\nread_max_bytes = 400000\nread_max_lines = 2000\nmax_tool_output_chars = 0\n",
    );
    let line = format!("{}\n", "x".repeat(119));
    std::fs::write(
        sandbox.workdir().join("big.txt"),
        (0..1_700).map(|_| line.as_str()).collect::<String>(),
    )
    .expect("the file is written");
    let out = sandbox.dch(&["--telemetry", "read the big file"]);
    assert!(
        out.status.success(),
        "the run completes: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let records = events_under(&sandbox.telemetry_dir());
    let results = of_kind(&records, "tool.result");
    assert_eq!(results.len(), 1, "{records:#?}");
    let result = &results[0]["data"]["result"];
    assert_eq!(result["truncated"], json!(true), "{result}");
    assert!(
        result["bytes"]
            .as_u64()
            .is_some_and(|bytes| bytes >= 2 * 65_536),
        "the original length, twice a field cap: {:?}",
        result["bytes"]
    );
    assert!(
        result["hash"]
            .as_str()
            .is_some_and(|hash| hash.starts_with("fnv1a64:")),
        "the whole text's hash: {:?}",
        result["hash"]
    );
    let text = result["text"].as_str().expect("the leading bytes");
    assert!(
        !text.is_empty() && text.len() <= 65_536,
        "at most a field cap: {}",
        text.len()
    );
}

#[test]
fn a_denied_call_records_the_verdict_and_never_a_result() {
    // A rule that denies the scripted tool: the gate short-circuits above
    // the capture, so the run records the decision and the denied call,
    // and the result the engine reports for it carries no text. The
    // decision's `rule_id` is loopctl's, the gate's own name; the
    // configured rule's id rides in its reason.
    let sandbox = Sandbox::sse(vec![
        sse_tool_call_turn("Bash", &json!({"command": "echo no"})),
        sse_text_turn("fine"),
    ]);
    sandbox.extend_config(
        "[[permissions.rules]]\nid = \"no-bash\"\noutcome = \"deny\"\ntool = \"Bash\"\n",
    );
    let out = sandbox.dch(&["--telemetry", "run it"]);
    assert!(
        out.status.success(),
        "the run completes: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let records = events_under(&sandbox.telemetry_dir());
    let denied = of_kind(&records, "tool.denied");
    assert_eq!(denied.len(), 1, "{records:#?}");
    let decisions = of_kind(&records, "permission.decision");
    assert!(
        decisions.iter().any(|decision| decision["data"]["reason"]
            .as_str()
            .is_some_and(|reason| reason.contains("no-bash"))),
        "the rule's id on the decision: {decisions:?}"
    );
    // The engine still reports the denied call's result — as an error —
    // but the capture never saw a dispatch, so the record is the
    // capture-less shape: the error flag, the engine's hash, and neither
    // the text nor a length.
    let call_id = denied[0]["call_id"].clone();
    let results: Vec<&serde_json::Value> = of_kind(&records, "tool.result")
        .into_iter()
        .filter(|result| result["call_id"] == call_id)
        .collect();
    assert_eq!(results.len(), 1, "{records:#?}");
    let data = &results[0]["data"];
    assert_eq!(data["is_error"], json!(true), "{data}");
    assert!(
        data["result_hash"]
            .as_str()
            .is_some_and(|hash| hash.starts_with("engine:") && hash.len() == "engine:".len() + 16),
        "the engine's own digest under its label: {data}"
    );
    assert!(
        data.get("result").is_none() && data.get("result_bytes").is_none(),
        "no text and no length for a call the capture never saw: {data}"
    );
}

#[test]
fn the_tui_run_writes_the_same_kinds_as_the_headless_run() {
    // The same script in both modes: every kind the headless run writes,
    // the TUI run writes too — the attach is one function, so neither
    // mode can record a story the other does not.
    let bodies = vec![
        sse_tool_call_turn("Bash", &json!({"command": "echo working"})),
        sse_text_turn("working on it"),
    ];
    let headless = Sandbox::sse(bodies.clone());
    let out = headless.dch(&["--telemetry", "do the thing"]);
    let headless_kinds: std::collections::BTreeSet<String> =
        kinds(&telemetry_file(&headless, &out.stderr))
            .into_iter()
            .collect();
    assert!(headless_kinds.contains("tool.result"), "{headless_kinds:?}");

    let sandbox = Sandbox::sse(bodies);
    let mut session = sandbox.dch_pty(&["--telemetry"]);
    session.expect("test-model", Duration::from_secs(20));
    session.send(b"do the thing\r");
    session.expect("working on it", Duration::from_secs(30));
    let (status, _screen) = session.quit_and_read(Duration::from_secs(20));
    assert!(status.success(), "the session exits cleanly");
    let tui_kinds: std::collections::BTreeSet<String> =
        kinds(&session_events(&sandbox.telemetry_dir()))
            .into_iter()
            .collect();
    assert!(
        tui_kinds.is_superset(&headless_kinds),
        "the TUI's kinds {tui_kinds:?} cover the headless run's {headless_kinds:?}"
    );
}

#[test]
fn a_mode_move_keeps_telemetry_attached() {
    // A mode move rebuilds the runner through the same builder as the
    // first one, so telemetry stays attached: the second run's story is
    // recorded whole, from its own `run.start` to its own `run.end`, under
    // a second session directory — a rebuilt runner is a new engine
    // session.
    let sandbox = Sandbox::sse(vec![
        sse_text_turn("first answer"),
        sse_text_turn("second answer"),
        sse_text_turn("third answer"),
    ]);
    let mut session = sandbox.dch_pty(&["--telemetry"]);
    session.expect("test-model", Duration::from_secs(20));
    session.send(b"first\r");
    session.expect("first answer", Duration::from_secs(30));
    session.send(b"/mode read_only\r");
    session.expect("read_only", Duration::from_secs(10));
    session.send(b"second\r");
    session.expect("second answer", Duration::from_secs(30));
    let (status, _screen) = session.quit_and_read(Duration::from_secs(20));
    assert!(status.success(), "the session exits cleanly");
    // A rebuilt runner is a new engine session, so its records are adopted
    // under a second telemetry session directory: one file per run, each
    // whole from its own `run.start` to its own `run.end`.
    let files = all_session_events(&sandbox.telemetry_dir());
    assert_eq!(files.len(), 2, "one file per engine session: {files:?}");
    for file in &files {
        let kinds = kinds(file);
        assert!(
            in_order(&kinds, &["run.start", "run.end"]),
            "a whole run in {}: {kinds:?}",
            file.display()
        );
    }
}

#[test]
fn the_session_line_is_the_runs_last_word_on_stderr() {
    // The run's last word on stderr is its closing line: the telemetry's
    // own words come before it — the skips are said at configure, and the
    // recorder is stopped before the line is built, so nothing it may
    // still say can follow it.
    let sandbox = Sandbox::sse(vec![sse_text_turn("done")]);
    let out = sandbox.dch(&["--telemetry", "say done"]);
    assert!(
        out.status.success(),
        "the run completes: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
    let last = stderr
        .lines()
        .rfind(|line| !line.trim().is_empty())
        .expect("a closing line");
    assert!(
        last.starts_with("dch: session ") && last.len() == "dch: session ".len() + 36,
        "the closing line is the run's last word: {last:?}"
    );
}

#[test]
fn the_flag_lands_relayed_spans_in_the_file() {
    // `--telemetry` alone means `full`, guarantees the file sink, and
    // the relay lifts loopctl's own span tree: the run's `agent.run`
    // opens and closes in the file, the close carrying the outcome
    // loopctl recorded on it. The provider's forensics land as
    // `model.wire`: loopctl emits one only when the response carries
    // rate-limit headers, so the server sends them, and the figures
    // arrive as sent — no request id, since the server sends none.
    let sandbox = Sandbox::with_server(CannedServer::sse_with_rate_limits(belt_bodies()));
    let out = sandbox.dch(&["--telemetry", "do the thing"]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "the run completes: {stderr}");
    let records = events_under(&sandbox.telemetry_dir());
    let spans: Vec<&serde_json::Value> = records
        .iter()
        .filter(|record| record["kind"] == "trace.span")
        .collect();
    let open = spans
        .iter()
        .find(|record| record["data"]["name"] == "agent.run" && record["data"]["phase"] == "open");
    let close = spans
        .iter()
        .find(|record| record["data"]["name"] == "agent.run" && record["data"]["phase"] == "close");
    assert!(
        open.is_some() && close.is_some(),
        "agent.run opens and closes in the file; records: {records:#?}"
    );
    let close = close.expect("checked just above");
    assert!(
        close["data"]["fields"].get("outcome").is_some(),
        "the close carries the outcome: {close:#?}"
    );
    let wires: Vec<&serde_json::Value> = records
        .iter()
        .filter(|record| record["kind"] == "model.wire")
        .collect();
    assert!(
        !wires.is_empty(),
        "forensics events are relayed: {records:#?}"
    );
    for wire in &wires {
        assert!(
            wire["data"].get("request_id").is_none(),
            "no request id from the canned server: {wire:#?}"
        );
        assert_eq!(wire["data"]["rate_limit_limit"], json!("100"), "{wire:#?}");
        assert_eq!(
            wire["data"]["rate_limit_remaining"],
            json!("50"),
            "{wire:#?}"
        );
        assert_eq!(wire["data"]["rate_limit_reset"], json!("7"), "{wire:#?}");
    }
}

#[test]
fn json_logs_emits_one_json_object_per_line() {
    // `json_logs = true` rebuilds the log layer in the json shape the
    // moment the configuration is known: every log line on stderr is
    // one JSON object with the timestamp, the level and the message,
    // one per event, and no text line survives beside them.
    let sandbox = belt_session();
    sandbox.extend_config("[telemetry]\njson_logs = true\n");
    let out = sandbox.dch_env(
        &["do the thing"],
        &[("RUST_LOG", "dch_loop::todo_nudge=debug")],
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "the run completes: {stderr}");
    let objects: Vec<serde_json::Value> = stderr
        .lines()
        .filter(|line| line.starts_with('{'))
        .map(|line| serde_json::from_str(line).expect("a JSON object per log line"))
        .collect();
    assert_eq!(objects.len(), 2, "one per event: {stderr}");
    for object in &objects {
        assert!(object["timestamp"].is_string(), "{object:#?}");
        assert!(object["level"].is_string(), "{object:#?}");
        assert!(object["fields"]["message"].is_string(), "{object:#?}");
    }
    assert!(
        !stderr.lines().any(is_log_line),
        "no text log line beside the JSON ones: {stderr}"
    );
}

#[test]
fn a_skipped_export_sink_is_recorded_in_the_file_and_reported() {
    // A configured file sink beside an export sink this build lacks: the
    // skip is said once the relay stands, so the run's own file holds it
    // as a `telemetry.sink` record naming the sink, and the operator gets
    // one line on stderr — with no log requested, the only two channels
    // that carry it.
    let sandbox = belt_session();
    sandbox.extend_config(
        "[telemetry]\ndetail = \"full\"\n[[telemetry.sinks]]\ntype = \"file\"\n\
         [[telemetry.sinks]]\ntype = \"http\"\nurl = \"https://logs.example/x\"\n",
    );
    let out = sandbox.dch(&["do the thing"]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "the run completes: {stderr}");
    assert!(
        stderr.contains("dch: the http sink: this sink is not built in this build"),
        "the operator is told: {stderr}"
    );
    let records = events_under(&sandbox.telemetry_dir());
    let skips: Vec<&serde_json::Value> = records
        .iter()
        .filter(|record| record["kind"] == "telemetry.sink")
        .collect();
    assert_eq!(skips.len(), 1, "exactly one skip record: {records:#?}");
    assert_eq!(
        skips[0]["data"]["sink"],
        json!("http"),
        "the skipped sink is named in its record"
    );
    assert!(
        skips[0]["data"]["reason"]
            .as_str()
            .is_some_and(|reason| reason.contains("not built in this build")),
        "{skips:#?}"
    );
}

#[test]
fn a_tui_session_records_its_run_into_the_file() {
    // The interactive path end to end: `--telemetry` on a TUI session, a
    // prompt answered, a quit — the run's spans and the model's wire
    // records land in the session's adopted file as the headless run's
    // do. The
    // flush interval is at its ceiling so nothing lands on a timer: what
    // the file holds, the turn's end and the session's exit wrote.
    let sandbox = Sandbox::with_server(CannedServer::sse_with_rate_limits(belt_bodies()));
    sandbox.extend_config("[telemetry]\nflush_ms = 60000\n");
    let mut session = sandbox.dch_pty(&["--telemetry"]);
    session.expect("test-model", Duration::from_secs(20));
    session.send(b"do the thing");
    session.send(b"\r");
    session.expect("noted, but not closing it", Duration::from_secs(30));
    let status = session.quit_and_finish(Duration::from_secs(20));
    assert!(status.success(), "the TUI exits cleanly: {status:?}");
    let records = events_under(&sandbox.telemetry_dir());
    assert!(
        records.iter().any(|record| record["kind"] == "trace.span"
            && record["data"]["name"] == "agent.run"
            && record["data"]["phase"] == "close"),
        "the run's span closes in the file: {records:#?}"
    );
    assert!(
        records.iter().any(|record| record["kind"] == "model.wire"),
        "and the provider's forensics reached it: {records:#?}"
    );
}

#[test]
fn a_level_in_the_configuration_installs_a_log_without_rust_log() {
    // `level` is the configuration's own ask for a log: with `RUST_LOG`
    // unset, `debug` installs a log at debug — the belt's DEBUG events
    // print on stderr as they do under the variable — in the text shape,
    // since `json_logs` is not set. The default, `off`, is the quiet
    // contract the sibling pin holds.
    let sandbox = belt_session();
    sandbox.extend_config("[telemetry]\nlevel = \"debug\"\n");
    let out = sandbox.dch(&["do the thing"]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "the run completes: {stderr}");
    assert!(
        stderr.contains("start-discipline reminder contributed")
            && stderr.contains("end-of-run follow-up offered"),
        "the configured level's log prints: {stderr}"
    );
    assert!(
        !stderr.contains("{\"timestamp\""),
        "the text shape, as no json_logs was asked: {stderr}"
    );
}
