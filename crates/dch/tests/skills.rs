#![allow(
    clippy::expect_used,
    clippy::unwrap_used,
    clippy::panic,
    clippy::missing_panics_doc,
    clippy::indexing_slicing
)]
//! Agent Skills through the binary: the catalog on the wire from a project root,
//! the section's switch, a rule's hiding, and a loaded body that survives resume.
//!
//! Every test plants a skill under the sandbox's workdir — never the user's home,
//! which the sandbox replaces — and reads the recorded requests the way the
//! loop's own wire pins do.

mod common;

use common::CannedServer;
use common::Sandbox;
use common::sse_text_turn;
use common::sse_tool_call_turn;
use serde_json::json;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;

/// Plant a skill `name` under `workdir/<root>/<name>`, with one bundled reference.
fn plant_skill(workdir: &Path, root: &str, name: &str) {
    let dir = workdir.join(root).join(name);
    std::fs::create_dir_all(&dir).expect("the skill directory");
    std::fs::write(
        dir.join("SKILL.md"),
        "---\nname: ".to_owned() + name + "\ndescription: Use when a PDF is mentioned.\n---\n# PDF work\n\nFill the form with qpdf.\n",
    )
    .expect("the skill file");
    std::fs::write(dir.join("FORMS.md"), "The form templates.").expect("the bundled file");
}

/// The one saved session's id, after a run that saved exactly one.
fn only_session(sb: &Sandbox) -> String {
    let session_dir = std::fs::read_dir(sb.sessions_dir())
        .expect("sessions dir exists")
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .find(|path| path.join("session.json").is_file())
        .expect("the one saved session");
    session_dir
        .file_name()
        .expect("the session directory names its id")
        .to_string_lossy()
        .into_owned()
}

