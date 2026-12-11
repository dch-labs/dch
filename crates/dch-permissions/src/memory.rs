//! The session's remembered decisions: the rules an "allow always"
//! answer records, held live and written through to the host's storage.
//!
//! The memory is the session's own permission state — consulted per
//! dispatch by the policy, recorded by the UI's answers, persisted by a
//! hook the host installs — so a choice outlives the turn it was made
//! in, and a resume restores exactly what its file records.

use std::sync::Arc;
use std::sync::Mutex;

use crate::engine::MemoryView;
use crate::engine::RememberedRules;
use crate::rule::PermissionRule;

/// The session's remembered rules, projected for the policy engine.
///
/// The snapshot closure reads the live memory at evaluation time, so a
/// remember made one call ago covers the very next one. Cheap by
/// contract: the memory is a handful of rules, and cloning the
/// projection costs what the mode-cell read beside it costs.
pub type MemorySnapshot = Arc<dyn Fn() -> MemoryView + Send + Sync>;

/// An empty memory view — nothing allowed, nothing denied.
///
/// The builders' fallback when a host wires no memory: every
/// coverage check answers no, every deny check answers no, and
/// every askable call asks.
#[must_use]
pub fn empty_view() -> crate::engine::MemoryView {
    crate::engine::MemoryView::empty()
}

/// The hook's shape: handed the whole rule list and the standing
/// damage verdict on every change.
///
/// The whole list, never a delta — the host's storage is rewritten
/// in kind at each fire, so the hook stays dumb: replace, not
/// merge. The damage verdict rides beside the pair so a save can
/// never launder it away: a damaged session's file must keep saying
/// it is damaged, whatever re-answers have landed since. The call
/// runs synchronously inside the remember, so a
/// slow write-through is a slow answer, the cost paid where the
/// choice was made.
pub type PersistHook = Arc<dyn Fn(&[PermissionRule], &[PermissionRule], bool) + Send + Sync>;

/// The session's remembered permission rules.
///
/// The "allow always" choices as typed rules: a shell approval
/// remembers one verb prefix per clean segment plus the exact text of
/// each complex one, so every later variant of the same work runs
/// without asking again, while every other tool remembers itself. Shared
/// between the resolver — which
/// answers a remembered ask before it ever reaches the display — and
/// the panel — whose allow-always answer records — with an optional
/// persistence hook the host installs to write the list through to
/// the session's own files.
#[derive(Clone, Default)]
pub struct PermissionMemory {
    /// The always-allow rules, in remember order.
    ///
    /// One entry per distinct "allow always" coverage — a whole tool,
    /// one shell verb prefix, one write-path scope — appended as the
    /// answers arrive and never reordered or pruned mid-session: the
    /// order is what persistence round-trips, and membership is all the
    /// coverage checks read. A resume replaces the lists wholesale
    /// ([`PermissionMemory::adopt`]).
    allow_rules: Arc<Mutex<Vec<PermissionRule>>>,

    /// The always-deny rules, same shapes, the other answer.
    ///
    /// A matched deny blocks the call silently, in every mode — the
    /// user's "never" asked once and does not ask again.
    deny_rules: Arc<Mutex<Vec<PermissionRule>>>,

    /// Whether a damaged permissions restore still stands.
    ///
    /// Set when a restore fails closed and cleared only by adoption
    /// of a healthy pair or an explicit repair — never by the
    /// remembers, which re-answer questions without resurrecting the
    /// refusals the damage lost. The flag rides the write-through so
    /// the file cannot launder it: a save from a damaged session
    /// writes a damaged file, and the next launch re-arms the
    /// restriction the same hour it re-reads the rules.
    damage: Arc<std::sync::atomic::AtomicBool>,

    /// The host's write-through, when one is installed.
    ///
    /// Fired with the whole pair after every remember or forget that
    /// changed it — in the interactive host, the session's own
    /// permissions file — so a choice outlives the process that made
    /// it. `None` in hosts with nowhere to write: the memory still
    /// answers asks, the choices just stay in-process.
    persist: Arc<Mutex<Option<PersistHook>>>,
}

