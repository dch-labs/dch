//! The telemetry subscriber through the real binary, end to end.
//!
//! These drive the binary against a canned provider and read what it left
//! behind: the `RUST_LOG` output, byte for byte against a golden taken
//! before the subscriber changed; the quiet contract, with no file under
//! the home; the relayed spans a `--telemetry` run lands in the telemetry
//! tree, staged under `pending/` until a run names the session; and the
//! JSON shape `json_logs` asks for.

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

/// Every line of the run's events file, where the binary writes it today,
/// parsed.
///
/// One events file under the root, and the staged one under `pending/`: the
/// file sink stages a run there until a `run.start` names the session, and
/// the binary emits no `run.start`, so a run's records stage for the whole
/// process. A second file, or one anywhere else, fails the pins — they
/// read the run's records where they are, never the first file a walk
/// finds.
fn events_under(root: &std::path::Path) -> Vec<serde_json::Value> {
    let file = events_file(root);
    let text = std::fs::read_to_string(&file).expect("the events file reads");
    text.lines()
        .map(|line| serde_json::from_str(line).expect("a record per line"))
        .collect()
}

/// The run's events file: the one `events*.jsonl` under `root`, and the
/// staged one under `pending/`.
///
/// Exactly one, since one run writes one file; under `pending/`, since no
/// `run.start` has named a session for the sink to adopt it under. Both
/// are asserted, so a run that left a second file behind, or one in a
/// session directory, is a change these pins have to account for rather
/// than one they absorb.
fn events_file(root: &std::path::Path) -> std::path::PathBuf {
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
    assert!(
        file.strip_prefix(root)
            .is_ok_and(|rest| rest.starts_with("pending")),
        "the run's records are staged under pending/, not adopted: {}",
        file.display()
    );
    file.clone()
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
    // records land in the staged file as the headless run's do. The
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
