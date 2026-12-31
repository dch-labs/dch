//! The `/skills` listing and the `/skill` loader: the session's skills as the user sees them.
//!
//! The binary owns the index; the display owns the words. [`SkillRow`] is one
//! skill as a row the display prints, [`SkillsNotice`] what the binary hands
//! over after a runner build — the rows, discovery's warnings, the `disable`
//! names that matched — and [`startup_notice_text`] the one line the status
//! row can hold, with [`startup_report`] the lines the transcript keeps.
//! `/skills` lists and details in the transcript, the lane `/help` uses; the
//! refusals are short notices. `/skill <name> [args]` sends
//! [`crate::queue::SessionCommand::LoadSkill`], which the driver renders
//! through the one substitution implementation and runs as the next turn,
//! in the position the invocation holds. No skill text is ever parsed as a
//! command: the rendered prompt goes to the model as the user's words.

use crate::queue::SessionCommand;

use super::TuiApp;

/// The composer prefixes whose completion cycles walk skill names.
///
/// A cycle opened on one of these holds a snapshot of the rows; [`TuiApp::refresh_skills`] retires it when the names change.
const CYCLE_PREFIXES: [&str; 2] = ["/skill ", "/skills "];

/// One skill as the TUI shows it, built by the binary from the session's index.
///
/// The binary maps the session's index onto rows; the display never reads a skill file, so every field here is already resolved.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkillRow {
    /// The invocation name, as `/skills` and `/skill` spell it.
    ///
    /// The index's key — the frontmatter name or the directory's, as discovery
    /// decided.
    pub name: String,

    /// The description's first line; already sanitised by discovery.
    ///
    /// What the listing prints after the em dash; the prompt-safe form, control
    /// characters and angle brackets handled.
    pub description: String,

    /// Where the skill came from: `project`, `user`, or `extra`.
    ///
    /// The listing's parenthesised tag; a user's own skills outrank a
    /// repository's on a collision, which is why the tag is worth printing.
    pub scope: &'static str,

    /// The skill directory, as discovered — shown by `/skills <name>`.
    ///
    /// What `${CLAUDE_SKILL_DIR}` carries into the body; the files themselves resolve against the directory's anchor, the real path discovery recorded, which the display neither sees nor needs.
    pub location: String,

    /// The compatibility note, allowed tools, and invocation flags, when any.
    ///
    /// One line per fact, joined; `allowed-tools` is shown and never enforced,
    /// and the flags say which of `/skill` and the model may run the skill.
    pub detail: String,

    /// The `argument-hint`, when the skill carries one.
    ///
    /// Shown by the detail lines; the completion offers the names, not the hint.
    pub argument_hint: Option<String>,

    /// Whether `/skill <name>` may run it; a model-only skill is listed but refused.
    ///
    /// A `user-invocable: false` skill still appears in `/skills` — the model
    /// loads it on a match — but `/skill` refuses it with a notice saying so.
    pub user_invocable: bool,
}

/// What the binary hands the display after a runner build: the rows and discovery's report.
///
/// Taken at launch by [`TuiApp::set_skills`], which posts the notice and the
/// report, and after every rebuild by [`TuiApp::refresh_skills`], silently —
/// each build discovers afresh, so the rows stand for the runner that holds
/// them now, not for the session.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SkillsNotice {
    /// Every discovered skill, in the index's alphabetical order.
    ///
    /// Hidden names are absent — `disable` checked them before insertion — and
    /// a model-only skill is present with `user_invocable: false`.
    pub rows: Vec<SkillRow>,

    /// Discovery's warnings and errors, one line each, as the log phrased them.
    ///
    /// Appended to the startup report and the `/skills` listing, so
    /// repo-provided instructions and their irregularities are never silent.
    pub diagnostics: Vec<String>,

    /// The `[skills] disable` names that matched a real skill, sorted.
    ///
    /// A name that disabled nothing is left out, so the list is exactly what
    /// took effect.
    pub disabled: Vec<String>,
}

