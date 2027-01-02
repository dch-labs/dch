//! The whole-app integration pins: frames rendered end to end,
//! commands driven through the panel, and the loop's wake-and-drain
//! rhythms.
use super::caches::BakeCause;
use super::composer::relativize;
use super::context::{CONTEXT_BAR_CELLS, context_bar_fill, context_bar_readout};
use super::keys::key_survives_the_sheet;
use super::notices::{format_duration, wrap_prompt_rows, wrap_prompt_rows_last};
use super::permissions::{
    MAX_EXPANDED_OVERLAY_ROWS, MAX_OVERLAY_ROWS, expanded_command_budget, expanded_fixed_rows,
    popup_rect, popup_window,
};
use super::pulse::scaled_color;
use super::queue::{QUEUE_ROWS, QueueMode, queue_prompt_prefix};
use super::run::FrameStats;
use super::selection::reverse_selection;
use super::session_commands::fit_picker_title;
use super::todos::{PlanView, TOOL_DETAIL_CAP};

use super::clipboard::{CopyAnswer, CopyVerdict};
use super::selection::CellPos;
use super::selection::CellSelection;
use super::test_support::*;
use super::todos::ToolDetail;
use super::*;
use crate::cells::display_width;
use crate::cells::for_display;
use crate::commands::{self};
use crate::observer::CompactionFiling;
use crate::observer::TurnPublication;
use crate::queue::{PermissionRule, SessionPick};
use crossterm::event::{KeyCode, KeyModifiers};
use std::collections::HashMap;
use std::fmt::Write as _;

#[test]
fn the_worst_draw_survives_the_second() {
    // The lane carries the slowest draw the window saw, not the
    // draw that happened to be standing when it closed.
    let epoch = Instant::now();
    let mut stats = FrameStats::default();
    stats.note_draw(Duration::from_millis(3), epoch);
    stats.note_draw(
        Duration::from_millis(120),
        epoch + Duration::from_millis(200),
    );
    let crate::app::run::Noted::Lane(lane) = stats.note_draw(
        Duration::from_millis(4),
        epoch + Duration::from_millis(1_000),
    ) else {
        panic!("the second closes");
    };
    assert_eq!(
        lane.worst_draw_ms, 120,
        "the window's maximum, not its last draw"
    );
}

#[test]
fn the_flip_styles_the_retained_opener_by_its_own_span() {
    // The flip's owner lookup keys on the same first retained
    // character as the strip's: a selector opening the line inside
    // its own span once attributed the character after it to the
    // selector's style, so the reversed ink flashed the wrong
    // color for the sweep.
    let mut lines = vec![Line::from(vec![
        Span::styled("\u{fe0f}", Style::default().fg(Color::Red)),
        Span::styled("a b", Style::default().fg(Color::Green)),
    ])];
    reverse_selection(
        &mut lines,
        0,
        &CellSelection {
            anchor: CellPos { line: 0, col: 0 },
            head: CellPos { line: 0, col: 0 },
        },
    );
    let line = lines.first().expect("the fixture line survives the flip");
    let flipped = line
        .spans
        .iter()
        .find(|span| span.content.contains('a'))
        .expect("the retained opener flips");
    assert!(
        flipped
            .style
            .add_modifier
            .contains(ratatui::style::Modifier::REVERSED),
        "the swept cell flips"
    );
    assert_eq!(
        flipped.style.fg,
        Some(Color::Green),
        "the flipped ink carries the character's own span's style"
    );
}

#[test]
fn an_expanded_edit_with_an_undiffable_output_keeps_the_plain_expansion() {
    // The edit family's rows own the diff render only when the
    // parser says diff; an error body or a large-file preview
    // falls back to the plain input/output expansion, and that
    // branch needs its own witness — a claim without a test is
    // how the branch rots.
    let mut subject = app();
    subject.tools.tool_details.insert(
        "call_err".to_string(),
        ToolDetail {
            input_json: "{\"file_path\": \"src/gone.rs\"}".to_string(),
            output: "Edit failed: old_text not found in src/gone.rs".to_string(),
        },
    );
    subject
        .expansion
        .expanded_tools
        .insert("call_err".to_string());
    let block = ContentBlock::Tool {
        name: "Edit".to_string(),
        call_id: "call_err".to_string(),
        input_preview: "src/gone.rs".to_string(),
        output_preview: String::new(),
        retained_input: String::new(),
        success: false,
        elapsed_secs: 0.1,
    };
    let mut lines = Vec::new();
    let mut summaries = HashMap::new();
    subject.push_tool_block_lines(&block, 80, &mut lines, &mut summaries, &mut Vec::new());
    let flat: String = lines
        .iter()
        .map(|line| {
            line.spans
                .iter()
                .map(|span| span.content.to_string())
                .collect::<String>()
        })
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        flat.contains("input:"),
        "the plain expansion renders for an undiffable edit output: {flat}"
    );
    assert!(
        flat.contains("output:"),
        "the raw output is shown verbatim: {flat}"
    );
    assert!(
        !flat.contains("lines changed"),
        "no stats bar renders for an undiffable output: {flat}"
    );
}

#[test]
fn an_expanded_edit_renders_its_diff_with_real_line_numbers() {
    // The expanded detail of an edit-family call is the parsed
    // diff — banded rows, both gutters — not the raw receipt; the
    // layout follows the config, and an unparseable output keeps
    // the plain input/output expansion.
    let mut config = dch_config::DchConfig::default();
    config.display.diff_layout = dch_config::DiffLayout::Inline;
    let mut subject = TuiApp::new(config);
    let receipt = [
        "Changed: src/lib.rs (modified)",
        "│ 1 line removed, 1 added",
        "@@ -38,3 +38,3 @@",
        "  fn main() {",
        "-     let old = previous();",
        "+     let new = followup();",
        "  }",
    ]
    .join("\n");
    subject.tools.tool_details.insert(
        "call_diff".to_string(),
        ToolDetail {
            input_json: "{\"file_path\": \"src/lib.rs\"}".to_string(),
            output: receipt,
        },
    );
    subject
        .expansion
        .expanded_tools
        .insert("call_diff".to_string());
    let block = ContentBlock::Tool {
        name: "Edit".to_string(),
        call_id: "call_diff".to_string(),
        input_preview: "src/lib.rs".to_string(),
        output_preview: String::new(),
        retained_input: String::new(),
        success: true,
        elapsed_secs: 0.1,
    };
    let mut lines = Vec::new();
    let mut summaries = HashMap::new();
    subject.push_tool_block_lines(&block, 100, &mut lines, &mut summaries, &mut Vec::new());
    let rendered: Vec<String> = lines
        .iter()
        .map(|line| {
            line.spans
                .iter()
                .map(|span| span.content.to_string())
                .collect()
        })
        .collect();
    let joined = rendered.join("\n");
    assert!(
        joined.contains("+1") && joined.contains("-1") && joined.contains("2 lines changed"),
        "the stats bar leads the block: {joined}"
    );
    assert!(
        !joined.contains("@@"),
        "no raw hunk header — the rendered rows carry the addresses"
    );
    assert!(
        joined.contains("39") && joined.contains("previous();"),
        "the removal carries its real old-side number: {joined}"
    );
    assert!(
        !joined.contains("input:"),
        "the diff replaces the raw input/output expansion: {joined}"
    );
    assert!(
        subject
            .tools
            .tool_details
            .get("call_diff")
            .is_some_and(|detail| detail.output.contains("let new")),
        "the detail record itself is untouched by rendering"
    );
}

#[test]
fn the_half_cell_edges_render_beside_the_center() {
    let (_observer, state) = crate::observer::TuiObserverState::new().into_observer();
    let mut config = dch_config::DchConfig::default();
    config.display.strip_style = dch_config::StripStyle::Worm;
    let mut app = TuiApp::from_observer_state(config, state.clone());
    state
        .agent_running
        .store(true, std::sync::atomic::Ordering::Relaxed);
    app.run_anchor = Some(
        Instant::now()
            .checked_sub(Duration::from_millis(1850))
            .expect("the monotonic clock is well past its epoch"),
    );
    let mut terminal = ratatui::Terminal::new(ratatui::backend::TestBackend::new(80, 1)).unwrap();
    terminal
        .draw(|frame| {
            app.render_pulse_strip(
                frame,
                Rect {
                    x: 0,
                    y: 0,
                    width: 80,
                    height: 1,
                },
            );
        })
        .unwrap();
    let buffer = terminal.backend().buffer();
    assert!(
        buffer
            .cell((33, 0))
            .is_some_and(|cell| cell.symbol() == " "),
        "clear cells sit before the run"
    );
    assert!(
        buffer
            .cell((34, 0))
            .is_some_and(|cell| cell.symbol() == "╶"),
        "the tail's solid half-tick leads the run"
    );
    assert!(
        buffer
            .cell((35, 0))
            .is_some_and(|cell| cell.symbol() == "─"),
        "full cells carry the run between the dashes"
    );
    assert!(
        buffer
            .cell((45, 0))
            .is_some_and(|cell| cell.symbol() == "─"),
        "full cells reach the head's half"
    );
    assert!(
        buffer
            .cell((46, 0))
            .is_some_and(|cell| cell.symbol() == "╴"),
        "the head's solid half-tick ends the run"
    );
    assert!(
        buffer
            .cell((47, 0))
            .is_some_and(|cell| cell.symbol() == " "),
        "clear cells sit beyond the head"
    );
}

#[test]
fn a_stale_turn_publication_never_backfills_a_later_manual_pass() {
    // The interleaving the attribution stamps exist for: an earlier
    // fold's marked head sits in a pending turn-end publication
    // when a later manual pass's row lands in the same drain. The
    // publication answers pass one and the row is pass two, so the
    // row takes its own filing's words and the stale publication
    // settles nothing.
    let mut app = app();
    let stale = std::sync::Arc::new(vec![loopctl::message::Message::user(
        "## Conversation summary (compacted)\n- the first pass's ledger",
    )]);
    app.state
        .turn_histories
        .lock()
        .expect("the turn-history lock")
        .push(TurnPublication {
            passes: 1,
            boundary: 0,
            history: stale,
        });
    let own = std::sync::Arc::new(vec![loopctl::message::Message::user(
        "## Conversation summary (compacted)\n- the second pass's ledger",
    )]);
    app.state
        .compaction_publications
        .lock()
        .expect("the publications lock")
        .push(CompactionFiling {
            pass: 2,
            folded: own,
        });
    app.state
        .compactions
        .lock()
        .expect("the compaction lock")
        .push(CompactionEvent {
            boundary: 0,
            seq: 0,
            pass: 2,
            record: TuiMessage::Compacted {
                tokens_before: 10,
                tokens_after: 5,
                reason: "manual".to_string(),
                evicted: 3,
                duration_ms: 100,
                compactor: Some("structured".to_string()),
                compression_ratio: Some(2.0),
                summary: None,
                timestamp: chrono::Utc::now(),
            },
        });
    app.drain_shared_state();
    match app.conversation().last() {
        Some(TuiMessage::Compacted { summary, .. }) => assert!(
            summary
                .as_deref()
                .is_some_and(|text| text.contains("the second pass's ledger")),
            "the row takes its own pass's words, never the earlier fold's: {summary:?}"
        ),
        other => panic!("the compacted row landed: {other:?}"),
    }
}

#[test]
fn a_late_filing_never_serves_a_later_pass() {
    // The orphaned-filing interleaving: a row settles through the
    // turn-end channel and its own filing arrives only afterwards,
    // too late to pair. The late filing must linger inert — its
    // pass is spent, its number never reused — while the next
    // manual pass's row takes exactly its own filing's words.
    let mut app = app();
    let settled = std::sync::Arc::new(vec![loopctl::message::Message::user(
        "## Conversation summary (compacted)\n- the first pass's ledger",
    )]);
    app.state
        .turn_histories
        .lock()
        .expect("the turn-history lock")
        .push(TurnPublication {
            passes: 1,
            boundary: 0,
            history: settled,
        });
    app.state
        .compactions
        .lock()
        .expect("the compaction lock")
        .push(CompactionEvent {
            boundary: 0,
            seq: 0,
            pass: 1,
            record: compacted_row("threshold exceeded"),
        });
    app.drain_shared_state();
    let late = std::sync::Arc::new(vec![loopctl::message::Message::user(
        "## Conversation summary (compacted)\n- the first pass's late filing",
    )]);
    let own = std::sync::Arc::new(vec![loopctl::message::Message::user(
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
            folded: late,
        });
        filings.push(CompactionFiling {
            pass: 2,
            folded: own,
        });
    }
    app.state
        .compactions
        .lock()
        .expect("the compaction lock")
        .push(CompactionEvent {
            boundary: 0,
            seq: 0,
            pass: 2,
            record: compacted_row("manual"),
        });
    app.drain_shared_state();
    let rows = app.conversation();
    match rows.first() {
        Some(TuiMessage::Compacted { summary, .. }) => assert!(
            summary
                .as_deref()
                .is_some_and(|text| text.contains("the first pass's ledger")),
            "the first row keeps the words its own publication carried: {summary:?}"
        ),
        other => panic!("the first compacted row landed: {other:?}"),
    }
    match rows.last() {
        Some(TuiMessage::Compacted { summary, .. }) => assert!(
            summary
                .as_deref()
                .is_some_and(|text| text.contains("the second pass's ledger")),
            "the later row takes its own filing's words, never the \
                 orphan's: {summary:?}"
        ),
        other => panic!("the second compacted row landed: {other:?}"),
    }
    let lingering: Vec<u64> = app
        .state
        .compaction_publications
        .lock()
        .expect("the publications lock")
        .iter()
        .map(|filing| filing.pass)
        .collect();
    assert_eq!(
        lingering,
        vec![1],
        "the late filing lingers inert — spent passes are never reused"
    );
}

#[test]
fn an_ordinary_message_addition_keeps_a_standing_debt_standing() {
    // The release is the replacement's, not the list's: a conversation
    // that merely grows — a reply landing, a tool result arriving —
    // keeps its debts, for their indexes still name the rows they
    // were stamped against.
    let mut app = app();
    app.state
        .compactions
        .lock()
        .expect("the compaction lock")
        .push(CompactionEvent {
            boundary: 0,
            seq: 0,
            pass: 1,
            record: compacted_row("threshold exceeded"),
        });
    app.drain_shared_state();
    assert_eq!(
        app.compaction_summary_owed,
        vec![(1, 0)],
        "the unmarked pass leaves its debt"
    );
    app.push_message(TuiMessage::Assistant {
        blocks: vec![ContentBlock::Text {
            text: "work continues".to_string(),
        }],
        timestamp: chrono::Utc::now(),
        duration_ms: None,
    });
    app.drain_shared_state();
    assert_eq!(
        app.compaction_summary_owed,
        vec![(1, 0)],
        "an ordinary addition never releases a debt"
    );
}

#[test]
fn the_arts_height_never_trims_the_picture() {
    // The whole picture at every resolution: a pane that cannot
    // seat a rung's rows declines to a smaller rung — height
    // narrows the fjord, it never windows its water away.
    let short = rendered_art_columns(120, 24);
    let mid = rendered_art_columns(120, 50);
    let tall = rendered_art_columns(120, 90);
    assert_eq!(mid, tall, "past the fit, the width holds: {mid} vs {tall}");
    assert!(
        short < mid,
        "a shorter pane narrows to a smaller whole rung: {short} vs {mid}"
    );

    let short_rows = rendered_art_rows(120, 24);
    let tall_rows = rendered_art_rows(120, 90);
    assert!(
        short_rows < tall_rows,
        "a taller pane shows a taller rung, whole: {short_rows} vs {tall_rows}"
    );
}

#[test]
fn the_arts_width_follows_the_panes_width() {
    // A wider pane earns a wider rung — the ladder's whole point —
    // up to the ladder's ceiling, beyond which the width holds and
    // only the height can add rows.
    let snug = rendered_art_columns(80, 50);
    let roomy = rendered_art_columns(100, 50);
    let giant = rendered_art_columns(120, 50);
    assert!(
        snug < roomy && roomy < giant,
        "width drives the rung: {snug} < {roomy} < {giant}"
    );
    let beyond = rendered_art_columns(220, 50);
    let ceiling = rendered_art_columns(200, 50);
    assert_eq!(
        ceiling, beyond,
        "past the ladder's ceiling the width holds: {ceiling} vs {beyond}"
    );
}

#[test]
fn a_roomy_pane_paints_the_larger_scale() {
    // Quality follows both axes under the cover-crop: width drives
    // the rung up to the ladder's ceiling, and past it a taller
    // pane adds rows of the same-wide art.
    let snug = rendered_art(50, 40);
    let roomy = rendered_art(140, 30);
    let giant = rendered_art(220, 80);
    assert!(snug < 1200, "the snug pane holds the smallest rung: {snug}");
    assert!(
        snug * 2 < roomy,
        "the roomy pane holds a wider rung than snug: {snug} vs {roomy}"
    );
    assert!(
        giant > roomy,
        "the giant pane shows more rows of the same-wide art: \
             {giant} vs {roomy}"
    );
}

#[test]
fn alt_arrows_walk_the_submitted_prompts() {
    // Three prompts with tall answers between them and a steered
    // echo beside the last: Alt+Up seats each prompt's first row
    // at the viewport's top in turn — the echo is not a stop — the
    // walk past the first prompt answers with a notice instead of
    // a move, and Alt+Down walks back the other way.
    let mut app = app();
    let tall = "an answer paragraph of some length, wrapping across \
             several rows when the pane is narrow\n"
        .repeat(6);
    for prompt in ["first ask", "second ask", "third ask"] {
        app.push_message(TuiMessage::User {
            text: prompt.to_string(),
            timestamp: chrono::Utc::now(),
            steered: false,
            unsent: false,
        });
        app.push_message(TuiMessage::Assistant {
            blocks: vec![ContentBlock::Text { text: tall.clone() }],
            timestamp: chrono::Utc::now(),
            duration_ms: None,
        });
    }
    app.push_message(TuiMessage::User {
        text: "a steered echo beside the tail".to_string(),
        timestamp: chrono::Utc::now(),
        steered: true,
        unsent: false,
    });
    let mut terminal =
        ratatui::Terminal::new(ratatui::backend::TestBackend::new(60, 20)).expect("terminal");
    terminal.draw(|frame| app.render(frame)).expect("draw");
    assert_eq!(
        app.bake.user_prompt_marks.len(),
        3,
        "only submitted prompts are stops: {:?}",
        app.bake.user_prompt_marks
    );
    let total = app.pacing.last_layout_lines;
    let viewport = app.pacing.last_layout_viewport;
    let marks = app.bake.user_prompt_marks.clone();
    let mark = |index: usize| marks.get(index).copied().unwrap_or_default();
    let expected = |mark: usize| total.saturating_sub(viewport).saturating_sub(mark);

    app.handle_key_inner(KeyEvent::new(KeyCode::Up, KeyModifiers::ALT));
    assert_eq!(
        app.scroll_offset(),
        expected(mark(2)),
        "Alt+Up seats the newest submitted prompt at the top"
    );
    app.handle_key_inner(KeyEvent::new(KeyCode::Up, KeyModifiers::ALT));
    assert_eq!(
        app.scroll_offset(),
        expected(mark(1)),
        "the second press walks one prompt older"
    );
    app.handle_key_inner(KeyEvent::new(KeyCode::Up, KeyModifiers::ALT));
    assert_eq!(
        app.scroll_offset(),
        expected(mark(0)),
        "the third press seats the first prompt"
    );
    app.handle_key_inner(KeyEvent::new(KeyCode::Up, KeyModifiers::ALT));
    assert!(
        app.transient_notice
            .as_ref()
            .is_some_and(|(text, _)| text.contains("no earlier prompt")),
        "past the oldest prompt the walk answers with a notice: {:?}",
        app.transient_notice
    );
    app.handle_key_inner(KeyEvent::new(KeyCode::Down, KeyModifiers::ALT));
    assert_eq!(
        app.scroll_offset(),
        expected(mark(1)),
        "Alt+Down walks back toward the newer prompt"
    );
}

#[test]
fn a_detached_pin_holds_its_anchor_over_a_drain_and_a_graduation_below() {
    // The pane-switch repro: scrolled up out of the tail (so the view
    // is detached and holding a pin), the agent finishes its work
    // while the reader is away, one return frame drains the finished
    // reply into the conversation, and — whatever a repaint does —
    // the next layout must keep the same line at the top of the view
    // instead of dragging the view back to the tail or to the top.
    let mut app = app();
    let tall = {
        let mut t = String::new();
        t.push_str("the oldest answer, with the anchor line in it");
        for i in 0..40 {
            let _ = write!(t, "\nolder row {i:02}");
        }
        t
    };
    app.push_message(TuiMessage::User {
        text: "ask a thing".to_string(),
        timestamp: chrono::Utc::now(),
        steered: false,
        unsent: false,
    });
    app.push_message(TuiMessage::Assistant {
        blocks: vec![ContentBlock::Text { text: tall }],
        timestamp: chrono::Utc::now(),
        duration_ms: None,
    });
    let mut terminal =
        ratatui::Terminal::new(ratatui::backend::TestBackend::new(60, 22)).expect("terminal");
    terminal.draw(|frame| app.render(frame)).expect("draw");
    let total0 = app.pacing.last_layout_lines;
    let viewport = app.pacing.last_layout_viewport;
    assert!(
        total0 > viewport,
        "the test needs content taller than the pane (total={total0}, pane={viewport})"
    );

    // Scroll one line up: the view detaches and holds at offset 1.
    app.scroll_the_wheel(true);
    assert_eq!(
        app.scroll_offset(),
        1,
        "a wheel-up detaches one line from the tail"
    );
    // The line the reader holds, by its text — the contract is about this
    // line, not about a number.
    let anchored_line = total0.saturating_sub(viewport).saturating_sub(1);
    let pinned = app
        .bake
        .conversation_cache
        .get(anchored_line)
        .map(ToString::to_string)
        .expect("the anchored row is a baked row");

    // The agent's reply finishes while the reader is away.
    app.state
        .graduations
        .lock()
        .expect("the graduation lock")
        .push(crate::observer::Graduation::Reply {
            boundary: 0,
            text: "the reply that finished while the pane was unfocused".to_string(),
            thinking: None,
        });

    // The return frame: the loop repaints after a focus regain,
    // the layout drains, and settles the scroll for the new size.
    assert!(
        app.take_full_repaint(),
        "a focus regain owes a full repaint"
    );
    app.drain_shared_state();
    terminal.draw(|frame| app.render(frame)).expect("draw");

    // The anchored row is still the view's top row: the offset is
    // whatever seats it there in the grown document — the growth below
    // the tail plus the one notch, whatever that comes to. (Asserting
    // the offset against the row's index held only while the reply
    // added exactly two rows.)
    let total1 = app.pacing.last_layout_lines;
    let viewport1 = app.pacing.last_layout_viewport;
    let offset = app.scroll_offset();
    assert_eq!(
        offset,
        total1
            .saturating_sub(viewport1)
            .saturating_sub(anchored_line),
        "the anchored line (row {anchored_line}) must stay at the top — growth below the tail \
         cannot drag the view back to the bottom (offset {offset}) or the top"
    );
    let top = total1.saturating_sub(viewport1).saturating_sub(offset);
    assert_eq!(
        app.bake
            .conversation_cache
            .get(top)
            .map(ToString::to_string)
            .as_deref(),
        Some(pinned.as_str()),
        "the line under the reader is still the view's top row"
    );
}

/// The tmux repro as a fixture: the reader scrolled up and holding a row
/// while the agent's run goes on, the plan block a `TodoWrite` result
/// armed for folding sitting above that row. The fold comes on the next
/// frame with a running tool (`settle_todo_expansion` inside
/// `render_layout`), in the same frame the new tool's rows land at the
/// tail. The invariant the tests pin is measured, not hardcoded: the
/// foldable block sits entirely above the anchored row, and the line the
/// reader was reading — the view's top row before the fold — is still
/// the view's top row after it; the offset itself may move by exactly
/// what the tail gained, and the fold must cost it nothing.
///
/// An app whose last `TodoWrite` block stands expanded and armed: the
/// detail sits in the tool store, the block is in the conversation, and
/// the expand flag and the auto-fold flag both wait — the next frame
/// with a running tool folds it through `settle_todo_expansion`, and the
/// next `push_message` folds it at once. Thirty rows follow the block, so
/// the document outgrows the pane and the block sits above any pin a
/// reader holds clear of the tail. Returns the app and the block's call
/// id.
fn app_with_an_armed_plan_block() -> (TuiApp, String) {
    let mut app = app();
    let receipt = [
        "# Task List",
        "",
        "● [t1] read the settle math",
        "◐ [t2] write the pin test",
        "○ [t3] document the fix",
    ]
    .join("\n");
    let call_id = "call_todo".to_string();
    app.retain_tool_detail(&call_id, "{\"todos\":[]}", &receipt);
    app.push_message(TuiMessage::Assistant {
        blocks: vec![ContentBlock::Tool {
            name: "TodoWrite".to_string(),
            call_id: call_id.clone(),
            input_preview: String::new(),
            output_preview: receipt,
            retained_input: String::new(),
            success: true,
            elapsed_secs: 0.1,
        }],
        timestamp: chrono::Utc::now(),
        duration_ms: None,
    });
    for i in 0..30 {
        app.push_message(TuiMessage::Assistant {
            blocks: vec![ContentBlock::Text {
                text: format!("working row {i}"),
            }],
            timestamp: chrono::Utc::now(),
            duration_ms: None,
        });
    }
    app.expansion.expanded_tools.insert(call_id.clone());
    app.expansion.auto_expanded_todo = Some(call_id.clone());
    assert!(
        app.expansion.expanded_tools.contains(&call_id),
        "the armed block keeps its expanded rows for the pending fold"
    );
    (app, call_id)
}

#[test]
fn a_fold_above_the_anchored_pin_does_not_drag_the_view_down() {
    let (mut app, call_id) = app_with_an_armed_plan_block();

    let mut terminal =
        ratatui::Terminal::new(ratatui::backend::TestBackend::new(80, 22)).expect("terminal");
    terminal
        .draw(|frame| app.render(frame))
        .expect("first draw");

    let total0 = app.pacing.last_layout_lines;
    let viewport = app.pacing.last_layout_viewport;
    assert!(
        total0 >= viewport + 10,
        "the document outgrows the pane (total={total0}, pane={viewport})"
    );

    // The foldable block's baked rows, from the bake's own row map.
    let block_rows: Vec<usize> = app
        .bake
        .tool_summary_lines
        .iter()
        .filter(|(_, id)| id.as_str() == call_id)
        .map(|(row, _)| *row)
        .collect();
    assert!(!block_rows.is_empty(), "the block baked its rows");
    let block_len0 = block_rows.len();
    let block_end = block_rows.into_iter().max().expect("a row");

    // The reader scrolls up and holds the pin — detached from the tail.
    for _ in 0..14 {
        app.scroll_the_wheel(true);
    }
    let offset0 = app.scroll_offset();
    assert!(offset0 > 0, "the wheel-up detaches the view");
    let anchor0 = total0.saturating_sub(viewport).saturating_sub(offset0);
    assert!(
        anchor0 > block_end,
        "the anchored row ({anchor0}) must sit below the foldable block, \
         whose rows end at {block_end} — that is the repro geometry"
    );
    // The line the reader is holding, by its text — the contract is
    // about this line, not about a number.
    let pinned = app
        .bake
        .conversation_cache
        .get(anchor0)
        .map(ToString::to_string)
        .expect("the anchored row is a baked row");

    // The agent's run goes on: the next tool starts.
    app.active_tools()
        .lock()
        .expect("the tools lock")
        .push(crate::message::ActiveTool {
            call_id: "call_next".to_string(),
            name: "Bash".to_string(),
            input_summary: String::new(),
            start: std::time::Instant::now(),
        });

    // The next frame: `render_layout` folds the armed block above the
    // anchor, the new tool's rows land at the tail, and the paint
    // settles the scroll for the rebaked document.
    terminal
        .draw(|frame| app.render(frame))
        .expect("the folding draw");

    let total1 = app.pacing.last_layout_lines;
    let folded = total0.saturating_sub(total1);
    assert!(
        folded >= 2,
        "the fold removed rows (total {total0} → {total1})"
    );
    assert!(
        app.expansion.auto_expanded_todo.is_none(),
        "the armed block folded when the next tool started"
    );

    // The block gave up more rows than the document did: the new
    // tool's rows landed at the tail in the same frame. Counted off the
    // row map, the rows that left above the pin are the block's own
    // difference — not the document's net change.
    let block_len1 = app
        .bake
        .tool_summary_lines
        .values()
        .filter(|id| id.as_str() == call_id)
        .count();
    let left_above = block_len0.saturating_sub(block_len1);
    assert!(
        left_above > folded,
        "the block above the pin gave up {left_above} rows while the document \
         netted {folded}: the frame also grew the tail"
    );

    // The contract: the anchored row is still the view's top row. Its
    // index rose by the rows that left above it, and the offset moved
    // only by what the tail gained — never by the fold.
    let offset1 = app.scroll_offset();
    let anchored1 = anchor0.saturating_sub(left_above);
    let top1 = total1.saturating_sub(viewport).saturating_sub(offset1);
    let top_text = app
        .bake
        .conversation_cache
        .get(top1)
        .map(ToString::to_string);
    assert_eq!(
        top_text.as_deref(),
        Some(pinned.as_str()),
        "the line the reader was holding must still be the view's top row after \
         the fold (anchor {anchor0} → {anchored1}, offset {offset0} → {offset1}, \
         total {total0} → {total1}, {left_above} rows left above the pin)"
    );
    assert_eq!(
        top1, anchored1,
        "the view's top row is the anchored row's new index"
    );
}
/// Rows above and below a `TodoWrite` block with retained detail, so a
/// pin near the block has the document on both sides of it. `expanded`
/// arms the block the way `drain_shared_state` does after a tool-result
/// graduation — expanded, and folding at the next frame with a running
/// tool or the next push; left folded, a click is what opens it. Returns
/// the app and the block's call id.
fn app_with_a_plan_block_mid_conversation(expanded: bool) -> (TuiApp, String) {
    let mut app = app();
    for i in 0..30 {
        app.push_message(TuiMessage::Assistant {
            blocks: vec![ContentBlock::Text {
                text: format!("row above the block {i:02}"),
            }],
            timestamp: chrono::Utc::now(),
            duration_ms: None,
        });
    }
    let receipt = [
        "# Task List",
        "",
        "● [t1] read the settle math",
        "◐ [t2] write the pin test",
        "○ [t3] document the fix",
    ]
    .join("\n");
    let call_id = "call_todo_mid".to_string();
    app.retain_tool_detail(&call_id, "{\"todos\":[]}", &receipt);
    app.push_message(TuiMessage::Assistant {
        blocks: vec![ContentBlock::Tool {
            name: "TodoWrite".to_string(),
            call_id: call_id.clone(),
            input_preview: String::new(),
            output_preview: receipt,
            retained_input: String::new(),
            success: true,
            elapsed_secs: 0.1,
        }],
        timestamp: chrono::Utc::now(),
        duration_ms: None,
    });
    for i in 0..30 {
        app.push_message(TuiMessage::Assistant {
            blocks: vec![ContentBlock::Text {
                text: format!("working row {i:02}"),
            }],
            timestamp: chrono::Utc::now(),
            duration_ms: None,
        });
    }
    if expanded {
        app.expansion.expanded_tools.insert(call_id.clone());
        app.expansion.auto_expanded_todo = Some(call_id.clone());
    }
    (app, call_id)
}

/// Arm the plan block the way the fixture's `expanded` does — open, and
/// folding at the next frame with a running tool or the next push — once
/// the messages that must not fold it are in, since a push after the
/// arming folds it at the next frame.
fn arm_the_plan_block(app: &mut TuiApp, call_id: &str) {
    app.expansion.expanded_tools.insert(call_id.to_string());
    app.expansion.auto_expanded_todo = Some(call_id.to_string());
}

/// Push single-row assistant lines, so the document grows tall enough to
/// seat a pin well above its tail.
fn push_plain_rows(app: &mut TuiApp, label: &str, count: usize) {
    for i in 0..count {
        app.push_message(TuiMessage::Assistant {
            blocks: vec![ContentBlock::Text {
                text: format!("{label} {i:02}"),
            }],
            timestamp: chrono::Utc::now(),
            duration_ms: None,
        });
    }
}

/// The rows the block under `call_id` holds in the bake's tool map, in
/// order, as the last draw left it.
fn block_rows_of(app: &TuiApp, call_id: &str) -> Vec<usize> {
    let mut rows: Vec<usize> = app
        .bake
        .tool_summary_lines
        .iter()
        .filter(|(_, id)| id.as_str() == call_id)
        .map(|(row, _)| *row)
        .collect();
    rows.sort_unstable();
    rows
}

/// The row the settle holds at the top of the view — the pinned row, as
/// the last layout left it, before the painter seats a whole todo block
/// that fits the pane from its first row ([`painted_top_row`]).
fn top_row(app: &TuiApp) -> usize {
    app.pacing
        .last_layout_lines
        .saturating_sub(app.pacing.last_layout_viewport)
        .saturating_sub(app.scroll_offset())
}

/// The row the painter actually seated at the top of the view, as the
/// pointer's view of the last frame records it: the pinned row, unless a
/// whole todo block that fits the pane was snapped into view.
fn painted_top_row(app: &TuiApp) -> usize {
    app.pointer
        .last_view
        .expect("a frame has been drawn, so the view is known")
        .skip
}

/// The text of the row at the top of the view.
fn top_text(app: &TuiApp) -> Option<String> {
    app.bake
        .conversation_cache
        .get(top_row(app))
        .map(ToString::to_string)
}

/// The `older row NN` a row's text names, if any — every digit of the
/// number, so paragraphs 110 and 119 name different lines.
fn older_row_no(text: &str) -> Option<u32> {
    let rest = text.split("older row ").nth(1)?;
    let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
    digits.parse().ok()
}

/// Scroll up until the view's top row is `row`, assuming the row is
/// reachable from the tail by whole notches, and settle there.
fn seat_the_pin_at(
    app: &mut TuiApp,
    row: usize,
    terminal: &mut ratatui::Terminal<ratatui::backend::TestBackend>,
) {
    terminal
        .draw(|frame| app.render(frame))
        .expect("the seating draw's predecessor");
    let notches = app
        .pacing
        .last_layout_lines
        .saturating_sub(app.pacing.last_layout_viewport)
        .saturating_sub(row);
    for _ in 0..notches {
        app.scroll_the_wheel(true);
    }
    terminal
        .draw(|frame| app.render(frame))
        .expect("the seating draw");
    assert_eq!(
        top_row(app),
        row,
        "the view's top row is seated where asked"
    );
}

