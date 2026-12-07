//! The HTTP export sink: records posted as NDJSON batches by a task on the
//! caller's tokio runtime, from an outbox the recorder fills and never
//! blocks on.
//!
//! The recorder's thread only offers records to the outbox: a semaphore of
//! record permits beside a bounded command channel. A task on the caller's
//! runtime — the batcher — collects them into batches, posts each with the
//! configured headers, retries what is worth retrying on a fixed ladder,
//! and disables itself on a rejection it will not recover from. The sink is
//! unbuildable without a runtime to run the batcher on.

use std::future::Future;
use std::pin::Pin;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc as std_mpsc;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::runtime::Handle;
use tokio::sync::mpsc::error::TrySendError;
use tokio::sync::{OwnedSemaphorePermit, Semaphore, mpsc};
use tokio::time::Instant;

use serde_json::{Value, json};

use crate::config::{ContentPolicy, HttpSinkOptions};
use crate::handle::SinkSide;
use crate::record::{Kind, Parts, Record};
use crate::sink::{Sink, SinkError};
use uuid::Uuid;

/// The records the outbox holds at most, waiting and in flight alike.
///
/// A batch that finds fewer permits than its size is given up at once as
/// `http_outbox`, so a slow destination drops records by count rather than
/// ever blocking the recorder's thread.
pub(crate) const OUTBOX_RECORDS: usize = 4_096;

/// The bytes of a refused answer's body the poster reads, for the rejection text.
///
/// The first 200 bytes are shown and the read stops at this bound, so a
/// destination that answers a refusal with an endless body costs the batcher
/// no more than a kilobyte for it.
const BODY_CAP: usize = 1024;

/// The commands the batcher takes before the outbox refuses a batch.
///
/// Bounded well under the permits: a batch refused here gives its permits
/// back at once, since the batcher never sees it.
const COMMANDS: usize = 32;

/// The attempts a batch gets before it is given up.
///
/// The first at once and four retries on the ladder; the fifth failure
/// gives the batch up under `http_retry_exhausted`.
const ATTEMPTS: u8 = 5;

/// The wait before each retry, by the retry's number: half a second, then doubling.
///
/// Four waits for five attempts: the first attempt goes at once, and the
/// one after the fourth wait is the last, its failure giving the batch up.
const BACKOFF: [Duration; 4] = [
    Duration::from_millis(500),
    Duration::from_secs(1),
    Duration::from_secs(2),
    Duration::from_secs(4),
];

/// The longest a `Retry-After` may hold a retry, in place of the ladder.
///
/// A destination asking for longer is answered after this long, so a
/// collector's bad header cannot hold a batch for minutes.
const RETRY_AFTER_CAP: Duration = Duration::from_secs(30);

/// The content type of every body: one record per line, no envelope.
///
/// The file sink's line, over the wire: a reader of either parses the same
/// JSON per line.
const CONTENT_TYPE: &str = "application/x-ndjson";

/// The sink's name in records and snapshots.
///
/// The key the drop reports, the sink notices and the byte counts name it
/// by; one word, since every http sink in a run answers to it.
const NAME: &str = "http";

/// The reasons the sink books its drops under, each a slot in the drop report.
///
/// Constants, so the one list that reads them back — which reports are
/// this sink's own — cannot drift from the bookings.
const OUTBOX_FULL: &str = "http_outbox";
const SHUTDOWN: &str = "http_shutdown";
const RETRY_EXHAUSTED: &str = "http_retry_exhausted";
const REJECTED: &str = "http_rejected";
const OWN_REASONS: [&str; 4] = [OUTBOX_FULL, SHUTDOWN, RETRY_EXHAUSTED, REJECTED];

/// One attempt's answer: the status, the body as the destination gave it, and `Retry-After` if sent.
///
/// Built by a poster from the destination's response; the batcher judges it
/// in `on_answer`, by the status's range first and the header only when the
/// status retries.
pub(crate) struct Answer {
    /// The status code.
    ///
    /// Judged by range: 2xx accepted, 429 and every 5xx retried, every other
    /// 4xx and every 3xx a rejection that disables the sink.
    pub status: u16,

    /// The `Retry-After` header's text, when sent.
    ///
    /// Read only when the status retries; the seconds form is honoured up
    /// to its cap and an HTTP-date is ignored.
    pub retry_after: Option<String>,

    /// The body, as far as the poster read it.
    ///
    /// Kept for a rejection's text, where its first 200 bytes are shown less
    /// every configured header value; an accepted body is not read at all,
    /// and a refused one no further than the poster's cap — nor held up by a
    /// body that stops coming: what came of it is kept, and the status is
    /// the answer's whatever it holds.
    pub body: String,
}

/// The one request the batcher makes, behind a seam.
///
/// The production poster is reqwest over rustls; the pins' is a scripted
/// one, so the crate's pins run over a paused clock with no socket. The
/// transport's failure is the `Err`, in the transport's own words.
pub(crate) trait Poster: Send + Sync {
    /// Post `body` with the configured headers beside the content type.
    ///
    /// One attempt: the batcher owns the retrying, so a poster answers once
    /// with whatever the destination said, or the transport's error.
    fn post<'a>(
        &'a self,
        headers: &'a [(String, String)],
        body: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<Answer, String>> + Send + 'a>>;
}

/// `by` from now on the runtime's clock, or an hour from now when that overflows.
///
/// Every timer the batcher sets goes through here, so a clock or a wait past
/// the instant type's range never panics the loop.
fn later(by: Duration) -> Instant {
    Instant::now()
        .checked_add(by)
        .or_else(|| Instant::now().checked_add(Duration::from_secs(3600)))
        .unwrap_or_else(Instant::now)
}

/// A request in flight: the poster's future, boxed so the loop can hold it across iterations.
///
/// Boxed and `Send` because the batcher's task must be one: the future
/// stands on owned copies of the headers and the body, never on a borrow of
/// the batcher that made it. `None` is the answer of a request that never
/// started, first polled past a finish's deadline ([`started_request`]).
type Post = Pin<Box<dyn Future<Output = Option<Result<Answer, String>>> + Send>>;

/// What the recorder's thread hands the batcher.
///
/// Records by the batch, or the one finish the recorder asks at the end;
/// the channel between the two never blocks the sender.
enum Command {
    /// Records to post, holding their outbox permits until the batch is posted or given up.
    ///
    /// The permits ride in the command rather than beside it — one unit
    /// permit per record, so a batch's worth is freed by its record count —
    /// so a refused command gives them back the moment it is dropped, with
    /// no accounting left to the sender.
    Records(Vec<Record>, Vec<OwnedSemaphorePermit>),

    /// Post what is held within the budget, drop what is mid-ladder, and answer.
    ///
    /// The budget is carried as one absolute deadline, taken by the sink's
    /// `finish_within` before the command is sent: the batcher's stop and
    /// the caller's wait both end at it, so the command's transit is
    /// charged to the budget and a finish never outlives the caller's bound
    /// by the time it took to reach the batcher. A first attempt in flight
    /// is kept within the budget, and a batch waiting out a retry is given
    /// up under `http_shutdown` rather than retried past the bound.
    Finish(std_mpsc::Sender<Result<(), SinkError>>, std::time::Instant),
}

/// The HTTP export sink.
///
/// The handle the recorder owns: the outbox's sender and permits, the
/// failure a rejection left, the bytes the destination accepted, and the
/// policy the sink records under. The batcher behind it runs on the
/// caller's runtime.
pub struct HttpSink {
    /// The outbox's sending end, to the batcher on the runtime.
    ///
    /// Bounded at [`COMMANDS`] commands and written with `try_send` alone,
    /// so the recorder's thread never waits on the batcher: a full channel
    /// refuses the batch at once, as a full outbox does.
    tx: mpsc::Sender<Command>,

    /// The outbox's permits, one per record held and not yet posted.
    ///
    /// Taken for a batch's size before it is sent and carried inside its
    /// command, so the batcher gives them back once the batch is posted or
    /// given up; a batch that finds fewer than its size is a drop under
    /// `http_outbox`, never the session cap's word. Behind an `Arc`
    /// because the permit outlives the call that took it.
    permits: Arc<Semaphore>,

    /// The finish's deadline, published before its command.
    ///
    /// Read by the batcher before any request starts or is polled, so a
    /// finish queued while a request is in flight — read by the batcher
    /// only after the response wins the poll — still stops the next POST
    /// the moment its budget is spent. `None` before a finish, and honoured
    /// only once its command was queued: a refused send leaves the batcher
    /// nothing to act on. The type is [`Published`].
    stop_shared: Arc<std::sync::Mutex<Option<Published>>>,

    /// The text of the rejection that disabled the sink, once one did.
    ///
    /// Set by the batcher when the destination answers 4xx or a 3xx — a
    /// rejection no retry recovers from — as the status and the first 200
    /// bytes of the body with every configured header value taken out first:
    /// a collector may echo a request's credential back as bare text, the
    /// shape none of the redactor's patterns knows. Every call after it reads
    /// the slot through `failure` and answers [`SinkError::Disabled`] with
    /// the destination's own words rather than a guess.
    failed: Arc<Mutex<Option<String>>>,

    /// The bytes of the bodies the destination accepted.
    ///
    /// Grown by the batcher once per accepted body — a retried body not
    /// twice — and read by [`Sink::bytes_written`], the figure
    /// `metrics.snapshot` reports for the sink.
    bytes: Arc<AtomicU64>,

    /// The policy the sink captures under.
    ///
    /// Built from the global detail and the sink's capture list: a record
    /// of a class the list leaves out is refused by [`Sink::accepts`]
    /// before the strip, so it never reaches the wire in any form, and the
    /// recorder strips a copy of every batch to this policy for the sink
    /// alone.
    policy: ContentPolicy,

    /// How long the sink waits on the batcher for an answer.
    ///
    /// The request timeout the client posts under, spent again as the
    /// ceiling on [`Sink::finish_within`]'s wait: a batch still on the
    /// ladder when it runs out is given up under `http_shutdown` rather
    /// than retried past the bound.
    timeout: Duration,

    /// The recorder's bookkeeping without its sender, once the recorder stands.
    ///
    /// The batcher books its own drops and says its own notices through it. A
    /// slot shared with the batcher, set through `set_handle` after the
    /// recorder is spawned and read on every drop; a sink built outside a
    /// recorder leaves it empty and books nothing. The side and not the
    /// handle: a sender kept in a sink outlives every producer, and the
    /// queue would never close on the last handle's drop.
    side: Arc<OnceLock<SinkSide>>,
}

impl HttpSink {
    /// Start the sink on the current runtime, posting to `options.url` with reqwest over rustls.
    ///
    /// # Errors
    ///
    /// [`SinkError::Disabled`] naming the cause when there is no runtime to
    /// run the batcher on, when the URL does not parse, when a configured
    /// header's name or value is not one HTTP can carry — said by the
    /// header's name alone, never its value — or when the client cannot be
    /// built; the binary says the text and skips the sink.
    pub fn spawn(options: &HttpSinkOptions, policy: ContentPolicy) -> Result<Self, SinkError> {
        let runtime = Handle::try_current()
            .map_err(|_| SinkError::Disabled("no tokio runtime for the http sink".to_string()))?;
        let url = reqwest::Url::parse(&options.url).map_err(|err| {
            SinkError::Disabled(format!("the http sink's url does not parse: {err}"))
        })?;
        if let Some(error) = unusable_header(&options.headers) {
            return Err(error);
        }
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(options.timeout_secs))
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|err| {
                SinkError::Disabled(format!("the http sink's client could not be built: {err}"))
            })?;
        let poster = Arc::new(ReqwestPoster { client, url });
        Ok(Self::start(options, policy, poster, &runtime))
    }

    /// Start the sink over `poster` on `runtime`, the pins' entrance.
    ///
    /// The batcher is spawned at once; the outbox stands empty; the handle
    /// is learned through [`Sink::set_handle`] once the recorder stands.
    pub(crate) fn start<P: Poster + 'static>(
        options: &HttpSinkOptions,
        policy: ContentPolicy,
        poster: Arc<P>,
        runtime: &Handle,
    ) -> Self {
        let (tx, rx) = mpsc::channel(COMMANDS);
        let permits = Arc::new(Semaphore::new(OUTBOX_RECORDS));
        let failed = Arc::new(Mutex::new(None));
        let stop_shared = Arc::new(std::sync::Mutex::new(None));
        let bytes = Arc::new(AtomicU64::new(0));
        let side = Arc::new(OnceLock::new());
        let batcher = Batcher {
            held: Vec::new(),
            permits: Vec::new(),
            deadline: None,
            overdue: false,
            flight: None,
            request: None,
            retry_at: None,
            finishing: None,
            stop_by: None,
            stop_shared: Arc::clone(&stop_shared),
            finish_failure: None,
            closing: false,
            poster,
            headers: options.headers.clone(),
            batch_records: options.batch_records.max(1),
            batch_secs: Duration::from_secs(options.batch_secs),
            failed: Arc::clone(&failed),
            bytes: Arc::clone(&bytes),
            side: Arc::clone(&side),
        };
        runtime.spawn(batcher.run(rx));
        Self {
            tx,
            permits,
            failed,
            stop_shared,
            bytes,
            policy,
            timeout: Duration::from_secs(options.timeout_secs),
            side,
        }
    }

    /// The failure a rejection left, as the next call answers it.
    ///
    /// # Errors
    ///
    /// [`SinkError::Disabled`] with the stored text once a rejection
    /// disabled the sink.
    fn failure(&self) -> Result<(), SinkError> {
        match self
            .failed
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
        {
            Some(text) => Err(SinkError::Disabled(text)),
            None => Ok(()),
        }
    }
}

/// The first configured header HTTP cannot carry, as the sink's refusal.
///
/// Checked when the sink is built rather than at the first post: the client
/// keeps an unusable header for `send`, where it would cost every batch its
/// ladder and never disable the sink. The library's words are fixed ones —
/// neither a name's nor a value's bytes — and the refusal spells the
/// header's name alone, so a value is never written, here or in the record
/// the binary makes of a skipped sink.
fn unusable_header(headers: &[(String, String)]) -> Option<SinkError> {
    for (name, value) in headers {
        if let Err(error) = reqwest::header::HeaderName::from_bytes(name.as_bytes()) {
            return Some(SinkError::Disabled(format!(
                "the http sink's header {name:?} is not a header name: {error}"
            )));
        }
        if let Err(error) = reqwest::header::HeaderValue::from_bytes(value.as_bytes()) {
            return Some(SinkError::Disabled(format!(
                "the http sink's header {name} carries a value HTTP cannot take: {error}"
            )));
        }
    }
    None
}

