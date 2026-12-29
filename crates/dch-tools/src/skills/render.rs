//! What a skill looks like on the wire: the catalog, an activation, a resource, the placeholders.
//!
//! Pure functions over [`SkillMeta`] and text; nothing here reads a file or
//! knows a filesystem. The catalog is budgeted — every name always appears,
//! and a description shortens in passes before any skill drops to a name —
//! and the activation text is the one body the model ever sees, so its shape
//! is fixed here for every caller alike: the tool, `/skill`, and the headless
//! flag. A body's placeholders are substituted in one implementation; a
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
/// The fragment never exceeds the budget.
#[must_use]
pub fn catalog_fragment(skills: &[&SkillMeta], max_chars: usize) -> Option<String> {
    if skills.is_empty() {
        return None;
    }
    let mut sorted = skills.to_vec();
    sorted.sort_by(|a, b| a.name.cmp(&b.name));
    let skills = sorted.as_slice();
    for pass in 0..DESCRIPTION_PASSES {
        let text = render_catalog(skills, pass, skills.len());
        if text.len() <= max_chars {
            return Some(text);
        }
    }
    let last = DESCRIPTION_PASSES.saturating_sub(1);
    let mut kept = skills.len();
    while kept > 0 {
        let text = render_catalog(skills, last, kept);
        if text.len() <= max_chars {
            return Some(text);
        }
        kept = kept.saturating_sub(1);
    }
    let names = overflow_line(skills, 0);
    Some(truncate_at_char_boundary(&names, max_chars, ""))
}