impl PermissionMemory {
    /// Whether a whole-tool ask was answered "allow always".
    ///
    /// The tool rule's exact match: remembered by name, matched by
    /// name — a remembered `Write` covers every later `Write` ask,
    /// and nothing else.
    #[must_use]
    pub fn covers_tool(&self, tool: &str) -> bool {
        self.allow_rules
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .any(|rule| matches!(rule, PermissionRule::Tool { tool: name } if name == tool))
    }

    /// Whether every one of a shell ask's verb prefixes is remembered.
    ///
    /// An empty prefix set — every segment complex, none carrying a
    /// verb — is never covered here: it asks every time.
    #[must_use]
    pub fn covers_prefixes(&self, prefixes: &[String]) -> bool {
        if prefixes.is_empty() {
            return false;
        }
        let rules = self
            .allow_rules
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        prefixes.iter().all(|prefix| {
            rules.iter().any(|rule| match rule {
                PermissionRule::ShellPrefix { prefix: remembered } => remembered == prefix,
                PermissionRule::Tool { .. }
                | PermissionRule::PathGlob { .. }
                | PermissionRule::CommandText { .. } => false,
            })
        })
    }

    /// Whether any deny rule names the whole-tool ask.
    ///
    /// Any-match: the user's "never" needs one rule naming the tool.
    #[must_use]
    pub fn denies_tool(&self, tool: &str) -> bool {
        self.deny_rules
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .any(|rule| matches!(rule, PermissionRule::Tool { tool: name } if name == tool))
    }

    /// Record an "allow always" answer's rules and write them through.
    ///
    /// Same-shape rules the deny list already carries are skipped — a
    /// blessing cannot mint over an explicit refusal, and the refusal
    /// is sticky until [`forget_at`](Self::forget_at) — and an
    /// already-remembered rule is a no-op. The write-through fires
    /// only when the list actually grew.
    ///
    /// Answers how many rules the list gained — a skipped rule is not
    /// counted — so the figure an answer's record carries is what the
    /// memory kept, never what the press offered.
    #[must_use]
    pub fn remember_rules(&self, rules: &[PermissionRule]) -> usize {
        let mintable = Self::uncontradicted(&self.deny_rules, rules);
        self.remember_into(&self.allow_rules, &mintable)
    }

    /// Record an "always deny" answer's rules and write them through.
    ///
    /// Same contract as [`remember_rules`](Self::remember_rules), the
    /// other list — a matched deny blocks silently in every mode, so
    /// the work the rules name never runs nor asks again — with the
    /// skip pointing the other way: same-shape rules the allow list
    /// already carries are skipped, so a chain refusal can never
    /// retract a blessing by association. Answers as
    /// [`remember_rules`](Self::remember_rules) does: the count the list
    /// gained.
    #[must_use]
    pub fn remember_deny(&self, rules: &[PermissionRule]) -> usize {
        let mintable = Self::uncontradicted(&self.allow_rules, rules);
        self.remember_into(&self.deny_rules, &mintable)
    }

    /// What a press on `rules` would actually record — on the deny
    /// side when `deny` is set, the allow side otherwise: the rules
    /// not already present, same shape, in the other list.
    ///
    /// The sheet's remember lines render this, so the scope a press
    /// records is read before the key is pressed, not after; the
    /// record arms apply the same filter through
    /// [`remember_rules`](Self::remember_rules) and
    /// [`remember_deny`](Self::remember_deny), so what the sheet
    /// shows is what the press writes.
    #[must_use]
    pub fn would_record(&self, rules: &[PermissionRule], deny: bool) -> Vec<PermissionRule> {
        let other = if deny {
            &self.allow_rules
        } else {
            &self.deny_rules
        };
        Self::uncontradicted(other, rules)
    }

    /// The rules from `rules` the other list does not already carry —
    /// the cross-list half of the dedupe, shared by both record arms
    /// and the sheet's preview.
    fn uncontradicted(
        other: &Mutex<Vec<PermissionRule>>,
        rules: &[PermissionRule],
    ) -> Vec<PermissionRule> {
        let other = other
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        rules
            .iter()
            .filter(|rule| !other.contains(*rule))
            .cloned()
            .collect()
    }

