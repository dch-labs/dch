//! The multi-line input editor.
//!
//! [`InputEditor`] is the TUI's single-mode (always insert) text
//! editor: a multi-line buffer with a char-boundary cursor, a
//! readline-style history, and word-wrap geometry for rendering.
//! It owns no frame and no terminal — the app renders
//! [`InputEditor::display_rows`] and positions the terminal
//! cursor from [`InputEditor::cursor_cell`].

use crate::cells::str_width;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

/// Spaces inserted by the Tab key.
///
/// Spaces rather than a tab character so the rendered column in the
/// input box matches the buffer's geometry exactly.
const TAB_WIDTH: usize = 4;

/// Wrap one logical line with the editor's first-fit options.
///
/// The editor maps carets onto these rows and — for a caret at the
/// line's end — onto a sentinel-guarded wrap of the line itself,
/// which stays honest only while the two wraps share their breaks.
/// First-fit guarantees it: every row takes as many words as fit, so
/// a line and its extension break at the same points. The crate
/// default would be the balanced algorithm, which optimizes the whole
/// line at once and drifts the caret off its row near the wrap
/// boundary.
fn wrap_greedy(line: &str, width: usize) -> Vec<std::borrow::Cow<'_, str>> {
    textwrap::wrap(
        line,
        textwrap::Options::new(width)
            .wrap_algorithm(textwrap::wrap_algorithms::WrapAlgorithm::FirstFit),
    )
}

/// The end-of-line caret's cell within its line's wrap.
///
/// The sentinel keeps a trailing space attached through the wrap —
/// textwrap right-trims it otherwise and the caret would report a
/// column left of its true cell — and when the sentinel overflows an
/// exactly-full row it drags the last word down instead, so the plain
/// line wraps alongside it: one row more means the caret sits at the
/// continuation row's start.
fn end_of_line_caret(line: &str, cap: usize) -> (usize, usize) {
    let plain = wrap_greedy(line, cap);
    let guarded_text = format!("{line}x");
    let guarded = wrap_greedy(&guarded_text, cap);
    if guarded.len() > plain.len() {
        (plain.len(), 0)
    } else {
        (
            guarded.len().saturating_sub(1),
            guarded
                .last()
                .map_or(0, |row| str_width(row.as_ref()))
                .saturating_sub(1),
        )
    }
}

/// The caret's cell for an offset inside one logical line's wrap.
///
/// The rows come from the full line's own wrap, so an in-progress
/// word the line will later break at cannot misplace the caret: the
/// containing row is the one whose byte span holds the offset, and
/// the column is that row's display width up to it. An offset inside
/// the whitespace a break consumed belongs to the row above, one
/// cell per space — where the caret visually sits.
fn caret_cell_in_line(
    logical: &str,
    wrapped: &[std::borrow::Cow<'_, str>],
    offset: usize,
) -> Option<(usize, usize)> {
    let mut consumed = 0;
    let mut above: Option<(usize, usize, usize)> = None;
    for (index, row) in wrapped.iter().enumerate() {
        let rest = logical.get(consumed..).unwrap_or("");
        let found = rest.find(row.as_ref())?;
        let row_start = consumed.saturating_add(found);
        let row_end = row_start.saturating_add(row.len());
        if offset >= row_start && offset <= row_end {
            let column = str_width(logical.get(row_start..offset).unwrap_or(""));
            return Some((index, column));
        }
        if let Some((row_index, end, width)) = above
            && offset < row_start
        {
            let extra = str_width(logical.get(end..offset).unwrap_or(""));
            return Some((row_index, width.saturating_add(extra)));
        }
        above = Some((index, row_end, str_width(row.as_ref())));
        consumed = row_end;
    }
    above.map(|(row_index, end, width)| {
        let extra = str_width(logical.get(end..offset).unwrap_or(""));
        (row_index, width.saturating_add(extra))
    })
}

/// What a key wants the app to do after the editor mutated itself.
///
/// The editor performs no app-level work of its own — submitting,
/// queueing, and redrawing are the host's decisions, so a key's
/// whole app-facing outcome is one of these values.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InputAction {
    /// Enter was pressed with submittable text.
    ///
    /// The editor has already cleared its buffer and recorded the
    /// text on history, so the host receives the text exactly once.
    Submit(String),

    /// Ctrl-L was pressed.
    ///
    /// The app clears and forces one full redraw; the editor's own
    /// state does not change.
    Redraw,

    /// The key was consumed or ignored.
    ///
    /// No app-level action follows — though the caller still redraws,
    /// because the cursor may have moved even when nothing else did.
    None,
}

/// Submitted-input history with Up/Down navigation.
///
/// The cursor sits at "live" (the new-entry position) when `None`
/// and on entry `i` while browsing. A draft typed before browsing is
/// stashed by the editor so returning to live restores it. Entries
/// are capped FIFO and consecutive duplicates collapse, so resubmitting
/// the same text does not flood the list.
#[derive(Debug, Clone)]
pub struct InputHistory {
    /// Submitted entries, oldest first.
    ///
    /// Ordered so the navigation cursor is a plain index and the
    /// oldest entry is the first to leave when the cap evicts.
    entries: Vec<String>,

    /// Index into the entries, or `None` at the live position.
    ///
    /// `None` means the caller is typing a new entry; `Some(i)`
    /// means a browsed entry is loaded and returning to live
    /// restores the stashed draft.
    cursor: Option<usize>,

    /// Maximum entries retained; zero means unbounded.
    ///
    /// Bounds a long-running session's memory; eviction happens
    /// only at the cap, one oldest entry per push past it.
    max: usize,
}

impl InputHistory {
    /// Create an empty history retaining at most `max` entries.
    ///
    /// The navigation cursor starts at the live position; a `max` of
    /// zero keeps every entry.
    #[must_use]
    pub fn new(max: usize) -> Self {
        Self {
            entries: Vec::new(),
            cursor: None,
            max,
        }
    }

    /// Whether no entry is recorded.
    ///
    /// Feeds the editor's arrow-key fallback: with nothing to recall,
    /// Up and Down stay on the transcript.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Record a submitted entry and return to the live position.
    ///
    /// A consecutive duplicate is dropped — re-submitting the same
    /// text should not stack copies. Eviction removes the oldest
    /// entry past the cap.
    pub fn push(&mut self, entry: String) {
        self.cursor = None;
        if self.entries.last().is_some_and(|kept| *kept == entry) {
            return;
        }
        if self.max > 0 && self.entries.len() >= self.max {
            self.entries.remove(0);
        }
        self.entries.push(entry);
    }