/// Click the baked row `row` as the mouse would, through the last frame's
/// view of it; returns whether a tool row was hit.
fn click_baked_row(app: &mut TuiApp, row: usize) -> bool {
    let view = app
        .pointer
        .last_view
        .expect("a frame has been drawn, so the view is known");
    let screen_row = u16::try_from(view.area.y as usize + row.saturating_sub(view.skip))
        .expect("the row is on screen");
    app.toggle_tool_at(view.area.x.saturating_add(1), screen_row)
}

#[test]
fn a_fold_and_a_scroll_in_one_batch_land_where_separate_frames_land() {
    /// Draw once, then scroll until the view's top row is the block's
    /// third row from its end — inside the block, block rows above it —
    /// and settle there. Returns the pin row and the block's first row.
    fn seated_inside_the_block(
        app: &mut TuiApp,
        call_id: &str,
        terminal: &mut ratatui::Terminal<ratatui::backend::TestBackend>,
    ) -> (usize, usize) {
        terminal
            .draw(|frame| app.render(frame))
            .expect("first draw");
        let total = app.pacing.last_layout_lines;
        let viewport = app.pacing.last_layout_viewport;
        let mut block_rows: Vec<usize> = app
            .bake
            .tool_summary_lines
            .iter()
            .filter(|(_, id)| id.as_str() == call_id)
            .map(|(row, _)| *row)
            .collect();
        block_rows.sort_unstable();
        let Some(block_start) = block_rows.first().copied() else {
            panic!("the block baked its rows");
        };
        let block_end = block_rows.last().copied().unwrap_or(block_start);
        assert!(
            block_end >= block_start + 4,
            "the block spans several rows ({block_start}..={block_end})"
        );
        let pin_row = block_end - 2;
        for _ in 0..total.saturating_sub(viewport).saturating_sub(pin_row) {
            app.scroll_the_wheel(true);
        }
        terminal
            .draw(|frame| app.render(frame))
            .expect("the seating draw");
        assert_eq!(
            top_row(app),
            pin_row,
            "the pin is seated inside the block, the row the settle holds at the top"
        );
        assert_eq!(
            painted_top_row(app),
            block_start,
            "the painter seats the whole block, which fits the pane, from its first row — the \
             pin sits inside it, and the click paths read this painted skip"
        );
        (pin_row, block_start)
    }

    /// The fold `push_message` makes of the armed block: a plain message
    /// after it.
    fn push_after_the_fold(app: &mut TuiApp) {
        app.push_message(TuiMessage::Assistant {
            blocks: vec![ContentBlock::Text {
                text: "after the fold".to_string(),
            }],
            timestamp: chrono::Utc::now(),
            duration_ms: None,
        });
    }

    // The reference run: the fold settles in its own frame, then three
    // notches settle in the next.
    let (mut reference, call_id) = app_with_a_plan_block_mid_conversation(true);
    let mut terminal =
        ratatui::Terminal::new(ratatui::backend::TestBackend::new(80, 22)).expect("terminal");
    let (pin_row, block_start) = seated_inside_the_block(&mut reference, &call_id, &mut terminal);
    push_after_the_fold(&mut reference);
    terminal
        .draw(|frame| reference.render(frame))
        .expect("the folding draw");
    for _ in 0..3 {
        reference.scroll_the_wheel(true);
    }
    terminal
        .draw(|frame| reference.render(frame))
        .expect("the scrolling draw");
    let reference_top = top_row(&reference);
    let reference_text = top_text(&reference);
    assert_eq!(
        reference_top,
        block_start.saturating_sub(2),
        "the reference lifts the pin by the block rows that left above it (all but the \
         summary), then moves three: from {pin_row} past the block's first row {block_start}"
    );

    // The batch: the same fold and the same three notches, one settle.
    let (mut batch, call_id) = app_with_a_plan_block_mid_conversation(true);
    let mut terminal =
        ratatui::Terminal::new(ratatui::backend::TestBackend::new(80, 22)).expect("terminal");
    let _ = seated_inside_the_block(&mut batch, &call_id, &mut terminal);
    push_after_the_fold(&mut batch);
    for _ in 0..3 {
        batch.scroll_the_wheel(true);
    }
    terminal
        .draw(|frame| batch.render(frame))
        .expect("the one batching draw");
    assert_eq!(
        top_row(&batch),
        reference_top,
        "a fold and a scroll in one batch land on the row separate frames land on"
    );
    assert_eq!(top_text(&batch), reference_text, "and on the same line");
}

#[test]
fn clicks_on_one_block_before_a_draw_apply_the_net_change_once() {
    for clicks in [1, 3, 2] {
        let (mut app, call_id) = app_with_a_plan_block_mid_conversation(true);
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(80, 22)).expect("terminal");
        terminal
            .draw(|frame| app.render(frame))
            .expect("first draw");
        let block = block_rows_of(&app, &call_id);
        let (block_start, block_end) = (block[0], *block.last().expect("the block baked rows"));
        // Inside the block, block rows above the pin, the block on screen.
        let pin = block_end - 2;
        seat_the_pin_at(&mut app, pin, &mut terminal);

        for _ in 0..clicks {
            assert!(
                click_baked_row(&mut app, block_end - 1),
                "the click lands on the block"
            );
        }
        terminal
            .draw(|frame| app.render(frame))
            .expect("the batching draw");
        let folded = clicks % 2 == 1;
        assert_eq!(
            app.expansion.expanded_tools.contains(&call_id),
            !folded,
            "{clicks} clicks: an odd count leaves the block folded, an even one open"
        );
        let expected = if folded {
            block_start.saturating_add(1)
        } else {
            pin
        };
        assert_eq!(
            top_row(&app),
            expected,
            "{clicks} clicks on one block: the net change applies once (pin {pin}, block \
             {block_start}..={block_end})"
        );
    }
}

#[test]
fn an_expansion_above_the_requested_pin_moves_the_pin_by_the_whole_block() {
    let (mut app, call_id) = app_with_a_plan_block_mid_conversation(false);
    let mut terminal =
        ratatui::Terminal::new(ratatui::backend::TestBackend::new(80, 22)).expect("terminal");
    terminal
        .draw(|frame| app.render(frame))
        .expect("first draw");
    let block = block_rows_of(&app, &call_id);
    assert_eq!(block.len(), 1, "the block stands folded to its summary");
    let summary_row = block[0];

    // The summary one row below the view's top, on screen; then two
    // notches down ask for the row below it as the view's top.
    seat_the_pin_at(&mut app, summary_row - 1, &mut terminal);
    for _ in 0..2 {
        app.scroll_the_wheel(false);
    }
    let requested = summary_row.saturating_add(1);
    let requested_line = app
        .bake
        .conversation_cache
        .get(requested)
        .map(ToString::to_string)
        .expect("the requested row is baked");

    assert!(
        click_baked_row(&mut app, summary_row),
        "the click opens the folded summary, through the frame still on screen"
    );
    terminal
        .draw(|frame| app.render(frame))
        .expect("the batching draw");
    assert!(
        block_rows_of(&app, &call_id).len() > 1,
        "the block expanded in the settle's frame"
    );
    assert_eq!(
        top_text(&app).as_deref(),
        Some(requested_line.as_str()),
        "the row the reader asked for is still the view's top row, moved down by the whole expansion"
    );
}

#[test]
fn a_finished_run_stamps_its_total_onto_the_final_reply_only() {
    let mut app = app();
    let mut queue = app.state.graduations.lock().expect("the graduation lock");
    queue.push(crate::observer::Graduation::Reply {
        boundary: 0,
        text: "checking".to_string(),
        thinking: None,
    });
    queue.push(crate::observer::Graduation::Reply {
        boundary: 0,
        text: "done".to_string(),
        thinking: None,
    });
    queue.push(crate::observer::Graduation::RunEnded {
        boundary: 0,
        duration_ms: 84_000,
        success: true,
    });
    drop(queue);
    app.drain_shared_state();
    let durations: Vec<Option<u64>> = app
        .conversation()
        .iter()
        .filter_map(|message| match message {
            TuiMessage::Assistant { duration_ms, .. } => Some(*duration_ms),
            _ => None,
        })
        .collect();
    assert_eq!(
        durations,
        vec![None, Some(84_000)],
        "only the run's final reply carries the run's total"
    );
}

#[test]
fn a_run_that_graduated_no_reply_drops_its_total() {
    let mut app = app();
    app.push_message(TuiMessage::User {
        text: "do a thing".to_string(),
        timestamp: chrono::Utc::now(),
        steered: false,
        unsent: false,
    });
    app.state
        .graduations
        .lock()
        .expect("the graduation lock")
        .push(crate::observer::Graduation::RunEnded {
            boundary: 0,
            duration_ms: 84_000,
            success: true,
        });
    app.drain_shared_state();
    assert!(
        app.conversation()
            .last()
            .is_some_and(|message| matches!(message, TuiMessage::User { .. })),
        "a run with no reply leaves the conversation alone — no stranger is stamped"
    );
}

#[test]
fn an_assistant_reply_renders_its_duration_as_a_trailing_line() {
    let mut app = app();
    app.push_message(TuiMessage::Assistant {
        blocks: vec![ContentBlock::Text {
            text: "the measured answer".to_string(),
        }],
        timestamp: chrono::Utc::now(),
        duration_ms: Some(5_424_500),
    });
    app.push_message(TuiMessage::Assistant {
        blocks: vec![ContentBlock::Text {
            text: "the unmeasured answer".to_string(),
        }],
        timestamp: chrono::Utc::now(),
        duration_ms: None,
    });
    let mut terminal =
        ratatui::Terminal::new(ratatui::backend::TestBackend::new(80, 20)).expect("terminal");
    terminal.draw(|frame| app.render(frame)).expect("draw");
    let showing = buffer_text(terminal.backend().buffer());
    assert!(
        showing.contains("1h 30m 24s"),
        "a measured reply carries its duration on a trailing line: {showing}"
    );
    assert_eq!(
        showing.matches("1h 30m 24s").count(),
        1,
        "an unmeasured reply renders no duration line: {showing}"
    );
}

#[test]
fn durations_render_in_their_largest_fitting_units() {
    assert_eq!(format_duration(0), "<1s");
    assert_eq!(format_duration(999), "<1s");
    assert_eq!(format_duration(1_000), "1s");
    assert_eq!(format_duration(42_500), "42s");
    assert_eq!(format_duration(60_000), "1m 0s");
    assert_eq!(format_duration(84_000), "1m 24s");
    assert_eq!(format_duration(3_600_000), "1h 0m 0s");
    assert_eq!(format_duration(5_424_500), "1h 30m 24s");
}

#[test]
fn the_keys_that_belong_to_the_app_survive_the_sheet() {
    // The keys that read the conversation rather than answer the sheet
    // stay the app's, so a user can page for context with a question up.
    for code in [KeyCode::PageUp, KeyCode::PageDown, KeyCode::F(2)] {
        assert!(
            key_survives_the_sheet(KeyEvent::new(code, KeyModifiers::NONE)),
            "{code:?} reads the conversation, not the sheet"
        );
    }
    assert!(key_survives_the_sheet(KeyEvent::new(
        KeyCode::Char('c'),
        KeyModifiers::CONTROL
    )));
    for key in [
        KeyEvent::new(KeyCode::Char('y'), KeyModifiers::NONE),
        KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
        KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE),
        KeyEvent::new(KeyCode::Char('c'), KeyModifiers::NONE),
    ] {
        assert!(
            !key_survives_the_sheet(key),
            "{key:?} belongs to the sheet in front of the user"
        );
    }
}

#[test]
fn relativize_spells_home_as_tilde_and_deeper_paths_under_it() {
    // The `~/` shape: home itself is the bare tilde, a directory
    // under it keeps its tail, and a directory outside it has no
    // relative spelling at all — the caller shows the full path.
    let home = Path::new("/home/tester");
    assert_eq!(
        relativize(Path::new("/home/tester"), home).as_deref(),
        Some("~"),
        "the home directory itself is the bare tilde"
    );
    assert_eq!(
        relativize(Path::new("/home/tester/repos/dch"), home).as_deref(),
        Some("~/repos/dch"),
        "a directory under home keeps its tail under the tilde"
    );
    assert_eq!(
        relativize(Path::new("/srv/work"), home),
        None,
        "a directory outside home has no relative spelling"
    );
}

#[test]
fn an_expanded_preview_spends_only_the_rows_the_sheet_has() {
    // The budget is the sheet's inner height minus the prompt rows
    // drawn and the fixed rows owed (scopes, reason, spacer,
    // hints — each block measured at its wrapped length), floored
    // at one so a cramped pane still shows the preview's first
    // line, and capped at the standing ceiling so a tall pane does
    // not hand an enormous command the sheet.
    let hints = "y allows · n or esc denies · e expands";
    let blocks = [
        "a remembers: cargo build",
        "d remembers: rm",
        "reason: ship it▏",
    ];
    let fixed = expanded_fixed_rows(&blocks, hints, 80);
    // A tall sheet: everything fits, the ceiling binds.
    assert_eq!(
        expanded_command_budget(100, 3, fixed),
        MAX_EXPANDED_OVERLAY_ROWS,
        "a tall pane spends the standing ceiling, no more"
    );
    // A short sheet: inner height (less borders) minus prompt and
    // fixed rows is exactly the preview's budget — nothing more.
    let budget = expanded_command_budget(20, 3, fixed);
    assert_eq!(
        budget,
        usize::from(20u16.saturating_sub(2))
            .saturating_sub(3)
            .saturating_sub(fixed),
        "the short pane spends its remaining rows, no more"
    );
    assert_eq!(
        3 + fixed + budget,
        usize::from(20u16.saturating_sub(2)),
        "prompt, fixed rows, and preview fill the sheet exactly"
    );
    // A pane with nothing to spare: the floor still shows one row.
    assert_eq!(
        expanded_command_budget(6, 3, fixed),
        1,
        "a cramped pane still shows the preview's first line"
    );
}

#[test]
fn an_overflowing_preview_keeps_its_ellipsis_row_inside_the_budget() {
    // The wrapper's row ceiling includes its own ellipsis row: a
    // command whose wrap runs past the budget returns exactly the
    // budget's rows — the ellipsis and the budget's remaining tail
    // rows — so prompt, preview, and fixed rows fill the sheet
    // exactly and the final hint row is never clipped. A wrap that
    // fits the budget, exactly or with room, returns its own rows
    // unchanged.
    let wrap_at = 10;
    let budget = 3;
    let fits = "aa bb cc";
    assert_eq!(
        wrap_prompt_rows_last(fits, wrap_at, budget).len(),
        1,
        "a short command returns its own single row"
    );
    let exact = "aa bb cc dd ee ff gg hh ii";
    assert_eq!(
        wrap_prompt_rows_last(exact, wrap_at, budget).len(),
        budget,
        "a wrap that exactly spends the budget returns it whole"
    );
    let overflowing = "aa bb cc dd ee ff gg hh ii jj kk ll";
    let rows = wrap_prompt_rows_last(overflowing, wrap_at, budget);
    assert_eq!(
        rows.len(),
        budget,
        "the ellipsis row is counted inside the budget, never added on top of it"
    );
    assert_eq!(
        rows.first().map(String::as_str),
        Some("…"),
        "the cut is named where the reader's eye lands"
    );
    // The sheet-level composition the budget exists for: with the
    // prompt drawn and the fixed rows owed, an overflowing command
    // still leaves the sheet's total at or under its inner height.
    let hints = "y allows · n or esc denies · e expands";
    let blocks = ["a remembers: cargo build", "d remembers: rm"];
    let fixed = expanded_fixed_rows(&blocks, hints, 80);
    let sheet_prompt_rows = 3;
    let budget = expanded_command_budget(20, sheet_prompt_rows, fixed);
    let preview = wrap_prompt_rows_last(overflowing, 80, budget);
    assert!(
        sheet_prompt_rows + fixed + preview.len() <= usize::from(20u16.saturating_sub(2)),
        "prompt, fixed rows, and an overflowing preview stay inside the sheet's inner height"
    );
}

#[test]
fn multi_row_blocks_are_counted_at_their_wrapped_length() {
    // The fixed-rows measurement must count what the renderer
    // appends: a long scope on a narrow pane wraps to the overlay's
    // row ceiling, and a one-row-per-block guess would hand the
    // preview rows the sheet has already spent — pushing scope text
    // and hints past the sheet's bottom edge.
    let hints = "y allows · n or esc denies";
    let narrow = 20;
    let long_scope = "a remembers: cargo build --workspace --quiet · repeated again and again";
    let blocks = [long_scope, "d remembers: rm"];
    let wrapped_scope = wrap_prompt_rows(long_scope, narrow, MAX_OVERLAY_ROWS);
    assert!(
        wrapped_scope.len() > 1,
        "the fixture genuinely wraps — a one-row block could never pin the undercount"
    );
    let measured = expanded_fixed_rows(&blocks, hints, narrow);
    let by_hand = wrapped_scope.len()
        + wrap_prompt_rows("d remembers: rm", narrow, MAX_OVERLAY_ROWS).len()
        + 1
        + wrap_prompt_rows(hints, narrow, MAX_OVERLAY_ROWS).len();
    assert_eq!(
        measured, by_hand,
        "each block counts at the length its wrap will render at"
    );
}

#[test]
fn the_live_case_denies_only_what_was_refused_and_blessings_survive() {
    // The sheet-level pin on the narrow deny derivation: a session
    // that blessed
    // `cargo build` earlier, then pressed `d` on
    // `cargo build … | tail -30`, records nothing — the narrow
    // derivation mints only `cargo build`, and the memory skips
    // what the allow list already carries. The blessing survives;
    // no reader-deny rule is minted by association.
    let mut app = TuiApp::new(dch_config::DchConfig::default());
    let memory = crate::queue::PermissionMemory::default();
    let _gained = memory.remember_rules(&[PermissionRule::ShellPrefix {
        prefix: "cargo build".to_string(),
    }]);
    app.set_permission_memory(memory.clone());
    app.permission
        .pending_permissions
        .push_back(crate::permission::PermissionRequest {
            asked_at: std::time::Instant::now(),
            tool_name: "Bash".to_string(),
            prompt: "Allow 'Bash' (ShellExecute) in Interactive mode?".to_string(),
            input: serde_json::json!({
                "command": "cargo build --workspace --quiet 2>&1 | tail -30"
            }),
            always: vec![
                PermissionRule::ShellPrefix {
                    prefix: "cargo build".to_string(),
                },
                PermissionRule::ShellPrefix {
                    prefix: "tail".to_string(),
                },
            ],
            never: vec![PermissionRule::ShellPrefix {
                prefix: "cargo build".to_string(),
            }],
            reply: tokio::sync::oneshot::channel().0,
        });
    // An approval answers a rendered ask: the pin draws the sheet
    // once so the press finds it answerable.
    let _ = app.permission.shown_permission();
    app.permission
        .permission_key(KeyEvent::new(KeyCode::Char('d'), KeyModifiers::NONE));
    assert!(
        memory.deny_rules().is_empty(),
        "the refusal minted nothing — the verb was already blessed"
    );
    assert_eq!(
        memory.allow_rules(),
        vec![PermissionRule::ShellPrefix {
            prefix: "cargo build".to_string()
        }],
        "the blessing is sticky"
    );
}

#[test]
fn a_forget_matches_the_rule_it_rendered_not_the_position_it_landed_on() {
    // The listing's numbers are a snapshot: the memory can move
    // between the render and the press — a queued `/resume`'s
    // adopt replaces the pair wholesale — so the press removes
    // the rule the user read or nothing, never whatever now
    // occupies the position.
    let mut app = TuiApp::new(dch_config::DchConfig::default());
    app.permission.permission_memory.adopt(
        vec![crate::queue::PermissionRule::ShellPrefix {
            prefix: "cargo test".to_string(),
        }],
        vec![],
        false,
    );
    let out = command_output(&mut app, "/permissions");
    assert!(
        out.contains("1. every future `cargo test` run"),
        "the render numbers the rule the user read: {out}"
    );
    // The adopt the resume rides in: the rendered rule is gone, a
    // different one holds the position.
    app.permission.permission_memory.adopt(
        vec![crate::queue::PermissionRule::ShellPrefix {
            prefix: "cargo build".to_string(),
        }],
        vec![],
        false,
    );
    let out = command_output(&mut app, "/permissions forget 1");
    assert!(
        out.contains("no longer remembered as rendered"),
        "the mismatch is named, not silently re-keyed: {out}"
    );
    assert_eq!(
        app.permission.permission_memory.allow_rules(),
        vec![crate::queue::PermissionRule::ShellPrefix {
            prefix: "cargo build".to_string(),
        }],
        "the rule holding the position survives the mismatched press"
    );
    // The happy twin: a fresh render re-keys the press, and the
    // forget removes exactly the rule it now names.
    let out = command_output(&mut app, "/permissions");
    assert!(
        out.contains("cargo build"),
        "the fresh render lists what is live: {out}"
    );
    let out = command_output(&mut app, "/permissions forget 1");
    assert!(
        out.contains("Forgot remembered permission"),
        "the re-keyed press removes what it rendered: {out}"
    );
    assert!(
        app.permission.permission_memory.allow_rules().is_empty(),
        "the rendered rule is out of the memory"
    );
}

#[test]
fn a_repair_under_standing_damage_reseeds_and_releases_the_adoption_guard() {
    // The repair's serialization pin: with the driver's adoption
    // guard installed the way production wires it, the recovery
    // runs its two steps — the verdict's clearing, the cell's
    // re-seed — under that guard and gives it back, so a
    // concurrent resume adoption cannot interleave between them
    // and a leaked guard cannot deadlock the next adoption.
    let mut config = dch_config::DchConfig::default();
    config.permissions.rules = vec![dch_config::PermissionRuleConfig {
        id: None,
        outcome: dch_config::PermissionRuleOutcome::Allow,
        tool: Some("Bash".to_string()),
        shell_prefix: None,
        path_glob: None,
    }];
    let mut app = TuiApp::new(config.clone());
    let memory = crate::queue::PermissionMemory::default();
    memory.mark_damaged();
    app.set_permission_memory(memory);
    let rules_cell = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    app.set_permission_config_rules_cell(Some(std::sync::Arc::clone(&rules_cell)));
    let adoption_guard = std::sync::Arc::new(std::sync::Mutex::new(()));
    app.set_permission_adoption_guard(Some(std::sync::Arc::clone(&adoption_guard)));

    // The user walks the door the notices name: the listing reviews
    // the standing damage, and the repair acts on that review.
    app.permissions_command(None);
    app.permissions_command(Some("repair"));

    let rules = rules_cell
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    assert_eq!(
        *rules,
        config.permissions.engine_rules(),
        "the repair re-seeds the config layer at the configuration's own join"
    );
    drop(rules);
    assert!(
        adoption_guard.try_lock().is_ok(),
        "the repair releases the adoption guard — a leak would deadlock the next adoption"
    );
    assert!(
        !app.permission.permission_memory.damage_standing(),
        "the verdict cleared"
    );
}

#[test]
fn returning_to_the_bare_prefix_rederives_not_recycles() {
    // A cycle opened on a fragment freezes that fragment's filtered
    // list; deleting back to the bare prefix must re-derive the
    // whole list, not keep stepping the stale filter. Only a cycle
    // that opened bare holds the bare prefix.
    let mut app = TuiApp::new(dch_config::DchConfig::default());
    app.handle_event(&crossterm::event::Event::Paste("/theme ligh".to_string()));
    let tab = crossterm::event::Event::Key(crossterm::event::KeyEvent::new(
        KeyCode::Tab,
        KeyModifiers::NONE,
    ));
    assert!(app.handle_event(&tab), "Tab steps the filtered cycle");
    let cycle = app
        .completion
        .completion
        .as_ref()
        .expect("the filtered cycle stands");
    assert_eq!(cycle.candidates.len(), 3, "ligh* filters three themes");
    assert!(!cycle.bare, "the cycle opened on a fragment");
    while app.composer.input.text() != "/theme " {
        app.handle_event(&crossterm::event::Event::Key(
            crossterm::event::KeyEvent::new(KeyCode::Backspace, KeyModifiers::NONE),
        ));
    }
    assert!(app.handle_event(&tab), "Tab at the bare prefix re-derives");
    let cycle = app
        .completion
        .completion
        .as_ref()
        .expect("a fresh cycle stands");
    assert!(
        cycle.candidates.len() > 3,
        "the bare prefix cycles the whole palette, not the stale filter"
    );
    assert!(cycle.bare, "the fresh cycle opened bare");
}

#[test]
fn a_typed_fragment_tab_walks_only_its_filter() {
    // The user's exact flow, typed character by character: the
    // fragment's filtered list is what Tab walks, press after
    // press — never the whole palette. The stale-path guard: a
    // bare-prefix walk first (the whole list), then typing `ligh`
    // over it must retire that cycle and re-derive the filter.
    let mut app = TuiApp::new(dch_config::DchConfig::default());
    for ch in "/theme ligh".chars() {
        app.handle_event(&crossterm::event::Event::Key(
            crossterm::event::KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE),
        ));
    }
    let tab = crossterm::event::Event::Key(crossterm::event::KeyEvent::new(
        KeyCode::Tab,
        KeyModifiers::NONE,
    ));
    for _ in 0..5 {
        assert!(app.handle_event(&tab), "Tab always answers");
        let cycle = app.completion.completion.as_ref().expect("a cycle stands");
        assert_eq!(
            cycle.candidates.len(),
            3,
            "the walk stays on the filtered list: {:?}",
            cycle.candidates
        );
        assert!(!cycle.bare, "the walk never reopens bare");
    }

    // The stale path: walk the bare prefix's whole list, then
    // build the fragment by hand over it — the bare cycle must
    // retire the moment the composer spells something it never
    // applied, and Tab walks the fragment's filter instead.
    let mut app = TuiApp::new(dch_config::DchConfig::default());
    for ch in "/theme ".chars() {
        app.handle_event(&crossterm::event::Event::Key(
            crossterm::event::KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE),
        ));
    }
    assert!(app.handle_event(&tab), "the bare walk opens");
    while app.composer.input.text() != "/theme " {
        app.handle_event(&crossterm::event::Event::Key(
            crossterm::event::KeyEvent::new(KeyCode::Backspace, KeyModifiers::NONE),
        ));
    }
    for ch in "ligh".chars() {
        app.handle_event(&crossterm::event::Event::Key(
            crossterm::event::KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE),
        ));
    }
    assert!(app.handle_event(&tab), "Tab answers the fragment");
    let cycle = app
        .completion
        .completion
        .as_ref()
        .expect("a fresh cycle stands");
    assert_eq!(
        cycle.candidates.len(),
        3,
        "typing over a bare walk re-derives the filter: {:?}",
        cycle.candidates
    );
}

#[test]
fn a_committed_switch_defers_its_terminal_writes_to_the_flush() {
    let mut app = TuiApp::new(dch_config::DchConfig::default());
    for command in ["/theme nord", "/theme", "/set theme nord"] {
        app.browse.pending_theme_osc = None;
        command_output(&mut app, command);
        let (background, primary) = app
            .browse
            .pending_theme_osc
            .expect("{command} parks its terminal writes on the flush");
        assert_eq!(
            background, app.theme.ui.background,
            "{command} parks the landed palette's canvas, not a key-time leftover"
        );
        assert_eq!(
            primary, app.theme.ui.primary,
            "{command} parks the cursor tint beside the canvas it belongs to"
        );
    }
}

#[test]
fn a_preview_parks_its_canvas_and_a_dismissed_browse_re_arms_the_restore() {
    // The browse preview's terminal half: the palette swap parks the
    // previewed canvas and tint on the flush — the slot a commit parks
    // into — and the browse's dismissal parks the restored palette's
    // pair the same way, so the terminal follows the preview and comes
    // back with it. A direct seat without a proven canvas keeps the
    // deferred inks; the parked canvas is still the previewed palette's
    // own, which the flush writes only on a terminal that took one.
    let _verdict = crate::terminal::MULTIPLEXER_TEST_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    crate::terminal::set_multiplexed_for_tests(Some(false));
    let mut app = TuiApp::new(dch_config::DchConfig::default());
    let before = app.theme.clone();
    app.preview_theme(Theme::by_name("nord").expect("nord resolves"));
    let previewed = app.theme.clone();
    assert_ne!(
        previewed.ui.background, before.ui.background,
        "fixture premise: the preview moved the canvas"
    );
    assert_eq!(
        app.browse.pending_theme_osc,
        Some((previewed.ui.background, previewed.ui.primary)),
        "the preview parks the previewed canvas and tint for the flush"
    );
    app.composer.input.set_text("/theme ".to_string());
    assert!(
        app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)),
        "Esc dismisses the standing browse"
    );
    assert_eq!(
        app.theme.name, before.name,
        "the dismissed browse restores the session's theme"
    );
    assert_eq!(
        app.browse.pending_theme_osc,
        Some((before.ui.background, before.ui.primary)),
        "the dismissal re-arms the restored palette's canvas and tint"
    );
    crate::terminal::set_multiplexed_for_tests(None);
}

/// Serializes the tests that read the process-wide window balance.
///
/// The balance is one counter for the whole test binary, so a test
/// snapshotting it — or sampling it from inside a failing backend —
/// holds this lock for its whole body; without it a parallel test's
/// markers could move the counter between the snapshots these pins
/// compare.
static WINDOW_BALANCE_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[test]
fn the_startup_fallback_restores_without_opening_a_burst() {
    // The branch a host's struct-literal theme reaches: the retry's
    // landing cannot un-mask a palette the registry does not carry, so
    // the terminal gets its own background back through the plain
    // captured restore — never a synchronized-output close the
    // fallback did not open, which would leave the markers unpaired.
    let _balance = WINDOW_BALANCE_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let mut app = TuiApp::new(dch_config::DchConfig::default());
    let mut literal = Theme::by_name("nord").expect("nord resolves");
    literal.name = "host literal";
    app.set_theme(literal);
    let before =
        crate::terminal::SYNCHRONIZED_WINDOW_BALANCE.load(std::sync::atomic::Ordering::Relaxed);
    assert!(
        !app.land_startup_canvas(),
        "an unregistered name cannot un-mask the palette"
    );
    assert_eq!(
        app.theme.name, "host literal",
        "the deferred palette stays as the host installed it"
    );
    assert_eq!(
        crate::terminal::SYNCHRONIZED_WINDOW_BALANCE.load(std::sync::atomic::Ordering::Relaxed),
        before,
        "the fallback opens and closes no synchronized window of its own"
    );
}

/// A backend whose frame writes always fail — the only arm a dead or
/// closing terminal takes, which [`ratatui::backend::TestBackend`]
/// cannot stand in for.
struct FailingBackend {
    /// The process-wide window balance as the failing draw saw it.
    ///
    /// Sampled from inside `draw`, between the burst's opener and
    /// its close, so the owning test can tell an open window from an
    /// absent pair of markers — the before-and-after balance alone
    /// cannot.
    sampled: std::sync::Arc<std::sync::atomic::AtomicIsize>,
}

