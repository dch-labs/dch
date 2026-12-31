//! Shared fixtures for the integration suites.
//!
//! One canned-SSE provider endpoint standing in for the model, one
//! isolated HOME standing in for the user's, and spawners for the real
//! `dch` binary against both — every scripted scenario, automated or
//! terminal-driven, is the same shape: script the model's turns as
//! response bodies, run the binary, assert on stdout, the exit code,
//! the session store under the isolated HOME, and the effects in the
//! workdir.

#![allow(dead_code)]

use std::io::Read;
use std::io::Write;
use std::net::TcpListener;
use std::net::TcpStream;
use std::path::Path;
use std::path::PathBuf;
use std::process::Output;
use std::process::Stdio;
use std::sync::Arc;
use std::sync::Mutex;

/// One canned HTTP response the server hands to the next connection.
///
/// The scripted stream is a queue of these: each arriving connection
/// takes the head entry whole — its hold first, then its bytes — so a
/// scenario spells a provider's turns out as a list. When the queue
/// runs dry the server answers 500 and closes, which is how a
/// scripted stream ends.
struct CannedResponse {
    /// The status code the response answers with.
    ///
    /// `200` for every scripted turn and plain fixture; a failure scenario
    /// answers the provider's own error status, with the body a provider
    /// would send beside it.
    status: u16,

    /// The `Content-Type` header value the response carries.
    ///
    /// The scripted body decides it: `text/event-stream` for provider
    /// turns, anything else for a plain fixture a tool fetches.
    content_type: String,

    /// The response body, verbatim on the wire.
    ///
    /// For SSE responses this is the full `data:`-event stream the
    /// provider client parses, exactly as a scripted model would send
    /// it.
    body: String,

    /// How long the server sleeps before answering with this body.
    ///
    /// Zero for an immediate answer; a positive hold keeps the
    /// request in flight for scenarios that need to catch the binary
    /// mid-turn — a kill or a cancel landing before the response
    /// arrives.
    delay: std::time::Duration,
}

/// A latch a pin closes on the provider's answer and opens when it wills.
///
/// A latched [`CannedServer`] takes each turn's request — recording it, so
/// the pin reads what the model was shown — counts the take, and waits on
/// the latch before answering. [`Latch::release`] lets exactly one held
/// answer go, so a pin can answer a turn and hold the next; [`Latch::open`]
/// opens the latch for good, and every answer after is immediate. Clones
/// share one latch, as a pin and its server do.
#[derive(Clone, Default)]
pub struct Latch {
    taken: Arc<(Mutex<usize>, std::sync::Condvar)>,

    gate: Arc<(Mutex<Gate>, std::sync::Condvar)>,
}

/// The latch's state: how many answers may go, and whether all may.
#[derive(Default)]
struct Gate {
    permits: usize,

    open: bool,
}

/// The guard [`Latch::open_on_drop`] returns: the latch opens when it drops.
///
/// Held across a scoped run from before the run's thread is spawned, its
/// drop is the scope body's last act on every exit, a panic's included, and
/// it precedes the scope's join of the run's thread.
pub struct OpenOnDrop(Latch);

impl Drop for OpenOnDrop {
    fn drop(&mut self) {
        self.0.open();
    }
}

impl Latch {
    /// A latch closed: every answer is held until the first release.
    pub fn new() -> Self {
        Self::default()
    }

    /// The server's side: count the take, then wait for a permit.
    fn hold(&self) {
        let (taken, counted) = &*self.taken;
        {
            let mut taken = taken
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            *taken = taken.saturating_add(1);
        }
        counted.notify_all();
        let (gate, released) = &*self.gate;
        let gate = gate
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut gate = released
            .wait_while(gate, |gate| gate.permits == 0 && !gate.open)
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !gate.open {
            gate.permits = gate.permits.saturating_sub(1);
        }
    }

    /// Wait until the server has taken `n` held requests.
    ///
    /// Whether it had within `timeout`; a pin that hears `false` failed to
    /// reach the moment and must not go on to act on a run not in flight.
    pub fn wait_taken(&self, n: usize, timeout: std::time::Duration) -> bool {
        let deadline = std::time::Instant::now()
            .checked_add(timeout)
            .expect("deadline computable");
        let (taken, counted) = &*self.taken;
        let taken = taken
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if *taken >= n {
            return true;
        }
        let (taken, _) = counted
            .wait_timeout_while(
                taken,
                deadline.saturating_duration_since(std::time::Instant::now()),
                |taken| *taken < n,
            )
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *taken >= n
    }

    /// Let exactly one held answer go — the next one waiting, or the next
    /// to arrive — and hold the rest.
    pub fn release(&self) {
        let (gate, released) = &*self.gate;
        let mut gate = gate
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        gate.permits = gate.permits.saturating_add(1);
        released.notify_all();
    }

    /// Let every held answer go, and hold none after.
    pub fn open(&self) {
        let (gate, released) = &*self.gate;
        let mut gate = gate
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        gate.open = true;
        released.notify_all();
    }

    /// A guard that opens the latch when it drops, on a pin's every exit.
    ///
    /// Taken in a scope's body before the run's thread is spawned: a pin
    /// that panics between two holds leaves its child waiting on the latch,
    /// and the scope joins the run's thread before it resumes the panic —
    /// the suite hangs where the assertion failed. The guard's drop opens
    /// the latch first, so the held answer arrives, the run ends and the
    /// thread joins, and the failure is the assertion's own.
    pub fn open_on_drop(&self) -> OpenOnDrop {
        OpenOnDrop(self.clone())
    }

    /// The requests taken and held so far.
    pub fn taken(&self) -> usize {
        *self
            .taken
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

/// A canned provider endpoint on an ephemeral local port.
///
/// Serves one response body per accepted connection, in the order they
/// were scripted, and records every provider-turn request body it
/// receives — session-title requests are answered from the canned
/// title and withheld from the recording — the recordings are how
/// tests assert on what the model was shown (tool
/// results, resumed history, block messages) without touching the
/// engine's internals. Each response closes the connection, so the
/// provider client's keep-alive pool never couples two scripted turns
/// to one socket.
pub struct CannedServer {
    /// The port the endpoint listens on.
    ///
    /// Handed to the sandbox's config file so the spawned binary's
    /// provider client dials this server and nothing else.
    port: u16,

    /// Every provider-turn request body received so far, in arrival
    /// order.
    ///
    /// Shared with the accept thread, which appends as requests land;
    /// tests snapshot it to assert on what the model was shown.
    requests: Arc<Mutex<Vec<String>>>,

    /// Every session-title request body received so far, in arrival order.
    ///
    /// Kept apart from the turn bodies the way the in-crate servers keep
    /// them: the naming side-call is no conversation turn, so the turn
    /// count stays clean while a scenario reads what the title ask
    /// carried.
    namings: Arc<Mutex<Vec<String>>>,
}

impl CannedServer {
    /// Start a server that answers each connection with one SSE turn
    /// body, in order, and reports run-dry once the script is spent.
    pub fn sse(bodies: Vec<String>) -> Self {
        Self::start(
            bodies
                .into_iter()
                .map(|body| CannedResponse {
                    status: 200,
                    content_type: "text/event-stream".to_string(),
                    body,
                    delay: std::time::Duration::ZERO,
                })
                .collect(),
            false,
        )
    }

    /// Start an SSE server that sleeps `delay` before each answer.
    ///
    /// For scenarios that must catch a run in flight — a cancel landing
    /// mid-stream needs the stream to still be pending when the
    /// interrupt arrives.
    pub fn sse_delayed(bodies: Vec<String>, delay: std::time::Duration) -> Self {
        Self::start(
            bodies
                .into_iter()
                .map(|body| CannedResponse {
                    status: 200,
                    content_type: "text/event-stream".to_string(),
                    body,
                    delay,
                })
                .collect(),
            false,
        )
    }

    /// Start an SSE server that takes each turn's request and then holds
    /// its answer until [`Latch::release`].
    ///
    /// For scenarios that must act between the provider's taking a request
    /// and its answering: the pin waits for the take with
    /// [`Latch::wait_taken`], does its work against a run in flight, and
    /// lets the answer go when it wills — no sleep guesses the moment, and
    /// the hold is as long as the pin needs. [`Latch::release`] lets one
    /// held answer go and [`Latch::open`] opens the latch for good, so every
    /// answer after is immediate. A session-title request is answered at
    /// once, as every server here answers it.
    pub fn sse_latched(bodies: Vec<String>, latch: Latch) -> Self {
        let latch = Arc::new(latch);
        Self::start_split_held(
            bodies
                .into_iter()
                .map(|body| CannedResponse {
                    status: 200,
                    content_type: "text/event-stream".to_string(),
                    body,
                    delay: std::time::Duration::ZERO,
                })
                .collect(),
            false,
            None,
            String::new(),
            Some(latch),
        )
    }

    /// Start an SSE server where every scripted body carries its own
    /// pre-answer hold.
    ///
    /// For scenarios that mix pacing: early turns answer instantly
    /// while one later turn is held long enough for a signal — a
    /// kill or a cancel — to land before the response arrives. The
    /// uniform-delay twin cannot express that; its hold applies to
    /// every answer alike.
    pub fn sse_scheduled(bodies: Vec<(String, std::time::Duration)>) -> Self {
        Self::start(
            bodies
                .into_iter()
                .map(|(body, delay)| CannedResponse {
                    status: 200,
                    content_type: "text/event-stream".to_string(),
                    body,
                    delay,
                })
                .collect(),
            false,
        )
    }

    /// Start a server that answers every connection with one plain
    /// document, forever.
    ///
    /// For fixtures a tool fetches (a web page) rather than the
    /// provider stream itself; the unbounded repetition distinguishes
    /// it from the scripted SSE server, which runs dry on purpose.
    pub fn plain(content_type: &str, body: &str) -> Self {
        Self::start(
            vec![CannedResponse {
                status: 200,
                content_type: content_type.to_string(),
                body: body.to_string(),
                delay: std::time::Duration::ZERO,
            }],
            true,
        )
    }

    /// Start a server whose every provider-turn answer is `status` with one
    /// fixed body.
    ///
    /// For a provider failure with a body to read: a provider's own error
    /// status and its JSON, answered to every turn and non-stream request —
    /// a session-title request is still answered from the canned title, as
    /// every server here answers it — so a scenario reads what the client
    /// made of the error.
    pub fn failing(status: u16, content_type: &str, body: &str) -> Self {
        Self::start(
            vec![CannedResponse {
                status,
                content_type: content_type.to_string(),
                body: body.to_string(),
                delay: std::time::Duration::ZERO,
            }],
            true,
        )
    }

    /// The reason phrase a canned status answers with.
    ///
    /// `OK` for the success every scripted turn answers, the server's own
    /// phrase for the four failures a scenario names, and a bare word for any
    /// other; a client reads the code.
    fn reason_phrase(status: u16) -> &'static str {
        match status {
            200 => "OK",
            400 => "Bad Request",
            401 => "Unauthorized",
            429 => "Too Many Requests",
            500 => "Internal Server Error",
            _ => "Response",
        }
    }

    /// Start an SSE server whose non-stream requests are answered with
    /// one fixed JSON completion instead of the scripted queue.
    ///
    /// For strict-compactor scenarios: the conversation turns parse
    /// their SSE bodies from the queue while the summarizer's
    /// non-stream call lands a body it can actually parse — the queue
    /// is never spent on a compactor connection, so the script stays
    /// aligned with the turns it was written for.
    pub fn sse_with_nonstream(bodies: Vec<String>, nonstream: String) -> Self {
        Self::start_with_nonstream(
            bodies
                .into_iter()
                .map(|body| CannedResponse {
                    status: 200,
                    content_type: "text/event-stream".to_string(),
                    body,
                    delay: std::time::Duration::ZERO,
                })
                .collect(),
            CannedResponse {
                status: 200,
                content_type: "application/json".to_string(),
                body: nonstream,
                delay: std::time::Duration::ZERO,
            },
        )
    }

    /// Start a server that answers each provider turn with the body
    /// `choose` returns for that turn's request.
    ///
    /// For the scenario whose model must react to what rides a request —
    /// a reminder at its tail — rather than follow a fixed script. Every
    /// other request is served the way the scripted servers serve it:
    /// the naming call is answered off-script and withheld from the
    /// recorded turns.
    pub fn sse_conditional(choose: impl Fn(&str) -> String + Send + 'static) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("ephemeral bind");
        let port = listener.local_addr().expect("bound address").port();
        let requests = Arc::new(Mutex::new(Vec::new()));
        let recorded = Arc::clone(&requests);
        let namings = Arc::new(Mutex::new(Vec::new()));
        let recorded_namings = Arc::clone(&namings);
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else {
                    break;
                };
                let Some(request) = read_request(&mut stream) else {
                    continue;
                };
                if request.contains(dch_loop::NAME_SYSTEM_PROMPT) {
                    if let Ok(mut log) = recorded_namings.lock() {
                        log.push(request);
                    }
                    answer_naming(&mut stream);
                    continue;
                }
                if let Ok(mut log) = recorded.lock() {
                    log.push(request.clone());
                }
                let body = choose(&request);
                let head = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n\
                     Content-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                stream.write_all(head.as_bytes()).ok();
                stream.write_all(body.as_bytes()).ok();
            }
        });
        Self {
            port,
            requests,
            namings,
        }
    }

    /// An SSE server whose every scripted response carries the three
    /// rate-limit headers the provider's forensics read, so each response
    /// emits one forensics event with the figures sent here: limit 100,
    /// remaining 50, reset 7 — above the provider's low-water mark, so no
    /// warning event joins them. The no-canned-response 500 the server
    /// writes on its own carries none.
    pub fn sse_with_rate_limits(bodies: Vec<String>) -> Self {
        Self::start_split(
            bodies
                .into_iter()
                .map(|body| CannedResponse {
                    status: 200,
                    content_type: "text/event-stream".to_string(),
                    body,
                    delay: std::time::Duration::ZERO,
                })
                .collect(),
            false,
            None,
            "x-ratelimit-limit: 100\r\nx-ratelimit-remaining: 50\r\nx-ratelimit-reset: 7\r\n"
                .to_string(),
        )
    }

    fn start(responses: Vec<CannedResponse>, repeat_last: bool) -> Self {
        Self::start_split(responses, repeat_last, None, String::new())
    }

    fn start_with_nonstream(responses: Vec<CannedResponse>, nonstream: CannedResponse) -> Self {
        Self::start_split(responses, false, Some(nonstream), String::new())
    }

    fn start_split(
        responses: Vec<CannedResponse>,
        repeat_last: bool,
        nonstream: Option<CannedResponse>,
        head_extra: String,
    ) -> Self {
        Self::start_split_held(responses, repeat_last, nonstream, head_extra, None)
    }

    /// [`Self::start_split`] over a server that may hold its answers on a
    /// latch.
    fn start_split_held(
        responses: Vec<CannedResponse>,
        repeat_last: bool,
        nonstream: Option<CannedResponse>,
        head_extra: String,
        latch: Option<Arc<Latch>>,
    ) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("ephemeral bind");
        let port = listener.local_addr().expect("bound address").port();
        let requests = Arc::new(Mutex::new(Vec::new()));
        let recorded = Arc::clone(&requests);
        let namings = Arc::new(Mutex::new(Vec::new()));
        let recorded_namings = Arc::clone(&namings);
        std::thread::spawn(move || {
            let mut queue = std::collections::VecDeque::from(responses);
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else {
                    break;
                };
                let Some(request) = read_request(&mut stream) else {
                    continue;
                };
                let logged = request;
                let naming = logged.contains(dch_loop::NAME_SYSTEM_PROMPT);
                if naming && let Ok(mut log) = recorded_namings.lock() {
                    log.push(logged.clone());
                }
                if !naming && let Ok(mut log) = recorded.lock() {
                    log.push(logged.clone());
                }
                if naming {
                    let body = serde_json::json!({
                        "id": "title", "model": "test-model",
                        "choices": [{
                            "message": {
                                "role": "assistant",
                                "content": "Canned Session Title"
                            },
                            "finish_reason": "stop"
                        }]
                    })
                    .to_string();
                    let head = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n{extra}\
                         Content-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len(),
                        extra = head_extra
                    );
                    stream.write_all(head.as_bytes()).ok();
                    stream.write_all(body.as_bytes()).ok();
                    continue;
                }
                if logged.contains("\"stream\":false")
                    && let Some(response) = nonstream.as_ref()
                {
                    let head = format!(
                        "HTTP/1.1 {} {}\r\nContent-Type: {}\r\n{extra}Content-Length: {}\r\n\
                         Connection: close\r\n\r\n",
                        response.status,
                        Self::reason_phrase(response.status),
                        response.content_type,
                        response.body.len(),
                        extra = head_extra
                    );
                    if response.delay > std::time::Duration::ZERO {
                        std::thread::sleep(response.delay);
                    }
                    stream.write_all(head.as_bytes()).ok();
                    stream.write_all(response.body.as_bytes()).ok();
                    continue;
                }
                if let Some(latch) = &latch {
                    latch.hold();
                }
                let served = queue.front().map(|response| {
                    if response.delay > std::time::Duration::ZERO {
                        std::thread::sleep(response.delay);
                    }
                    let head = format!(
                        "HTTP/1.1 {} {}\r\nContent-Type: {}\r\n{extra}Content-Length: {}\r\n\
                         Connection: close\r\n\r\n",
                        response.status,
                        Self::reason_phrase(response.status),
                        response.content_type,
                        response.body.len(),
                        extra = head_extra
                    );
                    stream.write_all(head.as_bytes()).ok();
                    stream.write_all(response.body.as_bytes()).ok();
                });
                if served.is_none() {
                    stream
                        .write_all(
                            b"HTTP/1.1 500 No canned response\r\nContent-Length: 0\r\n\
                              Connection: close\r\n\r\n",
                        )
                        .ok();
                }
                if !repeat_last {
                    queue.pop_front();
                }
            }
        });
        Self {
            port,
            requests,
            namings,
        }
    }

    /// The port the canned endpoint listens on.
    ///
    /// The listener took an ephemeral port at start-up, so a scenario
    /// never chooses one; the value is what the sandbox's written
    /// config already points `[api]` at, kept public for the rare
    /// scenario that wants to address the endpoint itself.
    pub fn port(&self) -> u16 {
        self.port
    }

    /// The provider-turn request bodies received so far, in arrival
    /// order.
    ///
    /// A snapshot clone under the lock, so a scenario can read it
    /// while the server thread keeps accepting; session-title requests
    /// are answered off-script and withheld, so the order is the order
    /// the provider turns ran.
    pub fn requests(&self) -> Vec<String> {
        self.requests
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// The session-title request bodies received so far, in arrival order.
    ///
    /// The naming side-call's own record, so a scenario reads exactly what
    /// the title ask carried — the provider-turn list stays the turns.
    pub fn naming_requests(&self) -> Vec<String> {
        self.namings
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }
}

