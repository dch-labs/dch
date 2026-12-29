//! Tool-call rendering for the conversation view.
//!
//! Pure helpers that turn tool records into styled lines: a
//! humanized one-line summary built from the tool's name and input,
//! plus running and completed line builders shaped by the display
//! [`Verbosity`]. No lifecycle logic, no loopctl, no I/O — every
//! function is a mapping from records to lines and back to nothing
//! else.

use crate::cells::{char_cells, display_width, str_width};
use dch_config::Verbosity;
use ratatui::style::Style;
use ratatui::text::{Line, Span};

use crate::ToolResultDisplay;
use crate::message::ActiveTool;
use crate::theme::Theme;

/// How much run time one spinner frame stands for.
///
/// The running rows' dot turns at this cadence, derived from each
/// tool's own elapsed clock on every redraw — never a tick-advanced
/// index, which a coarse tick between redraws leaves frozen or
/// skipping. Forty milliseconds is exactly two animation wakes, so
/// the turn lands a fresh frame on every other 20ms redraw — a 25fps
/// revolution, twice the prototype's beat, without asking the
/// lane for wakes it does not already pay.
pub const SPINNER_FRAME_MS: u64 = 40;

/// Spinner frames, one per beat of a running tool's elapsed clock.
///
/// One animation beat for every running indicator; each frame is one
/// display column wide (pinned by test). The braille orbit the
/// original prototype turned — ten cells, one full revolution per
/// ten beats.
pub const SPINNER_FRAMES: &[&str] = &[
    "\u{280b}", "\u{2819}", "\u{2839}", "\u{2838}", "\u{283c}", "\u{2834}", "\u{2826}", "\u{2827}",
    "\u{2807}", "\u{280f}",
];

/// The spinner frame an elapsed clock shows.
///
/// Each full [`SPINNER_FRAME_MS`] of the call's own elapsed time turns
/// the orbit one cell, and a full revolution wraps back to the first
/// cell. Every running row reads its frame from its own duration on
/// each redraw rather than from a shared tick, so two calls a period
/// apart show two cells on one frame and a coarse beat between draws
/// can neither freeze the turn nor skip a beat.
#[must_use]
pub fn spinner_frame_at(elapsed: std::time::Duration) -> &'static str {
    let periods = elapsed
        .as_millis()
        .checked_div(u128::from(SPINNER_FRAME_MS))
        .unwrap_or(0);
    let orbit = u128::try_from(SPINNER_FRAMES.len()).unwrap_or(1);
    let index = usize::try_from(periods.checked_rem(orbit).unwrap_or(0)).unwrap_or(0);
    SPINNER_FRAMES
        .get(index)
        .or_else(|| SPINNER_FRAMES.first())
        .copied()
        .unwrap_or("")
}

/// The running indicator for the per-tool line.
///
/// The static hourglass with flowing sand for in-flight calls; the
/// animated braille frames are the Quiet mode's quieter pulse. An
/// emoji glyph by choice: a terminal with a vendor emoji font paints
/// it in that font's colors rather than the line's own, and it
/// measures two cells wide where the ✓/✗ it sits beside measure one —
/// the wrap that shapes these lines measures display width, so the
/// wider glyph costs a column of summary, never correctness. The
/// waiting rows answer it with the settled hourglass (⌛), the same
/// family at rest.
pub const RUNNING_GLYPH: &str = "⏳";

/// The completed-success indicator.
///
/// Rendered in the theme's success color; the line under it says
/// what the call did.
pub const OK_GLYPH: &str = "✓";

/// The completed-failure indicator.
///
/// Rendered in the theme's error color; a failed call keeps its
/// summary so the reader still sees what was attempted.
pub const ERR_GLYPH: &str = "✗";

/// The display-column budget tool summaries truncate to.
///
/// Wide enough for a real path or command on a modern pane, narrow
/// enough that the summary stays the one glanceable line the
/// conversation view is built around, whatever the input's size.
const SUMMARY_WIDTH: usize = 96;