    /// Move to the previous (older) entry, returning it.
    ///
    /// Returns `None` when already at the oldest entry, leaving the
    /// position unchanged.
    pub fn older(&mut self) -> Option<&str> {
        match self.cursor {
            None => {
                if self.entries.is_empty() {
                    return None;
                }
                self.cursor = Some(self.entries.len().saturating_sub(1));
            }
            Some(0) => return None,
            Some(index) => self.cursor = Some(index.saturating_sub(1)),
        }
        self.cursor
            .and_then(|index| self.entries.get(index))
            .map(String::as_str)
    }

    /// Move to the next (newer) entry, returning it.
    ///
    /// Returns `None` on arriving back at the live position — the
    /// caller restores the stashed draft.
    pub fn newer(&mut self) -> Option<&str> {
        let index = self.cursor?;
        let newer = index.saturating_add(1);
        if newer >= self.entries.len() {
            self.cursor = None;
            return None;
        }
        self.cursor = Some(newer);
        self.entries.get(newer).map(String::as_str)
    }

    /// Abort navigation; back to the live position.
    ///
    /// Editing and submitting both call this, so the next Up recalls
    /// from the newest entry again.
    pub fn reset(&mut self) {
        self.cursor = None;
    }

    /// How many entries the list holds.
    ///
    /// The figure a `/clear` records when it is submitted: the head of
    /// that length is the ended conversation's recall, and what was
    /// recorded after it belongs to the fresh session.
    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Drop the oldest `count` entries, and return to the live position.
    ///
    /// A rotation's half: the ended conversation's prompts leave the
    /// recall while the entries recorded after the clear was submitted
    /// — the fresh session's own — stay, which an emptying would lose.
    /// Navigation is aborted, so the next Up recalls the newest entry
    /// that remains.
    pub fn forget_head(&mut self, count: usize) {
        self.entries.drain(..count.min(self.entries.len()));
        self.cursor = None;
    }
}

impl Default for InputHistory {
    fn default() -> Self {
        Self::new(1000)
    }
}

impl InputHistory {
    /// The recall cap every holder of a history uses.
    ///
    /// One number for memory and file: the editor's list and the
    /// session envelope's array are capped at the same thousand, the
    /// oldest entry leaving first.
    #[must_use]
    pub fn max_entries() -> usize {
        1000
    }
}

/// The saved-session composer history, shared between panel and saver.
///
/// The list of prompts the session actually sent, oldest first — the one
/// cell the panel writes (on every recorded prompt, before the prompt
/// queues) and the transcript's save lane reads (at publish, so every save
/// carries the list as of that turn). Cloned freely: every handle sees the
/// same list. The cap and the duplicate collapse are the editor recall
/// list's own, so memory and file keep one number.
#[derive(Clone, Default)]
pub struct ComposerHistory {
    /// The shared list, oldest first, beside the session it belongs to.
    ///
    /// Behind a mutex because the panel's submit path and the driver's
    /// save lane run on different tasks; the lock is never held across a
    /// yield. The session claim rides under the same lock as the list,
    /// so a reader never sees one session's claim beside another's list.
    inner: std::sync::Arc<std::sync::Mutex<Listed>>,
}

/// The composer history's list and its claim, as one locked whole.
///
/// Private to [`ComposerHistory`]: every read and write of the two goes
/// through the cell's methods under the one lock, so no reader pairs a
/// session's claim with another session's list.
#[derive(Default)]
struct Listed {
    /// The prompts, oldest first.
    ///
    /// The list as the editor recalls it and as the envelope records it;
    /// capped and de-duplicated by the pushes that fill it.
    entries: Vec<String>,

    /// The session whose prompts the list is, once a resume claimed it.
    ///
    /// `None` until one has: the list is then the recording process's
    /// own — a fresh launch's, or the session a launch resumed into,
    /// whose file already stands under it. A [`clear`](ComposerHistory::clear)
    /// releases the claim the same way, the fresh session recording
    /// unclaimed.
    session: Option<uuid::Uuid>,
}

impl ComposerHistory {
    /// An empty list.
    ///
    /// A fresh session's history; a resume replaces it with the
    /// session's own.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Record a sent prompt; a consecutive duplicate collapses.
    ///
    /// The cap evicts the oldest entry past it — the same rule the
    /// editor's recall list applies, so what Up recalls and what the
    /// file holds never disagree.
    pub fn push(&self, entry: String) {
        let mut guard = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let guard = &mut guard.entries;
        if guard.last().is_some_and(|kept| *kept == entry) {
            return;
        }
        let cap = InputHistory::max_entries();
        if guard.len() >= cap {
            guard.remove(0);
        }
        guard.push(entry);
    }

    /// Replace the list with a session's saved history, oldest first.
    ///
    /// Claimed for no session — a launch resume's seed: the save target
    /// already stands under the resumed session, so the list needs no
    /// claim to be its own. A live resume seeds through
    /// [`replace_session`](Self::replace_session) instead, where the
    /// claim is what keeps the list off another
    /// session's file. Every entry passes through the same push the
    /// panel uses — the cap evicts the oldest past it and consecutive
    /// duplicates collapse — so what the file held and what the cell
    /// holds agree on the same rules.
    pub fn replace(&self, entries: Vec<String>) {
        self.replace_listed(None, entries);
    }

    /// Replace the list with `session`'s saved history, claimed for it.
    ///
    /// A live resume's seed. The claim answers the save lane's question
    /// — is this list the file's own session's? — for every publish
    /// until a [`clear`](Self::clear) or another claim changes it: the
    /// driver moves the save target onto the resumed session before the
    /// panel lands this arm, and a publish in between must not file the
    /// outgoing session's prompts under the resumed session's id.
    pub fn replace_session(&self, session: uuid::Uuid, entries: Vec<String>) {
        self.replace_listed(Some(session), entries);
    }