/// Read one HTTP request off the stream and return its body.
///
/// Headers are consumed line by line until the blank separator; the
/// `Content-Length` that follows names the body's bytes. A request the
/// test binary never finishes writing yields `None`: nothing is
/// recorded for it, and the connection is served from the script like
/// any other — the run-dry answer only once the script is spent.
fn read_request(stream: &mut TcpStream) -> Option<String> {
    let mut head = Vec::new();
    let mut byte = [0u8; 1];
    while !head.ends_with(b"\r\n\r\n") {
        stream.read_exact(&mut byte).ok()?;
        head.push(byte[0]);
    }
    let head = String::from_utf8_lossy(&head).to_string();
    let length = head
        .lines()
        .find_map(|line| {
            let (name, value) = line.split_once(':')?;
            name.eq_ignore_ascii_case("content-length")
                .then(|| value.trim().parse::<usize>().ok())?
        })
        .unwrap_or(0);
    let mut body = vec![0u8; length];
    stream.read_exact(&mut body).ok()?;
    Some(String::from_utf8_lossy(&body).to_string())
}

/// Answer a session's naming request the way every server here does.
///
/// The one-shot title call is answered off-script, as the scripted
/// servers answer it, so a server that chooses by content never hands
/// an event stream to a caller expecting JSON.
fn answer_naming(stream: &mut TcpStream) {
    let body = serde_json::json!({
        "id": "title", "model": "test-model",
        "choices": [{
            "message": {
                "role": "assistant",
                "content": "Canned Session Title"
            },
            "finish_reason": "stop"
        }]
    })
    .to_string();
    let head = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\
         Connection: close\r\n\r\n",
        body.len()
    );
    stream.write_all(head.as_bytes()).ok();
    stream.write_all(body.as_bytes()).ok();
}

/// Resolve the `dch` binary a scenario drives from an optional override.
///
/// Pure on purpose: scenarios run in parallel inside one test process,
/// so a test that mutated the environment to check the override would
/// bleed into concurrently spawning scenarios. `None` yields the
/// binary cargo built alongside the test — the debug-profile one under
/// `cargo test` — and `Some` yields exactly the given path, which is
/// how `make release-check` drives the acceptance suite against the
/// freshly built release binary. An override must be an absolute path:
/// a test's working directory is the package root, not the directory
/// the variable was set from.
pub fn resolve_binary(override_path: Option<std::ffi::OsString>) -> PathBuf {
    override_path.map_or_else(|| PathBuf::from(env!("CARGO_BIN_EXE_dch")), PathBuf::from)
}

/// The binary this process's spawners drive.
///
/// Reads the `DCH_BIN` override, if any, once per spawn and hands it
/// to [`resolve_binary`]; see that function for the contract.
pub fn dch_binary() -> PathBuf {
    resolve_binary(std::env::var_os("DCH_BIN"))
}

/// How long a spawn is asked again while the binary answers busy.
///
/// A writer's hold on a file is short by nature — a linker finishing its
/// output, a runner's own tooling touching a file just written — and five
/// seconds is far past any of them, while costing a spawn that is truly
/// stuck one more wait than it had.
const SPAWN_BUSY_BUDGET: std::time::Duration = std::time::Duration::from_secs(5);

/// The pause between two attempts of a spawn the binary answered busy.
///
/// Short by the same reasoning as the budget: a writer's hold is a
/// moment, and ten milliseconds asks again well within it without burning
/// the runner while the hold lasts.
const SPAWN_BUSY_RETRY: std::time::Duration = std::time::Duration::from_millis(10);

/// Ask for the child while the kernel answers "Text file busy", until `deadline`.
///
/// [`std::io::ErrorKind::ExecutableFileBusy`] is the kernel's refusal of an
/// `exec` on a file a writer holds open. A stand-in a test writes and execs
/// at once meets it on a shared runner, where the writer is not the test's
/// own; the answer is transient by construction, so the spawn is asked again
/// every 10 ms until the answer changes or the deadline passes. `on_busy`
/// hears of each busy answer as it comes — the ear a pin holds its writer on
/// until the spawner's own first refusal — and the deadline is one absolute
/// moment, [`spawn_deadline`]'s, so no clock restarts when the retries begin:
/// one attempt is made whatever it says, and the deadline is looked at again
/// after every pause, a pause that ends at it answering the busy error it
/// slept on rather than asking once more past it. Any other error is the
/// spawn's own, returned as it is.
///
/// # Errors
///
/// The spawn's own error: `ExecutableFileBusy` once the deadline has passed,
/// as the last attempt met it.
pub(crate) fn spawn_retrying_while_busy(
    mut spawn: impl FnMut() -> std::io::Result<std::process::Child>,
    deadline: std::time::Instant,
    mut on_busy: impl FnMut(),
) -> std::io::Result<std::process::Child> {
    loop {
        match spawn() {
            Err(error) if error.kind() == std::io::ErrorKind::ExecutableFileBusy => {
                on_busy();
                let left = deadline.saturating_duration_since(std::time::Instant::now());
                if left.is_zero() {
                    return Err(error);
                }
                std::thread::sleep(SPAWN_BUSY_RETRY.min(left));
                if deadline
                    .saturating_duration_since(std::time::Instant::now())
                    .is_zero()
                {
                    return Err(error);
                }
            }
            outcome => return outcome,
        }
    }
}

/// Spawn `command`, asked again while the binary answers busy, until `deadline`.
///
/// The spawner's own use of the retry: the attempt is the command's spawn,
/// and each busy answer reaches `on_busy` before the next attempt.
/// `dch_env_within` is the caller — [`spawn_deadline`] over the run's own,
/// and the pin's hook when one stands.
///
/// # Errors
///
/// The spawn's own error: `ExecutableFileBusy` once the deadline has passed.
fn spawn_asking_again_while_busy(
    command: &mut std::process::Command,
    deadline: std::time::Instant,
    on_busy: impl FnMut(),
) -> std::io::Result<std::process::Child> {
    spawn_retrying_while_busy(|| command.spawn(), deadline, on_busy)
}

/// What the wait asks of the child and of the clock, as a pin can script both.
///
/// The production wait stands a [`std::process::Child`] here; a pin stands a
/// script of looks, each with the clock's reading the look returns at, so a
/// look can be made to begin before a deadline and answer after it.
pub(crate) trait Watched {
    /// Look the child over once: its exit, `None` while it runs.
    ///
    /// A look is not instant, and an exit observed past the deadline is not
    /// an exit in time: the wait reads the clock once the look has
    /// answered, never before it.
    ///
    /// # Errors
    ///
    /// The look's own error.
    fn look(&mut self) -> std::io::Result<Option<std::process::ExitStatus>>;

    /// The clock's reading now.
    fn now(&self) -> std::time::Instant;

    /// Sleep for `pause`, never past the deadline as the wait has bounded it.
    fn sleep(&mut self, pause: std::time::Duration);

    /// Kill the child.
    fn kill(&mut self);

    /// Reap the child, waiting for the kill to take.
    fn reap(&mut self);
}

impl Watched for std::process::Child {
    fn look(&mut self) -> std::io::Result<Option<std::process::ExitStatus>> {
        self.try_wait()
    }

    fn now(&self) -> std::time::Instant {
        std::time::Instant::now()
    }

    fn sleep(&mut self, pause: std::time::Duration) {
        std::thread::sleep(pause);
    }

    fn kill(&mut self) {
        let _killed = self.kill();
    }

    fn reap(&mut self) {
        let _reaped = self.wait();
    }
}

/// Wait for the child to exit, no later than `deadline`, asking `watched` for the child and the clock.
///
/// The body of [`wait_within`] over anything that can be looked over: one
/// look at a time, the clock read once each look has answered, and judged
/// by that moment. An exit observed before the deadline is the answer; one
/// first observed at or past it answers `TimedOut`, the child reaped by the
/// look rather than killed, since an exit observed past the bound is not an
/// exit in time — a deadline-sensitive scenario must not pass on a run that
/// went past its bound between two polls. A child still running is slept
/// on, the pause never crossing the deadline, and once the deadline has
/// come it is killed and then reaped, and the wait answers `TimedOut`.
///
/// # Errors
///
/// [`std::io::ErrorKind::TimedOut`] when the child outlived the deadline,
/// killed and reaped, or when its exit was first seen past it, reaped; the
/// look's own error otherwise.
pub(crate) fn wait_out(
    watched: &mut impl Watched,
    deadline: std::time::Instant,
) -> std::io::Result<std::process::ExitStatus> {
    loop {
        let seen = watched.look()?;
        let observed = watched.now();
        match seen {
            Some(status) if observed < deadline => return Ok(status),
            Some(_) => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    "the child's exit was first seen past the run's deadline",
                ));
            }
            None => {
                let left = deadline.saturating_duration_since(observed);
                if left.is_zero() {
                    watched.kill();
                    watched.reap();
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::TimedOut,
                        "the child outlived the run's deadline",
                    ));
                }
                watched.sleep(std::time::Duration::from_millis(20).min(left));
            }
        }
    }
}