#[test]
fn catalog_reaches_the_provider_from_a_project_root() {
    let sb = Sandbox::sse(vec![sse_text_turn("ok")]);
    plant_skill(sb.workdir(), ".claude/skills", "pdf");
    let out = sb.dch(&["make a pdf"]);
    assert!(
        out.status.success(),
        "the run completes: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let requests = sb.requests();
    let first = &requests[0];
    assert!(first.contains("## Skill"), "the catalog section:\n{first}");
    assert!(
        first.contains("<skill name=\\\"pdf\\\""),
        "the skill's entry, quotes JSON-escaped:\n{first}"
    );
    assert!(
        first.contains("\"enum\":[\"pdf\"]"),
        "the Skill schema's enum on the wire:\n{first}"
    );
    assert!(
        first.contains("Skills listed under `## Skill` are procedures other people wrote"),
        "the discipline sentence:\n{first}"
    );
}

#[test]
fn skills_disabled_removes_tool_and_section() {
    let sb = Sandbox::sse(vec![sse_text_turn("ok")]);
    plant_skill(sb.workdir(), ".claude/skills", "pdf");
    sb.extend_config("[skills]\nenabled = false\n");
    let out = sb.dch(&["make a pdf"]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let first = &sb.requests()[0];
    assert!(!first.contains("## Skill"), "no section when off:\n{first}");
    assert!(
        !first.contains("\"name\":\"Skill\""),
        "no tool when off:\n{first}"
    );
    assert!(
        !first.contains("Skills listed under"),
        "no discipline when off:\n{first}"
    );
}

#[test]
fn denied_skill_tool_hides_catalog() {
    let sb = Sandbox::sse(vec![sse_text_turn("ok")]);
    plant_skill(sb.workdir(), ".claude/skills", "pdf");
    sb.extend_config("[[permissions.rules]]\ntool = \"Skill\"\noutcome = \"deny\"\n");
    let out = sb.dch(&["make a pdf"]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let first = &sb.requests()[0];
    assert!(!first.contains("## Skill"), "hidden, not blocked:\n{first}");
    assert!(
        !first.contains("\"name\":\"Skill\""),
        "hidden, not blocked:\n{first}"
    );
}

#[test]
fn activation_rides_the_binary_and_survives_resume() {
    let turns = Arc::new(AtomicUsize::new(0));
    let counted = Arc::clone(&turns);
    let server = CannedServer::sse_conditional(move |_| {
        if counted.fetch_add(1, Ordering::SeqCst) == 0 {
            sse_tool_call_turn("Skill", &json!({"skill": "pdf"}))
        } else {
            sse_text_turn("done")
        }
    });
    let sb = Sandbox::with_server(server);
    plant_skill(sb.workdir(), ".claude/skills", "pdf");
    let first = sb.dch(&["make a pdf"]);
    assert!(
        first.status.success(),
        "the first run completes: {}",
        String::from_utf8_lossy(&first.stderr)
    );
    let id = only_session(&sb);
    let first_of_resumed = sb.requests().len();
    let second = sb.dch(&["--resume", &id, "continue"]);
    assert!(
        second.status.success(),
        "the resumed run completes: {}",
        String::from_utf8_lossy(&second.stderr)
    );
    let requests = sb.requests();
    let after_load = &requests[1];
    assert!(
        after_load.contains("<skill_content name=\\\"pdf\\\">"),
        "the activation result rides the wire:\n{after_load}"
    );
    assert!(
        after_load.contains("Fill the form with qpdf."),
        "{after_load}"
    );
    assert!(after_load.contains("<skill_resources>"), "{after_load}");
    let resumed = &requests[first_of_resumed];
    assert!(
        resumed.contains("<skill_content name=\\\"pdf\\\">")
            && resumed.contains("Fill the form with qpdf."),
        "the loaded body survives resume, verbatim:\n{resumed}"
    );
}

#[test]
fn headless_skill_flag_prepends_the_body() {
    let sb = Sandbox::sse(vec![sse_text_turn("ok")]);
    plant_skill(sb.workdir(), ".agents/skills", "pdf");
    let out = sb.dch(&["--skill", "pdf", "make a pdf"]);
    assert!(
        out.status.success(),
        "the run completes: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let first = &sb.requests()[0];
    let skill_at = first
        .find("<skill_content name=\\\"pdf\\\">")
        .expect("the skill's rendered body reaches the first turn");
    let task_at = first
        .find("make a pdf")
        .expect("the task text reaches it too");
    assert!(
        skill_at < task_at,
        "the skill block comes before the task text:\n{first}"
    );
    assert!(first.contains("Fill the form with qpdf."), "{first}");
}

#[test]
fn headless_skill_flag_names_the_session_from_the_task_not_the_preload() {
    let sb = Sandbox::sse(vec![sse_text_turn("ok")]);
    let dir = sb.workdir().join(".agents/skills/bulk");
    std::fs::create_dir_all(&dir).expect("the skill directory");
    std::fs::write(
        dir.join("SKILL.md"),
        format!(
            "---\nname: bulk\ndescription: Use when a form is filled.\n---\n# Bulk work\n\n{}\n",
            "SKILLBODY".repeat(400)
        ),
    )
    .expect("the skill file");
    let out = sb.dch(&["--skill", "bulk", "fill the tax form"]);
    assert!(
        out.status.success(),
        "the run completes: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let namings = sb.naming_requests();
    assert_eq!(
        namings.len(),
        1,
        "the untitled run fires one naming call: {namings:?}"
    );
    let body = namings.first().expect("the naming call went out");
    assert!(
        body.contains("fill the tax form"),
        "the title coins from the user's own task, not the skill the turn carried: {body}"
    );
    assert!(
        !body.contains("SKILLBODY"),
        "the skill's body stays out of the naming call — past the cap it would fill the whole prompt: {body}"
    );
}

#[test]
fn headless_unknown_skill_exits_with_the_config_error() {
    let sb = Sandbox::sse(vec![sse_text_turn("ok")]);
    plant_skill(sb.workdir(), ".agents/skills", "pdf");
    let out = sb.dch(&["--skill", "nope", "hi"]);
    assert_eq!(
        out.status.code(),
        Some(1),
        "the configuration-error exit, not a run's failure (2)"
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("nope"), "the name tried:\n{stderr}");
    assert!(stderr.contains("pdf"), "the names available:\n{stderr}");
    assert!(
        sb.requests().is_empty(),
        "no request reaches the server: {:?}",
        sb.requests()
    );
}

#[test]
fn headless_skill_flag_honours_user_invocable_false() {
    let sb = Sandbox::sse(vec![sse_text_turn("ok")]);
    let dir = sb.workdir().join(".agents/skills/hidden");
    std::fs::create_dir_all(&dir).expect("the skill directory");
    std::fs::write(
        dir.join("SKILL.md"),
        "---\nname: hidden\ndescription: For the model only.\nuser-invocable: false\n---\n# Hidden\n",
    )
    .expect("the skill file");
    let out = sb.dch(&["--skill", "hidden", "hi"]);
    assert!(
        !out.status.success(),
        "a user-uninvocable skill is refused on the flag"
    );
    assert!(String::from_utf8_lossy(&out.stderr).contains("hidden"));
    assert!(sb.requests().is_empty(), "no request reaches the server");
}

#[test]
fn activation_survives_compaction() {
    let turns = Arc::new(AtomicUsize::new(0));
    let counted = Arc::clone(&turns);
    let server = CannedServer::sse_conditional(move |_| {
        let turn = counted.fetch_add(1, Ordering::SeqCst);
        match turn {
            0 => sse_tool_call_turn("Skill", &json!({"skill": "pdf"})),
            1..=45 => sse_tool_call_turn(
                "Bash",
                &json!({"command": format!("head -c 2000 /dev/zero | tr '\\0' 'a'; echo PAD{turn}")}),
            ),
            _ => sse_text_turn("done"),
        }
    });
    let sb = Sandbox::with_server_configured(
        server,
        "context_window = 40000",
        "compactor = \"truncating\"\ncompact_threshold = 50\n",
    );
    plant_skill(sb.workdir(), ".agents/skills", "pdf");
    let out = sb.dch(&["make a pdf"]);
    assert!(
        out.status.success(),
        "the run completes: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let requests = sb.requests();
    assert!(
        requests.len() >= 7,
        "the run had its turns: {}",
        requests.len()
    );
    let last = requests.last().expect("requests recorded");
    assert!(
        last.contains("<skill_content name=\\\"pdf\\\"")
            && last.contains("Fill the form with qpdf."),
        "the durable activation survives the compaction:\n{last}"
    );
    assert!(
        !last.contains("PAD1"),
        "the first padding was compacted away — so a compaction ran; the turns are many and small so the preserved tail fits the pass's target and the compactor can shrink at all:\n{last}"
    );
}