    /// Hold the list where it stands, as `session`'s.
    ///
    /// The save lane's half of a move: the target leaves `session` — a
    /// resume moves it onto another session, a `/clear` onto a fresh one
    /// — while the list recorded so far is still `session`'s prompts,
    /// and stays so until the panel re-seeds it
    /// ([`replace_session`](Self::replace_session)) or empties it
    /// ([`clear`](Self::clear)). An unclaimed list is the opening
    /// session's; the move is what names it.
    pub fn claim(&self, session: uuid::Uuid) {
        self.inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .session = Some(session);
    }

    /// One body for both seeds: the claim, then the list, under one lock.
    ///
    /// [`replace`](Self::replace) and [`replace_session`](Self::replace_session)
    /// differ only in the claim they set, so a reader never sees the new
    /// list beside the old claim or the reverse; the entries pass through
    /// the same cap and duplicate collapse the push applies.
    fn replace_listed(&self, session: Option<uuid::Uuid>, entries: Vec<String>) {
        let mut guard = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.session = session;
        let kept = &mut guard.entries;
        kept.clear();
        for entry in entries {
            if kept.last().is_some_and(|held| *held == entry) {
                continue;
            }
            let cap = InputHistory::max_entries();
            if kept.len() >= cap {
                kept.remove(0);
            }
            kept.push(entry);
        }
    }

    /// Empty the list, and release its claim.
    ///
    /// A `/clear`'s half: the ended conversation's prompts are not the
    /// fresh session's history, any more than its transcript is, and
    /// the fresh session is the one this process now records under.
    pub fn clear(&self) {
        let mut guard = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.entries.clear();
        guard.session = None;
    }

    /// Keep only the entries recorded from `kept_from` on, and release the claim.
    ///
    /// A rotation's half on the shared list: the head that stood when
    /// the `/clear` was submitted is the ended conversation's recall and
    /// leaves, while the prompts recorded after it — the fresh
    /// session's own — stay for the saver. The claim goes with the head,
    /// as [`clear`](Self::clear) releases it: the list that remains is
    /// the fresh session's, recorded unclaimed.
    pub fn keep_tail(&self, kept_from: usize) {
        let mut guard = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let cut = kept_from.min(guard.entries.len());
        guard.entries.drain(..cut);
        guard.session = None;
    }

    /// The list as it stands, oldest first.
    ///
    /// The save lane's read: one copy, taken under the lock, so the
    /// envelope writes a coherent list however the panel interleaves.
    #[must_use]
    pub fn snapshot(&self) -> Vec<String> {
        self.inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .entries
            .clone()
    }

    /// The list when it is `session`'s, else `None`.
    ///
    /// Unclaimed, or claimed by `session`, the list answers; one another
    /// session claims does not.
    ///
    /// The save lane's guarded read: a snapshot filed under a session
    /// never carries a list that session does not own, whatever the
    /// order of the driver's retarget and the panel's resume arm.
    #[must_use]
    pub fn snapshot_for(&self, session: uuid::Uuid) -> Option<Vec<String>> {
        let guard = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        (guard.session.is_none_or(|claim| claim == session)).then(|| guard.entries.clone())
    }
}

/// A multi-line text editor for the TUI input area.
///
/// Single editing mode, always insert. The buffer holds `\n`
/// separated logical lines; the cursor is a byte offset that always
/// sits on a UTF-8 character boundary, from which the display
/// geometry ([`InputEditor::display_rows`],
/// [`InputEditor::cursor_cell`]) is derived per render — nothing
/// position-shaped is stored, so re-wraps on resize are free.
#[derive(Debug, Clone)]
pub struct InputEditor {
    /// The buffer; `\n` separates logical lines.
    ///
    /// Kept as one `String` so every edit is a single insert or
    /// drain at the cursor, whatever the logical line layout.
    text: String,

    /// Cursor as a byte offset into the buffer.
    ///
    /// Always on a UTF-8 character boundary — every public mutator
    /// asserts it — because it feeds `String::insert` and `drain`
    /// directly; display coordinates are derived from it per
    /// render, never stored.
    cursor: usize,

    /// Submitted-entry history with a navigation cursor.
    ///
    /// Owned here so recall survives buffer replacement; the cap
    /// and duplicate collapse live on the history itself.
    history: InputHistory,

    /// The in-progress draft stashed while browsing history.
    ///
    /// Taken when the first recall loads an entry and restored
    /// when navigation returns to the live position, so browsing
    /// never costs the half-typed line.
    draft: Option<String>,

    /// Soft cap in characters; an insert admits only what fits
    /// under it.
    ///
    /// Sized so any realistic paste lands whole — a whole file, a
    /// whole log, several of them — at a measured cost: re-wrapping
    /// a full buffer costs tens of milliseconds per mutation
    /// (about 55 ms at the cap, width 80, release profile), while
    /// untouched frames pay nothing when the host caches the wrap
    /// against the editor's stamp. The model's own context limit
    /// sits upstream and is not this editor's concern.
    max_chars: usize,

    /// Count of buffer or caret mutations, bumped by every edit and
    /// every caret move.
    ///
    /// The wrap cache's invalidation key: a host that renders the
    /// buffer re-wraps only when this moved and the width held,
    /// so untouched frames reuse the previous grid.
    stamp: u64,
}

impl InputEditor {
    /// Create an empty editor with the default history cap.
    ///
    /// The buffer starts empty, the cursor at its start, and the
    /// history capped at a thousand entries.
    #[must_use]
    pub fn new() -> Self {
        Self {
            text: String::new(),
            cursor: 0,
            history: InputHistory::default(),
            draft: None,
            max_chars: 2_000_000,
            stamp: 0,
        }
    }

    /// The current buffer.
    ///
    /// Empty right after a submit; keystrokes, pastes, and history
    /// recalls replace it wholesale.
    #[must_use]
    pub fn text(&self) -> &str {
        &self.text
    }

    /// The buffer's text before the caret.
    ///
    /// The display-side half of caret placement: a host that draws
    /// its own prompt measures this prefix to know where the caret
    /// sits, newlines flattened the same way its rendering does.
    #[must_use]
    pub fn text_before_caret(&self) -> &str {
        self.text.get(..self.cursor).unwrap_or("")
    }

    /// The mutation stamp's current value.
    ///
    /// Moves on every edit and every caret move; a host caches
    /// derived state (the wrap grid) against it and recomputes only
    /// when it changed.
    #[must_use]
    pub fn stamp(&self) -> u64 {
        self.stamp
    }