/// Wait for the child to exit, no later than `deadline`.
///
/// The run's own bound, spent from before its spawn: the wait polls every
/// 20 ms while time is left, the pause never crossing the deadline, and a
/// child still running at the deadline is killed and reaped, its output so
/// far kept — a scenario whose exit hangs on a destination it cannot see
/// would otherwise wait for the fixture's own patience, and its bound never
/// be judged. An exit the wait first sees at or past the deadline is not in
/// time either — the clock read once the look has answered, so the moment
/// the exit is observed is the moment judged — and it answers the same
/// `TimedOut`, the child reaped by the look rather than killed, since a
/// deadline-sensitive scenario must not pass on a run that went past its
/// bound between two polls. The deadline is one
/// absolute moment for the whole run, so a spawn that spent part of the
/// bound leaves the wait only the rest. The rule itself is
/// [`wait_out`]'s, over anything that can be looked over.
///
/// # Errors
///
/// [`std::io::ErrorKind::TimedOut`] when the child outlived the deadline,
/// killed and reaped, or when its exit was first seen past it, reaped; the
/// wait's own error otherwise.
pub(crate) fn wait_within(
    mut child: std::process::Child,
    deadline: std::time::Instant,
) -> std::io::Result<std::process::ExitStatus> {
    wait_out(&mut child, deadline)
}

/// The wait for the child and the reading of its captures, over anything that can be looked over.
///
/// The body of [`Sandbox::dch_env_within`] past the spawn, so a pin can
/// hand it a watch it scripts over capture files it filled: a timeout then
/// carries output whose bytes are known with no clock and no child — the
/// wait's rule is [`wait_out`]'s, the error's shape [`timeout_error`]'s,
/// and the two are read together here as the harness makes them. On the
/// run's own deadline the child is killed and reaped by the look; a
/// successful wait reads its captures whole.
///
/// # Errors
///
/// [`std::io::ErrorKind::TimedOut`] with the captures' excerpts, as
/// [`timeout_error`] makes it; the captures' metadata or read.
pub(crate) fn run_within(
    watched: &mut impl Watched,
    deadline: std::time::Instant,
    out_file: &tempfile::NamedTempFile,
    err_file: &tempfile::NamedTempFile,
) -> std::io::Result<Output> {
    let status = match wait_out(watched, deadline) {
        Ok(status) => status,
        Err(error) if error.kind() == std::io::ErrorKind::TimedOut => {
            return Err(timeout_error(&error, out_file, err_file));
        }
        Err(error) => return Err(error),
    };
    let stdout = read_so_far(out_file, None)?;
    let stderr = read_so_far(err_file, None)?;
    Ok(Output {
        status,
        stdout,
        stderr,
    })
}

/// How much of each capture a timeout's error carries.
///
/// A scenario that timed out reads its error to learn why; the capture
/// behind it can be megabytes, and the first lines of a stream are where a
/// stand-in or the binary says what it was doing. Eight kilobytes — a
/// screenful or two of an ordinary log — is read into the error's words.
const CAPTURE_IN_ERROR: usize = 8 * 1024;

/// What a capture's file holds so far, read to the length it had and no further than `cap`.
///
/// The length is taken before the read, so a descendant still writing to
/// the file appends behind what is read and nothing of it is waited for. A
/// `cap` bounds the read itself — the first bytes of the file, one more
/// than an error's excerpt will keep, so the excerpt can say it was cut —
/// since a child that wrote megabytes before its deadline is not to be
/// read whole on the way to a timeout; `None` reads all of it, the
/// successful run's snapshot.
///
/// # Errors
///
/// The file's metadata, or its read.
pub(crate) fn read_so_far(
    capture: &tempfile::NamedTempFile,
    cap: Option<u64>,
) -> std::io::Result<Vec<u8>> {
    use std::io::Read as _;
    let len = capture.as_file().metadata()?.len();
    let mut bytes = Vec::new();
    std::fs::File::open(capture.path())?
        .take(cap.unwrap_or(u64::MAX).min(len))
        .read_to_end(&mut bytes)?;
    Ok(bytes)
}

/// The timeout's error: the wait's own, carrying what the child wrote to each stream before it ran out.
///
/// The one place a timeout's error is made, over the two capture files, so
/// a pin can read its shape without a clock: each stream's first
/// [`CAPTURE_IN_ERROR`] bytes as [`snippet`] spells them, or why they could
/// not be read. The kind stays [`std::io::ErrorKind::TimedOut`], so a
/// caller still tells it from a spawn error. No more than an excerpt's
/// worth and one byte is read of either file, whatever the child wrote.
pub(crate) fn timeout_error(
    cause: &std::io::Error,
    out_file: &tempfile::NamedTempFile,
    err_file: &tempfile::NamedTempFile,
) -> std::io::Error {
    let so_far = |capture: &tempfile::NamedTempFile| {
        read_so_far(
            capture,
            Some(u64::try_from(CAPTURE_IN_ERROR.saturating_add(1)).unwrap_or(u64::MAX)),
        )
        .map_or_else(|err| format!("<not read: {err}>"), |bytes| snippet(&bytes))
    };
    std::io::Error::new(
        std::io::ErrorKind::TimedOut,
        format!(
            "{cause}; the child's stdout so far: {}; its stderr so far: {}",
            so_far(out_file),
            so_far(err_file)
        ),
    )
}

/// The first [`CAPTURE_IN_ERROR`] bytes of a capture, as text for an error's words.
///
/// Bounded so the error stays readable whatever the child wrote; the text is
/// lossy, since a stand-in's bytes need not be Unicode, and an empty capture
/// says so rather than showing nothing.
fn snippet(bytes: &[u8]) -> String {
    if bytes.is_empty() {
        return "<nothing>".to_string();
    }
    let kept = bytes
        .iter()
        .copied()
        .take(CAPTURE_IN_ERROR)
        .collect::<Vec<u8>>();
    let mut text = String::from_utf8_lossy(&kept).into_owned();
    if bytes.len() > CAPTURE_IN_ERROR {
        text.push_str(" …");
    }
    text
}

/// The deadline a run's spawn asks again until: the run's own, or [`SPAWN_BUSY_BUDGET`] from now, whichever comes first.
///
/// One absolute moment, so the retries spend what the run has left rather
/// than a clock of their own. Taken after the command and its capture files
/// are set up, so the setup's own share of the run's bound is not spent
/// twice: a bound nearly spent leaves the spawn nearly nothing, and a child
/// is never started past the run's deadline — the caller answers that
/// itself before the spawner is reached ([`Sandbox::dch_env_within`]), since
/// the spawner's first attempt is unconditional.
pub(crate) fn spawn_deadline(run_deadline: std::time::Instant) -> std::time::Instant {
    let budget = std::time::Instant::now()
        .checked_add(SPAWN_BUSY_BUDGET)
        .unwrap_or(run_deadline);
    run_deadline.min(budget)
}

/// An isolated environment for one acceptance scenario.
///
/// Owns the canned provider endpoint, a throwaway HOME (so session
/// storage and any config-derived state land nowhere real), and a
/// workdir the spawned binary runs in — tools read and write there, so
/// their effects are the assertions. The config file written at
/// construction points `[api]` at the canned endpoint; every spawner
/// passes it, so the binary never reads a user config.
pub struct Sandbox {
    /// The scripted provider endpoint this scenario runs against.
    ///
    /// Owned so the accept thread outlives every spawned binary — a
    /// two-run scenario (save, then resume) drains the same script.
    server: CannedServer,

    /// The throwaway HOME the binary runs with.
    ///
    /// Doubles as `XDG_CONFIG_HOME`; session storage lands under
    /// `.dch/sessions` here, where a test can read it and nothing real
    /// is touched.
    home: tempfile::TempDir,

    /// A stand-in for the binary, when a scenario drives the spawner
    /// itself rather than dch.
    ///
    /// `None` for every ordinary scenario: the spawners run the dch this
    /// build produced, or the `DCH_BIN` override. A pin about the spawner's
    /// own conduct — how it waits, what it captures — sets a script here.
    binary: Option<PathBuf>,

    /// The directory the binary and its tools operate in.
    ///
    /// Spawned as the child's working directory, so relative tool paths
    /// and the filesystem effects a scenario asserts on all land here.
    workdir: tempfile::TempDir,

    /// The config file pointing `[api]` at the canned endpoint.
    ///
    /// Written at construction and passed as `--config` by every
    /// spawner, so no scenario ever reads a user config.
    config_path: PathBuf,

    /// A pin's ear on the spawner's own busy answers, when it needs one.
    ///
    /// `None` for every ordinary scenario. Set by `observe_spawn_busy` and
    /// heard by `dch_env_within` as each `ExecutableFileBusy` comes: a pin
    /// holds the writer it put on the stand-in until the spawner itself has
    /// been refused once, so the retry is the only way its run starts.
    spawn_busy: Option<Box<dyn Fn() + Send + Sync>>,
}

impl Sandbox {
    /// Build the sandbox around a scripted provider stream.
    ///
    /// Each body becomes one `text/event-stream` response the canned
    /// server hands out connection by connection, in the order given
    /// — the shape every provider-turn scenario stands on: the bodies
    /// are the model's turns, and the run ends when the script runs
    /// dry.
    pub fn sse(bodies: Vec<String>) -> Self {
        Self::with_server(CannedServer::sse(bodies))
    }

    /// Build the sandbox around an already-started server.
    ///
    /// The constructor every builder funnels through: it allocates
    /// the isolated home and workdir, then writes the config file
    /// that points `[api]` at the given endpoint, so every spawn from
    /// this sandbox talks to the script and nothing else.
    pub fn with_server(server: CannedServer) -> Self {
        let home = tempfile::tempdir().expect("home tempdir");
        let workdir = tempfile::tempdir().expect("workdir tempdir");
        let config_path = home.path().join("config.toml");
        std::fs::write(
            &config_path,
            format!(
                "[api]\napi_type = \"openai\"\nbase_url = \"http://127.0.0.1:{}\"\
                 \napi_key = \"dummy\"\nmodel = \"test-model\"\nrequest_timeout_secs = 30\n\
                 context_window = 200000\n",
                server.port()
            ),
        )
        .expect("config written");
        Self {
            server,
            binary: None,
            home,
            workdir,
            config_path,
            spawn_busy: None,
        }
    }

    /// Run `binary` in place of dch for every spawn from this sandbox.
    ///
    /// For a pin on the spawner's own conduct; the stand-in receives the
    /// arguments and the environment dch would.
    pub fn with_binary(mut self, binary: impl Into<PathBuf>) -> Self {
        self.binary = Some(binary.into());
        self
    }

    /// Hear each busy answer the spawner meets while it asks for the binary again.
    ///
    /// For a pin on the spawner's own retry: `hook` is called as each
    /// `ExecutableFileBusy` comes, before the next attempt, so a pin can
    /// release the writer it holds only then — a release on a timer could
    /// land before the spawner's first attempt, and a spawner that never
    /// asked again would pass every assertion.
    pub fn observe_spawn_busy(mut self, hook: impl Fn() + Send + Sync + 'static) -> Self {
        self.spawn_busy = Some(Box::new(hook));
        self
    }

    /// The workdir the spawned binary and its tools operate in.
    ///
    /// The same tempdir every spawner passes as the child's current
    /// directory: relative paths a scenario writes before the run and
    /// the filesystem effects it asserts on after both resolve here.
    pub fn workdir(&self) -> &Path {
        self.workdir.path()
    }

    /// The sessions directory under the isolated HOME.
    ///
    /// The path the spawned binary saves sessions into —
    /// `.dch/sessions` under the sandbox's home — so a scenario finds
    /// its save files without hard-coding the layout the binary
    /// settles on.
    pub fn sessions_dir(&self) -> PathBuf {
        self.home.path().join(".dch").join("sessions")
    }

    /// The sandbox's home, where the binary makes `.dch`.
    pub fn home(&self) -> PathBuf {
        self.home.path().to_path_buf()
    }

    /// The telemetry root under the home, when a run made one.
    pub fn telemetry_dir(&self) -> PathBuf {
        self.home.path().join(".dch").join("telemetry")
    }

    /// The recorded provider request bodies so far.
    ///
    /// The sandbox's window onto [`CannedServer::requests`]: what the
    /// binary sent the scripted model, in arrival order, for
    /// scenarios that assert on the wire rather than the screen.
    pub fn requests(&self) -> Vec<String> {
        self.server.requests()
    }

    /// The recorded session-title request bodies so far.
    ///
    /// The sandbox's window onto [`CannedServer::naming_requests`]: what
    /// the binary's naming side-call asked, in arrival order — the turns
    /// `requests` lists never include it.
    pub fn naming_requests(&self) -> Vec<String> {
        self.server.naming_requests()
    }

    /// Append `extra` to the sandbox's config file.
    ///
    /// Scenarios that need runner-side knobs — a compactor selection,
    /// a small context window — write them here after construction,
    /// as more `[section]` TOML the binary reads alongside the
    /// endpoint wiring already present.
    pub fn extend_config(&self, extra: &str) {
        use std::io::Write as _;
        let mut file = std::fs::OpenOptions::new()
            .append(true)
            .open(&self.config_path)
            .expect("config opens for append");
        file.write_all(extra.as_bytes()).expect("config extended");
    }

    /// Build a sandbox around a delayed scripted stream with extra
    /// `[api]` and `[runner]` lines.
    ///
    /// The delayed twin of [`sse_configured`](Self::sse_configured):
    /// the server sleeps `delay` before every answer, so a scenario
    /// can catch the interface mid-flight — a compaction pass holding
    /// its notice row — on the server's own clock instead of racing
    /// the binary's timing. As with the plain twin, no window is
    /// declared here: `api_extra` carries one.
    pub fn sse_delayed_configured(
        bodies: Vec<String>,
        delay: std::time::Duration,
        api_extra: &str,
        runner_extra: &str,
    ) -> Self {
        let server = CannedServer::sse_delayed(bodies, delay);
        let home = tempfile::tempdir().expect("home tempdir");
        let workdir = tempfile::tempdir().expect("workdir tempdir");
        let config_path = home.path().join("config.toml");
        std::fs::write(
            &config_path,
            format!(
                "[api]\napi_type = \"openai\"\nbase_url = \"http://127.0.0.1:{}\"\
                 \napi_key = \"dummy\"\nmodel = \"test-model\"\nrequest_timeout_secs = 30\n\
                 {api_extra}\n[runner]\n{runner_extra}\n",
                server.port()
            ),
        )
        .expect("config written");
        Self {
            server,
            binary: None,
            home,
            workdir,
            config_path,
            spawn_busy: None,
        }
    }

