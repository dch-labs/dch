//! The TUI event loop: terminal input, the render notify, and the
//! periodic ticks selected against each other, a frame drawn only
//! when something changed and a full repaint claimed when the
//! screen and the buffer can no longer be assumed to agree.
//!
//! The loop measures itself as it runs: a cycle is one wake to the next,
//! an input latency is the channel to the frame it caused, and the
//! second of drawing that closes on a draw reports both — with the
//! frame lane's counters — as a `tui.frame` record; every draw says its
//! duration and cause as a `tui.draw` record at trace.

use std::sync::Arc;
use std::time::{Duration, Instant};

use ratatui::backend::Backend;
use tokio::sync::mpsc::UnboundedReceiver;

use crate::events::TerminalEvents;
use crate::permission::PermissionRequest;
use crate::question::QuestionPrompt;
use crate::queue::SessionUpdate;

use super::TuiApp;
use super::exit::QuitState;
use super::questions::PendingQuestion;

impl TuiApp {
    /// Run the UI event loop until the user exits.
    ///
    /// Waits on the seven sources its `WakeSources` holds — see
    /// `await_wake` — and draws only when a wake leaves a frame
    /// owed; a full repaint claimed after the wake makes the frame a
    /// repaint's. A notify listener stays registered across draws and
    /// event handling, so a notification sent while the loop is busy
    /// is delivered on the next iteration rather than lost.
    /// Background redraws are frame-capped: a notify renders at most
    /// once per frame interval, a request arriving sooner parks
    /// itself for the tick to claim, and any queued graduation
    /// forces the frame. Input-driven redraws are not capped. The
    /// tick redraws while tool calls are in flight (keeping their
    /// elapsed stamps live), claims parked background requests, and
    /// otherwise draws nothing. The loop measures itself as it goes —
    /// a cycle per wake, a sample per input that ended in a frame, one
    /// `tui.frame` record per second of drawing — through its
    /// `CycleStats`. The caller owns terminal setup and
    /// teardown.
    ///
    /// # Errors
    /// Propagates terminal draw failures; the caller's guard still
    /// restores the terminal.
    pub async fn run<B: Backend>(
        &mut self,
        terminal: &mut ratatui::Terminal<B>,
    ) -> Result<(), Box<dyn std::error::Error>> {
        self.quit = QuitState::default();
        self.pacing.full_repaint_due = Some(Instant::now());
        let notify = Arc::clone(&self.state.render_notify);
        let mut sources = WakeSources::spawn(self, &notify);
        self.input_quiesce = Some(sources.events.quiesce_handle());
        self.draw_startup(terminal)?;

        while !self.quit.requested {
            let Some(wake) = self.await_wake(&mut sources, &notify).await? else {
                return Ok(());
            };
            self.pacing.cycle.note_wake(wake.at);
            let mut needs_redraw = wake.redraw;
            let mut cause = wake.cause;
            if self.questions.retire_withdrawn_questions() {
                needs_redraw = true;
            }
            if self.take_full_repaint() {
                if let Err(err) = terminal.clear() {
                    tracing::warn!("full repaint clear failed: {err}");
                }
                needs_redraw = true;
                cause = RedrawCause::Repaint;
            }
            if needs_redraw {
                let theme_burst = self.browse.pending_theme_osc.take();
                let took = self.draw_frame(terminal, theme_burst)?;
                self.note_frame(took, cause);
            }
        }
        Ok(())
    }

    /// Draw the frames the session opens on, each counted as a loop draw.
    ///
    /// The first frame, and the second when a startup background query
    /// answered and the frame is drawn again over a cleared screen: both
    /// through [`Self::note_frame`] with the `Repaint` cause, as every
    /// loop draw is, so each painted startup frame is a `tui.draw` record
    /// and the frame window's count holds it.
    ///
    /// # Errors
    ///
    /// The terminal's draw or clear error.
    fn draw_startup<B: Backend>(
        &mut self,
        terminal: &mut ratatui::Terminal<B>,
    ) -> std::io::Result<()> {
        let started = Instant::now();
        terminal.draw(|frame| self.render(frame))?;
        self.note_frame(started.elapsed(), RedrawCause::Repaint);
        if self.retry_the_startup_background_ask() {
            terminal.clear()?;
            let started = Instant::now();
            terminal.draw(|frame| self.render(frame))?;
            self.note_frame(started.elapsed(), RedrawCause::Repaint);
        }
        Ok(())
    }

    /// Wait for the next wake and handle it: whether a frame is owed,
    /// which arm asked, and when the wait ended.
    ///
    /// One `select!` over the seven sources, each arm doing the work the
    /// loop always did for it and naming its [`RedrawCause`]. The sources
    /// are taken apart into their fields first, since the select holds
    /// every arm's future — and so its borrow — until one completes. The
    /// events arm stamps the instant the select returned, before anything
    /// is handled — see [`Self::wake_on_event`]. A receiver whose channel
    /// closed is dropped from the sources before the answer. `None`
    /// answers a closed input channel: the loop's exit, not an error.
    ///
    /// # Errors
    /// The terminal's read error, and a drain's.
    async fn await_wake(
        &mut self,
        sources: &mut WakeSources,
        notify: &event_listener::Event,
    ) -> std::io::Result<Option<Wake>> {
        let WakeSources {
            events,
            listener,
            tick,
            animation,
            permission_rx,
            question_rx,
            session_rx,
            permission_closed,
            question_closed,
            session_closed,
        } = sources;
        let woken = tokio::select! {
            maybe_event = events.recv() => {
                return self.wake_on_event(maybe_event, events);
            }
            () = &mut *listener => Some(stamped(RedrawCause::Stream, |_| {
                self.notify_wake(notify, listener)
            })),
            maybe_question = next(question_rx) => Some(stamped(RedrawCause::Stream, |_| {
                self.wake_on_question(maybe_question, question_rx, question_closed)
            })),
            _instant = tick.tick() => Some(stamped(RedrawCause::Stream, |at| self.tick_wake(at))),
            _anim = animation.tick() => Some(stamped(RedrawCause::Animation, |_| {
                self.wake_on_animation()
            })),
            maybe_request = next(permission_rx) => Some(stamped(RedrawCause::Stream, |_| {
                self.wake_on_permission(maybe_request, permission_rx, permission_closed)
            })),
            maybe_update = next(session_rx) => Some(stamped(RedrawCause::Stream, |_| {
                self.wake_on_update(maybe_update, session_closed)
            })),
        };
        sources.settle();
        Ok(woken)
    }

    /// The events arm: handle what arrived, drain what is ready, and say
    /// whether a frame is owed.
    ///
    /// Two instants serve two measures. The instant the select returned
    /// is taken before anything is handled and is the wake every cycle is
    /// counted from. The instant the reader queued the event — stamped
    /// before the channel, so the channel's wait is in it — is, when an
    /// input leaves a frame owed, the sample the next completed draw
    /// settles: input latency is arrival to drawn. Input handled anywhere
    /// in the burst counts, the first event and the drained ones alike,
    /// each from its own arrival — a focus regained ahead of a typed key
    /// still samples the key, from the key's arrival and not the focus's,
    /// and two keys in one burst are two samples; a burst of focus events
    /// alone records no input stamp, so a later stream draw is never
    /// charged to it. A resize or a focus regained asks for a repaint and
    /// says so, behind a key as ahead of one.
    ///
    /// # Errors
    /// The terminal's read error, and a drain's.
    fn wake_on_event(
        &mut self,
        maybe_event: Option<std::io::Result<crate::events::Stamped>>,
        events: &mut TerminalEvents,
    ) -> std::io::Result<Option<Wake>> {
        self.wake_on_event_with(maybe_event, || events.poll())
    }

    /// [`Self::wake_on_event`] over a drain the caller names: the pin's
    /// entrance, where the burst is fed rather than read.
    ///
    /// # Errors
    ///
    /// The first event's read error, and a drain's.
    fn wake_on_event_with(
        &mut self,
        maybe_event: Option<std::io::Result<crate::events::Stamped>>,
        mut drain: impl FnMut() -> Option<Result<crate::events::Stamped, std::io::Error>>,
    ) -> std::io::Result<Option<Wake>> {
        let Some(result) = maybe_event else {
            return Ok(None);
        };
        let (arrived, event) = result?;
        let at = Instant::now();
        let repaint = repaint_cause(&event);
        let first_handled = self.handle_event(&event);
        let burst = self.drain_burst(&mut drain)?;
        let mut inputs = burst.inputs;
        if first_handled && !repaint {
            inputs.insert(0, arrived);
        }
        let handled = first_handled || burst.redraw;
        let cause = if repaint || burst.repaint {
            RedrawCause::Repaint
        } else {
            RedrawCause::Input
        };
        for taken in inputs {
            self.pacing.cycle.note_input(taken);
        }
        Ok(Some(Wake {
            redraw: handled,
            cause,
            at,
        }))
    }