/// The one-line startup notice for the status row: the count by scope, and the door.
///
/// The status row is a single line, right-aligned, cut from the left when the
/// text is wider than the row — so this line stays short enough to survive
/// that, and everything longer goes to the transcript through
/// [`startup_report`]. `None` when there is nothing to say — no rows and no
/// diagnostics — so a session with no skills opens exactly as it did before
/// skills existed.
#[must_use]
pub fn startup_notice_text(rows: &[SkillRow], diagnostics: &[String]) -> Option<String> {
    if rows.is_empty() && diagnostics.is_empty() {
        return None;
    }
    if rows.is_empty() {
        return Some("skills: none found — /skills".to_owned());
    }
    Some(format!(
        "skills: {} ({}) — /skills",
        rows.len(),
        scope_counts(rows)
    ))
}

/// The lines the transcript keeps at startup: discovery's diagnostics, the names disabled.
///
/// Empty for a clean discovery, so the welcome screen stands; a repository's
/// malformed skill or a shadowed name is worth a line that stays, which a
/// transient notice on one row never is.
#[must_use]
pub fn startup_report(diagnostics: &[String], disabled: &[String]) -> Vec<String> {
    let mut lines: Vec<String> = diagnostics.iter().map(|d| format!("! {d}")).collect();
    if !disabled.is_empty() {
        lines.push(format!(
            "disabled by [skills] disable: {}",
            disabled.join(", ")
        ));
    }
    lines
}

/// The scope breakdown of `rows`: `project 1, user 2`.
///
/// Only the scopes with a skill are named, in the order a reader meets the
/// roots — the repository's, then the user's, then the listed ones.
#[must_use]
fn scope_counts(rows: &[SkillRow]) -> String {
    let count = |scope: &'static str| rows.iter().filter(|row| row.scope == scope).count();
    [
        ("project", count("project")),
        ("user", count("user")),
        ("extra", count("extra")),
    ]
    .into_iter()
    .filter(|(_, n)| *n > 0)
    .map(|(scope, n)| format!("{scope} {n}"))
    .collect::<Vec<_>>()
    .join(", ")
}

impl TuiApp {
    /// Take the session's skills from the binary, post the one-line notice, keep the report.
    ///
    /// The notice is posted only when [`startup_notice_text`] has something to
    /// say; [`startup_report`]'s lines join the transcript, the way `/help`'s do.
    pub fn set_skills(&mut self, notice: SkillsNotice) {
        let report = startup_report(&notice.diagnostics, &notice.disabled);
        let text = startup_notice_text(&notice.rows, &notice.diagnostics);
        self.take_skills(notice);
        self.push_system_lines(report);
        if let Some(text) = text {
            self.post_notice(text);
        }
    }

    /// Replace the session's skills with a rebuilt runner's, saying nothing.
    ///
    /// The rows a rebuild found: `/skills`, completion and `/skill`'s name
    /// check resolve against them from the next frame, so a skill the first
    /// build did not see is runnable and one since removed is not offered —
    /// and a completion cycle still walking the old names is retired, so the
    /// popup re-derives from the rows rather than going on offering a skill
    /// that is gone. The report stays the launch one's, already in the
    /// transcript.
    pub fn refresh_skills(&mut self, notice: SkillsNotice) {
        self.take_skills(notice);
    }

    /// Store a notice's parts, with the untrusted fields sanitised.
    ///
    /// A skill file is untrusted input: its name, its `allowed-tools`, its
    /// hint and even its directory name reach the terminal through these
    /// rows, on a lane that bypasses the tool-capture sanitizer — so they
    /// pass through it here. The description is already the prompt-sanitised
    /// form discovery made. A change to the names completion offers retires
    /// a standing `/skill` or `/skills` cycle, whose candidate list is a
    /// snapshot of the rows it was derived from.
    fn take_skills(&mut self, notice: SkillsNotice) {
        let SkillsNotice {
            rows,
            diagnostics,
            disabled,
        } = notice;
        let offered_before = self.user_invocable_skill_names();
        self.skills = rows
            .into_iter()
            .map(|mut row| {
                row.name = crate::tool_capture::sanitize_for_display(&row.name);
                row.location = crate::tool_capture::sanitize_for_display(&row.location);
                row.detail = crate::tool_capture::sanitize_for_display(&row.detail);
                row.argument_hint = row
                    .argument_hint
                    .map(|hint| crate::tool_capture::sanitize_for_display(&hint));
                row
            })
            .collect();
        self.skill_diagnostics = diagnostics;
        self.skill_disabled = disabled;
        if self.user_invocable_skill_names() != offered_before {
            self.retire_skill_completion();
        }
    }

