//! A session's first file, and the session a switch resumes, through the
//! real binary.
//!
//! A TUI launch creates nothing: the store stays empty until a prompt is
//! submitted, and the first prompt opens the session the exit then
//! names. The `/sessions` picker therefore opens on the newest saved
//! conversation, and the prompt that follows a switch — its telemetry
//! with it — lands in the session that was picked.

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

use common::{CannedServer, Latch, Sandbox, sse_text_turn, strip_ansi};
use serde_json::Value;
use std::path::Path;
use std::time::{Duration, Instant};

/// The ids of the sessions that stand in the store, in name order.
///
/// A directory counts only when it holds a `session.json` — the one
/// file the listing and a resume read.
fn saved_sessions(sandbox: &Sandbox) -> Vec<String> {
    let Ok(entries) = std::fs::read_dir(sandbox.sessions_dir()) else {
        return Vec::new();
    };
    let mut ids: Vec<String> = entries
        .flatten()
        .map(|entry| entry.file_name().to_string_lossy().to_string())
        .filter(|name| uuid::Uuid::parse_str(name).is_ok())
        .filter(|name| {
            sandbox
                .sessions_dir()
                .join(name)
                .join("session.json")
                .is_file()
        })
        .collect();
    ids.sort();
    ids
}

/// The texts of a saved session's user rows, in file order.
fn prompts_of(sandbox: &Sandbox, id: &str) -> Vec<String> {
    let json = std::fs::read_to_string(sandbox.sessions_dir().join(id).join("session.json"))
        .expect("the session file");
    let envelope: Value = serde_json::from_str(&json).expect("valid json");
    envelope["messages"]
        .as_array()
        .expect("the messages")
        .iter()
        .filter(|message| message["role"] == "user")
        .map(|message| {
            message["text"]
                .as_str()
                .expect("a user row's text")
                .to_string()
        })
        .collect()
}

/// The sessions telemetry adopted under the sandbox's root, in name order.
fn telemetry_sessions(sandbox: &Sandbox) -> Vec<String> {
    let Ok(entries) = std::fs::read_dir(sandbox.telemetry_dir()) else {
        return Vec::new();
    };
    let mut ids: Vec<String> = entries
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| {
            path.is_dir()
                && path
                    .file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| uuid::Uuid::parse_str(name).is_ok())
        })
        .map(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .unwrap_or_default()
                .to_string()
        })
        .collect();
    ids.sort();
    ids
}

/// The records of one events file, in file order.
fn records_of(path: &Path) -> Vec<Value> {
    std::fs::read_to_string(path)
        .expect("the events file")
        .lines()
        .map(|line| serde_json::from_str(line).expect("a record per line"))
        .collect()
}

/// The session the exit's resume command names.
fn exit_session(screen: &str) -> String {
    let named = screen
        .lines()
        .rev()
        .find(|line| line.contains("dch --resume "))
        .expect("the exit names a session");
    named.trim_start_matches("dch --resume ").trim().to_string()
}