    /// The questions arm: land what arrived, or note the channel closed.
    ///
    /// A prompt is landed into the questions the view holds, or queued for
    /// the engine's next ask when no receiver stands yet; an arm that
    /// answered `None` raises the closed flag and owes no frame. Returns
    /// whether a frame is owed.
    fn wake_on_question(
        &mut self,
        landed: Option<QuestionPrompt>,
        rx: &mut Option<UnboundedReceiver<QuestionPrompt>>,
        closed: &mut bool,
    ) -> bool {
        let Some(prompt) = landed else {
            *closed = true;
            return false;
        };
        if let Some(rx) = rx.as_mut() {
            self.questions.land_question_requests(prompt, rx);
        } else {
            self.questions
                .pending_questions
                .push_back(PendingQuestion::new(prompt));
        }
        true
    }

    /// The permissions arm: land what arrived, or note the channel closed.
    ///
    /// A request is landed into the permissions the view shows, or queued
    /// when no receiver stands yet; an arm that answered `None` raises the
    /// closed flag and owes no frame. Returns whether a frame is owed.
    fn wake_on_permission(
        &mut self,
        landed: Option<PermissionRequest>,
        rx: &mut Option<UnboundedReceiver<PermissionRequest>>,
        closed: &mut bool,
    ) -> bool {
        let Some(request) = landed else {
            *closed = true;
            return false;
        };
        if let Some(rx) = rx.as_mut() {
            self.permission.land_permission_requests(request, rx);
        } else {
            self.permission.pending_permissions.push_back(request);
        }
        true
    }

    /// The session-updates arm: apply what arrived, or note the channel
    /// closed.
    ///
    /// An update is applied to the app as the driver published it; an arm
    /// that answered `None` raises the closed flag and owes no frame.
    /// Returns whether a frame is owed.
    fn wake_on_update(&mut self, landed: Option<SessionUpdate>, closed: &mut bool) -> bool {
        let Some(update) = landed else {
            *closed = true;
            return false;
        };
        self.apply_session_update(update);
        true
    }
    /// The animation arm: count the beat when something animates, and say
    /// whether it asked for a frame.
    ///
    /// The count joins the frame lane's `anim_wakes`, so a reader sees how
    /// many of a second's wakes were the spinner's; a display at rest
    /// animates nothing, counts nothing and asks for no frame.
    fn wake_on_animation(&mut self) -> bool {
        let animating = self.pulse_animation_living();
        if animating {
            self.pacing.frame_stats.anim_wakes =
                self.pacing.frame_stats.anim_wakes.saturating_add(1);
        }
        animating
    }

    /// Count one drawn frame and say what it cost.
    ///
    /// The draw's own duration is `took`, already read by
    /// [`Self::draw_frame`]. The end of the draw settles the input sample
    /// the events arm may have stamped; the second's cycle and input
    /// figures are read off the rings before the draw joins the counters,
    /// so a second's lane reports the wakes that led up to it; and the
    /// rollover empties both rings, so the next second's figures are its
    /// own. Every draw says its duration and cause as a `tui.draw` record
    /// at trace, which the relay lifts only at `trace` detail.
    fn note_frame(&mut self, took: Duration, cause: RedrawCause) {
        self.note_frame_at(took, cause, Instant::now());
    }

    /// [`Self::note_frame`] with the draw's completion given.
    ///
    /// The pins' entrance, where a second can pass without the wall clock.
    fn note_frame_at(&mut self, took: Duration, cause: RedrawCause, drawn: Instant) {
        self.pacing.cycle.settle_input(drawn);
        let took_ms = u64::try_from(took.as_millis()).unwrap_or(u64::MAX);
        tracing::trace!(
            target: "dch::tui",
            kind = "tui.draw",
            took_ms,
            cause = cause.as_str(),
            "frame drawn"
        );
        self.pacing.frame_stats.closing = SecondSamples {
            cycle: self.pacing.cycle.cycle_percentiles(),
            input: self.pacing.cycle.input_percentiles(),
            rows: self.pacing.last_layout_lines,
        };
        match self.pacing.frame_stats.note_draw(took, drawn) {
            Noted::Open => {}
            Noted::Opened => {
                // The window's epoch is this draw. The wakes counted before
                // it were idle timer wakes of the wait for the first draw,
                // and belong to no second: dropped here, while the input
                // sample this draw settled stands in the closing figures.
                self.pacing.cycle.forget_wakes();
            }
            Noted::Lane(lane) => {
                self.pacing.cycle.reset();
                note_frame_lane(&lane);
            }
        }
    }

    /// Draw one frame, closing a parked theme burst's window whether
    /// the draw succeeds or fails.
    ///
    /// A parked burst brackets the frame's cell diff with the
    /// synchronized-output window so the theme's canvas write lands
    /// as the burst's final beat. The close is owed when the draw
    /// fails as well: the restore bytes the caller's terminal guard
    /// writes after the error must not sit inside a window that never
    /// ends — a terminal implementing the mode buffers a window's
    /// content until it closes and would never paint the restore — so
    /// the closing write goes out before the draw's error escapes.
    ///
    /// # Errors
    /// Propagates the terminal draw's error, with the burst's window
    /// close already written.
    pub(super) fn draw_frame(
        &mut self,
        terminal: &mut ratatui::Terminal<impl ratatui::backend::Backend>,
        theme_burst: Option<(ratatui::style::Color, ratatui::style::Color)>,
    ) -> std::io::Result<Duration> {
        if theme_burst.is_some() {
            crate::terminal::begin_synchronized_output();
        }
        let started = Instant::now();
        let drawn = terminal.draw(|frame| self.render(frame));
        let took = started.elapsed();
        if let Some((background, primary)) = theme_burst {
            crate::terminal::finish_theme_burst(background, primary);
        }
        drawn.map(|_| took)
    }
}
/// The minimum spacing between background-initiated frames.
///
/// Redraws requested through the shared notify are coalesced to at
/// most one per interval, so a burst of stream deltas costs one
/// frame whatever the token rate.
pub(crate) const FRAME_INTERVAL: Duration = Duration::from_millis(16);

/// How long a frame-lane window stands before it reports and reopens.
///
/// One second: long enough that a slow frame shows up as a rate a
/// reader can act on rather than as one sample, short enough that the
/// lane answers a question asked about the moment just now. Chosen to
/// match the log line's own promise, which names the figure per second.
pub(crate) const FRAME_REPORT_SECONDS: std::time::Duration = std::time::Duration::from_secs(1);

/// The frame lane's per-second counters.
///
/// Reset each time a second's line is logged; each reopened window
/// opens at the draw that closed the last, and a lane that never
/// draws logs nothing at all.
#[derive(Default)]
pub(crate) struct FrameStats {
    /// Animation-lane wakes this second.
    ///
    /// Only beats whose gate found something animating are counted,
    /// so the figure measures drawn frames rather than raw timer
    /// ticks; it feeds the per-second frame-lane debug line and
    /// drops back to zero once that line is logged.
    pub(crate) anim_wakes: u32,

    /// Terminal draws this second.
    ///
    /// Counted after each draw the run loop puts on screen, whatever
    /// lane requested the frame; the number feeds the per-second
    /// frame-lane debug line and resets to zero when that line is
    /// logged.
    pub(crate) draws: u32,

    /// The slowest single draw's duration this second.
    ///
    /// `None` until the second's first draw completes, then the
    /// running maximum over every measured draw; the debug line
    /// reports it in whole milliseconds — zero while `None` — and
    /// the per-second reset returns it to `None`.
    pub(crate) worst_draw: Option<std::time::Duration>,

    /// When the current second started.
    ///
    /// `None` until the run's first draw, whose instant becomes the
    /// epoch; each later draw compares its own clock against that
    /// instant, and the rollover that logs a second's line moves the
    /// epoch to the rollover instant so the next window measures a
    /// full second.
    pub(crate) second_start: Option<std::time::Instant>,

    /// The second's cycle and input figures and its row count, as the
    /// draw site reads them before each draw.
    ///
    /// Set before every draw and read when the second closes: the cycle
    /// and input samples live in [`CycleStats`], which empties at the
    /// rollover, so the lane reads them here rather than reaching into
    /// the pacing state itself. A second that closes on its first draw
    /// reports the defaults — no figures, no rows.
    pub(crate) closing: SecondSamples,
}

impl FrameStats {
    /// Count one draw, and hand out the frame lane when its second ends.
    ///
    /// Every draw joins the count and the running worst. The window
    /// opens on the draw that finds it shut, and its epoch is that
    /// draw's own instant: the window always measures a full span of
    /// draws, so a second of quiet reports an honest zero rather than
    /// closing on the draw that happened to stand there. Once an epoch
    /// has stood [`FRAME_REPORT_SECONDS`] its counters go out as a
    /// [`FrameLane`] and a fresh window opens at that draw; until then
    /// nothing is reported.
    pub(crate) fn note_draw(
        &mut self,
        took: std::time::Duration,
        now: std::time::Instant,
    ) -> Noted {
        self.draws = self.draws.saturating_add(1);
        self.worst_draw = Some(match self.worst_draw {
            Some(worst) if worst >= took => worst,
            _ => took,
        });
        let Some(epoch) = self.second_start else {
            self.second_start = Some(now);
            return Noted::Opened;
        };
        if now.duration_since(epoch) < FRAME_REPORT_SECONDS {
            return Noted::Open;
        }
        let lane = FrameLane {
            anim_wakes: self.anim_wakes,
            draws: self.draws,
            worst_draw_ms: u64::try_from(self.worst_draw.map_or(0, |d| d.as_millis()))
                .unwrap_or(u64::MAX),
            cycle_p50_ms: self.closing.cycle.map_or(0, |figures| figures.0),
            cycle_p95_ms: self.closing.cycle.map_or(0, |figures| figures.1),
            cycle_max_ms: self.closing.cycle.map_or(0, |figures| figures.2),
            input_p50_ms: self.closing.input.map(|figures| figures.0),
            input_p95_ms: self.closing.input.map(|figures| figures.1),
            input_max_ms: self.closing.input.map(|figures| figures.2),
            rows: self.closing.rows,
        };
        *self = FrameStats {
            second_start: Some(now),
            ..FrameStats::default()
        };
        Noted::Lane(lane)
    }
}