impl Sink for HttpSink {
    /// The sink's name: `http`.
    ///
    /// Every http sink of a run answers to the one name, in notices and in
    /// the byte counts alike.
    fn name(&self) -> &'static str {
        NAME
    }

    /// Whether the policy records the kind: the sink never takes a class it does not capture.
    ///
    /// The sink's own policy, built from the global detail and its capture
    /// list: a record of a class the list leaves out is refused here, before
    /// the strip, and never reaches the wire in any form.
    fn accepts(&self, kind: Kind) -> bool {
        self.policy.records(kind)
    }

    /// Whether the sink refuses `record` for more than its kind.
    ///
    /// What it refuses beyond the kind is the telemetry's own report of this
    /// sink's losses. A `telemetry.sink` notice naming this sink — by its name, which
    /// every http sink of a run answers to — or a `telemetry.dropped`
    /// report carrying a drop this sink booked is refused here, before the
    /// strip. Sent back to a destination that is refusing batches, the
    /// report would be a batch lost in its turn, its loss the next report,
    /// for as long as the destination refuses and the user sends nothing;
    /// every other sink takes the report whole, judging for itself.
    fn refuses(&self, record: &Record) -> bool {
        reports_this_sink(record)
    }

    /// Offer the batch to the outbox, never blocking.
    ///
    /// The permits are taken first, one per record, and a batch that
    /// cannot take its whole worth gives back what it took and is given up
    /// as `http_outbox`, as it is with the command channel full; the
    /// recorder books it — a full outbox is never the session cap's word.
    fn write_batch(&mut self, records: &[Record]) -> Result<(), SinkError> {
        self.failure()?;
        let mut permits = Vec::with_capacity(records.len());
        for _ in 0..records.len() {
            let Ok(permit) = Arc::clone(&self.permits).try_acquire_owned() else {
                drop(permits);
                return Err(SinkError::Dropped {
                    reason: OUTBOX_FULL,
                });
            };
            permits.push(permit);
        }
        match self
            .tx
            .try_send(Command::Records(records.to_vec(), permits))
        {
            Ok(()) => Ok(()),
            Err(TrySendError::Full(Command::Records(_, permits))) => {
                drop(permits);
                Err(SinkError::Dropped {
                    reason: OUTBOX_FULL,
                })
            }
            Err(TrySendError::Closed(_)) => Err(SinkError::Disabled(
                "the http sink's batcher has stopped".to_string(),
            )),
            Err(TrySendError::Full(command)) => {
                drop(command);
                Err(SinkError::Dropped {
                    reason: OUTBOX_FULL,
                })
            }
        }
    }

    /// Nothing to push: the batcher posts on its own clock.
    ///
    /// # Errors
    ///
    /// [`SinkError::Disabled`] once a rejection disabled the sink.
    fn flush(&mut self) -> Result<(), SinkError> {
        self.failure()
    }

    /// Nothing to move: one destination serves every session.
    ///
    /// # Errors
    ///
    /// [`SinkError::Disabled`] once a rejection disabled the sink.
    fn rekey(&mut self, _session: Option<Uuid>) -> Result<(), SinkError> {
        self.failure()
    }

    /// The unbounded finish: the recorder calls [`Self::finish_within`] for this sink.
    ///
    /// Only the failure is checked here.
    ///
    /// # Errors
    ///
    /// [`SinkError::Disabled`] once a rejection disabled the sink.
    fn finish(&mut self) -> Result<(), SinkError> {
        self.failure()
    }

    /// The bytes of the bodies the destination accepted.
    ///
    /// Counted once per accepted body, a retried body not twice: the
    /// figure `metrics.snapshot` reports for the sink.
    fn bytes_written(&self) -> u64 {
        self.bytes.load(Ordering::Relaxed)
    }

    /// The policy the sink captures under: its records leave the machine stripped of everything else.
    ///
    /// Answered with the sink's policy, which is what makes the recorder
    /// strip a copy of every batch for this sink while the file sink's
    /// records stay as the recorder scrubbed them.
    fn export(&self) -> Option<&ContentPolicy> {
        Some(&self.policy)
    }

    /// Whether this sink can lose a batch it has taken, on its own time: `true`.
    ///
    /// The batcher gives batches up when its retries run out or the exit's
    /// bound does, after the recorder counted them written, and books each as a
    /// drop; the recorder reads this answer to shape what its observers write.
    fn may_lose_batches(&self) -> bool {
        true
    }

    /// Learn the recorder's bookkeeping side, for the batcher's drops and notices.
    ///
    /// Set once, by the recorder as it takes its sinks; a second call is
    /// noted and ignored, since the batcher already holds the first.
    fn set_handle(&self, side: SinkSide) {
        if self.side.set(side).is_err() {
            tracing::debug!(target: "dch::telemetry", "the http sink was handed a handle twice");
        }
    }

    /// Post what is held within `bound`, dropping a batch mid-ladder.
    ///
    /// `Finish` hands the batcher the same wait as its budget: a first
    /// attempt in flight — or one the held records start — runs within it,
    /// so a collector that answers in time takes its batch, while a retry
    /// in backoff is preempted, that batch counted under `http_shutdown`,
    /// and an unreachable destination costs an exit nothing beyond the
    /// bound. What is still unposted when the budget runs out is booked
    /// the same way and the batcher answers the budget. The wait is at
    /// most the lesser of `bound` and the request timeout. The deadline is
    /// published and the finish queued under one hold of the publication
    /// lock, marked queued before the lock goes: the batcher never reads a
    /// deadline whose command is not yet in the channel, and a refused send
    /// publishes nothing.
    ///
    /// # Errors
    ///
    /// [`SinkError::Disabled`] once a rejection disabled the sink, or when
    /// the batcher's channel is closed; [`SinkError::Io`] when the channel
    /// is full of batches it has not taken yet, when it did not answer in
    /// time — the budget's own answer included — or when it stopped
    /// without answering; a full channel is a slow batcher, not a stopped
    /// one, and the sink stays in the run — the batcher keeps no deadline
    /// of a finish that never reached it.
    fn finish_within(&mut self, bound: Duration) -> Result<(), SinkError> {
        self.failure()?;
        let budget = bound.min(self.timeout);
        let deadline = std::time::Instant::now()
            .checked_add(budget)
            .unwrap_or_else(|| {
                std::time::Instant::now()
                    .checked_add(std::time::Duration::from_secs(3600))
                    .unwrap_or_else(std::time::Instant::now)
            });
        let (reply, answers) = std_mpsc::channel();
        let mut published = self
            .stop_shared
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *published = Some(Published {
            deadline,
            queued: false,
        });
        if let Err(sent) = self.tx.try_send(Command::Finish(reply, deadline)) {
            *published = None;
            return Err(match sent {
                mpsc::error::TrySendError::Full(_) => SinkError::Io(
                    "the http sink's outbox is full: the batcher has not kept up".to_string(),
                ),
                mpsc::error::TrySendError::Closed(_) => {
                    SinkError::Disabled("the http sink's batcher has stopped".to_string())
                }
            });
        }
        if let Some(published) = published.as_mut() {
            published.queued = true;
        }
        drop(published);
        let remaining = deadline.saturating_duration_since(std::time::Instant::now());
        match answers.recv_timeout(remaining) {
            Ok(result) => result,
            Err(std_mpsc::RecvTimeoutError::Timeout) => Err(SinkError::Io(
                "the http sink did not finish in time".to_string(),
            )),
            Err(std_mpsc::RecvTimeoutError::Disconnected) => Err(SinkError::Io(
                "the http sink's batcher stopped before answering".to_string(),
            )),
        }
    }
}

/// A finish's deadline as the handle published it, and whether it was queued.
///
/// The two facts the batcher needs to stop for a finish it may not yet have
/// read the command of: when to stop, and whether there is a finish to stop
/// for at all.
#[derive(Clone, Copy)]
struct Published {
    /// The deadline the caller took, before the command was sent.
    ///
    /// The same instant the command carries; the batcher judges it on its
    /// own clock, as it does the command's.
    deadline: std::time::Instant,

    /// Whether the finish's command reached the batcher's queue.
    ///
    /// `false` from the publish to the send's answer: the batcher reads a
    /// published deadline as no deadline until then, so a send the outbox
    /// refuses — read by the batcher in the window between the two, with
    /// the budget already spent — books nothing for a finish nobody asked
    /// for, and no later finish inherits its error.
    queued: bool,
}

/// A finish's budget as an installed request reads it: the published deadline and the command's own.
///
/// Copied from the batcher when a request is installed, since the request's
/// future cannot borrow the batcher. The command's own deadline is fixed by
/// then — a finish sets it before it starts the attempt — and the published
/// one is read live, so a finish published between the install and the first
/// poll is honoured on that poll.
#[derive(Clone)]
struct Deadline {
    /// The handle's publication of the finish's deadline, read live.
    ///
    /// Shared with the batcher; a finish published after the request was
    /// installed is seen here on the first poll.
    published: Arc<std::sync::Mutex<Option<Published>>>,

    /// The deadline of the finish command the batcher has read.
    ///
    /// `None` until one was read; a finish sets it before the attempt it
    /// starts, so a request is installed with the final value.
    by: Option<Instant>,
}

impl Deadline {
    /// Whether the budget is spent: a published deadline whose finish was queued, or the command's own, is past.
    ///
    /// Read on the clock each time it is asked, so the copy an installed
    /// request keeps is judged live at its first poll, as the batcher judges
    /// its own before a send.
    fn passed(&self) -> bool {
        let published = self
            .published
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_some_and(|published| {
                published.queued && Instant::now() >= Instant::from_std(published.deadline)
            });
        published || self.by.is_some_and(|at| Instant::now() >= at)
    }
}

/// One request's future: the finish's deadline read on its first poll, before the poster is asked.
///
/// `send` reads the deadline before it installs this future, and the few
/// instructions from there to the first poll are a window a finish's budget
/// can run out in: a batcher resumed on its biased answer branch would begin
/// a POST past the deadline. `None` answers a request that never started —
/// the batcher gives its flight up under `http_shutdown`, as it does any
/// other unfinished work. A request whose first poll came in time is polled
/// on to its answer whatever the clock says afterwards: it started, and its
/// answer is judged as every answer is.
fn started_request<P: Poster + 'static>(
    poster: Arc<P>,
    headers: Vec<(String, String)>,
    body: String,
    deadline: Deadline,
) -> Post {
    Box::pin(async move {
        if deadline.passed() {
            return None;
        }
        Some(poster.post(&headers, &body).await)
    })
}

/// The production poster: one `POST` per attempt, no redirects followed.
///
/// rustls only, the environment's proxies as reqwest reads them, and a
/// redirect treated as the rejection it is — a redirect to another origin
/// would carry the configured headers there.
struct ReqwestPoster {
    client: reqwest::Client,
    url: reqwest::Url,
}

impl Poster for ReqwestPoster {
    fn post<'a>(
        &'a self,
        headers: &'a [(String, String)],
        body: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<Answer, String>> + Send + 'a>> {
        Box::pin(async move {
            let mut request = self
                .client
                .post(self.url.clone())
                .header(reqwest::header::CONTENT_TYPE, CONTENT_TYPE)
                .body(body.to_owned());
            for (name, value) in headers {
                request = request.header(name, value);
            }
            let response = request
                .send()
                .await
                .map_err(|err| err.without_url().to_string())?;
            let status = response.status().as_u16();
            let retry_after = response
                .headers()
                .get(reqwest::header::RETRY_AFTER)
                .and_then(|value| value.to_str().ok())
                .map(ToOwned::to_owned);
            if (200..300).contains(&status) {
                return Ok(Answer {
                    status,
                    retry_after,
                    body: String::new(),
                });
            }
            let mut response = response;
            let mut body = Vec::new();
            while body.len() < BODY_CAP {
                let chunk = match response.chunk().await {
                    Ok(chunk) => chunk,
                    Err(error) => {
                        // The status and its headers are in hand, and are
                        // the verdict: a body that cannot be read whole is
                        // kept as far as it came, since its text is the
                        // diagnostic's and never the judgment's.
                        tracing::debug!(
                            target: "dch::telemetry",
                            %error,
                            status,
                            "a refused answer's body could not be read whole; its status is judged all the same"
                        );
                        break;
                    }
                };
                let Some(chunk) = chunk else {
                    break;
                };
                let room = BODY_CAP.saturating_sub(body.len());
                if let Some(head) = chunk.get(..chunk.len().min(room)) {
                    body.extend_from_slice(head);
                }
            }
            Ok(Answer {
                status,
                retry_after,
                body: String::from_utf8_lossy(&body).into_owned(),
            })
        })
    }
}

/// A batch being sent: its records, its body, and the attempt it is on.
///
/// One flight at a time: records arriving meanwhile wait in the held list,
/// and the flight's body is built once and posted identically on every
/// attempt.
struct Flight {
    /// The records of the batch, for the count when it is given up.
    ///
    /// Kept beside the body so a drop can be booked by count without
    /// parsing anything.
    records: Vec<Record>,

    /// The body as first built, posted identically on every attempt.
    ///
    /// The bytes of an accepted body are what `bytes_written` counts, so a
    /// retried body is counted once; built once so every attempt of a batch
    /// shows the destination the same bytes.
    body: String,

    /// The attempt in flight, one-based.
    ///
    /// Counted against the attempts a batch gets; the ladder's wait is
    /// chosen by the number of the attempt it precedes.
    attempt: u8,

    /// The last status or error the destination answered.
    ///
    /// Spelled into the notice when the batch is given up, so a reader
    /// sees why without the wire.
    last: String,
}

/// The batcher's whole state, owned by its task.
///
/// Held records and their deadline, the flight and its request, the retry
/// timer, the finish being answered, and the shared counters the sink's
/// handle reads.
struct Batcher<P: Poster + 'static> {
    /// Records not yet in a batch attempt.
    ///
    /// Taken a batch's worth at a time when the batch is full or its
    /// interval ends; what piles up behind a flight waits here.
    held: Vec<Record>,

    /// The outbox permits of every record in the batcher's hands.
    ///
    /// One unit each, held and in flight alike; released by the count of a
    /// batch as it is posted or given up.
    permits: Vec<OwnedSemaphorePermit>,

    /// When the held records' interval ends, from the first of them.
    ///
    /// Set when the first record arrives and cleared when the batch leaves,
    /// so a partial batch waits exactly its interval and no longer — save
    /// that an interval ending while a flight stands is owed, and the batch
    /// leaves the moment that flight does. A remainder left behind a batch
    /// that took an owed interval has none left, and gets one of its own.
    deadline: Option<Instant>,

    /// Whether the held records' interval ended behind a flight.
    ///
    /// Set when the deadline fires with a flight in the way, since a past
    /// instant cannot be waited on again without spinning; cleared when the
    /// owed batch starts.
    overdue: bool,

    /// The batch being sent, with its attempt.
    ///
    /// `None` between batches; a flight stands until it is accepted or
    /// given up.
    flight: Option<Flight>,

    /// The request in flight, polled by the loop.
    ///
    /// Taken out of the slot for each `select!` and put back unanswered, so
    /// a command's handler can start a new request without a borrowed
    /// future in the way.
    request: Option<Post>,

    /// When the next attempt of the flight is due.
    ///
    /// The ladder's wait or the honoured `Retry-After`; a finish clears it
    /// with the flight it gives up.
    retry_at: Option<Instant>,

    /// The reply of the `Finish` being answered.
    ///
    /// Set when the command arrives, taken when the batcher answers: the
    /// loop ends once nothing is left to wait for.
    finishing: Option<std_mpsc::Sender<Result<(), SinkError>>>,

    /// When the finish's budget runs out, on the runtime's clock.
    ///
    /// Armed by `Finish` with the wait its caller keeps; the attempts the
    /// finish lets run — a first one in flight, or one the held records
    /// start — are bounded by it, and what is unposted when it fires is
    /// given up under `http_shutdown`. `None` before a finish and after a
    /// closing, which has no caller to keep a budget for.
    stop_by: Option<Instant>,

    /// The finish's deadline as the handle published it, before its command.
    ///
    /// Read wherever a request would start: the command's own `stop_by` is
    /// known only once the command is read, and a response already in hand
    /// is judged first. A deadline whose finish was never queued is read as
    /// no deadline at all.
    stop_shared: Arc<std::sync::Mutex<Option<Published>>>,

    /// An error a failed attempt under a finish left, answered in place of success.
    ///
    /// A finish whose one batch the destination refused is not a durable
    /// finish, whatever remains unposted afterwards: the error is kept until
    /// the batcher answers, and the drain of anything else eligible goes on.
    finish_failure: Option<SinkError>,

    /// The handle dropped without a finish: post what is held and stop.
    ///
    /// The channel closing is a finish nobody waits for; the held records
    /// still get their one attempt.
    closing: bool,

    poster: Arc<P>,
    headers: Vec<(String, String)>,
    batch_records: usize,
    batch_secs: Duration,
    failed: Arc<Mutex<Option<String>>>,
    bytes: Arc<AtomicU64>,
    side: Arc<OnceLock<SinkSide>>,
}

