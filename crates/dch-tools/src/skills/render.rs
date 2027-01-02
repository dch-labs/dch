//! What a skill looks like on the wire: the catalog, an activation, a resource, the placeholders.
//!
//! Pure functions over [`SkillMeta`] and text; nothing here reads a file or
//! knows a filesystem. The catalog is budgeted — every name always appears,
//! and a description shortens in passes before any skill drops to a name —
//! and the activation text is the one body the model ever sees, so its shape
//! is fixed here for every caller alike: the tool, `/skill`, and the headless
//! flag. An activation is budgeted the same way, in one pass: its fixed parts
//! are laid down and the body streams into the room they leave, so a body
//! whose placeholders expand past the budget is cut there rather than built.
//! A body's placeholders are substituted in one implementation; a
//! `` !`cmd` `` line passes through as text, because nothing in a skill is
//! ever executed by dch itself.

use std::fmt::Write as _;

use super::index::SkillMeta;
use super::index::SkillScope;

/// `text` as an attribute value.
///
/// `&` and `"` escaped, so a name or a path carrying either cannot close the attribute it sits in; every `name="…"` and `path="…"` the renders write goes through here.
fn attribute(text: &str) -> String {
    text.replace('&', "&amp;").replace('"', "&quot;")
}

/// The paragraph above the catalog, telling the model what the list is for.
///
/// Fixed text, counted against the catalog's budget like every entry.
const CATALOG_GUIDANCE: &str = "The following skills provide specialized instructions for specific tasks. \
When a task matches a skill's description, call the Skill tool with its name and read the instructions \
before proceeding. Files a skill references by relative path are read with the Skill tool's `resource` \
field. Load a skill at most once per session; its content stays in context.";

/// A description's length after the first-sentence pass.
///
/// The first shortening: the opening sentence, cut here if it runs on.
const SENTENCE_MAX_CHARS: usize = 160;

/// A description's length after the short pass, the last pass before names only.
///
/// Eighty characters names a skill in a phrase; beyond this a skill drops to its name.
const SHORT_MAX_CHARS: usize = 80;

/// The passes a description goes through before the catalog drops it to a name.
///
/// Full, first sentence, short — then the overflow line.
const DESCRIPTION_PASSES: u8 = 3;

/// Where an activation happens: the two session facts a body's placeholders may name.
///
/// Passed by value; the tool builds it from the `ToolContext`, and `/skill` and the headless flag from what they know.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ActivationContext<'a> {
    /// The session's working directory, for `${CLAUDE_PROJECT_DIR}`.
    ///
    /// The workdir the runner was built with.
    pub cwd: &'a str,

    /// The session's id, for `${CLAUDE_SESSION_ID}`.
    ///
    /// As the host spells it.
    pub session_id: &'a str,
}

/// The `## Skill` fragment for `skills`, within `max_chars` characters.
///
/// `None` when nothing is listed — an empty index contributes no section and
/// no tool. Otherwise the fixed guidance and one `<skill>` entry per skill
/// with its description, compatibility when present, and location. The budget
/// (`max_chars`, measured in bytes) is honoured in passes over the
/// descriptions — full, then the first sentence, then the first eighty
/// characters — and only when even the short form does not fit are skills
/// listed by name alone in a trailing line; every name appears for as long as
/// the names alone fit the budget, and past even that the names line is cut.
/// The fragment never exceeds the budget. Past the whole-render passes each
/// short-pass entry is rendered once and measured, the count of whole entries
/// chosen by arithmetic over those lengths, and the catalog assembled once —
/// no count is ever rendered that is not returned.
#[must_use]
pub fn catalog_fragment(skills: &[&SkillMeta], max_chars: usize) -> Option<String> {
    if skills.is_empty() {
        return None;
    }
    let mut sorted = skills.to_vec();
    sorted.sort_by(|a, b| a.name.cmp(&b.name));
    let skills = sorted.as_slice();
    for pass in 0..DESCRIPTION_PASSES {
        let text = render_catalog(skills, pass);
        if text.len() <= max_chars {
            return Some(text);
        }
    }
    if let Some(text) = short_catalog_within(skills, max_chars) {
        return Some(text);
    }
    let names = overflow_line(skills, 0);
    Some(truncate_at_char_boundary(&names, max_chars, ""))
}

/// The catalog whole, at `pass`: every skill's entry, no overflow line.
///
/// The three description passes each render the full list; a pass that does not fit is followed by the next.
fn render_catalog(skills: &[&SkillMeta], pass: u8) -> String {
    let entries: Vec<String> = skills
        .iter()
        .map(|skill| render_entry(skill, pass))
        .collect();
    assemble_catalog(skills, skills.len(), &entries)
}

/// The largest whole-entry count whose catalog fits `max_chars`, each entry rendered once.
///
/// The fallback past the whole-render passes: every entry is rendered at the
/// short pass once — a long compatibility line is what outruns the budget —
/// and the lengths cached, prefix sums over the entries and the names the
/// overflow line would carry. The fitting `kept` is then found by arithmetic
/// alone, and the one catalog returned is the one built.
fn short_catalog_within(skills: &[&SkillMeta], max_chars: usize) -> Option<String> {
    let pass = DESCRIPTION_PASSES.saturating_sub(1);
    let entries: Vec<String> = skills
        .iter()
        .map(|skill| render_entry(skill, pass))
        .collect();
    let fixed = CATALOG_GUIDANCE
        .len()
        .saturating_add("\n\n<available_skills>\n".len())
        .saturating_add("</available_skills>".len());
    let mut prefixes: Vec<usize> = Vec::with_capacity(entries.len().saturating_add(1));
    prefixes.push(fixed);
    for entry in &entries {
        let next = prefixes
            .last()
            .copied()
            .unwrap_or(fixed)
            .saturating_add(entry.len());
        prefixes.push(next);
    }
    let mut joined_names: Vec<usize> = vec![0; skills.len().saturating_add(1)];
    for index in (0..skills.len()).rev() {
        let after = joined_names
            .get(index.saturating_add(1))
            .copied()
            .unwrap_or(0);
        let name = skills.get(index).map_or(0, |skill| skill.name.len());
        let separator = if index.saturating_add(1) < skills.len() {
            2
        } else {
            0
        };
        if let Some(slot) = joined_names.get_mut(index) {
            *slot = name.saturating_add(separator).saturating_add(after);
        }
    }
    let mut kept = skills.len().saturating_sub(1);
    while kept > 0 {
        let entries_len = prefixes.get(kept).copied().unwrap_or(fixed);
        let more = skills.len().saturating_sub(kept);
        let names_after = joined_names.get(kept).copied().unwrap_or(0);
        let overflow = 1usize
            .saturating_add(more.to_string().len())
            .saturating_add(" more skills: ".len())
            .saturating_add(names_after)
            .saturating_add(1);
        if entries_len.saturating_add(overflow) <= max_chars {
            return Some(assemble_catalog(skills, kept, &entries));
        }
        kept = kept.saturating_sub(1);
    }
    None
}