/// What one counted draw found.
///
/// The window still open, just opened by this draw, or closed by it.
pub(crate) enum Noted {
    /// The window stands open.
    ///
    /// Nothing is due.
    Open,

    /// This draw opened the window.
    ///
    /// Its epoch is the draw's instant.
    Opened,

    /// This draw closed the window.
    ///
    /// Its second's lane.
    Lane(FrameLane),
}

/// One closed second of frame-lane counters, ready for the log.
///
/// The numbers the per-second line carries, read off the window as it
/// closes: what animated, what was drawn, and the slowest single draw
/// in whole milliseconds.
pub(crate) struct FrameLane {
    /// Wakes the animation lane asked for during the window.
    ///
    /// Counted only on beats whose gate found something on screen
    /// animating, so the figure measures frames the lane actually
    /// requested rather than raw timer ticks; it reaches the log as
    /// the window closes and the reopened window starts again at zero.
    pub(crate) anim_wakes: u32,

    /// Draws the run loop put on screen during the window.
    ///
    /// Counted after every draw whatever lane requested it, so the
    /// figure reads as painted frames rather than requested ones —
    /// the two differ whenever a beat's work coalesced into a single
    /// frame.
    pub(crate) draws: u32,

    /// The window's slowest single draw, in whole milliseconds.
    ///
    /// The maximum over every measured draw, not the last one, so a
    /// laggy frame early in the second is still what the line reports;
    /// whole milliseconds is the resolution the lane is worth reading
    /// at, and a window that measured no draw reports zero.
    pub(crate) worst_draw_ms: u64,

    /// The second's cycle p50, in whole milliseconds.
    ///
    /// Nearest-rank over the second's own samples — every wake-to-wake
    /// span the loop counted while the second stood, at most the last
    /// [`CYCLE_RING`] of them — so the figure says how long a typical
    /// turn of the loop took while it was drawing; zero when the second
    /// counted no cycle.
    pub(crate) cycle_p50_ms: u64,

    /// The second's cycle p95, in whole milliseconds.
    ///
    /// The same samples' ninety-fifth percentile: the loop's slow turns,
    /// read beside the median to tell a uniformly slow loop from one with
    /// spikes.
    pub(crate) cycle_p95_ms: u64,

    /// The second's slowest cycle, in whole milliseconds.
    ///
    /// The maximum of the same samples, which an idle moment inside a
    /// drawn second shows as one long wake-to-wake span.
    pub(crate) cycle_max_ms: u64,

    /// The second's input latency p50, in whole milliseconds.
    ///
    /// Nearest-rank over the input samples the second's draws settled —
    /// each the channel's arrival of an input the app acted on to the end
    /// of the frame it caused. `None` when the second settled no input, so
    /// a stream-only second reports no input figure at all rather than a
    /// zero.
    pub(crate) input_p50_ms: Option<u64>,

    /// The second's input latency p95, in whole milliseconds.
    ///
    /// The same samples' ninety-fifth percentile; `None` with the p50. The
    /// figure the `dch.tui.input_p95_ms` gauge is set from, and the one the
    /// reader's frame block reports as the worst input latency.
    pub(crate) input_p95_ms: Option<u64>,

    /// The second's slowest input latency, in whole milliseconds.
    ///
    /// The maximum of the same samples; `None` with the p50. Kept beside
    /// the percentiles so a reader sees the worst wait without a bucket,
    /// however few the samples.
    pub(crate) input_max_ms: Option<u64>,

    /// The transcript rows the second's last layout produced.
    ///
    /// The merged cache's line count the painter draws from, as the
    /// closing draw's layout left it: the size the frame had to put on
    /// screen, for reading a slow second's draw against.
    pub(crate) rows: usize,
}

/// The frame lane's pacing state: the redraw cap, the repaint debts,
/// and the layout's recorded geometry.
///
/// Everything the run loop's timing decisions read — the parked
/// redraw a tick claims, the frame-interval stamp, the full-repaint
/// debt a focus regain arms, and the layout line and viewport counts
/// the scroll's compensation arithmetic needs between frames.
#[derive(Default)]
pub(crate) struct FramePacing {
    /// Whether a capped background redraw is still owed.
    ///
    /// Set when a notify arrives inside the frame interval; the
    /// periodic tick claims it so a stream's tail renders even if no
    /// further delta arrives.
    pub(crate) render_pending: bool,

    /// When the last background-initiated frame rendered.
    ///
    /// Gates redraws to one per [`FRAME_INTERVAL`]; `None` until the
    /// first background frame.
    pub(crate) last_frame: Option<Instant>,

    /// Total lines the previous layout produced.
    ///
    /// While detached, each layout compensates the scroll offset for
    /// growth or shrinkage since this value, holding the viewport
    /// steady as the streaming region extends below it or collapses.
    pub(crate) last_layout_lines: usize,

    /// The viewport height the last layout measured.
    ///
    /// The jump's arithmetic needs the top row's absolute index —
    /// total minus viewport minus offset — outside the render pass,
    /// so the same settle that records the line count records the
    /// pane height it laid out against.
    pub(crate) last_layout_viewport: usize,

    /// The frame lane's own bookkeeping, for the log.
    ///
    /// One line per drawn second under `RUST_LOG=dch_tui::frames=debug`
    /// — a lane that never draws logs nothing — naming:
    /// how many animation wakes fired, how many terminal draws ran,
    /// and the slowest draw's duration — the three numbers that
    /// separate a stalled wake lane (wakes low), a blocked loop
    /// (wakes high, draws low), and a slow terminal (draws high with
    /// a large worst draw) at a glance.
    pub(crate) frame_stats: FrameStats,

    /// The loop's own timing: a cycle per wake, a sample per input.
    ///
    /// Fed by the run loop — [`CycleStats::note_wake`] at every wake,
    /// [`CycleStats::note_input`] when an input leaves a frame owed,
    /// [`CycleStats::settle_input`] when that frame is drawn — and read
    /// into the frame lane as each second closes, which empties it.
    pub(crate) cycle: CycleStats,

    /// The pulse painter's clock, pinned by the glow pins.
    ///
    /// Exists only in the test build: `None` leaves the painter on
    /// the real clock, while a pin sets both the run's anchor and
    /// this clock so the asserted phase is the phase the math
    /// derives, whatever the runner's scheduling.
    #[cfg(test)]
    pub(crate) pulse_clock: std::cell::Cell<Option<Instant>>,

    /// The instant the terminal regained focus and a whole-screen
    /// repaint is still owed, if one is.
    ///
    /// Set when the terminal regains focus: some terminals skip
    /// painting while their window is hidden or occluded, so frames
    /// drawn during that time leave stale cells that the incremental
    /// diff cannot know about. The run loop claims it, clears the
    /// screen, and lets the next draw repaint every cell — the same
    /// full repaint a resize forces.
    pub(crate) full_repaint_due: Option<Instant>,
}

impl FramePacing {
    /// Spend the parked redraw request, stamping the frame time.
    ///
    /// `false`, and nothing moved, while no request is parked;
    /// otherwise the request is spent, `last_frame` takes `now` so the
    /// interval restarts from the frame it pays for, and the answer is
    /// `true` without a look at the interval — the tick that asks is
    /// owed the frame whenever it lands. The reasoning behind that
    /// reading is on the public claim, `TuiApp::take_pending_redraw`.
    pub(super) fn take_pending_redraw(&mut self, now: Instant) -> bool {
        if !self.render_pending {
            return false;
        }
        self.render_pending = false;
        self.last_frame = Some(now);
        true
    }

    /// The instant the strip animates against: a pin's clock when one
    /// stands, the real clock otherwise.
    ///
    /// The glow's phase is a pure function of the time since the
    /// run's anchor, so a pin that fixes both ends asserts an exact
    /// brightness instead of racing the milliseconds between setting
    /// the anchor and drawing the frame.
    pub(super) fn pulse_now(&self) -> Instant {
        #[cfg(test)]
        if let Some(pinned) = self.pulse_clock.get() {
            return pinned;
        }
        #[cfg(not(test))]
        let _ = self;
        Instant::now()
    }
}