    /// Append new rules to one list, deduped within the list.
    ///
    /// The cross-list skip is the caller's; the write-through fires only
    /// on growth, and the growth is the answer.
    fn remember_into(&self, list: &Mutex<Vec<PermissionRule>>, rules: &[PermissionRule]) -> usize {
        let mut list = list
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let before = list.len();
        for rule in rules {
            if !list.contains(rule) {
                list.push(rule.clone());
            }
        }
        let gained = list.len().saturating_sub(before);
        if gained == 0 {
            return 0;
        }
        drop(list);
        self.fire_persist();
        gained
    }

    /// Take the rule at `position` out of the memory, write-through and
    /// all.
    ///
    /// The position is an index into the concatenation of the allow
    /// list then the deny list — the positional primitive for a host
    /// that keys removals by index; the shipped `/permissions` sheet
    /// keys its forgets by rendered identity instead (see
    /// [`forget_matching`](Self::forget_matching)). `None` for an
    /// index past both lists. The write-through fires on the removal
    /// like it fires on a growth — the session's permissions file is
    /// rewritten to the post-forget pair — so what the memory forgets
    /// the file forgets with it, and the next resume never adopts the
    /// rule back.
    pub fn forget_at(&self, position: usize) -> Option<PermissionRule> {
        let mut allow = self
            .allow_rules
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut deny = self
            .deny_rules
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let removed = if position < allow.len() {
            allow.remove(position)
        } else {
            let deny_position = position.checked_sub(allow.len())?;
            if deny_position >= deny.len() {
                return None;
            }
            deny.remove(deny_position)
        };
        drop(allow);
        drop(deny);
        self.fire_persist();
        Some(removed)
    }

    /// Remove the first rule equal to `rule` from the named list,
    /// write-through and all.
    ///
    /// The `/permissions` sheet's identity-keyed removal: the press
    /// names a position in a listing rendered earlier, and the memory
    /// can move under it — an adopt replaces the pair wholesale — so
    /// the removal matches the rule the user read, not the position
    /// it rendered at. Nothing matches, nothing is removed; the
    /// write-through fires only when a rule actually left.
    pub fn forget_matching(&self, allow: bool, rule: &PermissionRule) -> Option<PermissionRule> {
        let mut list = if allow {
            self.allow_rules
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
        } else {
            self.deny_rules
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
        };
        let position = list.iter().position(|candidate| candidate == rule)?;
        let removed = list.remove(position);
        drop(list);
        self.fire_persist();
        Some(removed)
    }

    /// Clear both rule lists wholesale, write-through and all.
    ///
    /// The `/permissions forget all` sweep: every remembered rule —
    /// allow and deny alike — leaves the memory and the session's
    /// permissions file in one motion, so all of that work asks
    /// again. Deliberately not [`adopt`](Self::adopt): a sweep is a
    /// removal, not a fresh session, so the write-through fires (the
    /// file must record the emptiness) and the standing damage
    /// verdict survives it — forgetting what was re-answered after
    /// the damage is not a recovery from the damage.
    pub fn forget_all(&self) {
        let mut allow = self
            .allow_rules
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut deny = self
            .deny_rules
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        allow.clear();
        deny.clear();
        drop(allow);
        drop(deny);
        self.fire_persist();
    }

    /// Adopt a rule pair wholesale — a session's own choices at
    /// open, a resumed session's at adoption, a cleared session's
    /// empty none — under the damage verdict it was adopted with.
    ///
    /// Replacement, not merge: the pair handed over is the memory's
    /// whole truth from the call on, so a resume restores exactly
    /// what its file records and can never accumulate a phantom. The
    /// verdict is part of the same observation, not a follow-up mark:
    /// both lists and the flag store under one lock-hold, so a
    /// write-through a concurrent choice fires — a remember or a
    /// forget racing the resume — can never catch the memory between
    /// a healthy pair and its verdict and persist the marker away. No
    /// write-through fires — adoption is not a new choice, and
    /// the file the pair came from is already its record.
    pub fn adopt(&self, allow: Vec<PermissionRule>, deny: Vec<PermissionRule>, damaged: bool) {
        let mut allow_guard = self
            .allow_rules
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut deny_guard = self
            .deny_rules
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *allow_guard = allow;
        *deny_guard = deny;
        self.damage
            .store(damaged, std::sync::atomic::Ordering::SeqCst);
    }