impl<P: Poster + 'static> Batcher<P> {
    /// Run until the handle is dropped or a finish is answered.
    ///
    /// One `select!` over the request in flight, the command channel, the
    /// held records' interval and the retry timer, polled in that order:
    /// an answer already in hand is judged before a queued command is read,
    /// so a rejection and a finish arriving together resolve to the
    /// rejection. A finish keeps a first attempt in flight within its
    /// budget and preempts a retry in backoff; when the budget runs out,
    /// what is unfinished is given up under `http_shutdown` and the finish
    /// answers the budget. A rejection disables the sink and ends the loop,
    /// the finish queued behind it answered with it; the handle dropping is
    /// a finish nobody waits for.
    async fn run(mut self, mut rx: mpsc::Receiver<Command>) {
        loop {
            let mut request = self.request.take();
            let mut answered = false;
            tokio::select! {
                // Biased, the answer first: an answer already in hand is
                // judged before a queued command is read, so a rejection
                // and a finish arriving together resolve to the rejection.
                biased;
                answer = async {
                    match request.as_mut() {
                        Some(request) => request.await,
                        None => std::future::pending().await,
                    }
                }, if request.is_some() => {
                    answered = true;
                    match answer {
                        Some(answer) => self.on_answer(answer),
                        None => self.give_up_for_the_deadline(),
                    }
                },
                command = rx.recv(), if self.finishing.is_none() && !self.closing => match command {
                    None => {
                        self.closing = true;
                        if let Some(flight) = self.flight.take() {
                            self.note(SHUTDOWN, &flight);
                        }
                        request = None;
                        self.retry_at = None;
                        self.start_attempt();
                    }
                    Some(Command::Records(records, permits)) => {
                        self.held.extend(records);
                        self.permits.extend(permits);
                        self.deadline.get_or_insert_with(|| later(self.batch_secs));
                        if self.held.len() >= self.batch_records {
                            self.start_attempt();
                        }
                    }
                    Some(Command::Finish(reply, deadline)) => {
                        self.finishing = Some(reply);
                        self.stop_by = Some(Instant::from_std(deadline));
                        if self.flight.is_some() && request.is_none() {
                            if let Some(flight) = self.flight.take() {
                                if !flight.last.is_empty() {
                                    self.finish_failure.get_or_insert_with(|| {
                                        SinkError::Io(format!(
                                            "the http sink's finish left a batch unposted: {}",
                                            flight.last
                                        ))
                                    });
                                }
                                self.note(SHUTDOWN, &flight);
                            }
                            self.retry_at = None;
                        }
                        self.start_attempt();
                    }
                },
                () = tokio::time::sleep_until(self.deadline.unwrap_or_else(Instant::now)), if self.deadline.is_some() => {
                    self.deadline = None;
                    self.overdue = self.flight.is_some() && !self.held.is_empty();
                    self.start_attempt();
                },
                () = tokio::time::sleep_until(self.retry_at.unwrap_or_else(Instant::now)), if self.retry_at.is_some() => {
                    self.retry_at = None;
                    self.send();
                },
                () = tokio::time::sleep_until(self.stop_by.unwrap_or_else(Instant::now)), if self.stop_by.is_some() => {
                    // The finish's budget ran out with an attempt still
                    // pending: the request is dropped with this return, and
                    // everything unfinished is booked under `http_shutdown`.
                    self.stop_by = None;
                    if let Some(flight) = self.flight.take() {
                        self.note(SHUTDOWN, &flight);
                    }
                    let held = std::mem::take(&mut self.held);
                    self.book(SHUTDOWN, &held);
                    self.retry_at = None;
                    self.answer(Err(SinkError::Io(
                        "the http sink's finish ran out of its budget with records unposted"
                            .to_string(),
                    )));
                    return;
                },
            }
            if !answered && self.request.is_none() {
                self.request = request;
            }
            let failure = self
                .failed
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone();
            if let Some(text) = failure {
                self.give_up_all(REJECTED, &mut rx);
                self.answer(Err(SinkError::Disabled(text)));
                return;
            }
            if (self.finishing.is_some() || self.closing)
                && self.request.is_none()
                && self.retry_at.is_none()
                && self.held.is_empty()
            {
                let failure = self.finish_failure.take();
                self.answer(failure.map_or(Ok(()), Err));
                return;
            }
        }
    }

    /// Start the held records when they fill a batch, or owe an interval, and no flight stands.
    ///
    /// Records that arrived while a batch was in flight are a full batch the
    /// moment that flight ends; a partial one still waits for its interval,
    /// unless that interval ended behind the flight — then it is owed, and
    /// leaves at once. The next flight starts when its turn has come. During
    /// the run: when the held records make a batch, or the interval they share
    /// is spent. Under a finish or a closing: after every
    /// completed attempt, a partial batch included — the batcher is on its
    /// way out, and a partial batch left to wait for an interval longer
    /// than the shutdown's bound would be dropped while the destination
    /// stood ready to take it.
    fn start_if_full(&mut self) {
        let draining = self.finishing.is_some() || self.closing;
        if draining || self.held.len() >= self.batch_records || self.overdue {
            self.start_attempt();
        }
    }

    /// Move the held records into a flight and send its first attempt.
    ///
    /// One batch's worth at most; a flight already in flight leaves them
    /// waiting. What remains behind the batch is a partial batch of its
    /// own: it keeps the interval it shares with the batch that left, and
    /// when that was spent behind a flight, it gets a fresh one from here,
    /// so it never waits with no timer for a record that may not come.
    fn start_attempt(&mut self) {
        if self.flight.is_some() || self.held.is_empty() {
            return;
        }
        if self.stop_passed() {
            self.give_up_for_the_deadline();
            return;
        }
        let take = self.held.len().min(self.batch_records);
        let records: Vec<Record> = self.held.drain(..take).collect();
        self.overdue = false;
        if self.held.is_empty() {
            self.deadline = None;
        } else {
            self.deadline.get_or_insert_with(|| later(self.batch_secs));
        }
        let body = body_of(&records);
        self.flight = Some(Flight {
            records,
            body,
            attempt: 1,
            last: String::new(),
        });
        self.send();
    }

    /// The finish's budget as a request reads it.
    ///
    /// The batcher's own reading, and the copy an installed request keeps
    /// from its install to its first poll ([`started_request`]).
    fn deadline(&self) -> Deadline {
        Deadline {
            published: Arc::clone(&self.stop_shared),
            by: self.stop_by,
        }
    }

    /// Whether a finish's budget is spent, published or read.
    ///
    /// The handle publishes the deadline before it queues the finish, so a
    /// batcher that has not yet read the command still knows the budget;
    /// once the command is read, its own copy is the same instant.
    fn stop_passed(&self) -> bool {
        self.deadline().passed()
    }

    /// Give up everything unfinished as a finish's budget ran out.
    ///
    /// The flight and the held records are booked under `http_shutdown`,
    /// and the finish — read or still queued — is kept an error to answer.
    fn give_up_for_the_deadline(&mut self) {
        let flight = self.flight.take();
        let held = std::mem::take(&mut self.held);
        if flight.is_none() && held.is_empty() {
            return;
        }
        if let Some(flight) = flight {
            self.note(SHUTDOWN, &flight);
        }
        let unposted = u64::try_from(held.len()).unwrap_or(u64::MAX);
        self.book(SHUTDOWN, &held);
        self.retry_at = None;
        self.finish_failure.get_or_insert_with(|| {
            SinkError::Io(format!(
                "the http sink's finish ran out of its budget with {unposted} records unposted"
            ))
        });
    }

    /// Send the flight's next attempt.
    ///
    /// The request future stands on owned copies of the headers and the
    /// body, so it outlives the iteration that made it, and reads the finish's
    /// deadline again on its first poll ([`started_request`]): the budget can
    /// run out in the few instructions between this check and that poll.
    fn send(&mut self) {
        let Some(flight) = self.flight.as_ref() else {
            return;
        };
        let deadline = self.deadline();
        if deadline.passed() {
            self.give_up_for_the_deadline();
            return;
        }
        let poster = Arc::clone(&self.poster);
        let headers = self.headers.clone();
        let body = flight.body.clone();
        self.request = Some(started_request(poster, headers, body, deadline));
    }

    /// Judge one attempt's answer.
    ///
    /// Accepted: the bytes count and the flight ends. After a finish or a
    /// closing, a failed attempt is given up at once under `http_shutdown`,
    /// with no ladder. A rejection — every
    /// 4xx but 429, and every 3xx, since a redirect is never followed —
    /// disables the sink with the status and the body's first 200 bytes, every
    /// configured header value taken out of them first, and the next call the
    /// recorder makes reports it. Everything else retries on the ladder,
    /// honouring a numeric `Retry-After` up to its cap, and the last
    /// attempt's failure gives the batch up: booked under
    /// `http_retry_exhausted` and said in one `telemetry.sink` record.
    fn on_answer(&mut self, answer: Result<Answer, String>) {
        let Some(flight) = self.flight.as_mut() else {
            return;
        };
        match answer {
            Ok(answer) if (200..300).contains(&answer.status) => {
                self.bytes.fetch_add(
                    u64::try_from(flight.body.len()).unwrap_or(u64::MAX),
                    Ordering::Relaxed,
                );
                let count = flight.records.len();
                self.flight = None;
                self.release(count);
                self.start_if_full();
            }
            Ok(answer) if answer.status == 429 || answer.status >= 500 => {
                flight.last = format!("status {}", answer.status);
                let retry_after = retry_after(answer.retry_after.as_deref());
                self.retry_or_drop(retry_after);
            }
            Ok(answer) => {
                let text = format!(
                    "{} {}",
                    answer.status,
                    without_header_values(&self.headers, head_of(&answer.body))
                );
                flight.last.clone_from(&text);
                *self
                    .failed
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(text);
            }
            Err(error) => {
                flight.last = format!("transport error: {error}");
                self.retry_or_drop(None);
            }
        }
    }

    /// Retry the flight after `retry_after` or the ladder's next wait, or give it up on its last attempt.
    ///
    /// A finish or a closing gets no retry from here: an attempt that fails
    /// under one is given up at once under the shutdown's reason, so an
    /// exit never waits the ladder out.
    fn retry_or_drop(&mut self, retry_after: Option<Duration>) {
        let Some(flight) = self.flight.as_mut() else {
            return;
        };
        if self.finishing.is_some() || self.closing || flight.attempt >= ATTEMPTS {
            if let Some(flight) = self.flight.take() {
                let reason = if self.finishing.is_some() || self.closing {
                    SHUTDOWN
                } else {
                    RETRY_EXHAUSTED
                };
                if self.finishing.is_some() && !flight.last.is_empty() {
                    self.finish_failure.get_or_insert_with(|| {
                        SinkError::Io(format!(
                            "the http sink's finish left a batch unposted: {}",
                            flight.last
                        ))
                    });
                }
                self.note(reason, &flight);
            }
            self.start_if_full();
            return;
        }
        let ladder = BACKOFF
            .get(usize::from(flight.attempt.saturating_sub(1)))
            .copied()
            .unwrap_or(*BACKOFF.last().unwrap_or(&Duration::from_secs(4)));
        flight.attempt = flight.attempt.saturating_add(1);
        self.retry_at = Some(later(retry_after.unwrap_or(ladder)));
    }

    /// Give up everything in the batcher's hands under `reason`.
    ///
    /// That is the flight, the held records, and the commands still queued
    /// behind them. A rejection's path: the sink took these records and the destination
    /// refused them, so each is booked before the loop ends — a count the
    /// recorder accepted must not vanish with the task that held it.
    ///
    /// Admission is closed first, and the drain follows: a writer that
    /// passed the sink's failure check before the rejection and sends after
    /// the close gets `Closed` for its command, an error it answers itself,
    /// and one that sent before it is in the channel for the drain to book.
    /// No record the sink accepted is lost unbooked, whatever the timing.
    fn give_up_all(&mut self, reason: &'static str, rx: &mut mpsc::Receiver<Command>) {
        rx.close();
        if let Some(flight) = self.flight.take() {
            self.note(reason, &flight);
        }
        let held = std::mem::take(&mut self.held);
        self.book(reason, &held);
        self.deadline = None;
        self.retry_at = None;
        self.request = None;
        while let Ok(command) = rx.try_recv() {
            match command {
                Command::Records(records, permits) => {
                    self.permits.extend(permits);
                    self.book(reason, &records);
                }
                // A finish queued behind the rejection is answered with the
                // rejection, not left to time out as a stopped batcher.
                Command::Finish(reply, _) => {
                    if self.finishing.is_none() {
                        self.finishing = Some(reply);
                    }
                }
            }
        }
    }

    /// Book `records` given up under `reason`, their permits released.
    ///
    /// For records the batcher held outside a flight — the held list, or a
    /// command still queued — so the rejection's accounting covers them the
    /// way [`note`](Self::note) covers a flight; nothing is booked for no
    /// records.
    fn book(&mut self, reason: &'static str, records: &[Record]) {
        if records.is_empty() {
            return;
        }
        self.release(records.len());
        if let Some(side) = self.side.get() {
            side.note_drop(reason, u64::try_from(records.len()).unwrap_or(u64::MAX));
        }
    }

    /// Give `flight` up under `reason`: release its permits, book its records, and say it once.
    ///
    /// It is said once when the retries ran out. The count reaches the recorder
    /// through the sink's side of the handle, into the dropped total and the
    /// reason's slot for the next drop report; only the exhausted ladder is
    /// said as a `telemetry.sink` record, since a finish's drops are the exit's
    /// own business and a rejection is said by every call after it.
    fn note(&mut self, reason: &'static str, flight: &Flight) {
        let count = u64::try_from(flight.records.len()).unwrap_or(u64::MAX);
        self.release(flight.records.len());
        if let Some(side) = self.side.get() {
            side.note_drop(reason, count);
            if reason == RETRY_EXHAUSTED {
                let recorded = side.record(Parts {
                    kind: Kind::TelemetrySink,
                    turn: None,
                    call_id: None,
                    span: None,
                    data: json!({
                        "sink": NAME,
                        "event": "dropped",
                        "error": format!("{} attempts, last {}", flight.attempt, flight.last),
                    }),
                });
                let _ = recorded;
            }
        }
    }

    /// Give `count` permits back: a batch's worth, as the batch leaves.
    ///
    /// Every permit in the pool is one record's unit, so the pool shrinks
    /// by exactly the records that left.
    fn release(&mut self, count: usize) {
        let kept = self.permits.len().saturating_sub(count);
        self.permits.truncate(kept);
    }

    /// Answer the finish if one waits.
    ///
    /// The recorder's caller may have stopped waiting first; its reply
    /// channel is gone by then and nothing is lost.
    fn answer(&mut self, result: Result<(), SinkError>) {
        if let Some(reply) = self.finishing.take()
            && reply.send(result).is_err()
        {
            tracing::debug!(target: "dch::telemetry", "the http sink's finish was not waited for");
        }
    }
}