/// The primary value of a tool call's input, from the full JSON.
///
/// The extraction [`humanize_tool_summary`] applies to strings,
/// taken before any capping — the observer stashes the result at
/// dispatch time, so a capped stash never loses a parseability it
/// never had. Batch tools carry their count in the value ("a.rs (3
/// edits)", "a.rs (2 more)", "12 items"): the count lives in the
/// full JSON, so it is decided here or not at all. A `Skill` call
/// reading a bundled file carries the resource beside the skill in
/// the form the summary reads back, so the summary the stash feeds
/// names the read and not a load.
#[must_use]
pub fn display_input(name: &str, input: &serde_json::Value) -> String {
    let compact = input.to_string();
    let value = extract_primary_value(name, &compact);
    match name {
        "MultiEdit" => match edit_count(&compact) {
            Some(count) => {
                let suffix = format!(" ({count} edits)");
                let budget = SUMMARY_WIDTH.saturating_sub(str_width(&suffix));
                format!("{}{suffix}", truncate_width(&value, budget))
            }
            None => value,
        },
        "TodoWrite" => match todo_count(&compact) {
            Some(count) => format!("{count} items"),
            None => value,
        },
        "Skill" => match resource_of(&compact) {
            Some(resource) => format!("{value}{SKILL_RESOURCE_ARROW}{resource}"),
            None => value,
        },
        _ => value,
    }
}

/// The separator between a skill and the bundled file a stashed `Skill` call names.
///
/// Spaced, so the raw value reads as a phrase in the detail rows as well as splitting cleanly for the summary.
const SKILL_RESOURCE_ARROW: &str = " → ";

/// The bundled file a `Skill` call's JSON names, when it names one.
///
/// The `resource` field of the call's input; `None` for a load and for any input that does not parse as the object the tool takes.
fn resource_of(compact: &str) -> Option<String> {
    serde_json::from_str::<serde_json::Value>(compact)
        .ok()?
        .get("resource")?
        .as_str()
        .map(ToOwned::to_owned)
}

/// The skill and the bundled file a `Skill` summary names, from either form its input takes.
///
/// The full JSON of the call when the renderer has it, or the stashed spelling [`display_input`] made — `pdf` for a load, `pdf → FORMS.md` for a read — so the summary is the same whichever path the row came by.
fn skill_call_parts(input: &str, value: &str) -> (String, Option<String>) {
    if let Some(resource) = resource_of(input) {
        return (value.to_owned(), Some(resource));
    }
    match value.rsplit_once(SKILL_RESOURCE_ARROW) {
        Some((skill, resource)) => (skill.to_owned(), Some(resource.to_owned())),
        None => (value.to_owned(), None),
    }
}

/// Build a one-line, human-readable summary of a tool invocation.
///
/// The verb comes from the registered tool name (read→Reading,
/// Bash→Running, …) and the subject from the call's input — the
/// primary value the observer extracted at dispatch or a JSON
/// object. Unknown tools fall back to
/// `"{Name}: {value}"`. Long subjects truncate to
/// a fixed display-column budget.
#[must_use]
pub fn humanize_tool_summary(name: &str, input: &str) -> String {
    let value = extract_primary_value(name, input);
    match name {
        "read" | "Read" => format!("Reading {value}…"),
        "Write" => format!("Writing {value}…"),
        "Edit" | "MultiEdit" => {
            if value.ends_with('…') {
                format!("Editing {value}")
            } else {
                format!("Editing {value}…")
            }
        }
        "Bash" => format!("Running: {value}"),
        "FileViewer" => format!("Viewing {value}…"),
        "Glob" => format!("Glob {value}"),
        "Grep" => format!("Grep {value}"),
        "CodeSearch" => format!("Searching {value}"),
        "Tree" => format!("Tree {value}"),
        "Skill" => skill_summary(input, &value),
        "TodoWrite" => {
            let count = if value.is_empty() {
                "several items"
            } else {
                &value
            };
            format!("Updating todo list ({count})")
        }
        _ => {
            if value.is_empty() {
                name.to_string()
            } else {
                format!("{name}: {value}")
            }
        }
    }
}