impl ratatui::backend::Backend for FailingBackend {
    fn draw<'a, I>(&mut self, _content: I) -> std::io::Result<()>
    where
        I: Iterator<Item = (u16, u16, &'a ratatui::buffer::Cell)>,
    {
        self.sampled.store(
            crate::terminal::SYNCHRONIZED_WINDOW_BALANCE.load(std::sync::atomic::Ordering::Relaxed),
            std::sync::atomic::Ordering::Relaxed,
        );
        Err(std::io::Error::other("the frame write failed"))
    }

    fn hide_cursor(&mut self) -> std::io::Result<()> {
        Ok(())
    }

    fn show_cursor(&mut self) -> std::io::Result<()> {
        Ok(())
    }

    fn get_cursor_position(&mut self) -> std::io::Result<ratatui::layout::Position> {
        Ok(ratatui::layout::Position::ORIGIN)
    }

    fn set_cursor_position<P: Into<ratatui::layout::Position>>(
        &mut self,
        _position: P,
    ) -> std::io::Result<()> {
        Ok(())
    }

    fn clear(&mut self) -> std::io::Result<()> {
        Ok(())
    }

    fn size(&self) -> std::io::Result<ratatui::layout::Size> {
        Ok(ratatui::layout::Size {
            width: 80,
            height: 24,
        })
    }

    fn window_size(&mut self) -> std::io::Result<ratatui::backend::WindowSize> {
        Ok(ratatui::backend::WindowSize {
            columns_rows: ratatui::layout::Size {
                width: 80,
                height: 24,
            },
            pixels: ratatui::layout::Size {
                width: 0,
                height: 0,
            },
        })
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[test]
fn a_failed_draw_closes_the_parked_bursts_window() {
    // The burst's window opens before the frame's bytes; a draw that
    // fails mid-frame still owes the close, or the restore bytes the
    // exit guard writes next land inside a window a mode-2026
    // terminal keeps buffering and never paints. One test walks both
    // arms in sequence under the balance lock — the counter is
    // process-wide, so a parallel test's markers could otherwise move
    // it between these snapshots.
    let _balance = WINDOW_BALANCE_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let sampled = std::sync::Arc::new(std::sync::atomic::AtomicIsize::new(0));
    let mut app = TuiApp::new(dch_config::DchConfig::default());
    let mut terminal = ratatui::Terminal::new(FailingBackend {
        sampled: std::sync::Arc::clone(&sampled),
    })
    .expect("terminal");
    let before =
        crate::terminal::SYNCHRONIZED_WINDOW_BALANCE.load(std::sync::atomic::Ordering::Relaxed);
    let drawn = app.draw_frame(
        &mut terminal,
        Some((
            ratatui::style::Color::Rgb(12, 12, 12),
            ratatui::style::Color::Rgb(255, 178, 0),
        )),
    );
    assert!(
        drawn.is_err(),
        "the draw failure propagates to the run loop"
    );
    assert!(
        sampled.load(std::sync::atomic::Ordering::Relaxed) > before,
        "the failing draw ran inside the window the burst opened"
    );
    assert_eq!(
        crate::terminal::SYNCHRONIZED_WINDOW_BALANCE.load(std::sync::atomic::Ordering::Relaxed),
        before,
        "the window the burst opened, the failed draw still closed"
    );
    assert!(
        app.draw_frame(&mut terminal, None).is_err(),
        "the draw failure propagates without a burst"
    );
    assert_eq!(
        sampled.load(std::sync::atomic::Ordering::Relaxed),
        before,
        "no burst stood, so the failing draw ran between no window markers"
    );
    assert_eq!(
        crate::terminal::SYNCHRONIZED_WINDOW_BALANCE.load(std::sync::atomic::Ordering::Relaxed),
        before,
        "no burst stood, so the failure path opens no window"
    );
}

#[test]
fn tab_completes_a_command_name_from_its_prefix() {
    let mut app = TuiApp::new(dch_config::DchConfig::default());
    app.composer.input.set_text("/them".to_string());
    assert!(app.complete_command_line(false));
    assert!(
        app.composer.input.text() == "/theme" || app.composer.input.text() == "/themes",
        "a command prefix completes to a full command name, got {:?}",
        app.composer.input.text()
    );
}

#[test]
fn tab_offers_a_preset_whose_case_the_typing_missed() {
    // Preset names are exact keys — `/preset rust` is refused for a preset
    // named `Rust` — so completion is what lands the spelling: a fragment
    // equal to the name only by case is still offered, in the name's own
    // spelling, while the name typed exactly is dropped so a repeated Tab
    // offers the rest.
    let mut config = dch_config::DchConfig::default();
    config.permissions.presets.insert(
        "Rust".to_string(),
        dch_permissions::Preset { rules: Vec::new() },
    );
    let mut app = TuiApp::new(config);
    app.composer.input.set_text("/preset rust".to_string());
    assert!(app.complete_command_line(false));
    assert_eq!(
        app.composer.input.text(),
        "/preset Rust",
        "the differently-cased fragment lands the exact key"
    );
    app.composer.input.set_text("/preset ru".to_string());
    assert!(app.complete_command_line(false));
    assert_eq!(app.composer.input.text(), "/preset Rust");
    let mut config = dch_config::DchConfig::default();
    config.permissions.presets.insert(
        "Rust".to_string(),
        dch_permissions::Preset { rules: Vec::new() },
    );
    let mut app = TuiApp::new(config);
    app.composer.input.set_text("/preset Rust".to_string());
    let _ = app.complete_command_line(false);
    assert_eq!(
        app.composer.input.text(),
        "/preset Rust",
        "the name typed exactly is dropped from the pool: the line stands, nothing is offered"
    );
}

#[test]
fn tab_completes_a_preset_name_with_spaces_over_the_whole_argument() {
    // A preset may be named with spaces, and its name is the whole
    // argument: Tab on `/preset rust d` offers `rust dev` and the line
    // becomes `/preset rust dev` — the final-token rule would keep the
    // typed `rust` and produce a name the command refuses.
    let mut config = dch_config::DchConfig::default();
    config.permissions.presets.insert(
        "rust dev".to_string(),
        dch_permissions::Preset { rules: Vec::new() },
    );
    let mut app = TuiApp::new(config);
    app.composer.input.set_text("/preset rust d".to_string());
    assert!(app.complete_command_line(false));
    assert_eq!(
        app.composer.input.text(),
        "/preset rust dev",
        "the candidate replaces the whole argument"
    );
    // The keyed rule stands for `/setg`: the key stays in the composer and
    // only the value is completed.
    let mut app = TuiApp::new(dch_config::DchConfig::default());
    app.composer.input.set_text("/setg theme no".to_string());
    assert!(app.complete_command_line(false));
    assert_eq!(
        app.composer.input.text(),
        "/setg theme nord",
        "the key stays; the value completes"
    );
}

#[test]
fn tab_completes_past_a_multibyte_separator() {
    // A nonbreaking space separates the command word from its argument
    // as well as an ASCII one does. The prefix must keep the whole
    // separator: slicing at its first byte cut inside the character,
    // dropped the line back to a bare "/", and let the completion
    // replace the command word with the value it offered.
    let mut app = TuiApp::new(dch_config::DchConfig::default());
    app.composer.input.set_text("/theme\u{a0}dark".to_string());
    assert!(app.complete_command_line(false));
    assert_eq!(
        app.composer.input.text(),
        "/theme\u{a0}dark_plus",
        "the multibyte separator survives into the completed line"
    );
}

#[test]
fn a_step_past_a_stale_cycle_position_still_lands_on_a_row() {
    // A paste can replace the composer under a standing cycle with a
    // fragment whose filtered list is shorter than the position the
    // walk stood on. The step clamps the stale position into the
    // fresh list instead of computing an index that no longer exists
    // — the shape that consumed the key and left the composer
    // untouched.
    let mut app = TuiApp::new(dch_config::DchConfig::default());
    app.composer.input.set_text("/theme ".to_string());
    assert!(app.handle_key(KeyEvent::new(KeyCode::Up, KeyModifiers::NONE)));
    app.composer.input.set_text("/theme d".to_string());
    let (_, fresh, _) = app.fresh_completion("/theme d");
    let clamped_step = fresh
        .get(fresh.len().saturating_sub(2))
        .cloned()
        .unwrap_or_default();
    assert!(
        app.handle_key(KeyEvent::new(KeyCode::Up, KeyModifiers::NONE)),
        "the step lands even from a position the fresh list outgrew"
    );
    assert_eq!(
        app.composer.input.text(),
        format!("/theme {clamped_step}"),
        "the clamped position steps within the fresh list"
    );
}

#[test]
fn tab_cycles_the_suggestions_with_the_popup_standing() {
    let mut app = TuiApp::new(dch_config::DchConfig::default());
    app.composer.input.set_text("/theme ".to_string());
    let (_, candidates, _) = app.fresh_completion("/theme ");
    assert!(
        candidates.len() >= 2,
        "the probe stem offers at least two themes, got {candidates:?}"
    );
    let first = candidates.first().cloned().unwrap_or_default();
    let second = candidates.get(1).cloned().unwrap_or_default();
    let tab = KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE);
    assert!(app.handle_key(tab));
    assert_eq!(
        app.composer.input.text(),
        format!("/theme {first}"),
        "the first Tab applies the highlighted row — the composer names what the screen previews"
    );
    assert_eq!(
        app.theme.name,
        Theme::by_name(&first).map_or_default(|theme| theme.name),
        "the palette previews the row the first Tab applied"
    );
    assert!(
        app.completion_popup_live(),
        "the popup stands after the applied row"
    );
    assert!(app.handle_key(tab));
    assert_eq!(
        app.composer.input.text(),
        format!("/theme {second}"),
        "the second Tab steps to the second row — the same row a Down lands on"
    );
    // After applying, the popup stands — the cycle's frozen list
    // keeps the candidates visible so the next Tab (or the arrows)
    // continues cycling through them.
    assert!(
        app.completion_popup_live(),
        "the popup stands after an applied candidate — Tab cycles, it does not select"
    );
    // A third Tab steps onward to the third row.
    assert!(app.handle_key(tab));
    assert_eq!(
        app.composer.input.text(),
        format!("/theme {}", candidates.get(2).cloned().unwrap_or_default()),
        "the third Tab steps to the third row — cycling continues"
    );
}

#[test]
fn backtab_from_a_bare_stem_applies_the_last_row() {
    let mut app = TuiApp::new(dch_config::DchConfig::default());
    app.composer.input.set_text("/theme ".to_string());
    let (_, candidates, _) = app.fresh_completion("/theme ");
    assert!(candidates.len() >= 2, "themes offer more than one");
    let last = candidates.last().cloned().unwrap_or_default();
    assert!(app.handle_key(KeyEvent::new(KeyCode::BackTab, KeyModifiers::NONE)));
    assert_eq!(
        app.composer.input.text(),
        format!("/theme {last}"),
        "a reverse first press applies the last row, not a browse"
    );
    assert!(
        app.completion_popup_live(),
        "the popup stands after the applied row"
    );
}

#[test]
fn backtab_over_a_stale_cycle_applies_the_last_row() {
    // A cycle opened on a fragment freezes that fragment's short list.
    // Edited back to a stem it no longer holds, the cycle is stale,
    // not holding the line, and the first reverse press treats it as
    // no cycle at all — re-deriving from the stem and landing on the
    // last row — rather than stepping the frozen list's first entry.
    let mut app = TuiApp::new(dch_config::DchConfig::default());
    let (_, full, _) = app.fresh_completion("/theme ");
    assert!(full.len() >= 2, "themes offer more than one");
    let last = full.last().cloned().unwrap_or_default();
    let fragment = full
        .iter()
        .filter(|candidate| candidate.len() >= 2)
        .find_map(|candidate| {
            let stem = &candidate[..1];
            let (_, filtered, _) = app.fresh_completion(&format!("/theme {stem}"));
            (filtered.len() >= 2 && *filtered.first()? != *full.first()?)
                .then(|| (stem.to_string(), filtered))
        })
        .expect("a stem whose filtered list starts off the full list's first row");
    app.composer
        .input
        .set_text(format!("/theme {}", fragment.0));
    assert!(app.handle_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE)));
    let applied = fragment.1.first().cloned().unwrap_or_default();
    assert_eq!(
        app.composer.input.text(),
        format!("/theme {applied}"),
        "fixture premise: the forward press applied the frozen list's first row"
    );
    // A paste-shaped mutation — no key wrapper runs — widens the stem
    // past what the frozen list holds.
    app.composer.input.set_text("/theme ".to_string());
    assert!(app.handle_key(KeyEvent::new(KeyCode::BackTab, KeyModifiers::NONE)));
    assert_eq!(
        app.composer.input.text(),
        format!("/theme {last}"),
        "the stale cycle is treated as none: the first reverse press lands on the last row"
    );
}

#[test]
fn enter_over_a_stale_cycle_names_the_row_the_popup_highlights() {
    // The fragment-opened cycle again: its frozen list is shorter than
    // the one the popup now renders at the widened stem, so the two
    // disagree about what stands at the cycle's index. Enter must name
    // the row the screen highlights — the rendered list's — never the
    // frozen list's, or Tab and Enter would commit different themes at
    // one identical screen state.
    let mut app = TuiApp::new(dch_config::DchConfig::default());
    let (_, full, _) = app.fresh_completion("/theme ");
    let rendered_first = full.first().cloned().unwrap_or_default();
    let stem = full
        .iter()
        .filter(|candidate| candidate.len() >= 2)
        .find_map(|candidate| {
            let stem = &candidate[..1];
            let (_, filtered, _) = app.fresh_completion(&format!("/theme {stem}"));
            (filtered.len() >= 2 && *filtered.first()? != rendered_first).then(|| stem.to_string())
        })
        .expect("a stem whose filtered list starts off the rendered list's first row");
    app.composer.input.set_text(format!("/theme {stem}"));
    assert!(app.handle_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE)));
    assert!(
        app.browse.theme_before_browse.is_some(),
        "fixture premise: the Tab parked the browse and previewed a palette"
    );
    app.composer.input.set_text("/theme ".to_string());
    assert!(app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)));
    assert_eq!(
        app.theme.name,
        Theme::by_name(&rendered_first)
            .map_or(rendered_first.clone(), |theme| theme.name.to_string()),
        "Enter commits the row the popup highlights at the widened stem"
    );
    assert!(
        app.browse.theme_before_browse.is_none(),
        "the commit retired the browse"
    );
}

#[test]
fn a_paste_that_drifts_the_browse_retires_the_preview() {
    // Paste is the one composer-mutating entry point the key wrapper
    // never sees: a '/theme' browse the pasted text drifts away from
    // must retire on the paste itself, or the screen keeps the
    // previewed palette until some later key press spends the
    // restore.
    let mut app = TuiApp::new(dch_config::DchConfig::default());
    let original = app.theme.clone();
    app.composer.input.set_text("/theme ".to_string());
    assert!(app.handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE)));
    assert!(
        app.browse.theme_before_browse.is_some(),
        "fixture premise: the browse parked the session's own palette"
    );
    assert_ne!(
        app.theme.name, original.name,
        "fixture premise: the landed row previewed another palette"
    );
    assert!(app.handle_event(&crossterm::event::Event::Paste("x".to_string())));
    assert!(
        app.browse.theme_before_browse.is_none(),
        "the drifted browse retired on the paste itself"
    );
    assert_eq!(
        app.theme.name, original.name,
        "the session's own palette came back with the retirement"
    );
}

#[test]
fn the_cancel_arm_dies_with_the_run_it_was_armed_against() {
    // The queued-claim window: the driver ends one run and starts the
    // next with no yield between the two flag stores, so the running
    // flag is back up before any drain could read it down. The run's
    // end rides the graduation the drain processes regardless of the
    // flag, and the arm retires there — the next run's first Esc arms
    // afresh instead of firing a cancel one press old.
    let mut app = TuiApp::new(dch_config::DchConfig::default());
    let fired = std::rc::Rc::new(std::cell::Cell::new(0usize));
    let count = std::rc::Rc::clone(&fired);
    app.set_run_canceller(Box::new(move || count.set(count.get().saturating_add(1))));
    app.state
        .agent_running
        .store(true, std::sync::atomic::Ordering::SeqCst);
    assert!(app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)));
    assert!(
        app.exit.cancel_arm,
        "fixture premise: the first Esc armed the ladder"
    );
    // Run A ends and B starts back to back: the end rides the
    // graduation lane while the running flag never falls.
    app.state
        .graduations
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .push(crate::observer::Graduation::RunEnded {
            boundary: 0,
            duration_ms: 1,
            success: true,
        });
    app.drain_shared_state();
    assert!(
        !app.exit.cancel_arm,
        "the arm retired with the run whose end the drain processed"
    );
    assert_eq!(fired.get(), 0, "no cancel fired on the way out");
    assert!(app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)));
    assert_eq!(
        fired.get(),
        0,
        "the next run's first Esc arms, never fires a cancel one press old"
    );
    assert!(
        app.exit.cancel_arm,
        "it arms the ladder afresh against the run in flight"
    );
    assert!(app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)));
    assert_eq!(fired.get(), 1, "and the second press is the cancel");
}

#[test]
fn the_plan_posture_stands_across_a_run_s_end_and_a_clear() {
    // The posture is a view preference the claims leave standing: a
    // run's end and the claim it retires into touch the rows, never the
    // posture, and a /clear replaces the conversation without folding
    // the section — whatever the last run left is what the next run's
    // plan opens in.
    let mut subject = TuiApp::new(dch_config::DchConfig::default());
    subject.plan.plan_view = PlanView::Full;
    {
        let mut graduations = subject
            .state
            .graduations
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        graduations.push(crate::observer::Graduation::RunEnded {
            boundary: 0,
            duration_ms: 1,
            success: true,
        });
        graduations.push(crate::observer::Graduation::Sent {
            seq: 0,
            text: "the next run's prompt".to_string(),
            steered: false,
            session: None,
            boundary: 0,
        });
    }
    subject.drain_shared_state();
    assert_eq!(
        subject.plan.plan_view,
        PlanView::Full,
        "the run's end and the claim after it left the posture standing"
    );
    command_output(&mut subject, "/clear");
    assert_eq!(
        subject.plan.plan_view,
        PlanView::Full,
        "the clear replaced the conversation and left the posture"
    );
}

#[test]
fn the_first_prompt_row_fires_the_save_hook() {
    // A session exists once a prompt is submitted, so the row that
    // records the first one is a save point of its own: the drain fires
    // the hook the moment that row lands — at run start, not at the
    // turn's end — while a later prompt waits for its turn's end, as
    // before.
    let mut subject = TuiApp::new(dch_config::DchConfig::default());
    let fired = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let sink = std::sync::Arc::clone(&fired);
    subject.set_turn_end_hook(Box::new(move |_, _| {
        sink.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    }));
    for text in ["the first prompt", "the second prompt"] {
        subject
            .state
            .graduations
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(crate::observer::Graduation::Sent {
                seq: 0,
                text: text.to_string(),
                steered: false,
                session: None,
                boundary: 0,
            });
        subject.drain_shared_state();
    }
    assert_eq!(
        fired.load(std::sync::atomic::Ordering::SeqCst),
        1,
        "the first prompt row fired the hook once, at its landing"
    );
    assert_eq!(
        subject.conversation.len(),
        2,
        "and both rows stand in the conversation"
    );
    command_output(&mut subject, "/clear");
    assert_eq!(
        subject
            .state
            .overlay_generation
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
            .saturating_add(1),
        1,
        "the fixture: the driver counted the clear's adoption before claiming"
    );
    subject
        .state
        .graduations
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .push(crate::observer::Graduation::Sent {
            seq: 0,
            text: "after the clear".to_string(),
            steered: false,
            session: None,
            boundary: 1,
        });
    subject.drain_shared_state();
    assert_eq!(
        fired.load(std::sync::atomic::Ordering::SeqCst),
        2,
        "a cleared conversation's first prompt is a first prompt again"
    );
}

#[test]
fn a_restored_todo_block_seats_no_plan_when_the_funnel_is_switched_off() {
    // A session saved while `[runner] todos` was on can carry TodoWrite
    // blocks in its transcript; resumed under the switch off, the
    // historical block stays in the transcript but seats no plan — the
    // lane follows the switch, and a funnel that is off shows no plan
    // the model cannot touch.
    let tool_block = || ContentBlock::Tool {
        name: "TodoWrite".to_string(),
        call_id: "call_t".to_string(),
        input_preview: String::new(),
        output_preview: "# Task List\n\nSummary: 1 pending, 0 in progress, 0 \
             completed\n\u{25cb} [t5] the work\n"
            .to_string(),
        retained_input: r#"{"todos": [{"id": "t5", "subject": "the work", "status": "pending"}]}"#
            .to_string(),
        success: true,
        elapsed_secs: 0.1,
    };
    let message_with = |block: ContentBlock| TuiMessage::Assistant {
        blocks: vec![block],
        timestamp: chrono::Utc::now(),
        duration_ms: None,
    };

    let mut off = TuiApp::new({
        let mut config = dch_config::DchConfig::default();
        config.runner.todos = false;
        config
    });
    off.seed_messages(vec![message_with(tool_block())]);
    assert!(
        off.plan.latest_todos.is_empty(),
        "the funnel is off: no plan rows are seated"
    );
    let still_shown = off.conversation.iter().any(|message| {
        matches!(
            message,
            TuiMessage::Assistant {
                blocks,
                ..
            } if blocks.iter().any(|block| {
                matches!(block, ContentBlock::Tool { name, .. } if name == "TodoWrite")
            })
        )
    });
    assert!(
        still_shown,
        "the historical tool block stays in the transcript"
    );

    let mut on = TuiApp::new(dch_config::DchConfig::default());
    on.seed_messages(vec![message_with(tool_block())]);
    assert!(
        !on.plan.latest_todos.is_empty(),
        "the funnel is on: the restored rows seat"
    );
}

#[test]
fn the_exit_notice_says_whether_a_session_is_saved() {
    // A session exists once a prompt is submitted, and `/exit`'s notice
    // says which exit this is: a conversation that holds no prompt
    // leaves no session behind, and one that holds a prompt is saved on
    // the way out.
    let mut bare = TuiApp::new(dch_config::DchConfig::default());
    command_output(&mut bare, "/exit");
    assert_eq!(
        bare.notice_text().as_deref(),
        Some("exiting — no prompt was sent; sessions already in the store stand as saved"),
        "a conversation no prompt opened names the store's standing sessions"
    );
    let mut prompted = TuiApp::new(dch_config::DchConfig::default());
    prompted
        .state
        .graduations
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .push(crate::observer::Graduation::Sent {
            seq: 0,
            text: "the one prompt".to_string(),
            steered: false,
            session: None,
            boundary: 0,
        });
    prompted.drain_shared_state();
    command_output(&mut prompted, "/exit");
    assert_eq!(
        prompted.notice_text().as_deref(),
        Some("exiting — the session is saved"),
        "a conversation that holds a prompt is saved on the way out"
    );
}

#[test]
fn a_click_in_the_section_s_margins_flips_the_queue_posture() {
    // The section records its full seat — the inset pane it paints and
    // the margins beside it — and the click answers against that seat:
    // a press on a margin column toggles the fold the same way a press
    // on a painted row does, while a press outside the seat is not the
    // section's.
    let mut subject = TuiApp::new(dch_config::DchConfig::default());
    subject.push_queued("waiting one".to_string());
    subject.push_queued("waiting two".to_string());
    let mut terminal = ratatui::Terminal::new(ratatui::backend::TestBackend::new(80, 24)).unwrap();
    terminal.draw(|frame| subject.render(frame)).unwrap();
    let rect = subject.queue.queue_section_rect;
    assert!(rect.height > 0, "the section rendered: {rect:?}");
    let before = subject.queue.queue_posture;
    assert!(
        subject.toggle_queue_section_at(rect.x, rect.y.saturating_add(1)),
        "a press on the seat's left margin is the section's"
    );
    assert_ne!(
        subject.queue.queue_posture, before,
        "and it flips the posture"
    );
    assert!(
        !subject.toggle_queue_section_at(rect.right(), rect.y),
        "a press past the seat's right edge is not the section's"
    );
}

#[test]
fn any_mouse_press_stands_the_quit_chord_down() {
    // The chord must never fire from stale intent: a right-button
    // press between the presses disarms it the same way a left press
    // or a key does.
    let mut app = TuiApp::new(dch_config::DchConfig::default());
    app.quit.arm();
    app.handle_mouse(crossterm::event::MouseEvent {
        kind: crossterm::event::MouseEventKind::Down(crossterm::event::MouseButton::Right),
        column: 1,
        row: 1,
        modifiers: KeyModifiers::NONE,
    });
    assert!(!app.quit.armed, "the right press spent the arm");
}

#[test]
fn a_render_invalidation_resets_the_frozen_stream_whole() {
    // The freeze's cached half: rows frozen under the palette that
    // stood when they settled. A render invalidation drops the frozen
    // prefix with the bake — or the cached half would keep serving
    // the old colors until the stream's next delta or its graduation.
    let mut app = TuiApp::new(dch_config::DchConfig::default());
    *app.state
        .streaming_text
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) =
        "settled block one\n\nlive tail".to_string();
    let mut terminal = ratatui::Terminal::new(ratatui::backend::TestBackend::new(80, 24)).unwrap();
    terminal.draw(|frame| app.render(frame)).unwrap();
    assert!(
        app.freeze.frozen_upto > 0,
        "fixture premise: a block settled into the freeze"
    );
    app.invalidate_conversation_renders(BakeCause::Fold);
    assert!(
        app.freeze.frozen_lines.is_empty() && app.freeze.frozen_upto == 0,
        "the invalidation drops the frozen prefix with the bake"
    );
}

#[test]
fn enter_over_a_bare_theme_browse_names_the_highlighted_row() {
    // The browse's commit path: Enter over a bare '/theme ' stem —
    // the popup standing, a row highlighted by the walk — names that
    // row in the composer and submits it, so the session lands on
    // the browsed choice rather than whatever the draft spelled.
    let mut app = TuiApp::new(dch_config::DchConfig::default());
    let original = app.theme.clone();
    app.composer.input.set_text("/theme ".to_string());
    let (_, candidates, _) = app.fresh_completion("/theme ");
    let second = candidates.get(1).cloned().unwrap_or_default();
    assert!(
        app.handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE)),
        "the walk applies and previews the landed row"
    );
    assert_ne!(
        app.theme.name, original.name,
        "fixture premise: the walk previewed another palette"
    );
    // Back to the bare stem the Enter arm reads, browse still standing.
    app.composer.input.set_text("/theme ".to_string());
    assert!(app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)));
    assert_eq!(
        app.theme.name,
        Theme::by_name(&second).map_or(second.clone(), |theme| theme.name.to_string()),
        "the highlighted row's palette is the one the session committed"
    );
    assert!(
        app.browse.theme_before_browse.is_none(),
        "the commit retired the browse"
    );
}

#[test]
fn a_stood_down_strip_erases_the_row_it_last_painted() {
    // The strip's exit discipline, read on the buffer that still holds
    // the bar: a frame the strip does not paint must render its row
    // blank rather than skip it, because the terminal contract asks
    // every frame to render whole. The running strip paints its bar
    // into a frame taken straight from the terminal's current buffer,
    // the strip stands down, and the same buffer — no swap, no diff —
    // must come back blank; a terminal draw could not tell the clear
    // from the diff that rewrites every changed cell anyway.
    let app = TuiApp::new(dch_config::DchConfig {
        display: dch_config::DisplayConfig {
            strip_style: StripStyle::Glow,
            ..dch_config::DisplayConfig::default()
        },
        ..dch_config::DchConfig::default()
    });
    let mut terminal =
        ratatui::Terminal::new(ratatui::backend::TestBackend::new(80, 1)).expect("terminal");
    let area = ratatui::layout::Rect::new(0, 0, 80, 1);
    app.state
        .agent_running
        .store(true, std::sync::atomic::Ordering::SeqCst);
    assert!(
        app.render_pulse_strip(&mut terminal.get_frame(), area),
        "fixture premise: the running strip claimed the row"
    );
    let bar_cells = |frame: &mut ratatui::Frame<'_>| {
        (0..80u16)
            .filter(|column| {
                frame
                    .buffer_mut()
                    .cell(ratatui::layout::Position::new(*column, 0))
                    .is_some_and(|cell| cell.symbol() == "\u{2500}")
            })
            .count()
    };
    assert!(
        bar_cells(&mut terminal.get_frame()) >= 40,
        "fixture premise: the bar stands in the buffer"
    );
    app.state
        .agent_running
        .store(false, std::sync::atomic::Ordering::SeqCst);
    assert!(
        !app.render_pulse_strip(&mut terminal.get_frame(), area),
        "the idle strip stands the row down"
    );
    let mut frame = terminal.get_frame();
    let cleared = (0..80u16).all(|column| {
        frame
            .buffer_mut()
            .cell(ratatui::layout::Position::new(column, 0))
            .is_some_and(|cell| cell.symbol() == " " && cell.fg == ratatui::style::Color::Reset)
    });
    assert!(
        cleared,
        "the stood-down strip erased the bar its last painted frame left"
    );
}

#[test]
fn arrows_walk_the_suggestion_popup_and_preview_the_landed_row() {
    let mut app = TuiApp::new(dch_config::DchConfig::default());
    app.composer.input.set_text("/theme ".to_string());
    let (_, candidates, _) = app.fresh_completion("/theme ");
    assert!(
        candidates.len() >= 2,
        "the probe stem offers at least two themes, got {candidates:?}"
    );
    let second = candidates.get(1).cloned().unwrap_or_default();
    assert!(
        app.handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE)),
        "Down with the popup standing is the popup's"
    );
    assert_eq!(
        app.composer.input.text(),
        format!("/theme {second}"),
        "the composer takes the landed row — selection, preview, and text agree"
    );
    assert_eq!(
        app.theme.name,
        Theme::by_name(&second).map_or_default(|theme| theme.name),
        "the palette previews the landed row"
    );
    assert!(
        app.completion_popup_live(),
        "the popup stands while the arrows browse"
    );
}

#[test]
fn tab_on_a_fully_typed_command_applies_the_first_argument() {
    let mut app = TuiApp::new(dch_config::DchConfig::default());
    app.composer.input.set_text("/theme".to_string());
    let (_, candidates, _) = app.fresh_completion("/theme ");
    let first = candidates.first().cloned().unwrap_or_default();
    assert!(app.handle_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE)));
    assert_eq!(
        app.composer.input.text(),
        format!("/theme {first}"),
        "Tab on a fully typed command lands on the first value — space added, row applied"
    );
    assert!(
        app.completion_popup_live(),
        "the popup stands with the argument candidates"
    );
    assert_eq!(
        app.theme.name,
        Theme::by_name(&first).map_or_default(|theme| theme.name),
        "the palette previews the row the composer names"
    );
}

#[test]
fn a_committed_switch_after_browsing_keeps_the_choice() {
    let mut app = TuiApp::new(dch_config::DchConfig::default());
    app.composer.input.set_text("/theme ".to_string());
    assert!(app.handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE)));
    // Type the rest of a theme name — the browse narrows, not ends.
    for glyph in "nord".chars() {
        assert!(app.handle_key(KeyEvent::new(KeyCode::Char(glyph), KeyModifiers::NONE)));
    }
    // The text still names a theme; the browse hasn't ended.
    assert_eq!(
        app.composer.input.text(),
        "/theme nord",
        "the typed name stands"
    );
    // Enter commits — the choice keeps, no restore.
    assert!(app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)));
    assert_eq!(
        app.theme.name, "Nord",
        "the committed switch stands — the browse's restore does not undo it"
    );
}

#[test]
fn arrows_preview_and_tab_applies_from_the_arrows_row() {
    let mut app = TuiApp::new(dch_config::DchConfig::default());
    app.composer.input.set_text("/theme ".to_string());
    let (_, candidates, _) = app.fresh_completion("/theme ");
    assert!(
        candidates.len() >= 3,
        "the themes offer at least three rows, got {candidates:?}"
    );
    let third = candidates.get(2).cloned().unwrap_or_default();
    // Two arrow presses walk to the third row; the palette and the
    // composer both follow.
    assert!(app.handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE)));
    assert!(app.handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE)));
    assert_eq!(
        app.composer.input.text(),
        format!("/theme {third}"),
        "the composer names the arrow-landed row — Enter submits the choice on screen"
    );
    assert_eq!(
        app.theme.name,
        Theme::by_name(&third).map_or_default(|theme| theme.name),
        "the preview follows the arrow-landed row"
    );
    // Tab continues from the arrow's position — the shared cycle —
    // and applies the next row into the composer.
    assert!(app.complete_command_line(false));
    assert_eq!(
        app.composer.input.text(),
        format!("/theme {}", candidates.get(3).cloned().unwrap_or_default()),
        "Tab continues from the row the arrows landed on — one position, two keys"
    );
}

#[test]
fn the_popup_arrows_wrap_at_both_ends() {
    let mut app = TuiApp::new(dch_config::DchConfig::default());
    app.composer.input.set_text("/theme ".to_string());
    let (_, candidates, _) = app.fresh_completion("/theme ");
    let up = KeyEvent::new(KeyCode::Up, KeyModifiers::NONE);
    let down = KeyEvent::new(KeyCode::Down, KeyModifiers::NONE);
    let last = candidates.last().cloned().unwrap_or_default();
    let first = candidates.first().cloned().unwrap_or_default();
    assert!(app.handle_key(up));
    assert_eq!(
        app.theme.name,
        Theme::by_name(&last).map_or_default(|theme| theme.name),
        "Up from the fresh highlight wraps to the last row"
    );
    assert_eq!(
        app.composer.input.text(),
        format!("/theme {last}"),
        "the composer takes the wrapped row"
    );
    assert!(app.handle_key(up));
    assert!(app.handle_key(down));
    assert_eq!(
        app.theme.name,
        Theme::by_name(&last).map_or_default(|theme| theme.name),
        "Up then Down returns to the last row (Up wrapped, Down stepped back)"
    );
    assert!(
        app.completion_popup_live(),
        "the popup stands through the walk"
    );
    let _ = first;
}

#[test]
fn tab_continues_from_the_row_the_arrows_landed_on() {
    let mut app = TuiApp::new(dch_config::DchConfig::default());
    app.composer.input.set_text("/theme ".to_string());
    let (_, candidates, _) = app.fresh_completion("/theme ");
    assert!(
        candidates.len() >= 3,
        "the themes offer at least three rows, got {candidates:?}"
    );
    let second = candidates.get(1).cloned().unwrap_or_default();
    let third = candidates.get(2).cloned().unwrap_or_default();
    assert!(app.handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE)));
    assert_eq!(
        app.theme.name,
        Theme::by_name(&second).map_or_default(|theme| theme.name),
        "the arrow lands on the second row — the preview proves the position"
    );
    assert!(app.complete_command_line(false));
    assert_eq!(
        app.composer.input.text(),
        format!("/theme {third}"),
        "Tab continues from the arrow-landed row, applying the third"
    );
}

#[test]
fn an_edit_after_stepping_keeps_the_cycles_position() {
    let mut app = TuiApp::new(dch_config::DchConfig::default());
    app.composer.input.set_text("/theme ".to_string());
    assert!(app.handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE)));
    // Type after the browse: the text narrows, the position persists.
    app.composer.input.set_text("/theme d".to_string());
    assert!(
        app.completion_popup_live(),
        "the popup re-arms for the edited draft"
    );
    let (_, candidates, _) = app.fresh_completion("/theme d");
    // The cycle was at index 1 (from the first arrow); the next
    // arrow continues from there, stepping to index 2 of the
    // fresh "d"-filtered list.
    let third = candidates.get(2).cloned().unwrap_or_default();
    assert!(app.handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE)));
    assert_eq!(
        app.theme.name,
        Theme::by_name(&third).map_or_default(|theme| theme.name),
        "the step continues from the cycle's position in the fresh list"
    );
}

#[test]
fn a_value_row_in_the_popup_stands_alone() {
    let mut subject = TuiApp::new(dch_config::DchConfig::default());
    subject.composer.input.set_text("/theme ".to_string());
    let rows = screen_rows(&mut subject);
    let (_, candidates, _) = subject.fresh_completion("/theme ");
    let value = candidates.first().cloned().unwrap_or_default();
    let row = rows
        .iter()
        .find(|row| row.trim_start().starts_with(&value))
        .unwrap_or_else(|| panic!("the popup lists {value}, rows: {rows:?}"));
    let summary = commands::summary_for("theme").unwrap_or_default();
    assert!(
        !row.contains(summary),
        "a theme row is the value alone, not the /theme summary, got {row:?}"
    );
}

#[test]
fn a_wrong_shape_known_command_points_at_the_usage() {
    // /model with no name is a usage mistake, not an unknown
    // command: the notice carries the shape the registry spells,
    // never the command-list pointer a name nothing carries earns.
    let mut app = TuiApp::new(dch_config::DchConfig::default());
    app.handle_command(commands::parse("/model"));
    let (notice, _) = app.transient_notice.as_ref().expect("a notice stands");
    assert!(
        notice.contains("/model <name>"),
        "the notice names the shape: {notice}"
    );
    assert!(
        !notice.contains("unknown command"),
        "a registered command is never called unknown: {notice}"
    );
}