    /// Mark the editor mutated.
    ///
    /// The head of every mutator — an insert, a deletion, a caret
    /// move, a history landing: whatever changes the buffer or the
    /// caret advances the stamp, which is the whole signal a
    /// host's cached wrap invalidates on. The addition wraps, so a
    /// session long enough to exhaust the counter keeps the
    /// contract (the stamp moved) without panicking.
    fn touch(&mut self) {
        self.stamp = self.stamp.wrapping_add(1);
    }

    /// Whether the buffer holds nothing.
    ///
    /// One half of the arrow-key fallback gate — see
    /// [`InputEditor::has_history`] for the other.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.text.is_empty()
    }

    /// Whether the buffer spans more than one logical line.
    ///
    /// Decides the Up/Down split: line motion when true, history
    /// recall when false.
    #[must_use]
    pub fn is_multiline(&self) -> bool {
        self.text.contains('\n')
    }

    /// Whether any history entry is recorded.
    ///
    /// Together with [`InputEditor::is_empty`], gates the arrow-key
    /// fallback that leaves Up and Down on the transcript.
    #[must_use]
    pub fn has_history(&self) -> bool {
        !self.history.is_empty()
    }

    /// How many prompts the recall list holds.
    ///
    /// The editor's own figure for the cut a `/clear` records at
    /// submission, taken beside the shared cell's.
    #[must_use]
    pub fn history_len(&self) -> usize {
        self.history.len()
    }

    /// Drop the oldest `count` prompts from the recall list.
    ///
    /// The rotation's half on the editor's list: the ended
    /// conversation's prompts leave, the fresh session's stay. A count
    /// past the list's length empties it.
    pub fn forget_history_head(&mut self, count: usize) {
        self.history.forget_head(count);
    }

    /// Replace the whole buffer; the cursor lands at the end.
    ///
    /// History navigation lands browsed entries and stashed drafts
    /// here.
    pub fn set_text(&mut self, text: String) {
        debug_assert!(self.text.is_char_boundary(self.cursor));
        self.touch();
        self.cursor = text.len();
        self.text = text;
    }

    /// Record `entry` in the recall history without typing it.
    ///
    /// The Enter path records what it sends on its way out; a chord that
    /// sends the draft without going through [`InputEditor::handle_key`]
    /// bypasses that, so it records the submission itself. Recall is the
    /// list of prompts actually sent, however they were sent.
    pub fn remember(&mut self, entry: String) {
        self.history.push(entry);
    }

    /// Clear the buffer and any in-progress history navigation.
    ///
    /// The submit path and the whitespace-only Enter both land here;
    /// a stashed draft is dropped with the buffer, not restored.
    pub fn clear(&mut self) {
        debug_assert!(self.text.is_char_boundary(self.cursor));
        self.touch();
        self.text.clear();
        self.cursor = 0;
        self.draft = None;
        self.history.reset();
    }

    /// Insert text at the cursor, respecting the character cap.
    ///
    /// The bracketed-paste path lands whole blocks here as one edit,
    /// so a multi-line paste never partial-submits. A cap-rejected
    /// insert touches nothing — the buffer, the browse position, and
    /// any stashed draft come out exactly as they went in.
    pub fn insert_str(&mut self, pasted: &str) {
        debug_assert!(self.text.is_char_boundary(self.cursor));
        let remaining = self.max_chars.saturating_sub(self.text.chars().count());
        let prefix: String = pasted.chars().take(remaining).collect();
        if prefix.is_empty() {
            return;
        }
        self.touch();
        self.history.reset();
        self.draft = None;
        self.text.insert_str(self.cursor, &prefix);
        self.cursor = self.cursor.saturating_add(prefix.len());
    }

    /// Process one key press; the editor mutates itself and reports
    /// what the app should do.
    ///
    /// `wrap_width` is the column count the composer is being
    /// rendered at — Up and Down navigate the wrap grid it defines,
    /// so vertical motion lands on the rows the user is looking at.
    ///
    /// Enter submits (whitespace-only buffers are cleared, not
    /// submitted); Shift+Enter inserts a newline where the terminal
    /// reports the modifier, and Ctrl+J — the terminal's own
    /// newline key, reported as a control-j on every terminal —
    /// does the same everywhere; `\` immediately before the cursor
    /// turns Enter into a newline on every terminal, consuming the
    /// backslash. Ctrl+M submits too: legacy terminals deliver it
    /// as the same byte as Enter, terminals on the xterm
    /// modifyOtherKeys protocol report the modifier on Enter
    /// itself, and kitty-protocol terminals report it as a
    /// control-m — all three spellings submit. Ctrl-C stays
    /// unbound here — the app owns it as the exit chord's first
    /// half, clearing a non-empty buffer before a second press
    /// quits, with Ctrl-Shift-C as the copy chord alongside.
    pub fn handle_key(&mut self, key: KeyEvent, wrap_width: u16) -> InputAction {
        debug_assert!(self.text.is_char_boundary(self.cursor));
        match (key.code, key.modifiers) {
            (KeyCode::Enter, KeyModifiers::SHIFT)
            | (KeyCode::Char('\n'), _)
            | (KeyCode::Char('j'), KeyModifiers::CONTROL) => {
                self.insert_newline();
                InputAction::None
            }
            (KeyCode::Enter, KeyModifiers::NONE | KeyModifiers::ALT | KeyModifiers::CONTROL)
            | (KeyCode::Char('m'), KeyModifiers::CONTROL) => self.enter(),
            (KeyCode::Char(c), KeyModifiers::NONE | KeyModifiers::SHIFT) => {
                self.insert_char(c);
                InputAction::None
            }
            (KeyCode::Tab, _) => {
                self.insert_str(&" ".repeat(TAB_WIDTH));
                InputAction::None
            }
            (KeyCode::Backspace, _) => {
                self.delete_before_cursor();
                InputAction::None
            }
            (KeyCode::Delete, _) => {
                self.delete_at_cursor();
                InputAction::None
            }
            (KeyCode::Left, KeyModifiers::NONE) => {
                self.move_left();
                InputAction::None
            }
            (KeyCode::Right, KeyModifiers::NONE) => {
                self.move_right();
                InputAction::None
            }
            (KeyCode::Left, KeyModifiers::ALT) => {
                self.move_word_left();
                InputAction::None
            }
            (KeyCode::Right, KeyModifiers::ALT) => {
                self.move_word_right();
                InputAction::None
            }
            (KeyCode::Home, _) | (KeyCode::Char('a'), KeyModifiers::CONTROL) => {
                self.move_to_line_start();
                InputAction::None
            }
            (KeyCode::End, _) | (KeyCode::Char('e'), KeyModifiers::CONTROL) => {
                self.move_to_line_end();
                InputAction::None
            }
            (KeyCode::Up, KeyModifiers::NONE) => {
                self.up(wrap_width);
                InputAction::None
            }
            (KeyCode::Down, KeyModifiers::NONE) => {
                self.down(wrap_width);
                InputAction::None
            }
            (KeyCode::Char('p'), KeyModifiers::CONTROL) => {
                self.history_prev();
                InputAction::None
            }
            (KeyCode::Char('n'), KeyModifiers::CONTROL) => {
                self.history_next();
                InputAction::None
            }
            (KeyCode::Char('u'), KeyModifiers::CONTROL) => {
                let start = self.line_start();
                if start < self.cursor {
                    self.touch();
                    self.text.drain(start..self.cursor);
                    self.cursor = start;
                }
                InputAction::None
            }
            (KeyCode::Char('k'), KeyModifiers::CONTROL) => {
                let end = self.line_end();
                if self.cursor < end {
                    self.touch();
                    self.text.drain(self.cursor..end);
                }
                InputAction::None
            }
            (KeyCode::Char('w'), KeyModifiers::CONTROL) => {
                self.delete_word_before();
                InputAction::None
            }
            (KeyCode::Char('l'), KeyModifiers::CONTROL) => InputAction::Redraw,
            _ => InputAction::None,
        }
    }

    /// The buffer's display rows at a wrap width.
    ///
    /// Each logical line wraps to `width` columns and the results
    /// flatten in order; an empty buffer is one empty row, so the
    /// renderer always has a row to draw.
    #[must_use]
    pub fn wrapped_lines(&self, width: u16) -> Vec<String> {
        let cap = usize::from(width.max(1));
        let mut rows = Vec::new();
        for logical in self.text.split('\n') {
            let wrapped = wrap_greedy(logical, cap);
            if wrapped.is_empty() {
                rows.push(String::new());
            } else {
                rows.extend(wrapped.into_iter().map(std::borrow::Cow::into_owned));
            }
        }
        if rows.is_empty() {
            rows.push(String::new());
        }
        rows
    }

    /// The rows the input box renders at a wrap width.
    ///
    /// [`wrapped_lines`](Self::wrapped_lines) plus, when the caret
    /// sits just past text that exactly fills the buffer's final
    /// row, one empty continuation row — the wrap grid has no cell
    /// there, and the box renders where the next character will
    /// land instead of clamping the caret back onto the full row's
    /// first cell. Sizing and rendering must both use this so the
    /// caret's row always exists in the drawn area.
    #[must_use]
    pub fn display_rows(&self, width: u16) -> Vec<String> {
        self.display_rows_and_caret(width).0
    }

    /// The rendered rows and the caret's cell among them, from a
    /// single wrap of the buffer.
    ///
    /// [`display_rows`](Self::display_rows) and
    /// [`cursor_cell`](Self::cursor_cell) both answer from this one
    /// pass, so a frame that needs the two — sizing, painting, the
    /// status tag — wraps the buffer once, not once per question.
    /// A caret inside its line lands on the row whose span holds it;
    /// the end-of-line caret follows the sentinel-guarded wrap and
    /// the continuation row a final-row-filling caret appends.
    #[must_use]
    pub fn display_rows_and_caret(&self, width: u16) -> (Vec<String>, Option<(u16, u16)>) {
        wrap_rows_and_caret(&self.text, self.cursor, width)
    }

    /// The cursor's `(row, column)` within the grid
    /// [`display_rows`](Self::display_rows) renders, in display
    /// columns (wide glyphs count their width).
    ///
    /// `Some((0, 0))` for an empty buffer — one empty row is the
    /// grid's whole shape, and the caret sits at its start. The
    /// column comes from
    /// wrapping the cursor's line prefix, so it follows the same
    /// breaks the rendered rows use; when that prefix exactly fills
    /// its final row the coordinates name the continuation row
    /// [`display_rows`](Self::display_rows) appends for exactly
    /// this case.
    #[must_use]
    pub fn cursor_cell(&self, width: u16) -> Option<(u16, u16)> {
        self.display_rows_and_caret(width).1
    }

    /// The display cell a caret offset lands on, in rows and display
    /// columns.
    ///
    /// The mapping behind [`Self::cursor_cell`], exposed by offset
    /// so vertical motion can search the grid without disturbing
    /// the caret. `None` for an empty buffer. The cell rises with
    /// the offset — each further character advances the column or
    /// the row — which is what makes the grid searchable.
    fn cell_at(&self, offset: usize, width: u16) -> Option<(usize, usize)> {
        if self.text.is_empty() {
            return None;
        }
        let cap = usize::from(width.max(1));
        let before = self.text.get(..offset).unwrap_or("");
        let line_index = before.matches('\n').count();
        let line_col = before
            .rfind('\n')
            .map_or(offset, |i| offset.saturating_sub(i.saturating_add(1)));
        let mut row: usize = 0;
        for (index, logical) in self.text.split('\n').enumerate() {
            let wrapped = wrap_greedy(logical, cap);
            let rows_here = wrapped.len().max(1);
            if index == line_index {
                let cell = if line_col == logical.len() {
                    end_of_line_caret(logical, cap)
                } else {
                    caret_cell_in_line(logical, &wrapped, line_col).unwrap_or((0, 0))
                };
                return Some((row.saturating_add(cell.0), cell.1));
            }
            row = row.saturating_add(rows_here);
        }
        None
    }

    /// The Enter decision.
    ///
    /// A trailing backslash converts the press into a newline; a
    /// whitespace-only buffer clears without submitting; anything
    /// else submits. Nothing is recorded here: a line is a prompt or
    /// a command only once the app has parsed it, so the app records
    /// on the arms that actually send a prompt — a `/set`, an unknown
    /// or misused command, and a refused send never enter the recall
    /// list.
    fn enter(&mut self) -> InputAction {
        self.touch();
        if self.char_before() == Some('\\') {
            let cut = self.cursor.saturating_sub(1);
            self.text.drain(cut..self.cursor);
            self.cursor = cut;
            self.insert_newline();
            return InputAction::None;
        }
        if self.text.trim().is_empty() {
            self.clear();
            return InputAction::None;
        }
        let text = std::mem::take(&mut self.text);
        self.cursor = 0;
        self.draft = None;
        // A submit ends navigation whatever the send makes of the text:
        // the next Up recalls from the newest entry again, not from where
        // the submitted one was browsed.
        self.history.reset();
        InputAction::Submit(text)
    }

    /// Record a submitted prompt on the recall list.
    ///
    /// The app's recording path — the arms that sent the text as a
    /// prompt call this, so what Up recalls is the list of prompts
    /// actually sent. A consecutive duplicate is dropped and the cap
    /// evicts the oldest, exactly as [`InputHistory::push`] does.
    pub fn record(&mut self, entry: String) {
        self.history.push(entry);
    }

    /// Seed the recall list from a session's saved history.
    ///
    /// A resume's seed: the session's own prompts, oldest first, as the
    /// envelope recorded them — replacing whatever this process recalled
    /// so far, because the list belongs to one session. Navigation
    /// returns to the live position.
    pub fn set_history(&mut self, entries: Vec<String>) {
        self.history = InputHistory::new(InputHistory::max_entries());
        for entry in entries {
            self.history.push(entry);
        }
        // The draft stashed for the replaced list's navigation belongs to
        // that list: the live position stands on its own again, so the
        // next browse stashes the buffer as it is now.
        self.draft = None;
    }

    /// Empty the recall list.
    ///
    /// A `/clear`'s half: the ended conversation's prompts are not the
    /// fresh session's recall, any more than its transcript is.
    pub fn clear_history(&mut self) {
        self.history = InputHistory::new(InputHistory::max_entries());
        self.draft = None;
    }

    /// Insert one character through the shared insert path.
    ///
    /// Routing typing through [`InputEditor::insert_str`] applies
    /// the character cap and the history-browse reset uniformly.
    fn insert_char(&mut self, c: char) {
        self.insert_str(&c.to_string());
    }

    /// Insert a line break through the shared insert path.
    ///
    /// The Shift+Enter arm, the `\`-escape arm, and the bare newline
    /// character all funnel here.
    fn insert_newline(&mut self) {
        self.insert_str("\n");
    }

    /// The character immediately before the cursor, if any.
    ///
    /// The `\`-Escape check reads it; `None` at the buffer start.
    fn char_before(&self) -> Option<char> {
        self.text
            .get(..self.cursor)
            .and_then(|prefix| prefix.chars().next_back())
    }

    /// The character immediately after the cursor, if any.
    ///
    /// Delete-at-cursor consumes it; `None` at the buffer end.
    fn char_after(&self) -> Option<char> {
        self.text
            .get(self.cursor..)
            .and_then(|rest| rest.chars().next())
    }

    /// Byte offset where the cursor's logical line begins.
    ///
    /// Home and Ctrl-U target it; a line start is always a character
    /// boundary by construction.
    fn line_start(&self) -> usize {
        self.text
            .get(..self.cursor)
            .and_then(|prefix| prefix.rfind('\n'))
            .map_or(0, |i| i.saturating_add(1))
    }

    /// Byte offset where the cursor's logical line ends.
    ///
    /// The position of the line's `\n`, or the buffer end — the
    /// separator itself stays outside the span.
    fn line_end(&self) -> usize {
        self.text
            .get(self.cursor..)
            .and_then(|rest| rest.find('\n'))
            .map_or(self.text.len(), |i| self.cursor.saturating_add(i))
    }

    /// Move to the current logical line's start.
    ///
    /// Stamps only when the caret actually moves — a press already
    /// at the line start is a no-op for the wrap cache too.
    fn move_to_line_start(&mut self) {
        let landing = self.line_start();
        if landing != self.cursor {
            self.touch();
            self.cursor = landing;
        }
    }

    /// Move to the current logical line's end, stamping on motion
    /// only — the mirror of [`Self::move_to_line_start`].
    fn move_to_line_end(&mut self) {
        let landing = self.line_end();
        if landing != self.cursor {
            self.touch();
            self.cursor = landing;
        }
    }

    /// Step one character toward the buffer start.
    ///
    /// A multi-byte character crosses whole — the offset moves by
    /// its UTF-8 length, never into it.
    fn move_left(&mut self) {
        if let Some(c) = self.char_before() {
            self.touch();
            self.cursor = self.cursor.saturating_sub(c.len_utf8());
        }
    }

    /// Step one character toward the buffer end.
    ///
    /// A multi-byte character crosses whole — the offset moves by
    /// its UTF-8 length, never into it.
    fn move_right(&mut self) {
        if let Some(c) = self.char_after() {
            self.touch();
            self.cursor = self.cursor.saturating_add(c.len_utf8());
        }
    }

    /// The Up key.
    ///
    /// The caret climbs one rendered row of the wrap grid while a
    /// row sits above it; at the top row the press recalls the
    /// previous history entry instead. The wrap grid — not the
    /// buffer's newlines — decides: a long wrapped line navigates by
    /// its rendered rows, and a buffer showing one row stays on
    /// history.
    fn up(&mut self, wrap_width: u16) {
        match self.cell_at(self.cursor, wrap_width) {
            Some((row, column)) if row > 0 => {
                self.move_caret_to_cell(wrap_width, row.saturating_sub(1), column);
            }
            _ => self.history_prev(),
        }
    }

    /// The Down key.
    ///
    /// The mirror of [`Self::up`]: the caret drops one rendered row
    /// while a row sits below it, and the press steps to the next
    /// history entry at the bottom row.
    fn down(&mut self, wrap_width: u16) {
        let rows = self.display_rows(wrap_width).len();
        match self.cell_at(self.cursor, wrap_width) {
            Some((row, column)) if row.saturating_add(1) < rows => {
                self.move_caret_to_cell(wrap_width, row.saturating_add(1), column);
            }
            _ => self.history_next(),
        }
    }

    /// Land the caret on a display cell of the wrap grid.
    ///
    /// The shared landing spot for vertical motion and for a host's
    /// click-to-caret: the furthest caret offset whose cell sits at
    /// or before `(row, column)`, so the column clamps to the target
    /// row's own width by construction. Cells rise with the offset,
    /// so a binary search over the character boundaries finds the
    /// spot without re-deriving the wrapper's break points — the
    /// cell mapping behind `cursor_cell` stays the one oracle for
    /// where a caret lands, keeping motion, clicks, and rendering in
    /// lockstep.
    pub fn move_caret_to_cell(&mut self, wrap_width: u16, row: usize, column: usize) {
        let before = self.cursor;
        let mut boundaries: Vec<usize> = self.text.char_indices().map(|(i, _)| i).collect();
        boundaries.push(self.text.len());
        let mut lo: usize = 0;
        let mut hi: usize = boundaries.len().saturating_sub(1);
        while lo < hi {
            let mid = lo.saturating_add(hi).saturating_add(1) / 2;
            let at_or_before = boundaries
                .get(mid)
                .and_then(|&offset| self.cell_at(offset, wrap_width))
                .is_some_and(|cell| cell <= (row, column));
            if at_or_before {
                lo = mid;
            } else {
                hi = mid.saturating_sub(1);
            }
        }
        self.cursor = boundaries.get(lo).copied().unwrap_or(self.text.len());
        if self.cursor != before {
            self.touch();
        }
    }

    /// Load the previous history entry.
    ///
    /// The current text is stashed as the draft on the first step
    /// away from the live position, so the browse can return to it
    /// intact.
    fn history_prev(&mut self) {
        if let Some(entry) = self.history.older() {
            if self.draft.is_none() {
                self.draft = Some(std::mem::take(&mut self.text));
                self.cursor = 0;
            }
            let entry = entry.to_string();
            self.set_text(entry);
        }
    }

    /// Load the next history entry.
    ///
    /// Arriving back at the live position restores the stashed
    /// draft instead of an entry.
    fn history_next(&mut self) {
        match self.history.newer() {
            Some(entry) => {
                let entry = entry.to_string();
                self.set_text(entry);
            }
            None => {
                if let Some(draft) = self.draft.take() {
                    self.set_text(draft);
                }
            }
        }
    }

    /// Move to the start of the previous word.
    ///
    /// Skips any run of whitespace backward, then the word before
    /// it — the readline backward-word landing spot.
    fn move_word_left(&mut self) {
        let before = self.cursor;
        let prefix = self.text.get(..self.cursor).unwrap_or("");
        let mut saw_word = false;
        for (index, c) in prefix.char_indices().rev() {
            if c.is_whitespace() {
                if saw_word {
                    self.cursor = index.saturating_add(c.len_utf8());
                    if self.cursor != before {
                        self.touch();
                    }
                    return;
                }
            } else {
                saw_word = true;
            }
        }
        self.cursor = 0;
        if self.cursor != before {
            self.touch();
        }
    }

    /// Move to the end of the next word.
    ///
    /// Skips the word at the cursor — or, from whitespace, the run
    /// and the word after it — landing just past that word's last
    /// character: the readline forward-word spot.
    fn move_word_right(&mut self) {
        let before = self.cursor;
        let rest = self.text.get(self.cursor..).unwrap_or("");
        let mut saw_word = false;
        for (index, c) in rest.char_indices() {
            if c.is_whitespace() {
                if saw_word {
                    self.cursor = self.cursor.saturating_add(index);
                    if self.cursor != before {
                        self.touch();
                    }
                    return;
                }
            } else {
                saw_word = true;
            }
        }
        self.cursor = self.text.len();
        if self.cursor != before {
            self.touch();
        }
    }

    /// Delete the character before the cursor.
    ///
    /// At a line start the previous line break goes instead,
    /// joining the two lines — backspace never stalls at a
    /// boundary.
    fn delete_before_cursor(&mut self) {
        self.history.reset();
        self.draft = None;
        if let Some(c) = self.char_before() {
            self.touch();
            let cut = self.cursor.saturating_sub(c.len_utf8());
            self.text.drain(cut..self.cursor);
            self.cursor = cut;
        }
    }

    /// Delete the character after the cursor.
    ///
    /// A no-op at the buffer end; deletes the line separator when it
    /// is next, joining the lines.
    fn delete_at_cursor(&mut self) {
        self.history.reset();
        self.draft = None;
        if let Some(c) = self.char_after() {
            self.touch();
            let end = self.cursor.saturating_add(c.len_utf8());
            self.text.drain(self.cursor..end);
        }
    }

    /// Delete back to the start of the previous word.
    ///
    /// The whitespace run behind it goes too, matching where
    /// [`InputEditor::move_word_left`] would land.
    fn delete_word_before(&mut self) {
        self.history.reset();
        self.draft = None;
        let target = {
            let prefix = self.text.get(..self.cursor).unwrap_or("");
            let mut saw_word = false;
            let mut cut = 0;
            for (index, c) in prefix.char_indices().rev() {
                if c.is_whitespace() {
                    if saw_word {
                        cut = index.saturating_add(c.len_utf8());
                        break;
                    }
                } else {
                    saw_word = true;
                }
            }
            cut
        };
        if target < self.cursor {
            self.touch();
            self.text.drain(target..self.cursor);
            self.cursor = target;
        }
    }
}