/// Which arm of the run loop's select asked for the frame.
///
/// The `tui.draw` record's `cause`: the arm that woke the loop, so a
/// reader tells an input's frame from a stream's, an animation beat's
/// from a repaint's.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RedrawCause {
    /// The terminal's input: a key, a paste, a mouse event.
    ///
    /// The frame that applied the input; the input's own latency is
    /// settled by this frame and sampled.
    Input,

    /// The run's own activity: the engine's notify, the tick, a landed
    /// question, permission or session update.
    ///
    /// Everything that is not the terminal or the spinner: a stream frame
    /// is the loop catching up with the engine, and a reader tells a busy
    /// run from a busy keyboard by this cause against `input`.
    Stream,

    /// The animation lane's beat.
    ///
    /// A frame for what animates alone, with no event behind it: the
    /// spinner and the elapsed figures while a run or a tool call is in
    /// flight. A display at rest animates nothing, so this cause never
    /// appears in an idle session's records.
    Animation,

    /// A whole-screen repaint: a focus regained, a resize, or a repaint
    /// debt the loop claimed after the select.
    ///
    /// Overriding whichever cause the wake carried, since the frame that
    /// follows clears the screen first; the costliest frame, and the one a
    /// reader wants counted apart.
    Repaint,
}

impl RedrawCause {
    /// The wire spelling, the `tui.draw` record's `cause`.
    ///
    /// One lowercase word, so a reader groups draws by the arm that asked;
    /// the `tui.draw` record carries it verbatim, and the reader prints it
    /// after the draw's duration.
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::Input => "input",
            Self::Stream => "stream",
            Self::Animation => "animation",
            Self::Repaint => "repaint",
        }
    }
}

/// One wake of the run loop: what it owes, which arm asked, and when the
/// wait ended.
///
/// Made by the arm that handled the wake, read by the loop: the cycle is
/// measured from one wake's instant to the next's, and the draw, when one
/// is owed, is recorded under the cause.
pub(crate) struct Wake {
    /// Whether a frame is owed.
    ///
    /// Set by the arm that handled the wake: an event that changed nothing
    /// and a beat with nothing to animate ask for none.
    pub(crate) redraw: bool,

    /// The arm that asked.
    ///
    /// Named even for a wake that owes no frame, so the figures count a
    /// cause by the loop's own record.
    pub(crate) cause: RedrawCause,

    /// The instant the wake was stamped.
    ///
    /// For every arm, the instant the select returned, before anything was
    /// handled: the end of the cycle this wake closes and the start of the
    /// next, which then spans the handling too — an update that takes long
    /// to apply is charged to the cycle it woke. The events arm builds its
    /// own wake over the same instant, and reads the input sample from the
    /// event's arrival instead.
    pub(crate) at: Instant,
}

impl Wake {
    /// A wake at `at`, the instant its arm was taken.
    ///
    /// Made by [`stamped`] for every arm but the events one.
    fn at(at: Instant, redraw: bool, cause: RedrawCause) -> Self {
        Self { redraw, cause, at }
    }
}

/// Run an arm's work under the wake it answers, stamped before the work.
///
/// The instant is taken here, once, ahead of `work` and handed to it: the
/// cycle this wake closes spans the wait and the handling alike, so an
/// update that takes long to apply is charged to the cycle it woke, not
/// pushed into the next wake's. Every arm but the events one goes through
/// here; that one builds its own wake over the same rule.
fn stamped(cause: RedrawCause, work: impl FnOnce(Instant) -> bool) -> Wake {
    let at = Instant::now();
    Wake::at(at, work(at), cause)
}

/// What a drained burst of events did.
///
/// What a drained burst holds for the frame telemetry.
#[derive(Default)]
pub(crate) struct Drain {
    /// Whether anything in the burst requires a redraw.
    ///
    /// A handled event, or a quit.
    pub(crate) redraw: bool,

    /// The arrival at the channel of each input the burst handled.
    ///
    /// One sample per input, from its own arrival to the draw that
    /// completed first after the burst — two keys in one burst are two
    /// samples, not one of the later key.
    pub(crate) inputs: Vec<Instant>,

    /// Whether any drained event asks for a repaint by itself.
    ///
    /// A resize or a focus regained behind a typed key makes the frame a
    /// repaint's, as the same event does when it wakes the loop itself.
    pub(crate) repaint: bool,
}

/// Whether an event asks for a repaint by itself.
///
/// A resize, or the focus regained. One that does is no input, whatever
/// handling it takes.
pub(crate) fn repaint_cause(event: &crossterm::event::Event) -> bool {
    matches!(
        event,
        crossterm::event::Event::Resize(..) | crossterm::event::Event::FocusGained
    )
}

/// The sources the run loop selects over, and the flags their closed
/// channels raise.
///
/// Taken off the app once, at the loop's start, and owned by the loop:
/// the terminal's events, the render notify's listener, the two clocks,
/// and the three channels the host and the engine land work on. A
/// channel that closes is dropped from here, so a later select parks on
/// it instead of spinning.
pub(crate) struct WakeSources {
    /// The terminal's events, read on their own thread.
    ///
    /// A thread of its own, so the terminal's blocking read never holds
    /// the loop's thread; the loop takes what the thread queued.
    events: TerminalEvents,

    /// The render notify's listener, re-registered at every wake.
    ///
    /// A listener is spent by one notification, so the loop registers the
    /// next before it parks again.
    listener: event_listener::EventListener,

    /// The loop's coarse beat.
    ///
    /// The coarse clock: its wake counts as the run's own activity, and
    /// whether it owes a frame is [`TuiApp::tick_wake`]'s to say.
    tick: tokio::time::Interval,

    /// The animation lane's beat.
    ///
    /// The fast clock, quick enough for the spinner; its wake owes a frame
    /// only while something on screen animates.
    animation: tokio::time::Interval,

    /// The engine's permission requests.
    ///
    /// `None` once the channel closed and was dropped, so the select
    /// parks on it no longer.
    permission_rx: Option<UnboundedReceiver<PermissionRequest>>,

    /// The ask tool's questions.
    ///
    /// `None` once the channel closed and was dropped, so the select parks
    /// on it no longer and a closed channel costs the loop nothing.
    question_rx: Option<UnboundedReceiver<QuestionPrompt>>,

    /// The session driver's updates.
    ///
    /// `None` once the channel closed and was dropped, so the select parks
    /// on it no longer and a closed channel costs the loop nothing.
    session_rx: Option<UnboundedReceiver<SessionUpdate>>,

    /// Set when the permission channel answered closed.
    ///
    /// Read by the next settle, which drops the receiver and clears it, so
    /// a close is acted on once however many wakes saw the channel answer
    /// `None`.
    permission_closed: bool,

    /// Set when the question channel answered closed.
    ///
    /// Read by the next settle, which drops the receiver and clears it, so
    /// a close is acted on once however many wakes saw the channel answer
    /// `None`.
    question_closed: bool,

    /// Set when the session channel answered closed.
    ///
    /// Read by the next settle, which drops the receiver and clears it, so
    /// a close is acted on once however many wakes saw the channel answer
    /// `None`.
    session_closed: bool,
}

impl WakeSources {
    /// Take the receivers off the app and start both clocks.
    ///
    /// The three channels move out of the app, which keeps no handle to
    /// them from here on; the animation clock delays a missed beat rather
    /// than bursting after it.
    fn spawn(app: &mut TuiApp, notify: &event_listener::Event) -> Self {
        let tick = tokio::time::interval(TICK_INTERVAL);
        let mut animation = tokio::time::interval(ANIMATION_INTERVAL);
        animation.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        Self {
            events: TerminalEvents::spawn(),
            listener: notify.listen(),
            tick,
            animation,
            permission_rx: app.permission.permission_rx.take(),
            question_rx: app.questions.question_rx.take(),
            session_rx: app.host.session_rx.take(),
            permission_closed: false,
            question_closed: false,
            session_closed: false,
        }
    }

    /// Drop the receivers whose channels closed behind the last wake.
    ///
    /// Each flag is cleared as its receiver goes, so a close is acted on
    /// once.
    fn settle(&mut self) {
        if self.permission_closed {
            self.permission_rx = None;
            self.permission_closed = false;
        }
        if self.question_closed {
            self.question_rx = None;
            self.question_closed = false;
        }
        if self.session_closed {
            self.session_rx = None;
            self.session_closed = false;
        }
    }
}

/// The next value a landed-work channel holds, or `None` once it
/// closed; a channel already dropped never answers.
///
/// `None` is how the select learns a channel closed, so the loop can drop
/// the receiver and park on it no longer; a receiver already dropped waits
/// forever, which takes its arm out of the select without a branch.
async fn next<T>(rx: &mut Option<UnboundedReceiver<T>>) -> Option<T> {
    match rx.as_mut() {
        Some(rx) => rx.recv().await,
        None => std::future::pending().await,
    }
}

/// How many cycle and input samples a second keeps at most.
///
/// A second with more cycles keeps its last this many; the rings are
/// fixed arrays, so a sample costs no allocation on the frame path.
pub(crate) const CYCLE_RING: usize = 256;

// The cursors wrap by a mask, which is a wrap only for a power of two: a
// length edited to any other figure would silently drop samples.
const _: () = assert!(CYCLE_RING.is_power_of_two(), "the ring wraps by a mask");

/// The p50, p95 and max of one second's samples, in whole milliseconds.
///
/// Nearest rank over the second's own samples; the frame lane carries the
/// three to the `tui.frame` record under the names of its figures.
pub(crate) type Figures = (u64, u64, u64);