    /// Build a delayed sandbox whose non-stream requests land one
    /// fixed JSON completion.
    ///
    /// The strict-compactor twin of
    /// [`sse_delayed_configured`](Self::sse_delayed_configured): the
    /// hold applies to the summarizer's call too, so a compaction pass
    /// spans the delay and the live lane paints while it runs.
    pub fn sse_delayed_nonstream_configured(
        bodies: Vec<String>,
        delay: std::time::Duration,
        nonstream: String,
        api_extra: &str,
        runner_extra: &str,
    ) -> Self {
        let server = CannedServer::start_with_nonstream(
            bodies
                .into_iter()
                .map(|body| CannedResponse {
                    status: 200,
                    content_type: "text/event-stream".to_string(),
                    body,
                    delay,
                })
                .collect(),
            CannedResponse {
                status: 200,
                content_type: "application/json".to_string(),
                body: nonstream,
                delay,
            },
        );
        Self::configured(server, api_extra, runner_extra)
    }

    /// A sandbox over a server that decides per request, under extra `[api]` and
    /// `[runner]` lines — a small context window or a chosen compactor, for the
    /// pins that need a run to compact mid-flight.
    pub fn with_server_configured(
        server: CannedServer,
        api_extra: &str,
        runner_extra: &str,
    ) -> Self {
        Self::configured(server, api_extra, runner_extra)
    }

    /// Build a sandbox whose config carries extra `[api]` and
    /// `[runner]` lines.
    ///
    /// The sandbox's own `[api]` table ends with `api_extra` and a
    /// `[runner]` table follows with `runner_extra`, so a scenario
    /// tunes knobs TOML refuses to define twice — the context window,
    /// the compactor selection — without reopening a table. Unlike
    /// the plain sandbox, no window is declared here: `api_extra`
    /// carries one, keeping the spawned binary from probing the
    /// scripted endpoint and shifting its responses.
    pub fn sse_configured(bodies: Vec<String>, api_extra: &str, runner_extra: &str) -> Self {
        Self::configured(CannedServer::sse(bodies), api_extra, runner_extra)
    }

    /// The scheduled twin of [`sse_configured`](Self::sse_configured).
    ///
    /// Every body carries its own pre-answer hold, so a scenario can
    /// pace its early turns instantly while one later turn is held
    /// for a signal to land — against the same tuned config knobs the
    /// plain twin takes.
    pub fn sse_scheduled_configured(
        bodies: Vec<(String, std::time::Duration)>,
        api_extra: &str,
        runner_extra: &str,
    ) -> Self {
        Self::configured(CannedServer::sse_scheduled(bodies), api_extra, runner_extra)
    }

    /// The scheduled twin of
    /// [`sse_delayed_nonstream_configured`](Self::sse_delayed_nonstream_configured).
    ///
    /// Every scripted SSE body keeps its own hold while the
    /// summarizer's non-stream call lands the fixed JSON completion
    /// instantly — a compaction the resume assertions need to have
    /// already finished.
    pub fn sse_scheduled_nonstream_configured(
        bodies: Vec<(String, std::time::Duration)>,
        nonstream: String,
        api_extra: &str,
        runner_extra: &str,
    ) -> Self {
        let server = CannedServer::start_with_nonstream(
            bodies
                .into_iter()
                .map(|(body, delay)| CannedResponse {
                    status: 200,
                    content_type: "text/event-stream".to_string(),
                    body,
                    delay,
                })
                .collect(),
            CannedResponse {
                status: 200,
                content_type: "application/json".to_string(),
                body: nonstream,
                delay: std::time::Duration::ZERO,
            },
        );
        Self::configured(server, api_extra, runner_extra)
    }

    /// Assemble the sandbox around a started server and tuned config
    /// tables.
    ///
    /// The shared body of the configured constructors: the endpoint
    /// arrives already started, the config file is written with the
    /// caller's extra lines, and no default window is declared.
    fn configured(server: CannedServer, api_extra: &str, runner_extra: &str) -> Self {
        let home = tempfile::tempdir().expect("home tempdir");
        let workdir = tempfile::tempdir().expect("workdir tempdir");
        let config_path = home.path().join("config.toml");
        std::fs::write(
            &config_path,
            format!(
                "[api]\napi_type = \"openai\"\nbase_url = \"http://127.0.0.1:{}\"\
                 \napi_key = \"dummy\"\nmodel = \"test-model\"\nrequest_timeout_secs = 30\n\
                 {api_extra}\n[runner]\n{runner_extra}\n",
                server.port()
            ),
        )
        .expect("config written");
        Self {
            server,
            binary: None,
            home,
            workdir,
            config_path,
            spawn_busy: None,
        }
    }

    /// Run the real binary to completion with `args` and no stdin.
    ///
    /// The workhorse of the automated scenarios: the child runs with
    /// the sandbox's isolated HOME and workdir, its config pointing at
    /// the scripted endpoint, and stdout/stderr captured for the
    /// caller's assertions.
    pub fn dch(&self, args: &[&str]) -> Output {
        self.dch_args(args, None)
    }

    /// Run the real binary to completion with `args` and a piped stdin.
    ///
    /// Selects the same headless dispatch a shell pipe would, for
    /// scenarios that exercise the stdin path rather than the task
    /// argument.
    pub fn dch_stdin(&self, args: &[&str], piped: &str) -> Output {
        self.dch_args(args, Some(piped))
    }

    /// Run the real binary with `extra` in the child's environment.
    ///
    /// The route for a variable a scenario needs the *binary* to see —
    /// `RUST_LOG` for the logging pins. Setting it on this process
    /// instead is not an option the harness supports: the write races
    /// every sibling test's reads of the same environment — `DCH_BIN` at
    /// each spawn through [`dch_binary`], `TMPDIR` inside the
    /// `tempfile::tempdir()` calls that build each sandbox — and these
    /// tests run on many threads with no lock to hold across them. A
    /// variable passed here reaches only the child this call starts.
    pub fn dch_env(&self, args: &[&str], extra: &[(&str, &str)]) -> Output {
        self.dch_args_env(args, None, extra)
    }

    fn dch_args(&self, args: &[&str], stdin: Option<&str>) -> Output {
        self.dch_args_env(args, stdin, &[])
    }

    /// The run, waiting no longer than `bound`.
    ///
    /// A child that outlives the bound is killed and reaped, its output so
    /// far kept, and the wait answers `TimedOut`: a scenario whose exit
    /// hangs on a destination it cannot see would otherwise wait for the
    /// fixture's own patience, and its bound never be judged. The bound is
    /// spent from before the spawn: a binary that answers busy while a
    /// writer holds it is asked again for at most the bound's remainder
    /// (and never past the spawner's own budget), the spawn's error is
    /// returned as it is, and the wait gets only what is left. A bound the
    /// setup has already spent starts no child at all — the spawner's first
    /// attempt is unconditional, and a stand-in's work is not undone by the
    /// timeout that follows it — and answers `TimedOut` there.
    ///
    /// # Errors
    ///
    /// The spawn's own error; [`std::io::ErrorKind::TimedOut`] when the
    /// child outlived the bound, killed and reaped, or when the bound was
    /// spent before any child could start — the error's words carrying what
    /// the child wrote to its stdout and stderr so far, a bounded snapshot
    /// of each, since the capture's files go with the call; the wait's own
    /// error otherwise.
    pub fn dch_env_within(
        &self,
        args: &[&str],
        extra: &[(&str, &str)],
        bound: std::time::Duration,
    ) -> std::io::Result<Output> {
        let started = std::time::Instant::now();
        let deadline = started
            .checked_add(bound)
            .unwrap_or_else(std::time::Instant::now);
        let mut command = self.command(args, false, extra);
        let out_file = tempfile::NamedTempFile::new().expect("a capture file");
        let err_file = tempfile::NamedTempFile::new().expect("a capture file");
        command.stdout(std::process::Stdio::from(
            out_file.as_file().try_clone().expect("cloned"),
        ));
        command.stderr(std::process::Stdio::from(
            err_file.as_file().try_clone().expect("cloned"),
        ));
        command.stdin(std::process::Stdio::null());
        if std::time::Instant::now() >= deadline {
            return Err(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "the run's bound was spent before the child could be started",
            ));
        }
        let on_busy = self.spawn_busy.as_deref();
        let spawn_by = spawn_deadline(deadline);
        let mut child = spawn_asking_again_while_busy(&mut command, spawn_by, || {
            if let Some(hook) = on_busy {
                hook();
            }
        })?;
        run_within(&mut child, deadline, &out_file, &err_file)
    }

    fn dch_args_env(&self, args: &[&str], stdin: Option<&str>, extra: &[(&str, &str)]) -> Output {
        let mut command = self.command(args, stdin.is_some(), extra);
        let mut child = command.spawn().expect("dch spawns");
        if let Some(text) = stdin {
            let mut pipe = child.stdin.take().expect("stdin pipe");
            pipe.write_all(text.as_bytes()).expect("stdin written");
        }
        child.wait_with_output().expect("dch runs to completion")
    }

    /// The child's command, as every run of the sandbox starts it.
    ///
    /// The binary over `args`, this sandbox's config, home and directory,
    /// its output piped, `RUST_LOG` unset and `extra` in its environment.
    fn command(
        &self,
        args: &[&str],
        piped_stdin: bool,
        extra: &[(&str, &str)],
    ) -> std::process::Command {
        use std::process::Command;
        let mut command = Command::new(self.binary.clone().unwrap_or_else(dch_binary));
        command
            .args(args)
            .arg("--config")
            .arg(&self.config_path)
            .current_dir(self.workdir.path())
            .env("HOME", self.home.path())
            .env("XDG_CONFIG_HOME", self.home.path())
            .stdin(if piped_stdin {
                Stdio::piped()
            } else {
                Stdio::null()
            })
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        command.env_remove("RUST_LOG");
        for (key, value) in extra {
            command.env(key, value);
        }
        command
    }

    /// Run the real binary with arguments that need not be Unicode.
    ///
    /// A path with a byte UTF-8 cannot name is a legal argument, and the
    /// `&str` routes cannot spell it; this one takes the words as the OS
    /// does, with the same config, home and directory as [`Self::dch`].
    pub fn dch_os(&self, args: &[std::ffi::OsString]) -> Output {
        use std::process::Command;
        let mut command = Command::new(self.binary.clone().unwrap_or_else(dch_binary));
        command
            .args(args)
            .arg("--config")
            .arg(&self.config_path)
            .current_dir(self.workdir.path())
            .env("HOME", self.home.path())
            .env("XDG_CONFIG_HOME", self.home.path())
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        command.env_remove("RUST_LOG");
        command.output().expect("dch runs to completion")
    }

    /// Run the real binary on a 100×40 pseudoterminal and hand back the
    /// session's reader, writer, and child.
    ///
    /// The TUI only starts when no task argument is given and stdin is a
    /// terminal — a PTY is both. Scenarios type into the composer, read
    /// what renders, and watch the child exit.
    pub fn dch_pty(&self, args: &[&str]) -> PtySession {
        self.dch_pty_in_env(args, &[])
    }

    /// Run the real binary on a pseudoterminal under an injected
    /// environment.
    ///
    /// The same seat [`Self::dch_pty`] builds, with the environment a
    /// scenario needs to stand the binary in: a multiplexer's
    /// spellings — `TMUX`, a `tmux-…` terminal type — for pins over
    /// the launch-time decisions the shell reads from its
    /// environment. The helper's own multiplexer spellings are
    /// removed first, so a scenario that injects none stands the
    /// binary in a direct terminal whatever shell the suite runs in;
    /// an entry whose key the base already carries overrides it, so a
    /// scenario naming `TERM` decides the terminal type the binary
    /// sees.
    ///
    /// One child at a time: the seat is the binary-wide [`PTY_LANE`],
    /// and the session holds it until it drops. A second `dch_pty_in_env`
    /// — or [`Self::dch_pty`] — while an earlier session still lives
    /// blocks that test until the first one drops; a test that stands
    /// two children in sequence drops or consumes the first session
    /// explicitly, rather than leaning on a binding's scope to do it.
    /// A panicking test releases the lane through the poison path, so
    /// one failure never blocks the suite.
    pub fn dch_pty_in_env(&self, args: &[&str], env: &[(&str, &str)]) -> PtySession {
        use portable_pty::CommandBuilder;
        use portable_pty::PtySize;
        let lane = PTY_LANE
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let pty = portable_pty::native_pty_system()
            .openpty(PtySize {
                rows: 40,
                cols: 100,
                ..PtySize::default()
            })
            .expect("pty opens");
        // Raw mode speaks the Unix termios: elsewhere the pair keeps its
        // platform's cooked defaults, and the scenarios that lean on
        // raw semantics are Unix-only themselves.
        #[cfg(unix)]
        raw_before_the_first_byte(pty.master.as_raw_fd());
        let mut command = CommandBuilder::new(dch_binary());
        command.args(args);
        command.arg("--config");
        command.arg(&self.config_path);
        command.cwd(self.workdir.path());
        command.env("HOME", self.home.path());
        command.env("XDG_CONFIG_HOME", self.home.path());
        command.env("TERM", "xterm-truecolor");
        for spelling in ["TMUX", "STY", "ZELLIJ"] {
            command.env_remove(spelling);
        }
        for (key, value) in env {
            command.env(key, value);
        }
        let child = pty
            .slave
            .spawn_command(command)
            .expect("dch spawns on the pty");
        let reader = pty.master.try_clone_reader().expect("pty reader clones");
        let writer = pty.master.take_writer().expect("pty writer taken");
        PtySession::new(lane, child, pty.master, reader, writer)
    }
}