/// The body of a batch: one record per line, in `seq` order within it.
///
/// The envelope serialized as the file sink writes it, after the export
/// strip; a record that cannot serialize is left out rather than failing
/// the batch.
fn body_of(records: &[Record]) -> String {
    let mut body = String::new();
    for record in records {
        if let Ok(line) = serde_json::to_string(record) {
            body.push_str(&line);
            body.push('\n');
        }
    }
    body
}

/// The placeholder a configured header value leaves in a rejection's text.
///
/// The redactor's own spelling, so a reader of the failure tells a value
/// withheld by the sink from the destination's words.
const HEADER_VALUE_REDACTED: &str = "[REDACTED:header]";

/// A rejection's body head with every configured header value taken out.
///
/// A collector that refuses a batch may echo the request back in its body,
/// a configured credential among it as bare text — the shape none of the
/// redactor's patterns knows, since they read by kind and never by the
/// configuration. Each header's value is replaced whole, and the credential
/// a scheme precedes — the key in `Bearer <key>` — on its own too, since
/// that is the part a collector echoes without its scheme. The status is
/// never touched: it is the batcher's, not the body's.
fn without_header_values(headers: &[(String, String)], head: String) -> String {
    let mut text = head;
    for (_, value) in headers {
        let bare = value.split_once(' ').map_or("", |(_, bare)| bare);
        for part in [value.as_str(), bare] {
            if !part.is_empty() {
                text = text.replace(part, HEADER_VALUE_REDACTED);
            }
        }
    }
    text
}

/// The first 200 bytes of a body, as text, with no trailing newline.
///
/// Cut on a character boundary, so a multi-byte status page never panics
/// the batcher.
fn head_of(body: &str) -> String {
    let mut end = body.len().min(200);
    while end > 0 && !body.is_char_boundary(end) {
        end = end.saturating_sub(1);
    }
    body.get(..end).unwrap_or_default().trim_end().to_owned()
}

/// Whether `record` is the telemetry's own report of a loss this sink booked.
///
/// A notice naming it, or a drop report carrying one of its reasons.
fn reports_this_sink(record: &Record) -> bool {
    fn reason(drop: &Value) -> Option<&str> {
        drop.get("reason").and_then(Value::as_str)
    }
    match record.kind {
        Kind::TelemetrySink => record.data.get("sink").and_then(Value::as_str) == Some(NAME),
        Kind::TelemetryDropped => record
            .data
            .get("drops")
            .and_then(Value::as_array)
            .is_some_and(|drops| {
                drops
                    .iter()
                    .any(|drop| reason(drop).is_some_and(|reason| OWN_REASONS.contains(&reason)))
            }),
        _ => false,
    }
}