    /// Retire a standing `/skill` or `/skills` completion cycle.
    ///
    /// The cycle's candidates are the names the rows held when it opened; once the rows change, a cycle that keeps walking them offers a skill that may no longer exist. Only the skill commands' cycles go — a `/model` walk standing at the same moment is not about skills.
    fn retire_skill_completion(&mut self) {
        if self.completion.completion.as_ref().is_some_and(|cycle| {
            CYCLE_PREFIXES
                .iter()
                .any(|prefix| cycle.prefix.starts_with(prefix))
        }) {
            self.completion.completion = None;
        }
    }

    /// The names `/skill` and `/skills`' completion offers: the user-invocable ones.
    ///
    /// Completion and `/skill`'s refusal share this filter, so what Tab offers
    /// is what the command accepts.
    #[must_use]
    pub fn user_invocable_skill_names(&self) -> Vec<String> {
        self.skills
            .iter()
            .filter(|row| row.user_invocable)
            .map(|row| row.name.clone())
            .collect()
    }

    /// Informational lines for the transcript, one subdued message each.
    ///
    /// The lane `/help` and `/config` use: a `System` message per line, outside the conversation proper, so the model never sees it and the reader can scroll back to it.
    fn push_system_lines(&mut self, lines: impl IntoIterator<Item = String>) {
        let now = chrono::Utc::now();
        for text in lines {
            self.push_message(crate::message::TuiMessage::System {
                text,
                timestamp: now,
            });
        }
    }

    /// `/skills` — list the session's skills, or show one in detail.
    ///
    /// Both forms go to the transcript, the lane `/help` uses: a listing of
    /// one line per skill — `name  (scope)  — description` — with the
    /// diagnostics and the matched `disable` names under it and a footer, or
    /// the detail lines for one skill: location, compatibility, allowed tools,
    /// flags and argument hint. An unknown name lists the ones there are; with
    /// no rows, one line saying where skills live, and the diagnostics under
    /// it — a skill that failed to parse is the reason there are no rows, and
    /// the startup notice sends the user here for it.
    pub(crate) fn skills_command(&mut self, name: Option<&str>) {
        if self.skills.is_empty() {
            let mut lines = vec![
                "no skills found — skills live in .agents/skills, .claude/skills or .dch/skills \
                 under the project or your home directory"
                    .to_owned(),
            ];
            lines.extend(self.skill_report_tail());
            self.push_system_lines(lines);
            return;
        }
        let lines: Vec<String> = match name {
            Some(name) => self.skill_detail(name),
            None => self.skill_list(),
        };
        self.push_system_lines(lines);
    }

    /// The diagnostics and the matched `disable` names, as `/skills` prints them.
    ///
    /// The tail of every listing, rows or none; the report's own lines, prefixed `!`.
    fn skill_report_tail(&self) -> Vec<String> {
        let mut lines: Vec<String> = self
            .skill_diagnostics
            .iter()
            .map(|diagnostic| format!("! {diagnostic}"))
            .collect();
        if !self.skill_disabled.is_empty() {
            lines.push(format!(
                "disabled by [skills] disable: {}",
                self.skill_disabled.join(", ")
            ));
        }
        lines
    }