/// Render the catalog with descriptions at `pass`, listing the first `kept` skills in full.
///
/// The rest are named in the overflow line; the budget loop chooses `kept`.
fn render_catalog(skills: &[&SkillMeta], pass: u8, kept: usize) -> String {
    let mut out = String::from(CATALOG_GUIDANCE);
    out.push_str("\n\n<available_skills>\n");
    for skill in skills.iter().take(kept) {
        out.push_str(&render_entry(skill, pass));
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

/// The text an activation returns: the body, wrapped and substituted, and the resources listed.
///
/// The shape is the standard's implementor guide's: a `<skill_content>` element
/// naming the skill, the absolute skill directory, the note that bundled files
/// are read with `resource`, the compatibility line when the skill has one,
/// the body with its placeholders substituted, and — when
/// arguments were supplied and no placeholder consumed them — an
/// `ARGUMENTS:` line after the body. Then `<skill_resources>`, the bundled
/// paths one per line in sorted order, or `(none)`.
#[must_use]
pub fn activation_text(
    meta: &SkillMeta,
    body: &str,
    resources: &[String],
    args: Option<&str>,
    ctx: ActivationContext<'_>,
) -> String {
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
    let (rendered, consumed) = substitute(body, meta, args, ctx);
    out.push_str(&rendered);
    if let Some(args) = args.filter(|_| !consumed) {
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

/// Substitute a body's placeholders; returns the text and whether an argument was consumed.
///
/// Always substituted: `${CLAUDE_SKILL_DIR}`, `${CLAUDE_PROJECT_DIR}`,
/// `${CLAUDE_SESSION_ID}`. Only when `args` is `Some`: `$ARGUMENTS` and `$0`
/// as the whole argument string, `$1`… as its shell-style words, and `$name`
/// for every name in the skill's `arguments` list, positionally. A `$word`
/// outside that list is left as written — a shell snippet in a skill must
/// survive — and with no arguments every argument placeholder is left as
/// written too. A backslash before any placeholder makes it literal.
fn substitute(
    text: &str,
    meta: &SkillMeta,
    args: Option<&str>,
    ctx: ActivationContext<'_>,
) -> (String, bool) {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    let mut consumed = false;
    while let Some(dollar) = rest.find('$') {
        let (before, at) = rest.split_at(dollar);
        if before.ends_with('\\') {
            out.push_str(
                before
                    .get(..before.len().saturating_sub(1))
                    .unwrap_or(before),
            );
            out.push('$');
            let skip = placeholder(at, meta, args, ctx).map_or(1, |(len, _)| len);
            out.push_str(at.get(1..skip).unwrap_or(""));
            rest = at.get(skip..).unwrap_or("");
            continue;
        }
        out.push_str(before);
        match placeholder(at, meta, args, ctx) {
            Some((len, Placement::Fixed(replacement))) => {
                out.push_str(&replacement);
                rest = at.get(len..).unwrap_or("");
            }
            Some((len, Placement::Argument(replacement))) => {
                out.push_str(&replacement);
                consumed = true;
                rest = at.get(len..).unwrap_or("");
            }
            None => {
                out.push('$');
                rest = at.get(1..).unwrap_or("");
            }
        }
    }
    out.push_str(rest);
    (out, consumed)
}

/// What a placeholder is replaced by.
///
/// Fixed values come from the session; arguments only when the user supplied some — the distinction decides whether an `ARGUMENTS:` line is still owed.
enum Placement {
    /// A session fact: the skill directory, the working directory, or the session id.
    ///
    /// Always substituted.
    Fixed(String),

    /// A part of the user's arguments: the whole string, a positional word, or a named one.
    ///
    /// Substituted only with arguments; marks them consumed.
    Argument(String),
}

/// The placeholder at the start of `at`, if there is one: its length and replacement.
///
/// `None` when `at` does not open a placeholder dch substitutes — no marker
/// at all, an unknown `$word`, or any argument placeholder while no arguments
/// were supplied — and the caller copies the text verbatim. A recognised
/// placeholder whose word is missing from the arguments substitutes to the
/// empty string, so `$3` of a two-word invocation leaves nothing behind.
fn placeholder(
    at: &str,
    meta: &SkillMeta,
    args: Option<&str>,
    ctx: ActivationContext<'_>,
) -> Option<(usize, Placement)> {
    for (name, value) in [
        ("${CLAUDE_SKILL_DIR}", meta.skill_dir.display().to_string()),
        ("${CLAUDE_PROJECT_DIR}", ctx.cwd.to_owned()),
        ("${CLAUDE_SESSION_ID}", ctx.session_id.to_owned()),
    ] {
        if at.starts_with(name) {
            return Some((name.len(), Placement::Fixed(value)));
        }
    }
    let after = at.get(1..)?;
    let word_len = ident_len(after);
    let word = after.get(..word_len).filter(|w| !w.is_empty())?;
    let args = args?;
    let len = word_len.saturating_add(1);
    let replacement = match word {
        "ARGUMENTS" => Some(args.to_owned()),
        digits if digits.chars().all(|c| c.is_ascii_digit()) => {
            word_at(args, digits.parse::<usize>().ok()?)
        }
        named if meta.arguments.iter().any(|a| a == named) => {
            let position = meta.arguments.iter().position(|a| a == named)?;
            word_at(args, position.saturating_add(1))
        }
        _ => return None,
    };
    Some((len, Placement::Argument(replacement.unwrap_or_default())))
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

/// The `n`th word of `args` by shell-style splitting: the whole string for 0, the first word for 1.
///
/// `None` past the end, which the caller renders as the empty string.
fn word_at(args: &str, n: usize) -> Option<String> {
    if n == 0 {
        return Some(args.to_owned());
    }
    args.split_whitespace()
        .nth(n.saturating_sub(1))
        .map(ToOwned::to_owned)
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
            skill_md: PathBuf::from(format!("/skills/{name}/SKILL.md")),
            canonical_md: PathBuf::from(format!("/skills/{name}/SKILL.md")),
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

    #[test]
    fn substitute_claude_vars_and_arguments() {
        let mut m = meta("x", "d");
        m.arguments = vec!["issue".to_owned()];
        let body = "dir=${CLAUDE_SKILL_DIR} project=${CLAUDE_PROJECT_DIR} sid=${CLAUDE_SESSION_ID}\nall=$ARGUMENTS zero=$0 one=$1 issue=$issue";
        let (text, consumed) = substitute(body, &m, Some("fix the login"), ctx());
        assert!(text.contains("dir=/skills/x"));
        assert!(text.contains("project=/work/repo"));
        assert!(text.contains("sid=sess-1"));
        assert!(text.contains("all=fix the login"));
        assert!(text.contains("zero=fix the login"));
        assert!(text.contains("one=fix"));
        assert!(text.contains("issue=fix"));
        assert!(consumed);

        let (text, consumed) = substitute(body, &m, None, ctx());
        assert!(
            text.contains("dir=/skills/x"),
            "the braced three substitute always"
        );
        assert!(text.contains("all=$ARGUMENTS zero=$0 one=$1 issue=$issue"));
        assert!(!consumed);
    }

    #[test]
    fn substitute_leaves_backslash_escaped_placeholders() {
        let m = meta("x", "d");
        let (text, consumed) = substitute(
            "\\$1.00 costs \\$ARGUMENTS and \\${CLAUDE_SKILL_DIR}",
            &m,
            Some("a b"),
            ctx(),
        );
        assert_eq!(text, "$1.00 costs $ARGUMENTS and ${CLAUDE_SKILL_DIR}");
        assert!(!consumed);
    }

    #[test]
    fn substitute_leaves_unknown_names_and_shell_variables_alone() {
        let m = meta("x", "d");
        let (text, _) = substitute(
            "export PATH=$PATH; see $HOME and $1",
            &m,
            Some("word"),
            ctx(),
        );
        assert_eq!(text, "export PATH=$PATH; see $HOME and word");
    }

    #[test]
    fn named_placeholders_resolve_against_the_arguments_list_positionally() {
        let mut m = meta("x", "d");
        m.arguments = vec!["first".to_owned(), "second".to_owned()];
        let (text, _) = substitute(
            "$second then $first then $missing",
            &m,
            Some("alpha beta"),
            ctx(),
        );
        assert_eq!(text, "beta then alpha then $missing");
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
        );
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
        let text = activation_text(&m, "Just a body.", &[], Some("do it now"), ctx());
        assert!(text.contains("Just a body.\n\nARGUMENTS: do it now\n</skill_content>"));
        let taken = activation_text(&m, "Use $ARGUMENTS here.", &[], Some("do it now"), ctx());
        assert!(
            !taken.contains("ARGUMENTS: do"),
            "the placeholder consumed them"
        );
        assert!(taken.contains("(none)"), "an empty resource list says so");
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