impl Default for InputEditor {
    fn default() -> Self {
        Self::new()
    }
}

/// The wrap's rows and the caret's cell within them for one buffer.
///
/// [`InputEditor::display_rows_and_caret`] is this run over the editor's
/// own buffer; the question draft runs it over a borrowed string, so the
/// app's two editable surfaces break text at the same points and read the
/// caret out of the same layout. A second wrap of the draft's own would
/// have put the caret on one row and the text on another the first time
/// the two algorithms disagreed about where a line breaks.
///
/// `cursor` is a byte offset into `text`; the caret is the `(row, column)`
/// its cell lands on within the returned rows, `None` for a buffer with no
/// caret inside it.
pub(crate) fn wrap_rows_and_caret(
    text: &str,
    cursor: usize,
    width: u16,
) -> (Vec<String>, Option<(u16, u16)>) {
    let cap = usize::from(width.max(1));
    let before = text.get(..cursor).unwrap_or("");
    let caret_line = before.matches('\n').count();
    let caret_bytes = before.rfind('\n').map_or(cursor, |break_at| {
        cursor.saturating_sub(break_at.saturating_add(1))
    });
    let mut rows: Vec<String> = Vec::new();
    let mut caret: Option<(usize, usize)> = None;
    let mut row: usize = 0;
    for (index, logical) in text.split('\n').enumerate() {
        let wrapped = wrap_greedy(logical, cap);
        if index == caret_line {
            let cell = if caret_bytes == logical.len() {
                end_of_line_caret(logical, cap)
            } else {
                caret_cell_in_line(logical, &wrapped, caret_bytes).unwrap_or((0, 0))
            };
            caret = Some((row.saturating_add(cell.0), cell.1));
        }
        if wrapped.is_empty() {
            rows.push(String::new());
        } else {
            rows.extend(wrapped.into_iter().map(std::borrow::Cow::into_owned));
        }
        row = rows.len();
    }
    if rows.is_empty() {
        rows.push(String::new());
    }
    if caret.is_some_and(|(row, _)| row == rows.len()) {
        rows.push(String::new());
    }
    let caret = caret.map(|(row, column)| {
        (
            u16::try_from(row).unwrap_or(u16::MAX),
            u16::try_from(column).unwrap_or(u16::MAX),
        )
    });
    (rows, caret)
}