/// Put a freshly opened pty pair into raw mode, before its child spawns.
///
/// A pty opens cooked: canonical input with echo. The binary switches
/// its terminal to raw once it has booted, and until then the pair
/// speaks a different language than any scenario assumes — input sits
/// in a line buffer nothing can read until a return lands, and every
/// byte typed is echoed back, a control byte as two visible
/// characters. An input flood in that window is the pathology in
/// miniature: megabytes of focus reports return as megabytes of caret
/// text, the reader drains them, every watcher rescans them, and on a
/// loaded runner the child starves behind its own echo before it can
/// reach the raw-mode entry that would have silenced it. Raw from the
/// first byte gives the pair the semantics every scenario already
/// waits for: each byte is readable the moment it lands — the premise
/// the never-asked scenarios stand on — and the stream carries only
/// what the child writes. The binary's own raw-mode entry then saves
/// and restores these settings as its own.
///
/// Unix-only: the termios calls and the master descriptor they take
/// exist only there, so the helper and its call compile away on other
/// hosts — every test target that declares `mod common;` still builds.
#[cfg(unix)]
fn raw_before_the_first_byte(fd: Option<std::os::unix::io::RawFd>) {
    let Some(fd) = fd else {
        return;
    };
    let mut termios: libc::termios = unsafe { std::mem::zeroed() };
    // SAFETY: `fd` is the live master of a pair this session owns and
    // outlives the call, and `termios` is a valid buffer of the size
    // the call fills.
    let reported = unsafe { libc::tcgetattr(fd, &raw mut termios) };
    assert_eq!(reported, 0, "the pty master reports its line settings");
    // SAFETY: the call only rewrites the buffer just filled.
    unsafe { libc::cfmakeraw(&raw mut termios) };
    // SAFETY: the call reads the buffer and programs the pair it came
    // from.
    let programmed = unsafe { libc::tcsetattr(fd, libc::TCSANOW, &raw const termios) };
    assert_eq!(programmed, 0, "the pty master takes raw mode");
}

/// A live pseudoterminal session with the binary on the other end.
///
/// A background thread drains the PTY into a shared buffer so waits
/// never block on reads; [`Self::expect`] polls that buffer for a
/// needle, [`Self::send`] writes keystrokes, [`Self::finish`] reaps
/// the child under a deadline, and the background writers — the input
/// flood, the query-answer watcher — take the master's side lane so a
/// blocked background write never holds the keystroke lock.
pub struct PtySession {
    /// The seat this session holds in the binary-wide PTY lane.
    ///
    /// Dropped when the session drops, releasing the lane for the
    /// next scenario — see [`PTY_LANE`] for why the sessions run one
    /// at a time.
    _lane: std::sync::MutexGuard<'static, ()>,

    /// The binary running on the pseudoterminal.
    ///
    /// Polled by [`Self::finish`](PtySession::finish) and its quit
    /// variant rather than blocking-waited, so a child that will not
    /// exit reports its screen under a deadline instead of hanging the
    /// harness.
    child: Box<dyn portable_pty::Child + Send>,

    /// The keystroke side of the terminal.
    ///
    /// Everything a scenario types — prompts, answers, the quit
    /// chord — goes through here as raw bytes, behind the lock that
    /// keeps one keystroke whole. The background writers owe this
    /// lock nothing: they write through the master's side lane, so a
    /// background write blocked on a full input buffer cannot stall
    /// the scenario's next keystroke.
    writer: Arc<Mutex<Box<dyn Write + Send>>>,

    /// The control side of the pseudoterminal.
    ///
    /// The descriptor the side lanes duplicate belongs to it, and it
    /// keeps the pty's control side open for the session's life — a
    /// lane may outlive the master through its own duplicate, but the
    /// session never closes the master a running lane duplicated from.
    master: Box<dyn portable_pty::MasterPty + Send>,

    /// Everything the terminal has rendered so far.
    ///
    /// Appended by the background reader thread; waits poll a snapshot
    /// of it rather than reading the stream themselves.
    screen: Arc<Mutex<String>>,
}

/// The binary-wide PTY lane: one scenario's child at a time.
///
/// The PTY scenarios drive the real binary, and the binary's own
/// contracts time-box their terminal handshakes — the background
/// exchange parks its event reader and waits a bounded beat for the
/// acknowledgement. A test runner that schedules several scenario
/// children at once splits the runner's cores across them, and a
/// child whose reader thread waits its whole acknowledgement budget
/// for CPU time skips the exchange it exists to perform: the scenario
/// then watches for bytes the starved child never wrote. Holding one
/// seat per session keeps each child's timings its own — the lane is
/// the harness's contract with the binary's time-boxed handshakes,
/// not a courtesy.
static PTY_LANE: std::sync::Mutex<()> = std::sync::Mutex::new(());

impl PtySession {
    /// Assemble the session and start draining the terminal.
    ///
    /// Takes the binary-wide PTY lane for the session's lifetime
    /// ([`PTY_LANE`]): the scenarios drive real children whose
    /// terminal-state exchanges time-box their handshakes, and a
    /// runner that schedules several children at once starves the
    /// very reader those handshakes wait on — the lane is what keeps
    /// each scenario's timings its own. The reader thread owns the
    /// PTY's read half for the session's whole life so the shared
    /// buffer keeps growing whatever the waits are doing; the child,
    /// master, and writer halves stay with the session for reaping,
    /// side lanes, and keystrokes.
    fn new(
        lane: std::sync::MutexGuard<'static, ()>,
        child: Box<dyn portable_pty::Child + Send>,
        master: Box<dyn portable_pty::MasterPty + Send>,
        reader: Box<dyn Read + Send>,
        writer: Box<dyn Write + Send>,
    ) -> Self {
        let screen = Arc::new(Mutex::new(String::new()));
        let sink = Arc::clone(&screen);
        std::thread::spawn(move || {
            let mut reader = reader;
            let mut chunk = [0u8; 4096];
            while let Ok(read) = reader.read(&mut chunk) {
                if read == 0 {
                    break;
                }
                if let Ok(mut buffer) = sink.lock()
                    && let Some(chunk) = chunk.get(..read)
                {
                    buffer.push_str(&String::from_utf8_lossy(chunk));
                }
            }
        });
        Self {
            _lane: lane,
            child,
            writer: Arc::new(Mutex::new(writer)),
            screen,
            master,
        }
    }

    /// Answer the binary's background query like a terminal that
    /// implements it, the moment the query leaves the pane.
    ///
    /// The startup exchange gives the reply a window of a few hundred
    /// milliseconds; a scenario that waited for the screen before
    /// replying would always miss it. This parks a watcher on the
    /// stream instead: when `OSC 11 ; ?` appears, the watcher writes
    /// the reply — `rgb` in the wire's own `rrrr/gggg/bbbb` spelling —
    /// from a second writer on the same pty, racing the query the way a
    /// real terminal does. One reply per query for `lifetime`, then the
    /// watcher stands down.
    pub fn answer_background_query(&self, rgb: &str, lifetime: std::time::Duration) {
        let screen = Arc::clone(&self.screen);
        let mut lane = self.side_write_lane();
        let reply = format!("\x1b]11;rgb:{rgb}\x1b\\").into_bytes();
        std::thread::spawn(move || {
            let deadline = std::time::Instant::now()
                .checked_add(lifetime)
                .expect("deadline computable");
            let mut answered = 0_usize;
            while std::time::Instant::now() < deadline {
                let seen = screen
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .matches("\x1b]11;?")
                    .count();
                if seen > answered {
                    if let Err(err) = lane.write_all(&reply) {
                        tracing::warn!(error = %err, "background reply could not be written");
                    } else if let Err(err) = lane.flush() {
                        tracing::warn!(error = %err, "background reply could not be flushed");
                    }
                    answered = seen;
                }
                std::thread::sleep(std::time::Duration::from_millis(2));
            }
        });
    }