    /// Mark the session's permissions restore as damaged, still
    /// standing.
    ///
    /// An adoption that fails closed passes its verdict through
    /// [`adopt`](Self::adopt) in the same motion — the composition
    /// production wires — so this verb arms a verdict no adoption
    /// carried. Nothing in the memory clears the flag — not the
    /// remembers, not the forgets — only a fresh adoption or
    /// [`clear_damage`](Self::clear_damage).
    pub fn mark_damaged(&self) {
        self.damage.store(true, std::sync::atomic::Ordering::SeqCst);
    }

    /// Whether the damaged-restore verdict still stands.
    ///
    /// The host's one question when wiring a launch or an adoption:
    /// does this session owe the fail-closed posture?
    #[must_use]
    pub fn damage_standing(&self) -> bool {
        self.damage.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// Whether anything stands to write.
    ///
    /// A rule on either list, or a damage verdict still standing — the
    /// states a persisted file would carry as more than an empty pair.
    /// The publish that opens a session consults this before asking for
    /// a save: a session where no permission was ever answered leaves
    /// no file behind, per the standing invariant that a fresh
    /// session's own file stays empty until its own press.
    #[must_use]
    pub fn stands_to_write(&self) -> bool {
        self.damage_standing() || !self.allow_rules().is_empty() || !self.deny_rules().is_empty()
    }

    /// Clear the standing damage verdict — the explicit repair.
    ///
    /// The one door out, and the host's `/permissions repair` holds
    /// it: the user names the recovery, the memory forgets the
    /// damage, and — because the verdict is persisted state, carried
    /// by every save — the clearing is itself a save: the
    /// write-through fires with the verdict false, so the repaired
    /// file is written now and the recovery outlives the session that
    /// named it. A host with no write-through installed keeps the
    /// in-memory clearing alone, which is all it ever had.
    pub fn clear_damage(&self) {
        self.damage
            .store(false, std::sync::atomic::Ordering::SeqCst);
        self.fire_persist();
    }

    /// The always-allow rules, in remember order.
    ///
    /// A snapshot, not a handle: mutations after the call land in
    /// the memory, never in the returned list — the display reads
    /// this, the verdicts read the live cell.
    #[must_use]
    pub fn allow_rules(&self) -> Vec<PermissionRule> {
        self.allow_rules
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// The always-deny rules, in remember order.
    ///
    /// The deny list's mirror of [`allow_rules`](Self::allow_rules):
    /// same snapshot semantics, the other decision — what the session
    /// has been told to never run nor ask about.
    #[must_use]
    pub fn deny_rules(&self) -> Vec<PermissionRule> {
        self.deny_rules
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// Install the host's write-through, replacing any before it.
    ///
    /// The hook receives the whole pair after every change that
    /// altered it — never on a duplicate, where nothing changed — so
    /// the host's storage mirrors the memory without the memory
    /// knowing where the storage lives.
    pub fn persist_through(&self, persist: PersistHook) {
        *self
            .persist
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(persist);
    }

    /// Fire the write-through with both lists and the verdict as they stand.
    ///
    /// The host's catch-up for a save it withheld: a session that writes
    /// no file until a prompt opens it cannot take the hook's earlier
    /// fires, so the host asks for the pair again once the file stands.
    /// Nothing in the memory changes — the lists and the verdict are
    /// read, not written — and a memory with no write-through installed
    /// keeps its silence.
    pub fn persist_now(&self) {
        self.fire_persist();
    }

    /// Fire the write-through with both lists and the damage verdict,
    /// if a hook is installed.
    ///
    /// Every mutation funnels here after unlocking, so the hook's
    /// contract — whole pair and verdict, replace-not-merge — is
    /// stated once and the remember and the forget both inherit it.
    /// The snapshot is one observation: both lists cloned and the
    /// verdict read under a single hold of both locks — `adopt`'s own
    /// hold, in its own allow-then-deny order — so an adoption racing
    /// the write-through lands whole before the snapshot or waits
    /// behind it, and no persisted file can pair one arm's list with
    /// the other arm's verdict (a removed allowance laundered into a
    /// save that says healthy). The guards drop before the hook runs:
    /// the write is the host's business, and it never holds the
    /// memory's locks.
    fn fire_persist(&self) {
        if let Some(persist) = self
            .persist
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
        {
            let allow_guard = self
                .allow_rules
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let deny_guard = self
                .deny_rules
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let damaged = self.damage.load(std::sync::atomic::Ordering::SeqCst);
            let allow = allow_guard.clone();
            let deny = deny_guard.clone();
            drop(allow_guard);
            drop(deny_guard);
            persist(&allow, &deny, damaged);
        }
    }

    /// The memory projected for the policy engine.
    ///
    /// Both lists compile into the engine's coverage vocabulary; a rule
    /// whose pattern no longer compiles is skipped with a warning —
    /// one unreadable rule must not silence the rest of the memory.
    #[must_use]
    pub fn snapshot(&self) -> crate::engine::MemoryView {
        crate::engine::MemoryView {
            allowed: compile_list(self.allow_rules()),
            denied: compile_list(self.deny_rules()),
        }
    }
}

/// Compile one rule list into the engine's coverage vocabulary.
///
/// The one place a [`PermissionRule`] becomes a coverage entry — used
/// by the snapshot for both lists, so allow and deny compile under
/// identical settings.
fn compile_list(rules: Vec<PermissionRule>) -> RememberedRules {
    let mut compiled = RememberedRules::empty();
    for rule in rules {
        match rule {
            PermissionRule::Tool { tool } => compiled.tools.push(tool),
            PermissionRule::ShellPrefix { prefix } => {
                compiled.shell_prefixes.push(prefix);
            }
            PermissionRule::CommandText { text } => {
                compiled.command_texts.push(text);
            }
            PermissionRule::PathGlob { pattern } => {
                match crate::rule::PathGlob::new(pattern.clone()) {
                    Ok(glob) => compiled.path_globs.push(glob),
                    Err(why) => tracing::warn!(
                        error = %why,
                        pattern = %pattern,
                        "a remembered permission glob no longer compiles — the \
                         rule is skipped"
                    ),
                }
            }
        }
    }
    compiled
}

#[cfg(test)]
mod tests {
    use super::*;

    fn prefix(p: &str) -> PermissionRule {
        PermissionRule::ShellPrefix {
            prefix: p.to_string(),
        }
    }

    #[test]
    fn a_deny_press_skips_an_already_blessed_verb() {
        // The skip itself, from a live case: the session blessed
        // `cargo build` once; a later chain refusal carrying the same
        // verb records the others and leaves the blessing untouched —
        // deny precedence would make a contradicting rule dead anyway,
        // and the both-lists state is the confusion this avoids.
        let memory = PermissionMemory::default();
        let _gained = memory.remember_rules(&[prefix("cargo build")]);
        let _gained = memory.remember_deny(&[prefix("cargo build"), prefix("cargo check")]);
        assert_eq!(
            memory.deny_rules(),
            vec![prefix("cargo check")],
            "the blessed verb never entered the deny list"
        );
        assert_eq!(
            memory.allow_rules(),
            vec![prefix("cargo build")],
            "the blessing is sticky"
        );
    }

    #[test]
    fn an_allow_press_skips_an_already_denied_verb() {
        // The skip points both ways, as structural insurance: today a
        // deny-matched chain never asks again (the gate answers
        // before any press), so the case is unreachable end to end —
        // the guard lives here so an explicit press can never mint a
        // contradiction, whatever the gate's ordering does tomorrow.
        let memory = PermissionMemory::default();
        let _gained = memory.remember_deny(&[prefix("make ci")]);
        let _gained = memory.remember_rules(&[prefix("make ci"), prefix("make test")]);
        assert_eq!(
            memory.allow_rules(),
            vec![prefix("make test")],
            "the denied verb never entered the allow list"
        );
        assert_eq!(memory.deny_rules(), vec![prefix("make ci")]);
    }

    #[test]
    fn identical_presses_record_nothing_new() {
        // Idempotence by shape: a repeated press dedupes against its
        // own list, and a press the other list already carries records
        // nothing at all — one decision, one entry.
        let memory = PermissionMemory::default();
        let _gained = memory.remember_rules(&[prefix("cargo test"), prefix("tail")]);
        let _gained = memory.remember_rules(&[prefix("cargo test")]);
        assert_eq!(
            memory.allow_rules(),
            vec![prefix("cargo test"), prefix("tail")],
            "the repeated rule is a no-op"
        );
        let _gained = memory.remember_deny(&[prefix("cargo test")]);
        assert!(
            memory.deny_rules().is_empty(),
            "the blessed verb is skipped, the deny list stays empty"
        );
    }

    #[test]
    fn a_press_answers_how_many_rules_the_list_gained() {
        // The figure an answer's record carries is the memory's own: of
        // three rules offered, one the list already holds and one the
        // other list contradicts, one is gained — and a repeat gains
        // nothing. The deny side answers the same way.
        let memory = PermissionMemory::default();
        let _gained = memory.remember_deny(&[prefix("cargo check")]);
        assert_eq!(
            memory.remember_rules(&[prefix("cargo build")]),
            1,
            "the first blessing"
        );
        assert_eq!(
            memory.remember_rules(&[
                prefix("cargo build"),
                prefix("cargo check"),
                prefix("cargo test"),
            ]),
            1,
            "the held rule and the contradicted one are not counted"
        );
        assert_eq!(
            memory.remember_rules(&[prefix("cargo build"), prefix("cargo test")]),
            0,
            "nothing new is gained"
        );
        assert_eq!(
            memory.remember_deny(&[prefix("cargo build"), prefix("cargo clean")]),
            1,
            "the deny side skips the blessing and counts the rest"
        );
    }

    #[test]
    fn a_fully_skipped_press_fires_no_write_through() {
        // The write-through is the session file mirroring the memory:
        // a press that records nothing (every rule skipped) changed
        // nothing, so the hook stays silent — the file never grows a
        // phantom rewrite of the pair it already holds.
        let memory = PermissionMemory::default();
        let _gained = memory.remember_rules(&[prefix("cargo build")]);
        let writes = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&writes);
        memory.persist_through(Arc::new(
            move |allow: &[PermissionRule], deny: &[PermissionRule], _damaged: bool| {
                sink.lock().unwrap().push((allow.to_vec(), deny.to_vec()));
            },
        ));
        let _gained = memory.remember_deny(&[prefix("cargo build")]);
        assert!(
            writes.lock().unwrap().is_empty(),
            "a fully skipped press is not a change — no write-through"
        );
        let _gained = memory.remember_deny(&[prefix("rm")]);
        assert_eq!(writes.lock().unwrap().len(), 1, "a real growth fires once");
    }

    #[test]
    fn a_persist_now_hands_the_standing_pair_and_verdict_to_the_write_through() {
        // The host's catch-up: a session that withholds its first file
        // until a prompt opens it cannot take the hook's earlier fires,
        // so it asks for the pair as it stands once the file does. The
        // lists and the verdict are read, not changed, and a memory with
        // no write-through installed keeps its silence.
        let memory = PermissionMemory::default();
        memory.persist_now();
        let _gained = memory.remember_rules(&[prefix("cargo build")]);
        memory.mark_damaged();
        let writes = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&writes);
        memory.persist_through(Arc::new(
            move |allow: &[PermissionRule], deny: &[PermissionRule], damaged: bool| {
                sink.lock()
                    .unwrap()
                    .push((allow.to_vec(), deny.to_vec(), damaged));
            },
        ));
        memory.persist_now();
        let writes = writes.lock().unwrap();
        assert_eq!(writes.len(), 1, "one fire, on the ask alone");
        assert_eq!(writes[0].0.len(), 1, "the allow list as it stands");
        assert!(
            matches!(&writes[0].0[0], PermissionRule::ShellPrefix { .. }),
            "and the rule itself: {:?}",
            writes[0].0
        );
        assert!(writes[0].2, "the verdict rides beside the pair");
    }

    #[test]
    fn a_standing_damage_verdict_survives_answers_and_launders_into_no_save() {
        // The verdict's whole lifecycle, pinned: a damaged mark stands
        // through the remembers and the forgets (a re-answer is not a
        // recovery), rides every write-through (a save from a damaged
        // session writes a damaged file, so the next launch re-arms
        // the restriction), dies only with a fresh adoption or the
        // explicit repair.
        let memory = PermissionMemory::default();
        memory.mark_damaged();
        let verdicts = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&verdicts);
        memory.persist_through(Arc::new(
            move |_allow: &[PermissionRule], _deny: &[PermissionRule], damaged: bool| {
                sink.lock().unwrap().push(damaged);
            },
        ));
        assert!(
            memory.damage_standing(),
            "the mark stands the moment it is set"
        );
        let _gained = memory.remember_rules(&[prefix("cargo test")]);
        assert!(
            memory.damage_standing(),
            "an allow-always re-answer does not clear the verdict"
        );
        let _gained = memory.remember_deny(&[prefix("rm")]);
        assert!(
            memory.damage_standing(),
            "a deny-always re-answer does not clear it either"
        );
        assert!(
            !verdicts.lock().unwrap().is_empty()
                && verdicts.lock().unwrap().iter().all(|damaged| *damaged),
            "every write-through carries the verdict — the file cannot launder it"
        );
        memory.adopt(Vec::new(), Vec::new(), false);
        assert!(
            !memory.damage_standing(),
            "a fresh adoption is a fresh verdict — healthy in, healthy out"
        );
        memory.mark_damaged();
        memory.clear_damage();
        assert!(
            !memory.damage_standing(),
            "the explicit repair is the other door out"
        );
        assert_eq!(
            verdicts.lock().unwrap().last().copied(),
            Some(false),
            "the repair is itself a save — the write-through fires with the verdict \
             cleared, so the recovery reaches the file at once"
        );
    }

