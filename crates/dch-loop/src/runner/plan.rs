//! Seeding the standing todo plan from the history a resumed session
//! restores.

use std::sync::Arc;

use loopctl::message::Message;
use loopctl::message::MessagePart;

/// Seed the todo store from the history a resume installed.
///
/// Walks the restored conversation's tool results backwards for the
/// last `TodoWrite` render; a list holding unfinished entries becomes
/// the standing plan — the prior session's open work carries, ids and
/// rungs intact — while a completed list, an empty plan notice, or no
/// list at all leaves the store empty: a finished plan retires with
/// its run. A completed list is a retirement the todo funnel announces:
/// `gate`, when the host armed the nudge, latches its count for the
/// next run's first turn. Fresh sessions pass an empty history and seed
/// nothing.
///
/// `carried` is the latch a replaced runner handed over — the count it
/// still owed when the rebuild took its place. A warm rebuild walks the
/// same history, and the announcement that counts is one that follows
/// the selected render: a note from before it belongs to an older plan,
/// while a note after it — committed when the render's own retirement
/// was announced — says nothing is owed. `None` is the cold path — a
/// launch or a resume — and derives the count from the history as it
/// always has.
pub(super) fn seed_standing_plan(
    context: &Arc<dch_tools::context::RunnerContext>,
    history: &[Message],
    gate: Option<&Arc<crate::todo_nudge::PlanGate>>,
    carried: Option<usize>,
) {
    let Some((render_at, render)) =
        history
            .iter()
            .enumerate()
            .rev()
            .find_map(|(index, message)| {
                message.parts.iter().rev().find_map(|part| match part {
                    MessagePart::ToolResult {
                        name,
                        output,
                        is_error,
                        ..
                    } if name == "TodoWrite" && !matches!(is_error, Some(true)) => {
                        Some((index, output.to_string()))
                    }
                    _ => None,
                })
            })
    else {
        return;
    };
    let Some(entries) = dch_tools::todo::parse_task_list_render(&render) else {
        return;
    };
    if entries
        .iter()
        .any(|entry| !matches!(entry.status, dch_tools::TodoStatus::Completed))
    {
        *context
            .todos
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = entries;
    } else if !entries.is_empty()
        && let Some(gate) = gate
    {
        let announced = history.iter().enumerate().any(|(index, message)| {
            index > render_at
                && message.role == loopctl::message::Role::User
                && Message::text_content(message).starts_with("note: the plan you last saw — ")
        });
        let owed = carried.filter(|count| *count > 0);
        if !announced && let Some(count) = owed.or(Some(entries.len())) {
            gate.latch_retirement(count);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runner::test_support::sample_context;

    #[test]
    fn a_carried_latch_replaces_the_derived_count() {
        // The warm rebuild's law: the carried count is the replaced
        // runner's own — the count it still owes. A rebuild between the
        // plan's completion and the run that announces it carries
        // `Some(0)` — nothing was latched — and the render's own count
        // is owed, so the announcement happens at that run's first
        // turn. A rebuild after the announcement walks a history whose
        // committed note names the retirement: nothing is latched,
        // however the latch stood. `Some(n)` latches `n` rather than
        // the list's length; `None` derives, as the cold path always
        // has.
        let context = sample_context("/tmp/tx52-seed-carried");
        let gate = Arc::new(crate::todo_nudge::PlanGate::new());
        seed_standing_plan(&context, &completed_history(), Some(&gate), Some(0));
        assert_eq!(
            gate.take_retirement(),
            1,
            "nothing was latched — a rebuild between the plan's completion \
             and its announcing run owes the render's count"
        );
        let gate = Arc::new(crate::todo_nudge::PlanGate::new());
        seed_standing_plan(&context, &completed_history(), Some(&gate), Some(3));
        assert_eq!(
            gate.take_retirement(),
            3,
            "the carried count is what latches, not the list's length"
        );
        let gate = Arc::new(crate::todo_nudge::PlanGate::new());
        seed_standing_plan(&context, &completed_history(), Some(&gate), None);
        assert_eq!(gate.take_retirement(), 1, "the cold derive reads the list");
        // The announcement commits its note into the history: a rebuild
        // walking that history latches nothing, whatever the latch read.
        let mut announced = completed_history();
        announced.push(loopctl::message::Message::user(
            "note: the plan you last saw — 1 entry, all completed — was \
             retired when this prompt was claimed; the plan is empty. File \
             a new plan only for new work; do not re-file the retired \
             entries.",
        ));
        let gate = Arc::new(crate::todo_nudge::PlanGate::new());
        seed_standing_plan(&context, &announced, Some(&gate), Some(0));
        assert_eq!(
            gate.take_retirement(),
            0,
            "the committed note says the retirement was announced"
        );
        let mut older_announcement = vec![loopctl::message::Message::user(
            "note: the plan you last saw — 1 entry, all completed — was \
             retired when this prompt was claimed; the plan is empty. File \
             a new plan only for new work; do not re-file the retired \
             entries.",
        )];
        older_announcement.extend(completed_history());
        let gate = Arc::new(crate::todo_nudge::PlanGate::new());
        seed_standing_plan(&context, &older_announcement, Some(&gate), Some(1));
        assert_eq!(
            gate.take_retirement(),
            1,
            "a completed plan after an older announcement still owes its own"
        );
    }

    /// The completed one-entry render the carried pins share, as a
    /// turn's tool result.
    fn completed_history() -> Vec<Message> {
        let completed_render = "# Task List\n\nSummary: 0 pending, 0 in progress, 1 \
             completed\n\n● [only] the work\n\n";
        vec![
            loopctl::message::Message::user("do it"),
            loopctl::message::Message::new(
                loopctl::message::Role::User,
                vec![loopctl::message::MessagePart::tool_result(
                    "c1",
                    "TodoWrite",
                    completed_render,
                    false,
                )],
            ),
        ]
    }

    #[test]
    fn seed_standing_plan_adopted_iff_undone() {
        // The resume half: a restored history whose last TodoWrite render
        // holds undone entries seeds the store and latches nothing; a
        // completed list leaves it empty and latches its count for the
        // next run's first turn — the finished plan retired with its
        // session, the unfinished one carried across the process
        // boundary. No list at all seeds and latches nothing.
        let gate = Arc::new(crate::todo_nudge::PlanGate::new());
        let undone_render = "# Task List\n\nSummary: 1 pending, 0 in progress, 0 \
             completed\n\n○ [only] the work\n\n";
        let undone_history = vec![
            loopctl::message::Message::user("do it"),
            loopctl::message::Message::new(
                loopctl::message::Role::User,
                vec![loopctl::message::MessagePart::tool_result(
                    "c1",
                    "TodoWrite",
                    undone_render,
                    false,
                )],
            ),
        ];
        let context = sample_context("/tmp/tx51-seed-undone");
        seed_standing_plan(&context, &undone_history, Some(&gate), None);
        let store = context.todos.lock().expect("todos lock").clone();
        assert_eq!(
            store.len(),
            1,
            "the undone plan seeds the resumed session's store"
        );
        assert_eq!(
            store.first().map(|entry| entry.id.as_str()),
            Some("only"),
            "ids and statuses carry from the render"
        );
        assert_eq!(
            gate.take_retirement(),
            0,
            "an undone list is carried, not retired — nothing is latched"
        );

        let completed_render = "# Task List\n\nSummary: 0 pending, 0 in progress, 1 \
             completed\n\n● [done] the work\n\n";
        let completed_history = vec![loopctl::message::Message::new(
            loopctl::message::Role::User,
            vec![loopctl::message::MessagePart::tool_result(
                "c2",
                "TodoWrite",
                completed_render,
                false,
            )],
        )];
        let clean = sample_context("/tmp/tx51-seed-complete");
        seed_standing_plan(&clean, &completed_history, Some(&gate), None);
        assert!(
            clean.todos.lock().expect("todos lock").is_empty(),
            "a completed plan retires — nothing seeds"
        );
        assert_eq!(
            gate.take_retirement(),
            1,
            "and its count is latched for the next run's first turn"
        );

        let bare = sample_context("/tmp/tx51-seed-bare");
        seed_standing_plan(&bare, &[], Some(&gate), None);
        assert!(
            bare.todos.lock().expect("todos lock").is_empty(),
            "a history with no plan seeds nothing"
        );
        assert_eq!(gate.take_retirement(), 0, "and retires nothing to announce");

        let hostless = sample_context("/tmp/tx51-seed-hostless");
        seed_standing_plan(&hostless, &completed_history, None, None);
        assert!(
            hostless.todos.lock().expect("todos lock").is_empty(),
            "a host that armed no nudge seeds the same way, with no gate to tell"
        );
    }
}