    /// The detail lines for one skill, or an "unknown skill" line listing the names.
    ///
    /// The `/skills <name>` form: the description, the directory, the detail line and the hint, plus a line saying so when `/skill` will refuse it.
    fn skill_detail(&self, name: &str) -> Vec<String> {
        let Some(row) = self.skills.iter().find(|row| row.name == name) else {
            let names = self
                .skills
                .iter()
                .map(|row| row.name.as_str())
                .collect::<Vec<_>>()
                .join(", ");
            return vec![format!("unknown skill {name:?}; available: {names}")];
        };
        let mut lines = vec![
            format!("{} ({}) — {}", row.name, row.scope, row.description),
            format!("location: {}", row.location),
        ];
        if !row.detail.is_empty() {
            lines.push(row.detail.clone());
        }
        if let Some(hint) = &row.argument_hint {
            lines.push(format!("argument-hint: {hint}"));
        }
        if !row.user_invocable {
            lines.push("this skill is for the model only: /skill will not run it".to_owned());
        }
        lines
    }

    /// The bare `/skills` listing: one line per skill, then the report and the footer.
    ///
    /// The `/skills` form: the rows, discovery's diagnostics and the matched `disable` names under them, and the footer naming the two commands.
    fn skill_list(&self) -> Vec<String> {
        let mut lines: Vec<String> = self
            .skills
            .iter()
            .map(|row| format!("{}  ({})  — {}", row.name, row.scope, row.description))
            .collect();
        lines.extend(self.skill_report_tail());
        lines.push(format!(
            "{} available; /skills <name> for detail; /skill <name> [args] to run one",
            self.skills.len()
        ));
        lines
    }

