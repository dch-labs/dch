//! A headless resume names the session settings today's defaults refuse.
//!
//! `resolve_launch` drops the refused entries and the TUI's launch
//! notice names them; headless said nothing while the run proceeded
//! without the setting, and the saver carried the file as stored, so
//! the refused entry was written straight back behind the silence.
//! This drives the real binary through `--resume` with an envelope
//! whose overlay carries a value the defaults refuse, and asserts the
//! report lands on the operator's terminal and the refused entry is
//! not written back into the session file the run saves.

#![allow(
    clippy::expect_used,
    clippy::unwrap_used,
    clippy::panic,
    clippy::missing_panics_doc,
    clippy::missing_errors_doc
)]

mod common;

use std::io::Write as _;

const INCIDENT: &str = "41cee350-6a61-4e6f-b1df-62caa60280eb";

#[test]
fn a_headless_resume_names_the_settings_the_defaults_refuse() {
    // The frozen-incident fixture stands in for any saved session: its
    // envelope gains one overlay entry of the wrong shape, which no
    // defaults version ever accepted — the entry a resume must name
    // and drop.
    let fixture = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/frozen-41cee350")
        .join(INCIDENT);

    let sb = common::Sandbox::with_server(common::CannedServer::sse(vec![common::sse_text_turn(
        "resumed fine",
    )]));
    let sessions = sb.sessions_dir().join(INCIDENT);
    std::fs::create_dir_all(&sessions).expect("sessions dir");
    let bytes = std::fs::read(fixture.join("machine.json")).expect("fixture machine half");
    let mut file = std::fs::File::create(sessions.join("machine.json")).unwrap();
    file.write_all(&bytes).unwrap();
    let mut envelope: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(fixture.join("session.json")).expect("fixture session"),
    )
    .expect("the fixture envelope parses");
    if let Some(object) = envelope.as_object_mut() {
        object.insert(
            "config".to_string(),
            serde_json::json!({ "runner": { "max_turns": "not-a-number" } }),
        );
    }
    let mut file = std::fs::File::create(sessions.join("session.json")).unwrap();
    file.write_all(envelope.to_string().as_bytes()).unwrap();

    let out = sb.dch(&["--resume", INCIDENT, "say resumed fine"]);
    assert!(
        out.status.success(),
        "the refused entry does not stop the run: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("runner.max_turns"),
        "the report names the setting the defaults refused: {stderr}"
    );

    let saved: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(sessions.join("session.json"))
            .expect("the session file after the run"),
    )
    .expect("the saved envelope parses");
    let carried = saved
        .get("config")
        .cloned()
        .unwrap_or(serde_json::json!({}));
    assert!(
        carried
            .get("runner")
            .and_then(|runner| runner.get("max_turns"))
            .is_none(),
        "the refused entry is not written back behind the report: {carried}"
    );
}
