//! The copy servo: selection, answer, and session-id copies, the
//! transport scheduler that orders them, and the notices each
//! transport's verdict posts.

use super::TuiApp;
use super::clipboard::CopyAnswer;
use super::clipboard::{
    CopyOutcomes, CopyVerdict, configured_copy_command, fenced_process_writes, next_attempt,
    transport_answer, transport_commands,
};
use super::{Arc, PoisonError};
use crate::message::ContentBlock;
use crate::message::TuiMessage;

impl TuiApp {
    /// Copy the most recent answer to the system clipboard.
    ///
    /// Walks the conversation back to the last assistant turn and lifts its
    /// text blocks (thinking and tool chrome aside), handing them to the same
    /// clipboard path a selection copy uses. With no answer yet it says so
    /// rather than copying an empty string.
    pub(in crate::app) fn copy_command(&mut self) {
        let answer = self
            .conversation
            .iter()
            .rev()
            .find_map(|message| match message {
                TuiMessage::Assistant { blocks, .. } => {
                    let text: String = blocks
                        .iter()
                        .filter_map(|block| match block {
                            ContentBlock::Text { text } => Some(text.as_str()),
                            _ => None,
                        })
                        .collect::<Vec<_>>()
                        .join("\n");
                    (!text.trim().is_empty()).then_some(text)
                }
                _ => None,
            });
        match answer {
            Some(text) => self.copy_selection_and_notice(&text),
            None => self.post_notice("no answer to copy yet".to_string()),
        }
    }

    /// Copy the live selection, if any.
    ///
    /// The terminal-standard copy chord. A span that covered no
    /// characters leaves the clipboard alone — the same discipline
    /// the release and the keyboard walk apply. A delivered copy
    /// lands its confirmation on the notice row, like every path.
    pub(in crate::app) fn copy_selection_now(&mut self) {
        let covered = self
            .pointer
            .selection
            .as_ref()
            .map(|selection| self.selection_text(selection));
        if let Some((text, covered_any)) = covered
            && covered_any
        {
            self.copy_selection_and_notice(&text);
        }
    }

    /// Hand a completed selection's text to the clipboard and say so.
    ///
    /// The funnel every copy path — the mouse release, the copy chord,
    /// and the keyboard walk's re-copy — delivers through, so each one
    /// posts from the same vocabulary on the notice row above the
    /// composer. Every copy takes its attempt id here and records it
    /// as the wording that holds the row; the immediate post answers
    /// with what the copier knows right now, and when the production
    /// chain has transports in flight, the frame drain replaces it
    /// with the same attempt's verdict — never with one older than
    /// what a newer copy already posted.
    pub(in crate::app) fn copy_selection_and_notice(&mut self, text: &str) {
        let attempt = next_attempt(&self.copy.copy_attempts);
        let answer = (self.copy.copier)(attempt, text);
        self.copy.posted_copy_attempt = attempt;
        let wording = copy_answer_notice(answer);
        if !wording.is_empty() {
            self.post_notice(wording.to_string());
        }
    }

    /// Copy the session id when the click landed inside its segment.
    ///
    /// Reads the span recorded by the last status-bar render; a click
    /// inside it routes the id through the same transport and notice
    /// path a text selection uses. Returns whether the click consumed
    /// itself here, so the caller can treat a bar click as handled.
    pub(in crate::app) fn copy_session_id_at(&mut self, column: u16, row: u16) -> bool {
        let Some((span_row, start, end)) = self.host.session_id_span.get() else {
            return false;
        };
        if row != span_row || column < start || column >= end {
            return false;
        }
        if let Some(id) = self.host.session_id.clone() {
            self.copy_selection_and_notice(&id);
        }
        true
    }
}

/// The notice wording a synchronous copy answer earns.
///
/// Word-for-word the vocabulary [`copy_verdict_notice`] settles on, so
/// the immediate phase never claims more than the phase after it.
#[must_use]
pub(in crate::app) fn copy_answer_notice(answer: CopyAnswer) -> &'static str {
    match answer {
        CopyAnswer::Verified => "selection copied",
        CopyAnswer::Unconfirmed => "",
        CopyAnswer::Failed => "copy failed — set display.copy_command",
    }
}

/// The notice wording a copy's verdict settles on.
///
/// A verified transport earned the plain claim; an escape that only
/// left the process says so; nothing at all names the escape hatch.
#[must_use]
pub(in crate::app) fn copy_verdict_notice(verdict: CopyVerdict) -> &'static str {
    if verdict.verified {
        "selection copied"
    } else if verdict.escape_written {
        ""
    } else {
        "copy failed — set display.copy_command"
    }
}

/// One copy's helper chain, run for the attempt `id` under its fence.
///
/// Handed the attempt's id, the counter it is fenced by, and the text;
/// answers whether a helper verified the delivery.
pub(in crate::app) type Deliver =
    Box<dyn FnOnce(u64, &std::sync::atomic::AtomicU64, &str) -> bool + Send>;

/// The ways a copy reaches the operator.
///
/// The terminal's escape, and the helper commands behind it. Production
/// builds the chain from the configuration and the environment; a pin names
/// its own, so a unit-test run writes nothing to the developer's terminal
/// or clipboard while the job count and the settle run as they do for real.
pub(in crate::app) struct Transports {
    /// Write the terminal's escape for the text.
    ///
    /// Answers whether its bytes left — the only signal available from this
    /// side.
    osc52: fn(&str) -> bool,

    /// Whether any helper is scheduled behind the escape.
    ///
    /// What the immediate answer to the operator claims: a helper may
    /// still verify the delivery the terminal has not confirmed.
    scheduled: bool,