#[cfg(test)]
mod composer_history_tests {
    use super::*;

    #[test]
    fn a_push_records_and_collapses_consecutive_duplicates() {
        let cell = ComposerHistory::new();
        cell.push("one".to_string());
        cell.push("two".to_string());
        cell.push("two".to_string());
        assert_eq!(
            cell.snapshot(),
            vec!["one".to_string(), "two".to_string()],
            "a consecutive duplicate collapses to one entry"
        );
    }

    #[test]
    fn the_cap_evicts_the_oldest_entry() {
        let cell = ComposerHistory::new();
        for index in 0..(InputHistory::max_entries() + 5) {
            cell.push(format!("p{index}"));
        }
        let snapshot = cell.snapshot();
        assert_eq!(
            snapshot.len(),
            InputHistory::max_entries(),
            "the cell holds the cap exactly"
        );
        assert_eq!(
            snapshot.first().map(String::as_str),
            Some("p5"),
            "the five oldest entries left first"
        );
        assert_eq!(
            snapshot.last().map(String::as_str),
            Some(format!("p{}", InputHistory::max_entries() + 4).as_str()),
            "the newest entry stands last"
        );
    }

    #[test]
    fn a_replace_runs_every_entry_through_the_same_push() {
        // A resumed history longer than the cap, or carrying consecutive
        // duplicates, lands in the cell under the same rules the panel
        // pushes with — memory and file keep one number.
        let cell = ComposerHistory::new();
        cell.replace(vec![
            "one".to_string(),
            "one".to_string(),
            "two".to_string(),
        ]);
        assert_eq!(
            cell.snapshot(),
            vec!["one".to_string(), "two".to_string()],
            "the duplicates collapsed"
        );
        let long: Vec<String> = (0..InputHistory::max_entries() + 3)
            .map(|index| format!("p{index}"))
            .collect();
        cell.replace(long);
        let snapshot = cell.snapshot();
        assert_eq!(snapshot.len(), InputHistory::max_entries());
        assert_eq!(
            snapshot.first().map(String::as_str),
            Some("p3"),
            "the oldest entries left first, past the cap"
        );
    }