/// A numeric `Retry-After` in seconds, capped; anything else ignored.
///
/// Only the seconds form: an HTTP-date would need the wall clock, and the
/// ladder's wait serves as well.
fn retry_after(header: Option<&str>) -> Option<Duration> {
    let seconds: u64 = header?.trim().parse().ok()?;
    Some(Duration::from_secs(seconds).min(RETRY_AFTER_CAP))
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::time::{Duration, Instant as StdInstant};

    use serde_json::{Value, json};
    use tokio::runtime::Handle;

    use super::*;
    use crate::config::{Capture, Detail, TelemetryOptions};
    use crate::handle::Closing;
    use crate::recorder::Recorder;
    use crate::test_support::{
        ManualClock, RecordingSink, Scripted, ScriptedPoster, ScriptedServer, Serve, SharedSink,
    };

    /// Options posting to `url`, batching at `batch_records` or `batch_secs`.
    fn options(url: &str, batch_records: usize, batch_secs: u64) -> HttpSinkOptions {
        HttpSinkOptions {
            url: url.to_owned(),
            headers: vec![("X-Test".to_owned(), "yes".to_owned())],
            batch_records,
            batch_secs,
            timeout_secs: 10,
            ..HttpSinkOptions::default()
        }
    }

    /// The policy of a sink capturing nothing: metadata only.
    fn policy() -> ContentPolicy {
        ContentPolicy {
            detail: Detail::Full,
            capture: [Capture::Responses].into_iter().collect(),
        }
    }

    /// `n` records, `seq` 1 through `n`.
    fn records(n: u64) -> Vec<Record> {
        (1..=n)
            .map(|seq| {
                Record::stamped(
                    Parts {
                        kind: Kind::TurnEnd,
                        turn: None,
                        call_id: None,
                        span: None,
                        data: json!({ "n": seq }),
                    },
                    seq,
                    chrono::DateTime::<chrono::Utc>::from_timestamp(0, 0).expect("a time"),
                    0,
                    None,
                )
            })
            .collect()
    }

    /// A sink over `poster` on the current runtime.
    fn start<P: Poster + 'static>(poster: Arc<P>, options: &HttpSinkOptions) -> HttpSink {
        HttpSink::start(options, policy(), poster, &Handle::current())
    }

    /// Let the batcher take everything offered and answer what answers at
    /// once.
    async fn settle() {
        for _ in 0..64 {
            tokio::task::yield_now().await;
        }
    }

    /// The bodies on the wire so far.
    fn bodies(poster: &ScriptedPoster) -> Vec<String> {
        poster.bodies()
    }

    /// The lines of each body.
    fn lines(body: &str) -> Vec<u64> {
        body.lines()
            .map(|line| {
                serde_json::from_str::<Value>(line).expect("a record per line")["seq"]
                    .as_u64()
                    .expect("a seq")
            })
            .collect()
    }

    /// When each post was asked for, relative to the first.
    fn offsets(poster: &ScriptedPoster) -> Vec<Duration> {
        let stamps = poster.stamps();
        let first = stamps.first().copied().expect("posted once at least");
        stamps.iter().map(|at| at.duration_since(first)).collect()
    }

    /// A recorder over a local sink and `http`, its handle handed to the
    /// sink by the recorder itself.
    fn recorder_over(
        http: HttpSink,
    ) -> (
        crate::handle::TelemetryHandle,
        Arc<RecordingSink>,
        ManualClock,
        Option<std::thread::JoinHandle<()>>,
    ) {
        let (clock, control) = ManualClock::shared();
        let local = Arc::new(RecordingSink::new("local"));
        let options = TelemetryOptions {
            policy: ContentPolicy::with_default_capture(Detail::Full),
            flush_ms: 1,
            ..TelemetryOptions::defaults()
        };
        let (handle, join) = Recorder::spawn_for_test(
            &options,
            vec![Box::new(SharedSink(Arc::clone(&local))), Box::new(http)],
            clock,
            None,
        );
        (handle, local, control, join)
    }

    /// The last drop report the local sink took.
    fn drops_report(local: &RecordingSink) -> Value {
        local
            .records()
            .into_iter()
            .rfind(|record| record.kind == Kind::TelemetryDropped)
            .expect("a drop report")
            .data
    }

    #[tokio::test(start_paused = true)]
    async fn http_sink_posts_batches_of_records_as_ndjson() {
        // Thirty records in three batches of ten: three posts, each body ten
        // lines in `seq` order, the whole set 1 through 30 in arrival order,
        // and the configured header on every one.
        let poster = ScriptedPoster::new(vec![Scripted::status(200); 3]);
        let mut sink = start(Arc::clone(&poster), &options("http://127.0.0.1:1/", 10, 60));
        let all = records(30);
        for batch in all.chunks(10) {
            sink.write_batch(batch).expect("taken into the outbox");
        }
        settle().await;
        let sent = bodies(&poster);
        assert_eq!(
            sent.len(),
            3,
            "three posts, line counts {:?}: {sent:?}",
            sent.iter()
                .map(|body| body.lines().count())
                .collect::<Vec<_>>()
        );
        let seqs: Vec<u64> = sent.iter().flat_map(|body| lines(body)).collect();
        assert_eq!(seqs, (1..=30).collect::<Vec<_>>(), "1 through 30, in order");
        assert!(sent.iter().all(|body| body.lines().count() == 10));
        assert_eq!(
            poster.headers(),
            vec![("X-Test".to_owned(), "yes".to_owned())],
            "the configured headers"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn http_sink_flushes_when_the_interval_passes() {
        // Three records under the batch size wait for the interval: nothing
        // at 4.9 s, one post at 5.0 s with three lines — the timer runs from
        // the first record, not before it.
        let poster = ScriptedPoster::new(vec![Scripted::status(200)]);
        let mut sink = start(Arc::clone(&poster), &options("http://127.0.0.1:1/", 100, 5));
        sink.write_batch(&records(3))
            .expect("taken into the outbox");
        settle().await;
        assert!(
            bodies(&poster).is_empty(),
            "not on the write: {:?}",
            bodies(&poster)
        );
        tokio::time::sleep(Duration::from_millis(4_900)).await;
        assert!(bodies(&poster).is_empty(), "not before the interval");
        tokio::time::sleep(Duration::from_millis(200)).await;
        settle().await;
        let sent = bodies(&poster);
        assert_eq!(sent.len(), 1, "one post at the interval: {sent:?}");
        assert_eq!(lines(&sent[0]), vec![1, 2, 3]);
    }

    #[tokio::test(start_paused = true)]
    async fn http_sink_retries_a_503_then_succeeds() {
        // A 503 then a 200: two posts half a second of paused time apart, the
        // bodies identical, and the bytes counted once, for the body the
        // destination accepted.
        let poster = ScriptedPoster::new(vec![Scripted::status(503), Scripted::status(200)]);
        let mut sink = start(Arc::clone(&poster), &options("http://127.0.0.1:1/", 2, 60));
        sink.write_batch(&records(2))
            .expect("taken into the outbox");
        settle().await;
        assert_eq!(bodies(&poster).len(), 1, "the first attempt");
        tokio::time::sleep(Duration::from_millis(600)).await;
        settle().await;
        let sent = bodies(&poster);
        assert_eq!(sent.len(), 2, "the retry: {sent:?}");
        assert_eq!(sent[0], sent[1], "the same body");
        assert_eq!(
            offsets(&poster)[1],
            Duration::from_millis(500),
            "the ladder's first wait"
        );
        assert_eq!(sink.bytes_written(), sent[0].len() as u64, "counted once");
    }

    #[tokio::test]
    async fn a_header_http_cannot_carry_skips_the_sink_by_name_and_never_by_value() {
        // A value with a newline in it — a token read from a file that kept
        // its last line — refuses the sink when it is built, by the header's
        // name and the library's fixed words; the value is in no word of the
        // refusal, and a name HTTP cannot take is refused the same way.
        let policy = ContentPolicy::with_default_capture(Detail::Full);
        let mut options = options("https://collector.example/v1/events", 10, 5);
        options.headers = vec![(
            "Authorization".to_owned(),
            "sk-live-secret-part\n".to_owned(),
        )];
        let Err(error) = HttpSink::spawn(&options, policy.clone()) else {
            panic!("a value HTTP cannot carry does not start a sink");
        };
        let SinkError::Disabled(text) = error else {
            panic!("the refusal disables: {error:?}");
        };
        assert!(
            text.contains("Authorization"),
            "named by its header: {text}"
        );
        assert!(
            !text.contains("secret-part"),
            "the value is in no word of it: {text}"
        );
        options.headers = vec![("bad name".to_owned(), "token".to_owned())];
        let Err(error) = HttpSink::spawn(&options, policy) else {
            panic!("a name HTTP cannot take does not start a sink");
        };
        let SinkError::Disabled(text) = error else {
            panic!("the refusal disables: {error:?}");
        };
        assert!(text.contains("bad name"), "named by its header: {text}");
    }

    #[tokio::test]
    async fn http_sink_posts_to_a_real_listener() {
        // The real poster against a local listener, real time: two posts for
        // four records in batches of two, each with the content type and a
        // right `Content-Length`, each body two lines.
        let server = ScriptedServer::start(vec![Serve::status(200); 2]);
        let mut sink = HttpSink::spawn(&options(&server.url(), 2, 60), policy()).expect("started");
        sink.write_batch(&records(2))
            .expect("taken into the outbox");
        sink.write_batch(&records(2)[..]).expect("taken");
        let deadline = StdInstant::now() + Duration::from_secs(3);
        while server.requests().len() < 2 && StdInstant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let taken = server.requests();
        assert_eq!(taken.len(), 2, "two posts: {taken:?}");
        for served in &taken {
            assert_eq!(served.method, "POST");
            assert_eq!(served.path, "/");
            let header = |name: &str| {
                served
                    .headers
                    .iter()
                    .find(|(key, _)| key.eq_ignore_ascii_case(name))
                    .map(|(_, value)| value.clone())
            };
            assert_eq!(
                header("content-type").as_deref(),
                Some("application/x-ndjson")
            );
            assert_eq!(
                header("x-test").as_deref(),
                Some("yes"),
                "the configured header"
            );
            assert_eq!(
                header("content-length").and_then(|value| value.parse::<usize>().ok()),
                Some(served.body.len()),
                "the length is the body's"
            );
            assert_eq!(served.body.lines().count(), 2);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn http_sink_honours_a_numeric_retry_after_thirty_seconds() {
        // A 503 with `Retry-After: 90` holds the retry to the cap, thirty
        // seconds, in place of the ladder's half second; `Retry-After: 2`
        // holds it to two seconds.
        for (header, at) in [("90", 30_000_u64), ("2", 2_000)] {
            let poster = ScriptedPoster::new(vec![
                Scripted::status(503).retry_after(header),
                Scripted::status(200),
            ]);
            let mut sink = start(Arc::clone(&poster), &options("http://127.0.0.1:1/", 1, 60));
            sink.write_batch(&records(1))
                .expect("taken into the outbox");
            settle().await;
            assert_eq!(bodies(&poster).len(), 1, "the first attempt");
            tokio::time::sleep(Duration::from_millis(at - 100)).await;
            assert_eq!(bodies(&poster).len(), 1, "not before the header's seconds");
            tokio::time::sleep(Duration::from_millis(200)).await;
            settle().await;
            assert_eq!(
                bodies(&poster).len(),
                2,
                "the retry after {at} ms: {:?}",
                offsets(&poster)
            );
            assert_eq!(
                offsets(&poster)[1],
                Duration::from_millis(at),
                "honoured, capped at thirty"
            );
        }
    }

    /// One metadata record through the handle.
    fn note(handle: &crate::handle::TelemetryHandle) {
        let _recorded = handle.record(crate::record::Parts {
            kind: Kind::TurnEnd,
            turn: None,
            call_id: None,
            span: None,
            data: json!({}),
        });
    }

    /// Let the recorder dispatch what it holds: its clock moves past the
    /// flush, and the batcher runs.
    async fn flush(control: &ManualClock) {
        control.advance_nanos(2_000_000);
        // The recorder is a thread of its own, woken by its tick: real time
        // for it to dispatch, then the runtime's for the batcher.
        std::thread::sleep(Duration::from_millis(80));
        settle().await;
    }

    /// Real time and the runtime's turns until the batcher has posted `n`
    /// bodies.
    async fn wait_posted(poster: &ScriptedPoster, n: usize) {
        for _ in 0..300 {
            std::thread::sleep(Duration::from_millis(10));
            settle().await;
            if poster.bodies().len() >= n {
                break;
            }
        }
    }

    /// The finish's answer, waited for with the runtime turning.
    ///
    /// Real time bounds the wait — a paused clock never fires a timer — and
    /// each turn lets the batcher run, so a thread delayed by the OS delays
    /// the answer without failing the pin.
    async fn finish_answered(
        done_rx: &std_mpsc::Receiver<Result<(), SinkError>>,
    ) -> Result<(), SinkError> {
        let started = std::time::Instant::now();
        loop {
            if let Ok(outcome) = done_rx.try_recv() {
                return outcome;
            }
            assert!(
                started.elapsed() < Duration::from_secs(10),
                "the finish answered while the runtime was turning"
            );
            tokio::task::yield_now().await;
        }
    }

    /// Real time and the runtime's turns until a finish is published and queued.
    ///
    /// The publication shows `queued` only once its command is in the
    /// channel, so a test that then moves the clock knows the deadline it
    /// moves past is the batcher's.
    async fn finish_published(stop_shared: &Arc<std::sync::Mutex<Option<Published>>>) {
        let started = std::time::Instant::now();
        while !stop_shared
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
            .is_some_and(|published| published.queued)
        {
            assert!(
                started.elapsed() < Duration::from_secs(10),
                "the finish was published and queued"
            );
            tokio::task::yield_now().await;
        }
    }

    /// Real time and the runtime's turns until the outbox has room for a finish.
    async fn outbox_drained(sink: &HttpSink) {
        let started = std::time::Instant::now();
        while sink.tx.capacity() < COMMANDS {
            assert!(
                started.elapsed() < Duration::from_secs(10),
                "the batcher drained the outbox"
            );
            tokio::task::yield_now().await;
        }
    }

    /// A caller running off the runtime — a recorder thread's shape — is
    /// given real time and the runtime its turns until it is done, then
    /// asked for its answer: joining first would starve the batcher.
    async fn join_after<T: Send + 'static>(caller: std::thread::JoinHandle<T>) -> T {
        for _ in 0..300 {
            std::thread::sleep(Duration::from_millis(10));
            settle().await;
            if caller.is_finished() {
                break;
            }
        }
        caller.join().expect("the caller returns")
    }

    /// The records of one kind the local sink took.
    fn of_kind(local: &RecordingSink, kind: Kind) -> Vec<Record> {
        local
            .records()
            .into_iter()
            .filter(|record| record.kind == kind)
            .collect()
    }

    #[tokio::test(start_paused = true)]
    async fn http_sink_drops_a_batch_after_the_last_retry_and_counts_it() {
        // Five 503s: five posts at the ladder's times, then the batch is
        // given up — booked under `http_retry_exhausted` with its size, said
        // in one `telemetry.sink` record — and the next batch is posted,
        // since the sink stayed in the run.
        let poster = ScriptedPoster::new(
            [Scripted::status(503); 5]
                .into_iter()
                .chain([Scripted::status(200)])
                .collect(),
        );
        let sink = start(Arc::clone(&poster), &options("http://127.0.0.1:1/", 3, 60));
        let (handle, local, control, join) = recorder_over(sink);
        for _ in 0..3 {
            note(&handle);
        }
        flush(&control).await;
        assert_eq!(bodies(&poster).len(), 1, "the first attempt");
        tokio::time::sleep(Duration::from_secs(8)).await;
        settle().await;
        let offsets = offsets(&poster);
        assert_eq!(
            offsets,
            vec![
                Duration::ZERO,
                Duration::from_millis(500),
                Duration::from_millis(1_500),
                Duration::from_millis(3_500),
                Duration::from_millis(7_500),
            ],
            "five attempts on the ladder: {offsets:?}"
        );
        flush(&control).await;
        let notices = of_kind(&local, Kind::TelemetrySink)
            .into_iter()
            .filter(|record| record.data["event"] == json!("dropped"))
            .collect::<Vec<_>>();
        assert_eq!(
            notices.len(),
            1,
            "said once: {:?}",
            of_kind(&local, Kind::TelemetrySink)
        );
        assert_eq!(notices[0].data["sink"], json!("http"));
        assert!(
            notices[0].data["error"]
                .as_str()
                .unwrap_or_default()
                .contains("5 attempts, last status 503"),
            "{:?}",
            notices[0].data
        );
        for _ in 0..3 {
            note(&handle);
        }
        flush(&control).await;
        tokio::time::sleep(Duration::from_millis(100)).await;
        settle().await;
        assert_eq!(
            bodies(&poster).len(),
            6,
            "the next batch posted: the sink stayed in the run"
        );
        let _report = handle.shutdown(Duration::from_secs(5));
        drop(join);
        assert_eq!(
            drops_report(&local)["drops"],
            json!([{ "reason": "http_retry_exhausted", "count": 3 }]),
            "booked with its size: {:?}",
            of_kind(&local, Kind::TelemetryDropped)
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_sink_is_never_sent_the_report_of_its_own_loss() {
        // A destination refusing everything, batches of one: the batch's
        // five attempts, then the `telemetry.sink` notice and the drop
        // report that follow. Both reach the local sink and neither goes
        // back to the http sink, so the posts stop at five. Sent back, each
        // report would be a batch lost in its turn, its loss the next
        // report, for as long as the destination refuses and the user
        // sends nothing.
        let poster = ScriptedPoster::new(vec![Scripted::status(503); 40]);
        let sink = start(Arc::clone(&poster), &options("http://127.0.0.1:1/", 1, 60));
        let (handle, local, control, join) = recorder_over(sink);
        note(&handle);
        flush(&control).await;
        assert_eq!(bodies(&poster).len(), 1, "the first attempt");
        tokio::time::sleep(Duration::from_secs(8)).await;
        settle().await;
        flush(&control).await;
        let notices = of_kind(&local, Kind::TelemetrySink);
        assert_eq!(
            notices.len(),
            1,
            "the local sink takes the notice: {notices:?}"
        );
        assert_eq!(
            notices[0].data["sink"],
            json!("http"),
            "{:?}",
            notices[0].data
        );
        tokio::time::sleep(Duration::from_secs(60)).await;
        flush(&control).await;
        tokio::time::sleep(Duration::from_secs(8)).await;
        settle().await;
        assert_eq!(
            bodies(&poster).len(),
            5,
            "the ladder, and nothing of the reports: a minute on, still five: {:?}",
            offsets(&poster)
        );
        assert_eq!(
            drops_report(&local)["drops"],
            json!([{ "reason": "http_retry_exhausted", "count": 1 }]),
            "and the local sink takes the drop report, the sink's loss in it: {:?}",
            of_kind(&local, Kind::TelemetryDropped)
        );
        let _report = handle.shutdown(Duration::from_secs(5));
        drop(join);
    }

    #[tokio::test(start_paused = true)]
    async fn a_rejection_echoing_a_configured_credential_keeps_it_out_of_its_text() {
        // The collector refuses the batch and echoes the request's headers
        // back in its body as bare text — a key in no pattern's shape. The
        // failure names the status and the body's other words, each
        // configured value — whole, and the key its scheme precedes — in
        // the redactor's placeholder.
        let poster = ScriptedPoster::new(vec![Scripted::status(403).body(
            "rejected: Authorization=Bearer hunter2-token, key sk-live-0123456789, \
             tenant acme-prod (hunter2-token)",
        )]);
        let mut configured = options("http://127.0.0.1:1/", 1, 60);
        configured.headers = vec![
            (
                "Authorization".to_owned(),
                "Bearer hunter2-token".to_owned(),
            ),
            ("X-Api-Key".to_owned(), "sk-live-0123456789".to_owned()),
            ("X-Tenant".to_owned(), "acme-prod".to_owned()),
        ];
        let mut sink = start(Arc::clone(&poster), &configured);
        sink.write_batch(&records(1))
            .expect("taken into the outbox");
        settle().await;
        match sink.write_batch(&records(1)) {
            Err(SinkError::Disabled(text)) => {
                assert!(
                    text.starts_with("403 rejected:"),
                    "the status and the body's head: {text}"
                );
                assert!(
                    text.contains("tenant "),
                    "the body's other words stay: {text}"
                );
                for value in ["hunter2-token", "sk-live-0123456789", "acme-prod", "Bearer"] {
                    assert!(
                        !text.contains(value),
                        "the configured value {value:?} is not in the failure: {text}"
                    );
                }
                assert_eq!(
                    text.matches(HEADER_VALUE_REDACTED).count(),
                    4,
                    "each echo, in the placeholder: {text}"
                );
            }
            other => panic!("disabled, not {other:?}"),
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_4xx_disables_the_http_sink_and_reports_once() {
        // A 403 with a body: one request; the next write answers `Disabled`
        // naming the status and the body's head. Through a recorder that is
        // exactly one `telemetry.sink` record, `event: "disabled"`, and the
        // sink is out of the run. A 302 is the same, since a redirect is
        // never followed.
        let poster = ScriptedPoster::new(vec![
            Scripted::status(403).body("forbidden: the token was rejected"),
        ]);
        let mut sink = start(Arc::clone(&poster), &options("http://127.0.0.1:1/", 1, 60));
        sink.write_batch(&records(1))
            .expect("taken into the outbox");
        settle().await;
        assert_eq!(
            bodies(&poster).len(),
            1,
            "one request: {:?}",
            bodies(&poster)
        );
        match sink.write_batch(&records(1)) {
            Err(SinkError::Disabled(text)) => {
                assert!(
                    text.starts_with("403") && text.contains("forbidden: the token was rejected"),
                    "{text}"
                );
            }
            other => panic!("disabled, not {other:?}"),
        }
        let redirected = ScriptedPoster::new(vec![Scripted::status(302)]);
        let mut sink = start(
            Arc::clone(&redirected),
            &options("http://127.0.0.1:1/", 1, 60),
        );
        sink.write_batch(&records(1))
            .expect("taken into the outbox");
        settle().await;
        assert_eq!(bodies(&redirected).len(), 1, "the redirect is not followed");
        assert!(
            matches!(sink.write_batch(&records(1)), Err(SinkError::Disabled(text)) if text.starts_with("302"))
        );

        let poster = ScriptedPoster::new(vec![Scripted::status(403).body("no"); 3]);
        let sink = start(Arc::clone(&poster), &options("http://127.0.0.1:1/", 1, 60));
        let (handle, local, control, join) = recorder_over(sink);
        note(&handle);
        flush(&control).await;
        assert_eq!(
            bodies(&poster).len(),
            1,
            "the first batch posted and rejected"
        );
        note(&handle);
        flush(&control).await;
        note(&handle);
        flush(&control).await;
        let _report = handle.shutdown(Duration::from_secs(5));
        drop(join);
        let disabled: Vec<Record> = of_kind(&local, Kind::TelemetrySink)
            .into_iter()
            .filter(|record| record.data["event"] == json!("disabled"))
            .collect();
        assert_eq!(
            disabled.len(),
            1,
            "one notice, the recorder's: {:?}",
            of_kind(&local, Kind::TelemetrySink)
        );
        assert_eq!(disabled[0].data["sink"], json!("http"));
    }

    #[tokio::test(start_paused = true)]
    async fn a_full_outbox_drops_the_batch_and_counts_it() {
        // A destination that answers after a second: 4,096 records take
        // every permit and sit in flight; a batch of four finds the outbox
        // full and is given up as `http_outbox` — never the cap's `Full` —
        // and once the 4,096 are posted the permits are back and four more
        // go in.
        let poster = ScriptedPoster::new(vec![Scripted::after(200, Duration::from_secs(1))]);
        let mut sink = start(
            Arc::clone(&poster),
            &options("http://127.0.0.1:1/", OUTBOX_RECORDS, 60),
        );
        let all = records(u64::try_from(OUTBOX_RECORDS).unwrap_or(u64::MAX));
        sink.write_batch(&all).expect("every permit taken");
        match sink.write_batch(&records(4)) {
            Err(SinkError::Dropped { reason }) => assert_eq!(
                reason, "http_outbox",
                "the full outbox drops the batch under its own reason"
            ),
            other => panic!("dropped as `http_outbox`, not {other:?}"),
        }
        assert!(
            bodies(&poster).is_empty(),
            "held for the batch size until the batcher runs"
        );
        settle().await;
        assert_eq!(bodies(&poster).len(), 1, "the full batch is in flight");
        assert!(
            matches!(
                sink.write_batch(&records(4)),
                Err(SinkError::Dropped {
                    reason: "http_outbox"
                })
            ),
            "still held while the request is in flight"
        );
        tokio::time::sleep(Duration::from_secs(1)).await;
        settle().await;
        let sent = bodies(&poster);
        assert_eq!(
            sent.len(),
            1,
            "the 4,096 posted when the poster answered: {sent:?}"
        );
        assert_eq!(sent[0].lines().count(), OUTBOX_RECORDS);
        sink.write_batch(&records(4)).expect("the permits are back");
    }

    #[tokio::test(start_paused = true)]
    async fn a_rejection_books_every_record_the_sink_held() {
        // A 403 two seconds in answer to a batch of one, three records held
        // behind it: the rejection disables the sink and the loop ends, and
        // every record the sink had taken is booked under `http_rejected`
        // — the flight's and the held's, four in all — in the drop report
        // and the close's figure, the queue's own figure untouched.
        let poster = ScriptedPoster::new(vec![
            Scripted::after(403, Duration::from_secs(2)).body("no"),
        ]);
        let sink = start(Arc::clone(&poster), &options("http://127.0.0.1:1/", 1, 60));
        let (handle, local, control, join) = recorder_over(sink);
        for _ in 0..4 {
            note(&handle);
        }
        flush(&control).await;
        assert_eq!(
            bodies(&poster).len(),
            1,
            "the first record in flight, three held behind it: {:?}",
            bodies(&poster)
        );
        tokio::time::sleep(Duration::from_secs(2)).await;
        settle().await;
        flush(&control).await;
        let _report = handle.shutdown_closing(Duration::from_secs(5), Closing::Normal);
        drop(join);
        let report = drops_report(&local);
        assert_eq!(
            report["drops"],
            json!([{ "reason": "http_rejected", "count": 4 }]),
            "every record the sink took, under the rejection's reason: {report:?}"
        );
        assert_eq!(report["queue_full"], json!(0), "{report:?}");
        let close = of_kind(&local, Kind::SessionClose)
            .pop()
            .expect("the close");
        assert_eq!(
            close.data["dropped"],
            json!(4),
            "the close counts them: {close:?}"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_sink_dropped_with_records_held_still_gets_them_posted() {
        // Two records under the batch size wait for their interval; the
        // sink is dropped before it, with no finish. The channel's closing
        // is the finish nobody waits for: the held batch gets its one
        // attempt — polled to its answer, not cancelled by the closed
        // channel on the very next pass — and the destination answers it.
        let poster = ScriptedPoster::new(vec![Scripted::after(200, Duration::from_secs(1))]);
        let mut sink = start(
            Arc::clone(&poster),
            &options("http://127.0.0.1:1/", 100, 60),
        );
        sink.write_batch(&records(2))
            .expect("taken into the outbox");
        settle().await;
        assert!(bodies(&poster).is_empty(), "held for the interval");
        drop(sink);
        tokio::time::sleep(Duration::from_secs(2)).await;
        settle().await;
        assert_eq!(
            poster.answered(),
            1,
            "the closing's one attempt ran to its answer"
        );
        assert_eq!(bodies(&poster).len(), 1, "{:?}", bodies(&poster));
        assert_eq!(lines(&bodies(&poster)[0]), vec![1, 2]);
    }

    #[tokio::test]
    async fn a_recorder_over_an_http_sink_ends_when_the_last_handle_drops() {
        // The sink keeps the handle's bookkeeping side, never its sender:
        // the last handle's drop closes the queue as it does over any
        // sink, the recorder's loop ends and its thread joins within a
        // bound. A handle kept in the sink would hold the sender past
        // every producer, and the join would never come.
        let poster = ScriptedPoster::new(vec![Scripted::status(200)]);
        let sink = start(Arc::clone(&poster), &options("http://127.0.0.1:1/", 1, 1));
        let (handle, _local, _control, join) = recorder_over(sink);
        let clone = handle.clone();
        note(&handle);
        drop(handle);
        drop(clone);
        let join = join.expect("a recorder was started");
        let (done, ended) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            drop(join.join());
            let _sent = done.send(());
        });
        assert!(
            ended.recv_timeout(Duration::from_secs(5)).is_ok(),
            "the recorder ends on the last handle's drop, http sink and all"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_partial_batch_whose_interval_ends_behind_a_flight_is_owed() {
        // A batch of three meets a 503 and its retry answers only six and a
        // half seconds in; two records arrive behind the flight at one
        // second, their interval ending at six. The interval fires with the
        // flight in the way and is owed: the moment the flight is accepted,
        // the two leave — never stranded until the next record or a finish.
        let poster = ScriptedPoster::new(vec![
            Scripted::status(503),
            Scripted::after(200, Duration::from_millis(6_000)),
        ]);
        let mut sink = start(Arc::clone(&poster), &options("http://127.0.0.1:1/", 3, 5));
        sink.write_batch(&records(3))
            .expect("taken into the outbox");
        settle().await;
        assert_eq!(bodies(&poster).len(), 1, "the first attempt");
        tokio::time::sleep(Duration::from_millis(500)).await;
        settle().await;
        assert_eq!(
            bodies(&poster).len(),
            2,
            "the retry, now in flight until 6.5 s"
        );
        tokio::time::sleep(Duration::from_millis(500)).await;
        sink.write_batch(
            &records(2)
                .into_iter()
                .map(|mut record| {
                    record.seq += 3;
                    record
                })
                .collect::<Vec<_>>(),
        )
        .expect("taken into the outbox");
        settle().await;
        assert_eq!(bodies(&poster).len(), 2, "held behind the flight");
        tokio::time::sleep(Duration::from_secs(5)).await;
        settle().await;
        assert_eq!(
            bodies(&poster).len(),
            2,
            "the interval fired behind the flight; nothing can leave yet"
        );
        tokio::time::sleep(Duration::from_millis(500)).await;
        settle().await;
        let sent = bodies(&poster);
        assert_eq!(
            sent.len(),
            3,
            "the owed batch leaves with the flight: {sent:?}"
        );
        assert_eq!(lines(&sent[2]), vec![4, 5]);
        let owed_at = offsets(&poster)[2];
        assert!(
            owed_at >= Duration::from_millis(6_500) && owed_at < Duration::from_secs(7),
            "at once, not a fresh interval later: {owed_at:?}"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_remainder_left_behind_an_owed_batch_gets_an_interval_of_its_own() {
        // Batches of two, an interval of five seconds. A flight stands from
        // the first batch; three records pile up behind it and their
        // interval ends there, owed. The flight is accepted and two leave at
        // once; one remains with no interval left, the owed one spent behind
        // the flight. It gets one of its own from then, and leaves when it
        // ends — never waiting, with no timer, for a record that may not
        // come.
        let poster = ScriptedPoster::new(vec![
            Scripted::after(200, Duration::from_secs(10)),
            Scripted::after(200, Duration::from_millis(500)),
            Scripted::status(200),
        ]);
        let mut sink = start(Arc::clone(&poster), &options("http://127.0.0.1:1/", 2, 5));
        sink.write_batch(&records(2))
            .expect("taken into the outbox");
        sink.write_batch(
            &records(3)
                .into_iter()
                .map(|mut record| {
                    record.seq += 2;
                    record
                })
                .collect::<Vec<_>>(),
        )
        .expect("taken behind the flight");
        settle().await;
        assert_eq!(bodies(&poster).len(), 1, "the first batch in flight");
        tokio::time::sleep(Duration::from_secs(5)).await;
        settle().await;
        assert_eq!(
            bodies(&poster).len(),
            1,
            "the interval ended behind the flight: owed"
        );
        tokio::time::sleep(Duration::from_secs(5)).await;
        settle().await;
        assert_eq!(
            bodies(&poster).len(),
            2,
            "the owed batch leaves with the flight"
        );
        assert_eq!(lines(&bodies(&poster)[1]), vec![3, 4]);
        tokio::time::sleep(Duration::from_millis(500)).await;
        settle().await;
        assert_eq!(
            bodies(&poster).len(),
            2,
            "the remainder waits its own interval"
        );
        tokio::time::sleep(Duration::from_secs(4)).await;
        settle().await;
        assert_eq!(bodies(&poster).len(), 2, "not before it ends");
        tokio::time::sleep(Duration::from_millis(600)).await;
        settle().await;
        let sent = bodies(&poster);
        assert_eq!(sent.len(), 3, "then on its own interval: {sent:?}");
        assert_eq!(lines(&sent[2]), vec![5]);
        assert_eq!(
            offsets(&poster),
            vec![
                Duration::ZERO,
                Duration::from_secs(10),
                Duration::from_secs(15),
            ],
            "a fresh interval from the moment the remainder was left"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_full_command_channel_is_a_slow_batcher_not_a_stopped_one() {
        // The batcher has not run: thirty-two batches of one fill its
        // channel to the brim. A finish asked now cannot be queued, and the
        // sink says so as an `Io` about the full outbox — not as the
        // disabled sink a stopped batcher would make it, since the batcher
        // is alive and the sink stays in the run.
        let poster = ScriptedPoster::new(vec![Scripted::status(200)]);
        let mut sink = start(Arc::clone(&poster), &options("http://127.0.0.1:1/", 1, 60));
        for _ in 0..COMMANDS {
            sink.write_batch(&records(1))
                .expect("queued behind the batcher");
        }
        match sink.finish_within(Duration::from_secs(1)) {
            Err(SinkError::Io(text)) => assert!(
                text.contains("outbox is full"),
                "a full channel, in the sink's own words: {text}"
            ),
            other => panic!("a slow batcher is not a stopped one: {other:?}"),
        }
        drop(sink);
    }

    #[tokio::test(start_paused = true)]
    async fn a_finish_a_full_outbox_refused_leaves_the_batcher_its_later_batches() {
        // The same full channel and the same refused finish — and the run
        // goes on, as the sink's own word says it does. The deadline the
        // finish published before its command is withdrawn with the refusal:
        // once the batcher has drained the outbox and the clock stands past
        // that deadline, the next batch still leaves for the destination. A
        // deadline left standing would have every later batch given up under
        // the shutdown's reason, for a finish no caller is waiting for.
        let poster = ScriptedPoster::new(vec![Scripted::status(200)]);
        let mut sink = start(Arc::clone(&poster), &options("http://127.0.0.1:1/", 1, 60));
        for _ in 0..COMMANDS {
            sink.write_batch(&records(1))
                .expect("queued behind the batcher");
        }
        match sink.finish_within(Duration::from_secs(1)) {
            Err(SinkError::Io(text)) => assert!(
                text.contains("outbox is full"),
                "a full channel, in the sink's own words: {text}"
            ),
            other => panic!("a slow batcher is not a stopped one: {other:?}"),
        }
        wait_posted(&poster, COMMANDS).await;
        assert_eq!(
            bodies(&poster).len(),
            COMMANDS,
            "every queued batch left once the batcher ran: {:?}",
            offsets(&poster)
        );
        tokio::time::advance(Duration::from_secs(2)).await;
        settle().await;
        sink.write_batch(&records(1))
            .expect("the outbox takes the batch");
        wait_posted(&poster, COMMANDS + 1).await;
        assert_eq!(
            bodies(&poster).len(),
            COMMANDS + 1,
            "a batch written past the refused finish's deadline is still posted: {:?}",
            offsets(&poster)
        );
        drop(sink);
    }

    #[tokio::test]
    async fn the_poster_reads_no_accepted_body_and_caps_a_refused_one() {
        // The real poster against a listener answering 64 KiB either way: an
        // accepted answer's body is never read, so the answer carries an
        // empty one; a refused answer's is read no further than the cap,
        // from its first byte.
        let big: &'static str = Box::leak("x".repeat(65_536).into_boxed_str());
        let server =
            ScriptedServer::start(vec![Serve::with_body(200, big), Serve::with_body(500, big)]);
        let poster = ReqwestPoster {
            client: reqwest::Client::builder()
                .timeout(Duration::from_secs(10))
                .build()
                .expect("a client"),
            url: reqwest::Url::parse(&server.url()).expect("the server's url"),
        };
        let accepted = poster.post(&[], "").await.expect("the first answer");
        assert_eq!(accepted.status, 200);
        assert!(
            accepted.body.is_empty(),
            "an accepted body is not read: {} bytes",
            accepted.body.len()
        );
        let refused = poster.post(&[], "").await.expect("the second answer");
        assert_eq!(refused.status, 500);
        assert!(
            refused.body.len() <= BODY_CAP && refused.body.starts_with("xxxx"),
            "no further than the cap, from the first byte: {} bytes",
            refused.body.len()
        );
    }

    #[tokio::test]
    async fn a_refused_answer_whose_body_dies_mid_stream_keeps_its_status() {
        // The real poster against a listener that claims a hundred bytes,
        // sends nine and closes the connection: the answer keeps the
        // status, what came of the body and the `Retry-After`, so a 403 is
        // judged the rejection it is and a 429 keeps its header. Before, the
        // failed read was returned as a transport error, and the batcher
        // retried a sink it should have disabled.
        let server = ScriptedServer::start(vec![
            Serve::with_body(403, "forbidden").claiming_length(100),
            Serve::with_body(429, "slow down")
                .claiming_length(100)
                .with_header("retry-after", "7"),
        ]);
        let poster = ReqwestPoster {
            client: reqwest::Client::builder()
                .timeout(Duration::from_secs(10))
                .build()
                .expect("a client"),
            url: reqwest::Url::parse(&server.url()).expect("the server's url"),
        };
        let refused = poster
            .post(&[], "")
            .await
            .expect("the status is answered though the body died");
        assert_eq!(refused.status, 403);
        assert_eq!(refused.body, "forbidden", "what came of the body");
        let limited = poster
            .post(&[], "")
            .await
            .expect("the status is answered though the body died");
        assert_eq!(limited.status, 429);
        assert_eq!(
            limited.retry_after.as_deref(),
            Some("7"),
            "the header survives the body's death"
        );
        assert_eq!(limited.body, "slow down");
    }

    #[tokio::test]
    async fn a_refused_answer_whose_body_dies_mid_stream_disables_the_sink_at_once() {
        // Through the batcher: that 403 disables the sink on its first
        // attempt, one request on the wire and the status kept in the
        // rejection's text — where a transport error retried into the
        // listener's default 200, and the sink stayed in the run.
        let server = ScriptedServer::start(vec![
            Serve::with_body(403, "forbidden").claiming_length(100),
        ]);
        let mut sink = HttpSink::spawn(&options(&server.url(), 1, 60), policy()).expect("started");
        sink.write_batch(&records(1))
            .expect("taken into the outbox");
        let deadline = StdInstant::now() + Duration::from_secs(3);
        let mut failure = Ok(());
        while StdInstant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(20)).await;
            failure = sink.failure();
            if failure.is_err() {
                break;
            }
        }
        match failure {
            Err(SinkError::Disabled(text)) => assert!(
                text.starts_with("403 forbidden"),
                "the status and what came of the body: {text}"
            ),
            other => panic!("the refusal disables the sink at once, not {other:?}"),
        }
        assert_eq!(
            server.requests().len(),
            1,
            "no retry: the status was judged"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn finish_waits_for_the_in_flight_batch_within_the_bound() {
        // Three records held and a destination answering after 300 ms of
        // the clock: `finish_within(1 s)`, called off the runtime as the
        // recorder's thread calls it, posts them once and answers `Ok`.
        // The destination holding the runtime past the bound is the next
        // test's.
        let poster = ScriptedPoster::new(vec![Scripted::after(200, Duration::from_millis(300))]);
        let mut sink = start(
            Arc::clone(&poster),
            &options("http://127.0.0.1:1/", 100, 60),
        );
        sink.write_batch(&records(3))
            .expect("taken into the outbox");
        let caller = std::thread::spawn(move || sink.finish_within(Duration::from_secs(1)));
        // The caller's finish reaches the batcher on its own thread: real
        // time and the runtime's turns until the post is in flight, then the
        // clock its 300 ms, then the turns to answer.
        wait_posted(&poster, 1).await;
        tokio::time::sleep(Duration::from_millis(300)).await;
        let finished = join_after(caller).await;
        assert_eq!(
            finished.map_err(|err| err.to_string()),
            Ok(()),
            "posted and answered"
        );
        let sent = bodies(&poster);
        assert_eq!(sent.len(), 1, "one post with three lines: {sent:?}");
        assert_eq!(lines(&sent[0]), vec![1, 2, 3]);
    }

    #[tokio::test(start_paused = true)]
    async fn a_destination_holding_the_runtime_past_the_bound_ends_the_finish_in_an_error() {
        // The destination holds the runtime's own thread — a blocking
        // poster, as a stuck disk would — past the bound: no timer of the
        // batcher's can run against it, and the caller's wait is what ends
        // the finish, in an error rather than a success it cannot mean. The
        // attempt was made first. Its own test: the virtual clock starts
        // here, so the caller's std deadline and the batcher's agree until
        // the hold splits them.
        let poster =
            ScriptedPoster::new(vec![Scripted::status(200).held(Duration::from_millis(400))]);
        let mut sink = start(
            Arc::clone(&poster),
            &options("http://127.0.0.1:1/", 100, 60),
        );
        sink.write_batch(&records(3))
            .expect("taken into the outbox");
        let caller = std::thread::spawn(move || sink.finish_within(Duration::from_millis(100)));
        let finished = join_after(caller).await;
        match finished {
            Err(SinkError::Io(_)) => {}
            other => panic!("the bound ran out, not {other:?}"),
        }
        assert_eq!(bodies(&poster).len(), 1, "the attempt was made");
    }

    #[tokio::test(start_paused = true)]
    async fn a_first_attempt_in_flight_at_the_finish_is_answered_within_the_bound() {
        // A batch of one is full at once, so its first attempt is in flight
        // when the finish comes, and the destination answers 300 ms of the
        // clock later, well within a generous budget: the attempt is kept —
        // the collector takes the batch, the report says nothing was
        // dropped, and the post is not made twice. Before, the finish
        // cancelled every attempt in flight and booked the batch under
        // `http_shutdown`, though its answer was well within the bound.
        let poster = ScriptedPoster::new(vec![Scripted::after(200, Duration::from_millis(300))]);
        let sink = start(Arc::clone(&poster), &options("http://127.0.0.1:1/", 1, 60));
        let (handle, local, control, join) = recorder_over(sink);
        note(&handle);
        // Real time and the runtime's turns until the batcher has posted:
        // the recorder's own thread hands it the record, and under a full
        // parallel run that takes longer than a few yields.
        wait_posted(&poster, 1).await;
        assert_eq!(
            bodies(&poster).len(),
            1,
            "the batch is full: its first attempt in flight"
        );
        let caller = std::thread::spawn(move || handle.shutdown(Duration::from_secs(5)));
        // Real time for the finish to reach the batcher, which keeps the
        // attempt: nothing is answered yet, and nothing booked.
        std::thread::sleep(Duration::from_millis(50));
        settle().await;
        assert_eq!(
            poster.answered(),
            0,
            "the attempt is still pending, not cancelled"
        );
        tokio::time::sleep(Duration::from_millis(300)).await;
        let report = join_after(caller).await;
        assert!(report.flushed, "{report:?}");
        assert_eq!(
            report.dropped, 0,
            "the batch was taken, not booked: {report:?}"
        );
        let sent = bodies(&poster);
        assert_eq!(sent.len(), 1, "posted once: {sent:?}");
        assert!(
            of_kind(&local, Kind::TelemetryDropped).is_empty(),
            "no drop report: {:?}",
            of_kind(&local, Kind::TelemetryDropped)
        );
        drop(control);
        drop(join);
    }

    #[tokio::test(start_paused = true)]
    async fn a_first_attempt_that_outlives_the_finish_budget_is_booked() {
        // The same with a destination a minute of the clock away and a
        // five-second budget: the attempt is kept until the budget runs
        // out, then given up under `http_shutdown` with its size, the
        // finish answering the budget and no retry following — an exit
        // never waits a destination out.
        let poster = ScriptedPoster::new(vec![Scripted::after(200, Duration::from_secs(60))]);
        let sink = start(Arc::clone(&poster), &options("http://127.0.0.1:1/", 1, 60));
        let (handle, local, control, join) = recorder_over(sink);
        note(&handle);
        wait_posted(&poster, 1).await;
        assert_eq!(bodies(&poster).len(), 1, "the first attempt in flight");
        let caller = std::thread::spawn(move || handle.shutdown(Duration::from_secs(5)));
        // The clock moves past the budget in small steps, with real time
        // between them for the recorder's thread to hand the batcher its
        // finish: whenever the budget starts, five seconds of the clock end
        // it, and the batch is booked at that moment.
        for _ in 0..320 {
            tokio::time::sleep(Duration::from_millis(20)).await;
            std::thread::sleep(Duration::from_millis(3));
            settle().await;
        }
        let report = join_after(caller).await;
        assert_eq!(
            report.dropped, 1,
            "the batch is booked at the budget: {report:?}"
        );
        assert_eq!(
            bodies(&poster).len(),
            1,
            "no retry after the budget: {:?}",
            offsets(&poster)
        );
        assert_eq!(
            poster.answered(),
            0,
            "the attempt was still pending when the budget ran out"
        );
        drop(local);
        drop(control);
        drop(join);
    }

    #[tokio::test(start_paused = true)]
    async fn a_disabled_http_sink_leaves_the_recorder_keyed_to_the_new_session() {
        // The collector answers 403 to the first post, so the http sink is
        // disabled from then on and its rekey answers `Disabled`. The run
        // switches to a second session: the local sink takes it, the http
        // sink is taken out of the run, and the recorder's own records for
        // the rest of the session — the close included — carry the new
        // session's id, not the one the sink that left was keyed to.
        let poster = ScriptedPoster::new(vec![Scripted::status(403)]);
        let sink = start(Arc::clone(&poster), &options("http://127.0.0.1:1/", 1, 60));
        let (handle, local, control, join) = recorder_over(sink);
        let first = Uuid::new_v4();
        let second = Uuid::new_v4();
        let run_start = |session: Uuid| Parts {
            kind: Kind::RunStart,
            turn: None,
            call_id: None,
            span: None,
            data: json!({ "session": session.to_string() }),
        };
        let _taken = handle.record(run_start(first));
        note(&handle);
        flush(&control).await;
        assert_eq!(
            poster.answered(),
            1,
            "the first session's batch posted and refused"
        );
        let _taken = handle.record(run_start(second));
        note(&handle);
        flush(&control).await;
        let _report = handle.shutdown_closing(Duration::from_secs(5), Closing::Normal);
        drop(join);
        let records = local.records();
        let disabled: Vec<&Record> = records
            .iter()
            .filter(|record| {
                record.kind == Kind::TelemetrySink && record.data["event"] == json!("disabled")
            })
            .collect();
        assert!(
            disabled.iter().any(|record| record.data["error"]
                .as_str()
                .is_some_and(|e| e.starts_with("403"))),
            "the http sink was taken out of the run: {disabled:?}"
        );
        let close = records
            .iter()
            .find(|record| record.kind == Kind::SessionClose)
            .expect("the close");
        assert_eq!(
            close.session,
            Some(second),
            "the close carries the session the sinks are keyed to: {close:?}"
        );
        let after_switch = records
            .iter()
            .skip_while(|record| record.data["session"] != json!(second.to_string()));
        for record in after_switch {
            assert_eq!(
                record.session,
                Some(second),
                "every record of the second session carries its id: {record:?}"
            );
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_stop_whose_sink_outlives_its_bound_ends_within_the_bound() {
        // Through the recorder: the destination's answer is two seconds of
        // the paused clock away, and the stop's bound is 200 ms of real
        // time. The recorder finishes its sinks under the caller's bound
        // and the exit answers within it — an exit never waits a
        // destination out — and the destination never took the batch,
        // the clock never having moved. Whether the recorder confirms the
        // figures (`flushed`) is itself a race: the handle's wait and the
        // sink's finish share the stop's one deadline, so the recorder
        // answers inside the bound or just behind it by scheduling alone,
        // and both are honest. What must hold: a confirmed report carries
        // the finish failure the recorder saw. Its own thread ends on its
        // own afterwards.
        let poster = ScriptedPoster::new(vec![Scripted::after(200, Duration::from_secs(2))]);
        let sink = start(
            Arc::clone(&poster),
            &options("http://127.0.0.1:1/", 100, 60),
        );
        let (handle, _local, control, join) = recorder_over(sink);
        note(&handle);
        flush(&control).await;
        assert_eq!(
            poster.answered(),
            0,
            "the request waits on the paused clock"
        );
        let started = Instant::now();
        let report = handle.shutdown_closing(Duration::from_millis(200), Closing::Normal);
        let elapsed = started.elapsed();
        assert!(
            elapsed < Duration::from_secs(1),
            "within the caller's bound, not the destination's: {elapsed:?}"
        );
        assert_eq!(
            poster.answered(),
            0,
            "the destination never took the batch: {report:?}"
        );
        assert!(
            !report.flushed || report.sink_errors > 0,
            "a confirmed report carries the finish failure the recorder saw: {report:?}"
        );
        let join = join.expect("a recorder was started");
        let (done, ended) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            drop(join.join());
            let _sent = done.send(());
        });
        assert!(
            ended.recv_timeout(Duration::from_secs(5)).is_ok(),
            "and the recorder's own thread ends on its own, the clock never having \
             moved: {:?} after the stop",
            started.elapsed()
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_finish_that_lands_late_still_ends_at_the_callers_deadline() {
        // One absolute deadline across the command: the caller takes it
        // before the finish is sent, and the batcher stops at it, so the
        // command's transit is the budget's to spend. A destination a
        // minute away holds a batch in flight; the clock moves 900 ms of a
        // second's budget between the deadline's taking and the command's
        // landing, and the finish answers at the deadline the caller took.
        // Before, the batcher started a fresh second on arrival and the
        // finish outlived the caller's bound by its own transit. The
        // deadline is taken on the clock the test runs: into_std carries
        // tokio's now to the std instant the command carries, and from_std
        // brings it back, so one clock measures the whole path and the
        // checks read the reply directly — just before expiry, nothing;
        // at it, the answer.
        let poster = ScriptedPoster::new(vec![Scripted::after(200, Duration::from_secs(60))]);
        let mut sink = start(Arc::clone(&poster), &options("http://127.0.0.1:1/", 1, 60));
        sink.write_batch(&records(1))
            .expect("the outbox takes the batch");
        wait_posted(&poster, 1).await;
        let budget = Duration::from_secs(1);
        let deadline = tokio::time::Instant::now()
            .into_std()
            .checked_add(budget)
            .expect("a deadline");
        tokio::time::advance(Duration::from_millis(900)).await;
        let (reply, answers) = std_mpsc::channel();
        sink.tx
            .try_send(Command::Finish(reply, deadline))
            .expect("the outbox takes the finish");
        // Fifty ms before the deadline: the attempt is kept, nothing is
        // answered yet.
        tokio::time::advance(Duration::from_millis(50)).await;
        settle().await;
        assert!(
            answers.try_recv().is_err(),
            "not before the deadline: the attempt in flight is kept"
        );
        // At the deadline: the budget is spent, the batch given up under
        // it, and the finish answered.
        tokio::time::advance(Duration::from_millis(100)).await;
        settle().await;
        let outcome = answers
            .try_recv()
            .expect("the finish answered at the deadline the caller took");
        assert!(
            matches!(outcome, Err(SinkError::Io(ref text)) if text.contains("ran out of its budget")),
            "the attempt outlived the budget and was given up under it: {outcome:?}"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_response_landing_after_the_finish_deadline_starts_no_further_post() {
        // Three records and a batch of two: the first attempt takes two
        // and the third waits as a partial batch. The attempt has been in
        // flight for a second when a finish with a second's budget
        // arrives, and the destination answers two seconds out — so the
        // response and the deadline fall due together, and the wake that
        // finds both ready polls the response first. No POST of the
        // partial batch follows it: before, the batch was started there,
        // after the budget had run out — the same records booked as lost
        // and sent. The deadline is taken on the clock the test runs, as
        // the caller's would be.
        let poster = ScriptedPoster::new(vec![Scripted::after(200, Duration::from_secs(2))]);
        let mut sink = start(Arc::clone(&poster), &options("http://127.0.0.1:1/", 2, 60));
        sink.write_batch(&records(3))
            .expect("the outbox takes the batch");
        wait_posted(&poster, 1).await;
        tokio::time::sleep(Duration::from_secs(1)).await;
        let deadline = tokio::time::Instant::now()
            .into_std()
            .checked_add(Duration::from_secs(1))
            .expect("a deadline");
        let (reply, answers) = std_mpsc::channel();
        sink.tx
            .try_send(Command::Finish(reply, deadline))
            .expect("the outbox takes the finish");
        // The clock moves to the moment the response and the deadline
        // share, and past it.
        for _ in 0..30 {
            tokio::time::sleep(Duration::from_millis(50)).await;
            settle().await;
        }
        let outcome = answers
            .try_recv()
            .expect("the finish answered at the deadline the caller took");
        assert!(
            outcome.is_err(),
            "the attempt outlived the budget and the batch was given up: {outcome:?}"
        );
        assert_eq!(
            poster.answered(),
            1,
            "the response landed, at the deadline: {:?}",
            offsets(&poster)
        );
        assert_eq!(
            bodies(&poster).len(),
            1,
            "and no POST of the partial batch started after the budget ran out: {:?}",
            offsets(&poster)
        );
    }

    #[tokio::test(start_paused = true)]
    async fn finish_preempts_a_retry_in_flight() {
        // A destination answering 503 forever, one batch mid-ladder: the
        // recorder's shutdown answers within the pause, that batch is
        // counted as dropped, and no second attempt follows the finish.
        let poster = ScriptedPoster::new(vec![Scripted::status(503); 6]);
        let sink = start(Arc::clone(&poster), &options("http://127.0.0.1:1/", 2, 60));
        let (handle, _local, control, join) = recorder_over(sink);
        note(&handle);
        note(&handle);
        flush(&control).await;
        assert_eq!(bodies(&poster).len(), 1, "the first attempt, mid-ladder");
        let caller = std::thread::spawn(move || {
            handle.shutdown_closing(Duration::from_secs(2), Closing::Normal)
        });
        let report = join_after(caller).await;
        assert!(report.flushed, "{report:?}");
        assert!(
            report.dropped >= 2,
            "the batch counted as dropped, the close's record beside it: {report:?}"
        );
        settle().await;
        // The mid-ladder batch and the close's one attempt: no retry after
        // the finish.
        assert_eq!(
            bodies(&poster).len(),
            2,
            "no retry after the finish: {:?}",
            offsets(&poster)
        );
        drop(join);
    }

    #[tokio::test]
    async fn an_unreachable_url_costs_the_recorder_nothing() {
        // The real poster at a closed port beside a recording sink, twenty
        // records: the recording sink has them all, the connection refusals
        // are the http sink's to count, and the shutdown — called off the
        // runtime, as the guards will — returns well within its bound: the
        // finish preempted the ladder instead of waiting its retries out.
        let sink =
            HttpSink::spawn(&options("http://127.0.0.1:1/", 20, 60), policy()).expect("started");
        let (handle, local, control, join) = recorder_over(sink);
        for _ in 0..20 {
            note(&handle);
        }
        for _ in 0..100 {
            flush(&control).await;
            if of_kind(&local, Kind::TurnEnd).len() == 20 {
                break;
            }
        }
        assert_eq!(
            of_kind(&local, Kind::TurnEnd).len(),
            20,
            "the recording sink has all twenty"
        );
        let took = StdInstant::now();
        let report = tokio::task::spawn_blocking(move || handle.shutdown(Duration::from_secs(2)))
            .await
            .expect("the blocking task ends");
        assert!(report.flushed, "{report:?}");
        assert!(
            took.elapsed() < Duration::from_secs(2),
            "within the bound: {:?}",
            took.elapsed()
        );
        assert!(
            report.dropped >= 1,
            "the refusals are the sink's drops: {report:?}"
        );
        drop(join);
    }

    #[test]
    fn the_sink_is_unbuildable_without_a_runtime() {
        // From a plain test, with no runtime: the sink answers `Disabled`
        // naming the runtime, and nothing panics.
        let err = HttpSink::spawn(&options("http://127.0.0.1:1/", 10, 60), policy())
            .err()
            .expect("no runtime, no sink");
        match err {
            SinkError::Disabled(text) => assert_eq!(text, "no tokio runtime for the http sink"),
            other => panic!("disabled, not {other:?}"),
        }
    }

    /// A poster that answers with `status` and `body` once the test releases it.
    ///
    /// Never before: the gate holds the attempt open until the pin releases
    /// it, so a retry ladder or a shutdown is observed mid-flight.
    struct Gated {
        release: tokio::sync::Notify,
        status: u16,
        body: &'static str,
    }

    impl Poster for Gated {
        fn post<'a>(
            &'a self,
            _headers: &'a [(String, String)],
            _body: &'a str,
        ) -> Pin<Box<dyn Future<Output = Result<Answer, String>> + Send + 'a>> {
            Box::pin(async move {
                self.release.notified().await;
                Ok(Answer {
                    status: self.status,
                    retry_after: None,
                    body: self.body.to_owned(),
                })
            })
        }
    }

    #[tokio::test(start_paused = true)]
    async fn the_http_sink_says_it_may_lose_a_batch() {
        // The batcher gives batches up on its own time, after the recorder
        // counted them written; the recorder asks each sink, and shapes the
        // observers' records by the answer.
        let poster = ScriptedPoster::new(Vec::new());
        let sink = start(Arc::clone(&poster), &options("http://127.0.0.1:1/", 10, 60));
        assert!(sink.may_lose_batches());
        assert!(!crate::test_support::RecordingSink::new("file").may_lose_batches());
    }

    #[tokio::test(start_paused = true)]
    async fn a_finish_starts_the_partial_batch_behind_a_flight_at_once() {
        // A batch of two in flight and one record held behind it, and the
        // finish arriving while the attempt waits: the attempt is kept, and
        // when it answers the held record starts at once as a partial batch
        // rather than waiting for the minute-long interval it would have
        // shared — an interval past the shutdown's bound, at whose end the
        // record would be dropped with the collector ready to take it.
        let poster = ScriptedPoster::new(vec![
            Scripted::after(200, Duration::from_millis(100)),
            Scripted::status(200),
        ]);
        let mut sink = start(Arc::clone(&poster), &options("http://127.0.0.1:1/", 2, 60));
        sink.write_batch(&records(3))
            .expect("taken into the outbox");
        settle().await;
        assert_eq!(bodies(&poster).len(), 1, "the batch of two is in flight");
        let caller = std::thread::spawn(move || sink.finish_within(Duration::from_secs(5)));
        std::thread::sleep(Duration::from_millis(50));
        settle().await;
        tokio::time::advance(Duration::from_millis(100)).await;
        settle().await;
        let finished = join_after(caller).await;
        assert!(
            finished.is_ok(),
            "the finish sees both batches through: {finished:?}"
        );
        let sent = bodies(&poster);
        assert_eq!(
            sent.len(),
            2,
            "the partial batch followed the first at once: {sent:?}"
        );
        assert_eq!(
            lines(&sent[1]),
            vec![3],
            "the held record, alone in its batch"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_finish_queued_behind_an_in_flight_answer_starts_no_post_after_its_deadline() {
        // Four records and a batch of two: the first attempt takes two and
        // a full batch waits behind it. The destination answers two seconds
        // out. A finish with half a second's budget is published and queued
        // while the runtime is held still, and the clock then moves past
        // both: the response is ready when the batcher next polls, wins the
        // biased poll, and the full batch behind it would start — after the
        // budget ran out, with the batcher not yet having read the finish.
        // The deadline the handle published stops the POST; the finish is
        // answered with the budget's own error.
        let poster = ScriptedPoster::new(vec![Scripted::after(200, Duration::from_secs(2))]);
        let mut sink = start(Arc::clone(&poster), &options("http://127.0.0.1:1/", 2, 60));
        sink.write_batch(&records(4))
            .expect("the outbox takes the batch");
        wait_posted(&poster, 1).await;
        assert_eq!(
            poster.answered(),
            0,
            "the attempt waits on the paused clock"
        );
        let stop_shared = Arc::clone(&sink.stop_shared);
        let (done_tx, done_rx) = std_mpsc::channel::<Result<(), SinkError>>();
        std::thread::spawn(move || {
            let _sent = done_tx.send(sink.finish_within(Duration::from_millis(500)));
        });
        finish_published(&stop_shared).await;
        tokio::time::advance(Duration::from_millis(2100)).await;
        for _ in 0..20 {
            settle().await;
        }
        let outcome = finish_answered(&done_rx).await;
        assert!(outcome.is_err(), "the budget ran out: {outcome:?}");
        assert_eq!(
            bodies(&poster).len(),
            1,
            "no POST of the full batch started after the budget ran out: {:?}",
            offsets(&poster)
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_finish_whose_one_batch_the_destination_refuses_answers_the_refusal() {
        // A partial batch waits for no flight, and the finish starts it at
        // once; the collector refuses it with a 503 inside the budget. The
        // batch is booked under the shutdown's reason, and nothing else is
        // left to post — and the finish is not a durable one: it answers
        // the refusal, not the success of an empty batcher.
        let poster = ScriptedPoster::new(vec![Scripted::status(503)]);
        let mut sink = start(Arc::clone(&poster), &options("http://127.0.0.1:1/", 2, 60));
        sink.write_batch(&records(1))
            .expect("the outbox takes the batch");
        let (done_tx, done_rx) = std_mpsc::channel::<Result<(), SinkError>>();
        std::thread::spawn(move || {
            let _sent = done_tx.send(sink.finish_within(Duration::from_secs(1)));
        });
        let outcome = finish_answered(&done_rx).await;
        assert!(
            matches!(&outcome, Err(SinkError::Io(text)) if text.contains("503")),
            "the finish answers the refusal: {outcome:?}"
        );
        assert_eq!(poster.answered(), 1, "the one attempt was made");
    }

    #[tokio::test(start_paused = true)]
    async fn a_flight_the_collector_refused_is_answered_as_its_refusal_when_the_finish_preempts_it()
    {
        // A full batch's attempt is refused with a 503 and waits out its
        // retry when the finish arrives: the finish preempts it — no second
        // attempt — and the batch is booked under the shutdown's reason, as
        // before; but the finish answers the collector's refusal, not the
        // success of a batcher with nothing left, as the other preemption
        // path does.
        let poster = ScriptedPoster::new(vec![Scripted::status(503)]);
        let mut sink = start(Arc::clone(&poster), &options("http://127.0.0.1:1/", 2, 60));
        sink.write_batch(&records(2))
            .expect("the outbox takes the batch");
        wait_posted(&poster, 1).await;
        settle().await;
        assert_eq!(poster.answered(), 1, "the one attempt was refused");
        let (done_tx, done_rx) = std_mpsc::channel::<Result<(), SinkError>>();
        std::thread::spawn(move || {
            let _sent = done_tx.send(sink.finish_within(Duration::from_secs(1)));
        });
        let outcome = finish_answered(&done_rx).await;
        assert!(
            matches!(&outcome, Err(SinkError::Io(text)) if text.contains("503")),
            "the finish answers the refusal that was in hand: {outcome:?}"
        );
        assert_eq!(
            poster.answered(),
            1,
            "no retry after the finish: {:?}",
            offsets(&poster)
        );
    }

    #[tokio::test]
    async fn a_rejection_while_a_finish_waits_answers_disabled() {
        // A batch in flight, a finish queued behind it, and then the
        // destination's rejection: the answer in hand is judged before the
        // queued command is read, the rejection disables the sink, and the
        // finish is answered with that rejection — not dropped by the
        // giving-up batcher's drain as a command it does not read, which
        // would leave the caller to time out as a batcher that stopped
        // before answering.
        let poster = Arc::new(Gated {
            release: tokio::sync::Notify::new(),
            status: 403,
            body: "forbidden: the token was rejected",
        });
        let mut sink = start(Arc::clone(&poster), &options("http://127.0.0.1:1/", 1, 60));
        sink.write_batch(&records(1))
            .expect("taken into the outbox");
        let caller = std::thread::spawn(move || sink.finish_within(Duration::from_secs(1)));
        // The runtime's thread sleeps here, so the batcher polls nothing:
        // the finish is queued before the answer is released, and both are
        // ready at the batcher's next poll.
        std::thread::sleep(Duration::from_millis(50));
        poster.release.notify_one();
        settle().await;
        let finished = join_after(caller).await;
        match finished {
            Err(SinkError::Disabled(text)) => {
                assert!(text.starts_with("403"), "the rejection's text: {text}");
            }
            other => panic!("the finish answers the rejection, not {other:?}"),
        }
    }

    fn batcher_over(poster: Arc<ScriptedPoster>) -> Batcher<ScriptedPoster> {
        Batcher {
            held: Vec::new(),
            permits: Vec::new(),
            deadline: None,
            overdue: false,
            flight: None,
            request: None,
            retry_at: None,
            finishing: None,
            stop_by: None,
            stop_shared: Arc::new(std::sync::Mutex::new(None)),
            finish_failure: None,
            closing: false,
            poster,
            headers: Vec::new(),
            batch_records: 2,
            batch_secs: Duration::from_secs(60),
            failed: Arc::new(Mutex::new(None)),
            bytes: Arc::new(AtomicU64::new(0)),
            side: Arc::new(OnceLock::new()),
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_request_first_polled_past_the_finish_deadline_never_starts() {
        // A request is installed while the finish's budget stands, and the
        // budget runs out before the batcher's next poll reaches it — the
        // window between an install and the first poll, a few instructions
        // the batcher may be resumed from by an answer already in hand. The
        // future reads the deadline on that first poll, before the poster is
        // asked: it answers that it never started, and the destination sees
        // no POST. First polled inside the budget, the same request is
        // posted, and its answer is the destination's.
        let poster = ScriptedPoster::new(vec![Scripted::status(200); 2]);
        let mut batcher = batcher_over(Arc::clone(&poster));
        let budget = Instant::now()
            .checked_add(Duration::from_secs(1))
            .expect("a deadline")
            .into_std();
        *batcher
            .stop_shared
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(Published {
            deadline: budget,
            queued: true,
        });
        batcher.held.extend(records(2));
        batcher.start_attempt();
        let expired = batcher
            .request
            .take()
            .expect("the attempt's request is installed");
        tokio::time::advance(Duration::from_secs(2)).await;
        assert!(
            expired.await.is_none(),
            "first polled past the deadline, the request never started"
        );
        assert!(
            bodies(&poster).is_empty(),
            "the destination sees no POST: {:?}",
            bodies(&poster)
        );
        batcher.give_up_for_the_deadline();
        *batcher
            .stop_shared
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
        batcher.held.extend(records(2));
        batcher.start_attempt();
        let in_time = batcher
            .request
            .take()
            .expect("the next attempt's request is installed");
        let answer = in_time
            .await
            .expect("first polled inside the budget, the request is posted")
            .expect("the destination answers");
        assert_eq!(answer.status, 200, "the answer is the destination's");
        assert_eq!(
            bodies(&poster).len(),
            1,
            "one POST, the one that started in time: {:?}",
            bodies(&poster)
        );
    }

    #[test]
    fn a_published_deadline_whose_finish_never_queued_is_no_deadline() {
        // The handle publishes the deadline before it sends the finish's
        // command, and a send the outbox refuses withdraws it. Between the
        // two, the batcher may read it on its own thread — with the budget
        // already spent, as a shutdown's few milliseconds can be — and
        // would give up the held records and arm an error for a finish that
        // never reached it, to be answered as a later finish's own. The
        // published deadline counts only once its command was queued.
        let batcher = batcher_over(ScriptedPoster::new(vec![]));
        let spent = std::time::Instant::now();
        *batcher
            .stop_shared
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(Published {
            deadline: spent,
            queued: false,
        });
        assert!(
            !batcher.stop_passed(),
            "a deadline whose finish never queued stops nothing"
        );
        batcher
            .stop_shared
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_mut()
            .expect("still published")
            .queued = true;
        assert!(
            batcher.stop_passed(),
            "and the same deadline, its finish queued, stops the next request"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_finish_the_outbox_refuses_leaves_no_deadline_behind_for_the_next() {
        // The outbox is full of records the batcher has not yet read — the
        // test has not yielded — and a finish with no budget to spend is
        // refused. Nothing of it stays published, and the next finish, once
        // the batcher has caught up, answers on its own merits: its batches
        // posted, it is a success.
        let poster = ScriptedPoster::new(vec![Scripted::status(200)]);
        let mut sink = start(
            Arc::clone(&poster),
            &options("http://127.0.0.1:1/", 100, 60),
        );
        for _ in 0..COMMANDS {
            sink.write_batch(&records(1))
                .expect("the outbox takes the batch");
        }
        let refused = sink.finish_within(Duration::ZERO);
        assert!(
            matches!(&refused, Err(SinkError::Io(text)) if text.contains("outbox is full")),
            "the outbox refuses the finish: {refused:?}"
        );
        assert!(
            sink.stop_shared
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .is_none(),
            "and nothing of it stays published"
        );
        // The batcher must take the queued commands before the second
        // finish asks for room: asked while the outbox is still full, it
        // would be refused as the first was, by the calendar rather than by
        // the case. Room in the channel is the receive observed.
        outbox_drained(&sink).await;
        let (done_tx, done_rx) = std_mpsc::channel::<Result<(), SinkError>>();
        std::thread::spawn(move || {
            let _sent = done_tx.send(sink.finish_within(Duration::from_secs(1)));
        });
        let outcome = finish_answered(&done_rx).await;
        assert_eq!(outcome.map_err(|error| error.to_string()), Ok(()));
    }

    #[tokio::test(start_paused = true)]
    async fn a_rejected_batcher_closes_its_outbox_before_it_drains_it() {
        // The rejection's terminal drain on a batcher no task runs: the
        // outbox is closed first and the drain follows, so a writer that
        // passed the sink's failure check before the rejection and sends
        // afterwards gets `Closed` for its command — an error it answers
        // itself, never a silence — while a command queued before is
        // drained, its permits back with its booking.
        let poster = ScriptedPoster::new(vec![]);
        let (tx, mut rx) = mpsc::channel(COMMANDS);
        let pool = Arc::new(Semaphore::new(4));
        let mut batcher = Batcher {
            held: Vec::new(),
            permits: Vec::new(),
            deadline: None,
            overdue: false,
            flight: None,
            request: None,
            retry_at: None,
            finishing: None,
            stop_by: None,
            stop_shared: Arc::new(std::sync::Mutex::new(None)),
            finish_failure: None,
            closing: false,
            poster,
            headers: Vec::new(),
            batch_records: 1,
            batch_secs: Duration::from_secs(60),
            failed: Arc::new(Mutex::new(Some("403 forbidden".to_string()))),
            bytes: Arc::new(AtomicU64::new(0)),
            side: Arc::new(OnceLock::new()),
        };
        let queued: Vec<_> = (0..2)
            .map(|_| Arc::clone(&pool).try_acquire_owned().expect("a permit"))
            .collect();
        tx.try_send(Command::Records(records(2), queued))
            .expect("queued before the rejection");
        assert_eq!(pool.available_permits(), 2);
        batcher.give_up_all(REJECTED, &mut rx);
        assert_eq!(
            pool.available_permits(),
            4,
            "the queued command was drained: its permits are back"
        );
        match tx.try_send(Command::Records(records(1), Vec::new())) {
            Err(TrySendError::Closed(_)) => {}
            Err(TrySendError::Full(_)) => panic!("admission is closed, not full"),
            Ok(()) => panic!("a send after the drain is refused, never lost in silence"),
        }
        assert!(
            matches!(
                rx.try_recv(),
                Err(tokio::sync::mpsc::error::TryRecvError::Disconnected)
            ),
            "nothing is left in the outbox"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn permits_are_freed_by_record_count_not_by_permit_object() {
        // One command of 4,096 records, batches of ten: the first flight
        // posts and frees exactly its ten units, and the second flight
        // holds the next ten against a destination that does not answer.
        // A further 4,086 records find the outbox full; ten more go in.
        // Were the units freed by permit object, the one object the command
        // carried would free all 4,096 at the first flight's end.
        let poster = ScriptedPoster::new(vec![
            Scripted::status(200),
            Scripted::after(200, Duration::from_secs(60)),
        ]);
        let mut sink = start(Arc::clone(&poster), &options("http://127.0.0.1:1/", 10, 60));
        sink.write_batch(&records(u64::try_from(OUTBOX_RECORDS).unwrap_or(u64::MAX)))
            .expect("every permit taken");
        settle().await;
        assert_eq!(
            bodies(&poster).len(),
            2,
            "the first posted, the second in flight"
        );
        match sink.write_batch(&records(
            u64::try_from(OUTBOX_RECORDS - 10).unwrap_or(u64::MAX),
        )) {
            Err(SinkError::Dropped { reason }) => assert_eq!(
                reason, "http_outbox",
                "the full outbox drops the batch under its own reason"
            ),
            other => panic!("ten units free, not 4,086: {other:?}"),
        }
        sink.write_batch(&records(10))
            .expect("exactly ten units are free");
    }
}