/// The catalog around `kept` rendered entries: the guidance, the entries, the overflow line for the rest, the closing tag.
///
/// `entries` carry every rendered entry in index order; only the first `kept` are written whole, the rest named by [`overflow_line`].
fn assemble_catalog(skills: &[&SkillMeta], kept: usize, entries: &[String]) -> String {
    let mut out = String::from(CATALOG_GUIDANCE);
    out.push_str("\n\n<available_skills>\n");
    for entry in entries.iter().take(kept) {
        out.push_str(entry);
    }
    if kept < skills.len() {
        out.push_str(&overflow_line(skills, kept));
    }
    out.push_str("</available_skills>");
    out
}

/// One catalog entry: name, scope, description, compatibility when present, location.
///
/// One `<skill>` element; the model matches on the description and loads by the name.
fn render_entry(skill: &SkillMeta, pass: u8) -> String {
    let mut out = format!(
        "<skill name=\"{}\" source=\"{}\">\n",
        attribute(&skill.name),
        scope_name(skill.source.scope)
    );
    writeln!(out, "description: {}", description_at(skill, pass)).ok();
    if let Some(compatibility) = &skill.compatibility {
        writeln!(out, "compatibility: {compatibility}").ok();
    }
    writeln!(out, "location: {}", skill.canonical_md.display()).ok();
    out.push_str("</skill>\n");
    out
}

/// The trailing line naming the skills that did not fit.
///
/// Where the names without room for an entry go; they appear here for as long as the line fits the budget.
fn overflow_line(skills: &[&SkillMeta], kept: usize) -> String {
    let names = skills
        .iter()
        .skip(kept)
        .map(|skill| skill.name.as_str())
        .collect::<Vec<_>>()
        .join(", ");
    let more = skills.len().saturating_sub(kept);
    format!("+{more} more skills: {names}\n")
}

/// The description at a budget pass: full, its first sentence, or its first short stretch.
///
/// Each pass is shorter than the last for any real description.
fn description_at(skill: &SkillMeta, pass: u8) -> String {
    match pass {
        0 => skill.description.clone(),
        1 => take_chars(first_sentence(&skill.description), SENTENCE_MAX_CHARS),
        _ => take_chars(&skill.description, SHORT_MAX_CHARS),
    }
}

/// The first sentence of `text`: up to the first period followed by space or end, or the first line.
///
/// An abbreviation followed by a space ends the sentence early; a budget pass may lose a clause, never a name.
fn first_sentence(text: &str) -> &str {
    let mut chars = text.char_indices().peekable();
    while let Some((index, c)) = chars.next() {
        if c == '\n' {
            return text.get(..index).unwrap_or(text);
        }
        if c == '.' {
            let ends = match chars.peek() {
                None => true,
                Some((_, next)) => next.is_whitespace(),
            };
            if ends {
                let end = index.saturating_add(c.len_utf8());
                return text.get(..end).unwrap_or(text);
            }
        }
    }
    text
}

/// The first `max` characters of `text`, with an ellipsis when something was left out.
///
/// Character-based, so a multibyte description is cut as the reader sees it.
fn take_chars(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_owned();
    }
    let mut out: String = text.chars().take(max.saturating_sub(1)).collect();
    out.push('…');
    out
}

/// The catalog's spelling of a scope.
///
/// The `source` attribute's value; the one word the model sees for provenance.
fn scope_name(scope: SkillScope) -> &'static str {
    match scope {
        SkillScope::Project => "project",
        SkillScope::User => "user",
        SkillScope::Extra => "extra",
    }
}

/// Why an activation could not be rendered under its budget.
///
/// Returned instead of an oversized render: the fixed parts are never cut, so a budget they alone exceed leaves nothing to render into.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ActivationError {
    /// The render's fixed parts exceed the budget, so no body could fit beside them.
    ///
    /// `fixed` counts the header, the compatibility line, the resource listing, the closing tags and the truncation footer a cut body would owe; `resources` is how many bundled files the listing names. The skill loads under a larger `[skills] max_body_bytes`, or with fewer bundled files.
    FixedTooLarge {
        /// The bytes the fixed parts take, the footer included.
        ///
        /// The count the error message prints, so a user can see how far past the budget the skill runs.
        fixed: usize,

        /// The budget they had to fit.
        ///
        /// The `[skills] max_body_bytes` figure in effect when the activation was rendered.
        max: usize,

        /// The bundled files the listing carries.
        ///
        /// One line per file in the listing; twenty long names are enough to outgrow a kilobyte.
        resources: usize,
    },
}