#[test]
fn fit_picker_title_pads_and_truncates_by_display_cells() {
    // The picker's title column is a cell budget: a wide-script
    // title pads to the same column edge an ASCII one does, and
    // an over-long one keeps a head that fits the budget with the
    // ellipsis inside it. A character count would let a wide
    // title push the model column sideways.
    let padded = fit_picker_title(Some("端末のセッション"));
    assert_eq!(
        str_width(&padded),
        24,
        "a wide-script title pads to the column's cell width: {padded:?}"
    );
    let over_long = "題".repeat(40);
    let capped = fit_picker_title(Some(&over_long));
    assert!(
        str_width(&capped) <= 24,
        "the cap is a cell budget, never a character count: {capped:?}"
    );
    assert!(
        capped.contains('…'),
        "the cap keeps its head visible: {capped:?}"
    );
    assert!(
        str_width(&capped) == 24,
        "a truncated title pads to the same column edge as a short one: {capped:?} is {} cells",
        str_width(&capped)
    );
    let joined = format!(
        "前\u{2714}\u{fe0f}\u{1f468}\u{200d}\u{1f469}{}",
        "題".repeat(30)
    );
    let policy_capped = fit_picker_title(Some(&joined));
    assert!(
        str_width(&policy_capped) <= 24,
        "a joiner cluster spends what it paints: {policy_capped:?}"
    );
    assert!(
        !policy_capped.contains('\u{fe0f}') && !policy_capped.contains('\u{200d}'),
        "the title carries the display policy before either measure: {policy_capped:?}"
    );
    assert_eq!(
        str_width(&fit_picker_title(None)),
        24,
        "the untitled dash pads to the same column edge"
    );
}

#[test]
fn a_settled_expansion_folds_rebake_off_the_baked_rows() {
    // The same retirement from the frame's head: a tool starting to
    // run folds the plan block, and the rows baked in its expanded
    // shape go with the flag rather than outliving it.
    let mut subject = app();
    let receipt = [
        "Changed: src/lib.rs (modified)",
        "│ 1 line removed, 1 added",
        "@@ -1,2 +1,2 @@",
        "  fn main() {",
        "-     old();",
        "+     new();",
        "  }",
    ]
    .join("\n");
    subject.retain_tool_detail("call_todo", "{\"k\":1}", &receipt);
    subject.push_message(TuiMessage::Assistant {
        blocks: vec![ContentBlock::Tool {
            name: "TodoWrite".to_string(),
            call_id: "call_todo".to_string(),
            input_preview: "src/lib.rs".to_string(),
            output_preview: String::new(),
            retained_input: String::new(),
            success: true,
            elapsed_secs: 0.1,
        }],
        timestamp: chrono::Utc::now(),
        duration_ms: None,
    });
    subject.push_message(TuiMessage::User {
        text: "after the block".to_string(),
        timestamp: chrono::Utc::now(),
        steered: false,
        unsent: false,
    });
    subject
        .expansion
        .expanded_tools
        .insert("call_todo".to_string());
    subject.expansion.auto_expanded_todo = Some("call_todo".to_string());
    let mut terminal =
        ratatui::Terminal::new(ratatui::backend::TestBackend::new(120, 24)).expect("terminal");
    terminal
        .draw(|frame| subject.render(frame))
        .expect("first draw");
    let expanded = buffer_text(terminal.backend().buffer());
    assert!(
        expanded.contains("old();"),
        "the armed block draws its expanded detail: {expanded}"
    );
    subject
        .active_tools()
        .lock()
        .expect("the tools lock")
        .push(ActiveTool {
            call_id: "call_next".to_string(),
            name: "Bash".to_string(),
            input_summary: String::new(),
            start: Instant::now(),
        });
    subject.settle_todo_expansion();
    assert!(
        !subject.expansion.expanded_tools.contains("call_todo"),
        "the tool starting to run folds it"
    );
    terminal
        .draw(|frame| subject.render(frame))
        .expect("redraw");
    let collapsed = buffer_text(terminal.backend().buffer());
    assert!(
        !collapsed.contains("old();"),
        "the fold rebakes — the baked detail rows do not outlive the \
             flag they rode: {collapsed}"
    );
    assert!(
        collapsed.contains("src/lib.rs"),
        "the block's own summary row stands: {collapsed}"
    );
}

#[test]
fn the_flipped_highlight_covers_exactly_the_swept_cells() {
    // reverse_selection walks the same projection the copy walks:
    // the reversed ink spans exactly the swept columns — four
    // cells for a four-cell sweep — whatever the raw bytes
    // underneath measure.
    let mut lines = vec![Line::from("done \u{2714}\u{fe0f} shipped")];
    reverse_selection(
        &mut lines,
        0,
        &CellSelection {
            anchor: CellPos { line: 0, col: 5 },
            head: CellPos { line: 0, col: 8 },
        },
    );
    let line = lines.first().expect("the fixture line survives the flip");
    let flipped: Vec<&ratatui::text::Span<'_>> = line
        .spans
        .iter()
        .filter(|span| {
            span.style
                .add_modifier
                .contains(ratatui::style::Modifier::REVERSED)
        })
        .collect();
    let ink: String = flipped
        .iter()
        .map(|span| span.content.to_string())
        .collect();
    assert_eq!(ink, "\u{2714}\u{fe0f} sh");
    let cells: usize = flipped
        .iter()
        .map(|span| display_width(span.content.as_ref()))
        .sum();
    assert_eq!(
        cells, 4,
        "the flipped ink paints the four swept cells and no more"
    );
}

#[test]
fn the_identity_row_picker_and_completion_paint_the_stripped_projection() {
    // Three surfaces on one welcome draw: the composer
    // identity row (a free-form config model rides it), the
    // session picker's model column, and the completion popup's
    // candidate values. All paint the projection; the picker's
    // wide columns also pad by cells, so a CJK workdir stops its
    // pad at its own painted width and the row's trailing
    // columns stay on their grid.
    let family = "\u{1f468}\u{200d}\u{1f469}\u{200d}\u{1f467}";
    let mut config = dch_config::DchConfig::default();
    config.api.model = family.to_string();
    let mut subject = TuiApp::new(config);
    // A standing frame, not the welcome: the splash box bounds
    // the popup at the art's width there, and the honest row
    // clips at that bound whatever the pad discipline — here the
    // composer spans the pane and the row fits whole.
    subject.push_message(TuiMessage::Assistant {
        blocks: vec![ContentBlock::Text {
            text: "hello".to_string(),
        }],
        timestamp: chrono::Utc::now(),
        duration_ms: Some(10),
    });
    subject.apply_session_update(SessionUpdate::SessionCatalog {
        rows: vec![SessionPick {
            id: "11111111-1111-1111-1111-111111111111".to_string(),
            model: family.to_string(),
            saved_at: chrono::Utc::now(),
            prompts: 3,
            title: None,
            workdir: Some(format!("/x/{}", "长".repeat(10))),
        }],
    });
    subject.completion.completion = Some(CompletionCycle {
        prefix: "/model ".to_string(),
        candidates: vec![family.to_string()],
        index: 0,
        bare: true,
        window_start: 0,
    });
    // A 120-column pane: the picker's widest honest row (24-cell
    // title, 20-cell dir, 12-cell model) fits whole; at 80 the
    // row clips at the pane regardless of the pad discipline.
    let mut terminal = ratatui::Terminal::new(ratatui::backend::TestBackend::new(120, 24)).unwrap();
    terminal.draw(|frame| subject.render(frame)).unwrap();
    for cell in terminal.backend().buffer().content.clone() {
        let symbol = cell.symbol();
        let carries_input = symbol.chars().any(|ch| {
            matches!(
                ch,
                '\u{fe0f}' | '\u{fe0e}'
                    | '\u{200d}'
                    | '\u{20e3}'
                    | '\u{1f3fb}'..='\u{1f3ff}'
                    | '\u{e0020}'..='\u{e007f}'
            )
        });
        assert!(
            !carries_input,
            "the composition input {symbol:?} reached the identity, picker, or completion rows"
        );
    }
    let screen = buffer_text(terminal.backend().buffer());
    assert!(
        screen.contains('\u{1f468}'),
        "the family's members paint stripped, not vanished: {screen:?}"
    );
    assert!(
        screen.contains("3p"),
        "the picker's trailing columns stay on the grid: {screen:?}"
    );
}

#[test]
fn a_seam_cluster_keeps_its_columns_before_and_during_selection() {
    // The frame paints in one order — the flip on the raw clone,
    // then the display strip (paint/conversation.rs) — and a
    // cluster split across spans must sit on the same cells in
    // both states. The screen column here is measured the way the
    // buffer advances: per-span widths of the stripped contents.
    // A strip that projected each span alone kept a span-opening
    // modifier as its own two cells until a selection covering
    // the cluster flipped it into one span — and only then
    // stripped it — so the text after the seam jumped two columns
    // the moment the selection landed, and the unselected row
    // never matched the cells the selection math budgeted.
    fn strip(lines: &mut Vec<Line<'_>>) {
        super::paint::conversation::for_display_lines(lines);
    }
    fn screen_column(lines: &[Line<'_>], needle: char) -> usize {
        let line = lines.first().expect("the fixture line survives the strip");
        let mut column: usize = 0;
        for span in &line.spans {
            let content = span.content.as_ref();
            if let Some(at) = content.find(needle) {
                let prefix = content.get(..at).expect("find lands on a boundary");
                return column.saturating_add(str_width(prefix));
            }
            column = column.saturating_add(str_width(content));
        }
        panic!("the needle never paints");
    }
    fn screen_width(lines: &[Line<'_>]) -> usize {
        lines
            .first()
            .expect("the fixture line survives the strip")
            .spans
            .iter()
            .map(|span| str_width(span.content.as_ref()))
            .sum()
    }
    let seam = || {
        vec![Line::from(vec![
            Span::raw("a\u{1f44d}"),
            Span::raw("\u{1f3fd} b"),
        ])]
    };

    let mut before = seam();
    strip(&mut before);
    let mut during = seam();
    reverse_selection(
        &mut during,
        0,
        &CellSelection {
            anchor: CellPos { line: 0, col: 0 },
            head: CellPos { line: 0, col: 3 },
        },
    );
    strip(&mut during);

    assert_eq!(
        screen_column(&before, 'b'),
        screen_column(&during, 'b'),
        "covering the seam cluster moved the text after it"
    );
    assert_eq!(
        screen_column(&before, 'b'),
        4,
        "the row paints the flattened cells: a, the emoji, the space, then b"
    );
    assert_eq!(
        screen_width(&before),
        display_width("a\u{1f44d}\u{1f3fd} b"),
        "the unselected row paints the width the selection math budgets"
    );
    assert_eq!(
        screen_width(&during),
        display_width("a\u{1f44d}\u{1f3fd} b"),
        "the selected row paints the width the selection math budgets"
    );
}

#[test]
fn the_keyboard_wraps_at_the_painted_line_not_the_raw_spans() {
    // line_width feeds Left/Right their wrap boundary and Down its
    // floor, so its measure must be the same flattened projection
    // the flip, the copy, and the screen's strip walk — a per-span
    // sum counts a span-opening modifier as its own two cells and
    // walks the keyboard two cells past everything the selection
    // can cover.
    let mut subject = TuiApp::new(dch_config::DchConfig::default());
    subject.bake.conversation_cache = vec![Line::from(vec![
        Span::raw("a\u{1f44d}"),
        Span::raw("\u{1f3fd} b"),
    ])];
    assert_eq!(
        subject.line_width(0),
        Some(5),
        "the wrap boundary is the flattened five cells: a, the cluster, a space, b"
    );
}

#[test]
fn an_evicted_expansion_rebakes_off_the_baked_rows() {
    // Past the cap the oldest call's expansion retires with its
    // detail, and the rows it baked in the expanded shape must
    // not outlive the flag that backed them: the retirement
    // rebakes, so the next draw renders the block collapsed —
    // mid-conversation, where the tail re-render cannot reach it.
    let mut subject = app();
    let receipt = [
        "Changed: src/lib.rs (modified)",
        "│ 1 line removed, 1 added",
        "@@ -1,2 +1,2 @@",
        "  fn main() {",
        "-     old();",
        "+     new();",
        "  }",
    ]
    .join("\n");
    subject.retain_tool_detail("call_old", "{\"k\":1}", &receipt);
    subject
        .expansion
        .expanded_tools
        .insert("call_old".to_string());
    subject.push_message(TuiMessage::Assistant {
        blocks: vec![ContentBlock::Tool {
            name: "Edit".to_string(),
            call_id: "call_old".to_string(),
            input_preview: "src/lib.rs".to_string(),
            output_preview: String::new(),
            retained_input: String::new(),
            success: true,
            elapsed_secs: 0.1,
        }],
        timestamp: chrono::Utc::now(),
        duration_ms: None,
    });
    subject.push_message(TuiMessage::User {
        text: "after the block".to_string(),
        timestamp: chrono::Utc::now(),
        steered: false,
        unsent: false,
    });
    let mut terminal =
        ratatui::Terminal::new(ratatui::backend::TestBackend::new(120, 24)).expect("terminal");
    terminal.draw(|frame| subject.render(frame)).expect("draw");
    let expanded = buffer_text(terminal.backend().buffer());
    assert!(
        expanded.contains("old();"),
        "the expanded block draws its diff while the flag stands: {expanded}"
    );
    // TOOL_DETAIL_CAP later graduations retire the oldest call.
    for index in 0..TOOL_DETAIL_CAP {
        subject.retain_tool_detail(&format!("call_{index}"), "{\"k\":1}", "plain output");
    }
    assert!(
        !subject.expansion.expanded_tools.contains("call_old"),
        "the cap retired the oldest call's toggle state"
    );
    terminal
        .draw(|frame| subject.render(frame))
        .expect("redraw");
    let collapsed = buffer_text(terminal.backend().buffer());
    assert!(
        !collapsed.contains("old();"),
        "the retirement rebakes — the baked diff rows do not outlive \
             the flag they rode: {collapsed}"
    );
    assert!(
        collapsed.contains("src/lib.rs"),
        "the block's own summary row stands: {collapsed}"
    );
}

#[test]
fn copy_verdict_wording_covers_all_three_states() {
    assert_eq!(
        copy_verdict_notice(CopyVerdict {
            attempt: 1,
            escape_written: false,
            verified: true,
        }),
        "selection copied",
        "a verified transport earns the plain claim"
    );
    assert_eq!(
        copy_verdict_notice(CopyVerdict {
            attempt: 1,
            escape_written: true,
            verified: false,
        }),
        "",
        "an escape nothing confirmed posts no row at all"
    );
    assert_eq!(
        copy_verdict_notice(CopyVerdict {
            attempt: 1,
            escape_written: false,
            verified: false,
        }),
        "copy failed — set display.copy_command",
        "nothing at all names the escape hatch"
    );
}

#[test]
fn the_copy_answer_wording_matches_the_verdict_vocabulary() {
    assert_eq!(
        copy_answer_notice(CopyAnswer::Verified),
        "selection copied",
        "verified delivery earns the plain claim"
    );
    assert_eq!(
        copy_answer_notice(CopyAnswer::Unconfirmed),
        "",
        "a pending delivery posts nothing — the verdict is the only wording"
    );
    assert_eq!(
        copy_answer_notice(CopyAnswer::Failed),
        "copy failed — set display.copy_command",
        "nothing at all names the escape hatch"
    );
}

#[test]
fn copy_command_hands_the_last_answer_to_the_copier() {
    // The copy leg's real path: an injected copier records exactly what it
    // was handed, standing in for the clipboard so the test never shells
    // out. A turn carrying prose plus tool chrome must yield just the prose.
    use std::sync::atomic::AtomicU64;
    let mut app = TuiApp::new(dch_config::DchConfig::default());
    let now = chrono::Utc::now();
    app.push_message(TuiMessage::User {
        text: "explain it".to_string(),
        timestamp: now,
        steered: false,
        unsent: false,
    });
    app.push_message(TuiMessage::Assistant {
        blocks: vec![
            ContentBlock::Text {
                text: "the answer".to_string(),
            },
            ContentBlock::Tool {
                name: "Read".to_string(),
                call_id: "c1".to_string(),
                input_preview: "a.rs".to_string(),
                success: true,
                elapsed_secs: 0.1,
                output_preview: "…".to_string(),
                retained_input: String::new(),
            },
        ],
        timestamp: now,
        duration_ms: Some(0),
    });
    let captured: Arc<std::sync::Mutex<Option<String>>> = Arc::new(std::sync::Mutex::new(None));
    let calls = Arc::new(AtomicU64::new(0));
    let sink = Arc::clone(&captured);
    let counted = Arc::clone(&calls);
    app.set_selection_copier(Box::new(move |_attempt, text| {
        *sink
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(text.to_string());
        counted.fetch_add(1, Ordering::SeqCst);
        CopyAnswer::Verified
    }));

    let out = command_output(&mut app, "/copy");

    assert_eq!(
        captured
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_deref(),
        Some("the answer"),
        "the copier receives the answer text, tool chrome excluded"
    );
    assert_eq!(
        calls.load(Ordering::SeqCst),
        1,
        "exactly one copy attempted"
    );
    assert!(
        !out.contains("no answer"),
        "an answer was present, got {out:?}"
    );
}

#[test]
fn the_popup_spans_the_composer_s_width() {
    let area = Rect {
        x: 2,
        y: 10,
        width: 40,
        height: 3,
    };
    let popup = popup_rect(area, 4, true);
    assert_eq!(popup.width, 40, "the popup is as wide as the composer");
    assert_eq!(popup.x, 2, "it shares the composer's left edge");
    assert_eq!(popup.y, 6, "it floats immediately above the composer");
    assert_eq!(popup.height, 4, "it is as tall as its content needs");
}

#[test]
fn context_bar_fill_rounds_usage_into_cells() {
    assert_eq!(context_bar_fill(0, 200_000, 10), 0);
    assert_eq!(context_bar_fill(100_000, 200_000, 10), 5);
    assert_eq!(context_bar_fill(20_000, 200_000, 10), 1);
    assert_eq!(context_bar_fill(200_000, 200_000, 10), 10);
    assert_eq!(
        context_bar_fill(300_000, 200_000, 10),
        10,
        "usage past the window clamps at full"
    );
    assert_eq!(
        context_bar_fill(100_000, 0, 10),
        0,
        "an unknown window draws the bar empty"
    );
}

#[test]
fn the_status_bar_reads_the_live_window() {
    let mut app = app();
    // The footer belongs to a conversation with turns — the
    // welcome paints none — so the bar rides a landed prompt.
    app.push_message(TuiMessage::User {
        text: "hello".to_string(),
        timestamp: chrono::Utc::now(),
        steered: false,
        unsent: false,
    });
    app.config.api.context_window = Some(200_000);
    app.state
        .context_window
        .store(100_000, std::sync::atomic::Ordering::SeqCst);
    app.state
        .tokens
        .lock()
        .expect("the tokens lock")
        .context_tokens = 50_000;
    let mut terminal =
        ratatui::Terminal::new(ratatui::backend::TestBackend::new(80, 24)).expect("terminal");
    terminal.draw(|frame| app.render(frame)).expect("draw");
    let thumb = app.theme.ui.scrollbar_thumb;
    let buffer = terminal.backend().buffer();
    let mut thumb_cells = 0usize;
    for y in 0..24u16 {
        for x in 0..80u16 {
            if buffer[(x, y)].style().bg == Some(thumb) {
                thumb_cells += 1;
            }
        }
    }
    let expected = context_bar_fill(50_000, 100_000, CONTEXT_BAR_CELLS);
    assert_eq!(
        thumb_cells, expected,
        "the bar divides by the live window, not the config field"
    );
}

#[test]
fn context_bar_readout_rounds_from_the_true_ratio() {
    assert_eq!(
        context_bar_readout(55_000, 100_000),
        Some(("55%".to_string(), "55k/100k".to_string())),
        "the readout spells the same fraction the bar paints"
    );
    assert_eq!(
        context_bar_readout(419_000, 1_000_000),
        Some(("42%".to_string(), "419k/1M".to_string())),
        "a million-strong window spells its unit: 1M, not 1000k"
    );
    assert_eq!(
        context_bar_readout(1_234_000, 2_000_000),
        Some(("62%".to_string(), "1.2M/2M".to_string())),
        "millions in between render in tenths"
    );
    assert_eq!(
        context_bar_readout(999_999, 1_000_000),
        Some(("100%".to_string(), "1M/1M".to_string())),
        "rounding into a million promotes the unit rather than printing 1000k"
    );
    assert_eq!(
        context_bar_readout(2_499, 200_000),
        Some(("1%".to_string(), "2k/200k".to_string())),
        "small usage rounds to its own numbers, not to zero"
    );
    assert_eq!(
        context_bar_readout(250_000, 200_000),
        Some(("125%".to_string(), "250k/200k".to_string())),
        "an over-window session reads its honest over-100 percent"
    );
    assert_eq!(
        context_bar_readout(30_000, 0),
        None,
        "an unknown window spells nothing — no denominator"
    );
}

#[test]
fn an_unconfirmed_drained_verdict_leaves_the_posted_wording_standing() {
    let mut app = TuiApp::new(dch_config::DchConfig::default());
    app.post_notice("selection copied".to_string());
    let mut slot = app.copy.copy_outcomes.lock().expect("the outcomes slot");
    slot.push(CopyVerdict {
        attempt: 1,
        escape_written: true,
        verified: false,
    });
    drop(slot);
    let mut terminal =
        ratatui::Terminal::new(ratatui::backend::TestBackend::new(80, 24)).expect("terminal");
    terminal.draw(|frame| app.render(frame)).expect("draw");
    assert_eq!(
        app.transient_notice.as_ref().map(|(text, _)| text.as_str()),
        Some("selection copied"),
        "an unconfirmed verdict clears no posted wording — the row a \
             verified claim posted stays"
    );
}

#[test]
fn an_off_strip_paints_nothing_but_the_wake_stays_up() {
    let (_observer, state) = crate::observer::TuiObserverState::new().into_observer();
    state
        .agent_running
        .store(true, std::sync::atomic::Ordering::Relaxed);
    let mut config = dch_config::DchConfig::default();
    config.display.strip_style = dch_config::StripStyle::Off;
    let app = TuiApp::from_observer_state(config, state);
    assert!(
        app.pulse_animation_living(),
        "an off strip still owes the elapsed row its cadence, mid-run"
    );
    let mut terminal = ratatui::Terminal::new(ratatui::backend::TestBackend::new(80, 1)).unwrap();
    let drew = terminal
        .draw(|frame| {
            app.render_pulse_strip(
                frame,
                Rect {
                    x: 0,
                    y: 0,
                    width: 80,
                    height: 1,
                },
            );
        })
        .unwrap();
    let _ = drew;
    let buffer = terminal.backend().buffer();
    for column in 0..80u16 {
        assert!(
            buffer
                .cell((column, 0))
                .is_some_and(|cell| cell.symbol() == " "),
            "the off strip leaves the row empty at {column}"
        );
    }
}

#[test]
fn a_glow_breathes_its_color_while_staying_put() {
    let (_observer, state) = crate::observer::TuiObserverState::new().into_observer();
    state
        .agent_running
        .store(true, std::sync::atomic::Ordering::Relaxed);
    let mut config = dch_config::DchConfig::default();
    config.display.theme = "dracula".to_string();
    config.display.strip_style = dch_config::StripStyle::Glow;
    let mut app = TuiApp::from_observer_state(config, state);
    let base = app.theme.ui.composer_border.unwrap_or(app.theme.ui.primary);
    assert!(
        matches!(base, ratatui::prelude::Color::Rgb(..)),
        "the dracula strip color is RGB, so the breath is visible"
    );
    let render = |app: &TuiApp| -> (usize, ratatui::prelude::Color) {
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(80, 1)).unwrap();
        terminal
            .draw(|frame| {
                app.render_pulse_strip(
                    frame,
                    Rect {
                        x: 0,
                        y: 0,
                        width: 80,
                        height: 1,
                    },
                );
            })
            .unwrap();
        let buffer = terminal.backend().buffer();
        let bar = (0..80u16)
            .filter(|&column| {
                buffer
                    .cell((column, 0))
                    .is_some_and(|cell| cell.symbol() == "─")
            })
            .count();
        let color = buffer
            .cell((0, 0))
            .map_or(ratatui::prelude::Color::Reset, |cell| cell.fg);
        (bar, color)
    };
    // The pinned clock makes each phase exact: the anchor and the
    // frame's sample are the same instants the glow math derives its
    // eighths from, so a slow runner cannot round the start below
    // full brightness.
    let start = Instant::now();
    app.run_anchor = Some(start);
    app.pacing.pulse_clock.set(Some(start));
    let (bar, full) = render(&app);
    assert_eq!(bar, 80, "the glow bar holds the full row");
    assert_eq!(full, base, "the breath starts at full brightness");
    app.pacing.pulse_clock.set(Some(
        start
            .checked_add(Duration::from_millis(1800))
            .expect("the half-breath instant is computable"),
    ));
    let (bar, dim) = render(&app);
    assert_eq!(bar, 80, "the bar never moves");
    assert_eq!(
        dim,
        scaled_color(base, 4),
        "the half-breath sits at half brightness"
    );
    app.pacing.pulse_clock.set(Some(
        start
            .checked_add(Duration::from_millis(3600))
            .expect("the wrap instant is computable"),
    ));
    let (bar, wrapped) = render(&app);
    assert_eq!(bar, 80, "the bar stays full through the wrap");
    assert_eq!(wrapped, base, "the wrap returns to full brightness");
}

#[test]
fn a_named_strip_color_glows_without_breathing() {
    let (_observer, state) = crate::observer::TuiObserverState::new().into_observer();
    state
        .agent_running
        .store(true, std::sync::atomic::Ordering::Relaxed);
    let mut config = dch_config::DchConfig::default();
    config.display.strip_style = dch_config::StripStyle::Glow;
    let mut app = TuiApp::from_observer_state(config, state);
    let named = ratatui::prelude::Color::Blue;
    app.theme.ui.composer_border = Some(named);
    let render = |app: &TuiApp| -> ratatui::prelude::Color {
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(80, 1)).unwrap();
        terminal
            .draw(|frame| {
                app.render_pulse_strip(
                    frame,
                    Rect {
                        x: 0,
                        y: 0,
                        width: 80,
                        height: 1,
                    },
                );
            })
            .unwrap();
        terminal
            .backend()
            .buffer()
            .cell((0, 0))
            .map_or(ratatui::prelude::Color::Reset, |cell| cell.fg)
    };
    app.run_anchor = Some(Instant::now());
    assert_eq!(
        render(&app),
        named,
        "the named color draws as itself at full breath"
    );
    app.run_anchor = Some(
        Instant::now()
            .checked_sub(Duration::from_millis(1800))
            .expect("now is past the epoch"),
    );
    assert_eq!(
        render(&app),
        named,
        "a named color cannot scale, so the glow stays static through the half breath"
    );
}

#[test]
fn the_bounce_renders_right_anchored_on_its_reverse_pass() {
    let (_observer, state) = crate::observer::TuiObserverState::new().into_observer();
    let mut config = dch_config::DchConfig::default();
    config.display.strip_style = dch_config::StripStyle::Bounce;
    let mut app = TuiApp::from_observer_state(config, state.clone());
    state
        .agent_running
        .store(true, std::sync::atomic::Ordering::Relaxed);
    app.run_anchor = Some(
        Instant::now()
            .checked_sub(Duration::from_millis(4500))
            .expect("the monotonic clock is well past its epoch"),
    );
    let mut terminal = ratatui::Terminal::new(ratatui::backend::TestBackend::new(80, 1)).unwrap();
    terminal
        .draw(|frame| {
            app.render_pulse_strip(
                frame,
                Rect {
                    x: 0,
                    y: 0,
                    width: 80,
                    height: 1,
                },
            );
        })
        .unwrap();
    let buffer = terminal.backend().buffer();
    assert_eq!(
        buffer.cell((79, 0)).expect("the last cell").symbol(),
        "─",
        "the reverse pass anchors its run at the right edge"
    );
    assert!(
        buffer
            .cell((40, 0))
            .is_some_and(|cell| cell.symbol() == "─"),
        "the reverse fill reached its halfway extent"
    );
    assert!(
        buffer
            .cell((35, 0))
            .is_some_and(|cell| cell.symbol() == " "),
        "before the fill the row stays clear"
    );
}

#[test]
fn the_travel_renders_right_anchored_on_its_reverse_pass() {
    let (_observer, state) = crate::observer::TuiObserverState::new().into_observer();
    let mut config = dch_config::DchConfig::default();
    config.display.strip_style = dch_config::StripStyle::Travel;
    let mut app = TuiApp::from_observer_state(config, state.clone());
    state
        .agent_running
        .store(true, std::sync::atomic::Ordering::Relaxed);
    app.run_anchor = Some(
        Instant::now()
            .checked_sub(Duration::from_millis(4500))
            .expect("the monotonic clock is well past its epoch"),
    );
    let mut terminal = ratatui::Terminal::new(ratatui::backend::TestBackend::new(80, 1)).unwrap();
    terminal
        .draw(|frame| {
            app.render_pulse_strip(
                frame,
                Rect {
                    x: 0,
                    y: 0,
                    width: 80,
                    height: 1,
                },
            );
        })
        .unwrap();
    let buffer = terminal.backend().buffer();
    assert!(
        buffer
            .cell((45, 0))
            .is_some_and(|cell| cell.symbol() == "─"),
        "the reverse pass carries the segment past mid-row"
    );
    assert!(
        buffer
            .cell((64, 0))
            .is_some_and(|cell| cell.symbol() == "─"),
        "the segment's right end trails it"
    );
    assert!(
        buffer
            .cell((70, 0))
            .is_some_and(|cell| cell.symbol() == " "),
        "clear cells sit beyond the segment"
    );
    assert!(
        buffer
            .cell((20, 0))
            .is_some_and(|cell| cell.symbol() == " "),
        "and before it, where the forward pass would have begun at column 0"
    );
}

#[test]
fn the_snake_renders_split_at_the_wrap() {
    let (_observer, state) = crate::observer::TuiObserverState::new().into_observer();
    let mut config = dch_config::DchConfig::default();
    config.display.strip_style = dch_config::StripStyle::Snake;
    let mut app = TuiApp::from_observer_state(config, state.clone());
    state
        .agent_running
        .store(true, std::sync::atomic::Ordering::Relaxed);
    app.run_anchor = Some(
        Instant::now()
            .checked_sub(Duration::from_millis(3150))
            .expect("the monotonic clock is well past its epoch"),
    );
    let mut terminal = ratatui::Terminal::new(ratatui::backend::TestBackend::new(80, 1)).unwrap();
    terminal
        .draw(|frame| {
            app.render_pulse_strip(
                frame,
                Rect {
                    x: 0,
                    y: 0,
                    width: 80,
                    height: 1,
                },
            );
        })
        .unwrap();
    let buffer = terminal.backend().buffer();
    assert!(
        buffer.cell((0, 0)).is_some_and(|cell| cell.symbol() == "─"),
        "the entering head run claims the left edge"
    );
    assert!(
        buffer
            .cell((10, 0))
            .is_some_and(|cell| cell.symbol() == " "),
        "clear cells follow the head run"
    );
    assert!(
        buffer
            .cell((69, 0))
            .is_some_and(|cell| cell.symbol() == " "),
        "and precede the exiting tail run"
    );
    assert!(
        buffer
            .cell((79, 0))
            .is_some_and(|cell| cell.symbol() == "─"),
        "the exiting tail run holds the right edge"
    );
}

#[test]
fn the_sheet_is_measured_against_the_rows_left_after_the_strip() {
    // The rows the question sheet may occupy: the frame's height less
    // the status bar, less the pulse strip's row when it is configured
    // to the top. The sheet's reservation and its box are both measured
    // from here, which is what keeps the layout's fixed rows from ever
    // summing past the frame the solver was handed.
    use ratatui::layout::Rect;

    let mut app = app();
    let area = Rect::new(0, 0, 40, 12);
    assert_eq!(
        app.display.question_sheet_area(area).height,
        12u16
            .saturating_sub(STATUS_BAR_ROWS)
            .saturating_add(STATUS_BAR_AIR),
        "only the bar's content rows are spoken for before the sheet sees the frame — its air is margin the sheet stands on"
    );

    app.display.strip_position = dch_config::StripPosition::Top;
    assert_eq!(
        app.display.question_sheet_area(area).height,
        12u16
            .saturating_sub(STATUS_BAR_ROWS)
            .saturating_add(STATUS_BAR_AIR)
            .saturating_sub(1),
        "a strip at the top spends a row the sheet is then not offered"
    );
}

#[test]
fn a_family_bearing_queued_prompt_reserves_the_rows_it_paints() {
    // The height fn once wrapped the raw prompt (the family
    // scoring two cells) while the painter
    // wrapped the stripped one (six), so the section reserved
    // fewer rows than it painted and the wording truncated
    // behind the queue's ellipsis. Both wrap the same projection
    // now, and the reserved height is exactly the rows the paint
    // spends plus the section's furniture.
    let mut subject = app();
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    subject.host.submit_tx = Some(tx);
    subject.submit_text("first".to_string());
    subject
        .remove_queued(0)
        .expect("the first push is the driver's claim");
    subject.settle_handed();
    subject
        .state
        .live_claim
        .store(7, std::sync::atomic::Ordering::SeqCst);
    let width = 60u16;
    let prefix = queue_prompt_prefix(1, 0);
    let limit = usize::from(width).saturating_sub(str_width(&prefix)).max(1);
    let cap = usize::from(QUEUE_ROWS).saturating_sub(3);
    // Sized against the computed limit: the raw text fits one
    // row, the stripped render needs two.
    let filler = "a".repeat(limit.saturating_sub(3));
    let prompt = format!("{filler} \u{1f468}\u{200d}\u{1f469}\u{200d}\u{1f467}");
    subject.submit_text(prompt.clone());
    let painted = wrap_prompt_rows(&for_display(&prompt), limit, cap).len();
    assert_eq!(
        painted, 2,
        "the fixture genuinely crosses a row boundary only after the strip"
    );
    assert_eq!(
        usize::from(subject.queue_section_height(width)),
        painted.saturating_add(3),
        "the section reserves exactly the rows it paints"
    );
}

#[test]
fn the_steering_chord_survives_the_sheets_and_the_section() {
    // The hint row offers Ctrl+S the moment a draft meets a running
    // agent, and the queue's focus swallows everything the section
    // does not answer — the survival set is what keeps an advertised
    // key from becoming advertised noise.
    assert!(key_survives_the_sheet(KeyEvent::new(
        KeyCode::Char('s'),
        KeyModifiers::CONTROL
    )));
}

