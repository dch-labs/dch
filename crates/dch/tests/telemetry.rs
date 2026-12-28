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

#[cfg(any(feature = "telemetry-http", feature = "telemetry-otel"))]
use common::ScriptedServer;
use common::{CannedServer, Latch, Sandbox, sse_text_turn, sse_tool_call_turn};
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
        let mut line = mask_timestamp(line);
        line = line.split(' ').map(mask_uuid).collect::<Vec<_>>().join(" ");
        out.push_str(&line);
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

/// The kinds of `records`, in file order.
fn kinds_of(records: &[serde_json::Value]) -> Vec<String> {
    records
        .iter()
        .map(|record| record["kind"].as_str().expect("a kind").to_string())
        .collect()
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
        // Written beside the golden and moved into its place once whole: a
        // direct write truncates it first, and a comparison run reading in
        // that window would report drift the log never showed. The
        // temporary's name is this process's own, so two recordings never
        // share one.
        let temporary = path.with_extension(format!("golden.{}.tmp", std::process::id()));
        if let Err(error) = std::fs::write(&temporary, &stderr) {
            drop(std::fs::remove_file(&temporary));
            panic!("the golden's temporary cannot be written: {error}");
        }
        std::fs::rename(&temporary, &path).expect("the golden is written");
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

#[cfg(unix)]
#[test]
fn a_child_whose_descendant_holds_its_output_still_returns_within_the_bound() {
    // A child that leaves a descendant behind holding its stderr: the
    // child exits and the descendant does not. The follower captures into
    // files, so nothing waits for the descendant's EOF — the output comes
    // back with the child's status within the bound. Behind pipes, the
    // wait for EOF had no bound at all, and the follower hung. A stand-in
    // stands for dch, since the real one waits for its tools' children.
    // The descendant writes to its stderr seconds after the child is gone,
    // and the capture is read to the length it had at the exit: what the
    // descendant writes later is not the child's output, and is not read.
    // Unix alone: the stand-in is a shell script, run through the shell.
    let sandbox = Sandbox::sse(Vec::new());
    let script = sandbox.workdir().join("leaky-child.sh");
    std::fs::write(
        &script,
        "#!/bin/sh\n(sleep 3; echo late-from-descendant >&2) &\necho child-out\nexit 0\n",
    )
    .expect("the stand-in");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755))
            .expect("executable");
    }
    let started = std::time::Instant::now();
    let out = sandbox
        .with_binary(&script)
        .dch_env_within(&[], &[], Duration::from_secs(15))
        .expect("the follower returns within the bound, descendant or not");
    assert!(out.status.success(), "the stand-in's own status: {out:?}");
    assert!(
        started.elapsed() < Duration::from_secs(15),
        "and well inside it: {:?}",
        started.elapsed()
    );
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "child-out\n",
        "the child's own output is captured"
    );
    assert!(
        !String::from_utf8_lossy(&out.stderr).contains("late-from-descendant"),
        "and nothing the descendant writes after the exit is: {:?}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[cfg(unix)]
#[test]
fn a_stand_in_a_writer_still_holds_spawns_once_the_writer_lets_go() {
    // The stand-in is held open for writing when the spawner asks for it —
    // as a linker still finishing a binary holds it, or whatever else
    // touches a file just written on a shared runner — and the kernel
    // answers "Text file busy". The writer is released only once the
    // spawner has met that answer itself: the hook hears its first busy
    // attempt and lets the writer go, so the run starts by the retry alone.
    // Before, the release was a timer's, and a test thread descheduled past
    // it let a single-attempt spawner pass every assertion.
    let sandbox = Sandbox::sse(Vec::new());
    let script = sandbox.workdir().join("held.sh");
    std::fs::write(&script, "#!/bin/sh\necho held-out\nexit 0\n").expect("the stand-in");
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755))
            .expect("executable");
    }
    let held = std::fs::OpenOptions::new()
        .write(true)
        .open(&script)
        .expect("a writer holds the stand-in");
    match std::process::Command::new(&script)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
    {
        Err(error) => assert_eq!(
            error.kind(),
            std::io::ErrorKind::ExecutableFileBusy,
            "the premise: the kernel refuses the exec while a writer holds the file"
        ),
        Ok(mut child) => {
            let _reaped = child.wait();
            panic!("the premise failed: the exec went through while a writer held the file");
        }
    }
    let (busy, heard) = std::sync::mpsc::channel();
    let releaser = std::thread::spawn(move || {
        heard
            .recv_timeout(Duration::from_secs(10))
            .expect("the spawner meets its own busy answer before the writer goes");
        drop(held);
    });
    let out = sandbox
        .with_binary(&script)
        .observe_spawn_busy(move || {
            let _told = busy.send(());
        })
        .dch_env_within(&[], &[], Duration::from_secs(15))
        .expect("the spawn is asked again until the writer lets go");
    releaser.join().expect("the releaser ends");
    assert!(out.status.success(), "the stand-in's own status: {out:?}");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "held-out\n",
        "the child's output is captured"
    );
}

/// The kernel's busy answer, as a scripted spawn hands it back.
fn busy_answer() -> std::io::Error {
    std::io::Error::new(std::io::ErrorKind::ExecutableFileBusy, "Text file busy")
}

#[cfg(unix)]
#[test]
fn a_spawn_busy_past_the_run_s_bound_is_returned_within_the_bound() {
    // A stand-in a writer holds for four hundred milliseconds, and a run
    // bound to a hundred: the spawn is asked again only while the bound
    // lasts, and the busy answer is returned as an error within it — never
    // a panic, and never a run that outlives its bound by waiting out the
    // writer. Before, the spawner's own five-second budget ran whole, and
    // the bound began only once the spawn returned.
    let sandbox = Sandbox::sse(Vec::new());
    let script = sandbox.workdir().join("held.sh");
    std::fs::write(&script, "#!/bin/sh\nexit 0\n").expect("the stand-in");
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755))
            .expect("executable");
    }
    let held = std::fs::OpenOptions::new()
        .write(true)
        .open(&script)
        .expect("a writer holds the stand-in");
    let releaser = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(400));
        drop(held);
    });
    let started = std::time::Instant::now();
    let out = sandbox
        .with_binary(&script)
        .dch_env_within(&[], &[], Duration::from_millis(100));
    let elapsed = started.elapsed();
    releaser.join().expect("the releaser ends");
    let error =
        out.expect_err("the spawn is busy past the bound: the error is returned, not a panic");
    assert_eq!(
        error.kind(),
        std::io::ErrorKind::ExecutableFileBusy,
        "the busy answer, as it came"
    );
    assert!(
        elapsed < Duration::from_millis(300),
        "and within the run's bound, well before the writer lets go: {elapsed:?}"
    );
}

#[cfg(unix)]
#[test]
fn the_spawner_asks_again_while_busy_and_spawns_once_the_answer_changes() {
    // The scripted spawn answers busy twice, then starts a child: three
    // attempts, each busy answer heard as it came, and the child is the
    // spawner's answer. The child is `true`, which exits at once, reaped
    // here so nothing is left behind.
    let attempts = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let heard = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let (asked, told) = (
        std::sync::Arc::clone(&attempts),
        std::sync::Arc::clone(&heard),
    );
    let mut child = common::spawn_retrying_while_busy(
        move || {
            if asked.fetch_add(1, std::sync::atomic::Ordering::SeqCst) < 2 {
                return Err(busy_answer());
            }
            std::process::Command::new("true").spawn()
        },
        std::time::Instant::now() + Duration::from_secs(5),
        move || {
            told.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        },
    )
    .expect("the third attempt starts the child");
    let _reaped = child.wait().expect("the child is reaped");
    assert_eq!(
        attempts.load(std::sync::atomic::Ordering::SeqCst),
        3,
        "asked three times"
    );
    assert_eq!(
        heard.load(std::sync::atomic::Ordering::SeqCst),
        2,
        "and each busy answer was heard as it came"
    );
}

#[test]
fn the_spawner_gives_up_with_the_busy_answer_when_its_budget_passes() {
    // Always busy, and a budget of thirty milliseconds — far under the five
    // seconds the spawner spends on an ordinary run: the busy error comes
    // back well inside the time the spawner would otherwise spend. How many
    // attempts fit in a real-time budget is the clock's to say on a loaded
    // runner; the scripted test below holds the count.
    let started = std::time::Instant::now();
    let error = common::spawn_retrying_while_busy(
        || Err(busy_answer()),
        std::time::Instant::now() + Duration::from_millis(30),
        || {},
    )
    .expect_err("a spawn that stays busy is an error once the budget passes");
    assert_eq!(
        error.kind(),
        std::io::ErrorKind::ExecutableFileBusy,
        "the busy answer, as it came"
    );
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "and it gives up well inside the spawner's own budget: {:?}",
        started.elapsed()
    );
}

#[cfg(unix)]
#[test]
fn the_spawner_gives_up_at_the_deadline_before_asking_again() {
    // A budget shorter than the pause between two attempts: the first answer
    // is busy, the pause runs to the budget, and the spawner answers the
    // error it slept on rather than asking once more — the next attempt
    // would have started a child past the deadline. Before, the loop came
    // round to the spawn without looking at the clock again.
    let attempts = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let asked = std::sync::Arc::clone(&attempts);
    let error = common::spawn_retrying_while_busy(
        move || {
            if asked.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 {
                return Err(busy_answer());
            }
            std::process::Command::new("true").spawn()
        },
        std::time::Instant::now() + Duration::from_millis(5),
        || {},
    )
    .expect_err("a budget spent over the pause answers the busy error");
    assert_eq!(
        error.kind(),
        std::io::ErrorKind::ExecutableFileBusy,
        "the error the pause slept on"
    );
    assert_eq!(
        attempts.load(std::sync::atomic::Ordering::SeqCst),
        1,
        "and no second attempt past the deadline"
    );
}

#[cfg(unix)]
#[test]
fn an_exit_first_seen_after_the_deadline_is_not_in_time() {
    // A child already gone — `true`, waited for, its exit confirmed — handed
    // to the wait with a deadline already spent: the look that finds the
    // exit observes it past the deadline, and the wait answers `TimedOut`,
    // the child reaped by the look rather than killed, since an exit
    // observed past the bound is not an exit in time. That a look which
    // *begins* before the deadline is judged by when it answers is the
    // scripted pin's (`a_look_that_begins_before_the_deadline_and_answers_after_it_is_not_in_time`),
    // as the kill and the reap are theirs (`a_child_still_running_at_the_deadline_is_killed_and_then_reaped`).
    let mut gone = std::process::Command::new("true")
        .stdin(std::process::Stdio::null())
        .spawn()
        .expect("the stand-in starts");
    let _confirmed = gone.wait().expect("and is gone, its exit confirmed");
    let reaped = common::wait_within(gone, std::time::Instant::now())
        .expect_err("an exit first observed past a spent deadline");
    assert_eq!(
        reaped.kind(),
        std::io::ErrorKind::TimedOut,
        "an exit observed past the bound is not in time"
    );
}

/// A watch scripted by a pin, over a clock of its own.
///
/// Each look answers from the list and moves the clock to the moment it
/// answers at — a look takes time — and a sleep moves it by its length; the
/// clock never moves otherwise, so a look can be made to begin before a
/// deadline and answer after it.
struct Scripted {
    /// The looks still to make: the child's exit, `None` while it runs, and the clock's reading each answers at.
    looks: std::collections::VecDeque<(Option<std::process::ExitStatus>, std::time::Instant)>,

    /// The clock's reading.
    clock: std::time::Instant,

    /// The calls made on the child, in order.
    calls: Vec<&'static str>,

    /// The pauses taken, in order.
    pauses: Vec<Duration>,
}

impl common::Watched for Scripted {
    fn look(&mut self) -> std::io::Result<Option<std::process::ExitStatus>> {
        let (seen, answered_at) = self.looks.pop_front().expect("a look the script still has");
        self.clock = answered_at;
        Ok(seen)
    }

    fn now(&self) -> std::time::Instant {
        self.clock
    }

    fn sleep(&mut self, pause: Duration) {
        self.pauses.push(pause);
        self.clock = self
            .clock
            .checked_add(pause)
            .expect("a clock a second ahead");
    }

    fn kill(&mut self) {
        self.calls.push("kill");
    }

    fn reap(&mut self) {
        self.calls.push("reap");
    }
}

/// A script with its looks, its clock starting at the first look's reading, and nothing else: no call made, no pause taken.
fn scripted(looks: Vec<(Option<std::process::ExitStatus>, std::time::Instant)>) -> Scripted {
    let clock = looks
        .first()
        .map_or_else(std::time::Instant::now, |(_, at)| *at);
    let looks = looks.into_iter().collect::<std::collections::VecDeque<_>>();
    Scripted {
        looks,
        clock,
        calls: Vec::new(),
        pauses: Vec::new(),
    }
}

/// The deadline less `ms` milliseconds: a moment before it.
fn before(deadline: std::time::Instant, ms: u64) -> std::time::Instant {
    deadline
        .checked_sub(Duration::from_millis(ms))
        .expect("a deadline with more than that ahead of it")
}

/// The deadline plus `ms` milliseconds: a moment past it.
fn after(deadline: std::time::Instant, ms: u64) -> std::time::Instant {
    deadline
        .checked_add(Duration::from_millis(ms))
        .expect("a deadline the clock has room ahead of")
}

/// A child's exit with `status`, as the wait would be handed it.
#[cfg(unix)]
fn exited(status: i32) -> std::process::ExitStatus {
    use std::os::unix::process::ExitStatusExt as _;
    std::process::ExitStatus::from_raw(status)
}

#[cfg(unix)]
#[test]
fn a_look_that_begins_before_the_deadline_and_answers_after_it_is_not_in_time() {
    // The deadline is a second off, and the clock is the script's own: a
    // look moves it to the moment the look answers, a sleep by its length.
    // The first look finds the child running thirty milliseconds short of
    // the deadline, and the wait sleeps its twenty, so the second look
    // begins ten short — and that look takes eleven: it answers with the
    // child's exit a millisecond past the deadline. The exit was observed
    // past the deadline, and the wait answers `TimedOut`; nothing is
    // killed, an exit seen being reaped by the look. The same look
    // answering a millisecond short of the deadline is in time, and the
    // exit is the answer. Before, the clock was read before the look, a
    // look's own time was nobody's, and this exit was taken.
    let deadline = std::time::Instant::now() + Duration::from_secs(1);
    let mut late = scripted(vec![
        (None, before(deadline, 30)),
        (Some(exited(0)), after(deadline, 1)),
    ]);
    let error = common::wait_out(&mut late, deadline)
        .expect_err("an exit observed past the deadline is not in time");
    assert_eq!(error.kind(), std::io::ErrorKind::TimedOut, "{error}");
    assert_eq!(
        late.pauses,
        [Duration::from_millis(20)],
        "the pause began the second look before the cutoff"
    );
    assert!(
        late.calls.is_empty(),
        "an exit observed is reaped by the look, never killed: {:?}",
        late.calls
    );
    let mut in_time = scripted(vec![
        (None, before(deadline, 30)),
        (Some(exited(0)), before(deadline, 1)),
    ]);
    let status = common::wait_out(&mut in_time, deadline)
        .expect("an exit observed before the deadline is in time");
    assert!(status.success(), "the exit itself is the answer");
}

#[cfg(unix)]
#[test]
fn a_child_still_running_at_the_deadline_is_killed_and_then_reaped() {
    // The deadline is a second off. The first look finds the child running
    // thirty milliseconds short of it, the next five short, the third at
    // the deadline itself: the pauses are the wait's twenty and then what
    // was left, never past the deadline, and the child still running at the
    // deadline is killed, then reaped, both before the wait answers
    // `TimedOut`. The calls are read off the script: a live child let out
    // of the wait could not show a kill from an exit it made on its own.
    let deadline = std::time::Instant::now() + Duration::from_secs(1);
    let mut running = scripted(vec![
        (None, before(deadline, 30)),
        (None, before(deadline, 5)),
        (None, deadline),
    ]);
    let error = common::wait_out(&mut running, deadline)
        .expect_err("a child still running at its deadline");
    assert_eq!(error.kind(), std::io::ErrorKind::TimedOut, "{error}");
    assert_eq!(
        running.pauses,
        [Duration::from_millis(20), Duration::from_millis(5)],
        "the pauses end at the deadline and never past it"
    );
    assert_eq!(
        running.calls,
        ["kill", "reap"],
        "killed first, reaped after, and both before the answer"
    );
}

#[cfg(unix)]
#[test]
fn a_bound_spent_before_the_spawn_starts_no_child() {
    // A run bound of nothing: the setup spent it before the spawn was
    // reached. The spawner's first attempt is unconditional, so whether the
    // spawner was reached is asked of a stand-in a writer holds open — the
    // kernel answers any attempt "Text file busy", and the hook hears each
    // one. The caller answers the spent bound itself: `TimedOut`, in its own
    // words, no attempt made and none heard, and the busy answer — the one
    // an attempt would have returned — never given. Before, the spawner was
    // reached with the spent bound, and a stand-in it started had its run
    // to itself until the wait's first look.
    let sandbox = Sandbox::sse(Vec::new());
    let script = sandbox.workdir().join("held.sh");
    std::fs::write(&script, "#!/bin/sh\nexit 0\n").expect("the stand-in");
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755))
            .expect("executable");
    }
    let held = std::fs::OpenOptions::new()
        .write(true)
        .open(&script)
        .expect("a writer holds the stand-in");
    let attempts = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let heard = std::sync::Arc::clone(&attempts);
    let error = sandbox
        .with_binary(&script)
        .observe_spawn_busy(move || {
            heard.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        })
        .dch_env_within(&[], &[], Duration::ZERO)
        .expect_err("a spent bound is no run");
    drop(held);
    assert_eq!(
        error.kind(),
        std::io::ErrorKind::TimedOut,
        "answered as a timeout, not as the busy answer an attempt would have brought back: {error}"
    );
    assert!(
        error
            .to_string()
            .contains("spent before the child could be started"),
        "in the caller's own words: {error}"
    );
    assert_eq!(
        attempts.load(std::sync::atomic::Ordering::SeqCst),
        0,
        "and the spawner was never reached: its first attempt would have been heard"
    );
}

#[test]
fn a_timeout_carries_what_the_child_wrote_so_far() {
    // Two capture files as a child that spoke and then sat would leave
    // them, and a watch scripted to find the child running at the
    // deadline. The wait kills and reaps it by the script and answers the
    // timeout; the error, the only thing the caller gets, carries both
    // streams' last words, and its kind stays `TimedOut`, so a caller
    // still tells it from a spawn error. No clock and no child: the
    // readiness a real fixture can only race is the prefilled file's here.
    let dir = tempfile::tempdir().expect("a tempdir");
    let out_file = tempfile::NamedTempFile::new_in(dir.path()).expect("a capture file");
    let err_file = tempfile::NamedTempFile::new_in(dir.path()).expect("a capture file");
    std::fs::write(out_file.path(), "out-before-the-hang\n").expect("the stdout capture");
    std::fs::write(err_file.path(), "err-before-the-hang\n").expect("the stderr capture");
    let deadline = std::time::Instant::now();
    let mut running = scripted(vec![(None, deadline)]);
    let error = common::run_within(&mut running, deadline, &out_file, &err_file)
        .expect_err("a child running at its deadline is not in time");
    assert_eq!(error.kind(), std::io::ErrorKind::TimedOut, "{error}");
    let words = error.to_string();
    assert!(
        words.contains("out-before-the-hang") && words.contains("err-before-the-hang"),
        "both streams' last words ride on the error: {words}"
    );
    assert_eq!(
        running.calls,
        ["kill", "reap"],
        "and the child was killed and reaped before the answer"
    );
}

#[cfg(unix)]
#[test]
fn a_child_that_outlives_its_bound_is_timed_out() {
    // The real path, with nothing of the fixture's speed at stake: a
    // stand-in that sits, and a run bound of one second. The wait kills it
    // at the bound and the caller's error says so in its kind and in its
    // words, naming the two excerpts whether or not the stand-in had
    // written anything. The excerpt's shape is the formatter's pin; what
    // the child wrote is carried by the scripted watch's.
    let sandbox = Sandbox::sse(Vec::new());
    let script = sandbox.workdir().join("sits.sh");
    std::fs::write(&script, "#!/bin/sh\nsleep 30\n").expect("the stand-in");
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755))
            .expect("executable");
    }
    let started = std::time::Instant::now();
    let error = sandbox
        .with_binary(&script)
        .dch_env_within(&[], &[], Duration::from_secs(1))
        .expect_err("the stand-in outlives the bound");
    assert_eq!(error.kind(), std::io::ErrorKind::TimedOut, "{error}");
    let words = error.to_string();
    assert!(
        words.contains("the child's stdout so far:") && words.contains("its stderr so far:"),
        "the error names both excerpts, empty or not: {words}"
    );
    assert!(
        started.elapsed() < Duration::from_secs(10),
        "and the run is bounded by the bound, not the stand-in's thirty seconds: {:?}",
        started.elapsed()
    );
}