    /// Wait until the rendered output contains `needle`.
    ///
    /// The match runs over the screen with escape sequences stripped
    /// and accepts the needle's words in order — a terminal renderer
    /// emits styled text as separate segments with cursor moves
    /// between them, so a contiguous phrase never appears verbatim on
    /// the wire. Returns a snapshot of everything rendered so far; a
    /// timeout panics with the snapshot so the failure reports what the
    /// screen actually showed.
    pub fn expect(&self, needle: &str, timeout: std::time::Duration) -> String {
        let deadline = std::time::Instant::now()
            .checked_add(timeout)
            .expect("deadline computable");
        loop {
            let snapshot = self.snapshot();
            if screen_contains(&strip_ansi(&snapshot), needle) {
                return snapshot;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "the pty never showed {needle:?}; screen so far:\n{snapshot}"
            );
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
    }

    /// Everything rendered on the terminal so far.
    ///
    /// A clone of the shared buffer the background reader thread
    /// appends to, taken under its lock, so the call never blocks on
    /// the terminal itself. The bytes are the raw stream — escapes
    /// included — so a pin over the wire's own shapes reads this;
    /// word-level expectations go through [`expect`](Self::expect),
    /// which strips the escapes and matches the words in order.
    pub fn snapshot(&self) -> String {
        self.screen
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// Write raw bytes to the terminal — keystrokes for the app.
    ///
    /// One `write_all` and a flush under the keystroke lock, so the
    /// bytes arrive as a burst the reader cannot split from a
    /// keystroke's own tail. A scenario typing a command and its
    /// return sends them as two calls, the way a keyboard delivers
    /// them, and the flood lane writes through its own side path — a
    /// flood blocked on a full input buffer can never stall this one.
    pub fn send(&mut self, bytes: &[u8]) {
        let mut writer = self
            .writer
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        writer.write_all(bytes).expect("keystrokes written");
        writer.flush().expect("keystrokes flushed");
    }

    /// Hold the keystroke lane for as long as the guard lives.
    ///
    /// A fixture for pins over the background writers' discipline:
    /// with the lane held nothing the scenario types can proceed, so
    /// a flood that still runs to its deadline proves it owes the
    /// lane nothing.
    pub fn keystroke_lane(&self) -> std::sync::MutexGuard<'_, Box<dyn Write + Send>> {
        self.writer
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// The write lane a background thread of this session writes
    /// through.
    ///
    /// The master's own descriptor wherever the platform names one,
    /// duplicated into the lane so the blocking a full input buffer
    /// imposes stalls the lane's thread alone; the keystroke lane
    /// itself where no descriptor exists, the only writer that
    /// platform offers. [`flood_input`](Self::flood_input) and the
    /// [`answer_background_query`](Self::answer_background_query)
    /// watcher both write here.
    fn side_write_lane(&self) -> SideLane {
        self.descriptor_lane()
            .unwrap_or_else(|| SideLane::Keystrokes(Arc::clone(&self.writer)))
    }

    /// The master's descriptor as an owned write lane, where the
    /// platform names one.
    ///
    /// `None` when the master exposes no raw descriptor, leaving the
    /// keystroke lane as the only write lane.
    #[cfg(unix)]
    fn descriptor_lane(&self) -> Option<SideLane> {
        let fd = self.master.as_raw_fd()?;
        // SAFETY: the descriptor belongs to `self.master` and is only
        // borrowed for the duplication — the wrapper never closes it,
        // and the lane that returns owns its own duplicate.
        let borrowed = std::mem::ManuallyDrop::new(unsafe {
            <std::fs::File as std::os::fd::FromRawFd>::from_raw_fd(fd)
        });
        borrowed.try_clone().ok().map(SideLane::Descriptor)
    }

    /// The descriptor lane's absence off unix, where the master
    /// names no raw descriptor.
    ///
    /// The side lane falls back to the keystroke writer there, the
    /// one write lane that platform carries.
    #[cfg(not(unix))]
    fn descriptor_lane(&self) -> Option<SideLane> {
        None
    }

    /// Type `bytes` at the session continuously for `duration`, from a
    /// thread of its own.
    ///
    /// The counterpart of a key held down: the stream never pauses
    /// long enough for a reader to catch the input empty, which is
    /// what a launch-time window that stands down on waiting input
    /// needs to be driven through — a paced trickle always leaves the
    /// gap one final drain can win. The writes pace themselves by the
    /// pty alone — `write_all` blocks while the child's input is full
    /// and resumes as it drains — so the stream outpaces the session
    /// by no more than the kernel's buffer; the deadline bounds the
    /// loop, not a blocked write, and the thread finishes only once
    /// its last write drains. The lane is the session's side lane,
    /// never the keystroke lock: a flood blocked on a full input
    /// buffer owes the scenario's next keystroke nothing. The bytes
    /// are the scenario's to choose — something the session consumes
    /// without editing the composer or asking for a frame — and the
    /// returned handle lets a scenario wait the flood out before its
    /// next keystroke, so a submit never races the backlog.
    pub fn flood_input(
        &self,
        bytes: &[u8],
        duration: std::time::Duration,
    ) -> std::thread::JoinHandle<()> {
        let mut lane = self.side_write_lane();
        let gesture = bytes.to_vec();
        std::thread::spawn(move || {
            let deadline = std::time::Instant::now()
                .checked_add(duration)
                .expect("deadline computable");
            while std::time::Instant::now() < deadline {
                if lane.write_all(&gesture).is_err() || lane.flush().is_err() {
                    return;
                }
                std::thread::sleep(FLOOD_PACE);
            }
        })
    }

    /// The child's process id, for tests that deliver signals.
    ///
    /// The signal scenarios aim their `kill` at the running session
    /// the way a user's terminal would, so they need the id while the
    /// child is live; it stays valid until the session's reaping
    /// takes the child back.
    pub fn pid(&self) -> u32 {
        self.child.process_id().expect("child reports its pid")
    }

    /// Wait for the child to exit on its own, pressing nothing.
    ///
    /// For an exit the test brought about itself — the forced one, whose
    /// presses it sent — where [`Self::quit_and_finish`]'s repeated Ctrl+C
    /// would be one press too many; the outcome is read, never forced.
    pub fn wait_exit(&mut self, timeout: std::time::Duration) -> portable_pty::ExitStatus {
        let deadline = std::time::Instant::now()
            .checked_add(timeout)
            .expect("deadline computable");
        loop {
            if let Some(status) = self.child.try_wait().expect("child is waitable") {
                return status;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "the child never exited on its own; screen so far:\n{}",
                self.snapshot()
            );
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
    }

    /// Reap without signaling: the exit status once the child is dead.
    ///
    /// The signal-delivery scenarios own the kill side and must observe
    /// the status the signal path produced, so unlike
    /// [`reap_within`](PtySession::reap_within) this never kills a
    /// lingering child.
    pub fn try_reap(&mut self) -> Option<portable_pty::ExitStatus> {
        self.child.try_wait().expect("child is waitable")
    }

    /// Reap the child before `timeout` runs out, killing it if it lingers.
    ///
    /// Returns the status the child produced, or [`None`] once the
    /// deadline passes — after killing the child, so a session that
    /// outlives its deadline never leaks a process. [`Self::finish`]
    /// turns the [`None`] into the failure it is, with the final screen
    /// in the panic message.
    pub fn reap_within(
        &mut self,
        timeout: std::time::Duration,
    ) -> Option<portable_pty::ExitStatus> {
        let deadline = std::time::Instant::now()
            .checked_add(timeout)
            .expect("deadline computable");
        loop {
            if let Some(status) = self.child.try_wait().expect("child is waitable") {
                return Some(status);
            }
            if std::time::Instant::now() >= deadline {
                // A kill racing the child's own exit loses; a follow-up
                // reap collects whichever status lands.
                if let Err(err) = self.child.kill() {
                    tracing::warn!(error = %err, "lingering pty child could not be killed");
                }
                return None;
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
    }

    /// Reap the child under `timeout`, killing it if it lingers.
    ///
    /// Returns the exit status the child actually produced; a session
    /// that outlives the deadline is killed first and the panic reports
    /// the final screen, since a TUI that will not quit is the failure.
    pub fn finish(mut self, timeout: std::time::Duration) -> portable_pty::ExitStatus {
        self.reap_within(timeout).unwrap_or_else(|| {
            panic!(
                "the child never exited; screen so far:\n{}",
                self.snapshot()
            )
        })
    }

    /// Cancel the run in flight the way a user does: two Esc presses
    /// with a beat between them.
    ///
    /// Two escape bytes in one write parse as a single key at the
    /// terminal layer, so the presses go out separately — the same
    /// rhythm a keyboard delivers.
    pub fn cancel_run(&mut self) {
        self.send(b"\x1b");
        std::thread::sleep(std::time::Duration::from_millis(150));
        self.send(b"\x1b");
    }

    /// Quit the TUI and reap it: send Ctrl-C, keep sending while the
    /// child lives, and return its exit status.
    ///
    /// The exit chord is stateful — a press that cancels a run or
    /// clears a draft consumes itself, and the app's own hint says to
    /// press again — so the driver repeats the press on a cadence until
    /// the process is gone rather than guessing which press lands.
    pub fn quit_and_finish(mut self, timeout: std::time::Duration) -> portable_pty::ExitStatus {
        self.quit_until_gone(timeout)
    }

    /// Quit the TUI, reap it, and hand back what the terminal showed.
    ///
    /// The session's exit lines print *after* the terminal is restored,
    /// so a scenario asserting them needs the drained buffer rather than
    /// the exit status alone. Reaping does not mean the bytes arrived:
    /// the reader thread is still moving the child's last output into
    /// the screen, so the wait is settled through [`settle_screen`] and
    /// is best-effort — capped at [`SCREEN_STABLE_CAP`], returning what
    /// arrived if a process keeps writing past it. Strip the result with
    /// [`strip_ansi`] before matching words.
    pub fn quit_and_read(
        mut self,
        timeout: std::time::Duration,
    ) -> (portable_pty::ExitStatus, String) {
        let status = self.quit_until_gone(timeout);
        let screen = settle_screen(&|| self.snapshot(), SCREEN_STABLE_CAP, SCREEN_POLL);
        (status, screen)
    }

    /// Press the exit chord on a cadence until the child is gone.
    ///
    /// Shared by [`Self::quit_and_finish`] and [`Self::quit_and_read`];
    /// see the former for why the press is repeated rather than guessed.
    fn quit_until_gone(&mut self, timeout: std::time::Duration) -> portable_pty::ExitStatus {
        let deadline = std::time::Instant::now()
            .checked_add(timeout)
            .expect("deadline computable");
        loop {
            self.send(b"\x03");
            for _ in 0..20 {
                if let Some(status) = self.child.try_wait().expect("child is waitable") {
                    return status;
                }
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
            assert!(
                std::time::Instant::now() < deadline,
                "the child never exited on repeated ctrl-c; screen so far:\n{}",
                self.snapshot()
            );
        }
    }
}

impl Drop for PtySession {
    /// Kill a child the scenario left behind, reap it, then let the
    /// handles drop.
    ///
    /// A failed scenario unwinds with its session half-used: the
    /// child may still be running, holding the pty's slave side open
    /// while a blocked flood lane holds a duplicate of the master —
    /// the reader thread and the reaper then wait on a process nobody
    /// asked to leave, and the suite hangs on a test that already
    /// failed. The kill is best-effort: a child that exited on its
    /// own makes it a no-op, and the field drops still close every
    /// handle after it. A kill that lands is followed by its wait:
    /// Rust does not reap a dropped `Child`, and a defunct one would
    /// outlive the lane's release — holding a name in the process
    /// table and, on a busy runner, a file the next scenario's
    /// accounting could trip on — until the test binary itself
    /// exits. The wait cannot linger past the kill it follows: the
    /// signal is the kernel's, and the kernel buries what it kills.
    fn drop(&mut self) {
        if self.child.try_wait().is_ok_and(|status| status.is_none()) && self.child.kill().is_ok() {
            drop(self.child.wait());
        }
    }
}

/// A write lane to the session's pty that a background thread owns.
///
/// The descriptor form carries its own duplicate of the master's
/// file descriptor: it writes the same input stream the keystroke
/// writer does, without sharing its lock, so a write that blocks on a
/// full input buffer blocks its thread alone. The keystroke form is
/// the fallback where the platform names no descriptor — the shared
/// writer behind its mutex, with the sharing that implies.
enum SideLane {
    /// The master's descriptor, duplicated; owned and closed by the
    /// lane alone.
    Descriptor(std::fs::File),

    /// The keystroke writer, for platforms without a raw master
    /// descriptor to duplicate.
    Keystrokes(Arc<Mutex<Box<dyn Write + Send>>>),
}

impl Write for SideLane {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        match self {
            SideLane::Descriptor(file) => file.write(buf),
            SideLane::Keystrokes(writer) => writer
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .write(buf),
        }
    }

    fn flush(&mut self) -> std::io::Result<()> {
        match self {
            SideLane::Descriptor(file) => file.flush(),
            SideLane::Keystrokes(writer) => writer
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .flush(),
        }
    }
}

/// How long a settled screen must hold still before it counts as done.
///
/// The ceiling of the wait behind `settle_screen`: a reaped child's
/// last bytes usually land in milliseconds, and anything still
/// arriving after half a second is returned as far as it got rather
/// than gating the scenario.
pub const SCREEN_STABLE_CAP: std::time::Duration = std::time::Duration::from_millis(500);

/// The beat a flood waits between two gestures.
///
/// A flood owes the keystroke lane nothing and runs to its deadline —
/// but it must never outrun the reader. The event source the binary
/// stands on watches the terminal through an edge-triggered epoll, and
/// a pty's line discipline stages the master's bytes in a flip buffer
/// before they reach the read queue: a writer that fills the queue to
/// the brim, writing again the instant room appears, can land bytes
/// between the reader's drain and its next wait — an edge the reader
/// never sees, a queue that stays full, and a writer blocked on it past
/// every deadline. Unpaced, that is a race the harness loses on a
/// loaded runner; paced, it is a queue the reader empties between
/// beats. One gesture per beat keeps input continuously pending —
/// the continuity a never-asked premise stands on, built from the
/// backlog a booting child has not yet read rather than from a buffer
/// held at its brim — while the line settings the pair opens in
/// (`raw_before_the_first_byte`) make each gesture readable the moment
/// it lands.
const FLOOD_PACE: std::time::Duration = std::time::Duration::from_millis(5);

/// The gap between two reads of the screen buffer.
///
/// The cadence `settle_screen` re-reads at: long enough that a
/// growing buffer has a beat to grow on, short enough that the
/// stable verdict arrives promptly after the last byte.
pub const SCREEN_POLL: std::time::Duration = std::time::Duration::from_millis(25);

/// The number of unchanged reads that settle the screen.
///
/// Two, because one unchanged read proves nothing on its own — two
/// reads with no sleep between them agree just as readily on an empty
/// buffer, which is exactly how a late trailing line would slip past
/// a single-read verdict.
const STABLE_READS: usize = 2;

/// Read until the screen stops growing, then hand it back.
///
/// A reaped child is not a drained one: the reader thread is still
/// moving its last bytes into the buffer when the process is gone, so
/// the exit lines a scenario asserts on can still be in flight. Every
/// read is taken after `poll` has passed and the buffer must come back
/// unchanged `STABLE_READS` times running to count as settled — two
/// reads with no sleep between them agree just as readily on an empty
/// buffer, which is how a late trailing line gets missed. The wait is
/// capped at `cap` and best-effort: output still arriving when it
/// expires is returned as far as it got.
pub fn settle_screen(
    read: &dyn Fn() -> String,
    cap: std::time::Duration,
    poll: std::time::Duration,
) -> String {
    let mut screen = read();
    let Some(deadline) = std::time::Instant::now().checked_add(cap) else {
        return screen;
    };
    let mut unchanged = 0usize;
    while std::time::Instant::now() < deadline {
        std::thread::sleep(poll);
        let next = read();
        if next == screen {
            unchanged = unchanged.saturating_add(1);
            if unchanged >= STABLE_READS {
                return next;
            }
        } else {
            unchanged = 0;
            screen = next;
        }
    }
    screen
}

/// Strip ANSI escape sequences from a raw terminal stream.
///
/// Covers the sequences a ratatui/crossterm TUI emits: CSI parameter
/// strings (cursor moves, colors, mode switches, each ending in a byte
/// from `@` to `~`) and OSC strings (each ending at BEL or the `ESC \`
/// string terminator — the terminal answers its color queries with the
/// latter). Anything the stripper leaves is printable text.
pub fn strip_ansi(raw: &str) -> String {
    let mut clean = String::with_capacity(raw.len());
    let mut chars = raw.chars();
    while let Some(char) = chars.next() {
        if char != '\x1b' {
            clean.push(char);
            continue;
        }
        match chars.next() {
            Some('[') => {
                for inner in chars.by_ref() {
                    if ('@'..='~').contains(&inner) {
                        break;
                    }
                }
            }
            Some(']') => {
                for inner in chars.by_ref() {
                    if inner == '\x07' {
                        break;
                    }
                    if inner == '\x1b' {
                        // The other OSC terminator: ESC \. Consume the
                        // backslash half so it cannot read as text.
                        if let Some('\\') = chars.clone().next() {
                            chars.next();
                        }
                        break;
                    }
                }
            }
            Some(_) => {}
            None => break,
        }
    }
    clean
}

/// Whether a stripped screen shows `needle`'s words, in order.
///
/// Each word must appear (case-insensitively) after the previous
/// word's match, which tolerates the renderer's segmentation while
/// still pinning the phrase's content and order.
fn screen_contains(stripped: &str, needle: &str) -> bool {
    let haystack = stripped.to_lowercase();
    let mut search_from = 0;
    for word in needle.split_whitespace() {
        let word = word.to_lowercase();
        match haystack
            .get(search_from..)
            .and_then(|rest| rest.find(&word))
        {
            Some(at) => {
                search_from = search_from.saturating_add(at).saturating_add(word.len());
            }
            None => return false,
        }
    }
    true
}

/// An SSE body carrying one plain text answer.
///
/// Streams the text as one content delta and closes the turn with a
/// `stop` finish reason, then the `[DONE]` sentinel — the shape a
/// model produces when it has nothing more to call and only words to
/// say.
pub fn sse_text_turn(text: &str) -> String {
    [
        serde_json::json!({
            "id": "c1", "model": "test-model",
            "choices": [{"delta": {"content": text}, "finish_reason": null}]
        }),
        serde_json::json!({
            "id": "c1", "model": "test-model",
            "choices": [{"delta": null, "finish_reason": "stop"}]
        }),
    ]
    .iter()
    .map(|chunk| format!("data: {chunk}\n\n"))
    .chain(std::iter::once("data: [DONE]\n\n".to_string()))
    .collect()
}

/// An SSE body issuing one tool call with fully-inline arguments.
///
/// Splits the call across two deltas — the function name first, the
/// arguments second — because that is how models actually stream tool
/// calls, and closes with a `tool_calls` finish reason so the engine
/// dispatches before the next scripted turn runs.
pub fn sse_tool_call_turn(tool: &str, args: &serde_json::Value) -> String {
    let args = args.to_string();
    [
        serde_json::json!({
            "id": "c1", "model": "test-model",
            "choices": [{"delta": {"tool_calls": [{
                "index": 0, "id": "call_1",
                "function": {"name": tool, "arguments": ""}
            }]}, "finish_reason": null}]
        }),
        serde_json::json!({
            "id": "c1", "model": "test-model",
            "choices": [{"delta": {"tool_calls": [{
                "index": 0,
                "function": {"arguments": args}
            }]}, "finish_reason": null}]
        }),
        serde_json::json!({
            "id": "c1", "model": "test-model",
            "choices": [{"delta": null, "finish_reason": "tool_calls"}]
        }),
    ]
    .iter()
    .map(|chunk| format!("data: {chunk}\n\n"))
    .chain(std::iter::once("data: [DONE]\n\n".to_string()))
    .collect()
}

/// Whether a rust-analyzer binary is reachable.
///
/// The LSP scenario skips — passes vacuously — where the binary is not
/// installed, which includes the CI image; running it is a local-gate
/// concern.
pub fn rust_analyzer_available() -> bool {
    std::process::Command::new("rust-analyzer")
        .arg("--version")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

/// The first index `needle` occurs at inside `haystack`, if it does.
///
/// Slices have no stable subslice search, and the HTTP framing this
/// module strips is all fixed byte sequences, so one tiny finder
/// serves every split.
fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

/// How long any discovery probe may spend on one connect or one read.
///
/// The probes back the smoke suite's model discovery against
/// endpoints nobody controls: one that accepts a connection but never
/// answers must not hold discovery hostage behind it, so every connect
/// and every read fails on this bound. The bound is per operation —
/// an endpoint that drips a byte inside every window is not cut off
/// as a whole.
const PROBE_BOUND: std::time::Duration = std::time::Duration::from_secs(2);

/// One bounded connection to `host:port`, trying every address the
/// host resolves to.
///
/// A name can list an unreachable address ahead of a reachable one —
/// `localhost` with its `IPv6` entry first is the ordinary case — so
/// each candidate gets its own connect timeout and the first that
/// answers wins. `None` means every attempt failed or the name
/// resolved to nothing at all.
fn connect_bounded(host: &str, port: u16) -> Option<TcpStream> {
    let addresses: Vec<std::net::SocketAddr> = match host.parse::<std::net::IpAddr>() {
        Ok(ip) => vec![std::net::SocketAddr::new(ip, port)],
        Err(_) => std::net::ToSocketAddrs::to_socket_addrs(&(host, port))
            .ok()?
            .collect(),
    };
    addresses
        .iter()
        .find_map(|address| TcpStream::connect_timeout(address, PROBE_BOUND).ok())
}

/// Issue one small POST and return its 200 body, dechunked if needed.
///
/// The Ollama control endpoints (`/api/show` among them) take the
/// query as a JSON body rather than on the path, so the discovery
/// probe needs the POST half beside the GET helper.
fn http_post_body(host: &str, port: u16, path: &str, body: &str) -> Option<String> {
    let mut stream = connect_bounded(host, port)?;
    stream.set_read_timeout(Some(PROBE_BOUND)).ok()?;
    write!(
        stream,
        "POST {path} HTTP/1.1\r\nHost: {host}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
    .ok()?;
    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).ok()?;
    let head_end = find_subslice(&raw, b"\r\n\r\n")?;
    let head = String::from_utf8_lossy(raw.get(..head_end)?).to_lowercase();
    let body = raw.get(head_end.checked_add(4)?..)?;
    if !(head.starts_with("http/1.1 200") || head.starts_with("http/1.0 200")) {
        return None;
    }
    if head.contains("transfer-encoding: chunked") {
        Some(String::from_utf8_lossy(&dechunk(body)).to_string())
    } else {
        Some(String::from_utf8_lossy(body).to_string())
    }
}

/// One minimal HTTP GET, returning the response body.
///
/// Speaks just enough HTTP for the model-listing endpoints the smoke
/// discovery reads, against plain-`http` endpoints; a non-200 status,
/// a connection failure, or a body that never arrives is a `None` the
/// caller treats as "not listed here". Chunked transfer encoding —
/// what Ollama actually answers with — is stripped before the body
/// returns.
fn http_get_body(host: &str, port: u16, path: &str) -> Option<String> {
    let mut stream = connect_bounded(host, port)?;
    stream.set_read_timeout(Some(PROBE_BOUND)).ok()?;
    write!(
        stream,
        "GET {path} HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n\r\n"
    )
    .ok()?;
    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).ok()?;
    let head_end = find_subslice(&raw, b"\r\n\r\n")?;
    let head = String::from_utf8_lossy(raw.get(..head_end)?).to_lowercase();
    let body = raw.get(head_end.checked_add(4)?..)?;
    if !(head.starts_with("http/1.1 200") || head.starts_with("http/1.0 200")) {
        return None;
    }
    if head.contains("transfer-encoding: chunked") {
        Some(String::from_utf8_lossy(&dechunk(body)).to_string())
    } else {
        Some(String::from_utf8_lossy(body).to_string())
    }
}

/// Strip HTTP chunked-transfer framing from a response body.
///
/// Each chunk carries its byte length as a hex line ahead of the data,
/// terminated by a zero-length chunk. The sizes are byte counts, so the
/// strip runs on bytes — a chunk boundary may fall inside a multi-byte
/// character, and only the joined result is decoded.
fn dechunk(body: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut rest = body;
    while let Some(at) = find_subslice(rest, b"\r\n") {
        let size_end = at.saturating_add(2);
        let Some((size_line, remainder)) = rest.get(..at).zip(rest.get(size_end..)) else {
            break;
        };
        let Ok(size) = usize::from_str_radix(String::from_utf8_lossy(size_line).trim(), 16) else {
            break;
        };
        if size == 0 {
            break;
        }
        let Some((data, tail)) = remainder.split_at_checked(size) else {
            break;
        };
        out.extend_from_slice(data);
        rest = tail.strip_prefix(b"\r\n").unwrap_or(tail);
    }
    out
}

/// Split a plain-`http` base URL into host, port, and path prefix.
///
/// The trailing `/v1` the provider config conventionally carries is
/// dropped, so both `http://host:port` and `http://host:port/v1`
/// address the same root; a URL without a port assumes 80. Anything
/// not starting `http://` is not addressable here.
fn parse_http_base(base_url: &str) -> Option<(String, u16, String)> {
    let rest = base_url.strip_prefix("http://")?;
    let (authority, path) = rest.split_once('/').unwrap_or((rest, ""));
    let (host, port) = match authority.rsplit_once(':') {
        Some((host, port)) => (host, port.parse().ok()?),
        None => (authority, 80),
    };
    let path = path.trim_end_matches('/');
    let prefix = if path.is_empty() || path == "v1" {
        String::new()
    } else {
        format!("/{path}")
    };
    Some((host.to_string(), port, prefix))
}

/// Pull the model identifiers out of one listing shape.
///
/// Ollama's native listing carries them under `models` keyed by
/// `name`; the OpenAI-compatible listing under `data` keyed by `id`.
/// Any other shape reads as an empty list.
fn model_names(listing: &serde_json::Value, array_key: &str, id_key: &str) -> Vec<String> {
    listing
        .get(array_key)
        .and_then(|entries| entries.as_array())
        .map_or_default(|entries| {
            entries
                .iter()
                .filter_map(|entry| entry.get(id_key))
                .filter_map(|id| id.as_str())
                .map(String::from)
                .collect()
        })
}

/// Ask a provider endpoint which models it offers, preferring a coder build.
///
/// Reads Ollama's native `/api/tags` first, then the
/// OpenAI-compatible `/models` listing, both derived from the base
/// URL; a model whose name carries `coder` wins over the rest, and
/// otherwise the first listed model is the answer. `None` means the
/// endpoint offered nothing usable — the smoke case then fails fast
/// and names `DCH_SMOKE_MODEL` as the remedy.
pub fn discover_model(base_url: &str) -> Option<String> {
    let (host, port, prefix) = parse_http_base(base_url)?;
    let ollama = http_get_body(&host, port, &format!("{prefix}/api/tags"))
        .and_then(|body| serde_json::from_str::<serde_json::Value>(&body).ok())
        .map(|listing| model_names(&listing, "models", "name"));
    let openai = http_get_body(&host, port, &format!("{prefix}/models"))
        .and_then(|body| serde_json::from_str::<serde_json::Value>(&body).ok())
        .map(|listing| model_names(&listing, "data", "id"));
    let names = ollama.or(openai)?;
    let chats: Vec<String> = names
        .iter()
        .filter(|name| chats_at(&host, port, prefix.as_str(), name.as_str()))
        .cloned()
        .collect();
    if chats.is_empty() {
        return names
            .iter()
            .find(|name| name.contains("coder"))
            .cloned()
            .or_else(|| names.first().cloned());
    }
    chats
        .iter()
        .find(|name| name.contains("coder"))
        .cloned()
        .or_else(|| chats.first().cloned())
}

/// Whether the model at `base_url`'s Ollama answers chat turns.
///
/// Asks `/api/show` for the model's capabilities and looks for
/// `"chat"` among them; an unanswered or malformed show reads as not
/// chat-capable, so the caller's fallback chain still gets its turn.
fn chats_at(host: &str, port: u16, prefix: &str, model: &str) -> bool {
    let request = format!("{{\"model\":\"{model}\"}}");
    let Some(body) = http_post_body(host, port, &format!("{prefix}/api/show"), &request) else {
        return false;
    };
    let Ok(shown) = serde_json::from_str::<serde_json::Value>(&body) else {
        return false;
    };
    shown
        .get("capabilities")
        .and_then(|caps| caps.as_array())
        .is_some_and(|caps| {
            caps.iter()
                .any(|cap| cap.as_str() == Some("completion") || cap.as_str() == Some("chat"))
        })
}

/// Initialize a git repository in `dir` with two committed baselines and
/// one staged-but-uncommitted change.
///
/// Two commits make `HEAD~1` resolve, and the staged change is what a
/// submission reports — `git diff` never sees untracked files, so the
/// fixture stages rather than merely writes it.
pub fn git_fixture(dir: &Path) {
    fn git(dir: &Path, args: &[&str]) {
        let status = std::process::Command::new("git")
            .args(args)
            .current_dir(dir)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_SYSTEM", "/dev/null")
            .env("GIT_AUTHOR_NAME", "Fixture")
            .env("GIT_AUTHOR_EMAIL", "fixture@example.invalid")
            .env("GIT_COMMITTER_NAME", "Fixture")
            .env("GIT_COMMITTER_EMAIL", "fixture@example.invalid")
            .status()
            .expect("git spawns");
        assert!(status.success(), "git {args:?} failed: {status}");
    }
    std::fs::write(dir.join("committed.txt"), "baseline\n").expect("baseline written");
    git(dir, &["init", "--initial-branch=main"]);
    git(dir, &["add", "."]);
    git(dir, &["commit", "-m", "baseline"]);
    std::fs::write(dir.join("second.txt"), "second\n").expect("second written");
    git(dir, &["add", "."]);
    git(dir, &["commit", "-m", "second"]);
    std::fs::write(dir.join("staged.txt"), "staged change\n").expect("staged written");
    git(dir, &["add", "staged.txt"]);
}

/// An SSE body whose turn reasons first, then answers.
///
/// One thinking delta chunk, one content delta chunk, then the stop
/// chunk — the shape whose display the final-answer pins ride on.
pub fn sse_thinking_text_turn(thinking: &str, text: &str) -> String {
    [
        serde_json::json!({
            "id": "c1", "model": "test-model",
            "choices": [{"delta": {"reasoning_content": thinking}, "finish_reason": null}]
        }),
        serde_json::json!({
            "id": "c1", "model": "test-model",
            "choices": [{"delta": {"content": text}, "finish_reason": null}]
        }),
        serde_json::json!({
            "id": "c1", "model": "test-model",
            "choices": [{"delta": null, "finish_reason": "stop"}]
        }),
    ]
    .iter()
    .map(|chunk| format!("data: {chunk}\n\n"))
    .chain(std::iter::once("data: [DONE]\n\n".to_string()))
    .collect()
}

/// An SSE body whose turn reasons first, then issues one tool call.
///
/// The marathon shape before a final answer: a thinking delta chunk,
/// the tool-call deltas, and a `tool_calls` finish so the engine
/// dispatches and the loop continues.
pub fn sse_thinking_tool_turn(thinking: &str, tool: &str, args: &serde_json::Value) -> String {
    let args = args.to_string();
    [
        serde_json::json!({
            "id": "c1", "model": "test-model",
            "choices": [{"delta": {"reasoning_content": thinking}, "finish_reason": null}]
        }),
        serde_json::json!({
            "id": "c1", "model": "test-model",
            "choices": [{"delta": {"tool_calls": [{
                "index": 0, "id": "call_1",
                "function": {"name": tool, "arguments": ""}
            }]}, "finish_reason": null}]
        }),
        serde_json::json!({
            "id": "c1", "model": "test-model",
            "choices": [{"delta": {"tool_calls": [{
                "index": 0,
                "function": {"arguments": args}
            }]}, "finish_reason": null}]
        }),
        serde_json::json!({
            "id": "c1", "model": "test-model",
            "choices": [{"delta": null, "finish_reason": "tool_calls"}]
        }),
    ]
    .iter()
    .map(|chunk| format!("data: {chunk}\n\n"))
    .chain(std::iter::once("data: [DONE]\n\n".to_string()))
    .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_connection_that_leaves_without_asking_costs_no_scripted_answer() {
        // An answer is spent by the request that takes it: a probe that
        // connects and closes before asking is not served and takes no
        // answer off the script, so the first real request still gets the
        // first answer, not the one behind it.
        use std::io::Read as _;
        let server = ScriptedServer::start_defaulting(
            vec![Serve::status(201), Serve::status(202)],
            Serve::status(200),
        );
        for _ in 0..3 {
            drop(
                std::net::TcpStream::connect(("127.0.0.1", server.port))
                    .expect("the probe connects"),
            );
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
        let mut stream =
            std::net::TcpStream::connect(("127.0.0.1", server.port)).expect("the request connects");
        stream
            .write_all(b"GET / HTTP/1.1\r\nHost: localhost\r\nContent-Length: 0\r\n\r\n")
            .expect("the request is written");
        let mut response = String::new();
        stream
            .read_to_string(&mut response)
            .expect("the answer is read");
        assert!(
            response.starts_with("HTTP/1.1 201"),
            "the first answer is still the first request's: {response}"
        );
    }

    #[test]
    fn a_request_cut_short_is_no_turn_for_the_latch_and_costs_no_scripted_answer() {
        // The server skips a connection whose request never arrived whole:
        // the latch counts nothing, no answer is spent on it, and the next
        // whole request still takes the first. Read once the whole
        // request's answer is in — the one accept loop served the cut
        // connection first — with no sleep standing in for the order.
        use std::io::Read as _;
        let latch = Latch::new();
        let server = CannedServer::sse_latched(
            vec![
                sse_text_turn("first answer"),
                sse_text_turn("second answer"),
            ],
            latch.clone(),
        );
        let mut partial =
            std::net::TcpStream::connect(("127.0.0.1", server.port())).expect("the probe connects");
        partial
            .write_all(
                b"POST /v1/chat/completions HTTP/1.1\r\nHost: x\r\nContent-Length: 400\r\n\r\n{\"partial",
            )
            .expect("the cut-short request is written");
        drop(partial);
        let body = r#"{"model":"test-model","messages":[]}"#;
        let mut stream = std::net::TcpStream::connect(("127.0.0.1", server.port()))
            .expect("the request connects");
        write!(
            stream,
            "POST /v1/chat/completions HTTP/1.1\r\nHost: x\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        )
        .expect("the whole request is written");
        assert!(
            latch.wait_taken(1, std::time::Duration::from_secs(5)),
            "the whole request is the turn the latch holds"
        );
        latch.open();
        let mut response = String::new();
        stream
            .read_to_string(&mut response)
            .expect("the answer is read");
        assert!(
            response.contains("first answer"),
            "the first scripted answer is still the first turn's: {response}"
        );
        let requests = server.requests();
        assert_eq!(
            requests,
            vec![body.to_owned()],
            "the log holds the whole request alone: the cut-short one is no turn"
        );
        assert_eq!(latch.taken(), 1, "and the latch counted that one turn");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn dropping_a_live_session_reaps_its_child() {
        // The lane's promise to the next scenario: a session dropped
        // with its child alive kills the child and reaps it. Rust does
        // not reap a dropped `Child`, so a kill alone left a defunct
        // process behind for the test binary's lifetime — a zombie
        // with the lane already released. After the drop the process
        // table holds no entry for the child at all: neither running
        // nor defunct.
        let sandbox = Sandbox::sse(Vec::new());
        let session = sandbox.dch_pty_in_env(&[], &[]);
        let pid = session.pid();
        assert!(
            std::path::Path::new(&format!("/proc/{pid}")).exists(),
            "the child runs before the drop"
        );
        drop(session);
        assert!(
            !std::path::Path::new(&format!("/proc/{pid}")).exists(),
            "the dropped session reaped its child — no zombie outlives the lane"
        );
    }

    #[test]
    fn a_failing_server_answers_its_status_and_body_to_every_request() {
        // `failing` answers the status it was asked for with the body beside
        // it, to every request that reaches it: the status line carries the
        // code and its reason phrase, and the body follows whole.
        let server = CannedServer::failing(429, "application/json", "{\"error\":\"slow down\"}");
        let mut first =
            std::net::TcpStream::connect(("127.0.0.1", server.port())).expect("the server listens");
        first
            .write_all(b"GET /v1/x HTTP/1.1\r\nHost: x\r\nContent-Length: 0\r\n\r\n")
            .expect("the request writes");
        let mut raw = Vec::new();
        first.read_to_end(&mut raw).expect("the answer reads");
        let answer = String::from_utf8_lossy(&raw).into_owned();
        assert!(
            answer.starts_with("HTTP/1.1 429 Too Many Requests\r\n"),
            "the status line: {answer}"
        );
        assert!(
            answer.ends_with("{\"error\":\"slow down\"}"),
            "the body: {answer}"
        );
        let mut second = std::net::TcpStream::connect(("127.0.0.1", server.port()))
            .expect("the server still listens");
        second
            .write_all(
                b"POST /v1/chat/completions HTTP/1.1\r\nHost: x\r\nContent-Length: 2\r\n\r\n{}",
            )
            .expect("the request writes");
        let mut raw = Vec::new();
        second.read_to_end(&mut raw).expect("the answer reads");
        assert!(
            String::from_utf8_lossy(&raw).starts_with("HTTP/1.1 429 Too Many Requests\r\n"),
            "the next request too: the answer repeats"
        );
    }

    #[test]
    fn a_silent_endpoint_fails_each_probe_within_its_bound() {
        // The endpoint that accepts and never answers: a probe without
        // a read bound waits the socket out and discovery stalls behind
        // it. Both halves of the discovery leg — the listing GET and
        // the capability POST — fail within the probe bound and read
        // as "not listed here" instead.
        let listener = TcpListener::bind("127.0.0.1:0").expect("ephemeral bind");
        let port = listener
            .local_addr()
            .expect("a bound socket has an address")
            .port();
        std::thread::spawn(move || {
            let mut held = Vec::new();
            for _ in 0..2 {
                let Ok((socket, _)) = listener.accept() else {
                    break;
                };
                held.push(socket);
            }
            std::thread::sleep(std::time::Duration::from_secs(60));
        });
        let started = std::time::Instant::now();
        let posted = http_post_body("127.0.0.1", port, "/api/show", "{\"model\":\"x\"}");
        assert!(
            posted.is_none(),
            "a response that never arrives reads as absent"
        );
        let fetched = http_get_body("127.0.0.1", port, "/v1/models");
        assert!(fetched.is_none(), "the GET leg fails the same way");
        assert!(
            started.elapsed() < std::time::Duration::from_secs(30),
            "each probe fails within its bound rather than waiting the socket out"
        );
    }
}

/// One scripted response of a [`ScriptedServer`].
#[derive(Debug, Clone)]
pub struct Serve {
    /// The status to answer.
    pub status: u16,

    /// The headers to send with it.
    pub headers: Vec<(&'static str, String)>,

    /// The body to answer.
    pub body: &'static str,
}

impl Serve {
    /// Answer `status` with an empty body.
    pub fn status(status: u16) -> Self {
        Self {
            status,
            headers: Vec::new(),
            body: "",
        }
    }
}

/// One request a [`ScriptedServer`] took.
#[derive(Debug, Clone)]
pub struct Served {
    /// The method.
    pub method: String,

    /// The path and query.
    pub path: String,

    /// The headers, in the order they came.
    pub headers: Vec<(String, String)>,

    /// The body, as text — non-UTF-8 bytes replaced.
    pub body: String,

    /// The body as it came, byte for byte: what a binary protocol put on
    /// the wire, where the text form would have replaced its bytes.
    pub raw_body: Vec<u8>,
}

/// A scripted HTTP server on `127.0.0.1`, a thread per connection.
///
/// The export sink's destination in a scenario: it reads one request by its
/// `Content-Length`, answers the next scripted response — the constructor's
/// fallback once the script runs out — and keeps the request.
pub struct ScriptedServer {
    port: u16,

    /// The script and the log of what was served, under one lock.
    ///
    /// One lock, so a request's place in the log is the place of the answer
    /// it took: under two, two requests completing together could be logged
    /// in one order and answered in the other, and a test would read the
    /// first answer as the first request's when it was the second's.
    script: Arc<Mutex<Script>>,
}

/// What the scripted server holds between requests.
struct Script {
    /// The answers left to give.
    answers: std::collections::VecDeque<Serve>,

    /// The requests served so far, in the order they took an answer.
    requests: Vec<Served>,
}

impl ScriptedServer {
    /// Start the server answering `answers` in order, `200` once the
    /// script runs out.
    pub fn start(answers: Vec<Serve>) -> Self {
        Self::start_defaulting(answers, Serve::status(200))
    }

    /// Start the server answering `answers` in order, `fallback` once the
    /// script runs out. An answer is spent by the request that takes it,
    /// never by a connection that closes before asking: a probe that
    /// connects and leaves costs the script nothing.
    pub fn start_defaulting(answers: Vec<Serve>, fallback: Serve) -> Self {
        use std::io::Write as _;
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("a listener");
        let port = listener.local_addr().expect("bound").port();
        let script = Arc::new(Mutex::new(Script {
            answers: answers.into(),
            requests: Vec::new(),
        }));
        let shared = Arc::clone(&script);
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else {
                    break;
                };
                let script = Arc::clone(&shared);
                let fallback = fallback.clone();
                std::thread::spawn(move || {
                    let Some(served) = read_served(&mut stream) else {
                        return;
                    };
                    // Logged and answered under the one lock, released
                    // before the response is written.
                    let answer = {
                        let mut script = script
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        script.requests.push(served);
                        script.answers.pop_front().unwrap_or(fallback)
                    };
                    let mut lines = vec![format!(
                        "HTTP/1.1 {} X\r\nContent-Length: {}",
                        answer.status,
                        answer.body.len()
                    )];
                    for (name, value) in &answer.headers {
                        lines.push(format!("{name}: {value}"));
                    }
                    let response = format!("{}\r\n\r\n{}", lines.join("\r\n"), answer.body);
                    let _written = stream.write_all(response.as_bytes());
                });
            }
        });
        Self { port, script }
    }

    /// The URL to post to.
    pub fn url(&self) -> String {
        format!("http://127.0.0.1:{}/", self.port)
    }

    /// The requests taken so far.
    pub fn requests(&self) -> Vec<Served> {
        self.script
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .requests
            .clone()
    }

    /// Wait until `n` requests were taken, within `timeout`.
    pub fn wait_for_requests(&self, n: usize, timeout: std::time::Duration) -> bool {
        let deadline = std::time::Instant::now()
            .checked_add(timeout)
            .unwrap_or_else(std::time::Instant::now);
        while std::time::Instant::now() < deadline {
            if self.requests().len() >= n {
                return true;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        self.requests().len() >= n
    }
}

/// Read one request off `stream`: head by its blank line, then the body by
/// its `Content-Length`; `None` when the client hung up first.
fn read_served(stream: &mut TcpStream) -> Option<Served> {
    use std::io::Read as _;
    let mut raw = Vec::new();
    let mut byte = [0_u8; 1];
    while !raw.windows(4).any(|window| window == b"\r\n\r\n") {
        let Ok(n) = stream.read(&mut byte) else {
            return None;
        };
        if n == 0 {
            return None;
        }
        raw.push(byte[0]);
    }
    let head = String::from_utf8_lossy(&raw).into_owned();
    let mut lines = head.lines();
    let request_line = lines.next().unwrap_or_default().to_owned();
    let mut headers = Vec::new();
    for line in lines {
        if let Some((name, value)) = line.split_once(':') {
            headers.push((name.trim().to_owned(), value.trim().to_owned()));
        }
    }
    let length: usize = headers
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case("content-length"))
        .and_then(|(_, value)| value.parse().ok())
        .unwrap_or(0);
    let mut body = vec![0_u8; length];
    stream.read_exact(&mut body).ok()?;
    let mut parts = request_line.split(' ');
    Some(Served {
        method: parts.next().unwrap_or_default().to_owned(),
        path: parts.next().unwrap_or_default().to_owned(),
        headers,
        body: String::from_utf8_lossy(&body).into_owned(),
        raw_body: body,
    })
}

/// What Langfuse answers an accepted batch with.
const INGESTED: &str = "{\"events\":{\"failures\":[]}}";

/// Langfuse's batch-ingest endpoint, standing in for the instance.
///
/// A [`ScriptedServer`] on `127.0.0.1` that answers every ingest with the
/// API's success body unless scripted otherwise, and hands the requests back
/// as the pins read them: the `Authorization` header, the bodies as they
/// came, and the envelopes of every batch. [`IngestServer::holding`] takes
/// every request and never answers.
pub struct IngestServer {
    server: ScriptedServer,
}

impl IngestServer {
    /// Start answering every ingest with the success body.
    pub fn start() -> Self {
        Self::answering(Vec::new())
    }

    /// Start answering `answers` in order, the success body after.
    pub fn answering(answers: Vec<Serve>) -> Self {
        let accepted = Serve {
            status: 200,
            headers: vec![("Content-Type", "application/json".to_owned())],
            body: INGESTED,
        };
        Self {
            server: ScriptedServer::start_defaulting(answers, accepted),
        }
    }

    /// Start answering every ingest with `status` and an empty body: a 4xx
    /// the client drops the batch on, a 5xx it retries.
    pub fn rejecting(status: u16) -> Self {
        Self {
            server: ScriptedServer::start_defaulting(Vec::new(), Serve::status(status)),
        }
    }

    /// Take every ingest and never answer it.
    pub fn holding() -> Self {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("a listener");
        let port = listener.local_addr().expect("bound").port();
        let script = Arc::new(Mutex::new(Script {
            answers: std::collections::VecDeque::new(),
            requests: Vec::new(),
        }));
        let shared = Arc::clone(&script);
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else {
                    break;
                };
                let script = Arc::clone(&shared);
                std::thread::spawn(move || {
                    if let Some(served) = read_served(&mut stream) {
                        script
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .requests
                            .push(served);
                    }
                    // The socket stays open, and unanswered, for 120 s —
                    // far past any client's flush bound and the exit's; no
                    // scenario holds one longer.
                    std::thread::sleep(std::time::Duration::from_secs(120));
                });
            }
        });
        Self {
            server: ScriptedServer { port, script },
        }
    }

    /// The host to configure the sink with: the origin, no path.
    pub fn url(&self) -> String {
        format!("http://127.0.0.1:{}", self.server.port)
    }

    /// The ingest requests taken so far.
    pub fn requests(&self) -> Vec<Served> {
        self.server.requests()
    }

    /// Every body as it came, for the pins that read by substring.
    pub fn bodies(&self) -> Vec<String> {
        self.requests()
            .into_iter()
            .map(|served| served.body)
            .collect()
    }

    /// Every envelope of every batch, in arrival order.
    pub fn envelopes(&self) -> Vec<serde_json::Value> {
        self.requests()
            .into_iter()
            .filter_map(|served| serde_json::from_str::<serde_json::Value>(&served.body).ok())
            .flat_map(|body| {
                body.get("batch")
                    .and_then(serde_json::Value::as_array)
                    .cloned()
                    .unwrap_or_default()
            })
            .collect()
    }

    /// The envelopes of `event_type`, as upstream names it (`"trace-create"`,
    /// `"span-create"`, `"score-create"`, ...), in arrival order.
    pub fn envelopes_of(&self, event_type: &str) -> Vec<serde_json::Value> {
        self.envelopes()
            .into_iter()
            .filter(|envelope| envelope["type"] == event_type)
            .collect()
    }
}