#[test]
fn the_frame_window_opens_on_the_first_draw() {
    // The per-second lane measures from the first draw it counts,
    // not from the draw standing at its close — the difference
    // between a second that can pass and one that never does. So
    // the opening draw seeds the window and says nothing, and the
    // counters go out whole when the window falls.
    let epoch = Instant::now();
    let mut stats = FrameStats {
        anim_wakes: 4,
        ..FrameStats::default()
    };
    assert!(
        matches!(
            stats.note_draw(Duration::from_millis(5), epoch),
            crate::app::run::Noted::Opened
        ),
        "the opening draw seeds the window and reports nothing"
    );
    assert_eq!(stats.draws, 1, "and is counted itself");
    assert!(
        matches!(
            stats.note_draw(Duration::from_millis(5), epoch + Duration::from_millis(900)),
            crate::app::run::Noted::Open
        ),
        "a draw inside the second leaves it standing"
    );
    let crate::app::run::Noted::Lane(lane) = stats.note_draw(
        Duration::from_millis(5),
        epoch + Duration::from_millis(1_100),
    ) else {
        panic!("a draw past the second closes the window");
    };
    assert_eq!(
        (lane.anim_wakes, lane.draws),
        (4, 3),
        "the closed window reports everything it counted"
    );
    assert_eq!(stats.draws, 0, "the reopened window starts empty");
    assert_eq!(stats.anim_wakes, 0, "in every counter");
    assert!(stats.worst_draw.is_none(), "including the worst draw");
    assert_eq!(
        stats.second_start,
        Some(epoch + Duration::from_millis(1_100)),
        "the next window opens at the draw that closed the last"
    );
}

#[test]
fn the_tick_redraws_only_while_tools_run() {
    let app = app();
    assert!(!app.any_tools_running(), "no tools in flight yet");

    app.active_tools()
        .lock()
        .expect("the tools lock")
        .push(ActiveTool {
            call_id: String::new(),
            name: "Grep".to_string(),
            input_summary: "\"needle\"".to_string(),
            start: std::time::Instant::now(),
        });
    assert!(app.any_tools_running(), "a running tool asks for redraws");

    let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _guard = app.active_tools().lock().expect("the tools lock");
        panic!("poison the tools lock");
    }));
    assert!(panicked.is_err(), "the poisoning panic must unwind");
    assert!(
        !app.any_tools_running(),
        "a poisoned lock reads as no tools in flight"
    );
}

#[test]
fn stop_cancels_a_run_in_flight_without_quitting() {
    // The stop leg's live path: with a run marked in flight, the shared
    // canceller fires and a notice lands, yet the session is asked to stay —
    // the distinction from `/exit` that the whole command turns on.
    use std::sync::atomic::AtomicBool;
    let mut app = TuiApp::new(dch_config::DchConfig::default());
    let cancelled = Arc::new(AtomicBool::new(false));
    let fired = Arc::clone(&cancelled);
    app.set_run_canceller(Box::new(move || fired.store(true, Ordering::SeqCst)));
    app.state.agent_running.store(true, Ordering::SeqCst);

    let out = command_output(&mut app, "/stop");

    assert!(out.contains("stopped the current run"), "got {out:?}");
    assert!(
        cancelled.load(Ordering::SeqCst),
        "the run was actually cancelled"
    );
    assert!(
        !app.quit.requested,
        "stopping a run must not leave the session"
    );
}

#[test]
fn the_popup_window_follows_the_highlight() {
    assert_eq!(
        popup_window(3, 12, 6),
        (0, 3),
        "near the head the window sits at the top"
    );
    assert_eq!(
        popup_window(7, 12, 6),
        (2, 5),
        "past the last row the highlight pins to the window's bottom"
    );
    assert_eq!(
        popup_window(11, 12, 6),
        (6, 5),
        "at the very end the window rides the list's tail"
    );
    assert_eq!(
        popup_window(0, 1, 6),
        (0, 0),
        "a list shorter than the cap shows whole"
    );
}

#[test]
fn the_sweep_renders_left_anchored_when_configured() {
    let (_observer, state) = crate::observer::TuiObserverState::new().into_observer();
    let mut config = dch_config::DchConfig::default();
    config.display.strip_style = dch_config::StripStyle::Sweep;
    let mut app = TuiApp::from_observer_state(config, state.clone());
    state
        .agent_running
        .store(true, std::sync::atomic::Ordering::Relaxed);
    app.run_anchor = Some(
        Instant::now()
            .checked_sub(Duration::from_millis(900))
            .expect("the monotonic clock is well past its epoch"),
    );
    let mut terminal = ratatui::Terminal::new(ratatui::backend::TestBackend::new(80, 1)).unwrap();
    terminal
        .draw(|frame| {
            app.render_pulse_strip(
                frame,
                Rect {
                    x: 0,
                    y: 0,
                    width: 80,
                    height: 1,
                },
            );
        })
        .unwrap();
    let buffer = terminal.backend().buffer();
    assert_eq!(
        buffer.cell((0, 0)).expect("the first cell").symbol(),
        "─",
        "the sweep run starts at column 0, where the breath would pad first"
    );
    assert!(
        buffer
            .cell((39, 0))
            .is_some_and(|cell| cell.symbol() == "─"),
        "the fill reached its 900 ms extent"
    );
    assert!(
        buffer
            .cell((45, 0))
            .is_some_and(|cell| cell.symbol() == " "),
        "beyond the fill the row stays clear"
    );
}

#[test]
fn a_canvas_repainting_theme_keeps_the_running_titles_visible() {
    // The reported bug, pinned at the scene: github_light repaints
    // the canvas white, and a terminal launched under a dark scheme
    // keeps a light default foreground — any register that leans on
    // the terminal default renders white on white. The running
    // title must carry the theme's own standing foreground, which
    // on this canvas is a dark register.
    let (_observer, state) = crate::observer::TuiObserverState::new().into_observer();
    let mut config = dch_config::DchConfig::default();
    config.display.theme = "github_light".to_string();
    let app = TuiApp::from_observer_state(config, state.clone());
    assert_eq!(
        app.theme.ui.background,
        ratatui::style::Color::Rgb(255, 255, 255),
        "fixture premise: the theme repaints a white canvas"
    );
    assert_eq!(
        app.theme.ui.foreground,
        ratatui::style::Color::Rgb(36, 41, 47),
        "fixture premise: the standing register is dark on that canvas"
    );
    state
        .agent_running
        .store(true, std::sync::atomic::Ordering::Relaxed);
    *state.thinking.lock().expect("the thinking lock") = crate::observer::ThinkingStream {
        text: "reasoning in flight".to_string(),
        began: Some(Instant::now()),
        ..Default::default()
    };
    let (lines, _) = app.live_thinking_lines(80);
    let title = lines
        .first()
        .expect("the marker row")
        .spans
        .iter()
        .find(|span| span.content.contains("Thinking"))
        .expect("the title span");
    assert_eq!(
        title.style.fg,
        Some(ratatui::style::Color::Rgb(36, 41, 47)),
        "the title paints in the theme's dark standing register — never the \
             terminal default a dark-scheme terminal would betray"
    );
}

#[test]
fn a_browse_left_by_backspace_restores_the_theme() {
    let mut app = TuiApp::new(dch_config::DchConfig::default());
    app.composer.input.set_text("/theme ".to_string());
    let original = app.theme.name;
    let (_, candidates, _) = app.fresh_completion("/theme ");
    let third = candidates.get(2).cloned().unwrap_or_default();
    // Two arrows land on the third theme; the preview follows.
    assert!(app.handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE)));
    assert!(app.handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE)));
    assert_eq!(
        app.theme.name,
        Theme::by_name(&third).map_or_default(|theme| theme.name),
        "the arrows previewed the third theme"
    );
    // Backspace out of the applied row and past the space: the
    // text leaves the browse, and the theme returns to the
    // session's own — not the preview.
    while app.composer.input.text().starts_with("/theme ") {
        assert!(
            app.handle_key(KeyEvent::new(KeyCode::Backspace, KeyModifiers::NONE)),
            "the editor takes the backspace"
        );
    }
    assert_eq!(
        app.theme.name, original,
        "the browse the backspace ended restores the session's theme"
    );
}

#[test]
fn the_browse_previews_the_theme_it_highlights() {
    let mut app = TuiApp::new(dch_config::DchConfig::default());
    app.composer.input.set_text("/theme ".to_string());
    let original = app.theme.name;
    let (_, candidates, _) = app.fresh_completion("/theme ");
    let second = candidates.get(1).cloned().unwrap_or_default();
    assert!(app.handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE)));
    assert_eq!(
        app.composer.input.text(),
        format!("/theme {second}"),
        "the composer names the row the highlight stands on"
    );
    assert!(
        app.completion_popup_live(),
        "the browse leaves the popup standing"
    );
    assert_eq!(
        app.theme.name,
        Theme::by_name(&second).map_or_default(|theme| theme.name),
        "the palette previews the highlighted row, not the theme the browse started from"
    );
    assert!(
        app.theme.name != original || original.eq_ignore_ascii_case(&second),
        "the preview moved to the highlighted row (or that row was the original)"
    );
    assert!(app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)));
    assert_eq!(
        app.theme.name, original,
        "Esc after the browse restores the theme the session was on"
    );
}

#[test]
fn the_exchange_splits_a_direct_terminal_from_a_multiplexed_pane() {
    // The two seats a session can stand in, pinned in one walk because
    // the verdict is process-wide: a direct terminal leans on the
    // OSC 11 exchange — an unanswered startup owes one question, and
    // a preview defers its grounds until the canvas is proven — while
    // a pane inside a multiplexer runs no exchange at all: the frame
    // paints its own canvas, the pane keeps the client's default, and
    // no erase the multiplexer performs on its own — a resize reflow,
    // an overlay's clear, the alternate-screen handoff — can ever show
    // the theme's color where the frame did not put it.
    let _verdict = crate::terminal::MULTIPLEXER_TEST_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let canvas = ratatui::style::Color::Rgb(12, 12, 12);
    crate::terminal::set_multiplexed_for_tests(Some(false));
    let mut direct = TuiApp::new(dch_config::DchConfig::default());
    assert!(
        direct.startup_background_ask_warranted().is_some(),
        "a direct session the terminal never answered owes the question"
    );
    let browsed = Theme::by_name("dracula").expect("dracula resolves");
    let dracula_foreground = browsed.ui.foreground;
    direct.preview_theme(browsed);
    assert_eq!(
        direct.theme.ui.foreground,
        ratatui::style::Color::Reset,
        "a direct terminal without a proven canvas previews the deferred register"
    );
    assert_ne!(
        dracula_foreground,
        ratatui::style::Color::Reset,
        "fixture premise: the full palette carries an anchored foreground"
    );
    assert_eq!(
        direct.theme.ui.surface,
        crate::theme::Theme::by_name("dracula")
            .map_or(ratatui::style::Color::Reset, |theme| theme.ui.surface),
        "the previewed painted pairs stand — deferral touches the inks alone"
    );
    crate::terminal::set_multiplexed_for_tests(Some(true));
    let mut pane = TuiApp::new(dch_config::DchConfig::default());
    assert!(
        pane.startup_background_ask_warranted().is_none(),
        "a pane owes no exchange — its canvas is the frame's own to paint"
    );
    assert!(
        crate::terminal::sync_default_background(canvas),
        "the pane's canvas stands without a byte of the exchange"
    );
    assert!(
        !crate::terminal::ask_default_background(canvas).installed,
        "no mid-session ask from a pane"
    );
    assert!(
        crate::terminal::write_only_warranted(canvas),
        "an Rgb palette is always paintable in a pane"
    );
    assert!(
        !crate::terminal::write_only_warranted(ratatui::style::Color::Reset),
        "the paintless palette stays deferred even in a pane"
    );
    let browsed = Theme::by_name("dracula").expect("dracula resolves");
    let browsed_foreground = browsed.ui.foreground;
    pane.preview_theme(browsed);
    assert_ne!(
        pane.theme.ui.surface,
        ratatui::style::Color::Reset,
        "a pane previews the full palette — the grounding paints the canvas"
    );
    assert_eq!(
        pane.theme.ui.foreground, browsed_foreground,
        "a pane previews the full palette, its anchored foreground included"
    );
    crate::terminal::set_multiplexed_for_tests(None);
}

#[test]
fn the_startup_retry_lands_the_registry_palette_over_the_deferral() {
    // The typed-ahead startup defers the palette and leaves the
    // terminal record at never-asked; the retry that lands re-resolves
    // the registry palette under the deferred palette's own name — the
    // grounds and inks come back with it, the same palette the session
    // would have opened under had the query run.
    let mut app = TuiApp::new(dch_config::DchConfig::default());
    let canvas = app.theme.ui.background;
    let surface = app.theme.ui.surface;
    let foreground = app.theme.ui.foreground;
    app.set_theme(app.theme.deferred_to_terminal());
    assert_eq!(
        app.theme.ui.foreground,
        ratatui::style::Color::Reset,
        "fixture premise: the deferral masked the anchored inks"
    );
    assert_eq!(
        app.theme.ui.surface, surface,
        "fixture premise: the deferral kept the painted pairs"
    );
    assert!(
        app.land_startup_canvas(),
        "a registry palette answers the deferred palette's name"
    );
    assert_eq!(
        app.theme.ui.surface, surface,
        "the grounds un-mask with the palette"
    );
    assert_eq!(app.theme.ui.foreground, foreground);
    assert_eq!(app.theme.ui.background, canvas);
    assert_eq!(
        app.theme.name, "Dch",
        "the landed palette is the registry default"
    );
}

#[test]
fn a_paintless_palette_owes_no_startup_ask() {
    // The transparent palette defers by construction — its canvas is
    // the terminal's own — so the startup retry has nothing to ask and
    // nothing to install: no handshake, no write, the palette stands,
    // in a direct terminal or a pane alike.
    let _verdict = crate::terminal::MULTIPLEXER_TEST_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    crate::terminal::set_multiplexed_for_tests(Some(false));
    let mut config = dch_config::DchConfig::default();
    config.display.theme = "transparent".to_string();
    let app = TuiApp::new(config);
    assert_eq!(
        app.theme.ui.background,
        ratatui::style::Color::Reset,
        "fixture premise: the paintless canvas is the terminal's own"
    );
    assert!(
        app.startup_background_ask_warranted().is_none(),
        "no Rgb canvas, no question owed"
    );
    crate::terminal::set_multiplexed_for_tests(None);
}

#[test]
fn a_stated_seat_grounds_a_deferred_palette_the_seat_doc_names_out_of_contract() {
    // The seat seam's one impossible environment: a palette that
    // deferred (a direct terminal that never answered) behind a
    // stated pane seat. The grounding walk reads the canvas alone, so
    // the deferred palette's Rgb canvas is painted anyway — pinned
    // here as the boundary the seat's doc names out of contract, so
    // widening the warrant to consult the palette's deferral is a
    // deliberate change this pin greets, not a silent drift.
    let _verdict = crate::terminal::MULTIPLEXER_TEST_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    crate::terminal::set_multiplexed_for_tests(Some(false));
    let mut subject = TuiApp::new(dch_config::DchConfig::default());
    subject.set_theme(
        Theme::by_name("dracula")
            .expect("dracula resolves")
            .deferred_to_terminal(),
    );
    let canvas = subject.theme.ui.background;
    assert!(
        matches!(canvas, ratatui::style::Color::Rgb(..)),
        "fixture premise: deferral keeps the canvas"
    );
    assert_eq!(
        subject.theme.ui.foreground,
        ratatui::style::Color::Reset,
        "fixture premise: the palette deferred its anchored ink"
    );
    subject.set_terminal_seat(true);
    let mut terminal =
        ratatui::Terminal::new(ratatui::backend::TestBackend::new(100, 40)).expect("terminal");
    terminal.draw(|frame| subject.render(frame)).expect("draw");
    let buffer = terminal.backend().buffer();
    assert!(
        !buffer
            .content
            .iter()
            .any(|cell| cell.bg == ratatui::style::Color::Reset),
        "the seated walk paints the deferred palette's canvas on every default cell — the boundary the doc names"
    );
    crate::terminal::set_multiplexed_for_tests(None);
}

#[test]
fn the_canvas_ground_needs_the_canvas_in_force() {
    // The warrant's three questions: is the canvas in force — a pane
    // inside a multiplexer, or a direct terminal the OSC 11 exchange
    // landed on and still carries — is the canvas installed, and is
    // it an Rgb canvas the frame may paint. A direct terminal the
    // exchange never landed on keeps its own scheme (the deferred
    // palette paints no canvas), an answered terminal whose canvas
    // was restored keeps the restored scheme, and the transparent
    // palette defers to the terminal's own default in any seat.
    let canvas = ratatui::style::Color::Rgb(12, 12, 12);
    let answered = crate::terminal::BackgroundSupport::Answered;
    let refused = crate::terminal::BackgroundSupport::Refused;
    let never_asked = crate::terminal::BackgroundSupport::NotAsked;
    assert!(
        TuiApp::canvas_ground_warranted(true, never_asked, canvas, false),
        "a pane paints its canvas without an exchange"
    );
    assert!(
        TuiApp::canvas_ground_warranted(false, answered, canvas, true),
        "a direct terminal the set landed on gets the canvas painted too"
    );
    assert!(
        !TuiApp::canvas_ground_warranted(false, answered, canvas, false),
        "an answered terminal whose canvas was restored keeps the restored scheme"
    );
    assert!(
        !TuiApp::canvas_ground_warranted(false, refused, canvas, true),
        "a refused terminal keeps its own scheme: nothing to paint"
    );
    assert!(
        !TuiApp::canvas_ground_warranted(false, never_asked, canvas, true),
        "an unsettled terminal has proven nothing: nothing to paint"
    );
    assert!(
        !TuiApp::canvas_ground_warranted(true, answered, ratatui::style::Color::Reset, true),
        "the paintless palette defers to the terminal's own default"
    );
}

#[test]
fn a_grounding_walk_covers_the_blanks_and_keeps_the_surfaces() {
    // The walk behind a multiplexed frame: every cell a widget left on
    // the terminal default takes the canvas — the blank rows, the row
    // tails, the top of the pane — while the grounds the widgets
    // painted themselves (the composer's surface, the splash's art)
    // stand exactly as they were. The pane then shows one canvas
    // whatever the client terminal keeps as its own default.
    let _verdict = crate::terminal::MULTIPLEXER_TEST_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    crate::terminal::set_multiplexed_for_tests(Some(false));
    let mut subject = app();
    let mut terminal =
        ratatui::Terminal::new(ratatui::backend::TestBackend::new(100, 40)).expect("terminal");
    terminal.draw(|frame| subject.render(frame)).expect("draw");
    let canvas = subject.theme.ui.background;
    let surface = subject.theme.ui.surface;
    let before = terminal.backend().buffer().clone();
    assert!(
        before
            .content
            .iter()
            .any(|cell| cell.bg == ratatui::style::Color::Reset),
        "fixture premise: an ungrounded frame leaves blanks on the terminal default"
    );
    let mut grounded = before;
    super::ground_default_cells(&mut grounded, canvas);
    assert!(
        grounded
            .content
            .iter()
            .all(|cell| cell.bg != ratatui::style::Color::Reset),
        "the walk leaves no cell on the terminal default — the client's own \
             background can no longer show through"
    );
    assert!(
        grounded.content.iter().any(|cell| cell.bg == surface),
        "the composer's painted surface stands untouched by the walk"
    );
    assert!(
        grounded.content.iter().any(|cell| cell.bg == canvas),
        "the canvas lands on the blanks the widgets left"
    );
    crate::terminal::set_multiplexed_for_tests(None);
}

#[test]
fn a_replaced_live_tail_rebuilds_its_rows() {
    // The live stamp covers the whole unfrozen suffix: a buffer
    // cleared and refilled to a comparable length — the documented
    // cleared-and-refilled case the stamp exists for — must not match
    // the old tail's stamp, or the pane keeps serving the replaced
    // turn's rows. The two tails share their length and their last 64
    // characters; only the head byte differs.
    let theme = Theme::default();
    let md = markdown::MarkdownTheme::from(&theme);
    let syntax = markdown::SyntaxTheme::from(&theme);
    let mut freeze = FreezeCache::default();
    let fill = "x".repeat(64);
    assert!(freeze.refresh(
        &format!("A{fill}"),
        80,
        &md,
        &syntax,
        theme.ui.assistant_message_fg
    ));
    assert!(
        freeze.refresh(
            &format!("B{fill}"),
            80,
            &md,
            &syntax,
            theme.ui.assistant_message_fg
        ),
        "the replaced tail rebuilds"
    );
    let text: String = freeze
        .live_lines
        .iter()
        .flat_map(|line| line.spans.iter())
        .map(|span| span.content.to_string())
        .collect();
    assert!(
        text.contains('B') && !text.contains('A'),
        "the live rows carry the replacement: {text:?}"
    );
}

#[test]
fn the_live_lane_opens_with_the_speaker_change_row() {
    // The running turn owes the same blank row under the prompt
    // that the batch render puts between a user message and the
    // assistant content answering it: without it the first running
    // row rides one row tighter than the same content sits after
    // graduating, and the gap opens as a jump the moment it does.
    let mut subject = app();
    subject.push_message(TuiMessage::User {
        text: "go check the files".to_string(),
        timestamp: chrono::Utc::now(),
        steered: false,
        unsent: false,
    });
    subject
        .active_tools()
        .lock()
        .expect("the tools lock")
        .push(ActiveTool {
            call_id: "call_seam".to_string(),
            name: "Grep".to_string(),
            input_summary: "\"needle\"".to_string(),
            start: std::time::Instant::now(),
        });
    let mut terminal =
        ratatui::Terminal::new(ratatui::backend::TestBackend::new(80, 24)).expect("terminal");
    terminal.draw(|frame| subject.render(frame)).expect("draw");
    let buffer = terminal.backend().buffer();
    let rows: Vec<String> = (0..24u16)
        .map(|y| {
            (0..80u16)
                .map(|x| buffer[(x, y)].symbol().to_string())
                .collect::<String>()
        })
        .collect();
    let prompt = rows
        .iter()
        .position(|row| row.contains("go check the files"))
        .expect("the submitted prompt renders");
    let tool = rows
        .iter()
        .position(|row| row.contains("Grep"))
        .expect("the running tool renders");
    assert_eq!(
        tool.saturating_sub(prompt),
        3,
        "the prompt's closing blank, the speaker-change row, then the \
             running tool — the same air the graduated turn sits in: {rows:?}"
    );
}

#[test]
fn the_pulse_bar_runs_on_the_runs_clock_not_the_streams() {
    let (_observer, state) = crate::observer::TuiObserverState::new().into_observer();
    let mut app = TuiApp::from_observer_state(dch_config::DchConfig::default(), state.clone());
    state
        .agent_running
        .store(true, std::sync::atomic::Ordering::Relaxed);
    // 900 ms into the run, a stream that began this instant: the
    // bar must follow the run's clock, not the stream's.
    app.run_anchor = Some(
        Instant::now()
            .checked_sub(Duration::from_millis(900))
            .expect("the monotonic clock is well past its epoch"),
    );
    *state.thinking.lock().expect("the thinking lock") = crate::observer::ThinkingStream {
        text: "a stream that just began".to_string(),
        began: Some(Instant::now()),
        ..Default::default()
    };
    let mut terminal = ratatui::Terminal::new(ratatui::backend::TestBackend::new(80, 1)).unwrap();
    terminal
        .draw(|frame| {
            app.render_pulse_strip(
                frame,
                Rect {
                    x: 0,
                    y: 0,
                    width: 80,
                    height: 1,
                },
            );
        })
        .unwrap();
    let buffer = terminal.backend().buffer();
    let bar = (0..80u16)
        .filter(|&column| {
            buffer
                .cell((column, 0))
                .is_some_and(|cell| cell.symbol() == "─")
        })
        .count();
    assert!(
        bar > 8,
        "a run 900 ms old grows the bar wide ({bar} cells), not the one-cell seed \
             a fresh stream's clock would draw"
    );
}

#[test]
fn a_confirm_spends_the_prompt_it_armed_not_the_one_that_slid_into_view() {
    // The review's interleaving, pinned: three prompts wait, the view
    // shows the middle one, the drop ask arms against its id — and a
    // claim then takes the front prompt. The view still points in
    // range, now at the third prompt. `y` must spend the prompt the
    // ask named, never the stranger that slid into the view's
    // position: resolving the act by display position destroys a
    // prompt the user never aimed at.
    use super::queue::QueueAct;
    let mut subject = app();
    for text in ["first", "second", "third"] {
        subject.push_queued(text.to_string());
    }
    subject.queue.queue_mode = QueueMode::Focused;
    subject.queue.queue_view = 1;
    assert!(
        subject.queue_focused_key(KeyEvent::new(KeyCode::Char('d'), KeyModifiers::NONE)),
        "the arming press is swallowed by the section"
    );
    let QueueMode::Confirming { act, id } = subject.queue.queue_mode else {
        panic!("the drop ask armed");
    };
    assert!(matches!(act, QueueAct::Drop), "the ask is a drop");
    assert_eq!(id, 1, "the ask armed against the shown prompt's id");
    // The driver claims the front prompt — every claim takes the
    // oldest — sliding `third` into the view's position.
    let claimed = subject.remove_queued(0);
    assert_eq!(
        claimed.as_deref(),
        Some("first"),
        "the claim took the front"
    );
    assert_eq!(
        subject.queued_at(1).map(|(_, text)| text),
        Some("third".to_string()),
        "the stale view now points at the stranger"
    );
    assert!(
        subject.queue_confirm_key(
            KeyEvent::new(KeyCode::Char('y'), KeyModifiers::NONE),
            act,
            id
        ),
        "the confirm is swallowed by the section"
    );
    let remaining: Vec<String> = (0..subject.queued_len())
        .filter_map(|index| subject.queued_at(index).map(|(_, text)| text))
        .collect();
    assert_eq!(
        remaining,
        vec!["third".to_string()],
        "the armed prompt is spent and the stranger survives"
    );
}

#[test]
fn a_confirm_stands_down_when_the_armed_prompt_was_claimed() {
    // The ask's own gate: when the claim takes the prompt the ask
    // armed against — not a neighbour, the prompt itself — `y` spends
    // nothing. The notice says the confirmation stood down, and the
    // queue keeps every prompt that survived the claim.
    let mut subject = app();
    for text in ["first", "second"] {
        subject.push_queued(text.to_string());
    }
    subject.queue.queue_mode = QueueMode::Focused;
    subject.queue.queue_view = 1;
    assert!(subject.queue_focused_key(KeyEvent::new(KeyCode::Char('d'), KeyModifiers::NONE)));
    let QueueMode::Confirming { act, id } = subject.queue.queue_mode else {
        panic!("the drop ask armed");
    };
    assert_eq!(id, 1, "the ask armed against the shown prompt");
    let _claimed = subject.remove_queued(1);
    assert!(subject.queue_confirm_key(
        KeyEvent::new(KeyCode::Char('y'), KeyModifiers::NONE),
        act,
        id
    ));
    assert_eq!(
        subject.notice_text().as_deref(),
        Some("the prompt left the queue — the confirmation stood down"),
        "the confirm says it stood down rather than spending silently"
    );
    assert_eq!(
        subject.queued_len(),
        1,
        "the surviving prompt keeps its place"
    );
    assert_eq!(
        subject.queued_at(0).map(|(_, text)| text),
        Some("first".to_string()),
        "the survivor is the claim's neighbour, untouched"
    );
}

#[test]
fn a_confirmations_preview_follows_the_armed_prompt() {
    // The ask's preview, reconciled by the frame: a claim slides the
    // rows while the confirmation stands, and a view left at its old
    // position would render the ask beside a prompt it will not
    // spend. The frame points the view at the prompt the ask armed,
    // so what the user reads is what `y` answers.
    let mut subject = app();
    for text in ["first", "second", "third"] {
        subject.push_queued(text.to_string());
    }
    subject.queue.queue_mode = QueueMode::Focused;
    subject.queue.queue_view = 1;
    assert!(subject.queue_focused_key(KeyEvent::new(KeyCode::Char('d'), KeyModifiers::NONE)));
    // The driver claims the front prompt — every claim takes the
    // oldest — sliding `third` into the view's stale position.
    let claimed = subject.remove_queued(0);
    assert_eq!(claimed.as_deref(), Some("first"));
    subject.sync_queue_view();
    assert_eq!(
        subject.queue.queue_view, 0,
        "the preview follows the armed prompt, not the stale position"
    );
    assert_eq!(
        subject
            .queued_at(subject.queue.queue_view)
            .map(|(_, text)| text),
        Some("second".to_string()),
        "the ask renders beside the prompt it will spend"
    );
}

#[test]
fn a_confirmation_stands_down_when_the_frame_finds_the_prompt_gone() {
    // The claim takes the armed prompt itself between frames. The
    // frame finds the ask aimed at nothing and stands it down — the
    // section returns to browsing, and the notice says the
    // confirmation went with the prompt.
    let mut subject = app();
    for text in ["first", "second"] {
        subject.push_queued(text.to_string());
    }
    subject.queue.queue_mode = QueueMode::Focused;
    subject.queue.queue_view = 1;
    assert!(subject.queue_focused_key(KeyEvent::new(KeyCode::Char('d'), KeyModifiers::NONE)));
    let gone = subject.remove_queued(1);
    assert_eq!(gone.as_deref(), Some("second"));
    subject.sync_queue_view();
    assert!(
        matches!(subject.queue.queue_mode, QueueMode::Focused),
        "the ask stands itself down"
    );
    assert_eq!(
        subject.notice_text().as_deref(),
        Some("the prompt left the queue — the confirmation stood down"),
        "the frame's dismissal says what it did"
    );
    assert_eq!(
        subject.queued_at(0).map(|(_, text)| text),
        Some("first".to_string()),
        "the survivor keeps its place"
    );
}

#[test]
fn a_slash_prompt_refused_as_guidance_is_delivered_literally() {
    // A prompt saved in the queue may spell a command: `/clear` as
    // literal words, kept by an edit or typed at a moment that was
    // never a dispatch. Guiding it into a run that refuses guidance
    // falls back to its own turn — and the fallback delivers the
    // words, never the command they spell: a queued prompt that
    // happens to read `/clear` must not clear the session.
    let mut subject = app();
    subject
        .conversation
        .push(crate::message::TuiMessage::System {
            text: "a row the session keeps".to_string(),
            timestamp: chrono::Utc::now(),
        });
    subject
        .state
        .agent_running
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let id = subject.push_queued("/clear".to_string());
    subject.steer_queued(id);
    assert!(
        subject
            .conversation
            .iter()
            .any(|message| matches!(message, crate::message::TuiMessage::System { text, .. } if text == "a row the session keeps")),
        "a literal delivery clears nothing"
    );
    assert!(
        subject
            .conversation
            .iter()
            .any(|message| matches!(message, crate::message::TuiMessage::User { text, .. } if text == "/clear")),
        "the slash prompt lands as the user's own words"
    );
    assert_eq!(
        subject.queued_len(),
        0,
        "the guided prompt left the queue once, delivered once"
    );
}

#[test]
fn a_steer_act_refuses_to_duplicate_a_claimed_prompt() {
    // The steer arm under the same claim window: the ask armed against
    // a prompt the running turn has since claimed. `y` must not steer
    // whatever slid into the view — the guide refuses, the notice
    // names the refusal, and the queue keeps its survivors whole.
    use super::queue::QueueAct;
    let mut subject = app();
    for text in ["first", "second", "third"] {
        subject.push_queued(text.to_string());
    }
    subject
        .state
        .agent_running
        .store(true, std::sync::atomic::Ordering::SeqCst);
    subject.queue.queue_mode = QueueMode::Focused;
    subject.queue.queue_view = 1;
    assert!(subject.queue_focused_key(KeyEvent::new(KeyCode::Char('s'), KeyModifiers::NONE)));
    let QueueMode::Confirming { act, id } = subject.queue.queue_mode else {
        panic!("the steer ask armed");
    };
    assert!(matches!(act, QueueAct::Steer), "the ask is a steer");
    // The narrow race, modeled head-on: the confirm's gate saw the
    // prompt stand, and the claim takes it in the window between that
    // gate and the act's own removal — so the act is driven with the
    // armed id after the removal, exactly the state the window leaves.
    let _claimed = subject.remove_queued(1);
    subject.steer_queued(id);
    assert_eq!(
        subject.notice_text().as_deref(),
        Some("the prompt left the queue before the guide landed"),
        "the guide names its refusal rather than duplicating the claim"
    );
    let remaining: Vec<String> = (0..subject.queued_len())
        .filter_map(|index| subject.queued_at(index).map(|(_, text)| text))
        .collect();
    assert_eq!(
        remaining,
        vec!["first".to_string(), "third".to_string()],
        "the survivors keep their order, nothing steered"
    );
}

#[test]
fn a_task_returned_by_the_driver_has_the_hide_that_named_it_lifted() {
    let mut subject = app();
    let id = subject.push_queued("waiting".to_string());
    subject.queue.handed = Some(id);
    subject.apply_session_update(crate::queue::SessionUpdate::TaskReturned { id });
    assert!(
        subject.queue.handed.is_none(),
        "the hide was for the id the driver returned; the row is visible again"
    );
    let other = subject.push_queued("second".to_string());
    subject.queue.handed = Some(other);
    subject.apply_session_update(crate::queue::SessionUpdate::TaskReturned { id });
    assert_eq!(
        subject.queue.handed,
        Some(other),
        "a hide held for another id is left alone"
    );
}

#[test]
fn a_retry_press_sends_the_waiting_prompts_run_again() {
    // The retry of a task the driver handed back to the queue: the press
    // sends the very `Run` an ordinary submission sends, for the prompt on
    // screen — the id its row shows — and the press with the view past the
    // end clamps and sends nothing. A bare app with no driver says so.
    let mut subject = app();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    subject.set_submit_tx(tx);
    let _first = subject.push_queued("first".to_string());
    let second = subject.push_queued("second".to_string());
    subject.queue.queue_mode = QueueMode::Focused;
    subject.queue.queue_view = 1;
    assert!(
        subject.queue_focused_key(KeyEvent::new(KeyCode::Char('r'), KeyModifiers::NONE)),
        "the press is swallowed by the section"
    );
    let crate::queue::Submission::Run { id } = rx.try_recv().expect("the retry sends the run")
    else {
        panic!("the retry travels as a run");
    };
    assert_eq!(id, second, "the run names the prompt on screen");
    assert_eq!(
        subject.queued_len(),
        2,
        "the press sends; the prompt stays until the driver claims it"
    );
    subject.queue.queue_view = 9;
    assert!(subject.queue_focused_key(KeyEvent::new(KeyCode::Char('r'), KeyModifiers::NONE)));
    assert!(
        rx.try_recv().is_err(),
        "a view past the end retries nothing"
    );

    let mut bare = app();
    bare.push_queued("only".to_string());
    bare.queue.queue_mode = QueueMode::Focused;
    assert!(bare.queue_focused_key(KeyEvent::new(KeyCode::Char('r'), KeyModifiers::NONE)));
    assert_eq!(
        bare.notice_text().as_deref(),
        Some("the driver has gone — nothing more can be sent"),
        "no driver to take the retry, the notice says so"
    );
}