#[test]
fn a_timeout_s_excerpt_is_bounded_per_stream_and_says_so() {
    // The formatter over two capture files as a torrent would leave them:
    // a hundred kilobytes of `x` on stdout, and a line then a hundred
    // kilobytes of `y` on stderr. Each excerpt is spelled to exactly what
    // it keeps — the first eight kilobytes of its own stream, and one mark
    // that more was left — and the two do not bleed into one another. An
    // empty capture says so rather than showing nothing. The kind is the
    // wait's own, and the reading stops one byte past an excerpt's worth,
    // whatever the file holds; a successful run's snapshot is still whole.
    let dir = tempfile::tempdir().expect("a tempdir");
    let out_file = tempfile::NamedTempFile::new_in(dir.path()).expect("a capture file");
    let err_file = tempfile::NamedTempFile::new_in(dir.path()).expect("a capture file");
    let torrent = 100 * 1024;
    let out: Vec<u8> = std::iter::repeat_n(b'x', torrent).collect();
    let mut err = b"err-before-the-hang\n".to_vec();
    err.extend(std::iter::repeat_n(b'y', torrent));
    std::fs::write(out_file.path(), &out).expect("the stdout capture");
    std::fs::write(err_file.path(), &err).expect("the stderr capture");
    assert_eq!(
        common::read_so_far(&out_file, Some(8_193))
            .expect("the capped read")
            .len(),
        8_193,
        "no more than an excerpt and one byte is read of a file that holds a hundred kilobytes"
    );
    assert_eq!(
        common::read_so_far(&out_file, None)
            .expect("the whole read")
            .len(),
        torrent,
        "and the successful run's snapshot is whole"
    );
    let error = common::timeout_error(
        &std::io::Error::new(
            std::io::ErrorKind::TimedOut,
            "the child outlived the run's deadline",
        ),
        &out_file,
        &err_file,
    );
    assert_eq!(error.kind(), std::io::ErrorKind::TimedOut, "{error}");
    let words = error.to_string();
    let expected = format!(
        "the child outlived the run's deadline; the child's stdout so far: {} …; its stderr so far: err-before-the-hang\n{} …",
        "x".repeat(8_192),
        "y".repeat(8_192 - "err-before-the-hang\n".len()),
    );
    assert_eq!(
        words, expected,
        "each stream's own first eight kilobytes, each with its own mark, and nothing of one in the other"
    );

    let empty = tempfile::NamedTempFile::new_in(dir.path()).expect("a capture file");
    let bare = common::timeout_error(
        &std::io::Error::new(std::io::ErrorKind::TimedOut, "out of time"),
        &empty,
        &empty,
    );
    assert_eq!(
        bare.to_string(),
        "out of time; the child's stdout so far: <nothing>; its stderr so far: <nothing>",
        "an empty capture says so rather than showing nothing"
    );
}

#[test]
fn the_spawn_deadline_is_the_run_s_or_the_spawn_s_own_whichever_comes_first() {
    // An hour left is the spawner's own five seconds from the moment of the
    // call: taken between a reading of the clock just before it and one
    // just after, since the calling thread may itself be left unscheduled
    // for a while on a loaded machine, and a correct cutoff is not to fail
    // for that. A run deadline already past, and a short remainder, are the
    // run's own — the very `Instant` handed in, not a moment sooner, since
    // a cutoff moved back trims the busy retry window. One absolute moment,
    // so no clock restarts when the retries begin.
    let before = std::time::Instant::now();
    let generous = common::spawn_deadline(before + Duration::from_secs(3_600));
    let after = std::time::Instant::now();
    let budget = Duration::from_secs(5);
    assert!(
        generous >= before + budget && generous <= after + budget,
        "an hour left is the spawner's own budget, from the call itself: {generous:?}"
    );
    let spent = before.checked_sub(Duration::from_secs(1)).unwrap_or(before);
    assert_eq!(
        common::spawn_deadline(spent),
        spent,
        "a run deadline already past is kept to the instant"
    );
    let short = before + Duration::from_millis(30);
    assert_eq!(
        common::spawn_deadline(short),
        short,
        "and a short remainder is the run's own deadline, to the instant"
    );
}

#[test]
fn the_spawner_returns_another_error_at_once() {
    // A binary that is not there: `NotFound` is the spawn's own answer,
    // returned as it is after one attempt — nothing to ask again about.
    let attempts = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let asked = std::sync::Arc::clone(&attempts);
    let error = common::spawn_retrying_while_busy(
        move || {
            asked.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Err(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                "no such file",
            ))
        },
        std::time::Instant::now() + Duration::from_secs(5),
        || {},
    )
    .expect_err("the spawn's own error is returned");
    assert_eq!(error.kind(), std::io::ErrorKind::NotFound, "as it came");
    assert_eq!(
        attempts.load(std::sync::atomic::Ordering::SeqCst),
        1,
        "after one attempt"
    );
}

#[cfg(unix)]
#[test]
fn a_child_outliving_a_deadline_spent_before_its_spawn_is_not_waited_for() {
    // A stand-in that sleeps five seconds, handed to the wait with a
    // deadline already spent: the wait answers `TimedOut` at once, killing
    // and reaping the child, well inside the stand-in's own runtime. The
    // deadline is the run's, taken before the spawn — a wait that started a
    // bound of its own would sit out the stand-in's five seconds.
    let child = std::process::Command::new("sleep")
        .arg("5")
        .stdin(std::process::Stdio::null())
        .spawn()
        .expect("the stand-in starts");
    let pid = child.id();
    let started = std::time::Instant::now();
    let error = common::wait_within(child, started)
        .expect_err("a deadline already spent is not waited out");
    assert_eq!(
        error.kind(),
        std::io::ErrorKind::TimedOut,
        "the wait's answer for a child past its deadline"
    );
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "and it comes well inside the stand-in's five seconds: {:?}",
        started.elapsed()
    );
    // Killed and reaped, seen on the process itself: a signal 0 to its id
    // finds no such process — a child only killed would still stand as a
    // zombie until its reap. The calls themselves are the scripted pin's.
    let signalled = unsafe { libc::kill(i32::try_from(pid).unwrap_or(i32::MAX), 0) };
    assert_eq!(
        signalled, -1,
        "the stand-in is gone, not asleep and not a zombie"
    );
    assert_eq!(
        std::io::Error::last_os_error().raw_os_error(),
        Some(libc::ESRCH),
        "and for the one reason: no such process"
    );
}

/// The events file a run is still writing, wherever it stands.
///
/// Adopted into the session's own directory once the run names it, as a
/// headless run's is at its `run.start`; under `pending/` before that.
fn live_events_path(root: &std::path::Path) -> Option<std::path::PathBuf> {
    std::fs::read_dir(root)
        .ok()?
        .flatten()
        .map(|entry| entry.path().join("events.jsonl"))
        .find(|path| path.is_file())
        .or_else(|| {
            std::fs::read_dir(root.join("pending"))
                .ok()?
                .flatten()
                .map(|entry| entry.path().join("events.jsonl"))
                .find(|path| path.is_file())
        })
}

/// The live events file's text with its modification time, read after the text.
///
/// The time therefore belongs to no write earlier than the one the text
/// holds: a later one on the same file is a write or a touch made after
/// everything the text shows was on the disk.
fn live_events_stamped(root: &std::path::Path) -> Option<(String, std::time::SystemTime)> {
    let path = live_events_path(root)?;
    let text = std::fs::read_to_string(&path).ok()?;
    let modified = std::fs::metadata(&path).ok()?.modified().ok()?;
    Some((text, modified))
}