/// Wait until `ready` holds, and panic naming `why` if it never does.
fn wait_until(ready: impl Fn() -> bool, why: &str) {
    let deadline = Instant::now()
        .checked_add(Duration::from_secs(10))
        .expect("a deadline");
    while !ready() {
        assert!(Instant::now() < deadline, "{why}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// Run one headless task against the sandbox's server and return the id
/// it names on its way out.
fn seed_session(sandbox: &Sandbox, args: &[&str]) -> String {
    let out = sandbox.dch(args);
    assert!(
        out.status.success(),
        "the seeding run completes: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stderr)
        .lines()
        .rev()
        .find(|line| line.starts_with("dch: session "))
        .map(|line| line.trim_start_matches("dch: session ").trim().to_string())
        .expect("the seeding run names its session")
}

/// Assert the exit named `id` and nothing else, reading the raw screen.
fn exit_names(raw: &str, id: &str) {
    let screen = strip_ansi(raw);
    assert!(
        screen.contains(&format!("dch --resume {id}")),
        "the exit names the session that stands: {screen:?}"
    );
    assert_eq!(
        screen.matches("Resume with").count(),
        1,
        "one command, for the one session: {screen:?}"
    );
}

#[test]
fn a_launch_that_never_ran_leaves_no_session_and_names_none() {
    // The launch's own behaviour: the splash stands, the user quits, and
    // the store holds nothing — no directory, so nothing for `/sessions`
    // to list or the exit to name. Telemetry, on for the run, stays
    // staged under `pending/`: a run that never started is adopted by
    // no session.
    let sandbox = Sandbox::sse(vec![sse_text_turn("unusedword")]);
    let session = sandbox.dch_pty(&["--telemetry"]);
    session.expect("test-model", Duration::from_secs(20));
    assert!(
        saved_sessions(&sandbox).is_empty(),
        "nothing stands at the splash: {:?}",
        saved_sessions(&sandbox)
    );
    let (status, screen) = session.quit_and_read(Duration::from_secs(20));
    assert!(status.success(), "the TUI exits cleanly: {status:?}");
    assert!(
        saved_sessions(&sandbox).is_empty(),
        "a launch no prompt opened leaves no session: {:?}",
        saved_sessions(&sandbox)
    );
    let screen = strip_ansi(&screen);
    assert!(
        !screen.contains("Resume with"),
        "the exit names no session that does not stand: {screen:?}"
    );
    assert!(
        telemetry_sessions(&sandbox).is_empty(),
        "a run that never started is adopted by nothing: {:?}",
        telemetry_sessions(&sandbox)
    );
}

#[test]
fn a_prompt_opens_the_session_from_the_first_enter() {
    // The first Enter opens the session while its run is still in
    // flight: the file stands from the moment the prompt is claimed —
    // a run cancelled or killed before its turn ends loses no prompt —
    // and holds the prompt that opened it.
    let latch = Latch::new();
    let sandbox = Sandbox::with_server(CannedServer::sse_latched(
        vec![sse_text_turn("heldword")],
        latch.clone(),
    ));
    let mut session = sandbox.dch_pty(&[]);
    session.expect("test-model", Duration::from_secs(20));
    session.send(b"a held question\r");
    assert!(
        latch.wait_taken(1, Duration::from_secs(20)),
        "the run reached the provider and is held there"
    );
    wait_until(
        || saved_sessions(&sandbox).len() == 1,
        "the first Enter opens the session while its run is in flight",
    );
    let id = saved_sessions(&sandbox)[0].clone();
    wait_until(
        || prompts_of(&sandbox, &id) == ["a held question"],
        "the opened file holds the prompt that opened it",
    );
    latch.release();
    session.expect("heldword", Duration::from_secs(30));
    let (status, screen) = session.quit_and_read(Duration::from_secs(20));
    assert!(status.success(), "the TUI exits cleanly: {status:?}");
    assert_eq!(saved_sessions(&sandbox).as_slice(), [id.as_str()]);
    exit_names(&screen, &id);
}

#[test]
fn a_clear_then_an_exit_without_a_new_prompt_leaves_the_one_session() {
    // `/clear` moves the save target onto a fresh identity; a fresh
    // identity is a launch's — nothing stands until its own first
    // prompt. An exit right after the clear leaves the cleared session
    // whole and writes no empty successor for the exit to name.
    let sandbox = Sandbox::sse(vec![sse_text_turn("firstword"), sse_text_turn("spareword")]);
    let mut session = sandbox.dch_pty(&[]);
    session.expect("test-model", Duration::from_secs(20));
    session.send(b"beforeword prompt\r");
    session.expect("firstword", Duration::from_secs(30));
    session.send(b"/clear\r");
    session.expect("session cleared", Duration::from_secs(20));
    let (status, screen) = session.quit_and_read(Duration::from_secs(20));
    assert!(status.success(), "the TUI exits cleanly: {status:?}");
    let ids = saved_sessions(&sandbox);
    let [id] = ids.as_slice() else {
        panic!("the cleared session alone stands: {ids:?}");
    };
    assert_eq!(
        prompts_of(&sandbox, id),
        ["beforeword prompt"],
        "the cleared conversation is the one session's record"
    );
    let screen = strip_ansi(&screen);
    assert!(
        !screen.contains("Resume with"),
        "the exit names no fresh identity no prompt opened: {screen:?}"
    );
}

#[test]
fn the_sessions_picker_resumes_the_newest_conversation_and_telemetry_follows() {
    // The picker seats its cursor on the newest saved conversation. With
    // nothing written at a launch, that row is the seeded session — not
    // a launch of its own — so Enter resumes it, the next prompt lands
    // in its file, and the run's records land under its id: no launch
    // session is left behind in the store or adopted in telemetry. The
    // flush interval is at its ceiling so nothing lands on a timer: what
    // the file holds, the turns' ends and the session's exit wrote.
    let sandbox = Sandbox::with_server(CannedServer::sse_with_rate_limits(vec![
        sse_text_turn("seededword"),
        sse_text_turn("secondword"),
        sse_text_turn("secondword"),
    ]));
    sandbox.extend_config("[telemetry]\nflush_ms = 60000\n");
    let resumed = seed_session(&sandbox, &["--telemetry", "seedword prompt"]);
    let mut session = sandbox.dch_pty(&["--telemetry"]);
    session.expect("test-model", Duration::from_secs(20));
    session.send(b"/sessions\r");
    session.expect("resume", Duration::from_secs(20));
    session.send(b"\r");
    session.expect("seedword prompt", Duration::from_secs(20));
    session.send(b"followup prompt\r");
    session.expect("secondword", Duration::from_secs(30));
    let (status, screen) = session.quit_and_read(Duration::from_secs(20));
    assert!(status.success(), "the TUI exits cleanly: {status:?}");
    assert_eq!(
        saved_sessions(&sandbox).as_slice(),
        [resumed.as_str()],
        "the picked session is the store's one session"
    );
    assert_eq!(
        prompts_of(&sandbox, &resumed),
        ["seedword prompt", "followup prompt"],
        "the prompt after the switch landed in the picked session"
    );
    exit_names(&screen, &resumed);
    assert_eq!(
        telemetry_sessions(&sandbox).as_slice(),
        [resumed.as_str()],
        "telemetry adopted the picked session alone"
    );
    let file = sandbox.telemetry_dir().join(&resumed).join("events.jsonl");
    let records = records_of(&file);
    let starts: Vec<&str> = records
        .iter()
        .filter(|record| record["kind"] == "run.start")
        .map(|record| record["session"].as_str().expect("a session"))
        .collect();
    assert_eq!(
        starts,
        [resumed.as_str(), resumed.as_str()],
        "both runs record under the picked session"
    );
}

#[test]
fn a_resume_before_any_prompt_leaves_no_launch_session_behind() {
    // A `/resume` typed onto the splash adopts the saved session before
    // any prompt ran: the launch has nothing of its own to leave, so the
    // resumed session is the store's one session and the exit names it.
    let sandbox = Sandbox::sse(vec![
        sse_text_turn("seededword"),
        sse_text_turn("secondword"),
        sse_text_turn("secondword"),
    ]);
    let resumed = seed_session(&sandbox, &["seedword prompt"]);
    let mut session = sandbox.dch_pty(&[]);
    session.expect("test-model", Duration::from_secs(20));
    session.send(format!("/resume {resumed}\r").as_bytes());
    session.expect("seedword prompt", Duration::from_secs(20));
    session.send(b"followup prompt\r");
    session.expect("secondword", Duration::from_secs(30));
    let (status, screen) = session.quit_and_read(Duration::from_secs(20));
    assert!(status.success(), "the TUI exits cleanly: {status:?}");
    assert_eq!(
        saved_sessions(&sandbox).as_slice(),
        [resumed.as_str()],
        "no launch session stands beside the resumed one"
    );
    assert_eq!(
        prompts_of(&sandbox, &resumed),
        ["seedword prompt", "followup prompt"]
    );
    exit_names(&screen, &resumed);
}

#[test]
fn a_prompt_after_a_clear_opens_the_successor_and_it_resumes_alone() {
    // `/clear` moves the save target onto a fresh identity; the next
    // prompt opens it, and the exit names it. The cleared conversation
    // stands whole in its own file, and a resume of the successor sees
    // the successor's prompts alone.
    let sandbox = Sandbox::sse(vec![
        sse_text_turn("firstword"),
        sse_text_turn("secondword"),
        sse_text_turn("resumedword"),
        sse_text_turn("resumedword"),
    ]);
    let mut session = sandbox.dch_pty(&[]);
    session.expect("test-model", Duration::from_secs(20));
    session.send(b"beforeword prompt\r");
    session.expect("firstword", Duration::from_secs(30));
    session.send(b"/clear\r");
    session.expect("session cleared", Duration::from_secs(20));
    session.send(b"afterword prompt\r");
    session.expect("secondword", Duration::from_secs(30));
    let (status, screen) = session.quit_and_read(Duration::from_secs(20));
    assert!(status.success(), "the TUI exits cleanly: {status:?}");
    let ids = saved_sessions(&sandbox);
    assert_eq!(
        ids.len(),
        2,
        "the cleared session and its successor stand: {ids:?}"
    );
    let screen = strip_ansi(&screen);
    let successor = exit_session(&screen);
    exit_names(&screen, &successor);
    assert_eq!(
        prompts_of(&sandbox, &successor),
        ["afterword prompt"],
        "the successor holds its own prompt alone"
    );
    let cleared = ids
        .iter()
        .find(|id| **id != successor)
        .expect("the cleared session stands");
    assert_eq!(
        prompts_of(&sandbox, cleared),
        ["beforeword prompt"],
        "the cleared conversation stands whole in its own file"
    );
    let resumed = sandbox.dch(&["--resume", &successor, "followup prompt"]);
    assert!(
        resumed.status.success(),
        "the successor resumes: {}",
        String::from_utf8_lossy(&resumed.stderr)
    );
    let requests = sandbox.requests();
    let shown = requests.last().expect("the resumed run's request");
    assert!(
        shown.contains("afterword prompt") && !shown.contains("beforeword prompt"),
        "the successor's resume carries its conversation alone: {shown}"
    );
}

#[test]
fn a_resume_of_an_empty_saved_session_stands_opened_and_re_seeds_its_machine_half() {
    // The session file stands whatever its transcript holds: a resume of
    // an empty saved session — the kind earlier launches left behind —
    // opens the target like any other resume, so the first prompt the
    // user sends lands in the standing file instead of being dropped by
    // the closed-target rule.
    let sandbox = Sandbox::sse(vec![sse_text_turn("afterword")]);
    let seeded = seed_session(&sandbox, &["seedword prompt"]);
    let file = sandbox.sessions_dir().join(&seeded).join("session.json");
    let mut value: Value =
        serde_json::from_str(&std::fs::read_to_string(&file).expect("the seeded file"))
            .expect("parses");
    value["messages"] = Value::Array(Vec::new());
    std::fs::write(&file, serde_json::to_string_pretty(&value).expect("writes"))
        .expect("the emptied file written");
    // The machine sibling is the newer half, so the loader keeps it over
    // the emptied display and the launch has a machine half to seed —
    // the half a closed target would drop.
    let machine = sandbox.sessions_dir().join(&seeded).join("machine.json");
    let mut machine_value: Value =
        serde_json::from_str(&std::fs::read_to_string(&machine).expect("the machine file"))
            .expect("parses");
    machine_value["saved_at"] = Value::String("2030-01-01T00:00:00Z".to_string());
    std::fs::write(
        &machine,
        serde_json::to_string_pretty(&machine_value).expect("writes"),
    )
    .expect("the machine stamp written");

    let mut session = sandbox.dch_pty(&["--resume", &seeded]);
    session.expect("test-model", Duration::from_secs(20));
    wait_until(
        || {
            std::fs::read_to_string(&machine)
                .ok()
                .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
                .map(|v| v["saved_at"] != Value::String("2030-01-01T00:00:00Z".to_string()))
                .is_some_and(|stale| stale)
        },
        &format!(
            "the opened target re-stamps the machine half the launch seeded: machine {:?} | display messages {:?}",
            std::fs::read_to_string(&machine).unwrap_or_default(),
            value["messages"],
        ),
    );
    session.send(b"followup prompt\r");
    wait_until(
        || prompts_of(&sandbox, &seeded).contains(&"followup prompt".to_string()),
        "the prompt lands in the standing file",
    );
    let (status, screen) = session.quit_and_read(Duration::from_secs(20));
    assert!(status.success(), "the TUI exits cleanly: {status:?}");
    exit_names(&strip_ansi(&screen), &seeded);
}

#[test]
fn a_session_where_no_permission_was_answered_leaves_no_permissions_file() {
    // The publish that opens a session asks for a permissions save only
    // when something stands to write: a session where no permission was
    // ever answered leaves no file behind — the fresh session's own
    // file stays empty until its own press.
    let sandbox = Sandbox::sse(vec![sse_text_turn("plainword")]);
    let mut session = sandbox.dch_pty(&[]);
    session.expect("test-model", Duration::from_secs(20));
    session.send(b"a plain prompt\r");
    session.expect("plainword", Duration::from_secs(30));
    let (status, _) = session.quit_and_read(Duration::from_secs(20));
    assert!(status.success(), "the TUI exits cleanly: {status:?}");
    wait_until(|| saved_sessions(&sandbox).len() == 1, "the session stands");
    let dir = sandbox
        .sessions_dir()
        .join(saved_sessions(&sandbox)[0].clone());
    assert!(
        !dir.join("permissions.json").exists(),
        "no permission was ever answered, so the session keeps no permissions file: {:?}",
        std::fs::read_dir(&dir).map(|entries| entries
            .flatten()
            .map(|entry| entry.file_name())
            .collect::<Vec<_>>())
    );
}

#[test]
fn a_hard_exit_after_a_clear_leaves_the_cleared_conversation_out_of_the_successor() {
    // A landed clear rewinds the engine and rotates the target, and the
    // next prompt opens the fresh session while its run is still in
    // flight. A hard exit before that run's first turn settles once
    // published the cleared conversation — the machine cell's leftover —
    // as the fresh session's engine half: the successor's files then
    // disagreed, and a resume replayed the cleared prompt to the model.
    // Neither half of the successor may carry the cleared text, and a
    // resume's first request must carry the new prompt alone.
    let latch = Latch::new();
    let sandbox = Sandbox::with_server(CannedServer::sse_latched(
        vec![
            sse_text_turn("firstword"),
            sse_text_turn("heldword"),
            sse_text_turn("afterword"),
        ],
        latch.clone(),
    ));
    let mut session = sandbox.dch_pty(&[]);
    session.expect("test-model", Duration::from_secs(20));
    // Turn one completes: its request is held, then let go.
    session.send(b"beforeword prompt\r");
    assert!(
        latch.wait_taken(1, Duration::from_secs(20)),
        "the first run reached the provider"
    );
    latch.release();
    session.expect("firstword", Duration::from_secs(30));
    session.send(b"/clear\r");
    session.expect("session cleared", Duration::from_secs(20));
    // The successor's first run is held mid-turn when the hard exit lands.
    session.send(b"afterword prompt\r");
    assert!(
        latch.wait_taken(2, Duration::from_secs(20)),
        "the successor's run reached the provider"
    );
    wait_until(
        || {
            saved_sessions(&sandbox).len() == 2
                && saved_sessions(&sandbox)
                    .iter()
                    .any(|id| prompts_of(&sandbox, id) == ["afterword prompt".to_string()])
        },
        "the fresh target opens with its own prompt",
    );
    let successor = saved_sessions(&sandbox)
        .into_iter()
        .find(|id| prompts_of(&sandbox, id) == ["afterword prompt".to_string()])
        .expect("the successor stands");
    let machine = sandbox.sessions_dir().join(&successor).join("machine.json");
    // The writer lands a published machine half microseconds after the
    // display half beside it, and the kill must not overtake that write
    // or a stale half reads as absent: the grace waits for the half to
    // appear when one was published, and a successor published none
    // simply uses it up.
    let settled = Instant::now()
        .checked_add(Duration::from_millis(1500))
        .expect("a deadline");
    while !machine.exists() && Instant::now() < settled {
        std::thread::sleep(Duration::from_millis(25));
    }
    // The hard exit: SIGKILL mid-run, before the held turn settles.
    let delivered = unsafe { libc::kill(session.pid().cast_signed(), libc::SIGKILL) == 0 };
    assert!(delivered, "the kill signal was sent");
    drop(session.finish(Duration::from_secs(10)));
    // Let the held answer go: the dead socket consumes it, and the
    // scripted turn is spent, exactly as a live provider would have
    // answered.
    latch.release();
    // The resume's own answer needs its permit too.
    latch.release();

    if let Ok(raw) = std::fs::read_to_string(&machine) {
        assert!(
            !raw.contains("beforeword"),
            "the successor's machine half carries no cleared text: {raw}"
        );
    }
    let resumed = sandbox.dch(&["--resume", &successor, "followup prompt"]);
    assert!(
        resumed.status.success(),
        "the successor resumes: {}",
        String::from_utf8_lossy(&resumed.stderr)
    );
    let requests = sandbox.requests();
    let shown = requests.last().expect("the resumed request");
    assert!(
        shown.contains("followup prompt") && shown.contains("afterword prompt"),
        "the resume carries the successor's conversation: {shown}"
    );
    assert!(
        !shown.contains("beforeword"),
        "the cleared prompt is not replayed to the model: {shown}"
    );
}