/// The text an activation returns: the body, wrapped and substituted, and the resources listed.
///
/// The shape is the standard's implementor guide's: a `<skill_content>` element
/// naming the skill, the absolute skill directory, the note that bundled files
/// are read with `resource`, the compatibility line when the skill has one,
/// the body with its placeholders substituted, and — when
/// arguments were supplied and no placeholder consumed them — an
/// `ARGUMENTS:` line after the body. Then `<skill_resources>`, the bundled
/// paths one per line in sorted order, or `(none)`.
///
/// The whole render is bounded by `max_bytes`, in one pass: the fixed parts are
/// laid down first and the body streams into the room they leave, so a body
/// whose placeholders expand a thousandfold never materializes at that size —
/// the expansion is cut where the budget ends, on a character boundary, with a
/// footer naming the budget. A body that fits is returned whole. The fixed
/// parts are never cut: when they alone, with the footer, exceed the budget,
/// the activation is refused rather than returned oversized.
///
/// # Errors
///
/// [`ActivationError::FixedTooLarge`] when the fixed parts leave no room for a body.
pub fn activation_text(
    meta: &SkillMeta,
    body: &str,
    resources: &[String],
    args: Option<&str>,
    ctx: ActivationContext<'_>,
    max_bytes: usize,
) -> Result<String, ActivationError> {
    let consumed = consumes_arguments(body, meta, args);
    let owed = args.filter(|_| !consumed);
    let fixed = wrap(meta, resources, owed, "");
    let footer = format!("\n[skill truncated at {max_bytes} bytes]");
    let fixed_len = fixed.len().saturating_add(footer.len());
    if fixed_len > max_bytes {
        return Err(ActivationError::FixedTooLarge {
            fixed: fixed_len,
            max: max_bytes,
            resources: resources.len(),
        });
    }
    let room = max_bytes.saturating_sub(fixed_len);
    let rendered = substitute(body, meta, args, ctx, room.saturating_add(footer.len()));
    let body_text = if rendered.cut {
        truncate_at_char_boundary(&rendered.text, room, &footer)
    } else {
        rendered.text
    };
    Ok(wrap(meta, resources, owed, &body_text))
}

/// The activation around `body`: everything but the body itself.
///
/// The fixed parts of [`activation_text`], assembled in their final order, so the body's room is measured against the render as it will stand — header, compatibility line, the body, the `ARGUMENTS:` line when one is owed, the closing tag, and the listing.
fn wrap(meta: &SkillMeta, resources: &[String], owed: Option<&str>, body: &str) -> String {
    let mut out = format!("<skill_content name=\"{}\">\n", attribute(&meta.name));
    writeln!(out, "Skill directory: {}", meta.skill_dir.display()).ok();
    out.push_str(
        "Relative paths in this skill are relative to the skill directory. Read bundled files with the\n\
         Skill tool's `resource` field (for example resource: \"FORMS.md\").\n",
    );
    if let Some(compatibility) = &meta.compatibility {
        writeln!(out, "compatibility: {compatibility}").ok();
    }
    out.push('\n');
    out.push_str(body);
    if let Some(args) = owed {
        out.push_str("\n\nARGUMENTS: ");
        out.push_str(args);
    }
    out.push_str("\n</skill_content>\n<skill_resources>\n");
    let mut sorted = resources.to_vec();
    sorted.sort();
    if sorted.is_empty() {
        out.push_str("(none)\n");
    } else {
        for resource in sorted {
            out.push_str(&resource);
            out.push('\n');
        }
    }
    out.push_str("</skill_resources>");
    out
}

/// The text a bundled file returns: its content under a header naming skill and path.
///
/// The content is cut at `max_bytes` on a character boundary with
/// [`truncate_at_char_boundary`]'s footer, so one resource cannot spend the
/// whole of a tool result.
#[must_use]
pub fn resource_text(meta: &SkillMeta, rel: &str, content: &str, max_bytes: usize) -> String {
    let footer = format!("\n[resource truncated at {max_bytes} bytes]");
    let body = truncate_at_char_boundary(content, max_bytes, &footer);
    format!(
        "<skill_resource skill=\"{}\" path=\"{}\">\n{body}\n</skill_resource>",
        attribute(&meta.name),
        attribute(rel)
    )
}

/// Cut `text` to `max_bytes` bytes on a character boundary and append `footer`.
///
/// A cut that lands mid-code-point would produce a broken string; this one
/// steps back to the boundary before the limit, so the head is always valid
/// and the footer always follows a whole character. Under the limit, the
/// text is returned as it was.
#[must_use]
pub fn truncate_at_char_boundary(text: &str, max_bytes: usize, footer: &str) -> String {
    if text.len() <= max_bytes {
        return text.to_owned();
    }
    let room = max_bytes.saturating_sub(footer.len()).min(text.len());
    let head = text.get(..text.floor_char_boundary(room)).unwrap_or("");
    format!("{head}{footer}")
}

/// A body's substitution: the rendered text, and what became of it.
///
/// The whole answer to what a body would render to under a bound: the text itself, whether argument placeholders took the arguments, and whether the bound ended the render early.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Substitution {
    /// The body with its placeholders replaced, never longer than the bound it was given.
    ///
    /// A cut render ends at a character boundary where the bound fell.
    pub text: String,

    /// Whether an argument placeholder was replaced anywhere in the body.
    ///
    /// Decided over the whole body, past a cut too, so the `ARGUMENTS:` line a wrap owes is judged by what the body would have taken, not by what the budget kept.
    pub consumed: bool,

    /// Whether the bound ended the render before the body did.
    ///
    /// True whenever any text was left out; the caller owes such a render a footer.
    pub cut: bool,
}

/// Substitute a body's placeholders into at most `max_bytes`; returns the render and what became of it.
///
/// Always substituted: `${CLAUDE_SKILL_DIR}`, `${CLAUDE_PROJECT_DIR}`,
/// `${CLAUDE_SESSION_ID}`. Only when `args` is `Some`: `$ARGUMENTS` and `$0`
/// as the whole argument string, `$1`… as its shell-style words, and `$name`
/// for every name in the skill's `arguments` list, positionally. A `$word`
/// outside that list is left as written — a shell snippet in a skill must
/// survive — and with no arguments every argument placeholder is left as
/// written too. A backslash before a recognised placeholder makes it literal
/// and goes with it; a backslash anywhere else — before a `$word` that is not
/// a placeholder, such as `$HOME` — is copied as written.
///
/// The render is streamed under `max_bytes`: no replacement is ever built into
/// a string longer than the bound, so a body of repeated `$ARGUMENTS` with
/// long arguments expands only as far as the bound and then stops, whatever
/// its full size would have been. The argument string is tokenized at most
/// once per render, on the first word placeholder that is actually written;
/// once the bound has fallen, the scan is marker-only — it keeps counting
/// argument placeholders for `consumed`, and builds no word and no
/// replacement, so a body of hundreds of thousands of placeholders costs the
/// scan and nothing else. `consumed` is decided over the whole body, past the
/// cut too, so the render's fixed parts are judged exactly.
#[must_use]
pub fn substitute(
    text: &str,
    meta: &SkillMeta,
    args: Option<&str>,
    ctx: ActivationContext<'_>,
    max_bytes: usize,
) -> Substitution {
    let mut out = Bounded::new(max_bytes);
    let mut consumed = false;
    let mut words: Option<Vec<String>> = None;
    for piece in pieces(text, meta, args) {
        match piece {
            Piece::Verbatim(part) => out.push(part),
            Piece::Slot(slot) => {
                consumed = consumed || slot.is_argument();
                if out.cut {
                    continue;
                }
                match slot {
                    Slot::SkillDir => out.push(&meta.skill_dir.display().to_string()),
                    Slot::ProjectDir => out.push(ctx.cwd),
                    Slot::SessionId => out.push(ctx.session_id),
                    Slot::WholeArguments => out.push(args.unwrap_or_default()),
                    Slot::Word(index) => {
                        let words =
                            words.get_or_insert_with(|| args.map_or_else(Vec::new, shell_words));
                        if let Some(word) = words.get(index) {
                            out.push(word);
                        }
                    }
                }
            }
        }
    }
    let cut = out.cut;
    Substitution {
        text: out.finish(),
        consumed,
        cut,
    }
}