#[test]
fn an_ask_never_arms_against_a_stale_view() {
    // The arming rule: an ask needs a prompt on screen. A view left
    // pointing past the end — a claim landed since the last frame
    // clamped it — arms nothing; the press stands down, the view
    // clamps, and no confirmation mode carries a defaulted id that
    // could name a real prompt.
    let mut subject = app();
    subject.push_queued("only".to_string());
    subject.queue.queue_mode = QueueMode::Focused;
    subject.queue.queue_view = 3;
    assert!(
        subject.queue_focused_key(KeyEvent::new(KeyCode::Char('d'), KeyModifiers::NONE)),
        "the press is still swallowed by the section"
    );
    assert_eq!(
        subject.queue.queue_mode,
        QueueMode::Focused,
        "no ask armed against the stale view"
    );
    assert_eq!(subject.queued_len(), 1, "the waiting prompt is untouched");
}

#[test]
fn a_refused_guide_delivers_a_slash_spelled_prompt_as_words() {
    // The literal-delivery half of the steer act: guidance refused —
    // nothing to steer into — the armed prompt's words become their
    // own turn exactly as written. A prompt spelling `/clear` reaches
    // the conversation as the user's words, not as the command it
    // happens to spell: the session's history survives the delivery.
    use crate::message::{ContentBlock, TuiMessage};
    let mut subject = app();
    subject.push_message(TuiMessage::Assistant {
        blocks: vec![ContentBlock::Text {
            text: "history that must survive".to_string(),
        }],
        timestamp: chrono::Utc::now(),
        duration_ms: None,
    });
    subject.push_queued("/clear".to_string());
    subject
        .state
        .agent_running
        .store(true, std::sync::atomic::Ordering::SeqCst);
    subject.queue.queue_mode = QueueMode::Focused;
    subject.queue.queue_view = 0;
    assert!(subject.queue_focused_key(KeyEvent::new(KeyCode::Char('s'), KeyModifiers::NONE)));
    let QueueMode::Confirming { act, id } = subject.queue.queue_mode else {
        panic!("the steer ask armed");
    };
    assert!(subject.queue_confirm_key(
        KeyEvent::new(KeyCode::Char('y'), KeyModifiers::NONE),
        act,
        id
    ));
    assert_eq!(subject.queued_len(), 0, "the guided prompt left the queue");
    let delivered = subject.conversation.iter().any(|message| match message {
        TuiMessage::User { text, .. } => text == "/clear",
        _ => false,
    });
    assert!(
        delivered,
        "the slash-spelled prompt landed in the conversation as literal words"
    );
    assert!(
        subject.conversation.iter().any(|message| match message {
            TuiMessage::Assistant { blocks, .. } => blocks.iter().any(
                |block| matches!(block, ContentBlock::Text { text } if text.contains("survive"))
            ),
            _ => false,
        }),
        "the command it spelled never ran — the history stands"
    );
}

#[test]
fn a_steer_of_an_open_edit_delivers_the_saved_words_literally() {
    // The steer chord over an edit: the composer holds a saved
    // prompt's body, so retiring its slot does not make the words the
    // composer's own. A steer that finds nothing to steer into — the
    // run ended before a boundary could read the words — falls back to
    // the prompt's own turn, and that fallback delivers literally: a
    // body spelling `/clear` reaches the conversation as the user's
    // words, never as the command it spells.
    use crate::message::TuiMessage;
    let mut subject = app();
    subject.push_message(TuiMessage::System {
        text: "a row the session keeps".to_string(),
        timestamp: chrono::Utc::now(),
    });
    subject.push_queued("/clear".to_string());
    subject.queue.queue_mode = QueueMode::Focused;
    subject.queue.queue_view = 0;
    assert!(subject.queue_focused_key(KeyEvent::new(KeyCode::Char('e'), KeyModifiers::NONE)));
    assert!(
        matches!(subject.queue.queue_mode, QueueMode::Editing { .. }),
        "fixture premise: the edit stands open on the composer"
    );
    subject
        .state
        .agent_running
        .store(true, std::sync::atomic::Ordering::SeqCst);
    assert!(subject.steer_now(), "the steer chord takes the press");
    assert_eq!(
        subject.queued_len(),
        0,
        "the retired slot's words were delivered once"
    );
    assert!(
        subject.conversation.iter().any(|message| match message {
            TuiMessage::User { text, .. } => text == "/clear",
            _ => false,
        }),
        "the retired prompt's words land as the user's own"
    );
    assert!(
        subject.conversation.iter().any(|message| match message {
            TuiMessage::System { text, .. } => text == "a row the session keeps",
            _ => false,
        }),
        "the command the words spelled never ran — the history stands"
    );
}

#[test]
fn a_correction_with_no_driver_is_delivered_literally() {
    // The gone-arm of an edit commit on a host with no driver: the
    // run claimed the prompt while its body stood in the composer,
    // and nothing is left to take the correction. The corrected
    // wording is still a saved prompt's body, so the driver-less
    // fallback delivers the words rather than parsing them: a body
    // spelling `/clear` cannot clear the session in the very act of
    // being corrected.
    use crate::message::TuiMessage;
    let mut subject = app();
    subject.push_message(TuiMessage::System {
        text: "a row the session keeps".to_string(),
        timestamp: chrono::Utc::now(),
    });
    let id = subject.push_queued("/clear".to_string());
    subject.queue.queue_mode = QueueMode::Focused;
    subject.queue.queue_view = 0;
    assert!(subject.queue_focused_key(KeyEvent::new(KeyCode::Char('e'), KeyModifiers::NONE)));
    let _claimed = subject.remove_queued(id);
    assert_eq!(
        subject.queue_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
        Some(true),
        "the save chord reaches the open edit"
    );
    assert_eq!(
        subject.queued_len(),
        0,
        "the claimed slot's correction was delivered, not re-queued"
    );
    assert!(
        subject.conversation.iter().any(|message| match message {
            TuiMessage::User { text, .. } => text == "/clear",
            _ => false,
        }),
        "the corrected words land as the user's own"
    );
    assert!(
        subject.conversation.iter().any(|message| match message {
            TuiMessage::System { text, .. } => text == "a row the session keeps",
            _ => false,
        }),
        "the command the words spelled never ran — the history stands"
    );
}

#[test]
fn a_correction_the_refused_channel_hands_back_to_the_composer() {
    // The refused-send arm: a driver whose channel has gone silent
    // takes nothing, so the corrected words come back the way every
    // refused submit returns them — a notice naming the dead driver,
    // the words in the composer, and no transcript row for a turn
    // that never started.
    use crate::message::TuiMessage;
    let mut subject = app();
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    subject.host.submit_tx = Some(tx);
    drop(rx);
    subject.push_message(TuiMessage::System {
        text: "a row the session keeps".to_string(),
        timestamp: chrono::Utc::now(),
    });
    let id = subject.push_queued("the prompt that went out".to_string());
    subject.queue.queue_mode = QueueMode::Focused;
    subject.queue.queue_view = 0;
    assert!(subject.queue_focused_key(KeyEvent::new(KeyCode::Char('e'), KeyModifiers::NONE)));
    subject
        .composer
        .input
        .set_text("the corrected wording".to_string());
    let _claimed = subject.remove_queued(id);
    assert_eq!(
        subject.queue_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
        Some(true),
        "the save chord reaches the open edit"
    );
    assert_eq!(
        subject.queued_len(),
        0,
        "the refused send re-queued nothing"
    );
    assert!(
        subject.conversation.iter().all(|message| !matches!(
            message,
            TuiMessage::User { text, .. } if text == "the corrected wording"
        )),
        "no transcript row for words that never left"
    );
    assert_eq!(
        subject.composer.input.text(),
        "the corrected wording",
        "the words come back to the composer"
    );
    assert!(
        subject
            .notice_text()
            .as_deref()
            .is_some_and(|notice| notice.contains("the driver has gone")),
        "the notice names the dead driver"
    );
}

#[test]
fn an_edit_open_on_a_returned_task_saves_into_the_waiting_entry() {
    // The driver hands a task back to the queue when the `--skill` preload
    // cannot render, under the id it was claimed with. An edit opened on that
    // row before the refusal still names it afterwards, so the save rewrites
    // the returned entry: no correction goes out, and no obsolete copy of the
    // task stays queued behind a retry.
    let mut subject = app();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    subject.host.submit_tx = Some(tx);
    let id = subject.push_queued("fill the form".to_string());
    subject.queue.queue_mode = QueueMode::Focused;
    subject.queue.queue_view = 0;
    assert!(subject.queue_focused_key(KeyEvent::new(KeyCode::Char('e'), KeyModifiers::NONE)));
    subject
        .composer
        .input
        .set_text("the fixed wording".to_string());
    // The claim takes the entry out; the refused render hands it back under
    // the same id, which is what the driver's own return does.
    let claimed = subject
        .remove_queued(id)
        .expect("the claim takes the entry");
    assert_eq!(claimed, "fill the form");
    subject
        .state
        .queued
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .restore(id, claimed);
    assert_eq!(
        subject.queue_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
        Some(true),
        "the save chord reaches the open edit"
    );
    assert_eq!(
        subject.queued_at(0),
        Some((id, "the fixed wording".to_string())),
        "the returned task is the entry the save rewrote, under the id the edit named"
    );
    assert_eq!(subject.queued_len(), 1, "no obsolete copy stays queued");
    assert!(
        rx.try_recv().is_err(),
        "the save landed in the waiting entry — no correction went out"
    );
}

#[test]
fn the_cost_command_agrees_with_the_bar_at_an_odd_window() {
    // `/cost` reads the same snapshot the context bar draws from and
    // rounds it the same way, so the two figures a user can see side by
    // side never disagree.
    // The window is odd on purpose — an even split needs no rounding
    // and would hide the half-up the two computations must share — and
    // the usage crosses the window, the overshoot case where the old
    // clamped bar and the command's unclamped number parted ways.
    let mut subject = app();
    subject
        .state
        .context_window
        .store(3, std::sync::atomic::Ordering::SeqCst);
    subject
        .state
        .tokens
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .context_tokens = 7;
    subject.cost_command();
    let report = subject
        .conversation
        .iter()
        .rev()
        .find_map(|message| match message {
            TuiMessage::System { text, .. } if text.starts_with("Context: ") => Some(text.clone()),
            _ => None,
        })
        .expect("the cost report landed");
    let (bar_percent, bar_counts) = context_bar_readout(7, 3).expect("the bar reads a live window");
    let command_percent = report
        .strip_prefix("Context: 7 of 3 tokens used (")
        .and_then(|rest| rest.strip_suffix("% full)."))
        .unwrap_or_default();
    assert_eq!(
        command_percent,
        bar_percent.trim_end_matches('%'),
        "the command's percent and the bar's percent are the same figure: {report} vs \
         {bar_percent}/{bar_counts}"
    );
}

#[test]
fn an_empty_session_catalog_answers_with_a_notice() {
    // `/sessions` against a catalog with nothing in it says so on the
    // notice row — the user asked and deserves an answer, not a blank
    // screen — and seats no picker there is nothing to seat.
    let mut subject = app();
    subject.open_session_picker(Vec::new());
    assert_eq!(
        subject.notice_text().as_deref(),
        Some("no saved sessions yet — one is saved when its first prompt is sent"),
        "the empty catalog answers aloud"
    );
    assert!(
        subject.pickers.session_picker.is_none(),
        "no picker opens over an empty catalog"
    );
}

#[test]
fn the_queued_and_todo_sections_share_their_left_margin() {
    // The two standing panels above the composer are one family of
    // furniture: the QUEUED badge and the TODO badge sit at the same
    // column, and the queued prompt's rows start where the plan's rows
    // do. A section painted flush against its pane's edge while its
    // sibling insets reads as a stray strip, not a named region.
    use crate::todo_view::{TodoRow, TodoStatus};
    let mut subject = app();
    subject.plan.latest_todos = vec![TodoRow {
        id: "t1".to_string(),
        subject: "align the standing panels".to_string(),
        status: TodoStatus::InProgress,
    }];
    for text in ["first queued", "second queued"] {
        subject.push_queued(text.to_string());
    }
    let mut terminal = ratatui::Terminal::new(ratatui::backend::TestBackend::new(80, 24)).unwrap();
    terminal.draw(|frame| subject.render(frame)).unwrap();
    let buffer = terminal.backend().buffer();
    let first_marked_column = |row: u16| {
        (0..buffer.area.width).find(|&x| {
            buffer
                .cell((x, row))
                .is_some_and(|cell| cell.symbol() != " " && cell.symbol() != "")
        })
    };
    let todo_row = (0..buffer.area.height)
        .find(|&y| {
            (0..buffer.area.width).any(|x| {
                buffer.cell((x, y)).is_some_and(|cell| cell.symbol() == "T")
                    && buffer
                        .cell((x.saturating_add(1), y))
                        .is_some_and(|cell| cell.symbol() == "O")
            })
        })
        .expect("the TODO badge renders");
    let queued_row = (0..buffer.area.height)
        .find(|&y| {
            (0..buffer.area.width).any(|x| {
                buffer.cell((x, y)).is_some_and(|cell| cell.symbol() == "Q")
                    && buffer
                        .cell((x.saturating_add(1), y))
                        .is_some_and(|cell| cell.symbol() == "U")
            })
        })
        .expect("the QUEUED badge renders");
    assert_ne!(todo_row, queued_row, "the two badges are separate rows");
    assert_eq!(
        first_marked_column(todo_row),
        first_marked_column(queued_row),
        "the TODO and QUEUED badges sit at the same column"
    );
}

#[test]
fn a_strip_that_stands_down_clears_its_row_before_the_composer() {
    // The frame buffer is cumulative: a cell no widget repaints keeps
    // the previous frame's content. The pulse strip owns the spacer row
    // above the composer while the run lives, painting its bar as
    // foreground glyphs in the theme's strip color; the frame the run
    // ends it must clear the row, not merely stop painting it — the
    // last bar (or, after a theme switch, the previous palette's
    // glyphs) would otherwise stand beside the composer forever, a
    // leak every light theme wears visibly. Pinned on a direct
    // terminal, where no canvas walk exists to refill the row.
    let mut subject = app();
    subject.set_theme(Theme::by_name("github_light").unwrap());
    subject.push_message(TuiMessage::User {
        text: "hi".to_string(),
        timestamp: chrono::Utc::now(),
        steered: false,
        unsent: false,
    });
    subject
        .state
        .agent_running
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let mut terminal =
        ratatui::Terminal::new(ratatui::backend::TestBackend::new(80, 24)).expect("terminal");
    terminal.draw(|frame| subject.render(frame)).expect("draw");
    let strip_color = subject.theme.ui.primary;
    let strip_glyph = |symbol: &str| matches!(symbol, "\u{2500}" | "\u{2574}" | "\u{2576}");
    let strip_row = (0..24u16).find(|&y| {
        (0..80u16).any(|x| {
            terminal
                .backend()
                .buffer()
                .cell((x, y))
                .is_some_and(|cell| strip_glyph(cell.symbol()) && cell.fg == strip_color)
        })
    });
    let strip_row = strip_row.expect("the running strip paints its row's glyphs");
    subject
        .state
        .agent_running
        .store(false, std::sync::atomic::Ordering::SeqCst);
    terminal.draw(|frame| subject.render(frame)).expect("draw");
    let leftover: Vec<u16> = (0..80u16)
        .filter(|&x| {
            terminal
                .backend()
                .buffer()
                .cell((x, strip_row))
                .is_some_and(|cell| strip_glyph(cell.symbol()) && cell.fg == strip_color)
        })
        .collect();
    assert!(
        leftover.is_empty(),
        "the idle frame clears the strip's row {strip_row} — no bar lingers beside the composer: {leftover:?}"
    );
    let cleared = (0..80u16).all(|x| {
        terminal
            .backend()
            .buffer()
            .cell((x, strip_row))
            .is_some_and(|cell| cell.symbol() == " " && cell.fg == ratatui::style::Color::Reset)
    });
    assert!(
        cleared,
        "the stood-down row {strip_row} returns blank on a direct terminal"
    );
}

#[test]
fn a_boundary_mode_update_moves_the_display_without_the_file() {
    // A `/clear`'s fresh session falls back to the configured
    // default, and the display hears it over the update lane: the
    // live config moves, the file copy never does.
    let mut app = TuiApp::new(dch_config::DchConfig::default());
    app.apply_session_update(crate::queue::SessionUpdate::PermissionMode {
        mode: dch_config::PermissionMode::ReadOnly,
    });
    assert_eq!(
        app.config.runner.permission_mode,
        dch_config::PermissionMode::ReadOnly,
        "the display answers /mode for the mode actually in force"
    );
}

#[test]
fn a_detached_pin_survives_the_pane_being_resized_while_hidden() {
    let mut app = app();
    let tall = {
        let mut t = String::new();
        t.push_str("the oldest answer, with the anchor line in it");
        for i in 0..60 {
            let _ = write!(
                t,
                "\nolder row {i:02} — long enough to wrap at eighty columns, one line at a hundred and twenty"
            );
        }
        t
    };
    app.push_message(TuiMessage::User {
        text: "ask a thing".to_string(),
        timestamp: chrono::Utc::now(),
        steered: false,
        unsent: false,
    });
    app.push_message(TuiMessage::Assistant {
        blocks: vec![ContentBlock::Text { text: tall }],
        timestamp: chrono::Utc::now(),
        duration_ms: None,
    });

    let mut pane =
        ratatui::Terminal::new(ratatui::backend::TestBackend::new(80, 22)).expect("terminal");
    pane.draw(|frame| app.render(frame)).expect("draw");
    let total0 = app.pacing.last_layout_lines;
    let viewport0 = app.pacing.last_layout_viewport;
    assert!(
        total0 > viewport0 + 40,
        "the test needs a document well taller than the pane (total={total0}, pane={viewport0})"
    );
    for _ in 0..30 {
        app.scroll_the_wheel(true);
    }
    // One frame at the pane's own size seats the pin.
    pane.draw(|frame| app.render(frame)).expect("draw");
    let offset0 = app.scroll_offset();
    let pinned = top_text(&app).expect("the view's top is a baked row");
    assert!(
        offset0 >= 20,
        "the reader is well clear of the tail (offset {offset0})"
    );

    // Height alone: a taller pane for one frame, then the pane's own size.
    let mut taller =
        ratatui::Terminal::new(ratatui::backend::TestBackend::new(80, 30)).expect("terminal");
    taller.draw(|frame| app.render(frame)).expect("draw");
    pane.draw(|frame| app.render(frame)).expect("draw");
    assert_eq!(
        app.scroll_offset(),
        offset0,
        "a taller viewport and back restores the offset"
    );
    assert_eq!(
        top_text(&app).as_deref(),
        Some(pinned.as_str()),
        "the line under the reader is still the view's top row (height-only round trip)"
    );

    // Both ways: the hidden pane sized to the window — wider, so fewer
    // wrapped rows, and taller — then the pane's own size.
    let mut hidden =
        ratatui::Terminal::new(ratatui::backend::TestBackend::new(120, 50)).expect("terminal");
    hidden.draw(|frame| app.render(frame)).expect("draw");
    assert_eq!(
        app.scroll_offset(),
        0,
        "at the hidden size the document fits the viewport whole and the offset \
         saturates at zero — the pin must survive it"
    );
    pane.draw(|frame| app.render(frame)).expect("draw");
    assert_eq!(
        app.scroll_offset(),
        offset0,
        "the pane's own size restores the offset"
    );
    assert_eq!(
        top_text(&app).as_deref(),
        Some(pinned.as_str()),
        "the line under the reader is still the view's top row after the pane switch"
    );
}

#[test]
fn a_wheel_notch_while_the_pin_is_denied_moves_the_view_on_the_first_notch() {
    let mut app = app();
    let tall = {
        let mut t = String::new();
        t.push_str("the oldest answer, with the anchor line in it");
        for i in 0..60 {
            let _ = write!(
                t,
                "\nolder row {i:02} — long enough to wrap at eighty columns, one line at a hundred and twenty"
            );
        }
        t
    };
    app.push_message(TuiMessage::User {
        text: "ask a thing".to_string(),
        timestamp: chrono::Utc::now(),
        steered: false,
        unsent: false,
    });
    app.push_message(TuiMessage::Assistant {
        blocks: vec![ContentBlock::Text { text: tall }],
        timestamp: chrono::Utc::now(),
        duration_ms: None,
    });
    let mut pane =
        ratatui::Terminal::new(ratatui::backend::TestBackend::new(80, 22)).expect("terminal");
    pane.draw(|frame| app.render(frame)).expect("draw");
    for _ in 0..30 {
        app.scroll_the_wheel(true);
    }
    pane.draw(|frame| app.render(frame)).expect("draw");
    let offset0 = app.scroll_offset();
    let total0 = app.pacing.last_layout_lines;
    assert!(
        offset0 > 0,
        "the reader is clear of the tail (offset {offset0})"
    );

    // A pane tall enough that its viewport outgrows the offset: the
    // document still does not fit whole, but the range can no longer
    // reach the pin, so the frame denies it.
    let height = u16::try_from(22 + offset0 + 1).expect("a pane height fits a u16");
    let mut taller =
        ratatui::Terminal::new(ratatui::backend::TestBackend::new(80, height)).expect("terminal");
    taller.draw(|frame| app.render(frame)).expect("draw");
    let viewport1 = app.pacing.last_layout_viewport;
    assert!(
        total0 > viewport1,
        "the document still outgrows the taller pane (total {total0}, pane {viewport1})"
    );
    assert_eq!(
        app.scroll_offset(),
        0,
        "the taller pane cannot reach the pin: the offset saturates at zero"
    );
    let denied_top = top_text(&app).expect("the denied view has a baked top row");

    // One notch up at this size, then its frame: the view moves.
    app.scroll_the_wheel(true);
    taller.draw(|frame| app.render(frame)).expect("draw");
    assert_eq!(
        app.scroll_offset(),
        1,
        "the first notch moves the view one row — not a hidden pin"
    );
    assert_ne!(
        top_text(&app).as_deref(),
        Some(denied_top.as_str()),
        "the row at the top of the view changed on the first notch"
    );
}

#[test]
fn a_reshape_noted_after_a_denied_pin_moved_counts_against_the_visible_row() {
    let (mut app, call_id) = app_with_a_plan_block_mid_conversation(false);
    let mut pane =
        ratatui::Terminal::new(ratatui::backend::TestBackend::new(80, 22)).expect("terminal");
    pane.draw(|frame| app.render(frame)).expect("first draw");
    let block_rows = block_rows_of(&app, &call_id);
    let block_start = block_rows[0];
    assert_eq!(block_rows.len(), 1, "the block is folded to its summary");
    let total = app.pacing.last_layout_lines;
    let furniture = 22usize.saturating_sub(app.pacing.last_layout_viewport);
    // The pin remembered four rows under the summary, reached at the
    // small pane.
    let seat = block_start.saturating_add(4);
    seat_the_pin_at(&mut app, seat, &mut pane);

    // A pane whose viewport leaves the visible top one row above the
    // summary: the document still does not fit, but the range can no
    // longer reach the remembered pin.
    let height = u16::try_from(
        total
            .saturating_sub(block_start)
            .saturating_add(1 + furniture),
    )
    .expect("a pane height fits a u16");
    let mut taller =
        ratatui::Terminal::new(ratatui::backend::TestBackend::new(80, height)).expect("terminal");
    taller
        .draw(|frame| app.render(frame))
        .expect("the denying draw");
    assert_eq!(
        app.scroll_offset(),
        0,
        "the taller pane cannot reach the pin: the offset saturates at zero"
    );
    assert_eq!(
        top_row(&app),
        block_start - 1,
        "the view's top is the row above the summary, the summary on screen"
    );
    assert_eq!(
        app.scroll.anchored_row,
        Some(seat),
        "the pin is still remembered below the summary"
    );

    // One notch up — the row above the visible top — then the summary
    // opened, before one frame.
    let expected_line = app
        .bake
        .conversation_cache
        .get(block_start - 2)
        .map(ToString::to_string)
        .expect("the row two above the summary is baked");
    assert!(
        expected_line.contains("row above the block"),
        "the requested row is a plain line above the block: {expected_line:?}"
    );
    app.scroll_the_wheel(true);
    assert!(
        click_baked_row(&mut app, block_start),
        "the click lands on the summary"
    );
    taller
        .draw(|frame| app.render(frame))
        .expect("the opening draw");
    assert!(
        app.expansion.expanded_tools.contains(&call_id),
        "the click opened the block"
    );
    assert_eq!(
        top_row(&app),
        block_start - 2,
        "the notch lands one row above the visible top, the opened block below it"
    );
    assert_eq!(
        top_text(&app).as_deref(),
        Some(expected_line.as_str()),
        "and on the line the reader asked for"
    );
}

#[test]
fn a_notch_queued_as_the_range_shrinks_remembers_the_row_it_asked_for() {
    let (mut app, call_id) = app_with_a_plan_block_mid_conversation(false);
    push_plain_rows(&mut app, "trailing row", 60);
    let mut pane =
        ratatui::Terminal::new(ratatui::backend::TestBackend::new(80, 22)).expect("terminal");
    pane.draw(|frame| app.render(frame)).expect("first draw");
    let block_start = block_rows_of(&app, &call_id)[0];
    let total = app.pacing.last_layout_lines;
    let furniture = 22usize.saturating_sub(app.pacing.last_layout_viewport);
    // Well below the block, on a plain line, with room above for two
    // shrinking ranges.
    let seat = block_start.saturating_add(20);
    assert!(
        seat.saturating_add(10) < total.saturating_sub(app.pacing.last_layout_viewport),
        "the seat is reachable at the small pane (seat {seat}, total {total})"
    );
    seat_the_pin_at(&mut app, seat, &mut pane);
    let asked_for = seat - 6;
    let expected_line = app
        .bake
        .conversation_cache
        .get(asked_for)
        .map(ToString::to_string)
        .expect("the row the notch asks for is baked");
    assert!(
        expected_line.contains("working row"),
        "the requested row is a plain line: {expected_line:?}"
    );

    // A pane whose range stops five rows short of the seat: the view
    // shows that last row while the pin stays remembered at the seat.
    let denying = seat - 5;
    let height = u16::try_from(total - denying + furniture).expect("a height fits a u16");
    let mut taller =
        ratatui::Terminal::new(ratatui::backend::TestBackend::new(80, height)).expect("terminal");
    taller
        .draw(|frame| app.render(frame))
        .expect("the denying draw");
    assert_eq!(
        app.scroll_offset(),
        0,
        "the pin is denied: the offset saturates"
    );
    assert_eq!(
        top_row(&app),
        denying,
        "the view shows the range's last row"
    );
    assert_eq!(
        app.scroll.anchored_row,
        Some(seat),
        "the pin is remembered at the seat"
    );

    // One notch up, and a frame whose range stops five rows shorter still.
    let shortest = seat - 10;
    let height = u16::try_from(total - shortest + furniture).expect("a height fits a u16");
    let mut tallest =
        ratatui::Terminal::new(ratatui::backend::TestBackend::new(80, height)).expect("terminal");
    app.scroll_the_wheel(true);
    tallest
        .draw(|frame| app.render(frame))
        .expect("the shrinking draw");
    assert_eq!(
        app.scroll_offset(),
        0,
        "the requested row is beyond the new range: the offset saturates"
    );
    assert_eq!(
        top_row(&app),
        shortest,
        "the view shows the new range's last row, nothing further"
    );
    assert_eq!(
        app.scroll.anchored_row,
        Some(asked_for),
        "the pin remembers the row the notch asked for — one above the row the reader \
         saw — denied"
    );

    // The denying pane's own size reaches that row again.
    taller
        .draw(|frame| app.render(frame))
        .expect("the restoring draw");
    assert_eq!(
        top_row(&app),
        asked_for,
        "the pane's own size seats the view on the row the reader asked for"
    );
    assert_eq!(
        top_text(&app).as_deref(),
        Some(expected_line.as_str()),
        "and on that line"
    );
}

#[test]
fn a_fold_in_a_rewrapping_frame_keeps_the_pin_s_place_inside_its_unit() {
    let (mut app, call_id) = app_with_a_plan_block_mid_conversation(false);
    // A paragraph that wraps at eighty columns and fits one row at a
    // hundred and sixty, naming its line on both rows, with plain rows
    // after it so its second row is seatable.
    app.push_message(TuiMessage::Assistant {
        blocks: vec![ContentBlock::Text {
            text: "wrapped row 01 — a first part long enough that the wrap at eighty columns \
                   falls before the second naming; wrapped row 01 — tail"
                .to_string(),
        }],
        timestamp: chrono::Utc::now(),
        duration_ms: None,
    });
    let wrapped_index = app.conversation.len() - 1;
    push_plain_rows(&mut app, "trailing row", 40);
    arm_the_plan_block(&mut app, &call_id);
    let mut pane =
        ratatui::Terminal::new(ratatui::backend::TestBackend::new(80, 22)).expect("terminal");
    pane.draw(|frame| app.render(frame)).expect("first draw");
    let block = block_rows_of(&app, &call_id);
    let open_rows = block.len();
    assert!(
        open_rows > 1,
        "the plan block stands open at the first draw"
    );
    let segment = app.bake.message_ranges[wrapped_index].clone();
    assert_eq!(
        segment.len(),
        2,
        "the paragraph wraps to two rows at eighty columns ({segment:?})"
    );
    let second_row = segment.start + 1;
    let second_line = app
        .bake
        .conversation_cache
        .get(second_row)
        .map(ToString::to_string)
        .expect("the second row is baked");
    assert!(
        second_line.contains("tail"),
        "the second row carries the paragraph's tail: {second_line:?}"
    );
    seat_the_pin_at(&mut app, second_row, &mut pane);

    // One batch: a push folds the open block, and the frame draws wider.
    app.push_message(TuiMessage::Assistant {
        blocks: vec![ContentBlock::Text {
            text: "after the fold".to_string(),
        }],
        timestamp: chrono::Utc::now(),
        duration_ms: None,
    });
    let mut wider =
        ratatui::Terminal::new(ratatui::backend::TestBackend::new(160, 22)).expect("terminal");
    wider
        .draw(|frame| app.render(frame))
        .expect("the folding, rewrapping draw");
    assert!(
        !app.expansion.expanded_tools.contains(&call_id),
        "the push folded the block"
    );
    assert_eq!(
        app.bake.message_ranges.last().map(|range| range.len() - 1),
        Some(0),
        "the paragraph fits one row at the wider pane"
    );

    // The pane's own width: the second row is the view's top again.
    pane.draw(|frame| app.render(frame))
        .expect("the restoring draw");
    assert_eq!(
        top_text(&app).as_deref(),
        Some(second_line.as_str()),
        "the pane's own width restores the second row the reader sat on"
    );
    assert_eq!(
        top_row(&app),
        second_row - (open_rows - 1),
        "lifted by the open rows that left above it, and on its second row"
    );
}

#[test]
fn an_expansion_below_the_pin_leaves_it_where_the_fold_above_put_it() {
    let (mut app, call_id) = app_with_a_plan_block_mid_conversation(false);
    // A second call below the plan block, folded, with retained detail
    // a click expands.
    let below = "call_below".to_string();
    app.retain_tool_detail(
        &below,
        "{\"path\":\"x\"}",
        "detail one\ndetail two\ndetail three\ndetail four\ndetail five",
    );
    app.push_message(TuiMessage::Assistant {
        blocks: vec![ContentBlock::Tool {
            name: "Read".to_string(),
            call_id: below.clone(),
            input_preview: "x".to_string(),
            output_preview: "detail one".to_string(),
            retained_input: String::new(),
            success: true,
            elapsed_secs: 0.1,
        }],
        timestamp: chrono::Utc::now(),
        duration_ms: None,
    });
    push_plain_rows(&mut app, "after the summary", 20);
    arm_the_plan_block(&mut app, &call_id);
    let mut pane =
        ratatui::Terminal::new(ratatui::backend::TestBackend::new(80, 22)).expect("terminal");
    pane.draw(|frame| app.render(frame)).expect("first draw");
    let open_rows = block_rows_of(&app, &call_id).len();
    assert!(
        open_rows > 1,
        "the plan block stands open at the first draw"
    );
    let summary = block_rows_of(&app, &below);
    assert_eq!(summary.len(), 1, "the lower block is folded to its summary");
    let summary_row = summary[0];
    // The pin on the row above the summary, the summary on screen.
    let seat = summary_row - 1;
    seat_the_pin_at(&mut app, seat, &mut pane);
    let pinned_line = top_text(&app).expect("the pinned row is baked");

    // One batch: a push folds the open block above, a click opens the
    // summary below, then one frame.
    app.push_message(TuiMessage::Assistant {
        blocks: vec![ContentBlock::Text {
            text: "after the fold".to_string(),
        }],
        timestamp: chrono::Utc::now(),
        duration_ms: None,
    });
    assert!(
        click_baked_row(&mut app, summary_row),
        "the click lands on the summary"
    );
    pane.draw(|frame| app.render(frame))
        .expect("the one batching draw");
    assert!(
        !app.expansion.expanded_tools.contains(&call_id),
        "the push folded the block above"
    );
    assert!(
        app.expansion.expanded_tools.contains(&below),
        "the click opened the block below"
    );
    assert!(
        block_rows_of(&app, &below).len() > 1,
        "the lower block stands open"
    );
    assert_eq!(
        top_text(&app).as_deref(),
        Some(pinned_line.as_str()),
        "the pinned line stays the view's top row"
    );
    assert_eq!(
        top_row(&app),
        seat - (open_rows - 1),
        "lifted by the open rows that left above it, and by nothing below"
    );
}