    /// `/skill <name> [args…]` — run a skill now, its instructions in the coming turn.
    ///
    /// Refused with a notice when a run is in flight, when the name is
    /// unknown, or when the skill is one only the model may invoke; otherwise
    /// the display sends [`SessionCommand::LoadSkill`] and the driver answers
    /// with the rendered prompt. The display never renders a skill body
    /// itself — `dch-tui` does not depend on `dch-tools`, and one
    /// substitution implementation serves every caller.
    pub(crate) fn skill_command(&mut self, name: &str, args: Option<&str>) {
        if self
            .state
            .agent_running
            .load(std::sync::atomic::Ordering::SeqCst)
        {
            self.post_notice(
                "commands run between turns — wait for the current run to finish".to_owned(),
            );
            return;
        }
        let Some(row) = self.skills.iter().find(|row| row.name == name) else {
            self.post_notice(format!("unknown skill {name:?} — /skills lists the names"));
            return;
        };
        if !row.user_invocable {
            self.post_notice(format!(
                "skill {name:?} is for the model only — /skill will not run it"
            ));
            return;
        }
        let command = SessionCommand::LoadSkill {
            name: name.to_owned(),
            args: args.map(ToOwned::to_owned),
        };
        if !self.send_command(command) {
            self.post_notice("the driver is not listening — the skill was not loaded".to_owned());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::queue::Submission;
    use std::sync::atomic::Ordering;

    fn row(name: &str, scope: &'static str, description: &str) -> SkillRow {
        SkillRow {
            name: name.to_owned(),
            description: description.to_owned(),
            scope,
            location: format!("/work/.agents/skills/{name}"),
            detail: "compatibility: Requires qpdf".to_owned(),
            argument_hint: Some("[file]".to_owned()),
            user_invocable: true,
        }
    }

    fn wired() -> (TuiApp, tokio::sync::mpsc::UnboundedReceiver<Submission>) {
        let mut app = TuiApp::new(dch_config::DchConfig::default());
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        app.host.submit_tx = Some(tx);
        (app, rx)
    }

    fn feed(
        app: &mut TuiApp,
        rows: Vec<SkillRow>,
        diagnostics: Vec<String>,
        disabled: Vec<String>,
    ) {
        app.set_skills(SkillsNotice {
            rows,
            diagnostics,
            disabled,
        });
    }

    #[test]
    fn skills_command_lists_scopes_and_descriptions() {
        let mut app = super::super::test_support::app();
        feed(
            &mut app,
            vec![
                row("pdf", "project", "Use when a PDF is mentioned."),
                row("xlsx", "user", "Edit spreadsheets."),
                row("local", "extra", "A listed skill."),
            ],
            Vec::new(),
            Vec::new(),
        );
        let out = super::super::test_support::command_output(&mut app, "/skills");
        assert!(
            out.contains("pdf  (project)  — Use when a PDF is mentioned."),
            "{out}"
        );
        assert!(out.contains("xlsx  (user)  — Edit spreadsheets."), "{out}");
        assert!(out.contains("local  (extra)  — A listed skill."), "{out}");
        assert!(
            out.contains("3 available; /skills <name> for detail"),
            "{out}"
        );
        assert!(
            !out.contains("disabled by"),
            "nothing disabled, no line: {out}"
        );
    }

    #[test]
    fn skills_command_names_the_disabled_skills() {
        let mut app = super::super::test_support::app();
        feed(
            &mut app,
            vec![row("pdf", "project", "d")],
            Vec::new(),
            vec!["old".to_owned()],
        );
        let out = super::super::test_support::command_output(&mut app, "/skills");
        assert!(out.contains("disabled by [skills] disable: old"), "{out}");
    }

    #[test]
    fn skills_command_empty_says_where_skills_live() {
        let mut app = super::super::test_support::app();
        let out = super::super::test_support::command_output(&mut app, "/skills");
        assert!(out.contains("no skills found"), "{out}");
        assert!(out.contains(".agents/skills"), "{out}");
        assert!(out.contains(".dch/skills"), "{out}");
    }

    #[test]
    fn skills_command_detail_and_unknown() {
        let mut app = super::super::test_support::app();
        feed(
            &mut app,
            vec![row("pdf", "project", "Use when a PDF is mentioned.")],
            Vec::new(),
            Vec::new(),
        );
        let detail = super::super::test_support::command_output(&mut app, "/skills pdf");
        assert!(
            detail.contains("location: /work/.agents/skills/pdf"),
            "{detail}"
        );
        assert!(detail.contains("compatibility: Requires qpdf"), "{detail}");
        assert!(detail.contains("argument-hint: [file]"), "{detail}");
        let unknown = super::super::test_support::command_output(&mut app, "/skills nope");
        assert!(unknown.contains("unknown skill \"nope\""), "{unknown}");
        assert!(unknown.contains("pdf"), "{unknown}");
    }

    #[test]
    fn the_startup_notice_is_one_short_line_and_the_report_joins_the_transcript() {
        let rows = vec![row("pdf", "project", "d"), row("xlsx", "user", "d")];
        let line = startup_notice_text(&rows, &[]).expect("a line");
        assert_eq!(
            line, "skills: 2 (project 1, user 1) — /skills",
            "short enough for the status row"
        );
        assert_eq!(
            startup_notice_text(&[], &[]),
            None,
            "nothing to say, no notice"
        );
        assert_eq!(
            startup_notice_text(&[], &["odd".to_owned()]).as_deref(),
            Some("skills: none found — /skills")
        );
        let report = startup_report(&["odd: name differs".to_owned()], &["old".to_owned()]);
        assert_eq!(
            report,
            vec!["! odd: name differs", "disabled by [skills] disable: old"]
        );
        assert!(
            startup_report(&[], &[]).is_empty(),
            "a clean discovery keeps the welcome screen"
        );
    }

    fn system_lines(app: &TuiApp) -> Vec<String> {
        app.conversation
            .iter()
            .filter_map(|message| match message {
                crate::message::TuiMessage::System { text, .. } => Some(text.clone()),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn skills_command_keeps_the_diagnostics_when_no_rows() {
        let mut app = super::super::test_support::app();
        feed(
            &mut app,
            Vec::new(),
            vec!["/w/.agents/skills/x: frontmatter is not valid YAML: x".to_owned()],
            vec!["old".to_owned()],
        );
        let before = system_lines(&app).len();
        app.skills_command(None);
        let said = system_lines(&app);
        assert_eq!(said.len(), before + 3, "{said:?}");
        assert!(
            said[before].starts_with("no skills found"),
            "the reason is under the line that sends the user here: {said:?}"
        );
        assert_eq!(
            said[before + 1],
            "! /w/.agents/skills/x: frontmatter is not valid YAML: x"
        );
        assert_eq!(said[before + 2], "disabled by [skills] disable: old");
    }

    #[test]
    fn set_skills_sanitises_the_untrusted_fields_for_the_display() {
        let mut app = super::super::test_support::app();
        let mut escapee = row("pdf", "project", "d");
        escapee.name = "p\u{1b}]0;pwned\u{7}df".to_owned();
        escapee.detail = "allowed-tools: Read \u{1b}]0;pwned\u{7}".to_owned();
        escapee.argument_hint = Some("[fi\u{1b}]0;pwned\u{7}le]".to_owned());
        app.set_skills(SkillsNotice {
            rows: vec![escapee],
            ..SkillsNotice::default()
        });
        let row = &app.skills[0];
        assert_eq!(row.name, "pdf");
        assert_eq!(row.detail, "allowed-tools: Read ");
        assert_eq!(row.argument_hint.as_deref(), Some("[file]"));
        assert!(
            !format!("{row:?}").contains('\u{1b}'),
            "no control byte stored"
        );
    }

    #[test]
    fn refresh_skills_replaces_the_rows_without_a_notice_or_a_report() {
        let mut app = super::super::test_support::app();
        feed(
            &mut app,
            vec![row("pdf", "project", "d")],
            vec!["odd: one".to_owned()],
            Vec::new(),
        );
        let before = system_lines(&app).len();
        app.refresh_skills(SkillsNotice {
            rows: vec![row("xlsx", "user", "d")],
            diagnostics: Vec::new(),
            disabled: Vec::new(),
        });
        assert_eq!(app.skills.len(), 1);
        assert_eq!(app.skills[0].name, "xlsx", "the rebuilt runner's rows");
        assert_eq!(app.skill_diagnostics, Vec::<String>::new());
        assert_eq!(system_lines(&app).len(), before, "no report posted");
        assert_eq!(
            app.notice_text().as_deref(),
            Some("skills: 1 (project 1) — /skills"),
            "the launch notice stands"
        );
    }

    #[test]
    fn set_skills_posts_the_short_notice_and_keeps_the_report() {
        let mut app = super::super::test_support::app();
        feed(
            &mut app,
            vec![row("pdf", "project", "d")],
            vec!["odd: name differs from its directory".to_owned()],
            vec!["old".to_owned()],
        );
        assert_eq!(
            app.notice_text().as_deref(),
            Some("skills: 1 (project 1) — /skills"),
            "the status row gets the short line"
        );
        let kept: Vec<String> = app
            .conversation
            .iter()
            .filter_map(|message| match message {
                crate::message::TuiMessage::System { text, .. } => Some(text.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(
            kept,
            vec![
                "! odd: name differs from its directory",
                "disabled by [skills] disable: old"
            ],
            "the report joins the transcript"
        );
        assert_eq!(app.skills.len(), 1);

        let mut quiet = super::super::test_support::app();
        feed(&mut quiet, Vec::new(), Vec::new(), Vec::new());
        assert_eq!(
            quiet.notice_text(),
            None,
            "no skills, no diagnostics: no notice"
        );
        assert!(
            quiet.conversation.is_empty(),
            "and nothing in the transcript"
        );
    }

    #[test]
    fn skills_via_the_parser_build_the_two_commands() {
        use crate::commands::Command;
        use crate::commands::Parsed;
        let Parsed::Command(Command::Skills { name }) = crate::commands::parse("/skills") else {
            panic!("bare /skills is a command");
        };
        assert_eq!(name, None);
        let Parsed::Command(Command::Skills { name }) = crate::commands::parse("/skills pdf")
        else {
            panic!("named /skills is a command");
        };
        assert_eq!(name.as_deref(), Some("pdf"));
        let Parsed::Command(Command::Skill { name, args }) =
            crate::commands::parse("/skill pdf extract a.pdf")
        else {
            panic!("/skill is a command");
        };
        assert_eq!(name, "pdf");
        assert_eq!(args.as_deref(), Some("extract a.pdf"));
        let Parsed::Command(Command::Skill { name, args }) = crate::commands::parse("/skill pdf")
        else {
            panic!("/skill with no arguments is a command");
        };
        assert_eq!(name, "pdf");
        assert_eq!(args, None);
    }

    #[test]
    fn skill_command_sends_load_skill_with_arguments() {
        let (mut app, mut rx) = wired();
        feed(
            &mut app,
            vec![row("pdf", "project", "d")],
            Vec::new(),
            Vec::new(),
        );
        app.skill_command("pdf", Some("extract a.pdf"));
        let Ok(Submission::Command { command }) = rx.try_recv() else {
            panic!("LoadSkill rides the command lane");
        };
        let SessionCommand::LoadSkill { name, args } = command else {
            panic!("LoadSkill rides the command lane: {command:?}");
        };
        assert_eq!(name, "pdf");
        assert_eq!(args.as_deref(), Some("extract a.pdf"));
    }

    #[test]
    fn skill_command_refuses_unknown_and_user_uninvocable() {
        let (mut app, mut rx) = wired();
        let mut hidden = row("hidden", "project", "d");
        hidden.user_invocable = false;
        feed(
            &mut app,
            vec![row("pdf", "project", "d"), hidden],
            Vec::new(),
            Vec::new(),
        );
        app.skill_command("nope", None);
        let text = app.notice_text().expect("a refusal");
        assert!(text.contains("unknown skill \"nope\""), "{text}");
        assert!(text.len() < 60, "a refusal fits the status row: {text}");
        assert!(
            rx.try_recv().is_err(),
            "no command was sent for an unknown name"
        );

        app.skill_command("hidden", None);
        let text = app.notice_text().expect("a refusal");
        assert!(text.contains("for the model only"), "{text}");
        assert!(
            rx.try_recv().is_err(),
            "no command was sent for a model-only skill"
        );
    }

    #[test]
    fn skill_command_refuses_while_a_run_is_in_flight() {
        let (mut app, mut rx) = wired();
        feed(
            &mut app,
            vec![row("pdf", "project", "d")],
            Vec::new(),
            Vec::new(),
        );
        app.state.agent_running.store(true, Ordering::SeqCst);
        app.skill_command("pdf", None);
        assert!(
            app.notice_text()
                .expect("a refusal")
                .contains("wait for the current run")
        );
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn completion_offers_user_invocable_skill_names() {
        let mut app = super::super::test_support::app();
        let mut hidden = row("hidden", "project", "d");
        hidden.user_invocable = false;
        feed(
            &mut app,
            vec![row("pdf", "project", "d"), hidden],
            Vec::new(),
            Vec::new(),
        );
        assert_eq!(app.user_invocable_skill_names(), vec!["pdf".to_owned()]);
        let names = app.user_invocable_skill_names();
        let sources = crate::commands::CompletionSources {
            models: &[],
            themes: &[],
            keys: &[],
            presets: &[],
            skills: &names,
        };
        let offered = crate::commands::complete("/skill p", sources);
        assert!(offered.contains(&"pdf".to_owned()), "{offered:?}");
        assert!(!offered.contains(&"hidden".to_owned()), "{offered:?}");
    }

    /// A Tab key, as the terminal delivers it: opens or steps the completion cycle.
    ///
    /// The key handler's own path into the popup, so the cycle a test walks is the one a user's Tab opens.
    fn tab(app: &mut TuiApp) {
        app.handle_key(crossterm::event::KeyEvent::new(
            crossterm::event::KeyCode::Tab,
            crossterm::event::KeyModifiers::NONE,
        ));
    }

    #[test]
    fn a_refresh_that_changes_the_names_retires_a_standing_skill_cycle() {
        let mut app = super::super::test_support::app();
        feed(
            &mut app,
            vec![row("pdf", "project", "d"), row("xlsx", "project", "d")],
            Vec::new(),
            Vec::new(),
        );
        app.composer.input.set_text("/skill ".to_string());
        tab(&mut app);
        let (_, candidates) = app.popup_candidates().expect("a cycle stands");
        assert!(
            candidates.contains(&"pdf".to_owned()),
            "Tab's first row was pdf, and the cycle still lists it: {candidates:?}"
        );
        assert!(
            app.composer.input.text().starts_with("/skill pdf"),
            "{}",
            app.composer.input.text()
        );

        app.refresh_skills(SkillsNotice {
            rows: vec![row("xlsx", "project", "d")],
            diagnostics: Vec::new(),
            disabled: Vec::new(),
        });
        assert!(
            app.popup_candidates()
                .is_none_or(|(_, candidates)| !candidates.contains(&"pdf".to_owned())),
            "a rebuild that removed pdf retires the cycle that kept offering it: {:?}",
            app.popup_candidates()
        );
        app.composer.input.set_text("/skill ".to_string());
        let (_, candidates) = app.popup_candidates().expect("re-derived from the rows");
        assert_eq!(candidates, vec!["xlsx".to_owned()]);
    }

    #[test]
    fn skills_completion_keeps_the_whole_typed_name_as_the_fragment() {
        let mut app = super::super::test_support::app();
        feed(
            &mut app,
            vec![row("pdf", "project", "d"), row("my skill", "project", "d")],
            Vec::new(),
            Vec::new(),
        );
        app.composer.input.set_text("/skills my s".to_string());
        let (prefix, candidates) = app.popup_candidates().expect("a cycle stands");
        assert_eq!(
            prefix, "/skills ",
            "the span stops after the command word, as /preset's does"
        );
        assert_eq!(candidates, vec!["my skill".to_owned()]);
        app.composer.input.set_text("/skill my".to_string());
        let (_, candidates) = app.popup_candidates().expect("a cycle stands");
        assert_eq!(
            candidates,
            vec!["\"my skill\"".to_owned()],
            "for /skill the name is offered in the quoted spelling the command reads back"
        );
    }

    /// A Down-arrow key, as the terminal delivers it: steps the standing completion cycle.
    ///
    /// The key handler's own path into [`super::super::completion`]'s arrow step, so the position a test walks is the one a user's arrow walks.
    fn down(app: &mut TuiApp) {
        app.handle_key(crossterm::event::KeyEvent::new(
            crossterm::event::KeyCode::Down,
            crossterm::event::KeyModifiers::NONE,
        ));
    }

    #[test]
    fn the_arrows_step_past_an_applied_multiword_skill_name() {
        let mut app = super::super::test_support::app();
        feed(
            &mut app,
            vec![
                row("alpha skill", "project", "d"),
                row("beta gamma", "project", "d"),
                row("zeta", "project", "d"),
            ],
            Vec::new(),
            Vec::new(),
        );
        for (prefix, expected) in [
            (
                "/skill ",
                vec![
                    "/skill \"beta gamma\"",
                    "/skill zeta",
                    "/skill \"alpha skill\"",
                ],
            ),
            (
                "/skills ",
                vec!["/skills beta gamma", "/skills zeta", "/skills alpha skill"],
            ),
        ] {
            app.composer.input.set_text(prefix.to_string());
            let mut seen = Vec::new();
            for _ in 0..3 {
                down(&mut app);
                seen.push(app.composer.input.text().to_string());
            }
            assert_eq!(
                seen, expected,
                "{prefix}: a Down steps past an applied multiword name instead of sticking: {seen:?}"
            );
        }
    }

    #[test]
    fn tab_replaces_the_whole_typed_skill_name_in_both_commands() {
        let mut app = super::super::test_support::app();
        feed(
            &mut app,
            vec![row("my skill", "project", "d")],
            Vec::new(),
            Vec::new(),
        );
        for (typed, applied) in [
            ("/skill my s", "/skill \"my skill\""),
            ("/skill \"my s", "/skill \"my skill\""),
            ("/skills my s", "/skills my skill"),
        ] {
            app.composer.input.set_text(typed.to_string());
            tab(&mut app);
            assert_eq!(
                app.composer.input.text(),
                applied,
                "{typed}: the whole typed name is replaced, never appended to"
            );
        }
        app.composer.input.set_text("/skill ".to_string());
        tab(&mut app);
        assert_eq!(
            app.composer.input.text(),
            "/skill \"my skill\"",
            "a bare prefix applies the quoted name whole"
        );
    }
}