/// Whether any argument placeholder in `text` would be replaced under `args`.
///
/// The whole-body question [`activation_text`] asks before it lays down the `ARGUMENTS:` line; a body that takes its arguments anywhere is a body that took them, wherever the budget later cuts.
fn consumes_arguments(text: &str, meta: &SkillMeta, args: Option<&str>) -> bool {
    pieces(text, meta, args).any(|piece| matches!(piece, Piece::Slot(slot) if slot.is_argument()))
}

/// One stretch of a body as the substitution sees it.
///
/// The body decomposed into what is copied and what is a recognised placeholder, in the order the render writes them.
enum Piece<'a> {
    /// Body text copied as it stands.
    ///
    /// A stretch between placeholders, or the marker of one a backslash made literal; the slice borrows the body.
    Verbatim(&'a str),

    /// A recognised placeholder, by marker only.
    ///
    /// What it stands for is written by [`substitute`]; nothing is materialized here, so a marker past the bound costs nothing to carry.
    Slot(Slot),
}

/// The body as pieces: verbatim stretches and placeholder markers, in order.
///
/// The scan behind [`substitute`] and [`consumes_arguments`], so the two cannot disagree about what a placeholder is worth. A backslash before a recognised placeholder ends the verbatim stretch before the backslash and the marker itself follows as its own verbatim piece, marker intact; a backslash before anything else stays in the verbatim text it was written in.
fn pieces<'a>(
    text: &'a str,
    meta: &'a SkillMeta,
    args: Option<&'a str>,
) -> impl Iterator<Item = Piece<'a>> + 'a {
    Scan {
        rest: text,
        meta,
        args,
        queued: None,
    }
}

/// The cursor of [`pieces`]: what is left of the body, and a piece waiting to be yielded.
///
/// Each step takes one `$` at a time: the verbatim stretch before it, and then either the placeholder's marker or the literal marker.
struct Scan<'a> {
    /// The body not yet scanned.
    ///
    /// From the start of the body at first, and from each placeholder's end as the scan advances.
    rest: &'a str,

    /// The skill the placeholders read.
    ///
    /// Supplies the `arguments` list the named placeholders resolve against.
    meta: &'a SkillMeta,

    /// The user's argument string, when supplied.
    ///
    /// `None` leaves every argument placeholder literal.
    args: Option<&'a str>,

    /// A piece the last step produced ahead of its turn.
    ///
    /// A step can produce two pieces — the verbatim stretch before a marker, or the kept text before an escaped one — and the second waits here.
    queued: Option<Piece<'a>>,
}

impl<'a> Iterator for Scan<'a> {
    type Item = Piece<'a>;

    fn next(&mut self) -> Option<Piece<'a>> {
        if let Some(piece) = self.queued.take() {
            return Some(piece);
        }
        if self.rest.is_empty() {
            return None;
        }
        let Some(dollar) = self.rest.find('$') else {
            let verbatim = self.rest;
            self.rest = "";
            return Some(Piece::Verbatim(verbatim));
        };
        let (before, at) = self.rest.split_at(dollar);
        let escaped = before.ends_with('\\');
        let found = placeholder(at, self.meta, self.args);
        if !escaped && let Some((len, slot)) = found {
            let replaced = Piece::Slot(slot);
            self.rest = at.get(len..).unwrap_or("");
            if before.is_empty() {
                return Some(replaced);
            }
            self.queued = Some(replaced);
            return Some(Piece::Verbatim(before));
        }
        let escaped_placeholder = escaped && found.is_some();
        let skip = if escaped_placeholder {
            found.map_or(1, |(len, _)| len)
        } else {
            1
        };
        let kept = if escaped_placeholder {
            before
                .get(..before.len().saturating_sub(1))
                .unwrap_or(before)
        } else {
            before
        };
        let marker = at.get(..skip).unwrap_or("");
        self.rest = at.get(skip..).unwrap_or("");
        if kept.is_empty() {
            return Some(Piece::Verbatim(marker));
        }
        self.queued = Some(Piece::Verbatim(marker));
        Some(Piece::Verbatim(kept))
    }
}

/// A string under construction that never grows past its bound.
///
/// The writer behind [`substitute`]: every push is clipped to the room left, on a character boundary, so the expansion a hostile placeholder pattern would produce is never allocated.
struct Bounded {
    /// What has been written.
    ///
    /// The render so far, never longer than the bound.
    out: String,

    /// Bytes still unwritten.
    ///
    /// Shrinks with every push; once zero, nothing more fits.
    room: usize,

    /// Whether a push was clipped.
    ///
    /// Set the first time text did not fit whole; after that every push is dropped.
    cut: bool,
}

impl Bounded {
    /// A writer with room for `max_bytes`.
    ///
    /// Nothing is written until a push arrives; the bound is the whole budget this writer may spend.
    fn new(max_bytes: usize) -> Self {
        Self {
            out: String::new(),
            room: max_bytes,
            cut: false,
        }
    }