/// The summary of a `Skill` tool call: loading a skill, or reading one of its files.
///
/// A call without `resource` loads the body — `Loading skill pdf…`; one with
/// it reads a bundled file — `Reading FORMS.md of pdf`. The generic
/// `Skill: pdf` would hide which of the two a row was. Both forms of `input`
/// are read — the call's JSON, or the stashed value [`display_input`] made
/// from it — so a running row and a completed row say the same thing.
fn skill_summary(input: &str, value: &str) -> String {
    let (skill, resource) = skill_call_parts(input, value);
    match resource {
        Some(resource) => format!("Reading {resource} of {skill}"),
        None => {
            if skill.ends_with('…') {
                format!("Loading skill {skill}")
            } else {
                format!("Loading skill {skill}…")
            }
        }
    }
}

/// The salient input value for a tool call.
///
/// Parses the input as JSON and prefers the field the tool's
/// summary is about (`file_path` for the file tools, `command` for
/// Bash, `pattern` for the search tools); a batch names its targets
/// in an array — `edits` or `files` — and reads as the first entry
/// with the count the whole JSON carries; otherwise the function
/// takes the first string field. A non-JSON input loses any leading
/// `"key: "` prefix. Empty when nothing string-valued exists.
fn extract_primary_value(name: &str, input: &str) -> String {
    let preferred: &[&str] = match name {
        "read" | "Read" | "Write" | "Edit" | "MultiEdit" | "FileViewer" | "Tree" => {
            &["file_path", "path"]
        }
        "Bash" => &["command"],
        "Glob" | "Grep" | "CodeSearch" => &["pattern", "query"],
        "Skill" => &["skill"],
        _ => &[],
    };
    let Ok(parsed) = serde_json::from_str::<serde_json::Value>(input) else {
        return truncate(input);
    };
    let Some(object) = parsed.as_object() else {
        return truncate(input);
    };
    for field in preferred {
        if let Some(value) = object.get(*field).and_then(serde_json::Value::as_str) {
            return truncate(value);
        }
    }
    // Batch tools nest their target inside the first edit.
    if let Some(value) = parsed
        .get("edits")
        .and_then(serde_json::Value::as_array)
        .and_then(|edits| edits.first())
        .and_then(|first| first.get("file_path").or_else(|| first.get("path")))
        .and_then(serde_json::Value::as_str)
    {
        return truncate(value);
    }
    // A file batch is one array of paths: the line names the first and
    // counts the rest, so a multi-file read reads as a batch instead of
    // a bare tool name.
    if let Some(subject) = parsed
        .get("files")
        .and_then(serde_json::Value::as_array)
        .and_then(|files| files.split_first())
        .and_then(|(first, rest)| first.as_str().map(|path| batch_subject(path, rest.len())))
    {
        return subject;
    }
    let first_string = object
        .values()
        .find_map(serde_json::Value::as_str)
        .unwrap_or("");
    truncate(first_string)
}

/// How many edits a `MultiEdit` batch carries, when countable.
///
/// The `MultiEdit` summary appends "(n edits)" so a batch reads as a
/// batch; `None` — for a non-JSON or edit-less input — leaves the
/// plain summary instead of a wrong count.
fn edit_count(input: &str) -> Option<usize> {
    let parsed = serde_json::from_str::<serde_json::Value>(input).ok()?;
    parsed.get("edits")?.as_array().map(Vec::len)
}

/// How many items a `TodoWrite` list carries, when countable.
///
/// The `TodoWrite` summary names the list's size; `None` lets the
/// caller's vaguer "several" stand in rather than guess.
fn todo_count(input: &str) -> Option<String> {
    let parsed = serde_json::from_str::<serde_json::Value>(input).ok()?;
    parsed
        .get("todos")
        .and_then(|todos| todos.as_array())
        .map(|items| items.len().to_string())
}

/// Trim a value to a display-column budget, glyph-boundary safe.
///
/// Measures with terminal columns — a wide glyph counts twice — so
/// the budget is what the pane actually spends; the cut never lands
/// mid-glyph, and the ellipsis's one column is reserved inside the
/// budget.
fn truncate_width(value: &str, budget: usize) -> String {
    if display_width(value) <= budget {
        return value.to_string();
    }
    let mut used: usize = 0;
    let mut cut = String::new();
    for glyph in value.chars() {
        let span = char_cells(glyph);
        if used.saturating_add(span) > budget.saturating_sub(1) {
            break;
        }
        cut.push(glyph);
        used = used.saturating_add(span);
    }
    format!("{cut}…")
}