    #[test]
    fn a_clear_and_handles_share_one_list() {
        let cell = ComposerHistory::new();
        let clone = cell.clone();
        cell.push("kept".to_string());
        assert_eq!(clone.snapshot(), vec!["kept".to_string()], "handles share");
        clone.clear();
        assert!(cell.snapshot().is_empty(), "the clear is shared too");
    }

    #[test]
    fn a_kept_tail_leaves_the_fresh_session_s_prompts_and_releases_the_claim() {
        // One prompt before a rotation's verdict and one after: the head
        // that stood at the clear leaves with the ended conversation, the
        // tail stays, and the claim goes with the head — the list that
        // remains is the fresh session's, filed by its own publish.
        let cell = ComposerHistory::new();
        cell.push("before the clear".to_string());
        let cut = cell.snapshot().len();
        cell.push("after the clear".to_string());
        cell.claim(uuid::Uuid::new_v4());
        cell.keep_tail(cut);
        assert_eq!(
            cell.snapshot(),
            vec!["after the clear".to_string()],
            "the tail alone stays"
        );
        assert_eq!(
            cell.snapshot_for(uuid::Uuid::new_v4()),
            Some(vec!["after the clear".to_string()]),
            "unclaimed again: the fresh session's publish files the tail"
        );
    }