/// The loop's own timing: one cycle per wake, one input sample per input
/// that ended in a frame.
///
/// Two fixed rings, emptied at each rollover so a second's figures are its
/// own samples — a second with more than [`CYCLE_RING`] keeps its last —
/// and two stamps: the previous wake, which the next wake turns into a
/// cycle, and an input's arrival, which the frame it caused settles. The
/// instants are handed in, so the pins drive the clocks and the loop
/// reads the real one.
#[derive(Debug, Clone)]
pub(crate) struct CycleStats {
    /// The second's cycle samples, wake to wake.
    ///
    /// Boxed so the two rings cost the app two pointers: inline they grew
    /// the app by eight kilobytes, and a future holding the app by value
    /// past the large-future lint.
    cycles: Box<[Duration; CYCLE_RING]>,

    /// How many of them the ring holds.
    ///
    /// Up to [`CYCLE_RING`]; the figures read the ring's first this many,
    /// and the count stops at the ring's length so a second with more
    /// cycles keeps its last ones.
    cycle_len: usize,

    /// Where the next cycle sample lands.
    ///
    /// A cursor that wraps by a mask, so the oldest sample goes first once
    /// the ring is full; the length is a power of two for exactly that.
    cycle_at: usize,

    /// The second's input samples, channel to frame; boxed like the
    /// cycles.
    ///
    /// One sample per input that ended in a frame, from the event's
    /// arrival at the channel to the draw's end; boxed so the two rings
    /// cost the app two pointers.
    inputs: Box<[Duration; CYCLE_RING]>,

    /// How many of them the ring holds.
    ///
    /// Up to [`CYCLE_RING`]; the figures read the ring's first this many,
    /// and the count stops at the ring's length so a second with more
    /// inputs keeps its last ones.
    input_len: usize,

    /// Where the next input sample lands.
    ///
    /// A cursor that wraps by a mask, so the oldest sample goes first once
    /// the ring is full; the length is a power of two for exactly that.
    input_at: usize,

    /// The previous wake, which the next wake measures a cycle from.
    ///
    /// Seeded by the first wake and kept across the rollover, since the
    /// next cycle spans it.
    last_wake: Option<Instant>,

    /// An input's arrival, owed a frame to settle it.
    ///
    /// Replaced by a later arrival while one is owed, so the sample
    /// measures the last input's wait.
    inputs_owed: std::collections::VecDeque<Instant>,
}

impl Default for CycleStats {
    /// Empty rings and no stamps.
    ///
    /// The rings are allocated boxed and zeroed, ready for the first
    /// sample; nothing reads them before one.
    fn default() -> Self {
        Self {
            cycles: Box::new([Duration::ZERO; CYCLE_RING]),
            cycle_len: 0,
            cycle_at: 0,
            inputs: Box::new([Duration::ZERO; CYCLE_RING]),
            input_len: 0,
            input_at: 0,
            last_wake: None,
            inputs_owed: std::collections::VecDeque::new(),
        }
    }
}

impl CycleStats {
    /// Note a wake: the span since the previous one is one cycle sample.
    ///
    /// The first wake only seeds the stamp — a cycle is two wakes — and
    /// the stamp survives the rollover, since the next cycle spans it.
    pub(crate) fn note_wake(&mut self, now: Instant) {
        if let Some(last) = self.last_wake {
            let cycle = now.saturating_duration_since(last);
            push(
                self.cycles.as_mut(),
                &mut self.cycle_len,
                &mut self.cycle_at,
                cycle,
            );
        }
        self.last_wake = Some(now);
    }

    /// Drop the cycle samples and the wake the next cycle is measured from.
    ///
    /// The input samples stay. The first wake after this seeds no cycle, as
    /// the first of all does.
    pub(crate) fn forget_wakes(&mut self) {
        self.cycle_len = 0;
        self.cycle_at = 0;
        self.last_wake = None;
    }

    /// Note an input's arrival, owed the frame it caused.
    ///
    /// Only the last arrival before a frame is kept: an input that comes
    /// while one is owed replaces it.
    pub(crate) fn note_input(&mut self, taken: Instant) {
        if self.inputs_owed.len() >= CYCLE_RING {
            self.inputs_owed.pop_front();
        }
        self.inputs_owed.push_back(taken);
    }

    /// Settle every owed input against a completed draw, one sample each.
    ///
    /// The span from an arrival to the end of the frame is its sample, and
    /// the stamps are cleared: one input, one sample, whichever draw
    /// completed first after it — a burst's inputs settle together, each
    /// against the same draw.
    pub(crate) fn settle_input(&mut self, drawn: Instant) {
        for taken in self.inputs_owed.drain(..) {
            let latency = drawn.saturating_duration_since(taken);
            push(
                self.inputs.as_mut(),
                &mut self.input_len,
                &mut self.input_at,
                latency,
            );
        }
    }

    /// The second's cycle figures, or `None` when it counted no cycle.
    ///
    /// Read off the ring as it stands, without emptying it: the rollover
    /// does that.
    pub(crate) fn cycle_percentiles(&self) -> Option<Figures> {
        figures(self.cycles.get(..self.cycle_len).unwrap_or(&[]))
    }

    /// The second's input figures, or `None` when it settled no input.
    ///
    /// Read off the ring as it stands, without emptying it: the rollover
    /// does that.
    pub(crate) fn input_percentiles(&self) -> Option<Figures> {
        figures(self.inputs.get(..self.input_len).unwrap_or(&[]))
    }

    /// Empty both rings, as the second closes.
    ///
    /// The stamps stay: the next cycle measures from the last wake, and
    /// an input owed a frame is settled by the draw that comes.
    pub(crate) fn reset(&mut self) {
        self.cycle_len = 0;
        self.cycle_at = 0;
        self.input_len = 0;
        self.input_at = 0;
    }
}

/// Write `value` into a full ring, over its oldest sample.
///
/// The ring's length is a power of two, so the cursor wraps by a mask
/// rather than a remainder, and the count stops at the ring's length.
fn push(ring: &mut [Duration], len: &mut usize, at: &mut usize, value: Duration) {
    if let Some(slot) = ring.get_mut(*at) {
        *slot = value;
    }
    *at = usize::wrapping_add(*at, 1) & (CYCLE_RING - 1);
    *len = len.saturating_add(1).min(CYCLE_RING);
}

/// The p50, p95 and max of `samples` by nearest rank, in whole
/// milliseconds; `None` for no samples.
///
/// Nearest rank, the reader's own rule, over the second's own samples and
/// not loopctl's buckets, so a second with three samples reports its
/// middle one and a reader is never shown a bucket's edge.
fn figures(samples: &[Duration]) -> Option<Figures> {
    if samples.is_empty() {
        return None;
    }
    let mut sorted = samples.to_vec();
    sorted.sort_unstable();
    let at = |pct: usize| -> u64 {
        let rank = usize::div_ceil(pct.saturating_mul(sorted.len()), 100).clamp(1, sorted.len());
        sorted.get(rank.saturating_sub(1)).map_or(0, |sample| {
            u64::try_from(sample.as_millis()).unwrap_or(u64::MAX)
        })
    };
    Some((at(50), at(95), at(100)))
}

/// The second's own figures, as the draw site reads them before each
/// draw and the lane reports when the second closes.
///
/// A copy of the rings' percentiles taken before every draw, so the lane
/// that closes a second reports the reading of the draw that closed it;
/// the input figures are absent for a second that took none.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct SecondSamples {
    /// The cycle figures, when the second counted a cycle.
    ///
    /// Read before each draw; the lane reports the reading of the draw
    /// that closed the second.
    pub(crate) cycle: Option<Figures>,

    /// The input figures, when the second settled an input.
    ///
    /// `None` for a second that took no input, so the record omits the
    /// three rather than reporting a zero.
    pub(crate) input: Option<Figures>,

    /// The transcript rows the last layout produced.
    ///
    /// The figure the `dch.tui.rows` gauge is set from: the transcript rows
    /// the last layout produced, read before each draw and reported with
    /// the second that draw closed.
    pub(crate) rows: usize,
}

/// Say the closed second: the frame lane's debug line, and the
/// `tui.frame` record.
///
/// The line stays as it was under `dch_tui::frames`. The record carries
/// the same three figures with the second's cycle and input figures and
/// its row count; the three input figures ride only when the second took
/// input, so a stream-only second omits them rather than reporting a
/// zero. A `tui.frame` is a lifecycle record, so the line is `info`.
fn note_frame_lane(lane: &FrameLane) {
    tracing::debug!(
        target: "dch_tui::frames",
        anim_wakes = lane.anim_wakes,
        draws = lane.draws,
        worst_draw_ms = lane.worst_draw_ms,
        "frame lane"
    );
    let cycle = (lane.cycle_p50_ms, lane.cycle_p95_ms, lane.cycle_max_ms);
    if let (Some(input_p50_ms), Some(input_p95_ms), Some(input_max_ms)) =
        (lane.input_p50_ms, lane.input_p95_ms, lane.input_max_ms)
    {
        tracing::info!(
            target: "dch::tui",
            kind = "tui.frame",
            draws = lane.draws,
            anim_wakes = lane.anim_wakes,
            worst_draw_ms = lane.worst_draw_ms,
            cycle_p50_ms = cycle.0,
            cycle_p95_ms = cycle.1,
            cycle_max_ms = cycle.2,
            input_p50_ms,
            input_p95_ms,
            input_max_ms,
            rows = lane.rows,
            "frame lane"
        );
    } else {
        tracing::info!(
            target: "dch::tui",
            kind = "tui.frame",
            draws = lane.draws,
            anim_wakes = lane.anim_wakes,
            worst_draw_ms = lane.worst_draw_ms,
            cycle_p50_ms = cycle.0,
            cycle_p95_ms = cycle.1,
            cycle_max_ms = cycle.2,
            rows = lane.rows,
            "frame lane"
        );
    }
}