    #[test]
    fn an_adoption_carries_its_verdict_in_one_observation() {
        // The verdict is part of the pair it was adopted under, not a
        // follow-up mark: one call stores the lists and arms (or
        // clears) the marker, so no observer — a write-through racing
        // the resume included — can catch the memory between a
        // healthy pair and its verdict.
        let memory = PermissionMemory::default();
        memory.adopt(
            vec![prefix("cargo test")],
            vec![prefix("cargo publish")],
            true,
        );
        assert_eq!(
            memory.allow_rules(),
            vec![prefix("cargo test")],
            "the adopted pair is the memory's whole truth"
        );
        assert_eq!(
            memory.deny_rules(),
            vec![prefix("cargo publish")],
            "both halves of the adoption landed"
        );
        assert!(
            memory.damage_standing(),
            "the verdict armed with the pair — no second call, no window"
        );
        memory.adopt(Vec::new(), Vec::new(), false);
        assert!(
            !memory.damage_standing(),
            "the healthy adoption cleared it in the same motion"
        );
    }

    #[test]
    fn a_damaged_adoption_races_no_write_through_to_a_laundered_verdict() {
        // The window the separate-read snapshot left open, now on
        // both axes: the write-through once read the allow list, the
        // deny list, and the verdict in three independent lock
        // cycles, so a choice firing its save against a racing
        // adoption could persist one arm's list beside the other
        // arm's verdict — a removed allowance in a file that says
        // healthy, laundered back on the next resume. The snapshot is
        // one hold of both locks now, and the adoptions below
        // alternate their verdict — a real true→false change, not the
        // always-true walk that could never exercise the laundering
        // direction — so every persisted triple must be a state the
        // memory can stand in: either adopted pair under its own
        // verdict, or the swept pair under whichever verdict stands
        // (the sweep clears the lists, never the verdict).
        let memory = PermissionMemory::default();
        let writes: Arc<Mutex<Vec<(usize, usize, bool)>>> = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&writes);
        memory.persist_through(Arc::new(
            move |allow: &[PermissionRule], deny: &[PermissionRule], damaged: bool| {
                sink.lock()
                    .unwrap()
                    .push((allow.len(), deny.len(), damaged));
            },
        ));
        // Two adoptions with nothing in common on any axis — a
        // one-allow damaged pair, a two-deny healthy pair — so any
        // cross-pair mix shows in the lengths before the verdict is
        // even read.
        std::thread::scope(|scope| {
            scope.spawn(|| {
                for turn in 0..1000 {
                    if turn % 2 == 0 {
                        memory.adopt(vec![prefix("cargo test")], Vec::new(), true);
                    } else {
                        memory.adopt(
                            Vec::new(),
                            vec![prefix("rm"), prefix("cargo publish")],
                            false,
                        );
                    }
                }
            });
            scope.spawn(|| {
                for _ in 0..1000 {
                    memory.forget_all();
                }
            });
        });
        let reachable = [(1, 0, true), (0, 2, false), (0, 0, true), (0, 0, false)];
        let observed = writes.lock().unwrap().clone();
        assert!(
            !observed.is_empty() && observed.iter().all(|triple| reachable.contains(triple)),
            "every write-through persists a state the memory can stand in — anything \
             else pairs one arm's list with the other arm's verdict: {observed:?}"
        );
    }

    #[test]
    fn a_forget_all_sweep_clears_both_lists_and_keeps_the_damage_verdict() {
        // The sweep's whole contract: both lists empty in one motion,
        // the write-through firing once with the emptiness — and the
        // standing damage verdict riding that save untouched, because
        // forgetting what was re-answered after the damage is not a
        // recovery from the damage.
        let memory = PermissionMemory::default();
        memory.mark_damaged();
        let _gained = memory.remember_rules(&[prefix("cargo test")]);
        let _gained = memory.remember_deny(&[prefix("cargo publish")]);
        let writes: Arc<Mutex<Vec<(usize, usize, bool)>>> = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&writes);
        memory.persist_through(Arc::new(
            move |allow: &[PermissionRule], deny: &[PermissionRule], damaged: bool| {
                sink.lock()
                    .unwrap()
                    .push((allow.len(), deny.len(), damaged));
            },
        ));
        memory.forget_all();
        assert!(
            memory.allow_rules().is_empty() && memory.deny_rules().is_empty(),
            "both lists empty after the sweep"
        );
        assert_eq!(
            writes.lock().unwrap().as_slice(),
            &[(0, 0, true)],
            "one write-through, empty lists, the verdict standing"
        );
        assert!(
            memory.damage_standing(),
            "the sweep is a removal, never a recovery — the verdict stands"
        );
    }

    #[test]
    fn would_record_previews_the_post_skip_set() {
        // The sheet's remember lines render this: what the press will
        // write, not what it would have written before the skip
        // existed — both sides preview the same filter the record
        // arms apply.
        let memory = PermissionMemory::default();
        let _gained = memory.remember_rules(&[prefix("tail"), prefix("cargo build")]);
        let never = vec![prefix("tail"), prefix("cargo build"), prefix("rm")];
        assert_eq!(
            memory.would_record(&never, true),
            vec![prefix("rm")],
            "the blessed verbs are skipped, the fresh one previews"
        );
        let _gained = memory.remember_deny(&never);
        let always = vec![prefix("rm"), prefix("cargo build")];
        assert_eq!(
            memory.would_record(&always, false),
            vec![prefix("cargo build")],
            "the denied verb is skipped, the unblessed one previews"
        );
    }
}