    #[test]
    fn a_resume_claims_the_list_and_a_clear_releases_it() {
        // The claim is the save lane's guard: the list answers for its
        // own session and for none while unclaimed, and never for the
        // session a resume moved the target off of.
        let cell = ComposerHistory::new();
        cell.push("mine".to_string());
        let anyone = uuid::Uuid::new_v4();
        assert_eq!(
            cell.snapshot_for(anyone),
            Some(vec!["mine".to_string()]),
            "an unclaimed list is the recording process's own, whoever files it"
        );
        let resumed = uuid::Uuid::new_v4();
        cell.replace_session(resumed, vec!["theirs".to_string()]);
        assert_eq!(
            cell.snapshot_for(resumed),
            Some(vec!["theirs".to_string()]),
            "the resumed session's list answers to the resumed session"
        );
        assert_eq!(
            cell.snapshot_for(anyone),
            None,
            "and to no other session's file"
        );
        cell.clear();
        assert_eq!(
            cell.snapshot_for(anyone),
            Some(Vec::new()),
            "a /clear releases the claim: the fresh session records unclaimed"
        );
        cell.push("the opening session's".to_string());
        let opening = uuid::Uuid::new_v4();
        let moved_to = uuid::Uuid::new_v4();
        cell.claim(opening);
        assert_eq!(
            cell.snapshot_for(opening),
            Some(vec!["the opening session's".to_string()]),
            "a move names the opening session's list its own"
        );
        assert_eq!(
            cell.snapshot_for(moved_to),
            None,
            "and the session the target moved to files its own list until the arm lands"
        );
    }
}