#[test]
fn a_headless_run_writes_its_story_in_order() {
    // `--telemetry` attaches the observer: a tool turn then a text turn
    // over the scripted server lands as the run's story, the task's kinds
    // in order — the run opens, the turn starts, the tool is called and
    // answers, the turn ends and its history is written, the run ends —
    // with the sequence contiguous and the last line complete. The second
    // turn's history is a delta over the first's three messages when the
    // first is on record in the sinks by the time the second turn ends.
    // The provider's second answer is held until the recorder has confirmed
    // the first history to the observer: the line in the file is written
    // before that note, and the flush after it is what stands later in the
    // file's modification time, so the wait is for a time past the one the
    // line came with. A guard opens the latch on every exit from the scope,
    // a failing assertion's included, and the run is bounded, so a failed
    // wait fails the test rather than hanging it on the held answer.
    let latch = Latch::new();
    let sandbox = Sandbox::with_server(CannedServer::sse_latched(
        vec![
            sse_tool_call_turn("Bash", &json!({"command": "echo working"})),
            sse_text_turn("working on it"),
        ],
        latch.clone(),
    ));
    let out = std::thread::scope(|scope| {
        let _released = latch.open_on_drop();
        let run = scope.spawn(|| {
            sandbox.dch_env_within(
                &["--telemetry", "do the thing"],
                &[],
                Duration::from_secs(60),
            )
        });
        assert!(
            latch.wait_taken(1, Duration::from_secs(20)),
            "the provider took the first turn"
        );
        latch.release();
        assert!(
            latch.wait_taken(2, Duration::from_secs(20)),
            "the second turn is taken and held"
        );
        let deadline = std::time::Instant::now()
            .checked_add(Duration::from_secs(20))
            .expect("a deadline");
        let line_came_with = loop {
            if let Some((text, modified)) = live_events_stamped(&sandbox.telemetry_dir())
                && text.contains("\"turn.history\"")
            {
                break modified;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "the first history reaches the sinks while the second turn is held"
            );
            std::thread::sleep(Duration::from_millis(10));
        };
        loop {
            let flushed_past = live_events_stamped(&sandbox.telemetry_dir())
                .is_some_and(|(_, modified)| modified > line_came_with);
            if flushed_past {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "the recorder flushes past the history's confirmation while the second turn is held"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        latch.open();
        run.join()
            .expect("the run's thread")
            .expect("the run returns within its bound")
    });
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
    // The turns are numbered from zero, as the engine numbers them, and
    // every kind of a turn carries its number: the tool call and the turn
    // end of the first turn both say 0. Each turn end carries the context
    // window the model was configured with and the context tokens after
    // the turn, which grow with the turn; the history carries the first
    // turn's three messages — the prompt, the tool call, the tool result in
    // the user's role, as the engine keeps its history — and the second
    // turn's one, from the three before it.
    assert_eq!(
        of_kind(&records, "tool.call")[0]["data"]["turn"],
        json!(0),
        "the first turn's tool call carries its number"
    );
    let ends = of_kind(&records, "turn.end");
    let numbers: Vec<u64> = ends
        .iter()
        .map(|end| end["data"]["turn"].as_u64().expect("a turn number"))
        .collect();
    assert_eq!(
        numbers,
        [0, 1],
        "the turn ends numbered from zero: {ends:?}"
    );
    for end in &ends {
        assert_eq!(
            end["data"]["context_window"],
            json!(200_000),
            "the configured window rides every turn end: {end:?}"
        );
        assert_eq!(end["data"]["success"], json!(true), "{end:?}");
    }
    let context: Vec<u64> = ends
        .iter()
        .map(|end| end["data"]["context_tokens"].as_u64().expect("a count"))
        .collect();
    assert!(
        context[0] > 0 && context[1] > context[0],
        "the context grows with the turn: {context:?}"
    );
    let history = of_kind(&records, "turn.history");
    let roles = |index: usize| -> Vec<String> {
        history[index]["data"]["messages"]
            .as_array()
            .expect("the messages")
            .iter()
            .map(|message| message["role"].as_str().expect("a role").to_string())
            .collect()
    };
    assert_eq!(
        roles(0),
        ["user", "assistant", "user"],
        "the first turn's history: the prompt, the call, the result"
    );
    assert_eq!(history[0]["data"]["reset"], json!(true), "{history:?}");
    assert_eq!(history[1]["data"]["from"], json!(3), "{history:?}");
    assert_eq!(roles(1), ["assistant"], "the second turn's answer alone");
    let text = std::fs::read_to_string(&file).expect("the file reads");
    assert!(text.ends_with('\n'), "the last line is complete");
    serde_json::from_str::<serde_json::Value>(text.lines().next_back().expect("a last line"))
        .expect("the last line parses");
}

/// Whether `body` holds `marker`'s bytes, as the protobuf carries a string.
#[cfg(feature = "telemetry-otel")]
fn holds(body: &[u8], marker: &str) -> bool {
    body.windows(marker.len())
        .any(|window| window == marker.as_bytes())
}

/// A `query` attribute key as the protobuf wire carries it: a five-byte
/// string, its length the byte before it. The exporter encodes attribute
/// keys as protobuf strings, never JSON-quoted, so a check for the quoted
/// spelling cannot fail; this one matches the key alone, not a longer name
/// that contains the word, and not a value.
#[cfg(feature = "telemetry-otel")]
const QUERY_KEY: &str = "\u{5}query";

/// The OTLP collector's requests to `/v1/traces`: content type and body,
/// as the scripted server took them; the path only selects them.
#[cfg(feature = "telemetry-otel")]
fn traces_at(collector: &ScriptedServer) -> Vec<(String, Vec<u8>)> {
    collector
        .requests()
        .into_iter()
        .filter(|served| served.path.ends_with("/v1/traces"))
        .map(|served| {
            let content_type = served
                .headers
                .iter()
                .find(|(name, _)| name.eq_ignore_ascii_case("content-type"))
                .map_or_else(String::new, |(_, value)| value.clone());
            // The bytes as they came: a trace id is 16 raw bytes, and
            // the text form would have replaced every one outside ASCII.
            (content_type, served.raw_body)
        })
        .collect()
}

/// A sandbox whose telemetry exports to `collector`, beside a file sink,
/// answering `answer` to the one prompt, at `detail` and the exporter's
/// `capture` list.
#[cfg(feature = "telemetry-otel")]
fn exporting(answer: &str, collector: &ScriptedServer, detail: &str, capture: &str) -> Sandbox {
    exporting_turns(
        vec![sse_text_turn(answer)],
        collector,
        &format!("[telemetry]\ndetail = \"{detail}\"\n[[telemetry.sinks]]\ntype = \"file\"\n"),
        capture,
    )
}

/// A sandbox whose telemetry exports to `collector`, answering the scripted
/// `turns`: the `telemetry` section given — its table, sinks and all — then the
/// exporter's own sink with its `capture` list.
#[cfg(feature = "telemetry-otel")]
fn exporting_turns(
    turns: Vec<String>,
    collector: &ScriptedServer,
    telemetry: &str,
    capture: &str,
) -> Sandbox {
    let sandbox = Sandbox::with_server(CannedServer::sse(turns));
    sandbox.extend_config(&format!(
        "{telemetry}\n[[telemetry.sinks]]\ntype = \"otlp\"\nendpoint = \"{}\"\ncapture = [{capture}]\n",
        collector.url().trim_end_matches('/')
    ));
    sandbox
}

#[cfg(feature = "telemetry-otel")]
#[test]
fn otlp_spans_reach_an_in_process_collector() {
    // A scripted run with an otlp sink: the process exits through its
    // flush, and the collector holds a POST to `/v1/traces` with the
    // protobuf content type whose body names the run span `invoke_agent`
    // — the tree travelled, and the exit's flush landed it, since the
    // process is gone before the collector is read.
    let collector = ScriptedServer::start(Vec::new());
    let sandbox = exporting("a plain answer", &collector, "full", "");
    let out = sandbox.dch(&["--telemetry", "do the thing"]);
    assert!(
        out.status.success(),
        "the run completes: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let traces = traces_at(&collector);
    assert!(!traces.is_empty(), "a traces request reached the collector");
    for (content_type, _) in &traces {
        assert_eq!(
            content_type, "application/x-protobuf",
            "OTLP over HTTP, protobuf on the wire: {content_type}"
        );
    }
    // A small export batch can send the turn span and the run span in
    // separate requests: the run span's name is required in one body, not
    // in every one.
    assert!(
        traces.iter().any(|(_, body)| holds(body, "invoke_agent")),
        "the run span's name is in a body: {} requests",
        traces.len()
    );
}

#[cfg(feature = "telemetry-otel")]
#[test]
fn no_message_content_is_on_any_exported_span_by_default() {
    // The prompt and the answer carry unique markers and the sink captures
    // nothing: no traces body holds either, while the span tree itself does
    // travel. The file beside the exporter holds both, as the operator's own
    // disk does.
    let collector = ScriptedServer::start(Vec::new());
    let sandbox = exporting("ANSWER-MARK-7f3a", &collector, "full", "");
    let out = sandbox.dch(&["--telemetry", "PROMPT-MARK-91c0"]);
    assert!(out.status.success(), "{:?}", out.status.code());
    let traces = traces_at(&collector);
    assert!(!traces.is_empty(), "the span tree travelled");
    for (_, body) in &traces {
        assert!(
            !holds(body, "PROMPT-MARK-91c0"),
            "the prompt left the machine: {} bytes",
            body.len()
        );
        assert!(
            !holds(body, "ANSWER-MARK-7f3a"),
            "the answer left the machine: {} bytes",
            body.len()
        );
    }
    let files = all_session_events(&sandbox.telemetry_dir());
    let text: String = files
        .iter()
        .map(|file| std::fs::read_to_string(file).expect("the file reads"))
        .collect();
    assert!(
        text.contains("PROMPT-MARK-91c0") && text.contains("ANSWER-MARK-7f3a"),
        "and both are in the operator's own file"
    );
}

#[cfg(feature = "telemetry-otel")]
#[test]
fn the_prompt_is_absent_from_exported_turn_spans_unless_captured() {
    // The prompt leaves an exported turn span only scrubbed, and only with
    // the reply class beside it: the exporter turns the upstream prompt
    // switch on for a sink that captures `prompts`, but the raw `query` it
    // records is withheld by key — unscrubbed as it is — for `input.value`,
    // which rides the content switch and needs `responses` too. Without the
    // class the tree travels — `invoke_agent` present — minus the prompt;
    // with `prompts` alone it travels minus the prompt as well; with both
    // the prompt is in a traces body under its key and never under `query`.
    let collector = ScriptedServer::start(Vec::new());
    let sandbox = exporting("fine", &collector, "full", "");
    let out = sandbox.dch(&["--telemetry", "QUERY-MARK-5be1"]);
    assert!(out.status.success());
    let plain = traces_at(&collector);
    assert!(!plain.is_empty(), "the tree travelled");
    assert!(
        plain
            .iter()
            .all(|(_, body)| !holds(body, "QUERY-MARK-5be1")),
        "no prompt without the class"
    );

    let collector = ScriptedServer::start(Vec::new());
    let sandbox = exporting("fine", &collector, "full", "\"prompts\"");
    let out = sandbox.dch(&["--telemetry", "QUERY-MARK-5be1"]);
    assert!(out.status.success());
    let prompt_alone = traces_at(&collector);
    assert!(!prompt_alone.is_empty(), "the tree travelled");
    assert!(
        prompt_alone
            .iter()
            .all(|(_, body)| !holds(body, "QUERY-MARK-5be1")),
        "no prompt for the class alone: the raw query is never sent, and its scrubbed twin needs the reply: {} bodies",
        prompt_alone.len()
    );

    let collector = ScriptedServer::start(Vec::new());
    let sandbox = exporting("fine", &collector, "full", "\"prompts\", \"responses\"");
    let out = sandbox.dch(&["--telemetry", "QUERY-MARK-5be1"]);
    assert!(out.status.success());
    let captured = traces_at(&collector);
    assert!(
        captured
            .iter()
            .any(|(_, body)| holds(body, "input.value") && holds(body, "QUERY-MARK-5be1")),
        "the prompt on the turn span under its key once the reply class is beside it: {} bodies",
        captured.len()
    );
    assert!(
        captured.iter().all(|(_, body)| !holds(body, QUERY_KEY)),
        "and the raw query never stands on the wire"
    );

    // The exporter's list cannot widen past the global policy: at
    // `lifecycle`, which withholds every class whatever a sink lists, the
    // table's `prompts` turns nothing on, and the tree travels without
    // the prompt.
    let collector = ScriptedServer::start(Vec::new());
    let sandbox = exporting("fine", &collector, "lifecycle", "\"prompts\"");
    // The flag wins outright over the configuration, so it names the
    // detail too: a bare `--telemetry` would be `full`.
    let out = sandbox.dch(&["--telemetry=lifecycle", "QUERY-MARK-5be1"]);
    assert!(out.status.success());
    let narrowed = traces_at(&collector);
    assert!(!narrowed.is_empty(), "the tree travelled");
    assert!(
        narrowed
            .iter()
            .all(|(_, body)| !holds(body, "QUERY-MARK-5be1")),
        "no prompt at lifecycle, however the table lists it: {} bodies",
        narrowed.len()
    );
}

#[cfg(feature = "telemetry-otel")]
#[test]
fn a_captured_turn_leaves_with_its_input_and_reply_under_the_collector_s_keys() {
    // With `prompts` and `responses` listed the turn span carries the prompt
    // as `input.value` and the reply as `output.value` — the keys a collector
    // reads its input and output from. Either class alone turns the turn
    // switch off, and neither the prompt nor the reply leaves under any key:
    // upstream serves the two from one switch, and a `tracing` span is every
    // sink's to read, so the other class could not be withheld from this
    // exporter alone — it would ride the span into the file beside it. The
    // raw `query` never stands in for either: with the prompt captured it is
    // withheld for its scrubbed twin, `input.value`.
    let collector = ScriptedServer::start(Vec::new());
    let sandbox = exporting(
        "ANSWER-MARK-7f3a",
        &collector,
        "full",
        "\"prompts\", \"responses\"",
    );
    let out = sandbox.dch(&["--telemetry", "PROMPT-MARK-91c0"]);
    assert!(out.status.success(), "{:?}", out.status.code());
    let both = traces_at(&collector);
    assert!(
        both.iter()
            .any(|(_, body)| holds(body, "input.value") && holds(body, "PROMPT-MARK-91c0")),
        "the prompt under `input.value`: {} bodies",
        both.len()
    );
    assert!(
        both.iter()
            .any(|(_, body)| holds(body, "output.value") && holds(body, "ANSWER-MARK-7f3a")),
        "the reply under `output.value`: {} bodies",
        both.len()
    );
    assert!(
        both.iter().all(|(_, body)| !holds(body, QUERY_KEY)),
        "and the raw query is on no body, its scrubbed twin in its place"
    );

    for alone in ["\"responses\"", "\"prompts\""] {
        let collector = ScriptedServer::start(Vec::new());
        let sandbox = exporting("ANSWER-MARK-7f3a", &collector, "full", alone);
        let out = sandbox.dch(&["--telemetry", "PROMPT-MARK-91c0"]);
        assert!(out.status.success(), "{:?}", out.status.code());
        let traces = traces_at(&collector);
        assert!(
            traces.iter().any(|(_, body)| holds(body, "invoke_agent")),
            "the span tree travelled with {alone} alone: {} bodies",
            traces.len()
        );
        assert!(
            traces.iter().all(|(_, body)| {
                !holds(body, "PROMPT-MARK-91c0")
                    && !holds(body, "ANSWER-MARK-7f3a")
                    && !holds(body, "input.value")
                    && !holds(body, "output.value")
            }),
            "and with {alone} alone neither the prompt nor the reply leaves, under any key"
        );
    }
}

#[cfg(feature = "telemetry-otel")]
#[test]
fn a_captured_tool_call_leaves_with_its_arguments_and_result() {
    // The scripted model calls Bash once before it answers. With `tool_io`
    // listed the tool span carries the call's arguments as `input.value` and
    // the command's output as `output.value`; without the class the tool span
    // travels — `execute_tool` in a body — minus both. The command is chosen
    // so its output differs from its text: the arguments carry the marker as
    // typed, the result carries it upper-cased.
    let turns = || {
        vec![
            sse_tool_call_turn(
                "Bash",
                &json!({"command": "echo TOOL-ARG-MARK-8e4d | tr a-z A-Z"}),
            ),
            sse_text_turn("done"),
        ]
    };
    let collector = ScriptedServer::start(Vec::new());
    let sandbox = exporting_turns(
        turns(),
        &collector,
        "[telemetry]\ndetail = \"full\"\n",
        "\"tool_io\"",
    );
    let out = sandbox.dch(&["--telemetry", "run it"]);
    assert!(
        out.status.success(),
        "the run completes: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let traces = traces_at(&collector);
    assert!(
        traces.iter().any(|(_, body)| holds(body, "execute_tool")),
        "the tool span travelled: {} bodies",
        traces.len()
    );
    assert!(
        traces
            .iter()
            .any(|(_, body)| holds(body, "input.value") && holds(body, "TOOL-ARG-MARK-8e4d")),
        "the arguments under `input.value`"
    );
    assert!(
        traces
            .iter()
            .any(|(_, body)| holds(body, "output.value") && holds(body, "TOOL-ARG-MARK-8E4D")),
        "the result under `output.value`"
    );

    let collector = ScriptedServer::start(Vec::new());
    let sandbox = exporting_turns(turns(), &collector, "[telemetry]\ndetail = \"full\"\n", "");
    let out = sandbox.dch(&["--telemetry", "run it"]);
    assert!(out.status.success(), "{:?}", out.status.code());
    let plain = traces_at(&collector);
    assert!(
        plain.iter().any(|(_, body)| holds(body, "execute_tool")),
        "the tool span travelled without the class: {} bodies",
        plain.len()
    );
    assert!(
        plain
            .iter()
            .all(|(_, body)| !holds(body, "TOOL-ARG-MARK-8e4d")
                && !holds(body, "TOOL-ARG-MARK-8E4D")),
        "and neither the arguments nor the result left"
    );
}

#[cfg(feature = "telemetry-otel")]
#[test]
fn a_debug_json_log_under_a_full_capture_exporter_holds_no_turn_or_tool_content() {
    // An otlp sink captures prompts, responses and tool I/O, so the host's
    // turn and tool content switches stand on and the engine's spans carry
    // the prompt, the reply and the tool call's arguments and result for the
    // exporter. The run's log is asked for `debug` in JSON — a second
    // subscriber to the same spans, and the todo discipline's debug lines
    // prove it is live at that level. It records no span's fields in either
    // shape, so the content never reaches it: the collector holds the prompt,
    // the reply and the arguments, and the log holds none of them, nor the
    // keys they ride under.
    let turns = || {
        vec![
            sse_tool_call_turn(
                "TodoWrite",
                &json!({"todos": [{"id": "only", "subject": "the work",
                                   "status": "pending"}]}),
            ),
            sse_tool_call_turn(
                "Bash",
                &json!({"command": "echo TOOL-ARG-MARK-8e4d | tr a-z A-Z"}),
            ),
            sse_text_turn("ANSWER-MARK-7f3a"),
            sse_text_turn("done"),
        ]
    };
    let collector = ScriptedServer::start(Vec::new());
    let sandbox = exporting_turns(
        turns(),
        &collector,
        "[telemetry]\ndetail = \"full\"\nlevel = \"debug\"\njson_logs = true\n",
        "\"prompts\", \"responses\", \"tool_io\"",
    );
    let out = sandbox.dch(&["--telemetry", "PROMPT-MARK-91c0"]);
    assert!(
        out.status.success(),
        "the run completes: {:?} stdout={} stderr-tail={}",
        out.status.code(),
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
            .lines()
            .filter(|l| !l.starts_with('{'))
            .collect::<Vec<_>>()
            .join(" | ")
    );
    let traces = traces_at(&collector);
    for (key, mark) in [
        ("input.value", "PROMPT-MARK-91c0"),
        ("output.value", "ANSWER-MARK-7f3a"),
        ("input.value", "TOOL-ARG-MARK-8e4d"),
        ("output.value", "TOOL-ARG-MARK-8E4D"),
    ] {
        assert!(
            traces
                .iter()
                .any(|(_, body)| holds(body, key) && holds(body, mark)),
            "the exporter holds {mark} under {key}: {} bodies",
            traces.len()
        );
    }
    let log = String::from_utf8_lossy(&out.stderr);
    assert!(
        log.lines()
            .any(|line| line.starts_with('{') && line.contains("\"level\":\"DEBUG\"")),
        "the JSON log is live at debug: {log}"
    );
    for content in [
        "PROMPT-MARK-91c0",
        "ANSWER-MARK-7f3a",
        "TOOL-ARG-MARK-8e4d",
        "TOOL-ARG-MARK-8E4D",
        "input.value",
        "output.value",
    ] {
        assert!(
            !log.contains(content),
            "the log holds no {content}: a span's fields never reach a log line"
        );
    }
}

#[cfg(feature = "telemetry-otel")]
#[test]
fn a_captured_secret_is_scrubbed_before_it_leaves() {
    // The exporter's scrub is the recorder's own: with the prompt and the
    // reply captured and `redact_secrets` on — its default — a prompt naming
    // an API key leaves
    // with the key replaced by the placeholder, on every span that would carry
    // it, and the file beside the exporter holds the same scrubbed line. The
    // key is one the recorder's own pins prove it knows by shape. The raw
    // `query` would have carried it whole; it is withheld.
    let collector = ScriptedServer::start(Vec::new());
    let sandbox = exporting("fine", &collector, "full", "\"prompts\", \"responses\"");
    let out = sandbox.dch(&[
        "--telemetry",
        "deploy with API_KEY=sk-live-0123456789abcdef please",
    ]);
    assert!(out.status.success(), "{:?}", out.status.code());
    let traces = traces_at(&collector);
    assert!(
        traces.iter().any(|(_, body)| holds(body, "input.value")),
        "the prompt's key is on the wire: {} bodies",
        traces.len()
    );
    assert!(
        traces
            .iter()
            .any(|(_, body)| holds(body, "[REDACTED:api_key]")),
        "and the placeholder with it"
    );
    assert!(
        traces
            .iter()
            .all(|(_, body)| !holds(body, "sk-live-0123456789abcdef")),
        "the secret is in no body"
    );
    let files = all_session_events(&sandbox.telemetry_dir());
    let text: String = files
        .iter()
        .map(|file| std::fs::read_to_string(file).expect("the file reads"))
        .collect();
    assert!(
        text.contains("[REDACTED:api_key]") && !text.contains("sk-live-0123456789abcdef"),
        "and the operator's own file holds the same scrubbed line"
    );
}

#[cfg(feature = "telemetry-otel")]
#[test]
fn a_captured_field_is_cut_at_the_configured_cap() {
    // `max_field_bytes` is the wire's cap as it is the file's — its floor,
    // 256, chosen so the cut is the configuration's and not the switch's
    // default: a prompt past it leaves cut once — its head, then the
    // switch's marker naming the cut and the full size, under `input.value`,
    // never its tail — and the whole of it stands in no body. With the
    // recorder's pass scrubbing and the switch cutting, one marker rides the
    // field, not the file's inside the switch's.
    let collector = ScriptedServer::start(Vec::new());
    let sandbox = exporting_turns(
        vec![sse_text_turn("fine")],
        &collector,
        "[telemetry]\ndetail = \"full\"\nmax_field_bytes = 256\n",
        "\"prompts\", \"responses\"",
    );
    let prompt = format!("HEAD-MARK-6c1e {}TAIL-MARK-90af", "x".repeat(400));
    let out = sandbox.dch(&["--telemetry", &prompt]);
    assert!(out.status.success(), "{:?}", out.status.code());
    let traces = traces_at(&collector);
    assert!(
        traces
            .iter()
            .any(|(_, body)| holds(body, "input.value") && holds(body, "HEAD-MARK-6c1e")),
        "the head of the prompt under its key: {} bodies",
        traces.len()
    );
    assert!(
        traces
            .iter()
            .any(|(_, body)| holds(body, "[loopctl: cut at 256 of ")),
        "cut once, and saying so with the full size"
    );
    assert!(
        traces.iter().all(|(_, body)| !holds(body, "\"truncated\"")),
        "and the file's own marker is not inside it"
    );
    assert!(
        traces
            .iter()
            .all(|(_, body)| !holds(body, "TAIL-MARK-90af")),
        "and the tail in no body"
    );
}

#[cfg(feature = "telemetry-otel")]
#[test]
fn the_configured_otlp_header_rides_every_export_request() {
    // The hand-off the dch side owns: a header the table resolved from
    // the environment travels on the exporter's own request — a
    // collector behind authentication takes the credential it expects.
    // The options-layer pin proves a resolved header builds the
    // exporter; this one proves the header is on the wire.
    let collector = ScriptedServer::start(Vec::new());
    let sandbox = exporting("a plain answer", &collector, "full", "");
    sandbox.extend_config(
        "\n[telemetry.sinks.headers_env]\nX-Test-Credential = \"DCH_TEST_OTLP_TOKEN\"\n",
    );
    let out = sandbox.dch_env(
        &["--telemetry", "do the thing"],
        &[("DCH_TEST_OTLP_TOKEN", "t0k-e2e-9c4a")],
    );
    assert!(
        out.status.success(),
        "the run completes: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let served: Vec<_> = collector
        .requests()
        .into_iter()
        .filter(|served| served.path.ends_with("/v1/traces"))
        .collect();
    assert!(!served.is_empty(), "a traces request reached the collector");
    for request in &served {
        let got = request
            .headers
            .iter()
            .find(|(name, _)| name.eq_ignore_ascii_case("x-test-credential"))
            .map(|(_, value)| value.as_str());
        assert_eq!(
            got,
            Some("t0k-e2e-9c4a"),
            "the credential rides the export request: {:?}",
            request.headers
        );
    }
}

#[cfg(feature = "telemetry-otel")]
#[test]
fn an_unreachable_collector_costs_the_run_nothing() {
    // A collector that refuses the connection: the run completes with the
    // same answer, its file holds the run's records as the same run without
    // the exporter would, and the exit is not held past its bounds.
    let plain = Sandbox::with_server(CannedServer::sse(vec![sse_text_turn("unreachable fine")]));
    plain.extend_config("[telemetry]\ndetail = \"full\"\n");
    let without = plain.dch(&["--telemetry", "do the thing"]);
    assert!(without.status.success());

    let sandbox = Sandbox::with_server(CannedServer::sse(vec![sse_text_turn("unreachable fine")]));
    sandbox.extend_config(
        "[telemetry]\ndetail = \"full\"\n[[telemetry.sinks]]\ntype = \"file\"\n\
         \n[[telemetry.sinks]]\ntype = \"otlp\"\nendpoint = \"http://127.0.0.1:1\"\n",
    );
    let started = std::time::Instant::now();
    let with = sandbox.dch(&["--telemetry", "do the thing"]);
    assert!(with.status.success(), "{:?}", with.status.code());
    assert_eq!(
        String::from_utf8_lossy(&with.stdout),
        String::from_utf8_lossy(&without.stdout),
        "the same run on the screen"
    );
    assert!(
        started.elapsed() < std::time::Duration::from_secs(20),
        "and not held by the exporter: {:?}",
        started.elapsed()
    );
    let files = all_session_events(&sandbox.telemetry_dir());
    let kinds: Vec<String> = files
        .iter()
        .flat_map(|file| records_of(file))
        .map(|record| record["kind"].as_str().unwrap_or_default().to_owned())
        .collect();
    assert!(
        kinds.contains(&"run.end".to_owned()) && kinds.contains(&"session.close".to_owned()),
        "the run recorded to the end: {kinds:?}"
    );
}

/// Every record in one events file, parsed.
fn records_of(path: &std::path::Path) -> Vec<serde_json::Value> {
    std::fs::read_to_string(path)
        .expect("the events file reads")
        .lines()
        .map(|line| serde_json::from_str(line).expect("a record per line"))
        .collect()
}

/// The kinds the totals leave out: the recorder's own notices and
/// snapshots, and the close itself.
const SELF_KINDS: [&str; 4] = [
    "telemetry.dropped",
    "telemetry.sink",
    "metrics.snapshot",
    "session.close",
];

#[test]
fn a_headless_session_opens_and_closes_around_its_run() {
    // The envelope around the story: the file opens with who ran what and
    // how the run was configured, before the run's own `run.start`, and
    // ends with the close, a normal one, its last line complete.
    let sandbox = Sandbox::sse(vec![sse_text_turn("done")]);
    let out = sandbox.dch(&["--telemetry", "say done"]);
    assert!(
        out.status.success(),
        "the run completes: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let file = telemetry_file(&sandbox, &out.stderr);
    let kinds = kinds(&file);
    assert_eq!(
        &kinds[..2],
        ["session.open", "session.config"],
        "the envelope opens the file: {kinds:?}"
    );
    assert!(
        in_order(&kinds, &["session.config", "run.start"]),
        "the run's story follows the envelope: {kinds:?}"
    );
    let records = records_of(&file);
    let close = records.last().expect("the file holds records");
    assert_eq!(
        close["kind"],
        json!("session.close"),
        "the close ends the file: {close:?}"
    );
    assert_eq!(
        close["data"]["exit"],
        json!("normal"),
        "a headless run ends on its own"
    );
    let run_start = of_kind(&records, "run.start")[0];
    assert_eq!(
        close["session"], run_start["session"],
        "the close is stamped with the session the file is"
    );
    assert_eq!(
        records[0]["session"],
        serde_json::Value::Null,
        "the open, written before any session was known, carries none"
    );
    let text = std::fs::read_to_string(&file).expect("the file reads");
    assert!(text.ends_with('\n'), "the last line is complete");
}

#[test]
fn a_headless_run_records_no_permission_ask() {
    // Headless registers no resolver, so an `Ask` verdict denies without
    // asking anyone — and nothing records an ask, though the gate's denial
    // is a decision like any other. The request shape is the build's, in
    // headless as in the TUI.
    let sandbox = Sandbox::sse(vec![
        sse_tool_call_turn("Bash", &json!({"command": "touch made.txt"})),
        sse_text_turn("done"),
    ]);
    sandbox.extend_config("[telemetry]\ncapture = []\n");
    let out = sandbox.dch(&[
        "--telemetry",
        "--permission-mode",
        "interactive",
        "touch the file",
    ]);
    assert!(
        out.status.success(),
        "the run completes: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let records = events_under(&sandbox.telemetry_dir());
    assert!(
        of_kind(&records, "permission.ask").is_empty(),
        "{records:#?}"
    );
    assert!(
        of_kind(&records, "permission.answer").is_empty(),
        "{records:#?}"
    );
    assert!(
        of_kind(&records, "permission.decision")
            .iter()
            .any(|decision| {
                decision["data"]["verdict"] == json!("ask_unresolved")
                    && decision["data"]["tool"] == json!("Bash")
            }),
        "the ask degraded to the gate's own denial: {records:#?}"
    );
    let shapes = of_kind(&records, "model.request_shape");
    assert_eq!(shapes.len(), 1, "{records:#?}");
    assert_eq!(
        shapes[0]["data"]["model"],
        json!("test-model"),
        "{shapes:?}"
    );
    assert!(
        shapes[0]["data"]["base_url_host"]
            .as_str()
            .is_some_and(|host| host.starts_with("127.0.0.1:") && !host.contains('/')),
        "the sandbox's host, never the path: {shapes:?}"
    );
    // With `capture = []` the relay drops the prompt field outright — the
    // prompt fields leave no stand-in — while the length the emitter wrote
    // beside it always rides: the gate, end to end.
    assert!(
        shapes[0]["data"].get("system_prompt").is_none(),
        "no prompt without `prompts`: {shapes:?}"
    );
    assert!(
        shapes[0]["data"]["system_prompt_chars"]
            .as_u64()
            .is_some_and(|chars| chars > 0),
        "its length always: {shapes:?}"
    );
}

#[test]
fn session_close_totals_equal_the_records_in_the_file() {
    // The close's per-kind figures are the file's own counts, kind for kind,
    // for every record the totals count: the recorder's notices and
    // snapshots, and the close itself, left out. The 256 MiB session cap
    // refuses nothing in a scripted run, so what was dispatched is what
    // the file holds.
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
    let records = records_of(&file);
    let close = records.last().expect("the file holds records");
    assert_eq!(close["kind"], json!("session.close"), "{close:?}");
    let mut counted: std::collections::BTreeMap<String, u64> =
        std::collections::BTreeMap::default();
    for record in &records[..records.len() - 1] {
        let kind = record["kind"].as_str().expect("a kind");
        if SELF_KINDS.contains(&kind) {
            continue;
        }
        let count = counted.entry(kind.to_string()).or_insert(0);
        *count = count.saturating_add(1);
    }
    let by_kind: std::collections::BTreeMap<String, u64> =
        serde_json::from_value(close["data"]["by_kind"].clone()).expect("by_kind is an object");
    assert_eq!(
        by_kind, counted,
        "the close carries the file's own counts: {close:?}"
    );
    for kind in SELF_KINDS {
        assert!(
            !by_kind.contains_key(kind),
            "{kind} is a self record, left out of the totals"
        );
    }
}

#[test]
fn a_resumed_session_records_the_resume() {
    // A run saves its session; a second resumes it. The second process
    // writes `session.resume` naming the id and the count of messages it
    // restored, wherever the engine files the resumed run's records.
    let sandbox = Sandbox::sse(vec![
        sse_text_turn("first answer"),
        sse_text_turn("second answer"),
    ]);
    let first = sandbox.dch(&["--telemetry", "say first"]);
    assert!(
        first.status.success(),
        "the first run completes: {}",
        String::from_utf8_lossy(&first.stderr)
    );
    let id = String::from_utf8_lossy(&first.stderr)
        .lines()
        .rev()
        .find(|line| line.starts_with("dch: session "))
        .expect("the first run names its session")
        .trim_start_matches("dch: session ")
        .trim()
        .to_string();
    let second = sandbox.dch(&["--telemetry", "--resume", &id, "say second"]);
    assert!(
        second.status.success(),
        "the resumed run completes: {}",
        String::from_utf8_lossy(&second.stderr)
    );
    let files = all_session_events(&sandbox.telemetry_dir());
    let resumes: Vec<serde_json::Value> = files
        .iter()
        .flat_map(|file| records_of(file))
        .filter(|record| record["kind"] == json!("session.resume"))
        .collect();
    assert_eq!(resumes.len(), 1, "one resume, in {files:?}");
    let resume = &resumes[0];
    assert_eq!(
        resume["data"]["session"],
        json!(id),
        "naming the session resumed: {resume:?}"
    );
    assert_eq!(
        resume["data"]["messages"],
        json!(2),
        "the first run's prompt and answer restored, exactly: {resume:?}"
    );
    assert_eq!(
        resume["data"]["source"],
        json!("machine"),
        "from the machine snapshot: {resume:?}"
    );
    assert_eq!(
        resume["data"]["machine_compactions"],
        json!(0),
        "a one-turn session compacts nothing: {resume:?}"
    );
    assert_eq!(resume["data"]["model"], json!("test-model"), "{resume:?}");
    assert!(
        resume["data"]["source"]
            .as_str()
            .is_some_and(|source| source == "machine" || source == "transcript"),
        "the source named: {resume:?}"
    );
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
fn a_no_redact_run_leaves_the_content_raw_and_the_configurations_key_fingerprinted() {
    // `--no-redact` turns the recorder's scrubbing off: the scripted tool
    // reads a file holding the display capture's own marker, and
    // `tool.result` carries it raw — the precondition that gives the pin
    // its teeth. The configuration is not content: `session.config`'s copy
    // of the API key the sandbox runs with is a fingerprint whatever the
    // flag says — a short key's, eight hex characters and nothing of it.
    let sandbox = Sandbox::sse(vec![
        sse_tool_call_turn("ReadFiles", &json!({"files": ["notes.txt"]})),
        sse_text_turn("noted"),
    ]);
    std::fs::write(
        sandbox.workdir().join("notes.txt"),
        "before the marker sk-super-secret-value after the marker\n",
    )
    .expect("the file is written");
    let out = sandbox.dch(&["--telemetry", "--no-redact", "read the notes"]);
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
        result.contains("sk-super-secret-value"),
        "with redaction off the marker reaches the result raw: {result}"
    );
    let configs = of_kind(&records, "session.config");
    assert_eq!(configs.len(), 1, "{records:#?}");
    let key = configs[0]["data"]["config"]["api"]["api_key"]
        .as_str()
        .expect("the key's place holds a string");
    assert!(
        !key.contains("dummy") && key.len() == 8 && key.chars().all(|c| c.is_ascii_hexdigit()),
        "the key is a fingerprint whatever the flag: {key}"
    );
}

#[cfg(unix)]
#[test]
fn an_argument_that_is_not_unicode_does_not_end_the_run() {
    // A `--done-file` path with a byte UTF-8 cannot name is a legal
    // argument — clap's `PathBuf` parser takes it — and the run records its
    // session with the path spelled lossily, where `std::env::args` would
    // have panicked at the open record and ended the run before its turn.
    use std::os::unix::ffi::OsStringExt as _;
    let sandbox = Sandbox::sse(vec![sse_text_turn("noted")]);
    let done = sandbox.home().join(std::ffi::OsString::from_vec(vec![
        b'd', b'o', b'n', b'e', b'-', 0xFF,
    ]));
    let args = [
        std::ffi::OsString::from("--telemetry"),
        std::ffi::OsString::from("--done-file"),
        done.into_os_string(),
        std::ffi::OsString::from("read the notes"),
    ];
    let out = sandbox.dch_os(&args);
    assert!(
        out.status.success(),
        "the run completes: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let records = events_under(&sandbox.telemetry_dir());
    let opens = of_kind(&records, "session.open");
    assert_eq!(opens.len(), 1, "{records:#?}");
    let listed = opens[0]["data"]["argv"]
        .as_array()
        .expect("argv is an array");
    assert!(
        listed.iter().any(|argument| argument
            .as_str()
            .is_some_and(|text| text.contains('\u{FFFD}'))),
        "the path is spelled lossily in the record: {listed:?}"
    );
    assert_eq!(
        of_kind(&records, "run.end").len(),
        1,
        "and the run went on to its end: {records:#?}"
    );
}

/// The human-path session: a permission ask answered, a steer landed while
/// the provider's second answer is held, the answer released.
///
/// The provider's second answer is held on a latch until the steer's
/// enqueue is on record, so the run is active when `Ctrl+S` is handled
/// however long the test thread is away — before, a delay guessed at, and a
/// slow thread found the run complete and the words submitted as an
/// ordinary prompt.
fn a_steer_landed_while_the_run_was_held() -> (Sandbox, common::PtySession) {
    let latch = Latch::new();
    let sandbox = Sandbox::with_server(CannedServer::sse_latched(
        vec![
            sse_tool_call_turn("Bash", &json!({"command": "touch made.txt"})),
            sse_text_turn("done"),
        ],
        latch.clone(),
    ));
    let mut session = sandbox.dch_pty(&["--telemetry", "--permission-mode", "interactive"]);
    session.expect("test-model", Duration::from_secs(20));
    session.send(b"run the command\r");
    assert!(
        latch.wait_taken(1, Duration::from_secs(20)),
        "the provider took the first turn"
    );
    latch.release();
    session.expect("allow 'bash'", Duration::from_secs(20));
    session.send(b"a");
    // The tool runs and the model's second turn is taken and held: the run
    // is in flight until the latch opens, and the composer's `Ctrl+S`
    // steers the words into it.
    assert!(
        latch.wait_taken(2, Duration::from_secs(20)),
        "the second turn is taken and held"
    );
    session.send(b"a steer\x13");
    // The steer's own enqueue: the prompt's was recorded at the run's
    // start, and a wait for any enqueue would release the provider before
    // the composer handled the chord. The steer path records its enqueue
    // only once it has accepted the input — seven characters of it.
    wait_for_record(
        &sandbox.telemetry_dir(),
        "queue.enqueue of a steer",
        |record| {
            record["kind"] == json!("queue.enqueue")
                && record["data"]["input"] == json!("steer")
                && record["data"]["chars"] == json!(7)
        },
        Duration::from_secs(20),
    );
    latch.open();
    session.expect("done", Duration::from_secs(20));
    (sandbox, session)
}

#[test]
fn a_run_shows_the_human_path_in_order() {
    // One prompt whose run asks permission — a Bash call under a mode that
    // asks — answered "always"; a steer typed while the run is still in
    // flight; `/quit`. The file shows the human path in order: the ask, the
    // answer, the gate's decision, the steer's enqueue, and the close; the
    // request shape and the title's auxiliary request ride beside.
    let (sandbox, session) = a_steer_landed_while_the_run_was_held();
    let (status, _screen) = session.quit_and_read(Duration::from_secs(20));
    assert!(status.success(), "the session exits cleanly");
    let records = events_under(&sandbox.telemetry_dir());
    let kinds = kinds_of(&records);
    assert!(
        in_order(
            &kinds,
            &[
                "permission.ask",
                "permission.answer",
                "permission.decision",
                "queue.enqueue",
                "session.close",
            ]
        ),
        "the human path in order: {kinds:?}"
    );
    let asks = of_kind(&records, "permission.ask");
    assert_eq!(asks.len(), 1, "{records:#?}");
    assert_eq!(asks[0]["data"]["tool"], json!("Bash"), "{asks:?}");
    assert_eq!(asks[0]["data"]["mode"], json!("interactive"), "{asks:?}");
    assert!(
        asks[0]["data"]["fields"]
            .as_str()
            .is_some_and(|fields| fields.contains("command")),
        "the field names: {asks:?}"
    );
    assert!(
        !asks[0].to_string().contains("touch made.txt"),
        "never the command: {asks:?}"
    );
    assert!(
        sandbox.workdir().join("made.txt").exists(),
        "the approved command actually ran"
    );
    let answers = of_kind(&records, "permission.answer");
    assert_eq!(answers.len(), 1, "{records:#?}");
    assert_eq!(
        answers[0]["data"]["resolution"],
        json!("allow_once"),
        "{answers:?}"
    );
    assert!(
        answers[0]["data"]["latency_ms"].is_u64(),
        "how long the user took: {answers:?}"
    );
    assert!(
        answers[0]["data"]["remembered"]
            .as_u64()
            .is_some_and(|stored| stored >= 1),
        "an always answer stores its rules: {answers:?}"
    );
    let decisions = of_kind(&records, "permission.decision");
    assert!(
        decisions
            .iter()
            .any(|decision| decision["data"]["verdict"] == json!("ask_allowed")),
        "the gate asked and the resolver allowed: {decisions:?}"
    );
    assert!(
        decisions
            .iter()
            .all(|decision| decision["data"]["configured_rule"] == json!(null)),
        "no configured rule behind a mode's own ask: {decisions:?}"
    );
    let enqueues = of_kind(&records, "queue.enqueue");
    let inputs: Vec<&str> = enqueues
        .iter()
        .filter_map(|event| event["data"]["input"].as_str())
        .collect();
    // The prompt, then the steer — and, when the run ends before its next
    // boundary reads the steer, the words handed back to the waiting
    // section as a prompt of the same length: the product's own return.
    assert!(
        inputs.starts_with(&["prompt", "steer"]),
        "the prompt, then the steer: {enqueues:?}"
    );
    assert!(
        inputs
            .iter()
            .all(|input| *input == "prompt" || *input == "steer"),
        "{enqueues:?}"
    );
    assert_eq!(
        enqueues[1]["data"]["chars"],
        json!(7),
        "a steer: {enqueues:?}"
    );
    assert!(
        enqueues
            .iter()
            .all(|event| !event.to_string().contains("a steer")),
        "never the text: {enqueues:?}"
    );
    let shapes = of_kind(&records, "model.request_shape");
    assert_eq!(
        shapes.len(),
        1,
        "one shape for the one runner build: {records:#?}"
    );
    assert_eq!(
        shapes[0]["data"]["model"],
        json!("test-model"),
        "{shapes:?}"
    );
    // `--telemetry` is `full` with the default capture list, `prompts` among
    // them: the system prompt rides, its length beside it.
    let prompt = shapes[0]["data"]["system_prompt"]
        .as_str()
        .expect("the prompt rides with prompts captured");
    assert!(!prompt.is_empty(), "{shapes:?}");
    assert_eq!(
        shapes[0]["data"]["system_prompt_chars"].as_u64(),
        Some(prompt.chars().count() as u64),
        "its length beside it: {shapes:?}"
    );
    let titles: Vec<_> = of_kind(&records, "model.aux")
        .into_iter()
        .filter(|event| event["data"]["purpose"] == json!("title"))
        .collect();
    assert!(
        !titles.is_empty(),
        "the session's title request is recorded: {records:#?}"
    );
    assert!(
        titles.iter().all(|event| {
            event["data"].get("chars").is_some() || event["data"]["outcome"] != json!("ok")
        }),
        "a title's length, never its words: {titles:?}"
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
        "session.open",
        "run.start",
        "turn.start",
        "model.stream",
        "tool.call",
        "tool.result",
        "permission.decision",
        "turn.end",
        "run.end",
        "session.close",
    ] {
        assert!(
            kinds.iter().any(|written| written == kind),
            "{kind} is in the story: {kinds:?}"
        );
    }
    for kind in [
        "session.config",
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
    assert!(
        decisions
            .iter()
            .any(|decision| decision["data"]["configured_rule"] == json!("no-bash")),
        "and under its own key, read off the prefix the layer and the observer share: {decisions:?}"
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
fn a_normal_tui_exit_closes_the_file() {
    // One prompt answered and a quit — the harness's Ctrl-C at idle: the
    // session's file ends with the close, a normal one, its last line
    // complete — the guard's drop after the terminal is back.
    let sandbox = Sandbox::with_server(CannedServer::sse_with_rate_limits(belt_bodies()));
    sandbox.extend_config("[telemetry]\nflush_ms = 60000\n");
    let mut session = sandbox.dch_pty(&["--telemetry"]);
    session.expect("test-model", Duration::from_secs(20));
    session.send(b"do the thing");
    session.send(b"\r");
    session.expect("noted, but not closing it", Duration::from_secs(30));
    let status = session.quit_and_finish(Duration::from_secs(20));
    assert!(status.success(), "the TUI exits cleanly: {status:?}");
    let file = session_events(&sandbox.telemetry_dir());
    let records = records_of(&file);
    let close = records.last().expect("the file holds records");
    assert_eq!(
        close["kind"],
        json!("session.close"),
        "the close ends the file: {close:?}"
    );
    assert_eq!(
        close["data"]["exit"],
        json!("normal"),
        "a quit is a normal exit"
    );
    let text = std::fs::read_to_string(&file).expect("the file reads");
    assert!(text.ends_with('\n'), "the last line is complete");
}

#[cfg(unix)]
#[test]
fn a_second_interrupt_closes_the_file_within_the_forced_bound() {
    // The run is in flight — the model's answer held back — when the
    // interrupt lands twice, as a terminal's Ctrl+C delivers it: the first
    // asks the runner to stop, the second, inside the double-interrupt
    // window, forces the process out. No guard drops on that exit; the
    // bridge's hook closes the session first, so the file holds
    // `session.close` with `exit: forced`, and the process is gone within
    // the bound of the second press. The signals are sent to the pid as the
    // signal suite sends them: a `` typed into the pseudoterminal is a
    // key the display reads, and quits the idle session with code 0.
    let sandbox = Sandbox::with_server(CannedServer::sse_delayed(
        vec![sse_text_turn("too late")],
        Duration::from_secs(20),
    ));
    sandbox.extend_config("[telemetry]\nflush_ms = 60000\n");
    let mut session = sandbox.dch_pty(&["--telemetry"]);
    session.expect("test-model", Duration::from_secs(20));
    session.send(b"hold on");
    session.send(b"\r");
    std::thread::sleep(Duration::from_millis(500));
    // SAFETY: the pid names this session's child, proven live by the
    // session's own reap on drop.
    unsafe {
        libc::kill(session.pid().cast_signed(), libc::SIGINT);
    }
    // The first press is read before the second is sent: standard signals
    // do not queue, and two landing before the bridge polls again coalesce
    // into one cooperative cancel.
    session.expect("interrupt received", Duration::from_secs(5));
    let pressed = std::time::Instant::now();
    // SAFETY: as above.
    unsafe {
        libc::kill(session.pid().cast_signed(), libc::SIGINT);
    }
    let status = session.wait_exit(Duration::from_secs(3));
    assert_eq!(status.exit_code(), 130, "the interrupt status: {status:?}");
    assert!(
        pressed.elapsed() < Duration::from_secs(3),
        "gone within the bound of the second press: {:?}",
        pressed.elapsed()
    );
    let files = all_session_events(&sandbox.telemetry_dir());
    let closes: Vec<serde_json::Value> = files
        .iter()
        .flat_map(|file| records_of(file))
        .filter(|record| record["kind"] == json!("session.close"))
        .collect();
    assert_eq!(closes.len(), 1, "one close, in {files:?}: {closes:?}");
    assert_eq!(
        closes[0]["data"]["exit"],
        json!("forced"),
        "written as forced: {:?}",
        closes[0]
    );
    assert!(
        closes[0]["session"].is_string(),
        "stamped with the session whose file it is: {:?}",
        closes[0]
    );
    let all: Vec<serde_json::Value> = files.iter().flat_map(|file| records_of(file)).collect();
    let signals = of_kind(&all, "process.signal");
    assert_eq!(
        signals.len(),
        2,
        "one per press, wherever the drain placed them: {signals:?}"
    );
    for signal in &signals {
        assert_eq!(signal["data"]["signal"], json!("SIGINT"), "{signals:?}");
        assert_eq!(signal["data"]["phase"], json!("run"), "{signals:?}");
    }
    assert_eq!(signals[0]["data"]["forced"], json!(false), "{signals:?}");
    assert_eq!(signals[1]["data"]["forced"], json!(true), "{signals:?}");
}

#[cfg(feature = "telemetry-http")]
#[test]
fn a_forced_exit_posts_its_close_to_a_healthy_collector() {
    // The same forced exit, with an http sink beside the file whose batch
    // only the finish would post, and a collector that answers at once.
    // The hook's shutdown waits on the batcher, a task of the same runtime
    // the hook blocks: run on the runtime's thread, the batcher could
    // never post and the process left with its records queued. Run on the
    // blocking pool, the runtime polls the batcher while the hook waits,
    // and the collector takes the close.
    let server = ScriptedServer::start(vec![common::Serve::status(200)]);
    let sandbox = Sandbox::with_server(CannedServer::sse_delayed(
        vec![sse_text_turn("too late")],
        Duration::from_secs(20),
    ));
    sandbox.extend_config(&format!(
        "[telemetry]\nflush_ms = 60000\n[[telemetry.sinks]]\ntype = \"http\"\nurl = \"{}\"\nbatch_records = 500\nbatch_secs = 60\n",
        server.url()
    ));
    let mut session = sandbox.dch_pty(&["--telemetry"]);
    session.expect("test-model", Duration::from_secs(20));
    session.send(b"hold on");
    session.send(b"\r");
    std::thread::sleep(Duration::from_millis(500));
    // SAFETY: the pid names this session's child, proven live by the
    // session's own reap on drop.
    unsafe {
        libc::kill(session.pid().cast_signed(), libc::SIGINT);
    }
    session.expect("interrupt received", Duration::from_secs(5));
    // SAFETY: as above.
    unsafe {
        libc::kill(session.pid().cast_signed(), libc::SIGINT);
    }
    let status = session.wait_exit(Duration::from_secs(3));
    assert_eq!(status.exit_code(), 130, "the interrupt status: {status:?}");
    let requests = server.requests();
    let forced_close = requests.iter().any(|served| {
        served.body.contains("\"kind\":\"session.close\"")
            && served.body.contains("\"exit\":\"forced\"")
    });
    assert!(
        forced_close,
        "the collector, healthy, takes the forced close itself — not a later normal one: {requests:?}"
    );
}

/// Wait until a session file under `root` holds a record of `kind`.
fn wait_for_kind(root: &std::path::Path, kind: &str, timeout: Duration) {
    wait_for_record(root, kind, |record| record["kind"] == json!(kind), timeout);
}

/// Wait until a session file under `root` holds a record that `matches`
/// accepts, failing with `what` after `timeout`.
///
/// `what` names the wait in its failure; `matches` narrows it to the one
/// record a pin means — a `queue.enqueue` by its input, not any enqueue.
fn wait_for_record(
    root: &std::path::Path,
    what: &str,
    matches: impl Fn(&serde_json::Value) -> bool,
    timeout: Duration,
) {
    let deadline = std::time::Instant::now()
        .checked_add(timeout)
        .expect("deadline computable");
    loop {
        // Read while the run is live: the root may not exist yet, and a
        // line the sink is mid-way through writing is skipped, not parsed.
        let files = if root.is_dir() {
            all_session_events(root)
        } else {
            Vec::new()
        };
        let seen = files.iter().any(|file| {
            std::fs::read_to_string(file).is_ok_and(|text| {
                text.lines().any(|line| {
                    serde_json::from_str::<serde_json::Value>(line)
                        .is_ok_and(|record| matches(&record))
                })
            })
        });
        if seen {
            return;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "no {what} record within {timeout:?}; files: {files:?}"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[cfg(unix)]
#[test]
fn a_headless_double_interrupt_leaves_one_close_on_either_path() {
    // Headless has the same force hook as the TUI and no terminal to
    // restore: its hook writes the done-file marker, then closes the
    // session, before the process exits. Which of the two interrupt paths
    // ends a headless run is a race the force-quit suite leaves open — the
    // first interrupt's cooperative cancel finishes a run in about a tenth
    // of a second — so the pin holds the contract true on either winner:
    // exactly one close, naming the path that won, the guard's `normal`
    // when the run ended and the hook's `forced` when the second press got
    // there first. Without the hook the forced path leaves no close at all.
    // The second press follows the first closely to give the forced path
    // its chance; the hook itself is pinned by the binary's
    // `the_force_hook_writes_the_marker_then_closes_the_session`. A tool
    // call keeps the run in flight when the first press lands and gives the
    // file a `tool.call` to wait for; its `sleep` outlives the exit by a few
    // seconds at most.
    let sandbox = Sandbox::sse(vec![sse_tool_call_turn(
        "Bash",
        &json!({"command": "sleep 8"}),
    )]);
    sandbox.extend_config("[telemetry]\nflush_ms = 50\n");
    let mut session = sandbox.dch_pty(&["--telemetry", "hold on"]);
    wait_for_kind(
        &sandbox.telemetry_dir(),
        "tool.call",
        Duration::from_secs(20),
    );
    // SAFETY: the pid names this session's child, proven live by the
    // session's own reap on drop.
    unsafe {
        libc::kill(session.pid().cast_signed(), libc::SIGINT);
    }
    std::thread::sleep(Duration::from_millis(30));
    let pressed = std::time::Instant::now();
    // SAFETY: as above.
    unsafe {
        libc::kill(session.pid().cast_signed(), libc::SIGINT);
    }
    let status = session.wait_exit(Duration::from_secs(3));
    assert_eq!(status.exit_code(), 130, "the interrupt status: {status:?}");
    assert!(
        pressed.elapsed() < Duration::from_secs(3),
        "gone within the bound of the second press: {:?}",
        pressed.elapsed()
    );
    let files = all_session_events(&sandbox.telemetry_dir());
    let records: Vec<serde_json::Value> = files.iter().flat_map(|file| records_of(file)).collect();
    let closes: Vec<&serde_json::Value> = records
        .iter()
        .filter(|record| record["kind"] == json!("session.close"))
        .collect();
    assert_eq!(closes.len(), 1, "one close, in {files:?}: {records:?}");
    let run_ended = records
        .iter()
        .any(|record| record["kind"] == json!("run.end"));
    // A persisted `run.end` does not fix the close's path: the force hook
    // can close the session after the engine offered the record and before
    // headless noted the outcome, and the recorder drains the queued
    // `run.end` behind that forced close. One close on either path is the
    // contract; with no run end, only the forced one can have written it.
    let exit = closes[0]["data"]["exit"].clone();
    assert!(
        exit == json!("normal") || exit == json!("forced"),
        "the close names one of the two paths (the run ended: {run_ended}): {:?}",
        closes[0]
    );
    if !run_ended {
        assert_eq!(exit, json!("forced"), "no run end: the forced path alone");
    }
}

#[test]
fn a_mode_move_keeps_the_session_file() {
    // The mode move's rebuilt runner files under the transcript's session,
    // not under its own engine's id: telemetry stays attached through the
    // rebuild, the one file holds both runs whole — each from its own
    // `run.start` to its own `run.end` — and the process's single close at
    // its end, with no switch between them. A reader of the session finds
    // the whole conversation in one place, as the operator lived it.
    // Before, a `session.switch` tied a second file the reader had to know
    // to follow, and the close sat in that one alone.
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
    assert!(status.success(), "the session exits cleanly: {status:?}");
    let files = all_session_events(&sandbox.telemetry_dir());
    let [file] = files.as_slice() else {
        panic!("one file, the transcript's session: {files:?}")
    };
    let records = records_of(file);
    assert_eq!(
        records[0]["kind"],
        json!("session.open"),
        "the file opens with the session's own opening: {records:?}"
    );
    let kinds: Vec<&str> = records
        .iter()
        .filter_map(|record| record["kind"].as_str())
        .collect();
    assert!(
        in_order(
            &kinds
                .iter()
                .copied()
                .map(str::to_string)
                .collect::<Vec<_>>(),
            &[
                "run.start",
                "run.end",
                "run.start",
                "run.end",
                "session.close"
            ]
        ),
        "both runs whole, then the process's close: {kinds:?}"
    );
    assert_eq!(
        kinds.iter().filter(|kind| **kind == "run.start").count(),
        2,
        "two runs in the one file: {kinds:?}"
    );
    assert_eq!(
        kinds.iter().filter(|kind| **kind == "run.end").count(),
        2,
        "each ended where it ran: {kinds:?}"
    );
    assert!(
        !kinds.contains(&"session.switch"),
        "and no switch between them — the session never changed: {kinds:?}"
    );
    // One close in the file, and it is the last record: a story read in
    // order accepts extra records, and a last record read alone says
    // nothing of an earlier close — two closes, the second normal, would
    // pass both.
    let closes: Vec<&serde_json::Value> = records
        .iter()
        .filter(|record| record["kind"] == json!("session.close"))
        .collect();
    assert_eq!(closes.len(), 1, "exactly one close: {kinds:?}");
    let close = records.last().expect("the file holds records");
    assert_eq!(
        close["kind"],
        json!("session.close"),
        "and it is the last record: {:?}",
        records.last()
    );
    assert_eq!(
        close["data"]["exit"],
        json!("normal"),
        "the process ended on its own: {close:?}"
    );
    assert!(
        close["data"]["by_kind"].get("session.switch").is_none(),
        "no switch was written, so none is counted: {}",
        close["data"]
    );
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
    }
    assert_eq!(
        objects[0]["fields"]["message"],
        json!("start-discipline reminder contributed"),
        "the first event, first: {objects:#?}"
    );
    assert_eq!(
        objects[1]["fields"]["message"],
        json!("end-of-run follow-up offered"),
        "the second behind it: {objects:#?}"
    );
    assert!(
        !stderr.lines().any(is_log_line),
        "no text log line beside the JSON ones: {stderr}"
    );
}

#[test]
#[cfg(not(feature = "telemetry-http"))]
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
#[cfg(feature = "telemetry-http")]
fn a_configured_http_sink_is_built_not_skipped() {
    // The same table with the sink built: nothing is skipped — no skip
    // line for the operator, no `skipped` notice in the file — and the
    // server takes the run's records, posted as the run leaves.
    let server = ScriptedServer::start(Vec::new());
    let sandbox = belt_session();
    sandbox.extend_config(&format!(
        "[telemetry]\ndetail = \"full\"\n[[telemetry.sinks]]\ntype = \"file\"\n\
         \n[[telemetry.sinks]]\ntype = \"http\"\nurl = \"{}\"\n",
        server.url()
    ));
    let out = sandbox.dch(&["do the thing"]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "the run completes: {stderr}");
    assert!(
        !stderr.contains("skipped"),
        "nothing skipped, nothing said: {stderr}"
    );
    assert!(
        server.wait_for_requests(1, Duration::from_secs(10)),
        "the sink posted to the server: {:?}",
        server.requests()
    );
    let taken = server.requests();
    let wire = taken
        .iter()
        .map(|served| served.body.clone())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        wire.contains("\"run.start\"") && wire.contains("\"run.end\""),
        "the run's records on the wire:\n{wire}"
    );
    let records = events_under(&sandbox.telemetry_dir());
    let skipped: Vec<&serde_json::Value> = records
        .iter()
        .filter(|record| {
            record["kind"] == "telemetry.sink" && record["data"]["sink"] == json!("http")
        })
        .collect();
    assert!(skipped.is_empty(), "no skip notice: {skipped:#?}");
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

/// A run's `debug` JSON log, every line decoded.
///
/// Each line paired with the value it parses to, or `Null` where it parses
/// to none, so a pin reads the log as the subscriber wrote it rather than
/// as a substring search over its escaped text would.
struct JsonLog(Vec<(String, serde_json::Value)>);

impl JsonLog {
    /// The log's lines, decoded where they are JSON objects and `Null`
    /// where they are not.
    ///
    /// A run's stderr may carry a word beside the log — the answer, a
    /// notice — and those lines stay in the record as they are, so a pin
    /// that searches raw and decoded both searches everything written.
    fn of(stderr: &str) -> Self {
        Self(
            stderr
                .lines()
                .map(|line| {
                    let object = serde_json::from_str(line).unwrap_or(serde_json::Value::Null);
                    (line.to_owned(), object)
                })
                .collect(),
        )
    }

    /// Every string the decoded lines hold, wherever it sits: an event's
    /// fields, a current span's, every span of a list.
    ///
    /// The leaves of the decoded lines, gathered for the search that
    /// counts: a JSON log escapes a prompt's newlines, so only a decoded
    /// string can be searched for the prompt itself.
    fn texts(&self) -> Vec<&str> {
        self.0
            .iter()
            .flat_map(|(_, object)| strings_of(object))
            .collect()
    }

    /// Whether any line holds `text`, decoded or raw.
    ///
    /// The decoded search is the one that counts: a JSON log escapes a
    /// prompt's newlines, so a raw search for the prompt finds nothing even
    /// on a line that carries it whole.
    fn holds(&self, text: &str) -> bool {
        self.0.iter().any(|(raw, _)| raw.contains(text))
            || self.texts().into_iter().any(|value| value.contains(text))
    }

    /// Whether any line carries span context at all.
    ///
    /// The formatter's promise, read from the log: the JSON shape is built
    /// with its current span and its span list off, so no line names a span
    /// whatever ran inside one.
    fn names_a_span(&self) -> bool {
        self.0
            .iter()
            .any(|(_, object)| object.get("span").is_some() || object.get("spans").is_some())
    }
}

/// Every string under `value`, recursively.
///
/// An object by its values and an array by its items, since a log line
/// nests its fields — an event's under `fields`, a span's under `span` or
/// `spans` — and a pin searches the leaves.
fn strings_of(value: &serde_json::Value) -> Vec<&str> {
    match value {
        serde_json::Value::String(text) => vec![text.as_str()],
        serde_json::Value::Array(items) => items.iter().flat_map(strings_of).collect(),
        serde_json::Value::Object(fields) => fields.values().flat_map(strings_of).collect(),
        _ => Vec::new(),
    }
}

/// The request shape as a `debug` JSON log shows it and as the file holds it.
///
/// One run with the sandbox's telemetry, and the shape's log line and the
/// shape's record beside each other: the line for what a log reader is
/// shown, the record for what a sink that captures prompts is given, and
/// the whole log decoded for the pins that read it against the record.
fn request_shape_on_log_and_file(
    sandbox: &common::Sandbox,
) -> (serde_json::Value, serde_json::Value, JsonLog) {
    let out = sandbox.dch(&["do the thing"]);
    let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
    assert!(out.status.success(), "the run completes: {stderr}");
    let log = JsonLog::of(&stderr);
    let logged: Vec<serde_json::Value> = log
        .0
        .iter()
        .filter(|(_, object)| object["fields"]["kind"] == json!("model.request_shape"))
        .map(|(_, object)| object.clone())
        .collect();
    assert_eq!(logged.len(), 1, "one request shape on the log: {stderr}");
    let records = events_under(&sandbox.telemetry_dir());
    let held = of_kind(&records, "model.request_shape");
    assert_eq!(held.len(), 1, "one request shape in the file: {records:#?}");
    (logged[0].clone(), held[0].clone(), log)
}

#[test]
fn a_prompt_capturing_file_sink_keeps_the_prompt_off_the_debug_log_and_on_its_record() {
    // The prompt reaches the relay through the host's sink and rides no
    // `tracing` event or span, and the log layers print no span context:
    // a `debug` JSON log of `dch::model` prints the shape with the
    // prompt's length and no prompt, while the file sink's record carries
    // the prompt itself. The log is read decoded, every line's every string,
    // against the record's own prompt — whatever the prompt is, no line of
    // the log may hold it — and the engine's spans, whose `query` is the
    // operator's own words under the prompt switch, print nowhere on it. A
    // sink that captures no prompts is given none, and the log still shows
    // the length.
    let capturing = Sandbox::with_server(CannedServer::sse(vec![sse_text_turn("prompt kept")]));
    capturing.extend_config(concat!(
        "[telemetry]\ndetail = \"full\"\nlevel = \"debug\"\njson_logs = true\ncapture = [\"prompts\"]\n",
        "[[telemetry.sinks]]\ntype = \"file\"\n",
    ));
    let (logged, held, log) = request_shape_on_log_and_file(&capturing);
    assert!(
        logged["fields"]["system_prompt_chars"]
            .as_u64()
            .is_some_and(|chars| chars > 0),
        "the log names the prompt's length: {logged}"
    );
    assert!(
        logged["fields"].get("system_prompt").is_none(),
        "and carries no prompt: {logged}"
    );
    let prompt = held["data"]["system_prompt"]
        .as_str()
        .filter(|prompt| !prompt.is_empty())
        .expect("the file's record carries the prompt");
    assert!(
        log.texts()
            .iter()
            .any(|text| text.contains("model.request_shape")),
        "the log was read where it is written: {:?}",
        log.0
    );
    assert!(
        !log.holds(prompt),
        "and no line of it, decoded, holds the prompt: {:?}",
        log.0
    );
    assert!(
        !log.names_a_span(),
        "no line carries a span's context: {:?}",
        log.0
    );
    assert!(
        !log.holds("do the thing"),
        "nor the operator's query, which the turn span carries: {:?}",
        log.0
    );

    let withheld = Sandbox::with_server(CannedServer::sse(vec![sse_text_turn("prompt withheld")]));
    withheld.extend_config(concat!(
        "[telemetry]\ndetail = \"full\"\nlevel = \"debug\"\njson_logs = true\ncapture = [\"responses\"]\n",
        "[[telemetry.sinks]]\ntype = \"file\"\n",
    ));
    let (logged, held, _log) = request_shape_on_log_and_file(&withheld);
    assert!(
        logged["fields"].get("system_prompt").is_none()
            && held["data"]["system_prompt"]
                .as_str()
                .is_none_or(str::is_empty),
        "nothing carries a prompt no destination captures: {logged} {held}"
    );
}

#[cfg(feature = "telemetry-otel")]
#[test]
fn a_metadata_only_exporter_beside_the_prompt_capturing_file_sink_leaves_the_prompt_off_the_log() {
    // The exporter stands beside the file sink for metadata alone, and the
    // file's capture turns the prompt switch on for the file's sake — the
    // engine's turn span carries the operator's `query` under it, and the
    // exporter's build has no say in what a log reader is shown: the record
    // carries the prompt, and the `debug` log, decoded whole, carries
    // neither the prompt nor the query.
    let sandbox =
        Sandbox::with_server(CannedServer::sse(vec![sse_text_turn("beside an exporter")]));
    sandbox.extend_config(concat!(
        "[telemetry]\ndetail = \"full\"\nlevel = \"debug\"\njson_logs = true\ncapture = [\"prompts\"]\n",
        "[[telemetry.sinks]]\ntype = \"file\"\n\n[[telemetry.sinks]]\ntype = \"otlp\"\nendpoint = \"http://127.0.0.1:1\"\ncapture = []\n",
    ));
    let (logged, held, log) = request_shape_on_log_and_file(&sandbox);
    let prompt = held["data"]["system_prompt"]
        .as_str()
        .filter(|prompt| !prompt.is_empty())
        .expect("the file's record carries the prompt, the exporter notwithstanding");
    assert!(
        logged["fields"].get("system_prompt").is_none(),
        "the log line carries none: {logged}"
    );
    assert!(
        !log.holds(prompt) && !log.holds("do the thing") && !log.names_a_span(),
        "nor any other line, decoded, the prompt or the query, and no span's context: {:?}",
        log.0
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

/// A second `dch` process the test reads while it runs and waits on after.
///
/// The tail's seat: stdout and stderr piped and drained in the background so
/// the child never blocks on a full pipe, the lines snapshotted on demand,
/// and a kill on drop so a failing test leaves no follower behind.
struct Follower {
    child: std::process::Child,
    lines: Shared,
}

impl Follower {
    /// Spawn `dch` with `args` under the sandbox's home and telemetry root.
    fn spawn(sandbox: &common::Sandbox, args: &[&str]) -> Self {
        use std::process::{Command, Stdio};
        let mut command = Command::new(common::dch_binary());
        command
            .args(args)
            .current_dir(sandbox.workdir())
            .env("HOME", sandbox.home())
            .env("XDG_CONFIG_HOME", sandbox.home())
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        command.env_remove("RUST_LOG");
        let mut child = command.spawn().expect("the follower spawns");
        let lines: Shared = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        for pipe in [
            child.stdout.take().map(Either::Out),
            child.stderr.take().map(Either::Err),
        ]
        .into_iter()
        .flatten()
        {
            let lines = std::sync::Arc::clone(&lines);
            std::thread::spawn(move || drain(pipe, lines));
        }
        Self { child, lines }
    }

    /// The lines captured so far.
    fn snapshot(&self) -> String {
        self.lines
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .join("\n")
    }

    /// Wait until `line` is among the captured lines, within `timeout`.
    ///
    /// The drain threads run on their own, so the exit is not the moment
    /// the last line lands; a reader waits for the line itself.
    fn wait_for_line(&self, line: &str, timeout: Duration) {
        let deadline = std::time::Instant::now()
            .checked_add(timeout)
            .expect("deadline computable");
        while !self.snapshot().contains(line) {
            assert!(
                std::time::Instant::now() < deadline,
                "the line never landed within {timeout:?}:\n{}",
                self.snapshot()
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// Wait for the child to exit within `timeout`; `None` if it never did.
    fn wait_exit(&mut self, timeout: Duration) -> Option<std::process::ExitStatus> {
        let deadline = std::time::Instant::now()
            .checked_add(timeout)
            .expect("deadline computable");
        loop {
            if let Some(status) = self.child.try_wait().expect("the follower is waitable") {
                return Some(status);
            }
            if std::time::Instant::now() >= deadline {
                return None;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }
}

/// Either of a child's pipes, as one type a thread can read.
enum Either {
    /// The child's stdout.
    Out(std::process::ChildStdout),
    /// The child's stderr.
    Err(std::process::ChildStderr),
}

impl std::io::Read for Either {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        match self {
            Either::Out(pipe) => pipe.read(buf),
            Either::Err(pipe) => pipe.read(buf),
        }
    }
}

/// Read `pipe` line by line into `lines` on its own thread, until it closes.
fn drain(pipe: impl std::io::Read + Send + 'static, lines: Shared) {
    use std::io::BufRead as _;
    std::thread::spawn(move || {
        for line in std::io::BufReader::new(pipe).lines().map_while(Result::ok) {
            lines
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(line);
        }
    });
}

/// The follower's captured lines, shared with its reader threads.
type Shared = std::sync::Arc<std::sync::Mutex<Vec<String>>>;

impl Drop for Follower {
    fn drop(&mut self) {
        if self.child.try_wait().ok().flatten().is_none() {
            self.child.kill().ok();
            self.child.wait().ok();
        }
    }
}

/// The first adopted session's id under the root, once one exists.
/// A TUI session over a latched server, its first run held in flight.
///
/// The prompt is sent and the provider's take of the turn waited for, so
/// the pin that holds the latch acts on a run that is active; the session
/// id and the telemetry root come back for a tail to attach.
fn held_run(
    args: &[&str],
    prompt: &[u8],
    latch: &Latch,
    sandbox: &common::Sandbox,
) -> (common::PtySession, String, String) {
    let mut session = sandbox.dch_pty(args);
    session.expect("test-model", Duration::from_secs(20));
    session.send(prompt);
    assert!(
        latch.wait_taken(1, Duration::from_secs(20)),
        "the provider holds the run's answer"
    );
    let id = wait_for_session_dir(sandbox, Duration::from_secs(20));
    let root = sandbox.telemetry_dir().display().to_string();
    (session, id, root)
}

/// Wait until the tail's page shows `line`, failing with its screen.
fn tail_shows(tail: &mut Follower, line: &str, why: &str) {
    let deadline = std::time::Instant::now()
        .checked_add(Duration::from_secs(20))
        .expect("deadline computable");
    while !tail.snapshot().contains(line) {
        assert!(
            std::time::Instant::now() < deadline,
            "{why}:\n{}",
            tail.snapshot()
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn wait_for_session_dir(sandbox: &common::Sandbox, timeout: Duration) -> String {
    let deadline = std::time::Instant::now()
        .checked_add(timeout)
        .expect("deadline computable");
    loop {
        if let Ok(entries) = std::fs::read_dir(sandbox.telemetry_dir()) {
            let found = entries.flatten().map(|entry| entry.path()).find(|path| {
                path.is_dir()
                    && path
                        .file_name()
                        .and_then(|name| name.to_str())
                        .and_then(|name| name.parse::<uuid::Uuid>().ok())
                        .is_some()
                    && path.join("events.jsonl").is_file()
            });
            if let Some(path) = found {
                return path
                    .file_name()
                    .and_then(|name| name.to_str())
                    .unwrap_or_default()
                    .to_owned();
            }
        }
        assert!(
            std::time::Instant::now() < deadline,
            "no session was adopted under {} in {timeout:?}",
            sandbox.telemetry_dir().display()
        );
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// The id a headless `--telemetry` run adopted, from its stderr's last word.
fn session_id_of(sandbox: &common::Sandbox, stderr: &[u8]) -> String {
    telemetry_file(sandbox, stderr)
        .parent()
        .and_then(|dir| dir.file_name())
        .and_then(|name| name.to_str())
        .unwrap_or_default()
        .to_owned()
}

#[test]
fn show_prints_the_session_a_run_just_wrote() {
    // The reader's first job: a run writes a file, and the verb reads it
    // back as a human would — the session named, the run's story one line
    // per record, and the totals under it with the one turn the run had.
    let sandbox = Sandbox::sse(vec![sse_text_turn("done")]);
    let out = sandbox.dch(&["--telemetry", "say done"]);
    assert!(
        out.status.success(),
        "the run completes: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let id = session_id_of(&sandbox, &out.stderr);
    let show = sandbox.dch(&["--telemetry-show", &id]);
    assert!(
        show.status.success(),
        "exit 0: {}",
        String::from_utf8_lossy(&show.stderr)
    );
    let text = String::from_utf8_lossy(&show.stdout);
    assert!(
        text.contains(&format!("dch telemetry — session {id}")),
        "the session named:\n{text}"
    );
    assert!(
        text.contains("· headless ·"),
        "the mode from session.open:\n{text}"
    );
    assert!(text.contains("+0.000s  session.open"), "{text}");
    assert!(
        text.contains(" run.start") && text.contains(" run.end"),
        "{text}"
    );
    assert!(
        text.contains("turns     1  · ok 1  · error 0"),
        "the totals count the turn:\n{text}"
    );
    assert!(
        text.contains("exit normal"),
        "the close is the last story line:\n{text}"
    );
    // Local, and the day the session opened: across a midnight that falls
    // between the run and this read, yesterday is the right day too.
    let today = chrono::Local::now().format("%Y-%m-%d").to_string();
    let yesterday = (chrono::Local::now() - chrono::Duration::days(1))
        .format("%Y-%m-%d")
        .to_string();
    assert!(
        text.contains(&format!("opened {today}")) || text.contains(&format!("opened {yesterday}")),
        "the header's wall time is local, the day of the run:\n{text}"
    );
}

#[test]
fn list_names_the_recorded_sessions_newest_first() {
    // Two runs, two sessions: the listing names both, the later first, each
    // with the count of records its file holds; the cap hides the older one
    // and says how many it hid.
    let sandbox = Sandbox::sse(vec![sse_text_turn("done"), sse_text_turn("done")]);
    let first = sandbox.dch(&["--telemetry", "say done"]);
    assert!(first.status.success(), "the first run records: {first:?}");
    let second = sandbox.dch(&["--telemetry", "say done"]);
    assert!(
        second.status.success(),
        "and so does the second: {second:?}"
    );
    let first_id = session_id_of(&sandbox, &first.stderr);
    let second_id = session_id_of(&sandbox, &second.stderr);
    assert_ne!(first_id, second_id, "two runs, two sessions");
    let list = sandbox.dch(&["--telemetry-list", "all"]);
    assert!(list.status.success(), "the listing verb succeeds: {list:?}");
    let text = String::from_utf8_lossy(&list.stdout);
    let later = text.find(&second_id).expect("the later run is listed");
    let earlier = text.find(&first_id).expect("the earlier run is listed");
    assert!(later < earlier, "newest first:\n{text}");
    let count = kinds(
        &sandbox
            .telemetry_dir()
            .join(&second_id)
            .join("events.jsonl"),
    )
    .len();
    let line = text
        .lines()
        .find(|line| line.contains(&second_id))
        .unwrap_or_default();
    assert!(
        line.contains(&format!("{count} records")) && line.contains("headless"),
        "the mode and the record count from one read: {line}"
    );
    let capped = sandbox.dch(&["--telemetry-list", "1"]);
    let capped = String::from_utf8_lossy(&capped.stdout);
    assert!(
        capped.contains(&second_id) && !capped.contains(&first_id),
        "{capped}"
    );
    assert!(capped.contains("… and 1 more"), "{capped}");
}

#[test]
fn tail_follows_a_session_until_it_closes() {
    // The tail attaches while the TUI's first run is still in flight — the
    // model's answer is held on a latch — and prints the run's first lines
    // from its own read. Then the reply is released: the run ends, its
    // `run.end` lands on record, and the tail delivers that line while the
    // TUI still runs — a record that did not exist when the tail attached,
    // so a tail that deferred every update until the close cannot pass.
    // Once `/quit` closes the session it exits by itself.
    let latch = Latch::new();
    let sandbox = Sandbox::with_server(CannedServer::sse_latched(
        vec![sse_text_turn("done")],
        latch.clone(),
    ));
    let (session, id, root) = held_run(&["--telemetry"], b"do the thing\r", &latch, &sandbox);
    let mut tail = Follower::spawn(
        &sandbox,
        &["--telemetry-tail", &id, "--telemetry-dir", &root],
    );
    tail_shows(
        &mut tail,
        "run.start",
        "the tail prints the run's first lines while the TUI runs",
    );
    assert!(
        tail.snapshot()
            .contains(&format!("dch telemetry — session {id}")),
        "{}",
        tail.snapshot()
    );
    assert!(
        !tail.snapshot().contains("run.end"),
        "the run is still in flight, its end not yet on record: {}",
        tail.snapshot()
    );
    latch.open();
    tail_shows(
        &mut tail,
        "run.end",
        "the tail delivers the record the released reply produced, before any shutdown",
    );
    session.expect("done", Duration::from_secs(30));
    let status = session.quit_and_finish(Duration::from_secs(30));
    assert!(status.success(), "the TUI exits cleanly: {status:?}");
    let exit = tail
        .wait_exit(Duration::from_secs(20))
        .expect("the tail exits by itself once the session closes");
    assert!(exit.success(), "exit 0 on the close: {exit:?}");
    // The pipes are drained on their own threads, which the exit does not
    // wait for: the last lines can land a moment after the child is gone.
    tail.wait_for_line("session.close", Duration::from_secs(5));
    assert!(
        tail.snapshot().contains("session.close"),
        "and it printed the close on its way out:\n{}",
        tail.snapshot()
    );
}

#[cfg(unix)]
#[test]
fn a_burst_of_interrupts_ends_the_tail_with_a_clean_exit() {
    // The tail's other exit, as a smoke check: the session stays open —
    // its run's answer held on a latch — so no close can end the follow,
    // and the tail has printed its page by the time the SIGINTs arrive, a
    // burst across a tick period. At least one reaches the listener, and
    // the tail ends with exit 0. That a signal is never missed is the
    // regression check's to say, with one signal: here, a later one could
    // mask a missed one.
    let latch = Latch::new();
    let sandbox = Sandbox::with_server(CannedServer::sse_latched(
        vec![sse_text_turn("done")],
        latch.clone(),
    ));
    let (session, id, root) = held_run(&["--telemetry"], b"do the thing\r", &latch, &sandbox);
    let mut tail = Follower::spawn(
        &sandbox,
        &["--telemetry-tail", &id, "--telemetry-dir", &root],
    );
    tail_shows(
        &mut tail,
        "run.start",
        "the tail prints the run's first lines while the TUI runs",
    );
    for _ in 0..60 {
        // SAFETY: the pid names this test's follower, reaped by `wait_exit`.
        unsafe {
            libc::kill(tail.child.id().cast_signed(), libc::SIGINT);
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    let exit = tail
        .wait_exit(Duration::from_secs(5))
        .expect("the tail exits on the burst");
    assert!(exit.success(), "exit 0 on the burst: {exit:?}");
    latch.open();
    let _ = session.quit_and_finish(Duration::from_secs(30));
}

#[cfg(unix)]
#[test]
fn one_interrupt_right_after_a_delivered_line_ends_the_tail() {
    // The regression the burst could not catch, with one signal at the
    // read boundary: the tail has just read the file and printed the line
    // the released reply produced, and the SIGINT lands on that line's
    // heels — in the tick's read or between the ticks, where a listener
    // re-registered per loop was not standing and lost it. The listener is
    // built once and polled before the page prints now, so the one signal
    // is caught wherever in the loop it lands; a later one cannot mask a
    // miss, there being none. The boundary is reached, not timed: the
    // signal follows the delivered line, not a sleep.
    let latch = Latch::new();
    let sandbox = Sandbox::with_server(CannedServer::sse_latched(
        vec![sse_text_turn("done")],
        latch.clone(),
    ));
    let (session, id, root) = held_run(&["--telemetry"], b"do the thing\r", &latch, &sandbox);
    let mut tail = Follower::spawn(
        &sandbox,
        &["--telemetry-tail", &id, "--telemetry-dir", &root],
    );
    tail_shows(
        &mut tail,
        "run.start",
        "the tail prints the run's first lines while the TUI runs",
    );
    latch.open();
    tail_shows(
        &mut tail,
        "run.end",
        "the tail delivers the record the released reply produced",
    );
    // SAFETY: the pid names this test's follower, reaped by `wait_exit`.
    unsafe {
        libc::kill(tail.child.id().cast_signed(), libc::SIGINT);
    }
    let exit = tail
        .wait_exit(Duration::from_secs(5))
        .expect("the tail exits on the interrupt");
    assert_eq!(
        exit.code(),
        Some(0),
        "caught by the listener, not the default disposition: {exit:?}"
    );
    let _ = session.quit_and_finish(Duration::from_secs(30));
}

#[test]
fn show_refuses_two_verbs_at_once() {
    // Two verbs together are clap's usage error: exit 2, the message on
    // stderr, nothing on stdout and no file read.
    let sandbox = Sandbox::sse(vec![sse_text_turn("done")]);
    let id = "98276523-dbf9-4f9a-be98-4a8e9b8b75c0";
    let out = sandbox.dch(&["--telemetry-show", id, "--telemetry-tail", id]);
    assert_eq!(
        out.status.code(),
        Some(2),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(out.stdout.is_empty(), "nothing is read or printed");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("cannot be used with"), "{stderr}");
}

#[test]
fn show_names_a_missing_session_and_exits_one() {
    // A session the root does not hold: the task's message on stderr, exit 1,
    // for either verb and either spelling of the reference.
    let sandbox = Sandbox::sse(vec![sse_text_turn("done")]);
    let root = sandbox.telemetry_dir().display().to_string();
    let id = "0f3c9a1e-0000-4000-8000-000000000001";
    for verb in ["--telemetry-show", "--telemetry-tail"] {
        let out = sandbox.dch(&[verb, id, "--telemetry-dir", &root]);
        assert_eq!(
            out.status.code(),
            Some(1),
            "{verb}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains(&format!("no telemetry for session {id} under {root}")),
            "{verb}: {stderr}"
        );
        assert!(out.stdout.is_empty(), "{verb}: nothing on stdout");
    }
    let out = sandbox.dch(&[
        "--telemetry-show",
        "90904-1764294612345",
        "--telemetry-dir",
        &root,
    ]);
    assert_eq!(
        out.status.code(),
        Some(1),
        "the verb fails on a missing session"
    );
    assert!(
        String::from_utf8_lossy(&out.stderr)
            .contains("no telemetry for session 90904-1764294612345"),
        "a pending name that does not exist is a missing session too"
    );
    // An absent root is the listing's answer "nothing", exit 0.
    let elsewhere = format!("{root}/elsewhere");
    let empty = sandbox.dch(&["--telemetry-list", "--telemetry-dir", &elsewhere]);
    assert!(empty.status.success(), "nothing to list is not a failure");
    assert!(empty.stdout.is_empty(), "nothing to list");
}

#[test]
fn show_prints_no_content_by_default() {
    // A tool read a file holding a plain phrase — not a secret, which the
    // scrubber would take before the file — and the file holds the result's
    // text. The timeline prints the result's length and never the phrase;
    // `--telemetry-full` prints what the file holds, which is the point of
    // the flag.
    let phrase = "the plain phrase about the garden";
    let sandbox = Sandbox::sse(vec![
        sse_tool_call_turn("Read", &json!({ "file_path": "note.txt" })),
        sse_text_turn("done"),
    ]);
    std::fs::write(sandbox.workdir().join("note.txt"), phrase).expect("the note");
    let out = sandbox.dch(&["--telemetry", "read the note"]);
    assert!(
        out.status.success(),
        "the run completes: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let file = telemetry_file(&sandbox, &out.stderr);
    assert!(
        std::fs::read_to_string(&file)
            .unwrap_or_default()
            .contains(phrase),
        "the fixture's premise: the file holds the result's text under --telemetry"
    );
    let id = session_id_of(&sandbox, &out.stderr);
    let show = sandbox.dch(&["--telemetry-show", &id]);
    let text = String::from_utf8_lossy(&show.stdout);
    assert!(show.status.success(), "the show verb succeeds: {show:?}");
    assert!(!text.contains(phrase), "no content by default:\n{text}");
    assert!(
        text.contains("tool.result") && text.contains("Read"),
        "the result's line:\n{text}"
    );
    let full = sandbox.dch(&["--telemetry-show", &id, "--telemetry-full"]);
    let full = String::from_utf8_lossy(&full.stdout);
    assert!(
        full.contains(phrase),
        "the flag prints what the file holds:\n{full}"
    );
    // The kind filter narrows the timeline alone: one result line, the totals
    // still naming every kind the file holds.
    let only = sandbox.dch(&["--telemetry-show", &id, "--telemetry-kind", "tool.result"]);
    let only = String::from_utf8_lossy(&only.stdout);
    let timeline: Vec<&str> = only
        .lines()
        .skip(2)
        .skip_while(|line| line.is_empty())
        .take_while(|line| !line.is_empty())
        .collect();
    assert_eq!(timeline.len(), 1, "one tool.result line:\n{only}");
    assert!(
        timeline[0].contains("tool.result"),
        "and the row is a tool.result row, not another kind's that passed the filter: {only}"
    );
    // The totals' own "by kind" row names every kind the file holds with
    // its count; the kind filter narrowed the timeline alone, so the run's
    // start is counted there — a stray `run.start` row under the timeline
    // with no totals would not pass.
    let by_kind = only
        .lines()
        .find(|line| line.starts_with("by kind"))
        .unwrap_or_else(|| panic!("the totals' by-kind row:\n{only}"));
    assert!(
        by_kind.contains("run.start 1"),
        "the totals count the run's start, whatever the timeline shows:\n{only}"
    );
    assert!(
        !timeline.iter().any(|line| line.contains("run.start")),
        "the timeline alone is narrowed: {timeline:?}"
    );
}

#[test]
fn a_short_tui_session_records_frame_seconds() {
    // A run whose answer is held back for three seconds keeps the display
    // animating from its claim to its landing — a display at rest draws
    // nothing, so no frame lane would close — and the session sits on its
    // answer a while before the quit: every second of drawing closes a
    // `tui.frame` record, a second apart by `mono_ns`, each with its draws
    // and its cycle figures; the snapshot timer, set to a second, writes
    // `metrics.snapshot` records before the run's end, two of them at
    // least — their cadence the recorder's controlled-clock pin's; the close
    // carries the metrics, `dch.telemetry.records` among them; no
    // `tui.draw` is written at `full` detail, which lifts no trace; and
    // the show names the frame records in one frame line under the story.
    let sandbox = Sandbox::with_server(CannedServer::sse_scheduled(vec![(
        sse_text_turn("frame seconds"),
        Duration::from_secs(3),
    )]));
    sandbox.extend_config("[telemetry]\nsnapshot_secs = 1\nflush_ms = 60000\n");
    let mut session = sandbox.dch_pty(&["--telemetry"]);
    session.expect("test-model", Duration::from_secs(20));
    session.send(b"draw for a while");
    session.send(b"\r");
    session.expect("frame seconds", Duration::from_secs(30));
    std::thread::sleep(Duration::from_millis(1_500));
    let status = session.quit_and_finish(Duration::from_secs(20));
    assert!(status.success(), "the TUI exits cleanly: {status:?}");
    let files = all_session_events(&sandbox.telemetry_dir());
    let [file] = files.as_slice() else {
        panic!("one session's file: {files:?}");
    };
    let records = records_of(file);
    let frames = of_kind(&records, "tui.frame");
    assert!(
        frames.len() >= 2,
        "a frame record per second of the held-back run, in {:?}",
        kinds_of(&records)
    );
    for pair in frames.windows(2) {
        let earlier = pair[0]["mono_ns"].as_u64().unwrap_or(0);
        let later = pair[1]["mono_ns"].as_u64().unwrap_or(0);
        let gap_ms = later.saturating_sub(earlier) / 1_000_000;
        assert!(
            (900..=2_500).contains(&gap_ms),
            "the frame records a second apart, not {gap_ms} ms: {pair:?}"
        );
    }
    for frame in &frames {
        assert!(
            frame["data"]["draws"]
                .as_u64()
                .is_some_and(|draws| draws >= 1),
            "a second of drawing has its draws: {frame:?}"
        );
        assert!(
            frame["data"]["cycle_p95_ms"].is_u64(),
            "and its cycle figures: {frame:?}"
        );
    }
    // The timer's snapshots alone, by sequence: those stamped before the
    // run's end, which forces one of its own — a single timer snapshot and
    // the forced one would otherwise satisfy a count taken over all.
    let run_end_seq = of_kind(&records, "run.end")[0]["seq"]
        .as_u64()
        .expect("the run's end is sequenced");
    let snapshots: Vec<serde_json::Value> = of_kind(&records, "metrics.snapshot")
        .into_iter()
        .filter(|snapshot| {
            snapshot["seq"]
                .as_u64()
                .is_some_and(|seq| seq < run_end_seq)
        })
        .cloned()
        .collect();
    assert!(
        snapshots.len() >= 2,
        "two of the timer's snapshots precede the run's end: {:?}",
        kinds_of(&records)
    );
    // Their spacing is not read here: a tick's own work delays the stamp
    // it takes, so two eligible ticks a second apart can stamp 860 ms
    // apart, and a run's snapshots are no measure of the timer. The
    // cadence is the recorder's controlled-clock pin's
    // (`snapshots_are_stamped_one_interval_apart_under_the_controlled_clock`).
    assert!(
        of_kind(&records, "tui.draw").is_empty(),
        "`full` detail lifts no trace: {:?}",
        of_kind(&records, "tui.draw")
    );
    let close = records
        .iter()
        .find(|record| record["kind"] == json!("session.close"))
        .expect("the close ends the file");
    let names: Vec<&str> = close["data"]["metrics"]["series"]
        .as_array()
        .expect("the close carries the metrics as series")
        .iter()
        .filter_map(|series| series["name"].as_str())
        .collect();
    assert!(
        names.contains(&"dch.telemetry.records"),
        "the close's metrics count the records: {names:?}"
    );
    let id = file
        .parent()
        .and_then(|dir| dir.file_name())
        .and_then(|name| name.to_str())
        .unwrap_or_default();
    let show = sandbox.dch(&["--telemetry-show", id]);
    assert!(
        show.status.success(),
        "exit 0: {}",
        String::from_utf8_lossy(&show.stderr)
    );
    let text = String::from_utf8_lossy(&show.stdout);
    let frame_line = text
        .lines()
        .find(|line| line.starts_with("frames    "))
        .unwrap_or_default();
    assert!(
        frame_line.starts_with(&format!("frames    {} records", frames.len())),
        "the frame block counts the file's frame records:\n{text}"
    );
    assert!(
        frame_line.contains(" s of drawing  mean ") && frame_line.contains(" cycle p95 "),
        "the block's figures:\n{frame_line}"
    );
}

#[test]
#[ignore = "a budget pin, run by hand on a quiet machine: \
    cargo test -p dch --test telemetry turning_telemetry_on -- --ignored --nocapture"]
fn turning_telemetry_on_costs_a_run_a_bounded_fixed_cost() {
    // The same headless run ten times with the recorder off and ten times
    // on, interleaved so a drift of the machine lands on both alike: the
    // wall time around each run, both medians printed with their ratio.
    // The recorder's cost is fixed per process — the thread, the file, the
    // close — so on a run this short the ratio says nothing (a hand run
    // measured 1.5x on 72 ms, some 37 ms of fixed cost), and the pin
    // bounds that fixed cost instead; the ratio bound applies to a run
    // long enough to carry it, five hundred milliseconds and up; it is run
    // by hand.
    const RUNS: usize = 10;
    const FIXED_COST_BOUND: Duration = Duration::from_millis(60);
    const RATIO_BOUND: f64 = 1.05;
    const RATIO_FLOOR: Duration = Duration::from_millis(500);
    let sandbox = Sandbox::sse(vec![sse_text_turn("done"); 2 * RUNS]);
    let mut off = Vec::new();
    let mut on = Vec::new();
    for _ in 0..RUNS {
        for (telemetry, samples) in [(false, &mut off), (true, &mut on)] {
            let args: Vec<&str> = if telemetry {
                vec!["--telemetry", "say done"]
            } else {
                vec!["say done"]
            };
            let started = std::time::Instant::now();
            let out = sandbox.dch(&args);
            let took = started.elapsed();
            assert!(
                out.status.success(),
                "the run completes: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            samples.push(took);
        }
    }
    off.sort();
    on.sort();
    let median = |samples: &[Duration]| samples[samples.len() / 2];
    let (off_median, on_median) = (median(&off), median(&on));
    let fixed = on_median.saturating_sub(off_median);
    let ratio = on_median.as_secs_f64() / off_median.as_secs_f64();
    eprintln!(
        "the wall of a headless run, median of {RUNS}: telemetry off {off_median:?}, on {on_median:?}, fixed {fixed:?}, ratio {ratio:.2}"
    );
    assert!(
        fixed < FIXED_COST_BOUND,
        "the recorder's fixed cost per run is {fixed:?}: {on_median:?} against {off_median:?}"
    );
    if off_median >= RATIO_FLOOR {
        assert!(
            ratio < RATIO_BOUND,
            "telemetry on costs {ratio:.2}x a {off_median:?} run: {on_median:?}"
        );
    }
}

#[test]
#[cfg(feature = "telemetry-http")]
fn the_last_batch_leaves_with_the_run() {
    // An http sink batching at 500 records or sixty seconds holds the whole
    // session until the exit; the guard's drop on a blocking thread lets the
    // runtime poll the sink's finish, so the server's last body holds the
    // `session.close` that only the finish could have sent — the guard
    // dropped on the runtime's own thread would starve the batcher and
    // lose it.
    let server = ScriptedServer::start(Vec::new());
    let sandbox = Sandbox::sse(vec![sse_text_turn("batch flushed marker")]);
    sandbox.extend_config(&format!(
        "[telemetry]\nflush_ms = 60000\n\n[[telemetry.sinks]]\ntype = \"http\"\nurl = \"{}\"\n\
         batch_records = 500\nbatch_secs = 60\n",
        server.url()
    ));
    let mut session = sandbox.dch_pty(&["--telemetry"]);
    session.expect("test-model", Duration::from_secs(20));
    session.send(b"last batch");
    session.send(b"\r");
    // A marker the prompt does not spell: the wait is for the provider's
    // answer, and the typed prompt itself would satisfy a search for its
    // own words before the turn began.
    session.expect("batch flushed marker", Duration::from_secs(30));
    let status = session.quit_and_finish(Duration::from_secs(20));
    assert!(status.success(), "the TUI exits cleanly: {status:?}");
    assert!(
        server.wait_for_requests(1, Duration::from_secs(10)),
        "the exit posted the held batch: {:?}",
        server.requests()
    );
    let taken = server.requests();
    let last = taken.last().expect("a request").body.clone();
    assert!(
        last.contains("\"session.close\""),
        "the close only the finish could send, in the last body:\n{last}"
    );
    assert!(
        last.contains("\"run.start\"") && last.contains("\"turn.end\""),
        "with the run it held:\n{last}"
    );
}

#[test]
#[cfg(feature = "telemetry-http")]
fn a_run_with_an_http_sink_sends_metadata_and_keeps_the_run_intact() {
    // A headless run with a marker in its prompt and an http sink
    // capturing nothing: the server's bodies hold the run's shape —
    // `run.start` and `run.end` — and never the marker; and the run is the
    // run it would be without the sink, by exit code and stdout alike.
    let server = ScriptedServer::start(Vec::new());
    let with_sink = Sandbox::sse(vec![sse_text_turn("ANSWER-MARK-9c2e")]);
    with_sink.extend_config(&format!(
        "[telemetry]\n\n[[telemetry.sinks]]\ntype = \"http\"\nurl = \"{}\"\n\
         batch_records = 500\nbatch_secs = 60\n",
        server.url()
    ));
    let plain = Sandbox::sse(vec![sse_text_turn("ANSWER-MARK-9c2e")]);
    let sink_run = with_sink.dch(&["--telemetry", "MARKER-PROMPT-7f3a please"]);
    let plain_run = plain.dch(&["--telemetry", "MARKER-PROMPT-7f3a please"]);
    assert!(
        server.wait_for_requests(1, Duration::from_secs(10)),
        "the sink posted: {:?}",
        server.requests()
    );
    let wire: String = server
        .requests()
        .iter()
        .map(|served| served.body.clone())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        wire.contains("\"run.start\"") && wire.contains("\"run.end\""),
        "the run's shape on the wire:\n{wire}"
    );
    let leaking: Vec<String> = wire
        .lines()
        .filter(|line| line.contains("MARKER-PROMPT-7f3a"))
        .map(|line| line.chars().take(600).collect())
        .collect();
    assert!(leaking.is_empty(), "the prompt never leaves: {leaking:#?}");
    assert_eq!(
        sink_run.status.code(),
        plain_run.status.code(),
        "the same exit code"
    );
    assert_eq!(sink_run.stdout, plain_run.stdout, "the same stdout");
    assert!(
        sink_run.status.success(),
        "{:?}",
        String::from_utf8_lossy(&sink_run.stderr)
    );
}

#[test]
#[cfg(feature = "telemetry-http")]
fn a_run_with_an_http_sink_capturing_responses_sends_the_text() {
    // The same run with the sink capturing `responses`: the bodies hold the
    // model's scripted answer — `model.response` with its text — and still
    // never the prompt.
    let server = ScriptedServer::start(Vec::new());
    let sandbox = Sandbox::sse(vec![sse_text_turn("ANSWER-MARK-9c2e")]);
    sandbox.extend_config(&format!(
        "[telemetry]\n\n[[telemetry.sinks]]\ntype = \"http\"\nurl = \"{}\"\n\
         batch_records = 500\nbatch_secs = 60\ncapture = [\"responses\"]\n",
        server.url()
    ));
    let out = sandbox.dch(&["--telemetry", "MARKER-PROMPT-7f3a please"]);
    assert!(
        out.status.success(),
        "the run completes: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        server.wait_for_requests(1, Duration::from_secs(10)),
        "the sink posted: {:?}",
        server.requests()
    );
    let wire: String = server
        .requests()
        .iter()
        .map(|served| served.body.clone())
        .collect::<Vec<_>>()
        .join("\n");
    let responses: Vec<&str> = wire
        .lines()
        .filter(|line| line.contains("\"model.response\""))
        .collect();
    assert!(
        responses
            .iter()
            .any(|line| line.contains("ANSWER-MARK-9c2e")),
        "the model's text, through `model.response`: {wire}"
    );
    let leaking: Vec<String> = wire
        .lines()
        .filter(|line| line.contains("MARKER-PROMPT-7f3a"))
        .map(|line| line.chars().take(600).collect())
        .collect();
    assert!(
        leaking.is_empty(),
        "the prompt still never leaves: {leaking:#?}"
    );
}

// The two gates and the one exit the whole-set review named open: the
// file sink without the prompt class, and a construction failure's exit.
mod closed {
    use super::*;

    /// Every events file under `root`, adopted or still pending.
    #[cfg(feature = "telemetry-langfuse")]
    fn every_events_file(root: &std::path::Path) -> Vec<std::path::PathBuf> {
        fn walk(dir: &std::path::Path, found: &mut Vec<std::path::PathBuf>) {
            for entry in std::fs::read_dir(dir)
                .expect("a readable directory")
                .flatten()
            {
                let path = entry.path();
                if path.is_dir() {
                    walk(&path, found);
                } else if path.file_name().is_some_and(|name| name == "events.jsonl") {
                    found.push(path);
                }
            }
        }
        let mut found = Vec::new();
        walk(root, &mut found);
        found.sort();
        found
    }

    #[test]
    fn without_the_prompt_class_the_file_carries_no_prompt_anywhere() {
        // The file sink at `full` with the prompt class left out: the task
        // given on the command line is in no record — not in `session.open`'s
        // `argv`, whose task text stands in as a marker, not in the turn's
        // `query`, not in the `agent.turn` span's `query` the relay lifts,
        // not in `run.end`'s `unfinished_input` — while the run's shape is
        // written whole. The catalog gates the turn's query; the writers gate
        // the other three under the same class, and this is the file-sink
        // proof of all of them at once.
        let marker = "MARKER-PROMPT-7c1e";
        let sandbox = Sandbox::with_server(CannedServer::sse(vec![sse_text_turn(
            "an answer without the prompt",
        )]));
        sandbox.extend_config(
            "[telemetry]\ndetail = \"full\"\ncapture = [\"responses\"]\n\
             \n[[telemetry.sinks]]\ntype = \"file\"\n",
        );
        let out = sandbox.dch(&["--telemetry", &format!("do the thing {marker}")]);
        assert!(
            out.status.success(),
            "the run completes: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let records = events_under(&sandbox.telemetry_dir());
        let kinds = kinds_of(&records);
        assert!(
            in_order(
                &kinds,
                &[
                    "session.open",
                    "run.start",
                    "turn.start",
                    "turn.end",
                    "run.end",
                    "session.close"
                ]
            ),
            "the run's shape is written whole: {kinds:?}"
        );
        let open = of_kind(&records, "session.open")[0]["data"]["argv"].clone();
        assert!(open.is_array(), "argv is on record: {open}");
        let wire = serde_json::to_string(&records).expect("the records serialize");
        assert!(
            !wire.contains(marker),
            "the prompt is in no record without the prompt class"
        );
    }

    #[cfg(feature = "telemetry-http")]
    #[test]
    fn a_construction_failure_after_the_recorder_stood_gives_its_http_batch_its_attempt() {
        // A run that fails to construct its runner once the recorder stands,
        // an http sink beside the file with a batch no interval would
        // close: the records written before the failure, and the close only
        // the exit writes, sit in the batcher when the exit comes, and the
        // exit's finish gives them their one attempt — the server takes
        // them before the process ends — as the completed run's exit would.
        // The guard dropped on the runtime thread instead would starve the
        // batcher for its whole bound and lose them all.
        let server = ScriptedServer::start(vec![common::Serve::status(200)]);
        let sandbox = Sandbox::with_server(CannedServer::sse(vec![sse_text_turn("never reached")]));
        sandbox.extend_config(&format!(
            "[telemetry]\ndetail = \"full\"\n[[telemetry.sinks]]\ntype = \"file\"\n\
             \n[[telemetry.sinks]]\ntype = \"http\"\nurl = \"{}\"\nbatch_records = 500\nbatch_secs = 60\n\
             \n[[mcp.servers]]\nname = \"nowhere\"\ncommand = \"/nonexistent/mcp-server\"\n",
            server.url()
        ));
        let out = sandbox.dch(&["--telemetry", "do the thing"]);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_eq!(
            out.status.code(),
            Some(1),
            "a construction failure exits 1: {stderr}"
        );
        let requests = server.requests();
        assert!(
            requests
                .iter()
                .any(|served| served.body.contains("\"kind\":\"session.close\"")),
            "the exit's finish carried the close to the http sink: {requests:?}"
        );
        assert!(
            requests
                .iter()
                .any(|served| served.body.contains("\"kind\":\"session.open\"")),
            "and the opening records with it: {requests:?}"
        );
    }

    #[cfg(feature = "telemetry-langfuse")]
    #[test]
    fn a_construction_failure_after_the_recorder_stood_closes_the_file() {
        // A run that fails to construct its runner once the recorder stands
        // exits the way a completed run does — the exporters flushed, the
        // guard dropped off the runtime — so the pending session's file ends
        // with a normal close that carries the Langfuse figures the flush
        // hands over, as a completed run's close does: no exchange stood, so
        // nothing was evicted or lost, and the figures prove the flush ran.
        let sandbox = Sandbox::with_server(CannedServer::sse(vec![sse_text_turn("never reached")]));
        // An MCP server the runner cannot spawn: the failure is the
        // runner's own, at the build, after `configure` stood the recorder
        // and before any exchange.
        sandbox.extend_config(
            "[telemetry]\ndetail = \"full\"\n[[telemetry.sinks]]\ntype = \"file\"\n\
             \n[[telemetry.sinks]]\ntype = \"langfuse\"\nhost = \"http://127.0.0.1:1\"\n\
             \n[[mcp.servers]]\nname = \"nowhere\"\ncommand = \"/nonexistent/mcp-server\"\n",
        );
        let out = sandbox.dch_env(
            &["--telemetry", "do the thing"],
            &[
                ("LANGFUSE_PUBLIC_KEY", "pk-lf-unbuilt"),
                ("LANGFUSE_SECRET_KEY", "sk-lf-unbuilt"),
            ],
        );
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_eq!(
            out.status.code(),
            Some(1),
            "a construction failure exits 1: {stderr}"
        );
        assert!(
            stderr.contains("agent construction"),
            "and the failure is the runner's: {stderr}"
        );
        let files = every_events_file(&sandbox.telemetry_dir());
        let [file] = files.as_slice() else {
            panic!("one events file, the pending session's: {files:?}")
        };
        assert!(
            file.components().any(|part| part.as_os_str() == "pending"),
            "a run that never started is never adopted: {}",
            file.display()
        );
        let records = records_of(file);
        let (close, _) = records.split_last().expect("the file holds records");
        assert_eq!(close["kind"], json!("session.close"), "{close:#?}");
        assert_eq!(close["data"]["exit"], json!("normal"), "{close:#?}");
        assert_eq!(
            close["data"]["export"],
            json!({ "langfuse": { "evicted": 0, "batches_lost": 0 } }),
            "the exporters' flush ran at this exit, and handed the close its figures: {close:#?}"
        );
    }
}

// The Langfuse route, end to end: the native exporter behind a fake ingest
// endpoint, through the real binary's exits.
#[cfg(feature = "telemetry-langfuse")]
mod langfuse {
    use super::*;
    use common::IngestServer;

    /// The keys one run is given, as the child's environment.
    const KEYS: [(&str, &str); 2] = [
        ("LANGFUSE_PUBLIC_KEY", "pk-lf-e2e-3a1f"),
        ("LANGFUSE_SECRET_KEY", "sk-lf-e2e-9e7b"),
    ];

    /// The known keys as the Basic scheme's token: base64 of the two around
    /// a colon, spelled out so the pin depends on no crate but std.
    fn basic_token(user: &str, password: &str) -> String {
        const ALPHABET: &[u8; 64] =
            b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
        let bytes = format!("{user}:{password}").into_bytes();
        let mut token = String::new();
        for chunk in bytes.chunks(3) {
            let triple = [
                chunk[0],
                *chunk.get(1).unwrap_or(&0),
                *chunk.get(2).unwrap_or(&0),
            ];
            let n =
                (u32::from(triple[0]) << 16) | (u32::from(triple[1]) << 8) | u32::from(triple[2]);
            let six = |shift: u32| ALPHABET[(n >> shift) as usize & 63] as char;
            token.push(six(18));
            token.push(six(12));
            token.push(if chunk.len() > 1 { six(6) } else { '=' });
            token.push(if chunk.len() > 2 { six(0) } else { '=' });
        }
        token
    }

    /// The `[telemetry]` tables of a run that exports to `host` beside a
    /// file sink, at `detail`.
    fn section(host: &str, detail: &str) -> String {
        format!(
            "[telemetry]\ndetail = \"{detail}\"\n[[telemetry.sinks]]\ntype = \"file\"\n\
             \n[[telemetry.sinks]]\ntype = \"langfuse\"\nhost = \"{host}\"\n"
        )
    }

    /// A sandbox whose telemetry exports to `ingest` beside a file sink.
    fn ingesting(bodies: Vec<String>, ingest: &IngestServer, detail: &str) -> Sandbox {
        let sandbox = Sandbox::with_server(CannedServer::sse(bodies));
        sandbox.extend_config(&section(&ingest.url(), detail));
        sandbox
    }

    /// A sandbox of the same run without the exporter: the file sink alone.
    fn plain(answer: &str) -> Sandbox {
        let sandbox = Sandbox::with_server(CannedServer::sse(vec![sse_text_turn(answer)]));
        sandbox.extend_config(
            "[telemetry]\ndetail = \"full\"\n[[telemetry.sinks]]\ntype = \"file\"\n",
        );
        sandbox
    }

    /// Every record of the sandbox's session, parsed.
    fn records_of_session(sandbox: &Sandbox) -> Vec<serde_json::Value> {
        all_session_events(&sandbox.telemetry_dir())
            .iter()
            .flat_map(|file| records_of(file))
            .collect()
    }

    /// The run's story as the file tells it: the kinds in order, the
    /// recorder's own notices, the close, and the title's best-effort
    /// `model.aux` left out — the exit waits a bounded moment for the
    /// title, so under load one run of a pair carries its record and the
    /// other does not, and it is no part of what the pair compares.
    fn story_of(sandbox: &Sandbox) -> Vec<String> {
        records_of_session(sandbox)
            .into_iter()
            .filter(|record| {
                let kind = record["kind"].as_str().unwrap_or_default();
                !SELF_KINDS.contains(&kind) && kind != "model.aux"
            })
            .map(|record| record["kind"].as_str().unwrap_or_default().to_owned())
            .collect()
    }

    /// The session's close record.
    fn close_of(sandbox: &Sandbox) -> serde_json::Value {
        records_of_session(sandbox)
            .into_iter()
            .find(|record| record["kind"] == "session.close")
            .expect("the close is in the file")
    }

    /// The `telemetry.sink` records of the run that say `sink` `event`.
    fn sink_records(sandbox: &Sandbox, sink: &str, event: &str) -> Vec<serde_json::Value> {
        records_of_session(sandbox)
            .into_iter()
            .filter(|record| {
                record["kind"] == "telemetry.sink"
                    && record["data"]["sink"] == sink
                    && record["data"]["event"] == event
            })
            .collect()
    }

    /// The runs' traces as the server holds them: every run's two
    /// `trace-create` envelopes — the one when it opened and the one when
    /// it closed, under one id and one session — folded to `(id, the
    /// close)` per run, in first-seen order. The legacy endpoint has no
    /// trace update event, so a second create is how a run's close lands.
    fn traces_per_run(ingest: &IngestServer) -> Vec<(String, serde_json::Value)> {
        let mut order: Vec<String> = Vec::new();
        let mut by_id: std::collections::BTreeMap<String, Vec<serde_json::Value>> =
            std::collections::BTreeMap::new();
        for create in ingest.envelopes_of("trace-create") {
            let id = create["body"]["id"]
                .as_str()
                .expect("a trace-create names its trace")
                .to_string();
            if !by_id.contains_key(&id) {
                order.push(id.clone());
            }
            by_id.entry(id).or_default().push(create);
        }
        let mut runs = Vec::new();
        for id in order {
            let mut pair = by_id.remove(&id).expect("the id was seen");
            assert_eq!(
                pair.len(),
                2,
                "a run's trace is created when it opens and again when it closes, \
                 one id: {id}: {pair:#?}"
            );
            let close = pair.swap_remove(1);
            assert_eq!(
                pair[0]["body"]["sessionId"], close["body"]["sessionId"],
                "the open and the close name the same session: {close:#?}"
            );
            runs.push((id, close));
        }
        runs
    }

    /// One run's trace as the server holds it: its open and close
    /// `trace-create` under one id, every span and every score hung off
    /// that id.
    fn one_trace_with_scores(ingest: &IngestServer) -> serde_json::Value {
        let envelopes = ingest.envelopes();
        let mut runs = traces_per_run(ingest);
        assert_eq!(runs.len(), 1, "one trace for the run: {envelopes:#?}");
        let (id, trace) = runs.swap_remove(0);
        let spans: Vec<_> = envelopes
            .iter()
            .filter(|envelope| {
                matches!(
                    envelope["type"].as_str(),
                    Some("span-create" | "generation-create")
                )
            })
            .collect();
        assert!(
            !spans.is_empty(),
            "the run's spans were exported: {envelopes:#?}"
        );
        for span in &spans {
            assert_eq!(
                span["body"]["traceId"], id,
                "every span on the one trace: {span:#?}"
            );
        }
        let scores = ingest.envelopes_of("score-create");
        assert!(
            !scores.is_empty(),
            "the run's scores were exported: {envelopes:#?}"
        );
        for score in &scores {
            assert_eq!(
                score["body"]["traceId"], id,
                "every score on the one trace: {score:#?}"
            );
        }
        let total = scores
            .iter()
            .find(|score| score["body"]["name"] == "token_total")
            .expect("the token_total score");
        assert!(
            total["body"]["value"].is_number(),
            "a numeric score: {total:#?}"
        );
        trace
    }

    /// The run: the headless one prompt, the keys in the child's
    /// environment.
    fn run(sandbox: &Sandbox) -> std::process::Output {
        sandbox.dch_env(&["--telemetry", "do the thing"], &KEYS)
    }

    /// The run, waited for no longer than a minute.
    ///
    /// A shutdown parked on the silent ingest would otherwise sit out the
    /// fixture's two minutes, and the bound below never be judged.
    fn run_bounded(sandbox: &Sandbox) -> std::process::Output {
        sandbox
            .dch_env_within(
                &["--telemetry", "do the thing"],
                &KEYS,
                Duration::from_secs(60),
            )
            .expect("the run ends within the minute")
    }

    /// The session a `trace-create` envelope files its trace under.
    fn trace_session(envelope: &serde_json::Value) -> Option<&str> {
        envelope["body"]["sessionId"].as_str()
    }

    /// The session a headless run names on its way out.
    fn session_named(stderr: &[u8]) -> String {
        String::from_utf8_lossy(stderr)
            .lines()
            .rev()
            .find(|line| line.starts_with("dch: session "))
            .map(|line| line.trim_start_matches("dch: session ").trim().to_string())
            .expect("the run names its session")
    }

    #[test]
    fn a_resumed_run_files_its_trace_under_the_resumed_session() {
        // Two runs of one session: the first names it, the second resumes
        // it from the shell. Langfuse groups a session's runs by the
        // trace's `sessionId`, and the engine stamps that from its own
        // session id — a resumed run's engine is a rebuilt one. Both traces
        // must carry the saved session's id: filed under an id of its own,
        // the resumed run is invisible to whoever opens the session.
        let ingest = IngestServer::start();
        let sandbox = ingesting(
            vec![sse_text_turn("firstword"), sse_text_turn("secondword")],
            &ingest,
            "full",
        );
        let first = sandbox.dch_env(&["--telemetry", "seedword prompt"], &KEYS);
        assert!(
            first.status.success(),
            "the first run completes: {}",
            String::from_utf8_lossy(&first.stderr)
        );
        let id = session_named(&first.stderr);
        let second = sandbox.dch_env(&["--telemetry", "--resume", &id, "followup prompt"], &KEYS);
        assert!(
            second.status.success(),
            "the resumed run completes: {}",
            String::from_utf8_lossy(&second.stderr)
        );
        let runs = traces_per_run(&ingest);
        assert_eq!(runs.len(), 2, "one trace per run: {runs:#?}");
        assert_eq!(
            trace_session(&runs[0].1),
            Some(id.as_str()),
            "the first run's trace names the session it opened"
        );
        assert_eq!(
            trace_session(&runs[1].1),
            Some(id.as_str()),
            "the resumed run's trace names the same session: {:?}",
            runs[1].1
        );
    }

    #[test]
    fn a_run_after_a_live_switch_files_its_trace_under_the_switched_session() {
        // The same question through the terminal: a `/resume` onto the splash
        // rebuilds the runner, and the prompt that follows must leave a trace
        // under the session that was switched to — the file beside it already
        // does, through the recorder's session override.
        let ingest = IngestServer::start();
        let sandbox = ingesting(
            vec![
                sse_text_turn("seededword"),
                sse_text_turn("secondword"),
                sse_text_turn("secondword"),
            ],
            &ingest,
            "full",
        );
        let seed = sandbox.dch_env(&["--telemetry", "seedword prompt"], &KEYS);
        assert!(
            seed.status.success(),
            "the seeding run completes: {}",
            String::from_utf8_lossy(&seed.stderr)
        );
        let id = session_named(&seed.stderr);
        let mut session = sandbox.dch_pty_in_env(&["--telemetry"], &KEYS);
        session.expect("test-model", Duration::from_secs(20));
        session.send(format!("/resume {id}\r").as_bytes());
        session.expect("seedword prompt", Duration::from_secs(20));
        session.send(b"followup prompt\r");
        session.expect("secondword", Duration::from_secs(30));
        let status = session.quit_and_finish(Duration::from_secs(20));
        assert!(status.success(), "the TUI exits cleanly: {status:?}");
        let runs = traces_per_run(&ingest);
        assert_eq!(
            runs.len(),
            2,
            "the seed's run and the switched run: {runs:#?}"
        );
        for (_, close) in &runs {
            assert_eq!(
                trace_session(close),
                Some(id.as_str()),
                "both runs file under the one session: {:?}",
                close["body"]
            );
        }
    }

    #[test]
    fn the_langfuse_sink_batches_traces_with_basic_auth() {
        // A scripted headless run with both keys set to known values: the
        // server took at least one ingest request, every one of them a POST
        // to the API's path carrying `Basic base64(pk:sk)` over exactly those
        // values, and the run is one trace — one id across its open and
        // close `trace-create`, the `traceId` of every span exported.
        let ingest = IngestServer::start();
        let sandbox = ingesting(vec![sse_text_turn("a traced answer")], &ingest, "full");
        let out = run(&sandbox);
        assert!(
            out.status.success(),
            "the run completes: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let requests = ingest.requests();
        assert!(!requests.is_empty(), "an ingest request reached the server");
        let expected = format!("Basic {}", basic_token("pk-lf-e2e-3a1f", "sk-lf-e2e-9e7b"));
        assert_eq!(
            expected, "Basic cGstbGYtZTJlLTNhMWY6c2stbGYtZTJlLTllN2I=",
            "the token as the scheme spells it"
        );
        for served in &requests {
            assert_eq!(served.method, "POST", "{served:#?}");
            assert_eq!(served.path, "/api/public/ingestion", "{served:#?}");
            let authorization = served
                .headers
                .iter()
                .find(|(name, _)| name.eq_ignore_ascii_case("authorization"))
                .map(|(_, value)| value.as_str());
            assert_eq!(
                authorization,
                Some(expected.as_str()),
                "the keys as Basic auth, over exactly the known values: {served:#?}"
            );
        }
        let _trace = one_trace_with_scores(&ingest);
    }

    #[cfg(feature = "telemetry-otel")]
    #[test]
    fn an_otel_carried_run_leaves_only_scores_and_they_name_the_exported_trace() {
        // A scripted headless run with an `otlp` sink beside a `langfuse`
        // sink at `traces = "otel"`: the collector took the run span, the
        // ingest server took no trace, span or batched score envelope —
        // the exporter carries those — and every score left as one request
        // to the scores API, naming the trace id that was on the wire to
        // the collector, spelled as the server stores it.
        let collector = ScriptedServer::start(Vec::new());
        let ingest = IngestServer::start();
        let sandbox =
            Sandbox::with_server(CannedServer::sse(vec![sse_text_turn("a carried answer")]));
        sandbox.extend_config(&format!(
            "[telemetry]\ndetail = \"full\"\n\
             [[telemetry.sinks]]\ntype = \"otlp\"\nendpoint = \"{}\"\n\
             \n[[telemetry.sinks]]\ntype = \"langfuse\"\nhost = \"{}\"\ntraces = \"otel\"\n",
            collector.url().trim_end_matches('/'),
            ingest.url()
        ));
        let out = run(&sandbox);
        assert!(
            out.status.success(),
            "the run completes: {}",
            String::from_utf8_lossy(&out.stderr)
        );

        let traces = traces_at(&collector);
        assert!(
            traces.iter().any(|(_, body)| holds(body, "invoke_agent")),
            "the exporter carried the run span: {} requests",
            traces.len()
        );

        let served = ingest.requests();
        let envelope_types: Vec<String> = served
            .iter()
            .filter(|served| served.path.ends_with("/api/public/ingestion"))
            .filter_map(|served| serde_json::from_str::<serde_json::Value>(&served.body).ok())
            .flat_map(|body| {
                body.get("batch")
                    .and_then(serde_json::Value::as_array)
                    .cloned()
                    .unwrap_or_default()
            })
            .filter_map(|envelope| envelope["type"].as_str().map(str::to_owned))
            .collect();
        assert!(
            envelope_types.is_empty(),
            "no trace, span or batched score leaves on this route: {envelope_types:?}"
        );
        let score_doors: Vec<&common::Served> = served
            .iter()
            .filter(|served| served.path.ends_with("/api/public/scores"))
            .collect();
        assert!(
            !score_doors.is_empty(),
            "the run's scores leave, each a request of its own"
        );
        for served in &score_doors {
            assert_eq!(served.method, "POST", "{served:#?}");
            assert!(
                served.headers.iter().any(|(name, value)| {
                    name.eq_ignore_ascii_case("authorization") && value.starts_with("Basic ")
                }),
                "the scores door takes the keys: {served:#?}"
            );
        }
        let scores: Vec<serde_json::Value> = score_doors
            .iter()
            .map(|served| serde_json::from_str(&served.body).expect("a scores API body"))
            .collect();
        let ids: Vec<&str> = scores
            .iter()
            .map(|score| {
                score["traceId"]
                    .as_str()
                    .expect("every score is bound to a trace")
            })
            .collect();
        let first = ids.first().copied().expect("a score names its trace");
        assert!(
            ids.iter().all(|id| *id == first),
            "every score names the one run's trace: {ids:?}"
        );
        assert_eq!(
            first.len(),
            32,
            "the OpenTelemetry trace id as the server stores it: {first}"
        );
        let bytes: Vec<u8> = first
            .as_bytes()
            .chunks(2)
            .map(|pair| {
                u8::from_str_radix(std::str::from_utf8(pair).expect("hex digits"), 16)
                    .expect("two hex digits a byte")
            })
            .collect();
        assert!(
            traces
                .iter()
                .any(|(_, body)| body.windows(bytes.len()).any(|window| window == bytes)),
            "the trace id the scores name is the one on the wire to the collector: {first}"
        );
        for name in ["outcome", "total_turns", "input_tokens"] {
            assert!(
                scores.iter().any(|score| score["name"] == name),
                "the standard set rides; missing {name}"
            );
        }
        let outcome = scores
            .iter()
            .find(|score| score["name"] == "outcome")
            .expect("outcome");
        assert_eq!(
            outcome["value"], "success",
            "a categorical score carries its label in `value`, the shape the \
             scores API stores: {outcome}"
        );
        assert_eq!(outcome["dataType"], "CATEGORICAL");
    }

    #[test]
    fn the_prompt_never_reaches_the_native_sink() {
        // The scripted prompt, the scripted answer and a scripted tool result
        // each carry a unique marker, the sink at `detail = "full"`: no batch
        // holds any of the three — the native route records spans only, and
        // the one span field that could carry words is suppressed upstream —
        // while a batch does hold the run span's name and the engine's
        // operation name in its metadata: the tree was exported, the words
        // were not.
        let prompt = "MARKER-PROMPT-4f1a";
        let answer = "MARKER-ANSWER-8c2d";
        let tool = "MARKER-TOOL-7e3b";
        let ingest = IngestServer::start();
        let sandbox = ingesting(
            vec![
                sse_tool_call_turn("ReadFiles", &json!({"files": ["notes.txt"]})),
                sse_text_turn(&format!("noted {answer}")),
            ],
            &ingest,
            "full",
        );
        std::fs::write(
            sandbox.workdir().join("notes.txt"),
            format!("before {tool} after\n"),
        )
        .expect("the file is written");
        let out = sandbox.dch_env(&["--telemetry", &format!("read the notes {prompt}")], &KEYS);
        assert!(
            out.status.success(),
            "the run completes: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let bodies = ingest.bodies();
        assert!(!bodies.is_empty(), "the tree was exported");
        let wire = bodies.join("\n");
        assert!(
            !wire.contains(prompt) && !wire.contains(answer) && !wire.contains(tool),
            "no marker reaches the native sink: {wire}"
        );
        assert!(
            wire.contains(r#""name":"agent.run""#),
            "the run span is there: {wire}"
        );
        assert!(
            wire.contains(r#""gen_ai.operation.name":"invoke_agent""#),
            "with the engine's operation name in its metadata: {wire}"
        );
    }

    #[test]
    fn each_run_becomes_one_trace_with_scores() {
        // One run: one trace id, created when the run opens and again
        // when it closes, and `score-create` envelopes on that id, among
        // them `token_total` with a numeric value: the metrics source rode
        // the layer, and the `agent.run` close stamped the run's scores.
        let ingest = IngestServer::start();
        let sandbox = ingesting(vec![sse_text_turn("a scored answer")], &ingest, "full");
        let out = run(&sandbox);
        assert!(out.status.success());
        one_trace_with_scores(&ingest);
    }

    #[test]
    fn a_4xx_from_the_server_is_counted_not_fatal() {
        // A server answering `401` to every ingest: the run's stdout, exit
        // code and file equal the same run without the sink, the recorder's
        // own notices aside, and the close carries dch's own count of the
        // refused batches under `export.langfuse.batches_lost` — upstream's
        // counter alone would read zero — with nothing evicted.
        let without = plain("rejected fine");
        let baseline = without.dch(&["--telemetry", "do the thing"]);
        assert!(baseline.status.success());

        let ingest = IngestServer::rejecting(401);
        let sandbox = ingesting(vec![sse_text_turn("rejected fine")], &ingest, "full");
        let with = run(&sandbox);
        assert_eq!(
            with.status.code(),
            baseline.status.code(),
            "the same exit: {:?}",
            with.status
        );
        assert_eq!(
            String::from_utf8_lossy(&with.stdout),
            String::from_utf8_lossy(&baseline.stdout),
            "the same run on the screen"
        );
        assert!(
            !ingest.requests().is_empty(),
            "the batches were sent, and refused"
        );
        assert_eq!(
            story_of(&sandbox),
            story_of(&without),
            "the same story in the file"
        );
        let close = close_of(&sandbox);
        let export = &close["data"]["export"]["langfuse"];
        assert!(
            export["batches_lost"].as_u64().unwrap_or(0) >= 1,
            "dch's count of the refused batches: {close:#?}"
        );
        assert_eq!(
            export["evicted"],
            json!(0),
            "a refusal is not an eviction: {close:#?}"
        );
    }

    #[test]
    fn shutdown_awaits_the_langfuse_flush() {
        // Three exits. After the headless end, the server holds the run's
        // trace and its scores — every request it took arrived before the
        // process was gone, since it is read after `dch` returned. After the
        // quit chord in the TUI — a Ctrl-C at idle, as the harness exits it —
        // the same. Against a server that never
        // answers, the process still exits within each step's bound, the
        // flush having said `false` and the guard's shutdown its overrun,
        // each once through the handle.
        let ingest = IngestServer::start();
        let sandbox = ingesting(vec![sse_text_turn("a traced answer")], &ingest, "full");
        let out = run(&sandbox);
        assert!(out.status.success());
        one_trace_with_scores(&ingest);

        let ingest = IngestServer::start();
        let sandbox = Sandbox::with_server(CannedServer::sse_with_rate_limits(belt_bodies()));
        sandbox.extend_config(&section(&ingest.url(), "full"));
        let mut session = sandbox.dch_pty_in_env(&["--telemetry"], &KEYS);
        session.expect("test-model", Duration::from_secs(20));
        session.send(b"do the thing");
        session.send(b"\r");
        session.expect("noted, but not closing it", Duration::from_secs(30));
        let status = session.quit_and_finish(Duration::from_secs(20));
        assert!(status.success(), "the TUI exits cleanly: {status:?}");
        one_trace_with_scores(&ingest);

        let silent = IngestServer::holding();
        let sandbox = ingesting(vec![sse_text_turn("held fine")], &silent, "full");
        let started = std::time::Instant::now();
        let out = run_bounded(&sandbox);
        assert!(
            out.status.success(),
            "the run completes against a silent server"
        );
        assert!(
            started.elapsed() < Duration::from_secs(20),
            "the flush's bound (8 s against a silent collector) and the drop's end the wait: {:?}",
            started.elapsed()
        );
        assert!(
            !silent.requests().is_empty(),
            "the batch reached the server and was held"
        );
        let failed = sink_records(&sandbox, "langfuse", "failed");
        let said: Vec<&str> = failed
            .iter()
            .filter_map(|record| record["data"]["error"].as_str())
            .collect();
        assert_eq!(
            said,
            vec![
                // The flush runs to its (now 8 s) bound and says so once; the
                // guard's shutdown then finishes inside its own, so no second
                // line follows.
                "the langfuse exporter did not flush within 8s",
            ],
            "each wait that outlived its bound, said once, under the langfuse name: {failed:#?}"
        );
    }

    #[test]
    fn an_unreachable_host_costs_the_run_nothing() {
        // A host that refuses the connection: stdout, exit code and the file
        // equal the same run without the sink, the recorder's own notices
        // aside, and the exit is not held past its bounds; the close carries
        // nothing evicted — a refused connection is not an eviction — and
        // the batches the ladder dropped are dch's count.
        let without = plain("unreachable fine");
        let baseline = without.dch(&["--telemetry", "do the thing"]);
        assert!(baseline.status.success());

        let sandbox =
            Sandbox::with_server(CannedServer::sse(vec![sse_text_turn("unreachable fine")]));
        sandbox.extend_config(&section("http://127.0.0.1:1", "full"));
        let started = std::time::Instant::now();
        let with = run(&sandbox);
        assert!(with.status.success(), "{:?}", with.status.code());
        assert_eq!(
            String::from_utf8_lossy(&with.stdout),
            String::from_utf8_lossy(&baseline.stdout),
            "the same run on the screen"
        );
        assert!(
            started.elapsed() < Duration::from_secs(20),
            "and not held by the exporter: {:?}",
            started.elapsed()
        );
        assert_eq!(
            story_of(&sandbox),
            story_of(&without),
            "the same story in the file"
        );
        let close = close_of(&sandbox);
        let export = &close["data"]["export"]["langfuse"];
        assert_eq!(
            export["evicted"],
            json!(0),
            "a refused connection is not an eviction: {close:#?}"
        );
        assert!(
            export["batches_lost"].as_u64().unwrap_or(0) >= 1,
            "the ladder's drop is dch's own count: {close:#?}"
        );
    }
    #[test]
    fn a_run_after_a_clear_files_its_trace_under_the_fresh_session() {
        // The same question at a `/clear`: the rotation mints the fresh
        // id and the runner is rebuilt under it — the engine follows the
        // transcript at the clear itself, so the prompt the user sends
        // after the clear leaves a trace naming the session it belongs
        // to, never the cleared one.
        let ingest = IngestServer::start();
        let sandbox = ingesting(
            vec![sse_text_turn("firstword"), sse_text_turn("secondword")],
            &ingest,
            "full",
        );
        let mut session = sandbox.dch_pty_in_env(&["--telemetry"], &KEYS);
        session.expect("test-model", std::time::Duration::from_secs(20));
        session.send(b"beforeword prompt\r");
        session.expect("firstword", std::time::Duration::from_secs(30));
        session.send(b"/clear\r");
        session.expect("session cleared", std::time::Duration::from_secs(20));
        session.send(b"afterword prompt\r");
        session.expect("secondword", std::time::Duration::from_secs(30));
        let (status, _) = session.quit_and_read(std::time::Duration::from_secs(20));
        assert!(status.success(), "the TUI exits cleanly: {status:?}");

        let cleared = saved_session_named(&sandbox, "beforeword prompt");
        let fresh = saved_session_named(&sandbox, "afterword prompt");
        assert_ne!(cleared, fresh, "the clear minted a fresh identity");
        let runs = traces_per_run(&ingest);
        assert_eq!(runs.len(), 2, "one trace per run: {runs:#?}");
        assert_eq!(
            trace_session(&runs[0].1),
            Some(cleared.as_str()),
            "the first run's trace names the session it opened"
        );
        assert_eq!(
            trace_session(&runs[1].1),
            Some(fresh.as_str()),
            "the run after the clear names the fresh session: {:?}",
            runs[1].1
        );
    }

    /// The id of the one saved session whose transcript holds `text`.
    fn saved_session_named(sandbox: &Sandbox, text: &str) -> String {
        let mut named = Vec::new();
        let entries = std::fs::read_dir(sandbox.sessions_dir()).expect("sessions dir");
        for entry in entries.flatten() {
            let file = entry.path().join("session.json");
            if let Ok(body) = std::fs::read_to_string(&file)
                && body.contains(text)
            {
                named.push(entry.file_name().to_string_lossy().into_owned());
            }
        }
        assert_eq!(named.len(), 1, "one session holds {text:?}: {named:?}");
        named.pop().expect("the one session")
    }

    // The wire tap, end to end: the bytes of a run's provider exchanges in the
    // file, under the `wire` class alone.
    mod wire {
        use super::*;
        use common::CannedServer;

        /// The `[telemetry]` tables of a run at `full` capturing `classes`,
        /// beside a file sink; `extra` rides in the section.
        fn section(classes: &str, extra: &str) -> String {
            format!(
                "[telemetry]\ndetail = \"full\"\ncapture = [{classes}]\n{extra}\
             \n[[telemetry.sinks]]\ntype = \"file\"\n"
            )
        }

        /// A sandbox over `server`'s script, capturing the wire class alone.
        fn capturing(bodies: Vec<String>) -> Sandbox {
            let sandbox = Sandbox::with_server(CannedServer::sse(bodies));
            sandbox.extend_config(&section("\"wire\"", ""));
            sandbox
        }

        /// Every record of the sandbox's session, parsed.
        fn records(sandbox: &Sandbox) -> Vec<serde_json::Value> {
            all_session_events(&sandbox.telemetry_dir())
                .iter()
                .flat_map(|file| records_of(file))
                .collect()
        }

        /// The text one exchange's streamed answer carried, read back off the
        /// wire's frames: that exchange's chunk records in order, concatenated
        /// as the client saw them, their `data:` lines' deltas' content joined.
        ///
        /// Per exchange, since two exchanges interleave in the file — the title
        /// request's body beside the run's frames — and a record of another
        /// exchange would corrupt the first frame it preceded.
        fn answer_from_the_wire(records: &[serde_json::Value], exchange: u64) -> String {
            let frames: String = of_kind(records, "model.wire_chunk")
                .iter()
                .filter(|chunk| chunk["data"]["exchange"] == exchange)
                .filter_map(|chunk| chunk["data"]["data"].as_str())
                .collect();
            frames
                .lines()
                .filter_map(|line| line.strip_prefix("data: "))
                .filter(|data| *data != "[DONE]")
                .map(|data| {
                    serde_json::from_str::<serde_json::Value>(data)
                        .unwrap_or_else(|error| panic!("a malformed data frame {data:?}: {error}"))
                })
                .filter_map(|frame| {
                    frame["choices"][0]["delta"]["content"]
                        .as_str()
                        .map(str::to_owned)
                })
                .collect()
        }

        #[test]
        fn the_exact_request_body_reaches_the_file() {
            // With the wire class captured, every request the provider took is
            // on record byte for byte — the body in the file is the body the
            // server received — under its method and url, the credential header
            // a name with a `null` value, and no cut.
            let sandbox = capturing(vec![sse_text_turn("a wire answer")]);
            let out = sandbox.dch(&["--telemetry", "say the wire thing"]);
            assert!(
                out.status.success(),
                "the run completes: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            let records = records(&sandbox);
            let requests = of_kind(&records, "model.wire_request");
            let served = sandbox.requests();
            assert!(!served.is_empty(), "the run reached the provider");
            for body in &served {
                let on_record = requests
                    .iter()
                    .find(|request| request["data"]["body"] == *body)
                    .unwrap_or_else(|| panic!("the body the server received is on record: {body}"));
                assert_eq!(on_record["data"]["method"], json!("POST"), "{on_record:#?}");
                assert_eq!(
                    on_record["data"]["body_truncated"],
                    json!(false),
                    "{on_record:#?}"
                );
                let headers = on_record["data"]["headers"]
                    .as_object()
                    .expect("the headers object");
                assert!(
                    headers.contains_key("authorization"),
                    "the credential header's name is on record: {on_record:#?}"
                );
                assert_eq!(
                    headers["authorization"],
                    serde_json::Value::Null,
                    "and its value alone is withheld: {on_record:#?}"
                );
                assert!(
                    on_record["data"]["url"]
                        .as_str()
                        .is_some_and(|url| url.starts_with("http://127.0.0.1")),
                    "{on_record:#?}"
                );
            }
        }

        #[test]
        fn the_response_chunks_reconstruct_the_streamed_answer() {
            // The run's chunk records, concatenated, are the stream the provider
            // sent: their `data:` lines parse, and the deltas' content joined is
            // the answer `model.response` carries — a record of the `responses`
            // class, listed here beside the wire.
            let sandbox = Sandbox::with_server(CannedServer::sse(vec![sse_text_turn(
                "the streamed wire answer",
            )]));
            sandbox.extend_config(&section("\"wire\", \"responses\"", ""));
            let out = sandbox.dch(&["--telemetry", "do the thing"]);
            assert!(out.status.success());
            let records = records(&sandbox);
            let response = of_kind(&records, "model.response");
            let [response] = response.as_slice() else {
                panic!("one response: {records:#?}")
            };
            let served = sandbox.requests();
            let run_exchange = of_kind(&records, "model.wire_request")
                .into_iter()
                .find(|request| {
                    served.contains(
                        &request["data"]["body"]
                            .as_str()
                            .unwrap_or_default()
                            .to_owned(),
                    )
                })
                .expect("the run's request is on record")["data"]["exchange"]
                .as_u64()
                .expect("the exchange id");
            assert_eq!(
                answer_from_the_wire(&records, run_exchange),
                response["data"]["text"],
                "the answer, read back off the wire"
            );
            assert!(
                of_kind(&records, "model.wire_response")
                    .iter()
                    .any(|head| head["data"]["status"] == 200),
                "the response head is on record: {records:#?}"
            );
        }

        #[test]
        fn the_error_body_of_a_failed_call_reaches_the_file() {
            // A provider answering 500 with a JSON error body: the whole body is
            // on record as one chunk with no event name, the head says 500, and
            // `model.failure` stands beside it.
            let error = r#"{"error":{"message":"the provider broke","type":"server_error"}}"#;
            let sandbox =
                Sandbox::with_server(CannedServer::failing(500, "application/json", error));
            sandbox.extend_config(&section("\"wire\"", ""));
            let out = sandbox.dch(&["--telemetry", "do the thing"]);
            let records = records(&sandbox);
            assert!(
                !of_kind(&records, "model.failure").is_empty(),
                "the run records its failure: {records:#?}"
            );
            let body = of_kind(&records, "model.wire_chunk")
                .into_iter()
                .find(|chunk| {
                    chunk["data"]["event"] == "" && chunk["data"]["data"].as_str() == Some(error)
                })
                .unwrap_or_else(|| panic!("the error body, whole and unnamed: {records:#?}"));
            assert_eq!(body["data"]["coalesced"], json!(1), "{body:#?}");
            assert!(
                of_kind(&records, "model.wire_response")
                    .iter()
                    .any(|head| head["data"]["status"] == 500),
                "the failing head: {records:#?}"
            );
            let _ = out;
        }

        #[test]
        fn without_the_wire_class_no_wire_record_is_written() {
            // The same run at `full` without the class: none of the three wire
            // kinds. (The L2 `model.wire` is the relay's lift of loopctl's
            // forensics events, which a plain successful run does not emit, so
            // nothing here can speak for it.)
            let sandbox = Sandbox::with_server(CannedServer::sse(vec![sse_text_turn("unwired")]));
            sandbox.extend_config(
                "[telemetry]\ndetail = \"full\"\n[[telemetry.sinks]]\ntype = \"file\"\n",
            );
            let out = sandbox.dch(&["--telemetry", "do the thing"]);
            assert!(out.status.success());
            let records = records(&sandbox);
            for kind in [
                "model.wire_request",
                "model.wire_response",
                "model.wire_chunk",
            ] {
                assert!(
                    of_kind(&records, kind).is_empty(),
                    "no {kind} without the class: {records:#?}"
                );
            }
        }

        #[test]
        fn a_title_request_appears_on_the_wire_too() {
            // The session's naming call is an exchange like the run's: its own
            // request is on record under its own exchange id, written before
            // the `model.aux` record that reports the title.
            let sandbox = capturing(vec![sse_text_turn("a titled answer")]);
            let out = sandbox.dch(&["--telemetry", "name me"]);
            assert!(out.status.success());
            let records = records(&sandbox);
            let served = sandbox.requests();
            let run_exchanges: Vec<serde_json::Value> = of_kind(&records, "model.wire_request")
                .into_iter()
                .filter(|request| {
                    served.contains(
                        &request["data"]["body"]
                            .as_str()
                            .unwrap_or_default()
                            .to_owned(),
                    )
                })
                .map(|request| request["data"]["exchange"].clone())
                .collect();
            assert!(
                !run_exchanges.is_empty(),
                "a recorded request whose body is the main request the provider took: {records:#?}"
            );
            let title = of_kind(&records, "model.wire_request")
                .into_iter()
                .find(|request| {
                    let body = request["data"]["body"].as_str().unwrap_or_default();
                    body.contains("You name terminal agent sessions")
                        && !served.contains(&body.to_owned())
                })
                .unwrap_or_else(|| panic!("the title request, by its naming prompt: {records:#?}"));
            assert!(
                !run_exchanges.contains(&title["data"]["exchange"]),
                "an exchange of its own: {title:#?} among {run_exchanges:?}"
            );
            let aux = of_kind(&records, "model.aux")
                .into_iter()
                .find(|aux| aux["data"]["purpose"] == "title")
                .expect("the title's aux record");
            assert!(
                title["seq"].as_u64() < aux["seq"].as_u64(),
                "the request on record before the aux that reports it: {title:#?} {aux:#?}"
            );
        }

        #[test]
        fn a_large_body_is_truncated_truthfully() {
            // A request past the field cap: the body on record is cut at the
            // cap with the cut said and the true size kept; with the cap raised
            // past the body, the whole of it.
            // The prompt goes in over stdin, never the command line: a
            // hundred KiB of argument is past the Windows command line's limit,
            // and the child would fail to spawn before either cap were tested.
            let prompt = "x".repeat(100 * 1024);
            let sandbox = capturing(vec![sse_text_turn("large")]);
            let out = sandbox.dch_stdin(&["--telemetry"], &prompt);
            assert!(out.status.success());
            let cut = records(&sandbox);
            let large = of_kind(&cut, "model.wire_request")
                .into_iter()
                .find(|request| request["data"]["body_truncated"] == json!(true))
                .expect("the large request is cut");
            assert_eq!(
                large["data"]["body"].as_str().map(str::len),
                Some(65_536),
                "cut at the default cap: {large:#?}"
            );
            let true_size = large["data"]["body_bytes"].as_u64().expect("the size");
            assert!(true_size > 65_536, "the true size kept: {true_size}");

            let sandbox = Sandbox::with_server(CannedServer::sse(vec![sse_text_turn("large")]));
            sandbox.extend_config(&section("\"wire\"", "max_field_bytes = 400000\n"));
            let out = sandbox.dch_stdin(&["--telemetry"], &prompt);
            assert!(out.status.success());
            let all = records(&sandbox);
            let whole = of_kind(&all, "model.wire_request")
                .into_iter()
                .find(|request| request["data"]["body_bytes"].as_u64() == Some(true_size))
                .unwrap_or_else(|| panic!("the same request, whole: {all:#?}"));
            assert_eq!(whole["data"]["body_truncated"], json!(false), "{whole:#?}");
            assert_eq!(
                whole["data"]["body"].as_str().map(str::len),
                Some(usize::try_from(true_size).unwrap_or(usize::MAX)),
                "whole at the raised cap"
            );
        }
    }
}