    /// Append `text`, or as much of it as the room holds on a character boundary.
    ///
    /// A clipped push sets `cut`; later pushes are dropped, since nothing of them could fit.
    fn push(&mut self, text: &str) {
        if self.cut || text.is_empty() {
            if !text.is_empty() {
                self.cut = true;
            }
            return;
        }
        let kept = truncate_at_char_boundary(text, self.room, "");
        self.cut = kept.len() < text.len();
        self.room = self.room.saturating_sub(kept.len());
        self.out.push_str(&kept);
    }

    /// The written text.
    ///
    /// What survived the bound, in push order.
    fn finish(self) -> String {
        self.out
    }
}

/// What a recognised placeholder stands for, by name only.
///
/// Nothing is materialized until [`substitute`] writes the slot, so a marker past the bound — or in a [`consumes_arguments`] scan — costs no allocation. Fixed slots come from the session and are always written; argument slots only exist when the user supplied arguments, which is what marks them consumed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Slot {
    /// `${CLAUDE_SKILL_DIR}`: the skill directory, as discovered.
    ///
    /// Written as `skill_dir` carries it — the spelling the user reads, never the anchor.
    SkillDir,

    /// `${CLAUDE_PROJECT_DIR}`: the session's working directory.
    ///
    /// Written as the activation context carries it.
    ProjectDir,

    /// `${CLAUDE_SESSION_ID}`: the session's id.
    ///
    /// Written as the host spells it.
    SessionId,

    /// `$ARGUMENTS` and `$0`: the whole argument string, as the user typed it.
    ///
    /// Never tokenized: quotes and all, the string stands as given.
    WholeArguments,

    /// `$N` or `$name`: the zero-based word of the argument string's shell-style split.
    ///
    /// The word the shell would hand `$N`; an index past the words writes nothing.
    Word(usize),
}

impl Slot {
    /// Whether the slot stands for the user's arguments.
    ///
    /// The flag the `ARGUMENTS:` line is decided by.
    fn is_argument(self) -> bool {
        matches!(self, Self::WholeArguments | Self::Word(_))
    }
}

/// The placeholder at the start of `at`, if there is one: its length and what it stands for.
///
/// `None` when `at` does not open a placeholder dch substitutes — no marker
/// at all, an unknown `$word`, or any argument placeholder while no arguments
/// were supplied — and the caller copies the text verbatim. A recognised
/// word whose index is past the arguments writes nothing, so `$3` of a
/// two-word invocation leaves nothing behind.
fn placeholder(at: &str, meta: &SkillMeta, args: Option<&str>) -> Option<(usize, Slot)> {
    for (name, slot) in [
        ("${CLAUDE_SKILL_DIR}", Slot::SkillDir),
        ("${CLAUDE_PROJECT_DIR}", Slot::ProjectDir),
        ("${CLAUDE_SESSION_ID}", Slot::SessionId),
    ] {
        if at.starts_with(name) {
            return Some((name.len(), slot));
        }
    }
    let after = at.get(1..)?;
    let word_len = ident_len(after);
    let word = after.get(..word_len).filter(|w| !w.is_empty())?;
    args?;
    let len = word_len.saturating_add(1);
    let slot = match word {
        "ARGUMENTS" => Slot::WholeArguments,
        digits if digits.chars().all(|c| c.is_ascii_digit()) => {
            match digits.parse::<usize>().ok()? {
                0 => Slot::WholeArguments,
                word => Slot::Word(word.saturating_sub(1)),
            }
        }
        named if meta.arguments.iter().any(|a| a == named) => {
            Slot::Word(meta.arguments.iter().position(|a| a == named)?)
        }
        _ => return None,
    };
    Some((len, slot))
}

/// The length of the identifier at the start of `text`: letters, digits, underscores.
///
/// Where a `$word` ends; zero when the next character cannot start one.
fn ident_len(text: &str) -> usize {
    let mut len: usize = 0;
    for c in text.chars() {
        if c.is_alphanumeric() || c == '_' {
            len = len.saturating_add(c.len_utf8());
        } else {
            break;
        }
    }
    len
}