/// Trim a value to the summary width.
///
/// The budget every plain subject shares — the one place callers
/// reach for when they have no tighter bound of their own; the
/// `MultiEdit` decoration reserves its suffix's columns before
/// delegating here.
fn truncate(value: &str) -> String {
    truncate_width(value, SUMMARY_WIDTH)
}

/// The summary subject for a file batch: its first path, then how many
/// paths follow it.
///
/// A batch's first path alone would read as a single-file call, so the
/// count rides the subject whenever the call carries more than one path.
/// The suffix is reserved out of the summary width before the path is
/// cut, so a path longer than the budget loses only its own middle and
/// the reader still sees that the call was a batch.
fn batch_subject(first: &str, rest: usize) -> String {
    match rest {
        0 => truncate(first),
        more => {
            let suffix = format!(" ({more} more)");
            let budget = SUMMARY_WIDTH.saturating_sub(str_width(&suffix));
            format!("{}{suffix}", truncate_width(first, budget))
        }
    }
}

/// The lines for a tool currently in flight.
///
/// Quiet shows a dim braille frame and summary; Normal the running
/// glyph, humanized summary, and elapsed time; Verbose the raw
/// name and the call's primary input on its own indented line.
/// Running lines
/// are rebuilt every frame — their elapsed time and spinner frame
/// change — so caching them is never worthwhile.
#[must_use]
pub fn running_tool_lines(
    tool: &ActiveTool,
    theme: &Theme,
    verbosity: Verbosity,
) -> Vec<Line<'static>> {
    let since_start = tool.start.elapsed();
    let elapsed = format_elapsed(since_start.as_secs_f64());
    let frame = spinner_frame_at(since_start);
    match verbosity {
        Verbosity::Quiet => vec![Line::from(Span::styled(
            format!(
                "{frame} {}",
                humanize_tool_summary(&tool.name, &tool.input_summary)
            ),
            Style::default().fg(theme.ui.dim),
        ))],
        Verbosity::Normal => vec![Line::from(vec![
            Span::styled(RUNNING_GLYPH, Style::default().fg(theme.ui.dim)),
            Span::styled(
                format!(
                    " {} ",
                    humanize_tool_summary(&tool.name, &tool.input_summary)
                ),
                Style::default().fg(theme.ui.foreground),
            ),
            Span::styled(
                format!("({elapsed})"),
                Style::default().fg(theme.ui.assistant_message_fg),
            ),
        ])],
        Verbosity::Verbose => vec![
            Line::from(vec![
                Span::styled(RUNNING_GLYPH, Style::default().fg(theme.ui.dim)),
                Span::styled(
                    format!(" {} ", tool.name),
                    Style::default()
                        .fg(theme.ui.assistant_message_fg)
                        .add_modifier(ratatui::style::Modifier::BOLD),
                ),
                Span::styled(
                    format!("({elapsed})"),
                    Style::default().fg(theme.ui.assistant_message_fg),
                ),
            ]),
            Line::styled(
                format!("    Input: {}", tool.input_summary),
                Style::default().fg(theme.ui.dim),
            ),
        ],
    }
}

/// The lines for a completed tool call.
///
/// Quiet renders one dim summary line; Normal the outcome glyph,
/// humanized summary, and duration; Verbose the raw name plus the
/// input. No mode renders an output preview: nothing in the
/// pipeline populates one.
#[must_use]
pub fn completed_tool_lines(
    result: &ToolResultDisplay,
    theme: &Theme,
    verbosity: Verbosity,
) -> Vec<Line<'static>> {
    let (glyph, glyph_color) = if result.is_error {
        (ERR_GLYPH, theme.ui.status_error)
    } else {
        (OK_GLYPH, theme.ui.status_success)
    };
    let duration = format_elapsed(result.duration.as_secs_f64());
    let summary = humanize_tool_summary(&result.name, &result.input_summary);
    match verbosity {
        Verbosity::Quiet => vec![Line::from(Span::styled(
            format!("{glyph} {summary}"),
            Style::default().fg(theme.ui.dim),
        ))],
        Verbosity::Normal => vec![Line::from(vec![
            Span::styled(glyph, Style::default().fg(glyph_color)),
            Span::styled(format!(" {summary} "), Style::default().fg(theme.ui.dim)),
            Span::styled(format!("({duration})"), Style::default().fg(theme.ui.dim)),
        ])],
        Verbosity::Verbose => vec![
            Line::from(vec![
                Span::styled(glyph, Style::default().fg(glyph_color)),
                Span::styled(
                    format!(" {} ", result.name),
                    Style::default()
                        .fg(theme.ui.assistant_message_fg)
                        .add_modifier(ratatui::style::Modifier::BOLD),
                ),
                Span::styled(format!("({duration})"), Style::default().fg(theme.ui.dim)),
            ]),
            Line::styled(
                format!("    Input: {}", result.input_summary),
                Style::default().fg(theme.ui.dim),
            ),
        ],
    }
}