    /// The helper chain, as [`Deliver`].
    ///
    /// Production runs the configured command and the host's transports; a
    /// pin's says when it is running and waits to be let go, so the job
    /// count is read while a helper is known to stand.
    deliver: Deliver,
}

impl Transports {
    /// The production chain.
    ///
    /// The escape, the configured command, and the host's transports as the
    /// environment names them, run in order under the attempt's fence.
    pub(in crate::app) fn from_environment(custom: Option<&str>) -> Self {
        let commands = transport_commands(configured_copy_command(custom));
        let scheduled = !commands.is_empty() || cfg!(target_os = "macos");
        Self {
            osc52: osc52_write,
            scheduled,
            deliver: Box::new(move |attempt, attempts, text| {
                fenced_process_writes(attempt, attempts, commands, text)
            }),
        }
    }

    /// A pin's chain.
    ///
    /// No escape leaves, and the delivery it names alone: a unit-test run
    /// writes nothing to the developer's terminal or clipboard, and the pin
    /// holds the helper's completion in its own hands.
    #[cfg(test)]
    pub(in crate::app) fn for_pin(deliver: Deliver) -> Self {
        Self {
            osc52: |_| true,
            scheduled: true,
            deliver,
        }
    }
}

/// The chain builder a copy state's copier reads: the configured command in, the transports out.
///
/// Production names [`Transports::from_environment`] — the escape, the
/// configured command, and the host's transports. A pin names its own: one
/// that records the command each copy was offered and answers a chain
/// writing nothing to the developer's terminal or clipboard, so a test of
/// the configured command's routing reads the command off the recorder
/// instead of off the clipboard.
pub(in crate::app) type TransportFactory = Arc<dyn Fn(Option<&str>) -> Transports + Send + Sync>;

/// Hand `text` to every transport in the chain, under the attempt's fence.
///
/// The terminal-side OSC 52 escape runs inline — one buffered write —
/// and every process transport moves to a background task bounded by
/// one shared kill deadline, so a hanging helper or a child that
/// never reads its stdin cannot freeze input and rendering. The
/// transports' jobs run through the ordered lane: each takes its
/// turn under the process-wide write lock, a turn granted after a
/// newer copy has started is declined outright, and a copy already
/// superseded before it queues never runs — a slow older helper
/// cannot land its text over a newer copy's transport delivery; an
/// escape-only copy made after the helper was dropped writes outside
/// the lane and stands on its own. The caller-stamped `attempt` rides
/// onto the verdict unchanged. The transports' verdict lands as a
/// follow-up notice through the render wake this pings; until then
/// the returned escape result is all the caller can honestly claim.
/// Failures stay silent per attempt: a copy that cannot be delivered
/// is a nuisance, not an error worth interrupting a session for.
///
/// The chain is the caller's: the copy state's copier names the
/// environment's through its [`TransportFactory`], and a pin names its own,
/// the job count and the settle running the same for both.
pub(in crate::app) fn copy_through(
    transports: Transports,
    attempt: u64,
    text: &str,
    attempts: &Arc<std::sync::atomic::AtomicU64>,
    outcomes: &CopyOutcomes,
    wake: &Arc<event_listener::Event>,
) -> CopyAnswer {
    let Transports {
        osc52,
        scheduled,
        deliver,
    } = transports;
    let escape_written = osc52(text);
    let answer = transport_answer(escape_written, scheduled);
    if !scheduled {
        return answer;
    }
    let outcomes = Arc::clone(outcomes);
    let wake = Arc::clone(wake);
    let attempts = Arc::clone(attempts);
    let text = text.to_string();
    COPY_JOBS.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    let job = move || {
        let verified = deliver(attempt, &attempts, &text);
        let mut slot = outcomes.lock().unwrap_or_else(PoisonError::into_inner);
        slot.push(CopyVerdict {
            attempt,
            escape_written,
            verified,
        });
        COPY_JOBS.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
        wake.notify(1);
    };
    if tokio::runtime::Handle::try_current().is_ok() {
        drop(tokio::task::spawn_blocking(job));
    } else {
        drop(std::thread::spawn(job));
    }
    answer
}

/// The copy jobs in flight, on the blocking pool or a thread of their own.
///
/// Counted for the exit: a helper that is the selection's only transport,
/// where the terminal ignores OSC 52, must get to send it before the
/// runtime is shut down in the background and the process leaves.
static COPY_JOBS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Wait for every copy job in flight to finish, up to `bound`.
///
/// Called by the exit ahead of the runtime's background shutdown, which
/// would otherwise let the process leave with a helper still sending; a
/// helper that hangs costs the exit the bound and no more. Whether
/// everything finished by then.
pub fn settle_copies(bound: std::time::Duration) -> bool {
    let deadline = std::time::Instant::now()
        .checked_add(bound)
        .unwrap_or_else(std::time::Instant::now);
    while COPY_JOBS.load(std::sync::atomic::Ordering::SeqCst) > 0 {
        if std::time::Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    true
}

/// Write the OSC 52 clipboard escape for `text`.
///
/// Both terminator spellings are written — BEL and ST — because a few
/// terminals accept only one of them. The write is the only signal
/// available from this side: acceptance by the receiving terminal is
/// unknowable, so success here means the bytes left and nothing more.
fn osc52_write(text: &str) -> bool {
    use std::io::Write as _;

    use base64::Engine as _;

    let encoded = base64::engine::general_purpose::STANDARD.encode(text);
    let mut stdout = std::io::stdout();
    stdout
        .write_all(format!("\x1b]52;c;{encoded}\x07").as_bytes())
        .is_ok()
        && stdout
            .write_all(format!("\x1b]52;c;{encoded}\x1b\\").as_bytes())
            .is_ok()
        && stdout.flush().is_ok()
}