/// The shell-style words of `args`: whitespace-separated, with quotes grouping.
///
/// How `$1`… and `$name` read the argument string, so `/skill pdf "my file.pdf" out.pdf` gives `$1` the whole `my file.pdf` and `$2` `out.pdf`. Single quotes keep everything literal; double quotes keep everything but a backslash, which there escapes a quote or another backslash; an unquoted backslash escapes the next character; an unterminated quote runs to the end of the string. Empty quoted words count as words. `$0` and `$ARGUMENTS` never come through here — they take the string as the user typed it.
fn shell_words(args: &str) -> Vec<String> {
    let mut words = Vec::new();
    let mut word = String::new();
    let mut started = false;
    let mut chars = args.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\'' => {
                started = true;
                for c in chars.by_ref() {
                    if c == '\'' {
                        break;
                    }
                    word.push(c);
                }
            }
            '"' => {
                started = true;
                while let Some(c) = chars.next() {
                    match c {
                        '"' => break,
                        '\\' if chars
                            .peek()
                            .is_some_and(|next| *next == '"' || *next == '\\') =>
                        {
                            if let Some(next) = chars.next() {
                                word.push(next);
                            }
                        }
                        other => word.push(other),
                    }
                }
            }
            '\\' => {
                started = true;
                if let Some(next) = chars.next() {
                    word.push(next);
                }
            }
            c if c.is_whitespace() => {
                if started {
                    words.push(std::mem::take(&mut word));
                    started = false;
                }
            }
            c => {
                started = true;
                word.push(c);
            }
        }
    }
    if started {
        words.push(word);
    }
    words
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::skills::index::{RootLabel, SkillSource};
    use std::path::PathBuf;

    fn meta(name: &str, description: &str) -> SkillMeta {
        SkillMeta {
            name: name.to_owned(),
            description: description.to_owned(),
            skill_dir: PathBuf::from(format!("/skills/{name}")),
            canonical_md: PathBuf::from(format!("/skills/{name}/SKILL.md")),
            canonical_dir: PathBuf::from(format!("/skills/{name}")),
            source: SkillSource {
                scope: SkillScope::User,
                label: RootLabel::Dch,
                root: PathBuf::from("/skills"),
                depth: 0,
            },
            license: None,
            compatibility: None,
            allowed_tools: None,
            model_invocable: true,
            user_invocable: true,
            argument_hint: None,
            arguments: Vec::new(),
        }
    }

    fn ctx() -> ActivationContext<'static> {
        ActivationContext {
            cwd: "/work/repo",
            session_id: "sess-1",
        }
    }

    #[test]
    fn catalog_shortens_then_names_only_within_budget() {
        let skills: Vec<SkillMeta> = (0..30)
            .map(|i| {
                let filler =
                    "with a great deal of further explanation that nobody needs in a catalog. "
                        .repeat(4);
                meta(
                    &format!("skill-{i:02}"),
                    &format!("Does task number {i}. {filler}"),
                )
            })
            .collect();
        let refs: Vec<&SkillMeta> = skills.iter().collect();

        let full = catalog_fragment(&refs, 4_000).expect("a catalog");
        assert!(full.len() <= 4_000, "{}", full.len());
        for skill in &skills {
            assert!(
                full.contains(&format!("<skill name=\"{}\"", skill.name)),
                "{}",
                skill.name
            );
        }
        assert!(
            full.contains("description: Does task number 7.") || full.contains('+'),
            "shortened or named"
        );
        assert!(
            !full.contains("nobody needs in a catalog. with a great deal"),
            "the full text survived"
        );

        let tight = catalog_fragment(&refs, 2_200).expect("a catalog");
        assert!(tight.len() <= 2_200, "{}", tight.len());
        for skill in &skills {
            assert!(tight.contains(&skill.name), "every name: {}", skill.name);
        }
        assert!(
            tight.contains("more skills:"),
            "the overflow line names the rest:\n{tight}"
        );

        let tiny = catalog_fragment(&refs, 300).expect("a catalog");
        assert!(tiny.len() <= 300);
    }

    #[test]
    fn a_catalog_whose_entries_cannot_fit_is_measured_once_not_rendered_per_count() {
        let skills: Vec<SkillMeta> = (0..2_000)
            .map(|index| {
                let mut skill = meta(&format!("skill-{index:04}"), "Does a thing.");
                skill.compatibility = Some("x".repeat(8 * 1_024));
                skill
            })
            .collect();
        let refs: Vec<&SkillMeta> = skills.iter().collect();
        let started = std::time::Instant::now();
        let catalog = catalog_fragment(&refs, 8_000).expect("a catalog");
        let elapsed = started.elapsed();
        assert!(catalog.len() <= 8_000, "{}", catalog.len());
        assert!(
            catalog.contains("+2000 more skills: skill-0000, skill-0001"),
            "no entry fits an 8 KiB compatibility, so every name lands in the overflow line: {catalog}"
        );
        assert!(!catalog.contains("<skill name="), "no whole entry survived");
        assert!(
            elapsed < std::time::Duration::from_secs(1),
            "two thousand entries whose short form cannot fit were rendered once per kept count: {elapsed:?}"
        );
    }

    #[test]
    fn no_skills_no_catalog() {
        assert_eq!(catalog_fragment(&[], 8_000), None);
    }

    #[test]
    fn catalog_fragment_is_deterministic_and_sorted() {
        let skills = [
            meta("zeta", "Last alphabetically."),
            meta("alpha", "First alphabetically."),
            meta("with-compat", "Has a compatibility line."),
        ];
        let mut compat = skills[2].clone();
        compat.compatibility = Some("Requires qpdf".to_owned());
        let skills = [skills[0].clone(), skills[1].clone(), compat];
        let refs: Vec<&SkillMeta> = skills.iter().collect();
        let a = catalog_fragment(&refs, 8_000).expect("a catalog");
        let b = catalog_fragment(&refs, 8_000).expect("a catalog");
        assert_eq!(a, b);
        let alpha = a.find("<skill name=\"alpha\"").expect("alpha listed");
        let with = a
            .find("<skill name=\"with-compat\"")
            .expect("with-compat listed");
        let zeta = a.find("<skill name=\"zeta\"").expect("zeta listed");
        assert!(
            alpha < with && with < zeta,
            "BTreeMap order: the caller's order is the index's"
        );
        assert!(a.contains("compatibility: Requires qpdf"));
        assert!(a.contains("location: /skills/with-compat/SKILL.md"));
        assert!(a.starts_with(CATALOG_GUIDANCE));
    }

    /// The bound every unbounded-looking test renders under: larger than any body here.
    ///
    /// A mebibyte, so a fixture that fits its own budget renders whole and the bound never decides a test's outcome.
    const ROOMY: usize = 1 << 20;

    #[test]
    fn substitute_claude_vars_and_arguments() {
        let mut m = meta("x", "d");
        m.arguments = vec!["issue".to_owned()];
        let body = "dir=${CLAUDE_SKILL_DIR} project=${CLAUDE_PROJECT_DIR} sid=${CLAUDE_SESSION_ID}\nall=$ARGUMENTS zero=$0 one=$1 issue=$issue";
        let done = substitute(body, &m, Some("fix the login"), ctx(), ROOMY);
        assert!(done.text.contains("dir=/skills/x"));
        assert!(done.text.contains("project=/work/repo"));
        assert!(done.text.contains("sid=sess-1"));
        assert!(done.text.contains("all=fix the login"));
        assert!(done.text.contains("zero=fix the login"));
        assert!(done.text.contains("one=fix"));
        assert!(done.text.contains("issue=fix"));
        assert!(done.consumed);
        assert!(!done.cut);

        let done = substitute(body, &m, None, ctx(), ROOMY);
        assert!(
            done.text.contains("dir=/skills/x"),
            "the braced three substitute always"
        );
        assert!(
            done.text
                .contains("all=$ARGUMENTS zero=$0 one=$1 issue=$issue")
        );
        assert!(!done.consumed);
    }

    #[test]
    fn positional_and_named_placeholders_read_quoted_words() {
        let mut m = meta("x", "d");
        m.arguments = vec!["from".to_owned(), "to".to_owned()];
        let done = substitute(
            "one=[$1] two=[$2] three=[$3] from=[$from] to=[$to] all=[$ARGUMENTS]",
            &m,
            Some("\"my file.pdf\" out' put.pdf'"),
            ctx(),
            ROOMY,
        );
        assert_eq!(
            done.text,
            "one=[my file.pdf] two=[out put.pdf] three=[] from=[my file.pdf] to=[out put.pdf] all=[\"my file.pdf\" out' put.pdf']",
            "quotes group a word and never survive into it; the whole string stays as typed"
        );
        assert_eq!(
            shell_words("a \"b c\" '' \"d\\\"e\" f\\ g"),
            vec![
                "a".to_owned(),
                "b c".to_owned(),
                String::new(),
                "d\"e".to_owned(),
                "f g".to_owned()
            ],
            "an empty quoted word is a word; a backslash escapes inside double quotes and out"
        );
        assert_eq!(
            shell_words("  spaced\tout  "),
            vec!["spaced".to_owned(), "out".to_owned()]
        );
        assert_eq!(
            shell_words("\"unterminated"),
            vec!["unterminated".to_owned()]
        );
        assert_eq!(shell_words(""), Vec::<String>::new());
    }

    #[test]
    fn substitute_leaves_backslash_escaped_placeholders() {
        let m = meta("x", "d");
        let done = substitute(
            "\\$1.00 costs \\$ARGUMENTS and \\${CLAUDE_SKILL_DIR}",
            &m,
            Some("a b"),
            ctx(),
            ROOMY,
        );
        assert_eq!(done.text, "$1.00 costs $ARGUMENTS and ${CLAUDE_SKILL_DIR}");
        assert!(!done.consumed);
        let done = substitute(
            "price \\$5 and \\\\$1 and a lone $",
            &m,
            Some("a"),
            ctx(),
            ROOMY,
        );
        assert_eq!(done.text, "price $5 and \\$1 and a lone $");
    }

    #[test]
    fn a_backslash_before_an_unknown_variable_stays_where_it_was_written() {
        let m = meta("x", "d");
        let done = substitute(
            "echo \\$HOME and \\${HOME} and \\$1",
            &m,
            Some("a"),
            ctx(),
            ROOMY,
        );
        assert_eq!(
            done.text, "echo \\$HOME and \\${HOME} and $1",
            "the escape stays before a name no placeholder claims; a recognised placeholder keeps its own rule"
        );
        assert!(!done.consumed);
    }

    #[test]
    fn substitute_leaves_unknown_names_and_shell_variables_alone() {
        let m = meta("x", "d");
        let done = substitute(
            "export PATH=$PATH; see $HOME and $1",
            &m,
            Some("word"),
            ctx(),
            ROOMY,
        );
        assert_eq!(done.text, "export PATH=$PATH; see $HOME and word");
    }

    #[test]
    fn named_placeholders_resolve_against_the_arguments_list_positionally() {
        let mut m = meta("x", "d");
        m.arguments = vec!["first".to_owned(), "second".to_owned()];
        let done = substitute(
            "$second then $first then $missing",
            &m,
            Some("alpha beta"),
            ctx(),
            ROOMY,
        );
        assert_eq!(done.text, "beta then alpha then $missing");
    }

    #[test]
    fn placeholders_past_the_cap_cost_the_scan_and_nothing_else() {
        let mut m = meta("x", "d");
        m.arguments = vec!["first".to_owned()];
        let words: Vec<String> = (0..8_192).map(|index| format!("w{index}")).collect();
        let arguments = words.join(" ");
        let body = "$1 ".repeat(4_000);
        let started = std::time::Instant::now();
        let whole = substitute(&body, &m, Some(&arguments), ctx(), 50_000);
        let elapsed = started.elapsed();
        assert!(!whole.cut && whole.consumed);
        assert_eq!(whole.text.len(), 12_000, "every placeholder was written");
        assert!(
            elapsed < std::time::Duration::from_millis(500),
            "four thousand `$1` placeholders against eight thousand words, re-tokenized per placeholder, cost {elapsed:?}"
        );
        let started = std::time::Instant::now();
        let done = substitute(&body, &m, Some(&arguments), ctx(), 100);
        let elapsed = started.elapsed();
        assert!(done.cut && done.consumed);
        assert!(done.text.starts_with("w0 w0 "), "{:?}", done.text);
        assert_eq!(done.text.len(), 100);
        assert!(
            elapsed < std::time::Duration::from_millis(500),
            "the same placeholders past a 100-byte cap cost {elapsed:?}"
        );

        let long = "y".repeat(64 * 1_024);
        let body = "$ARGUMENTS ".repeat(65_536);
        let started = std::time::Instant::now();
        let done = substitute(&body, &m, Some(&long), ctx(), 100);
        let elapsed = started.elapsed();
        assert!(done.cut && done.consumed);
        assert_eq!(
            done.text,
            "y".repeat(100),
            "the head of one replacement fills the cap"
        );
        assert!(
            elapsed < std::time::Duration::from_millis(500),
            "sixty-five thousand whole-argument placeholders past the cap cost {elapsed:?}"
        );
    }

    #[test]
    fn substitute_streams_under_its_bound_whatever_the_expansion() {
        let m = meta("x", "d");
        let body = "$ARGUMENTS ".repeat(32_768);
        let arguments = "a".repeat(32 * 1_024);
        let done = substitute(&body, &m, Some(&arguments), ctx(), 8_000);
        assert!(
            done.cut,
            "a body that would expand a thousand times over is cut at the bound"
        );
        assert!(done.text.len() <= 8_000, "{}", done.text.len());
        assert!(done.consumed, "the whole-body verdict stands past the cut");
        assert!(
            !done.text.contains('\u{fffd}'),
            "the cut lands on a character"
        );
    }

    #[test]
    fn render_activation_wraps_and_lists_resources() {
        let mut m = meta("pdf", "d");
        m.compatibility = Some("Requires qpdf".to_owned());
        let text = activation_text(
            &m,
            "Body line one.\n${CLAUDE_PROJECT_DIR}",
            &["scripts/fill.py".to_owned(), "FORMS.md".to_owned()],
            None,
            ctx(),
            ROOMY,
        )
        .expect("renders");
        assert!(text.starts_with("<skill_content name=\"pdf\">\n"));
        assert!(text.contains("Skill directory: /skills/pdf\n"));
        assert!(text.contains("compatibility: Requires qpdf\n"));
        assert!(text.contains("\n\nBody line one.\n/work/repo\n</skill_content>"));
        assert!(text.contains("<skill_resources>\nFORMS.md\nscripts/fill.py\n</skill_resources>"));
        assert!(!text.contains("ARGUMENTS:"), "no arguments were supplied");
    }

    #[test]
    fn activation_appends_arguments_when_no_placeholder_took_them() {
        let m = meta("x", "d");
        let text = activation_text(&m, "Just a body.", &[], Some("do it now"), ctx(), ROOMY)
            .expect("renders");
        assert!(text.contains("Just a body.\n\nARGUMENTS: do it now\n</skill_content>"));
        let taken = activation_text(
            &m,
            "Use $ARGUMENTS here.",
            &[],
            Some("do it now"),
            ctx(),
            ROOMY,
        )
        .expect("renders");
        assert!(
            !taken.contains("ARGUMENTS: do"),
            "the placeholder consumed them"
        );
        assert!(taken.contains("(none)"), "an empty resource list says so");
    }

    #[test]
    fn an_expanding_body_is_cut_to_the_budget_with_its_wrapper_whole() {
        let m = meta("x", "d");
        let body = "$ARGUMENTS ".repeat(32_768);
        let arguments = "needle ".repeat(6_000);
        let text = activation_text(
            &m,
            &body,
            &["REFERENCE.md".to_owned()],
            Some(&arguments),
            ctx(),
            4_096,
        )
        .expect("renders");
        assert!(text.len() <= 4_096, "{}", text.len());
        assert!(text.contains("[skill truncated at 4096 bytes]"), "{text}");
        assert!(
            text.ends_with("</skill_content>\n<skill_resources>\nREFERENCE.md\n</skill_resources>"),
            "{text}"
        );
        assert!(
            text.contains("needle needle"),
            "the head of the expansion survives the cut: the body is not dropped whole"
        );
        assert!(
            !text.contains("ARGUMENTS:"),
            "the expansion took the arguments"
        );
        assert!(!text.contains('\u{fffd}'), "the cut lands on a character");
    }

    #[test]
    fn an_activation_whose_fixed_parts_cannot_fit_is_refused() {
        let mut m = meta("x", "d");
        m.compatibility = Some("Requires qpdf".to_owned());
        let resources: Vec<String> = (0..20)
            .map(|i| format!("references/{i}-a-resource-name-of-about-sixty-bytes-long.md"))
            .collect();
        let refused = activation_text(&m, "Body.", &resources, None, ctx(), 1_024)
            .expect_err("the listing alone is past a kilobyte");
        let ActivationError::FixedTooLarge {
            fixed,
            max,
            resources: listed,
        } = refused;
        assert_eq!((max, listed), (1_024, 20));
        assert!(fixed > max, "the fixed parts outgrow the budget: {fixed}");
        assert_eq!(
            activation_text(
                &m,
                "A body twice as long does not move the figure.",
                &resources,
                None,
                ctx(),
                1_024,
            )
            .expect_err("still refused"),
            refused,
            "the figure counts the fixed parts alone, the body is not in it"
        );
        assert!(
            activation_text(&m, "Body.", &resources, None, ctx(), 2_048).is_ok(),
            "the same skill fits under twice the budget"
        );
        let whole = activation_text(&m, "Body.", &resources, None, ctx(), 1_500).expect("renders");
        assert!(
            whole.contains("\n\nBody.\n</skill_content>") && !whole.contains("truncated"),
            "a body that fits the room the listing leaves is returned whole: {whole}"
        );
        assert!(whole.len() <= 1_500);
        let cut = activation_text(
            &m,
            "A body that is longer than the room the listing leaves.",
            &resources,
            None,
            ctx(),
            1_498,
        )
        .expect("renders");
        assert!(cut.contains("[skill truncated at 1498 bytes]"), "{cut}");
        assert!(
            !cut.contains("A body"),
            "no body survived the listing — and the footer says so"
        );
        assert!(cut.len() <= 1_498);
    }

    #[test]
    fn resource_text_headers_and_truncates() {
        let m = meta("x", "d");
        let text = resource_text(&m, "REFERENCE.md", "short", 1_000);
        assert_eq!(
            text,
            "<skill_resource skill=\"x\" path=\"REFERENCE.md\">\nshort\n</skill_resource>"
        );
        let long = "word ".repeat(50);
        let cut = resource_text(&m, "r.md", &long, 60);
        assert!(cut.contains("[resource truncated at 60 bytes]"));
        let content = cut
            .strip_prefix("<skill_resource skill=\"x\" path=\"r.md\">\n")
            .and_then(|rest| rest.strip_suffix("\n</skill_resource>"))
            .expect("wrapped");
        assert!(
            content.len() <= 60,
            "the footer is counted inside the cap: {}",
            content.len()
        );
        assert!(content.ends_with("[resource truncated at 60 bytes]"));
    }

    #[test]
    fn a_name_with_a_quote_does_not_break_the_catalog_attribute() {
        let fragment = catalog_fragment(&[&meta("a\"b", "d")], 8_000).expect("rendered");
        assert!(
            fragment.contains("<skill name=\"a&quot;b\" source=\"user\">"),
            "{fragment}"
        );
        let resource = resource_text(&meta("a&b", "d"), "r\"q\".md", "text", 1_000);
        assert!(
            resource.starts_with("<skill_resource skill=\"a&amp;b\" path=\"r&quot;q&quot;.md\">"),
            "{resource}"
        );
    }

    #[test]
    fn truncate_lands_on_a_char_boundary_with_footer() {
        let text = "héllo wörld — a multibyte string";
        let cut = truncate_at_char_boundary(text, 8, "…");
        assert_eq!(cut, "héll…", "the footer takes room inside the cap");
        assert_eq!(truncate_at_char_boundary("short", 100, "…"), "short");
    }

    #[test]
    fn first_sentence_stops_at_a_period_or_a_line() {
        assert_eq!(first_sentence("One. Two."), "One.");
        assert_eq!(first_sentence("One.\nTwo"), "One.");
        assert_eq!(first_sentence("No end"), "No end");
        assert_eq!(first_sentence("e.g. this"), "e.g.");
        assert_eq!(take_chars("abcdef", 4), "abc…");
        assert_eq!(take_chars("abc", 4), "abc");
    }
}