#[test]
fn an_open_block_the_detail_cap_retires_costs_the_pin_only_the_rows_that_left() {
    let (mut app, call_id) = app_with_a_plan_block_mid_conversation(true);
    let mut pane =
        ratatui::Terminal::new(ratatui::backend::TestBackend::new(80, 22)).expect("terminal");
    pane.draw(|frame| app.render(frame)).expect("first draw");
    let block = block_rows_of(&app, &call_id);
    let open_rows = block.len();
    let block_end = *block.last().expect("the block baked rows");
    assert!(open_rows > 1, "the block stands open");
    let seat = block_end.saturating_add(3);
    seat_the_pin_at(&mut app, seat, &mut pane);
    let pinned_line = top_text(&app).expect("the pinned row is baked");

    // Graduations past the cap: the oldest entry — the block — retires.
    for i in 0..super::todos::TOOL_DETAIL_CAP {
        app.retain_tool_detail(&format!("filler-{i}"), "{\"x\":1}", "filler output");
    }
    assert!(
        !app.tools.tool_details.contains_key(&call_id),
        "the cap retired the block's detail"
    );
    assert!(
        !app.expansion.expanded_tools.contains(&call_id),
        "and its toggle state"
    );
    pane.draw(|frame| app.render(frame))
        .expect("the retiring draw");
    assert_eq!(
        top_text(&app).as_deref(),
        Some(pinned_line.as_str()),
        "the pinned line stays the view's top row"
    );
    assert_eq!(
        top_row(&app),
        seat - (open_rows - 1),
        "lifted by the open rows that left above it — all but the summary"
    );
    assert_eq!(
        block_rows_of(&app, &call_id).len(),
        1,
        "the retired block's one summary row is registered, measured by the settle"
    );
    let summary_row = block_rows_of(&app, &call_id)[0];
    assert!(
        !click_baked_row(&mut app, summary_row),
        "and no press resolves on it: nothing backs a toggle"
    );
}

#[test]
fn the_answer_keeps_its_identity_when_the_thinking_above_it_folds_in_a_rewrapping_frame() {
    let mut app = app();
    app.push_message(TuiMessage::Assistant {
        blocks: vec![
            ContentBlock::Thinking {
                text: "first thought\n\nsecond thought".to_string(),
                redacted: false,
                duration_ms: 1_200,
            },
            ContentBlock::Text {
                text: "answer line one".to_string(),
            },
        ],
        timestamp: chrono::Utc::now(),
        duration_ms: Some(3_400),
    });
    push_plain_rows(&mut app, "trailing row", 40);
    app.expansion.expanded_thinking.insert("m0b0".to_string());
    let mut pane =
        ratatui::Terminal::new(ratatui::backend::TestBackend::new(80, 22)).expect("terminal");
    pane.draw(|frame| app.render(frame)).expect("first draw");
    let blocks = &app.bake.message_units[0];
    assert_eq!(
        blocks.len(),
        3,
        "the message bakes thinking, answer, and duration blocks"
    );
    assert_eq!(
        blocks[0].len(),
        2,
        "the expanded thinking opens two paragraph units"
    );
    let thinking_start = blocks[0][0];
    let answer_start = blocks[1][0];
    let answer_line = app
        .bake
        .conversation_cache
        .get(answer_start)
        .map(ToString::to_string)
        .expect("the answer's first row is baked");
    assert!(
        answer_line.contains("answer line one"),
        "the answer's row is where the indexes say: {answer_line:?}"
    );
    // On the thinking, its first row the view's top.
    seat_the_pin_at(&mut app, thinking_start, &mut pane);

    // One batch: the thinking folds by a click, the reader wheels down
    // onto the answer, and the frame draws wider.
    let view = app.pointer.last_view.expect("a frame has been drawn");
    let screen_row = u16::try_from(view.area.y as usize + thinking_start.saturating_sub(view.skip))
        .expect("the thinking row is on screen");
    assert!(
        app.toggle_thinking_at(view.area.x.saturating_add(1), screen_row),
        "the click lands on the thinking"
    );
    for _ in 0..(answer_start - thinking_start) {
        app.scroll_the_wheel(false);
    }
    let mut wider =
        ratatui::Terminal::new(ratatui::backend::TestBackend::new(100, 22)).expect("terminal");
    wider
        .draw(|frame| app.render(frame))
        .expect("the folding, rewrapping draw");
    assert!(
        app.expansion.expanded_thinking.is_empty(),
        "the click folded the thinking"
    );
    assert_eq!(
        app.bake.message_units[0][0].len(),
        1,
        "the folded thinking opens one unit"
    );
    assert_eq!(
        top_text(&app).as_deref(),
        Some(answer_line.as_str()),
        "the view lands on the answer, not on the row its old flat index names"
    );
}

#[test]
fn a_hidden_thinking_block_keeps_its_slot_and_indexes_no_rows() {
    let mut app = app();
    app.push_message(TuiMessage::Assistant {
        blocks: vec![
            ContentBlock::Thinking {
                text: "first thought\n\nsecond thought".to_string(),
                redacted: false,
                duration_ms: 1_200,
            },
            ContentBlock::Text {
                text: "answer line one".to_string(),
            },
        ],
        timestamp: chrono::Utc::now(),
        duration_ms: None,
    });
    app.expansion.expanded_thinking.insert("m0b0".to_string());
    app.set_verbosity(dch_config::Verbosity::Quiet);
    let mut pane =
        ratatui::Terminal::new(ratatui::backend::TestBackend::new(80, 22)).expect("terminal");
    pane.draw(|frame| app.render(frame))
        .expect("the quiet draw");
    let blocks = &app.bake.message_units[0];
    assert_eq!(
        blocks.len(),
        2,
        "the hidden block keeps its slot beside the answer: {blocks:?}"
    );
    let range = app
        .bake
        .message_ranges
        .first()
        .cloned()
        .expect("the message ranges over rows");
    assert_eq!(
        blocks[0],
        vec![range.start],
        "the hidden block is one unit at the message's start, with no rows"
    );
    assert!(
        app.bake.thinking_summary_lines.is_empty(),
        "no row is indexed under a thinking key: {:?}",
        app.bake.thinking_summary_lines
    );
    assert!(
        app.bake.block_rows("m0b0", None).is_empty(),
        "the key names no row while hidden"
    );
    let rows = texts_of(&app.bake.conversation_cache);
    assert_eq!(rows.len(), 1, "the answer alone is baked: {rows:?}");
    app.set_verbosity(dch_config::Verbosity::Normal);
    pane.draw(|frame| app.render(frame))
        .expect("the normal draw");
    let restored = app.bake.block_rows("m0b0", None);
    assert!(
        restored.len() > 1,
        "back in Normal the section stands as it was opened — its fold row and body: {restored:?}"
    );
    assert_eq!(
        app.bake.message_units[0][0].len(),
        2,
        "and opens its two paragraph units again"
    );
}

#[test]
fn a_reasoning_only_reply_renders_nothing_and_leaves_no_gap() {
    let mut app = app();
    app.push_message(TuiMessage::Assistant {
        blocks: vec![ContentBlock::Thinking {
            text: "only reasoning here".to_string(),
            redacted: false,
            duration_ms: 900,
        }],
        timestamp: chrono::Utc::now(),
        duration_ms: None,
    });
    app.push_message(TuiMessage::Assistant {
        blocks: vec![ContentBlock::Text {
            text: "the reply that follows".to_string(),
        }],
        timestamp: chrono::Utc::now(),
        duration_ms: None,
    });
    app.set_verbosity(dch_config::Verbosity::Quiet);
    let mut pane =
        ratatui::Terminal::new(ratatui::backend::TestBackend::new(80, 22)).expect("terminal");
    pane.draw(|frame| app.render(frame))
        .expect("the quiet draw");
    let ranges = &app.bake.message_ranges;
    assert_eq!(
        ranges.len(),
        2,
        "both messages keep their range: {ranges:?}"
    );
    assert!(
        ranges[0].is_empty(),
        "the reasoning-only message ranges over no row: {ranges:?}"
    );
    let rows = texts_of(&app.bake.conversation_cache);
    assert_eq!(
        rows.len(),
        1,
        "no row and no separator stands where the reasoning was: {rows:?}"
    );
    assert!(
        rows[0].contains("the reply that follows"),
        "the next reply is the only row: {rows:?}"
    );
}

#[test]
fn a_detached_view_on_a_thinking_summary_returns_to_it_from_quiet() {
    // The reader pins the view on a thinking summary and switches to Quiet:
    // the summary's rows leave, the view holds where it can, and the pin's
    // identity — the block the reader chose — must stand through the hide,
    // so the way back to Normal lands on the summary again, not on whatever
    // row the hidden block's fallback happened to name.
    let mut app = app();
    app.push_message(TuiMessage::Assistant {
        blocks: vec![
            ContentBlock::Thinking {
                text: "first thought\n\nsecond thought".to_string(),
                redacted: false,
                duration_ms: 1_200,
            },
            ContentBlock::Text {
                text: "the answer below the summary".to_string(),
            },
        ],
        timestamp: chrono::Utc::now(),
        duration_ms: None,
    });
    push_plain_rows(&mut app, "trailing row", 40);
    app.expansion.expanded_thinking.insert("m0b0".to_string());
    let mut pane =
        ratatui::Terminal::new(ratatui::backend::TestBackend::new(80, 22)).expect("terminal");
    pane.draw(|frame| app.render(frame)).expect("first draw");
    let summary_start = app.bake.message_units[0][0][0];
    let summary_line = app.bake.conversation_cache[summary_start].to_string();
    assert!(
        summary_line.contains("Thinking"),
        "the summary's row is where the indexes say: {summary_line:?}"
    );
    seat_the_pin_at(&mut app, summary_start, &mut pane);
    app.set_verbosity(dch_config::Verbosity::Quiet);
    pane.draw(|frame| app.render(frame))
        .expect("the quiet draw");
    assert!(
        !app.scroll.stick.follows(),
        "the switch leaves a detached view detached"
    );
    app.set_verbosity(dch_config::Verbosity::Normal);
    pane.draw(|frame| app.render(frame))
        .expect("the normal draw");
    assert!(
        !app.scroll.stick.follows(),
        "and the way back leaves it detached too"
    );
    assert_eq!(
        top_text(&app).as_deref(),
        Some(summary_line.as_str()),
        "the way back returns to the summary the reader pinned, the identity kept through \
         the hide: {:?}",
        top_text(&app)
    );
}

#[test]
fn a_detached_view_keeps_its_top_row_when_quiet_removes_the_thinking_above_it() {
    let mut app = app();
    app.push_message(TuiMessage::Assistant {
        blocks: vec![
            ContentBlock::Thinking {
                text: "first thought\n\nsecond thought".to_string(),
                redacted: false,
                duration_ms: 1_200,
            },
            ContentBlock::Text {
                text: "the pinned answer line".to_string(),
            },
        ],
        timestamp: chrono::Utc::now(),
        duration_ms: None,
    });
    push_plain_rows(&mut app, "trailing row", 40);
    app.expansion.expanded_thinking.insert("m0b0".to_string());
    let mut pane =
        ratatui::Terminal::new(ratatui::backend::TestBackend::new(80, 22)).expect("terminal");
    pane.draw(|frame| app.render(frame)).expect("first draw");
    let answer_start = app.bake.message_units[0][1][0];
    let answer_line = app.bake.conversation_cache[answer_start].to_string();
    assert!(
        answer_line.contains("the pinned answer line"),
        "the answer's row is where the indexes say: {answer_line:?}"
    );
    seat_the_pin_at(&mut app, answer_start, &mut pane);
    app.set_verbosity(dch_config::Verbosity::Quiet);
    pane.draw(|frame| app.render(frame))
        .expect("the quiet draw");
    assert!(
        !app.scroll.stick.follows(),
        "the switch leaves a detached view detached"
    );
    assert_eq!(
        top_text(&app).as_deref(),
        Some(answer_line.as_str()),
        "the thinking rows that left above the pin took the pin with them"
    );
    app.set_verbosity(dch_config::Verbosity::Normal);
    pane.draw(|frame| app.render(frame))
        .expect("the normal draw");
    assert!(
        !app.scroll.stick.follows(),
        "and the way back leaves it detached too"
    );
    assert_eq!(
        top_text(&app).as_deref(),
        Some(answer_line.as_str()),
        "the way back has no thinking line to note, so the switch carries the \
         pin's identity down past the restored rows: {:?}",
        top_text(&app)
    );
}

#[test]
fn a_detached_view_keeps_its_thinking_pin_across_a_second_quiet_frame() {
    // The first Quiet frame keeps the pin on a hidden thinking section and
    // shows the answer beneath it. A second same-width frame has no switch
    // to note, and used to name the answer it showed as the pin; the way
    // back to Normal then opened on the answer. The section's identity
    // stands on every Quiet frame while the reader has not moved.
    let mut app = app();
    app.push_message(TuiMessage::Assistant {
        blocks: vec![
            ContentBlock::Thinking {
                text: "first thought\n\nsecond thought".to_string(),
                redacted: false,
                duration_ms: 1_200,
            },
            ContentBlock::Text {
                text: "the answer below the summary".to_string(),
            },
        ],
        timestamp: chrono::Utc::now(),
        duration_ms: None,
    });
    push_plain_rows(&mut app, "trailing row", 40);
    app.expansion.expanded_thinking.insert("m0b0".to_string());
    let mut pane =
        ratatui::Terminal::new(ratatui::backend::TestBackend::new(80, 22)).expect("terminal");
    pane.draw(|frame| app.render(frame)).expect("first draw");
    let summary_start = app.bake.message_units[0][0][0];
    let summary_line = app.bake.conversation_cache[summary_start].to_string();
    assert!(
        summary_line.contains("Thinking"),
        "the summary's row is where the indexes say: {summary_line:?}"
    );
    seat_the_pin_at(&mut app, summary_start, &mut pane);
    app.set_verbosity(dch_config::Verbosity::Quiet);
    pane.draw(|frame| app.render(frame))
        .expect("the quiet draw");
    pane.draw(|frame| app.render(frame))
        .expect("a second quiet frame, same width, no scroll");
    app.set_verbosity(dch_config::Verbosity::Normal);
    pane.draw(|frame| app.render(frame))
        .expect("the normal draw");
    assert!(
        !app.scroll.stick.follows(),
        "and the way back leaves it detached too"
    );
    assert_eq!(
        top_text(&app).as_deref(),
        Some(summary_line.as_str()),
        "the pin's identity stood through the second Quiet frame: {:?}",
        top_text(&app)
    );
}

#[test]
fn a_detached_view_wheeled_onto_a_thinking_header_keeps_it_through_quiet() {
    // Seated on a thinking section's second row, the reader wheels one
    // notch up onto its header and switches to Quiet before the next draw:
    // the header the notch asked for is hidden by then, and the frame
    // shows the answer where it stood. The header's identity is kept for
    // the reader, and the way back to Normal opens on the header.
    let mut app = app();
    app.push_message(TuiMessage::Assistant {
        blocks: vec![
            ContentBlock::Thinking {
                text: "first thought\n\nsecond thought".to_string(),
                redacted: false,
                duration_ms: 1_200,
            },
            ContentBlock::Text {
                text: "the answer below the summary".to_string(),
            },
        ],
        timestamp: chrono::Utc::now(),
        duration_ms: None,
    });
    push_plain_rows(&mut app, "trailing row", 40);
    app.expansion.expanded_thinking.insert("m0b0".to_string());
    let mut pane =
        ratatui::Terminal::new(ratatui::backend::TestBackend::new(80, 22)).expect("terminal");
    pane.draw(|frame| app.render(frame)).expect("first draw");
    let summary_start = app.bake.message_units[0][0][0];
    let summary_line = app.bake.conversation_cache[summary_start].to_string();
    assert!(
        summary_line.contains("Thinking"),
        "the summary's row is where the indexes say: {summary_line:?}"
    );
    assert!(
        app.bake
            .block_rows("m0b0", None)
            .contains(&(summary_start + 1)),
        "the fixture: the row under the header is the section's own: {:?}",
        app.bake.block_rows("m0b0", None)
    );
    seat_the_pin_at(&mut app, summary_start + 1, &mut pane);
    app.scroll_the_wheel(true);
    app.set_verbosity(dch_config::Verbosity::Quiet);
    pane.draw(|frame| app.render(frame))
        .expect("the notch and the switch land in one frame");
    assert!(
        !app.scroll.stick.follows(),
        "the switch leaves a detached view detached"
    );
    app.set_verbosity(dch_config::Verbosity::Normal);
    pane.draw(|frame| app.render(frame))
        .expect("the normal draw");
    assert_eq!(
        top_text(&app).as_deref(),
        Some(summary_line.as_str()),
        "the way back opens on the header the reader wheeled onto, not on the answer Quiet \
         showed in its place: {:?}",
        top_text(&app)
    );
}

#[test]
fn each_occurrence_of_a_retried_call_is_measured_on_its_own() {
    let mut app = app();
    push_plain_rows(&mut app, "row above", 15);
    let retried = "retried".to_string();
    app.retain_tool_detail(
        &retried,
        "{\"x\":1}",
        "detail one\ndetail two\ndetail three\ndetail four\ndetail five",
    );
    let attempt = |call_id: &str| TuiMessage::Assistant {
        blocks: vec![ContentBlock::Tool {
            name: "Read".to_string(),
            call_id: call_id.to_string(),
            input_preview: "x".to_string(),
            output_preview: "detail one".to_string(),
            retained_input: String::new(),
            success: true,
            elapsed_secs: 0.1,
        }],
        timestamp: chrono::Utc::now(),
        duration_ms: None,
    };
    app.push_message(attempt(&retried));
    push_plain_rows(&mut app, "row between", 6);
    app.push_message(attempt(&retried));
    push_plain_rows(&mut app, "row below", 30);
    let mut pane =
        ratatui::Terminal::new(ratatui::backend::TestBackend::new(80, 22)).expect("terminal");
    pane.draw(|frame| app.render(frame)).expect("first draw");
    let rows = block_rows_of(&app, &retried);
    assert_eq!(
        rows.len(),
        2,
        "both attempts render a folded summary: {rows:?}"
    );
    let (upper, lower) = (rows[0], rows[1]);
    // Between the two: the upper's growth lands above the pin, the
    // lower's below it, and the lower is on screen to open.
    let seat = upper + 2;
    assert!(seat < lower, "the seat sits between the two summaries");
    seat_the_pin_at(&mut app, seat, &mut pane);
    let pinned_line = top_text(&app).expect("the pinned row is baked");

    assert!(
        click_baked_row(&mut app, lower),
        "the click lands on the lower summary"
    );
    pane.draw(|frame| app.render(frame))
        .expect("the opening draw");
    assert_eq!(
        block_rows_of(&app, &retried).len(),
        20,
        "the one toggle opened both occurrences"
    );
    assert_eq!(
        top_text(&app).as_deref(),
        Some(pinned_line.as_str()),
        "the pinned line stays the view's top row: the upper's growth moved the pin, the \
         lower's moved nothing"
    );
}

#[test]
fn a_summary_attached_to_a_compaction_notice_above_the_pin_leaves_the_pinned_line_in_place() {
    let mut app = app();
    push_plain_rows(&mut app, "row above", 10);
    let notice = app.conversation.len();
    app.push_message(TuiMessage::Compacted {
        tokens_before: 10,
        tokens_after: 5,
        reason: "manual".to_string(),
        evicted: 3,
        duration_ms: 100,
        compactor: Some("structured".to_string()),
        compression_ratio: Some(2.0),
        summary: None,
        timestamp: chrono::Utc::now(),
    });
    push_plain_rows(&mut app, "row below", 30);
    // The notice stands expanded: a collapsed row takes no summary, so
    // the growth the pin must survive is the expansion's alone.
    app.expansion
        .expanded_compactions
        .insert(format!("m{notice}"));
    let mut pane =
        ratatui::Terminal::new(ratatui::backend::TestBackend::new(80, 22)).expect("terminal");
    pane.draw(|frame| app.render(frame)).expect("first draw");
    let key = format!("m{notice}");
    let notice_rows = |app: &TuiApp| -> Vec<usize> {
        let mut rows: Vec<usize> = app
            .bake
            .compaction_summary_lines
            .iter()
            .filter(|(_, id)| id.as_str() == key)
            .map(|(row, _)| *row)
            .collect();
        rows.sort_unstable();
        rows
    };
    let rows = notice_rows(&app);
    let before = rows.len();
    assert!(
        before > 1,
        "an expanded notice renders the pass's facts without a summary: {rows:?}"
    );
    let seat = rows[rows.len().saturating_sub(1)] + 3;
    seat_the_pin_at(&mut app, seat, &mut pane);
    let pinned_line = top_text(&app).expect("the pinned row is baked");

    // The published summary lands on the notice after the frame that
    // first rendered it.
    app.attach_compaction_summary(
        notice,
        "Compacted at the manual pass: the key facts and the decisions were kept in the head, \
         and the rest of the transcript was evicted."
            .to_string(),
    );
    pane.draw(|frame| app.render(frame))
        .expect("the attaching draw");
    let after = notice_rows(&app);
    assert!(
        after.len() > before,
        "the attached summary adds the expansion's body rows: {before} became {after:?}"
    );
    assert_eq!(
        top_text(&app).as_deref(),
        Some(pinned_line.as_str()),
        "the pinned line stays the view's top row"
    );
    assert_eq!(
        top_row(&app),
        seat + after.len().saturating_sub(before),
        "lifted by the rows the notice gained above it"
    );
}

#[test]
fn a_summary_attached_to_a_collapsed_notice_adds_no_row() {
    // The collapsed row is one row whether or not the pass left a
    // summary, so a late-attached summary moves nothing below a
    // collapsed notice — the growth the pin above guards is the
    // expansion's alone.
    let mut app = app();
    push_plain_rows(&mut app, "row above", 10);
    let notice = app.conversation.len();
    app.push_message(TuiMessage::Compacted {
        tokens_before: 10,
        tokens_after: 5,
        reason: "manual".to_string(),
        evicted: 3,
        duration_ms: 100,
        compactor: Some("structured".to_string()),
        compression_ratio: Some(2.0),
        summary: None,
        timestamp: chrono::Utc::now(),
    });
    push_plain_rows(&mut app, "row below", 30);
    let mut pane =
        ratatui::Terminal::new(ratatui::backend::TestBackend::new(80, 22)).expect("terminal");
    pane.draw(|frame| app.render(frame)).expect("first draw");
    let key = format!("m{notice}");
    let count = |app: &TuiApp| -> usize {
        app.bake
            .compaction_summary_lines
            .iter()
            .filter(|(_, id)| id.as_str() == key)
            .count()
    };
    assert_eq!(count(&app), 1, "a summary-less notice renders one row");
    app.attach_compaction_summary(notice, "the pass kept the decisions".to_string());
    pane.draw(|frame| app.render(frame))
        .expect("the attaching draw");
    assert_eq!(
        count(&app),
        1,
        "the attached summary adds nothing to a collapsed notice"
    );
}

#[test]
fn a_prompt_claimed_right_after_a_settled_pass_lands_after_the_compaction_row() {
    // Two queues, one order. The observer queued the pass's row, then
    // the driver claimed the prompt that had waited behind it — the
    // draws from the shared counter say so — and the conversation must
    // read that way: the Compacted row, the prompt under it. The drain
    // lands sent prompts ahead of compaction events as a rule, so the
    // draws are what keeps the two in the order they happened.
    let mut app = app();
    let pass = app
        .state
        .compaction_passes
        .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
        .saturating_add(1);
    let seq_pass = app
        .state
        .event_seq
        .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    let seq_sent = app
        .state
        .event_seq
        .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    assert!(seq_pass < seq_sent, "the pass was queued first");
    app.state
        .compactions
        .lock()
        .expect("the compaction lock")
        .push(CompactionEvent {
            boundary: 0,
            pass,
            seq: seq_pass,
            record: compacted_row("manual"),
        });
    app.state
        .graduations
        .lock()
        .expect("the graduation lock")
        .push(crate::observer::Graduation::Sent {
            text: "claimed behind the pass".to_string(),
            steered: false,
            session: None,
            boundary: 0,
            seq: seq_sent,
        });
    app.drain_shared_state();
    let kinds = |app: &TuiApp| -> Vec<&'static str> {
        app.conversation()
            .iter()
            .map(|message| match message {
                TuiMessage::Compacted { .. } => "compacted",
                TuiMessage::User { .. } => "user",
                _ => "other",
            })
            .collect()
    };
    assert_eq!(
        kinds(&app),
        vec!["compacted", "user"],
        "the row lands first, the prompt under it"
    );

    // The other way round — a pass queued after a claim lands after it,
    // as an automatic pass between turns does.
    let seq_sent = app
        .state
        .event_seq
        .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    let seq_pass = app
        .state
        .event_seq
        .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    app.state
        .graduations
        .lock()
        .expect("the graduation lock")
        .push(crate::observer::Graduation::Sent {
            text: "claimed before the pass".to_string(),
            steered: false,
            session: None,
            boundary: 0,
            seq: seq_sent,
        });
    app.state
        .compactions
        .lock()
        .expect("the compaction lock")
        .push(CompactionEvent {
            boundary: 0,
            pass: pass.saturating_add(1),
            seq: seq_pass,
            record: compacted_row("threshold exceeded"),
        });
    app.drain_shared_state();
    assert_eq!(
        kinds(&app),
        vec!["compacted", "user", "user", "compacted"],
        "a pass queued after the claim lands after it"
    );
}

#[test]
fn a_thinking_section_folding_above_the_pin_leaves_the_pinned_line_in_place() {
    // A thinking section's key names no message: the note's rows are read
    // across the whole bake, the way a compaction notice's are.
    let mut app = app();
    app.push_message(TuiMessage::Assistant {
        blocks: vec![
            ContentBlock::Thinking {
                text: "first thought\n\nsecond thought".to_string(),
                redacted: false,
                duration_ms: 1_200,
            },
            ContentBlock::Text {
                text: "the answer".to_string(),
            },
        ],
        timestamp: chrono::Utc::now(),
        duration_ms: None,
    });
    push_plain_rows(&mut app, "row below", 30);
    app.expansion.expanded_thinking.insert("m0b0".to_string());
    let mut pane =
        ratatui::Terminal::new(ratatui::backend::TestBackend::new(80, 22)).expect("terminal");
    pane.draw(|frame| app.render(frame)).expect("first draw");
    let open: Vec<usize> = {
        let mut rows: Vec<usize> = app
            .bake
            .thinking_summary_lines
            .iter()
            .filter(|(_, id)| id.as_str() == "m0b0")
            .map(|(row, _)| *row)
            .collect();
        rows.sort_unstable();
        rows
    };
    assert!(open.len() > 1, "the thinking stands open");
    let seat = open[open.len() - 1] + 3;
    seat_the_pin_at(&mut app, seat, &mut pane);
    let pinned_line = top_text(&app).expect("the pinned row is baked");

    // The section folds the way its toggle folds it, before the next frame.
    app.expansion.expanded_thinking.remove("m0b0");
    app.note_block_reshape("m0b0");
    app.bake.conversation_generation = app.bake.conversation_generation.saturating_add(1);
    app.bake.rebake_whole(BakeCause::Fold);
    pane.draw(|frame| app.render(frame))
        .expect("the folding draw");
    assert_eq!(
        top_text(&app).as_deref(),
        Some(pinned_line.as_str()),
        "the pinned line stays the view's top row"
    );
    assert_eq!(
        top_row(&app),
        seat - (open.len() - 1),
        "lifted by the open rows that left above it"
    );
}

#[test]
fn a_block_closed_and_reopened_before_a_rewrapping_frame_keeps_the_pin_s_place_inside_its_unit() {
    // An open tool block whose detail wraps at eighty columns, the pin on
    // its last wrapped row. Clicking the pinned row shuts the block and
    // clicking it again opens it, both before a frame that draws wider:
    // the shape the frame finds is the one it left, so the pin keeps its
    // place inside its unit, and the pane's own width restores the row.
    let mut app = app();
    push_plain_rows(&mut app, "row above", 10);
    let call_id = "call_wrapped".to_string();
    let detail = (0..3)
        .map(|i| {
            format!(
                "detail line {i} — long enough that the wrap at eighty columns falls before its \
                 second naming, two rows there and one at a hundred and sixty; detail line {i} — tail"
            )
        })
        .collect::<Vec<_>>()
        .join("\n");
    app.retain_tool_detail(&call_id, "{\"path\":\"x\"}", &detail);
    app.expansion.expanded_tools.insert(call_id.clone());
    app.push_message(TuiMessage::Assistant {
        blocks: vec![ContentBlock::Tool {
            name: "Read".to_string(),
            call_id: call_id.clone(),
            input_preview: "x".to_string(),
            output_preview: "detail line 0".to_string(),
            retained_input: String::new(),
            success: true,
            elapsed_secs: 0.1,
        }],
        timestamp: chrono::Utc::now(),
        duration_ms: None,
    });
    push_plain_rows(&mut app, "row below", 30);
    let mut pane =
        ratatui::Terminal::new(ratatui::backend::TestBackend::new(80, 22)).expect("terminal");
    pane.draw(|frame| app.render(frame)).expect("first draw");
    let rows = block_rows_of(&app, &call_id);
    assert!(
        rows.len() >= 7,
        "the summary and three wrapped detail lines at eighty columns: {rows:?}"
    );
    // The last detail line's wrapped tail — the row its second naming sits on.
    let seat = rows
        .iter()
        .rev()
        .copied()
        .find(|row| {
            app.bake
                .conversation_cache
                .get(*row)
                .is_some_and(|line| line.to_string().contains("detail line 2 — tail"))
        })
        .expect("the last detail line's tail is a baked row");
    let expected_line = app
        .bake
        .conversation_cache
        .get(seat)
        .map(ToString::to_string)
        .expect("the pinned row is baked");
    seat_the_pin_at(&mut app, seat, &mut pane);

    // Shut and open the block before the frame, by its pinned row.
    assert!(
        click_baked_row(&mut app, seat),
        "the first click lands on the block"
    );
    assert!(
        !app.expansion.expanded_tools.contains(&call_id),
        "the block is shut"
    );
    assert!(
        click_baked_row(&mut app, seat),
        "the second click lands on the block"
    );
    assert!(
        app.expansion.expanded_tools.contains(&call_id),
        "the block is open again, the shape the frame will find unchanged"
    );
    let mut wider =
        ratatui::Terminal::new(ratatui::backend::TestBackend::new(160, 22)).expect("terminal");
    wider
        .draw(|frame| app.render(frame))
        .expect("the rewrapping draw");
    assert!(
        block_rows_of(&app, &call_id).len() < rows.len(),
        "the detail wraps to fewer rows at the wider pane"
    );

    pane.draw(|frame| app.render(frame))
        .expect("the restoring draw");
    assert_eq!(
        top_text(&app).as_deref(),
        Some(expected_line.as_str()),
        "the pane's own width restores the row inside its unit the reader sat on"
    );
}

#[test]
fn a_notch_and_a_resize_in_one_frame_keep_the_requested_row_inside_its_unit() {
    // A paragraph that wraps to two rows at eighty columns and one at a
    // hundred and sixty. The reader sits on its first row, wheels down
    // onto its second, and the frame draws wider: the requested row's
    // place is read in the old layout and mapped onto the new — one row
    // — and the identity stored must stay the requested row's, in the old
    // unit's terms, so the pane's own width restores the second row.
    let mut app = app();
    push_plain_rows(&mut app, "row above", 20);
    app.push_message(TuiMessage::Assistant {
        blocks: vec![ContentBlock::Text {
            text: "wrapped row 01 — a first part long enough that the wrap at eighty columns \
                   falls before the second naming; wrapped row 01 — tail"
                .to_string(),
        }],
        timestamp: chrono::Utc::now(),
        duration_ms: None,
    });
    let wrapped_index = app.conversation.len() - 1;
    push_plain_rows(&mut app, "row below", 40);
    let mut pane =
        ratatui::Terminal::new(ratatui::backend::TestBackend::new(80, 22)).expect("terminal");
    pane.draw(|frame| app.render(frame)).expect("first draw");
    let segment = app.bake.message_ranges[wrapped_index].clone();
    assert_eq!(
        segment.len(),
        2,
        "the paragraph wraps to two rows: {segment:?}"
    );
    let second_line = app
        .bake
        .conversation_cache
        .get(segment.start + 1)
        .map(ToString::to_string)
        .expect("the second row is baked");
    assert!(
        second_line.contains("tail"),
        "the second row carries the tail: {second_line:?}"
    );
    seat_the_pin_at(&mut app, segment.start, &mut pane);

    // One batch: a notch down onto the second row, and a wider frame.
    app.scroll_the_wheel(false);
    let mut wider =
        ratatui::Terminal::new(ratatui::backend::TestBackend::new(160, 22)).expect("terminal");
    wider
        .draw(|frame| app.render(frame))
        .expect("the rewrapping draw");
    assert!(
        top_text(&app).is_some_and(|line| line.contains("wrapped row 01")),
        "the wider frame lands on the paragraph, its two rows now one: {:?}",
        top_text(&app)
    );

    // The pane's own width: the second row is the view's top again.
    pane.draw(|frame| app.render(frame))
        .expect("the restoring draw");
    assert_eq!(
        top_text(&app).as_deref(),
        Some(second_line.as_str()),
        "the requested second row, not the first row the mapping rounded to"
    );
}

#[test]
fn a_replaced_transcript_takes_the_scroll_s_layout_bound_state_with_it() {
    // Detached, with a reshape note standing, an identity stored, and a kept
    // layout: all three name rows and messages of the transcript that
    // stands. A transcript replaced wholesale takes them with it, the way
    // it takes the index-keyed expansions.
    let (mut app, call_id) = app_with_a_plan_block_mid_conversation(true);
    let mut pane =
        ratatui::Terminal::new(ratatui::backend::TestBackend::new(80, 22)).expect("terminal");
    pane.draw(|frame| app.render(frame)).expect("first draw");
    let block_rows = block_rows_of(&app, &call_id);
    let block_end = *block_rows.last().expect("the block baked rows");
    // Inside the open block, the row under the pin still on screen.
    seat_the_pin_at(&mut app, block_end - 2, &mut pane);
    assert!(
        app.scroll.pin_identity.is_some(),
        "a detached settle stored an identity"
    );
    assert!(app.scroll.settled_layout.is_some(), "and kept its layout");
    assert!(
        click_baked_row(&mut app, block_end - 1),
        "the click lands on the block"
    );
    assert!(
        !app.scroll.reshaped_blocks.is_empty(),
        "the click left a standing note"
    );

    app.replace_conversation_with(Vec::new(), BakeCause::Resume);
    assert!(
        app.scroll.reshaped_blocks.is_empty(),
        "a note names rows of the transcript that stood: {:?}",
        app.scroll.reshaped_blocks
    );
    assert!(
        app.scroll.pin_identity.is_none(),
        "an identity names a message of the transcript that stood"
    );
    assert!(
        app.scroll.settled_layout.is_none(),
        "a kept layout indexes the transcript that stood"
    );
}