/// The periodic beat the run loop wakes on.
///
/// The loop's coarse chores ride this beat: claiming a redraw a
/// capped background request parked, stepping a drag resting on the
/// conversation pane's edge, flipping the composer caret's blink
/// phase, and retiring lapsed notices and prompts. A tick with tool
/// calls in flight also draws, keeping their elapsed stamps' tenth
/// of a second live; every other idle tick draws nothing, and the
/// loop sleeps on.
pub(crate) const TICK_INTERVAL: Duration = Duration::from_millis(100);

/// The frame cadence the activity strip animates at while the agent
/// runs.
///
/// The loop's own tick is far too coarse for a moving bar, and deltas
/// alone leave it frozen between provider chunks; for as long as the
/// run lives the animation wake redraws at this step — fifty frames a
/// second, so even the fastest styles jump at most a couple of cells
/// per frame — whatever the wire's granularity.
pub(crate) const ANIMATION_INTERVAL: Duration = Duration::from_millis(20);

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use super::{
        CycleStats, FrameLane, FrameStats, Noted, RedrawCause, SecondSamples, note_frame_lane,
        stamped,
    };
    use crate::app::TuiApp;
    use crate::app::test_support::*;

    use crate::message::TuiMessage;
    use crate::observer::{CompactionEvent, CompactionFiling};

    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    use loopctl::middleware::PermissionResolution;
    use std::sync::Arc;

    #[test]
    fn a_public_redraw_claim_is_owed_its_frame_and_restarts_the_interval() {
        // The public claim carries the pacing state's whole contract:
        // nothing parked draws nothing and stamps nothing, a parked
        // request is spent on the first claim whatever the interval
        // says — the frame is owed, not re-checked — and the claim
        // stamps the frame time the interval restarts from.
        let mut app = app();
        let now = std::time::Instant::now();
        assert!(
            !app.take_pending_redraw(now),
            "nothing parked: nothing owed"
        );
        assert_eq!(
            app.pacing.last_frame, None,
            "an unclaimed tick stamps no frame time"
        );
        app.pacing.render_pending = true;
        // Inside the interval: a frame was stamped a millisecond ago.
        app.pacing.last_frame = Some(
            now.checked_sub(std::time::Duration::from_millis(1))
                .expect("a millisecond fits before now"),
        );
        assert!(
            app.take_pending_redraw(now),
            "a parked request is owed its frame inside the interval"
        );
        assert_eq!(
            app.pacing.last_frame,
            Some(now),
            "the claim stamps the frame time"
        );
        assert!(
            !app.take_pending_redraw(now),
            "one request pays for one frame"
        );
    }

    #[test]
    fn drain_shared_state_moves_retry_lines_into_the_conversation() {
        let mut app = app();
        let queue = std::sync::Arc::clone(&app.state.retry_lines);
        queue
            .lock()
            .expect("the retry lock")
            .push(crate::observer::RetryLine {
                episode: 0,
                text: "⟳ connection lost — reconnection attempt 1/3".to_string(),
            });
        app.drain_shared_state();
        queue
            .lock()
            .expect("the retry lock")
            .push(crate::observer::RetryLine {
                episode: 0,
                text: "⟳ connection lost — reconnection attempt 2/3".to_string(),
            });
        app.drain_shared_state();
        let retry_rows: Vec<&TuiMessage> = app
            .conversation()
            .iter()
            .filter(|message| matches!(message, TuiMessage::System { .. }))
            .collect();
        assert_eq!(
            retry_rows.len(),
            1,
            "one episode, one row — the second attempt rewrote it: {retry_rows:?}"
        );
        match retry_rows.first().expect("the retry row") {
            TuiMessage::System { text, .. } => {
                assert!(
                    text.contains("reconnection attempt 2/3"),
                    "the row holds the newest attempt: {text}"
                );
            }
            other => panic!("the retry row is a system row: {other:?}"),
        }
        assert!(
            queue.lock().expect("the retry lock").is_empty(),
            "the queue drains"
        );
    }

    #[test]
    fn two_manual_passes_in_one_drain_each_take_their_own_words() {
        // Two manual passes land between drains: both rows are owed at
        // once, each filing sits stamped behind its own pass, and one
        // drain settles both — each row with its own pass's words, the
        // earlier row's debt surviving alongside the later's instead
        // of being silently dropped.
        let mut app = app();
        let first = std::sync::Arc::new(vec![loopctl::message::Message::user(
            "## Conversation summary (compacted)\n- the first pass's ledger",
        )]);
        let second = std::sync::Arc::new(vec![loopctl::message::Message::user(
            "## Conversation summary (compacted)\n- the second pass's ledger",
        )]);
        {
            let mut filings = app
                .state
                .compaction_publications
                .lock()
                .expect("the publications lock");
            filings.push(CompactionFiling {
                pass: 1,
                folded: first,
            });
            filings.push(CompactionFiling {
                pass: 2,
                folded: second,
            });
        }
        {
            let mut events = app.state.compactions.lock().expect("the compaction lock");
            events.push(CompactionEvent {
                boundary: 0,
                seq: 0,
                pass: 1,
                record: compacted_row("manual"),
            });
            events.push(CompactionEvent {
                boundary: 0,
                seq: 0,
                pass: 2,
                record: compacted_row("manual"),
            });
        }
        app.drain_shared_state();
        let rows = app.conversation();
        match rows.first() {
            Some(TuiMessage::Compacted { summary, .. }) => assert!(
                summary
                    .as_deref()
                    .is_some_and(|text| text.contains("the first pass's ledger")),
                "the earlier row keeps its own debt and its own words: {summary:?}"
            ),
            other => panic!("the first compacted row landed: {other:?}"),
        }
        match rows.last() {
            Some(TuiMessage::Compacted { summary, .. }) => assert!(
                summary
                    .as_deref()
                    .is_some_and(|text| text.contains("the second pass's ledger")),
                "the later row takes its own pass's words: {summary:?}"
            ),
            other => panic!("the second compacted row landed: {other:?}"),
        }
        assert!(
            app.state
                .compaction_publications
                .lock()
                .expect("the publications lock")
                .is_empty(),
            "each filing served exactly the row carrying its stamp"
        );
    }

    #[test]
    fn ctrl_c_cancels_the_ask_instead_of_quitting() {
        // The hint's promise holds: under a pending ask, ctrl+c
        // denies that ask — cancel, not quit — and the reply that
        // crosses is a refusal.
        let mut app = TuiApp::new(dch_config::DchConfig::default());
        let (reply_tx, mut reply_rx) = tokio::sync::oneshot::channel();
        app.permission
            .pending_permissions
            .push_back(crate::permission::PermissionRequest {
                asked_at: std::time::Instant::now(),
                tool_name: "Bash".to_string(),
                prompt: "Allow 'Bash' (ShellExecute) in Interactive mode?".to_string(),
                input: serde_json::json!({ "command": "cargo test" }),
                always: Vec::new(),
                never: Vec::new(),
                reply: reply_tx,
            });
        // An approval answers a rendered ask: the pin draws the sheet
        // once so the press finds it answerable.
        let _ = app.permission.shown_permission();
        assert_eq!(
            app.permission
                .permission_key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL)),
            Some(true),
            "ctrl+c answers the ask"
        );
        assert_eq!(
            reply_rx.try_recv(),
            Ok(PermissionResolution::DenyOnce),
            "ctrl+c denies — the ask is cancelled, not the session"
        );
    }

    #[test]
    fn a_sheet_s_esc_does_not_arm_the_cancel_ladder() {
        // The restored priority: a sheet (a permission ask) reads its
        // own Esc — the ask denies — without stepping the cancel
        // ladder. Only a bare composer lets the ladder engage, so a
        // user denying rapid asks cannot accidentally arm a cancel,
        // and the run's cancel needs its own deliberate pair.
        let mut app = TuiApp::new(dch_config::DchConfig::default());
        app.state
            .agent_running
            .store(true, std::sync::atomic::Ordering::SeqCst);
        let cancels = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let sink = Arc::clone(&cancels);
        app.set_run_canceller(Box::new(move || {
            sink.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }));
        let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
        app.permission
            .pending_permissions
            .push_back(crate::permission::PermissionRequest {
                asked_at: std::time::Instant::now(),
                tool_name: "Bash".to_string(),
                prompt: "run it?".to_string(),
                input: serde_json::Value::Null,
                always: Vec::new(),
                never: Vec::new(),
                reply: reply_tx,
            });
        let esc = KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE);

        // An approval answers a rendered ask: the pin draws the sheet
        // once so the press finds it answerable.
        let _ = app.permission.shown_permission();

        // The ask's Esc: denies it, does NOT arm the cancel.
        assert!(app.handle_key(esc), "the sheet's Esc is taken");
        assert_eq!(
            reply_rx.blocking_recv(),
            Ok(PermissionResolution::DenyOnce),
            "the standing ask answers the Esc with its deny — a reply, never a \
             dropped request"
        );
        assert_eq!(
            cancels.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "the sheet's press never arms the cancel"
        );

        // With the ask gone and the composer bare, the ladder works:
        // arm, then cancel.
        assert!(app.handle_key(esc), "the bare-composer Esc is taken");
        assert_eq!(
            cancels.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "one bare press arms, it does not cancel"
        );
        assert!(app.handle_key(esc), "the second bare Esc is taken");
        assert_eq!(
            cancels.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "the second bare Esc cancels the run"
        );
    }

    #[test]
    fn frame_seconds_carry_draws_and_cycle_percentiles() {
        // Wakes at 0, 4, 14 and 114 ms make three cycles of 4, 10 and
        // 100 ms; the draw that closes the second reports their
        // nearest-rank figures, and the rollover empties the ring, so the
        // next second's one wake of 7 ms is that second's own p50. The
        // first wake seeds no cycle: a cycle is two wakes.
        let epoch = Instant::now();
        let ms = |n: u64| Duration::from_millis(n);
        let mut cycle = CycleStats::default();
        for at in [0, 4, 14, 114] {
            cycle.note_wake(epoch + ms(at));
        }
        let mut stats = FrameStats::default();
        assert!(
            matches!(stats.note_draw(ms(1), epoch), Noted::Opened),
            "the first draw opens the window"
        );
        stats.closing = SecondSamples {
            cycle: cycle.cycle_percentiles(),
            ..SecondSamples::default()
        };
        // A second is the window: the closing draw comes a full second
        // after the one that opened it, whatever the wakes' span.
        let Noted::Lane(lane) = stats.note_draw(ms(2), epoch + ms(1_000)) else {
            panic!("the second closes");
        };
        assert_eq!(
            (lane.cycle_p50_ms, lane.cycle_p95_ms, lane.cycle_max_ms),
            (10, 100, 100),
            "three samples: 4, 10, 100"
        );
        assert_eq!(lane.draws, 2, "the draws of the closed second");
        cycle.reset();
        cycle.note_wake(epoch + ms(121));
        stats.closing = SecondSamples {
            cycle: cycle.cycle_percentiles(),
            ..SecondSamples::default()
        };
        let Noted::Lane(next) = stats.note_draw(ms(1), epoch + ms(2_000)) else {
            panic!("the next second closes");
        };
        assert_eq!(
            (next.cycle_p50_ms, next.cycle_p95_ms, next.cycle_max_ms),
            (7, 7, 7),
            "the ring was emptied at the rollover: the next second's own sample"
        );
    }

    #[test]
    fn a_second_with_more_cycles_than_the_ring_keeps_its_last_ones() {
        // 300 wakes: 150 cycles of 1 ms, then 150 of 1000 ms, 299 samples
        // in all. The ring holds the last 256 — the first 43 are gone, so
        // the thousand-millisecond cycles are its majority and the figures
        // are theirs; over every sample the median would still be 1 ms,
        // and a count that stopped at the ring's length would say 1 ms too.
        let epoch = Instant::now();
        let ms = |n: u64| Duration::from_millis(n);
        let mut cycle = CycleStats::default();
        let mut at = 0;
        for n in 0..300 {
            cycle.note_wake(epoch + ms(at));
            at += if n < 150 { 1 } else { 1000 };
        }
        assert_eq!(
            cycle.cycle_percentiles(),
            Some((1000, 1000, 1000)),
            "the figures read the ring's last 256, not every sample"
        );
        // The input ring keeps its last the same way: 300 inputs, the
        // first 150 settled in 10 ms and the rest in 7000.
        let mut inputs = CycleStats::default();
        let mut at = 0;
        for n in 0..300 {
            inputs.note_input(epoch + ms(at));
            let gap = if n < 150 { 10 } else { 7000 };
            inputs.settle_input(epoch + ms(at + gap));
            at += 20_000;
        }
        assert_eq!(
            inputs.input_percentiles(),
            Some((7000, 7000, 7000)),
            "the input figures read their ring's last 256 too"
        );
    }

    #[test]
    fn input_latency_is_measured_from_the_channel_to_the_draw() {
        // An input taken at the epoch and a draw ending 6 ms later: one
        // sample of 6 ms. A second draw with no input behind it settles
        // nothing, so the figures stay one sample's, and a lane built from
        // them carries the three as present figures.
        let epoch = Instant::now();
        let mut cycle = CycleStats::default();
        cycle.note_input(epoch);
        cycle.settle_input(epoch + Duration::from_millis(6));
        cycle.settle_input(epoch + Duration::from_millis(10));
        assert_eq!(cycle.input_percentiles(), Some((6, 6, 6)));
        let mut stats = FrameStats::default();
        assert!(matches!(
            stats.note_draw(Duration::from_millis(1), epoch),
            Noted::Opened
        ));
        stats.closing = SecondSamples {
            input: cycle.input_percentiles(),
            ..SecondSamples::default()
        };
        let Noted::Lane(lane) =
            stats.note_draw(Duration::from_millis(1), epoch + Duration::from_secs(2))
        else {
            panic!("the second closes");
        };
        assert_eq!(
            (lane.input_p50_ms, lane.input_p95_ms, lane.input_max_ms),
            (Some(6), Some(6), Some(6))
        );
    }

    #[test]
    fn a_second_without_input_omits_the_input_fields() {
        // Three draws and no input: the lane carries no input figure, and
        // the record it becomes has no `input_*` field at all — not a
        // zero, not a null. With input, the three ride.
        let (recorder, _guard) = crate::event_capture::capture();
        let bare = FrameLane {
            anim_wakes: 0,
            draws: 3,
            worst_draw_ms: 4,
            cycle_p50_ms: 0,
            cycle_p95_ms: 0,
            cycle_max_ms: 0,
            input_p50_ms: None,
            input_p95_ms: None,
            input_max_ms: None,
            rows: 120,
        };
        note_frame_lane(&bare);
        let frames = recorder.of_kind("tui.frame");
        assert_eq!(frames.len(), 1, "one record: {:?}", recorder.events());
        assert_eq!(frames[0].target(), "dch::tui", "on the relay's dch target");
        assert_eq!(frames[0].field("draws"), Some("3"));
        assert_eq!(frames[0].field("rows"), Some("120"));
        assert!(
            frames[0].field("input_p50_ms").is_none()
                && frames[0].field("input_p95_ms").is_none()
                && frames[0].field("input_max_ms").is_none(),
            "no input field at all: {:?}",
            recorder.events()
        );
        let fed = FrameLane {
            input_p50_ms: Some(6),
            input_p95_ms: Some(9),
            input_max_ms: Some(12),
            ..bare
        };
        note_frame_lane(&fed);
        let frames = recorder.of_kind("tui.frame");
        assert_eq!(frames.len(), 2);
        assert_eq!(frames[1].field("input_p50_ms"), Some("6"));
        assert_eq!(frames[1].field("input_max_ms"), Some("12"));
    }

    #[test]
    fn a_quiet_second_is_not_reported() {
        // One draw opens the window; a real second and a bit pass with no
        // draw, and nothing closes it — no timer rolls a second over, only a
        // draw that finds it old, which the wait proves where a clock handed
        // in could not; the next draw closes it and the record is said once.
        let (recorder, _guard) = crate::event_capture::capture();
        let epoch = Instant::now();
        let mut stats = FrameStats::default();
        assert!(
            matches!(
                stats.note_draw(Duration::from_millis(1), epoch),
                Noted::Opened
            ),
            "the window opens"
        );
        std::thread::sleep(super::FRAME_REPORT_SECONDS + Duration::from_millis(200));
        assert!(
            recorder.of_kind("tui.frame").is_empty(),
            "a whole quiet second closed nothing: no timer reports it"
        );
        let Noted::Lane(lane) = stats.note_draw(Duration::from_millis(1), Instant::now()) else {
            panic!("the next draw closes the long second");
        };
        note_frame_lane(&lane);
        assert_eq!(
            recorder.of_kind("tui.frame").len(),
            1,
            "reported once, by the draw that closed it"
        );
    }

    #[test]
    fn an_input_behind_a_focus_regained_is_sampled_from_its_arrival() {
        // A focus regained arrives first and a typed key behind it in the
        // same burst: the draw is a repaint, and the key is still the input
        // sample the frame settles — taken from the burst's arrival at the
        // channel, through the loop's wait and the draw. Before, the sample
        // was gated on the draw's cause, and a focus-first burst recorded
        // none; and it was taken when the select returned, so a key that
        // had waited in the channel was charged the draw alone.
        let (recorder, _guard) = crate::event_capture::capture();
        let mut app = TuiApp::new(dch_config::DchConfig::default());
        let epoch = Instant::now();
        let arrived = epoch
            .checked_sub(Duration::from_millis(150))
            .expect("a instant before now");
        let typed = crossterm::event::Event::Key(KeyCode::Char('a').into());
        // The key arrived 140 ms after the focus event did: its sample runs
        // from its own arrival, 15 ms to the draw, not the focus's 155.
        let key_arrived = arrived + Duration::from_millis(140);
        let mut queued = std::collections::VecDeque::from([Ok((key_arrived, typed))]);
        let wake = app
            .wake_on_event_with(
                Some(Ok((arrived, crossterm::event::Event::FocusGained))),
                || queued.pop_front(),
            )
            .expect("reads")
            .expect("a wake");
        assert!(wake.redraw, "the key was handled");
        assert_eq!(
            wake.cause,
            RedrawCause::Repaint,
            "and the draw is a repaint"
        );
        let drawn = arrived + Duration::from_millis(155);
        app.note_frame_at(Duration::from_millis(5), RedrawCause::Repaint, drawn);
        app.note_frame_at(
            Duration::from_millis(1),
            RedrawCause::Stream,
            drawn + super::FRAME_REPORT_SECONDS,
        );
        let frames = recorder.of_kind("tui.frame");
        assert_eq!(frames.len(), 1, "the second closes: {frames:?}");
        assert_eq!(
            frames[0].field("input_p50_ms"),
            Some("15"),
            "the key's own arrival to drawn, not the focus event's: {frames:?}"
        );
    }

    #[test]
    fn a_burst_past_the_ring_keeps_the_latest_stamps() {
        // Three hundred handled keys at 0 to 299 ms, one draw at 300: the
        // ring keeps the latest 256 inputs, so the samples are the latest
        // stamps' — 1 to 256 ms — and the worst input reads 256. Before,
        // the first 256 stamps were kept and the newest 44 dropped, and the
        // worst read 300 for a key whose sample the ring never saw.
        let (recorder, _guard) = crate::event_capture::capture();
        let mut app = TuiApp::new(dch_config::DchConfig::default());
        let epoch = Instant::now();
        for at in 0..300_u64 {
            app.pacing
                .cycle
                .note_input(epoch + Duration::from_millis(at));
        }
        let drawn = epoch + Duration::from_millis(300);
        app.note_frame_at(Duration::from_millis(5), RedrawCause::Input, drawn);
        app.note_frame_at(
            Duration::from_millis(1),
            RedrawCause::Stream,
            drawn + super::FRAME_REPORT_SECONDS,
        );
        let frames = recorder.of_kind("tui.frame");
        assert_eq!(frames.len(), 1, "{frames:?}");
        assert_eq!(
            frames[0].field("input_max_ms"),
            Some("256"),
            "the latest stamps, not the first: {frames:?}"
        );
    }

    #[test]
    fn two_keys_in_one_burst_are_two_samples_and_a_resize_behind_a_key_is_a_repaint() {
        // Two keys handled in one burst, at 0 and 40 ms, share a draw that
        // ends at 50: two samples, 50 and 10, and the frame reports both in
        // its percentiles — before, the burst kept the last key's stamp
        // alone. A resize drained behind a key asks for the repaint as it
        // does ahead of one: the frame's cause is the repaint's whatever
        // the order.
        let (recorder, _guard) = crate::event_capture::capture();
        let mut app = TuiApp::new(dch_config::DchConfig::default());
        let epoch = Instant::now();
        let first = crossterm::event::Event::Key(KeyCode::Char('a').into());
        let second = crossterm::event::Event::Key(KeyCode::Char('b').into());
        let resize = crossterm::event::Event::Resize(100, 30);
        let mut queued = std::collections::VecDeque::from([
            Ok((epoch + Duration::from_millis(40), second)),
            Ok((epoch + Duration::from_millis(45), resize)),
        ]);
        let wake = app
            .wake_on_event_with(Some(Ok((epoch, first))), || queued.pop_front())
            .expect("reads")
            .expect("a wake");
        assert_eq!(
            wake.cause,
            RedrawCause::Repaint,
            "the resize behind the key"
        );
        let drawn = epoch + Duration::from_millis(50);
        app.note_frame_at(Duration::from_millis(5), wake.cause, drawn);
        app.note_frame_at(
            Duration::from_millis(1),
            RedrawCause::Stream,
            drawn + super::FRAME_REPORT_SECONDS,
        );
        let frames = recorder.of_kind("tui.frame");
        assert_eq!(frames.len(), 1, "{frames:?}");
        assert_eq!(
            frames[0].field("input_p50_ms"),
            Some("10"),
            "two samples, the later key's the nearer: {frames:?}"
        );
        assert_eq!(frames[0].field("input_max_ms"), Some("50"), "{frames:?}");
    }

    #[test]
    fn the_first_frames_window_drops_the_wakes_before_its_epoch() {
        // The idle timer wakes of the wait for the first draw populate the
        // cycle ring before any window stands. The first counted draw opens
        // the window at its own instant and drops them: the second it
        // closes reports the cycles measured from its own wakes, never the
        // wait's.
        let (recorder, _guard) = crate::event_capture::capture();
        let mut app = TuiApp::new(dch_config::DchConfig::default());
        let epoch = Instant::now();
        for before in [300, 200, 100] {
            app.pacing.cycle.note_wake(
                epoch
                    .checked_sub(Duration::from_millis(before))
                    .expect("before now"),
            );
        }
        app.note_frame_at(Duration::from_millis(1), RedrawCause::Repaint, epoch);
        app.pacing
            .cycle
            .note_wake(epoch + Duration::from_millis(1_010));
        app.pacing
            .cycle
            .note_wake(epoch + Duration::from_millis(1_020));
        app.note_frame_at(
            Duration::from_millis(1),
            RedrawCause::Stream,
            epoch + super::FRAME_REPORT_SECONDS,
        );
        let frames = recorder.of_kind("tui.frame");
        assert_eq!(frames.len(), 1, "the second closes: {frames:?}");
        assert_eq!(
            frames[0].field("cycle_p50_ms"),
            Some("10"),
            "the epoch's own cycles alone, not the wait's: {frames:?}"
        );
        assert_eq!(
            frames[0].field("cycle_max_ms"),
            Some("10"),
            "and no cycle measured back into the wait: {frames:?}"
        );
    }

    #[test]
    fn the_startup_frames_are_counted_as_loop_draws() {
        // The frame the session opens on is drawn through `note_frame` with
        // the repaint cause, as every loop draw is: one `tui.draw` record
        // for it, naming the cause — before, the startup draws bypassed the
        // count, and a session whose input closed at once painted a frame
        // no record told of.
        let (recorder, _guard) = crate::event_capture::capture();
        let mut app = TuiApp::new(dch_config::DchConfig::default());
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(80, 24)).expect("a terminal");
        app.draw_startup(&mut terminal)
            .expect("the startup frames draw");
        let draws = recorder.of_kind("tui.draw");
        assert!(
            !draws.is_empty(),
            "a record per startup frame: {:?}",
            recorder.events()
        );
        assert!(
            draws
                .iter()
                .all(|draw| draw.field("cause") == Some("repaint")),
            "each names the repaint: {draws:?}"
        );
    }

    #[test]
    fn a_wake_is_stamped_before_its_arms_work_begins() {
        // The arm's work is run under the instant it was woken at, taken
        // ahead of the work: a handler that takes its own time is charged
        // to the cycle its wake closed, and the wake's instant precedes the
        // handler's own first reading of the clock.
        let (saw, saws) = std::sync::mpsc::channel();
        let wake = stamped(RedrawCause::Stream, move |_| {
            std::thread::sleep(Duration::from_millis(20));
            let _sent = saw.send(Instant::now());
            true
        });
        let inside = saws.recv().expect("the work ran");
        assert!(
            wake.at < inside,
            "the stamp precedes the work's own clock: {:?} then {:?}",
            wake.at,
            inside
        );
        assert!(wake.redraw);
        assert_eq!(wake.cause, RedrawCause::Stream);
    }

    #[test]
    fn nothing_is_emitted_between_rollovers() {
        // Sixty draws inside one second cost sixty `tui.draw` records —
        // emitted at trace, which only a trace-level capture lifts — and
        // no `tui.frame`; the sixty-first, after the second, closes it
        // and says one, naming every draw the second held.
        let (recorder, _guard) = crate::event_capture::capture();
        let mut app = TuiApp::new(dch_config::DchConfig::default());
        // Explicit instants: the sixty draws inside the second and the last
        // at its boundary, whatever the wall clock does between the calls.
        let epoch = Instant::now();
        for at in 0..60 {
            app.note_frame_at(
                Duration::from_millis(1),
                RedrawCause::Stream,
                epoch + Duration::from_millis(at),
            );
        }
        assert!(
            recorder.of_kind("tui.frame").is_empty(),
            "no frame record inside the second: {:?}",
            recorder.events()
        );
        assert_eq!(
            recorder.of_kind("tui.draw").len(),
            60,
            "a draw record per draw"
        );
        app.note_frame_at(
            Duration::from_millis(1),
            RedrawCause::Input,
            epoch + super::FRAME_REPORT_SECONDS,
        );
        let frames = recorder.of_kind("tui.frame");
        assert_eq!(
            frames.len(),
            1,
            "the sixty-first closes the second: {frames:?}"
        );
        assert_eq!(frames[0].field("draws"), Some("61"));
        let draws = recorder.of_kind("tui.draw");
        assert_eq!(
            draws[0].field("cause"),
            Some("stream"),
            "each names its arm"
        );
        assert_eq!(draws[60].field("cause"), Some("input"));
    }
}