/// Render an elapsed or duration span compactly.
///
/// Sub-minute spans show tenths; longer ones round once to whole
/// seconds and read as minutes and seconds.
#[must_use]
pub fn format_elapsed(secs: f64) -> String {
    let total = secs.round();
    if total >= 60.0 {
        format!("{}m{}s", (total / 60.0).floor(), total % 60.0)
    } else {
        format!("{secs:.1}s")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_running_title_reads_the_themes_standing_foreground() {
        // The name span of a running tool rides the standing register —
        // the theme's own foreground, never the terminal's default. A
        // canvas-repainting theme (github_light writes a white canvas)
        // cannot lean on a default foreground that belongs to the
        // scheme the user launched under: on a dark-scheme terminal
        // that default is light, and the title rendered white on
        // white. The glyph stays dim and the elapsed stays in the reply
        // register — the name alone stands at full voice.
        let tool = crate::message::ActiveTool {
            call_id: "call-1".to_string(),
            name: "Bash".to_string(),
            input_summary: "cargo test".to_string(),
            start: std::time::Instant::now(),
        };
        let theme = crate::theme::Theme::by_name("github_light").expect("the theme resolves");
        let lines = running_tool_lines(&tool, &theme, dch_config::Verbosity::Normal);
        let row = lines.first().expect("the running row");
        let name = row
            .spans
            .iter()
            .find(|span| span.content.contains("Running:"))
            .expect("the title span");
        assert_eq!(
            name.style.fg,
            Some(theme.ui.foreground),
            "the running title carries the theme's standing foreground — \
             never the terminal default the white canvas would betray"
        );
        let glyph = row.spans.first().expect("the glyph leads");
        assert_eq!(
            glyph.style.fg,
            Some(theme.ui.dim),
            "the glyph keeps the dim register"
        );
        let elapsed = row
            .spans
            .iter()
            .find(|span| span.content.starts_with('('))
            .expect("the elapsed span");
        assert_eq!(
            elapsed.style.fg,
            Some(theme.ui.assistant_message_fg),
            "the elapsed keeps the reply register"
        );
    }

    #[test]
    fn tool_render_summarises_skill_loads() {
        assert_eq!(
            humanize_tool_summary("Skill", "{\"skill\": \"pdf\"}"),
            "Loading skill pdf…"
        );
        assert_eq!(
            humanize_tool_summary("Skill", "{\"skill\": \"pdf\", \"resource\": \"FORMS.md\"}"),
            "Reading FORMS.md of pdf"
        );
    }

    #[test]
    fn tool_render_reads_a_resource_read_from_the_stashed_value_too() {
        let read = serde_json::json!({"skill": "pdf", "resource": "FORMS.md"});
        let stashed = display_input("Skill", &read);
        assert_eq!(
            humanize_tool_summary("Skill", &stashed),
            "Reading FORMS.md of pdf",
            "the observer stores display_input's value, and the row summaries read that: {stashed}"
        );
        let load = serde_json::json!({"skill": "pdf"});
        let stashed = display_input("Skill", &load);
        assert_eq!(stashed, "pdf", "a load stashes the bare name");
        assert_eq!(
            humanize_tool_summary("Skill", &stashed),
            "Loading skill pdf…"
        );
    }
}