#[test]
fn a_click_that_opens_a_block_and_a_wider_frame_land_on_the_line_the_reader_saw() {
    // The view follows the tail; the reader opens a block the frame shows,
    // which detaches the view without moving the offset, and the frame
    // draws wider. No identity stands yet — the following settles kept
    // none — so the previous top row's place is read in the layout the
    // click kept and mapped onto the rebaked rows.
    let line = |app: &TuiApp| top_text(app).unwrap_or_default();
    let mut app = app();
    let paragraph = |i: usize| {
        format!(
            "older row {i:02} — a first part long enough that the wrap at eighty columns falls \
             before the second naming; older row {i:02} — tail"
        )
    };
    for i in 0..157 {
        app.push_message(TuiMessage::Assistant {
            blocks: vec![ContentBlock::Text { text: paragraph(i) }],
            timestamp: chrono::Utc::now(),
            duration_ms: None,
        });
    }
    let call_id = "call_near_tail".to_string();
    app.retain_tool_detail(&call_id, "{\"x\":1}", "detail one\ndetail two");
    app.push_message(TuiMessage::Assistant {
        blocks: vec![ContentBlock::Tool {
            name: "Read".to_string(),
            call_id: call_id.clone(),
            input_preview: "x".to_string(),
            output_preview: "detail one".to_string(),
            retained_input: String::new(),
            success: true,
            elapsed_secs: 0.1,
        }],
        timestamp: chrono::Utc::now(),
        duration_ms: None,
    });
    for i in 157..160 {
        app.push_message(TuiMessage::Assistant {
            blocks: vec![ContentBlock::Text { text: paragraph(i) }],
            timestamp: chrono::Utc::now(),
            duration_ms: None,
        });
    }
    let mut pane =
        ratatui::Terminal::new(ratatui::backend::TestBackend::new(80, 22)).expect("terminal");
    pane.draw(|frame| app.render(frame))
        .expect("the following draw");
    // The top row is a paragraph's wrapped continuation — its second naming
    // — so the round trip below has a row inside a unit to restore; a blank
    // or first row at the top is moved past by one more row under the
    // document.
    for _ in 0..3 {
        if line(&app).contains("— tail") && !line(&app).trim_start().starts_with("older row") {
            break;
        }
        app.push_message(TuiMessage::Assistant {
            blocks: vec![ContentBlock::Text {
                text: "a tail pad row".to_string(),
            }],
            timestamp: chrono::Utc::now(),
            duration_ms: None,
        });
        pane.draw(|frame| app.render(frame))
            .expect("the padding draw");
    }
    assert!(
        app.scroll.stick.follows() && app.scroll_offset() == 0,
        "the view follows the tail"
    );
    let expected_no = older_row_no(&line(&app)).expect("the top row names its paragraph");
    let expected_line = line(&app);
    let summary_row = block_rows_of(&app, &call_id)[0];
    assert!(
        summary_row >= top_row(&app),
        "the block is on screen for the click (summary {summary_row}, top {})",
        top_row(&app)
    );

    // One batch: the click opens the block, and the frame draws wider.
    assert!(
        click_baked_row(&mut app, summary_row),
        "the click lands on the summary"
    );
    assert!(
        !app.scroll.stick.follows(),
        "opening a block detaches the view"
    );
    let mut wider =
        ratatui::Terminal::new(ratatui::backend::TestBackend::new(160, 22)).expect("terminal");
    wider
        .draw(|frame| app.render(frame))
        .expect("the rewrapping draw");
    assert_eq!(
        older_row_no(&line(&app)),
        Some(expected_no),
        "the view's top names the paragraph it showed before the click, across the rewrap: {:?}",
        line(&app)
    );

    // The pane's own width: the continuation row is the view's top again.
    pane.draw(|frame| app.render(frame))
        .expect("the restoring draw");
    assert_eq!(
        line(&app),
        expected_line,
        "the requested row inside its unit, not the first row the mapping rounded to"
    );
}

#[test]
fn a_click_after_a_detached_frame_and_a_following_one_maps_through_the_following_width() {
    // Detached at a wide pane, following again at the narrow one, a block
    // opened and the frame drawn wide before the click settles. The width
    // the last detached frame settled at is not the width the click kept
    // its layout at: the settle must compare against the following frame's
    // width, or a narrow row number lands in the wide layout. A click and
    // a draw at one width takes the plain path and keeps the top row.
    let line = |app: &TuiApp| top_text(app).unwrap_or_default();
    let mut app = app();
    let paragraph = |i: usize| {
        format!(
            "older row {i:02} — a first part long enough that the wrap at eighty columns falls \
             before the second naming; older row {i:02} — tail"
        )
    };
    for i in 0..157 {
        app.push_message(TuiMessage::Assistant {
            blocks: vec![ContentBlock::Text { text: paragraph(i) }],
            timestamp: chrono::Utc::now(),
            duration_ms: None,
        });
    }
    let call_id = "call_near_tail".to_string();
    app.retain_tool_detail(&call_id, "{\"x\":1}", "detail one\ndetail two");
    app.push_message(TuiMessage::Assistant {
        blocks: vec![ContentBlock::Tool {
            name: "Read".to_string(),
            call_id: call_id.clone(),
            input_preview: "x".to_string(),
            output_preview: "detail one".to_string(),
            retained_input: String::new(),
            success: true,
            elapsed_secs: 0.1,
        }],
        timestamp: chrono::Utc::now(),
        duration_ms: None,
    });
    for i in 157..160 {
        app.push_message(TuiMessage::Assistant {
            blocks: vec![ContentBlock::Text { text: paragraph(i) }],
            timestamp: chrono::Utc::now(),
            duration_ms: None,
        });
    }
    let mut pane =
        ratatui::Terminal::new(ratatui::backend::TestBackend::new(80, 22)).expect("terminal");
    pane.draw(|frame| app.render(frame)).expect("first draw");
    let narrow_width = usize::from(app.bake.conversation_cache_width);

    // Detached at the wide pane: a settle there records the wide width.
    let mut wide =
        ratatui::Terminal::new(ratatui::backend::TestBackend::new(160, 22)).expect("terminal");
    wide.draw(|frame| app.render(frame)).expect("the wide draw");
    app.scroll_the_wheel(true);
    wide.draw(|frame| app.render(frame))
        .expect("the wide detached draw");
    let wide_settled = app.scroll.settled_width;
    assert!(
        !app.scroll.stick.follows() && wide_settled != narrow_width,
        "detached at the wide pane (settled_width {wide_settled}, narrow {narrow_width})"
    );

    // Following at the narrow pane with the top row a continuation row: a
    // blank or first row at the top is moved past by one more row under
    // the document.
    let follow_on_a_continuation =
        |app: &mut TuiApp, pane: &mut ratatui::Terminal<ratatui::backend::TestBackend>| {
            app.scroll.scroll_to_bottom();
            pane.draw(|frame| app.render(frame))
                .expect("the following draw");
            assert!(app.scroll.stick.follows(), "following");
            for _ in 0..3 {
                if line(app).contains("— tail") && !line(app).trim_start().starts_with("older row")
                {
                    break;
                }
                app.push_message(TuiMessage::Assistant {
                    blocks: vec![ContentBlock::Text {
                        text: "a tail pad row".to_string(),
                    }],
                    timestamp: chrono::Utc::now(),
                    duration_ms: None,
                });
                pane.draw(|frame| app.render(frame))
                    .expect("the padding draw");
            }
        };
    follow_on_a_continuation(&mut app, &mut pane);
    let expected_no = older_row_no(&line(&app)).expect("the top row names its paragraph");
    let summary_row = block_rows_of(&app, &call_id)[0];
    assert!(
        summary_row >= top_row(&app),
        "the block is on screen for the click (summary {summary_row}, top {})",
        top_row(&app)
    );

    // One batch: the click, then the wide frame.
    assert!(
        click_baked_row(&mut app, summary_row),
        "the click lands on the summary"
    );
    wide.draw(|frame| app.render(frame))
        .expect("the wide rewrapping draw");
    assert_eq!(
        older_row_no(&line(&app)),
        Some(expected_no),
        "the view's top names the paragraph the following frame showed, not a narrow row in the \
         wide layout: {:?}",
        line(&app)
    );

    // A click and a draw at one width: the plain path, the top row kept.
    app.expansion.expanded_tools.remove(&call_id);
    app.bake.rebake_whole(BakeCause::Fold);
    follow_on_a_continuation(&mut app, &mut pane);
    let expected_line = line(&app);
    let summary_row = block_rows_of(&app, &call_id)[0];
    assert!(
        click_baked_row(&mut app, summary_row),
        "the click lands on the summary"
    );
    assert_eq!(
        app.scroll.settled_width,
        usize::from(app.bake.conversation_cache_width),
        "a following settle records its width, so the click's frame takes the plain path"
    );
    pane.draw(|frame| app.render(frame))
        .expect("the same-width draw");
    assert_eq!(
        line(&app),
        expected_line,
        "a click followed by a draw at the same width keeps the top row"
    );
}

#[test]
fn an_occurrence_the_last_frame_did_not_paint_takes_no_note() {
    let mut app = app();
    push_plain_rows(&mut app, "row above", 15);
    let retried = "retried".to_string();
    app.retain_tool_detail(
        &retried,
        "{\"x\":1}",
        "detail one\ndetail two\ndetail three\ndetail four\ndetail five",
    );
    let attempt = |call_id: &str| TuiMessage::Assistant {
        blocks: vec![ContentBlock::Tool {
            name: "Read".to_string(),
            call_id: call_id.to_string(),
            input_preview: "x".to_string(),
            output_preview: "detail one".to_string(),
            retained_input: String::new(),
            success: true,
            elapsed_secs: 0.1,
        }],
        timestamp: chrono::Utc::now(),
        duration_ms: None,
    };
    app.expansion.expanded_tools.insert(retried.clone());
    app.push_message(attempt(&retried));
    push_plain_rows(&mut app, "row below", 30);
    let mut pane =
        ratatui::Terminal::new(ratatui::backend::TestBackend::new(80, 22)).expect("terminal");
    pane.draw(|frame| app.render(frame)).expect("first draw");
    let open = block_rows_of(&app, &retried);
    assert!(open.len() > 1, "the attempt stands open");
    let open_rows = open.len();
    let seat = open.last().copied().unwrap_or_default() + 3;
    seat_the_pin_at(&mut app, seat, &mut pane);
    let pinned_line = top_text(&app).expect("the pinned row is baked");

    // The second attempt graduates after the frame: in the conversation,
    // not in the bake the next note would be read against.
    app.push_message(attempt(&retried));
    assert!(
        app.bake.message_ranges.len() < app.conversation.len(),
        "the new message is not in the last frame's bake"
    );
    // The call folds before the next frame, both attempts under the one
    // toggle, the way a retirement folds it.
    app.expansion.expanded_tools.remove(&retried);
    app.note_call_reshape(&retried);
    app.bake.conversation_generation = app.bake.conversation_generation.saturating_add(1);
    app.bake.rebake_whole(BakeCause::Fold);
    pane.draw(|frame| app.render(frame))
        .expect("the folding draw");
    assert_eq!(
        top_text(&app).as_deref(),
        Some(pinned_line.as_str()),
        "the pinned line stays the view's top row: the painted fold moved the pin once"
    );
    assert_eq!(
        top_row(&app),
        seat - (open_rows - 1),
        "lifted by the painted occurrence's open rows alone"
    );
}

#[test]
fn a_first_notch_off_the_tail_survives_a_frame_that_rewraps() {
    let mut app = app();
    // Paragraphs that wrap at eighty columns and fit one row at a
    // hundred and sixty, each naming its line on both wrapped rows.
    let tall = (0..160)
        .map(|i| {
            format!(
                "older row {i:02} — a first part long enough that the wrap at eighty columns \
                 falls before the second naming; older row {i:02} — tail"
            )
        })
        .collect::<Vec<_>>()
        .join("\n\n");
    app.push_message(TuiMessage::Assistant {
        blocks: vec![ContentBlock::Text { text: tall }],
        timestamp: chrono::Utc::now(),
        duration_ms: None,
    });
    let mut pane =
        ratatui::Terminal::new(ratatui::backend::TestBackend::new(80, 22)).expect("terminal");
    pane.draw(|frame| app.render(frame))
        .expect("the following draw");
    assert!(
        app.scroll.stick.follows() && app.scroll_offset() == 0,
        "the view follows the tail"
    );
    // Well up from the tail — the wider pane gives the conversation fewer
    // rows — and onto a paragraph's first row, where both widths name it.
    let tail_top = top_row(&app);
    let asked_for = (tail_top.saturating_sub(40)..tail_top.saturating_sub(10))
        .rev()
        .find(|row| {
            app.bake
                .conversation_cache
                .get(*row)
                .is_some_and(|line| line.to_string().trim_start().starts_with("older row"))
        })
        .expect("a paragraph's first row lies well up from the tail");
    let expected_no = older_row_no(
        &app.bake
            .conversation_cache
            .get(asked_for)
            .map_or_else(Default::default, ToString::to_string),
    )
    .expect("the requested row names its paragraph");

    // One batch: the detaching notches, then a wider frame. While the
    // view follows the tail the settle keeps no layout, so the detaching
    // notch itself keeps the frame's layout for the settle to read.
    for _ in 0..(tail_top - asked_for) {
        app.scroll_the_wheel(true);
    }
    let mut wider =
        ratatui::Terminal::new(ratatui::backend::TestBackend::new(160, 22)).expect("terminal");
    wider
        .draw(|frame| app.render(frame))
        .expect("the rewrapping draw");
    assert!(!app.scroll.stick.follows(), "the notch detached the view");
    assert_ne!(
        app.scroll.settled_width, 80,
        "the wider pane rewrapped the bake"
    );
    assert_eq!(
        older_row_no(top_text(&app).as_deref().unwrap_or_default()),
        Some(expected_no),
        "the first notches off the tail land on the paragraph they asked for, across the \
         rewrap: {:?}",
        top_text(&app)
    );
}

#[test]
fn a_first_key_up_off_the_tail_survives_a_frame_that_rewraps() {
    let mut app = app();
    let tall = (0..160)
        .map(|i| {
            format!(
                "older row {i:02} — a first part long enough that the wrap at eighty columns \
                 falls before the second naming; older row {i:02} — tail"
            )
        })
        .collect::<Vec<_>>()
        .join("\n\n");
    app.push_message(TuiMessage::Assistant {
        blocks: vec![ContentBlock::Text { text: tall }],
        timestamp: chrono::Utc::now(),
        duration_ms: None,
    });
    let mut pane =
        ratatui::Terminal::new(ratatui::backend::TestBackend::new(80, 22)).expect("terminal");
    pane.draw(|frame| app.render(frame))
        .expect("the following draw");
    assert!(
        app.scroll.stick.follows() && app.scroll_offset() == 0,
        "the view follows the tail"
    );
    let tail_top = top_row(&app);
    let asked_for = (tail_top.saturating_sub(40)..tail_top.saturating_sub(10))
        .rev()
        .find(|row| {
            app.bake
                .conversation_cache
                .get(*row)
                .is_some_and(|line| line.to_string().trim_start().starts_with("older row"))
        })
        .expect("a paragraph's first row lies well up from the tail");
    let expected_no = older_row_no(
        &app.bake
            .conversation_cache
            .get(asked_for)
            .map_or_else(Default::default, ToString::to_string),
    )
    .expect("the requested row names its paragraph");

    // One batch: the detaching key presses, then a wider frame.
    for _ in 0..(tail_top - asked_for) {
        assert!(
            app.handle_key_inner(KeyEvent::new(KeyCode::Up, KeyModifiers::NONE)),
            "the key scrolls"
        );
    }
    let mut wider =
        ratatui::Terminal::new(ratatui::backend::TestBackend::new(160, 22)).expect("terminal");
    wider
        .draw(|frame| app.render(frame))
        .expect("the rewrapping draw");
    assert!(!app.scroll.stick.follows(), "the keys detached the view");
    assert_eq!(
        older_row_no(top_text(&app).as_deref().unwrap_or_default()),
        Some(expected_no),
        "the key presses land on the paragraph they asked for, across the rewrap: {:?}",
        top_text(&app)
    );
}

#[test]
fn an_inside_fold_and_a_growth_above_in_one_batch_land_where_separate_frames_land() {
    fn seated() -> (
        TuiApp,
        ratatui::Terminal<ratatui::backend::TestBackend>,
        usize,
        String,
        String,
    ) {
        let mut app = app();
        push_plain_rows(&mut app, "row above", 12);
        let retried = "retried".to_string();
        app.retain_tool_detail(
            &retried,
            "{\"x\":1}",
            "detail one\ndetail two\ndetail three\ndetail four\ndetail five",
        );
        let attempt = |call_id: &str| TuiMessage::Assistant {
            blocks: vec![ContentBlock::Tool {
                name: "Read".to_string(),
                call_id: call_id.to_string(),
                input_preview: "x".to_string(),
                output_preview: "detail one".to_string(),
                retained_input: String::new(),
                success: true,
                elapsed_secs: 0.1,
            }],
            timestamp: chrono::Utc::now(),
            duration_ms: None,
        };
        app.push_message(attempt(&retried));
        push_plain_rows(&mut app, "row between", 4);
        let receipt = [
            "# Task List",
            "",
            "● [t1] read the settle math",
            "◐ [t2] write the pin test",
            "○ [t3] document the fix",
        ]
        .join("\n");
        let call_id = "call_todo_inside".to_string();
        app.retain_tool_detail(&call_id, "{\"todos\":[]}", &receipt);
        app.push_message(TuiMessage::Assistant {
            blocks: vec![ContentBlock::Tool {
                name: "TodoWrite".to_string(),
                call_id: call_id.clone(),
                input_preview: String::new(),
                output_preview: receipt,
                retained_input: String::new(),
                success: true,
                elapsed_secs: 0.1,
            }],
            timestamp: chrono::Utc::now(),
            duration_ms: None,
        });
        push_plain_rows(&mut app, "row after the plan", 4);
        app.push_message(attempt(&retried));
        push_plain_rows(&mut app, "row below", 30);
        arm_the_plan_block(&mut app, &call_id);
        let mut pane =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(80, 22)).expect("terminal");
        pane.draw(|frame| app.render(frame)).expect("first draw");
        let plan = block_rows_of(&app, &call_id);
        assert!(plan.len() > 2, "the plan block stands open");
        let pin = plan[plan.len() - 3];
        seat_the_pin_at(&mut app, pin, &mut pane);
        let lower = *block_rows_of(&app, &retried)
            .last()
            .expect("the lower occurrence");
        assert!(
            lower - pin < app.pacing.last_layout_viewport,
            "the lower occurrence is on screen to open"
        );
        (app, pane, pin, call_id, retried)
    }
    fn fold_the_plan(app: &mut TuiApp) {
        app.push_message(TuiMessage::Assistant {
            blocks: vec![ContentBlock::Text {
                text: "after the fold".to_string(),
            }],
            timestamp: chrono::Utc::now(),
            duration_ms: None,
        });
    }

    // The reference: the fold settles in its own frame, then the growth.
    let (mut reference, mut pane, _pin, call_id, retried) = seated();
    fold_the_plan(&mut reference);
    pane.draw(|frame| reference.render(frame))
        .expect("the folding draw");
    let lower_now = *block_rows_of(&reference, &retried)
        .last()
        .expect("the lower occurrence after the fold");
    assert!(
        click_baked_row(&mut reference, lower_now),
        "the click lands on the lower occurrence"
    );
    pane.draw(|frame| reference.render(frame))
        .expect("the opening draw");
    let reference_top = top_row(&reference);
    let reference_text = top_text(&reference);
    assert!(
        !reference.expansion.expanded_tools.contains(&call_id)
            && reference.expansion.expanded_tools.contains(&retried),
        "the reference folded the plan and opened the retried call"
    );

    // The batch: the same fold and the same opening, one settle.
    let (mut batch, mut pane, _pin, _call_id, retried) = seated();
    let lower = *block_rows_of(&batch, &retried)
        .last()
        .expect("the lower occurrence");
    fold_the_plan(&mut batch);
    assert!(
        click_baked_row(&mut batch, lower),
        "the click lands on the lower occurrence"
    );
    pane.draw(|frame| batch.render(frame))
        .expect("the one batching draw");
    assert_eq!(
        top_row(&batch),
        reference_top,
        "an inside fold and a growth above in one batch land where separate frames land on"
    );
    assert_eq!(top_text(&batch), reference_text, "and on the same line");
}

#[test]
fn a_queued_notch_survives_a_frame_that_rewraps_the_transcript() {
    let (mut app, call_id) = app_with_a_plan_block_mid_conversation(true);
    let mut terminal =
        ratatui::Terminal::new(ratatui::backend::TestBackend::new(80, 22)).expect("terminal");
    terminal
        .draw(|frame| app.render(frame))
        .expect("first draw");
    let block_end = *block_rows_of(&app, &call_id)
        .last()
        .expect("the block baked rows");
    // Below the block, among short single-row lines that wrap the same at
    // either width, so a row keeps its index across the rewrap.
    let seat = block_end.saturating_add(3);
    seat_the_pin_at(&mut app, seat, &mut terminal);
    let width_before = app.scroll.settled_width;
    let expected_line = app
        .bake
        .conversation_cache
        .get(seat - 1)
        .map(ToString::to_string)
        .expect("the row one above the seat is baked");

    app.scroll_the_wheel(true);
    let mut wider =
        ratatui::Terminal::new(ratatui::backend::TestBackend::new(100, 22)).expect("terminal");
    wider
        .draw(|frame| app.render(frame))
        .expect("the rewrapping draw");
    assert_ne!(
        app.scroll.settled_width, width_before,
        "the wider pane rewrapped the bake"
    );
    assert_eq!(
        top_row(&app),
        seat - 1,
        "the queued notch moves the view one row up from the seat, across the rewrap"
    );
    assert_eq!(
        top_text(&app).as_deref(),
        Some(expected_line.as_str()),
        "and onto the line the reader asked for"
    );
}

#[test]
fn a_queued_notch_survives_a_frame_that_folds_a_block_and_rewraps() {
    let (mut app, call_id) = app_with_a_plan_block_mid_conversation(true);
    let mut terminal =
        ratatui::Terminal::new(ratatui::backend::TestBackend::new(80, 22)).expect("terminal");
    terminal
        .draw(|frame| app.render(frame))
        .expect("first draw");
    let block = block_rows_of(&app, &call_id);
    let block_end = *block.last().expect("the block baked rows");
    let open_rows = block.len();
    // Below the open block, among short single-row lines that wrap the same
    // at either width, so a row keeps its index across the rewrap.
    let seat = block_end.saturating_add(3);
    seat_the_pin_at(&mut app, seat, &mut terminal);
    let width_before = app.scroll.settled_width;
    let expected_line = app
        .bake
        .conversation_cache
        .get(seat - 1)
        .map(ToString::to_string)
        .expect("the row one above the seat is baked");
    assert!(
        expected_line.contains("working row"),
        "the requested row is a plain line below the block: {expected_line:?}"
    );

    // One batch: a push folds the open block — its rows leave above the
    // seat — the reader wheels up once, and the frame draws wider.
    app.push_message(TuiMessage::Assistant {
        blocks: vec![ContentBlock::Text {
            text: "after the fold".to_string(),
        }],
        timestamp: chrono::Utc::now(),
        duration_ms: None,
    });
    app.scroll_the_wheel(true);
    let mut wider =
        ratatui::Terminal::new(ratatui::backend::TestBackend::new(100, 22)).expect("terminal");
    wider
        .draw(|frame| app.render(frame))
        .expect("the folding, rewrapping draw");
    assert_ne!(
        app.scroll.settled_width, width_before,
        "the wider pane rewrapped the bake"
    );
    assert!(
        !app.expansion.expanded_tools.contains(&call_id),
        "the push folded the block"
    );
    assert_eq!(
        top_text(&app).as_deref(),
        Some(expected_line.as_str()),
        "the queued notch lands on the line the reader asked for, past the fold and the rewrap"
    );
    assert_eq!(
        top_row(&app),
        seat - open_rows,
        "the row one above the seat, lifted by the open rows that left above it"
    );
}

#[test]
fn a_detached_pin_follows_its_line_across_a_zoom() {
    // The oracle reads a paragraph's number off the row's own text, so
    // the reader's line is identified by what it says, never by its row.
    let top_line = |app: &TuiApp| top_text(app).as_deref().and_then(older_row_no);
    assert_eq!(
        older_row_no("older row 07 — tail"),
        Some(7),
        "a two-digit number parses whole"
    );
    assert_eq!(
        older_row_no("older row 110 — tail"),
        Some(110),
        "every digit is taken: 110 does not read as 11"
    );
    assert_eq!(
        older_row_no("older row 119 — tail"),
        Some(119),
        "and 119 does not read as 11 either"
    );
    assert_eq!(
        older_row_no("no paragraph here"),
        None,
        "a row naming no paragraph is no line"
    );

    let mut app = app();
    // Paragraphs, so each wraps on its own — two rows at eighty columns,
    // one at a hundred and sixty, a blank between neighbours — and each
    // names its line twice, so both of its wrapped rows name it.
    let tall = (0..160)
        .map(|i| format!(
            "older row {i:02} — a first part long enough that the wrap at eighty columns falls before the second naming; older row {i:02} — tail"
        ))
        .collect::<Vec<_>>()
        .join("\n\n");
    app.push_message(TuiMessage::User {
        text: "ask a thing".to_string(),
        timestamp: chrono::Utc::now(),
        steered: false,
        unsent: false,
    });
    app.push_message(TuiMessage::Assistant {
        blocks: vec![ContentBlock::Text { text: tall }],
        timestamp: chrono::Utc::now(),
        duration_ms: None,
    });

    let mut pane =
        ratatui::Terminal::new(ratatui::backend::TestBackend::new(80, 22)).expect("terminal");
    let mut zoomed =
        ratatui::Terminal::new(ratatui::backend::TestBackend::new(160, 50)).expect("terminal");
    pane.draw(|frame| app.render(frame)).expect("draw");
    let total0 = app.pacing.last_layout_lines;
    let viewport0 = app.pacing.last_layout_viewport;
    assert!(
        total0 > viewport0 + 40,
        "the test needs a document well taller than the pane (total={total0}, pane={viewport0})"
    );
    // Well up from the tail — far enough that the line stays seatable at
    // the zoomed viewport too — then a notch more past any blank or
    // continuation row the top happens to land on, so the pin names a line.
    for _ in 0..120 {
        app.scroll_the_wheel(true);
    }
    pane.draw(|frame| app.render(frame)).expect("draw");
    for _ in 0..4 {
        if top_line(&app).is_some() {
            break;
        }
        app.scroll_the_wheel(true);
        pane.draw(|frame| app.render(frame)).expect("draw");
    }
    let pinned_no = top_line(&app).expect("the pinned row names its line");
    let offset0 = app.scroll_offset();
    assert!(
        offset0 >= 20,
        "the reader is well clear of the tail (offset {offset0})"
    );

    // Zoom: wider and taller, every paragraph rewrapped. The same line
    // stays at the top.
    zoomed.draw(|frame| app.render(frame)).expect("draw");
    let zoomed_top = top_text(&app);
    assert_eq!(
        top_line(&app),
        Some(pinned_no),
        "zooming must keep the reader's line at the top: {zoomed_top:?}"
    );
    // Back: the round trip restores the very offset.
    pane.draw(|frame| app.render(frame)).expect("draw");
    assert_eq!(
        app.scroll_offset(),
        offset0,
        "the pane's own size restores the offset after the zoom"
    );
    assert_eq!(
        top_line(&app),
        Some(pinned_no),
        "the line under the reader is still the view's top row after the zoom"
    );

    // Zoomed again, the reader scrolls on at the zoomed width; the pane
    // then goes back to its own size. The line they scrolled to — counted
    // at the zoomed width — is the line they land on.
    zoomed.draw(|frame| app.render(frame)).expect("draw");
    for _ in 0..10 {
        app.scroll_the_wheel(true);
    }
    zoomed.draw(|frame| app.render(frame)).expect("draw");
    for _ in 0..4 {
        if top_line(&app).is_some_and(|no| no < pinned_no) {
            break;
        }
        app.scroll_the_wheel(true);
        zoomed.draw(|frame| app.render(frame)).expect("draw");
    }
    let scrolled_no = top_line(&app).expect("the scrolled-to row names its line");
    assert!(
        scrolled_no < pinned_no,
        "the reader scrolled up while zoomed ({scrolled_no} from {pinned_no})"
    );
    pane.draw(|frame| app.render(frame)).expect("draw");
    let back_top = top_text(&app);
    assert_eq!(
        top_line(&app),
        Some(scrolled_no),
        "un-zooming after a zoomed scroll must land on the line the reader scrolled to: {back_top:?}"
    );
}

#[test]
fn a_correction_on_a_bare_app_is_delivered_with_no_refusal_recorded() {
    // No driver stands, so the corrected wording goes into the transcript
    // as any prompt does — a delivery that succeeded. No `queue.refused`
    // is written for it: the refusal is a driver's going silent, and the
    // bare app never had one to lose.
    let (recorder, _guard) = crate::event_capture::capture();
    let mut subject = app();
    assert!(
        subject.host.submit_tx.is_none(),
        "the bare app has no driver"
    );
    subject.correct_claimed(7, "the fixed wording".to_string());
    assert!(
        recorder.of_kind("queue.refused").is_empty(),
        "no refusal for a delivery that succeeded: {:?}",
        recorder.events()
    );
    assert!(
        subject
            .conversation
            .iter()
            .any(|message| matches!(message, crate::message::TuiMessage::User { text, .. } if text == "the fixed wording")),
        "the words landed in the transcript"
    );
}

#[test]
fn a_correction_is_enqueued_as_a_correction_and_a_refused_send_says_why() {
    // A correction the driver takes is one `queue.enqueue` of kind
    // `correction` with its length — never its text; a send the driver
    // cannot take, its channel gone, is one `queue.refused` naming why. A
    // refused correction comes back the way a refused prompt does — the
    // composer enqueues the words as a prompt and that is refused too — so
    // the record shows the two attempts as the product made them.
    let (recorder, _guard) = crate::event_capture::capture();
    let mut subject = app();
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    subject.host.submit_tx = Some(tx);
    subject.correct_claimed(7, "the fixed wording".to_string());
    drop(rx);
    subject.submit_text("a prompt the driver cannot take".to_string());
    subject.correct_claimed(8, "a correction it cannot take either".to_string());
    let enqueued = recorder.of_kind("queue.enqueue");
    let inputs: Vec<&str> = enqueued
        .iter()
        .map(|event| event.field("input").expect("an input kind"))
        .collect();
    assert_eq!(
        inputs,
        ["correction", "prompt", "prompt"],
        "the correction, the prompt, and the refused correction's fallback: {enqueued:?}"
    );
    assert_eq!(enqueued[0].target(), "dch::queue", "{enqueued:?}");
    assert_eq!(enqueued[0].field("chars"), Some("17"), "{enqueued:?}");
    assert!(
        enqueued.iter().all(
            |event| event.values().all(|value| !value.contains("wording"))
                && event.values().all(|value| !value.contains("cannot take"))
        ),
        "never the text: {enqueued:?}"
    );
    let refused = recorder.of_kind("queue.refused");
    assert_eq!(
        refused.len(),
        3,
        "the prompt, the correction, its fallback: {refused:?}"
    );
    assert!(
        refused
            .iter()
            .all(|event| event.field("reason") == Some("the driver has gone")),
        "{refused:?}"
    );
}

#[test]
fn a_resize_emits_the_new_size() {
    // The resize event asks for a repaint and says the new size, as
    // the event spelled it, on the relay's dch target.
    let (recorder, _guard) = crate::event_capture::capture();
    let mut app = TuiApp::new(dch_config::DchConfig::default());
    assert!(
        app.handle_event(&crossterm::event::Event::Resize(120, 40)),
        "a resize is handled"
    );
    let resizes = recorder.of_kind("tui.resize");
    assert_eq!(resizes.len(), 1, "{:?}", recorder.events());
    assert_eq!(resizes[0].target(), "dch::tui");
    assert_eq!(resizes[0].field("cols"), Some("120"));
    assert_eq!(resizes[0].field("rows"), Some("40"));
}

#[tokio::test]
async fn the_exit_settles_the_clipboard_helpers_under_a_bound() {
    // A copy helper that takes a while is waited out by the exit, up to
    // its bound: a helper still sending gets its chance before the runtime
    // is shut down in the background, and a helper that hangs costs the
    // exit the bound and no more. The helper says when it is running and
    // waits to be let go, so each settle is read while a helper is known
    // to stand — never guessed at by a sleep — and the answers come
    // through the job counter the exit reads: false within a short bound
    // while it stands, true once it is let go and lands its verdict.
    use super::clipboard::{CopyOutcomes, CopyVerdict};
    use super::copies::{Transports, copy_through, settle_copies};
    use std::sync::atomic::AtomicU64;
    let outcomes: CopyOutcomes = Arc::new(std::sync::Mutex::new(Vec::new()));
    let attempts = Arc::new(AtomicU64::new(0));
    let wake = Arc::new(event_listener::Event::new());
    let (running_tx, running_rx) = std::sync::mpsc::channel::<()>();
    let (go_tx, go_rx) = std::sync::mpsc::channel::<()>();
    let helper = move |_attempt: u64, _attempts: &AtomicU64, _text: &str| {
        let said = running_tx.send(());
        debug_assert!(said.is_ok(), "the pin is still listening");
        let let_go = go_rx.recv_timeout(std::time::Duration::from_secs(10));
        debug_assert!(let_go.is_ok(), "the pin lets the helper go");
        let_go.is_ok()
    };
    copy_through(
        Transports::for_pin(Box::new(helper)),
        1,
        "the answer",
        &attempts,
        &outcomes,
        &wake,
    );
    running_rx
        .recv_timeout(std::time::Duration::from_secs(5))
        .expect("the helper is running");
    assert!(
        !settle_copies(std::time::Duration::from_millis(50)),
        "a helper known to stand: the settle answers false within the bound"
    );
    let let_go = go_tx.send(());
    debug_assert!(let_go.is_ok(), "the helper is still waiting");
    assert!(
        settle_copies(std::time::Duration::from_secs(5)),
        "let go, the helper lands and the settle answers true"
    );
    let verdicts = outcomes
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone();
    assert_eq!(
        verdicts
            .iter()
            .map(|verdict: &CopyVerdict| verdict.attempt)
            .collect::<Vec<_>>(),
        vec![1],
        "the helper ran to its verdict once: {verdicts:?}"
    );
    assert!(
        verdicts[0].verified,
        "and its verdict says the delivery was verified: {verdicts:?}"
    );
}
