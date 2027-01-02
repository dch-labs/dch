//! Transcript persistence: the background writer that folds
//! display and machine snapshots into session files, the handle
//! turns use to feed it, and the naming slot session identity
//! arms and settles through it.
//!
//! A session exists once a prompt has been submitted: the target a
//! fresh launch names stands closed until the first user row opens it,
//! and nothing is written under a closed target.

use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;

use dch_tui::TuiMessage;

/// The session-file token totals for the live counters.
///
/// One mapping for the save sites — the turn-end hook and the publish
/// that opens a session — so the file always carries the totals
/// the status bar showed at the moment of the save, including the
/// ones a resume restored; a poisoned lock records zeros rather than
/// blocking a save.
pub(crate) fn snapshot_tokens(
    live: &Arc<std::sync::Mutex<dch_tui::TokenCounts>>,
) -> crate::session::SessionTokens {
    live.lock().map_or_else(
        |_| crate::session::SessionTokens::default(),
        |counts| tokens_of(&counts),
    )
}

/// The saveable figures of the shared counters, read under their lock.
///
/// The half [`snapshot_tokens`] gives without taking the lock itself: a
/// reader that needs the counters' owner beside them — the completion hook —
/// holds the counters' lock over both.
pub(crate) fn tokens_of(counts: &dch_tui::TokenCounts) -> crate::session::SessionTokens {
    crate::session::SessionTokens {
        cumulative_input: counts.cumulative_input,
        cumulative_output: counts.cumulative_output,
        last_input_tokens: counts.input,
        context_tokens: counts.context_tokens,
    }
}

/// The handle a turn-end hook uses to hand transcripts to the writer.
///
/// Holds the shared one-slot mailbox: publishing a snapshot
/// overwrites whatever is still waiting, so at most one pending
/// transcript is ever retained — a stalled write cannot pile
/// snapshots up behind it. Publishing is all the hook does — cheap
/// enough to run inline on the render task.
pub(crate) struct TranscriptHandle {
    /// The one-slot mailbox this handle publishes into, shared with the writer.
    ///
    /// Holds the newest waiting snapshot of each half — display and
    /// machine — under one lock; a publish overwrites the waiting
    /// snapshot of its own half rather than queueing behind it,
    /// which is what bounds retention at one transcript per half.
    pending: Arc<std::sync::Mutex<PendingSaves>>,

    /// The condvar that wakes the writer for a publish.
    ///
    /// The writer sleeps only while the slot sits empty and
    /// re-checks on every wake, so a notify racing a drain costs
    /// one spurious look and a published snapshot never waits
    /// unseen.
    signal: Arc<std::sync::Condvar>,

    /// The writer's current save target.
    ///
    /// Held in a swappable cell so a `/clear` can move future saves
    /// to a fresh session file while the ended one stands, and a
    /// relabel can swap the model without moving the session id. A
    /// publish pins the saver it finds into the snapshot it takes,
    /// so a save already in flight keeps the destination it was
    /// aimed at — a swap mid-write cannot rename it onto the new
    /// file.
    pub(crate) saver: Arc<std::sync::Mutex<Arc<crate::session::SessionSaver>>>,

    /// The session id a naming call is currently in flight for.
    ///
    /// Armed for exactly the session whose claim spawned the
    /// one-shot title call and cleared when that call settles, so a
    /// prompt claimed while its own session's name is still being
    /// coined buys no second call. The slot follows identity: a
    /// session the host swapped in meanwhile — a `/clear` rotation, a
    /// live resume — owes its own call and fires it, and the retired
    /// session's settling task can neither arm nor disarm another
    /// session's naming. Shared by every clone — the spawned task
    /// settles it through its own handle.
    naming_in_flight: Arc<std::sync::Mutex<Option<uuid::Uuid>>>,

    /// The naming call's task, while it runs.
    ///
    /// Held so a session boundary can end it: a title request that outlives
    /// its session — the response arriving after a `/clear` or a resume
    /// moved the transcript on — would be recorded by the tap under the
    /// session the recorder is keyed to by then, in another session's file
    /// than the transcript it still updates. A boundary reaps the task
    /// before the new session stands.
    naming_task: Arc<std::sync::Mutex<Option<tokio::task::JoinHandle<()>>>>,

    /// Whether the save target's session stands open for writing.
    ///
    /// Shared by every clone. A publish reads it under the saver lock
    /// and pins its saver in the same hold, so its decision to open is
    /// one step against a rotation or a retarget. A fresh launch and a
    /// `/clear`'s fresh identity stand closed — no prompt has opened
    /// them, and nothing is written until one does. The first user row
    /// opens the target, and a session whose file already stands — a
    /// resumed one — is opened by the swap that names it.
    opened: Arc<AtomicBool>,

    /// The saved-session composer history, when a host wired one.
    ///
    /// The panel writes it on every sent prompt; the publish path reads
    /// it under its lock and stamps the pinned saver, so every save
    /// carries the list as of that turn. Shared behind an arc-and-mutex
    /// because the panel's submit path and this lane run on different
    /// tasks, and because a cell installed after the clones propagated
    /// must still reach them. The list is read for the saver's session
    /// alone ([`dch_tui::ComposerHistory::snapshot_for`]): a cell another session
    /// claims is the panel's not-yet-replaced list, and the publish
    /// falls back to the target's own.
    history_cell: Arc<std::sync::Mutex<Option<dch_tui::ComposerHistory>>>,

    /// Whether the save target's envelope moved since a publish or a
    /// metadata save last carried it.
    ///
    /// Raised by every stamp on the saver that changes it — the model, the
    /// title, the mode, the overlay, the defaults hash — and lowered under
    /// the same lock by the publish that pins the saver into a snapshot and
    /// by the metadata save that queues the envelope alone. What it guards
    /// is a setting the session accepted reaching the file without a
    /// publish of the panel's: a session left idle keeps it, and a
    /// transition off the session writes it before the target moves.
    /// Shared by every clone, and read or written only under the saver lock.
    metadata_unsaved: Arc<AtomicBool>,

    /// The session the target just left, for a completion that drains late.
    ///
    /// A turn can end while the driver moves the target onto another
    /// session — a resume, or a `/clear` whose view the panel emptied at
    /// its keystroke — and the panel drains that completion only after the
    /// move: its rows belong to the conversation the outgoing saver names,
    /// so they are filed under that saver rather than dropped, and never
    /// under the session that followed, with the accounting the transition
    /// filed beside it whenever the hook could not vouch for the shared
    /// counters by then. Set by the rotation or the retarget to what it
    /// replaced, and `None` until one has. One saver deep: a completion for
    /// a session before the last is older than any the queue holds.
    retired: Arc<std::sync::Mutex<Option<Retired>>>,

    /// The totals the target's last publish carried.
    ///
    /// What a transition files beside the outgoing saver
    /// ([`retired`](Self::retired)) when it is a retarget, and what the
    /// target's own publishes fall back to when the hook could not vouch for
    /// the shared counters: the totals that session last published with — at
    /// a retarget the resumed session's seed, at a rotation zero — never the
    /// counters, which the transition has reseeded or left for the session
    /// that followed.
    last_tokens: Arc<std::sync::Mutex<crate::session::SessionTokens>>,
}

impl Clone for TranscriptHandle {
    /// Clone the mailbox handle.
    ///
    /// Every cell is a shared arc, so a clone publishes through the
    /// same one-slot mailbox the original does — the hook, the driver
    /// and the host all write through one target, and each sees it
    /// open and close together.
    fn clone(&self) -> Self {
        Self {
            pending: Arc::clone(&self.pending),
            signal: Arc::clone(&self.signal),
            saver: Arc::clone(&self.saver),
            naming_in_flight: Arc::clone(&self.naming_in_flight),
            naming_task: Arc::clone(&self.naming_task),
            opened: Arc::clone(&self.opened),
            history_cell: Arc::clone(&self.history_cell),
            metadata_unsaved: Arc::clone(&self.metadata_unsaved),
            retired: Arc::clone(&self.retired),
            last_tokens: Arc::clone(&self.last_tokens),
        }
    }
}

/// The state a live resume adopted, as the retarget takes it.
///
/// What the resume read into the saver — the filtered layer, the saved
/// recall, the stamp of the record it kept, and the resumed session's own
/// accounting — travels together because it is one record: the layer and the
/// recall are what the file will carry, the stamp says whether the queue or
/// the disk was the record adopted, which settles what the writer still
/// holds for the session ([`PendingSaves::adopt_queued_of`]), and the
/// accounting is what the target's publishes fall back to when the shared
/// counters cannot be vouched for. The paths the adoption refused decide
/// both that the file needs the adopted envelope's own save and what that
/// save takes out of it.
#[derive(Debug, Clone)]
pub(crate) struct AdoptedState {
    /// The session's layer, cut to what a session may carry and adopted against today's defaults.
    ///
    /// What the saver carries from the swap on, so the file the resumed run
    /// publishes into states the session's choices and never the operator's
    /// territory or a value the current defaults refuse.
    pub(crate) overlay: dch_config::SessionOverlay,

    /// The saved recall the resume keeps, in acceptance order.
    ///
    /// The prompts the file recorded as sent; the retarget hands them to the
    /// saver's history, where the cell's next snapshot takes them from.
    pub(crate) history: Vec<String>,

    /// The stamp of the record the adoption kept: the disk file's own, or the queued record's when the queue was the newer one.
    ///
    /// What the writer still holds for the session is settled against it: a
    /// queued record at or after it was the record adopted and is re-queued
    /// under the adopted saver, one before it is stale and dropped.
    pub(crate) adopted_at: chrono::DateTime<chrono::Utc>,

    /// The resumed session's own totals, as the resume seeded the shared counters.
    ///
    /// What the target's publishes carry when the hook could not vouch for
    /// the shared counters: the accounting the session started this run
    /// with, never the one the session before it left behind.
    pub(crate) tokens: crate::session::SessionTokens,

    /// The saved layer's entries the adoption refused or dropped — the keys
    /// each was judged by, with the value the document stated at it — when
    /// any stand.
    ///
    /// The file still carries the layer as it was saved, with every entry
    /// the user was told was refused. Each is marked removed on its value,
    /// by those keys, on the resumed saver — and nothing else of the layer
    /// is marked, so the file's other entries stand as the file has them —
    /// and the retarget
    /// queues that saver's own save, so the file states the adoption without
    /// waiting for a publish or a commit that may never come.
    pub(crate) refused: Vec<(Vec<String>, toml::Value)>,

    /// The mode a launch flag names, when one stands.
    ///
    /// The process's standing override over the resumed document: once the
    /// adoption settles, the retarget marks the mode and its overlay entry
    /// as this resume's own change, so the first save writes them and the
    /// next resume without a flag finds them on disk.
    pub(crate) standing: Option<dch_config::PermissionMode>,

    /// Whether the record the resume kept supersedes the queue's transcript.
    ///
    /// The resume's selection
    /// ([`disk_supersedes_queued`](crate::resume::disk_supersedes_queued)):
    /// the file's rows already carry what the queue's transcript holds, or
    /// another lineage's record stands. Settlement then retires the
    /// session's transcript entries rather than restamping them
    /// ([`PendingSaves::retire_superseded_rows_of`]), so a later drain cannot
    /// replace the record the resume selected; the envelope's own entry is
    /// reborn as the adoption's save as ever.
    pub(crate) superseded: bool,

    /// The queue's watermark when the resume read it.
    ///
    /// The first revision count a publish after that read could carry: a
    /// transcript numbered from it is set aside with the session's
    /// superseded rows — its lineage predates the record the resume kept —
    /// and reported back from the retarget
    /// ([`LatePublish`]) rather than
    /// dropped in silence. `0` when no queue was read.
    pub(crate) read_through: u64,
}

impl TranscriptHandle {
    /// Publish one conversation snapshot for the writer, and say
    /// whether it was taken.
    ///
    /// Replaces the session's own waiting snapshot — within a session
    /// only the newest transcript is worth writing — while a snapshot
    /// the identity swap stranded for the outgoing session stays
    /// queued beside it, so a stalled writer cannot drop the ended
    /// session's last turn because the fresh session published behind
    /// it. Never blocks and never fails visibly.
    ///
    /// A closed target takes only the snapshot that opens it: a session
    /// exists once a prompt has been submitted, so a conversation with
    /// no user row — a launch's, a `/model` switch's republish of it, a
    /// `/clear`'s — is no session's record and is dropped, `false`.
    /// The first user row opens the target and is written.
    ///
    /// The composer history on the saver is the target session's own
    /// list, never another session's: the panel's cell answers only
    /// while it is unclaimed or claimed for the target, and a cell a
    /// resume has not yet re-seeded — the target moved first, the
    /// panel's arm lands after — leaves the target's own list standing.
    /// The saver the snapshot pins carries the envelope as it stands at
    /// the publish, so whatever was stamped on it before is written with
    /// the transcript and needs no metadata save of its own.
    ///
    /// The saver lock is held until the snapshot is queued: the saver the
    /// publish pins, the mark it clears, and the slot its snapshot takes are
    /// one step against a stamp. Released between the pin and the queue, a
    /// commit's [`set_overlay`](Self::set_overlay) and
    /// [`persist_metadata`](Self::persist_metadata) could land in the gap —
    /// queue the envelope for the session, and clear the mark — and the
    /// publish would then replace that save with its older saver, the
    /// accepted setting gone from the queue with nothing owed.
    pub(crate) fn send(
        &self,
        messages: Vec<TuiMessage>,
        tokens: crate::session::SessionTokens,
    ) -> bool {
        self.send_pair_as(None, messages, Some(tokens), None)
            .unwrap_or(false)
    }

    /// Publish one completion — its display rows and its machine history — under one saver.
    ///
    /// The turn-end hook's publish: `session` names the session the panel's
    /// transcript belongs to, and the saver for it is pinned once, under the
    /// saver lock — the target's own while it still stands there, otherwise
    /// the session the transition retired, so a completion that drains
    /// after a resume or a rotation is still filed under the conversation
    /// that produced it rather than dropped, and never under the session
    /// that followed — with that session's last totals, never the shared
    /// counters the move has reseeded. Both halves are queued in that one
    /// locked step, so the machine history cannot take a later pin and land
    /// under another saver. A session the target never held and did not
    /// just leave files nothing (`None`); a session held without a saver
    /// standing for it answers the same. `None` for `session` names no identity and pins the
    /// target as it stands, as [`send`](Self::send) does. A model switch
    /// keeps the session and the save with it.
    ///
    /// `tokens` is the shared counters as the hook read them, and `None`
    /// when the hook could not vouch for them — seeded for a session other
    /// than the one named: the publish then carries the named session's own
    /// last totals, the current saver's record or the retired saver's, so no
    /// publish files one session's rows under another's accounting. A
    /// vouched set always rides the publish, the retired saver's included:
    /// the counters were the panel's session's when the hook read them, and
    /// hold the completed turn's final figures, where the retired entry's
    /// were captured at the move.
    pub(crate) fn send_pair_as(
        &self,
        session: Option<uuid::Uuid>,
        messages: Vec<TuiMessage>,
        tokens: Option<crate::session::SessionTokens>,
        machine: Option<MachineSnapshot>,
    ) -> Option<bool> {
        let mut saver_cell = self
            .saver
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let current = saver_cell.session_id();
        let retired = match session {
            Some(session) if session != current => Some(
                self.retired
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .as_ref()
                    .filter(|retired| retired.saver.session_id() == session)?
                    .clone(),
            ),
            _ => None,
        };
        let opened = retired.is_none();
        let pinned = retired.as_ref().map_or_else(
            || Arc::clone(&saver_cell),
            |retired| Arc::clone(&retired.saver),
        );
        if opened && !self.opened.load(Ordering::SeqCst) {
            if !messages
                .iter()
                .any(|message| matches!(message, TuiMessage::User { .. }))
            {
                return Some(false);
            }
            self.opened.store(true, Ordering::SeqCst);
        }
        if opened {
            self.metadata_unsaved.store(false, Ordering::SeqCst);
        }
        let saver = if let Some(retired) = retired.as_ref() {
            self.with_history_from_cell(&retired.saver)
        } else {
            let copy = self.with_history_from_cell(&saver_cell);
            *saver_cell = Arc::clone(&copy);
            copy
        };
        let tokens = if let Some(retired) = retired {
            tokens.unwrap_or(retired.tokens)
        } else {
            let mut last = self
                .last_tokens
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let tokens = tokens.unwrap_or(*last);
            *last = tokens;
            tokens
        };
        let saved_at = chrono::Utc::now();
        let mut machine = machine;
        if let Some(machine) = machine.as_mut() {
            machine.saver = Some(Arc::clone(&pinned));
            machine.saved_at = machine.saved_at.max(saved_at);
        }
        let mut pending = self
            .pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let paired = pending.push_display(TranscriptSnapshot {
            settles: None,
            messages,
            tokens,
            saved_at,
            revision: 0,
            envelope_revision: 0,
            retried: false,
            saver,
        });
        if let Some(mut machine) = machine {
            machine.paired = Some(paired);
            pending.push_machine(machine);
        }
        drop(pending);
        drop(saver_cell);
        self.signal.notify_one();
        Some(true)
    }

    /// Note the outgoing session's final totals as the target leaves it.
    ///
    /// The resume's first half: the shared counters still hold the outgoing
    /// session's figures when the target moves, and [`retarget`](Self::retarget)
    /// retires its saver with what stands here — so a completion draining
    /// after the resume is filed under the retired saver with the outgoing
    /// session's own final totals, never the ones a later publish of it
    /// happened to carry or the resumed session's.
    pub(crate) fn note_outgoing_totals(&self, totals: crate::session::SessionTokens) {
        *self
            .last_tokens
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = totals;
    }

    /// Keep `saver` as the session the target just left.
    ///
    /// A rotation's or a retarget's first half, under the saver lock the
    /// caller holds: the saver about to be replaced is what a completion
    /// draining after the move is filed under, with the accounting the
    /// caller names — the ended session's final usage at a rotation, its
    /// last publish's at a retarget — and only the latest retired session
    /// is kept.
    fn retire(
        &self,
        saver: Arc<crate::session::SessionSaver>,
        tokens: crate::session::SessionTokens,
    ) {
        *self
            .retired
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(Retired { saver, tokens });
    }

    /// Queue the save target's envelope for its session, when it moved since a save last carried it.
    ///
    /// The driver's own metadata save, and the answer to a commit the
    /// panel may publish too late: a setting the session accepted is on
    /// its way to the file the moment the commit stands, whichever task
    /// drains the session lane and whenever. Answers whether anything was
    /// put in the writer's way — a stamp that left the envelope as it was
    /// queues nothing new, but a failed save the session still owes goes
    /// back in the queue, so the repeated commit after storage recovers is
    /// what retries it. A session whose file does not stand writes nothing
    /// when the writer arrives at it.
    pub(crate) fn persist_metadata(&self) -> bool {
        let mut saver_cell = self
            .saver
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        self.pin_metadata(&mut saver_cell)
    }

    /// Queue one save of the saver's envelope alone, under the saver lock the caller holds.
    ///
    /// The unsaved mark is lowered first, in the same hold the stamps
    /// raise it, so a stamp landing after this call raises it again and
    /// earns its own save. The envelope rides to the writer however the
    /// session's content stands: a transcript still waiting for the writer
    /// takes the new envelope and keeps its content, and otherwise the
    /// writer writes the envelope over the file as it stands. The composer
    /// history is read from the panel's cell as a publish reads it, so the
    /// file's recall never regresses to a list older than the one it holds.
    /// With the mark already down there is no new envelope to carry, and
    /// the call still reaches for a save of this session the writer failed
    /// to land
    /// ([`PendingSaves::requeue_failed_of`]): the mark was cleared when
    /// that save was first queued, so nothing else would ever ask for it
    /// again. The saver the save pins becomes the target
    /// ([`with_history_from_cell`](Self::with_history_from_cell)): its
    /// baseline is the list just read, so a later pin of an unchanged list
    /// records no additions.
    fn pin_metadata(
        &self,
        saver: &mut std::sync::MutexGuard<'_, Arc<crate::session::SessionSaver>>,
    ) -> bool {
        if !self.metadata_unsaved.swap(false, Ordering::SeqCst) {
            let moved = {
                let mut pending = self
                    .pending
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                pending.requeue_failed_of(saver.session_id())
            };
            if moved {
                self.signal.notify_one();
            }
            return moved;
        }
        let pinned = self.with_history_from_cell(saver);
        **saver = Arc::clone(&pinned);
        let saver = pinned;
        let mut pending = self
            .pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        pending.push_metadata(saver, None);
        drop(pending);
        self.signal.notify_one();
        true
    }

    /// The saver with the composer history the panel's cell holds for its session.
    ///
    /// The list a publish and a metadata save alike stamp onto the saver
    /// they queue: the panel's cell answers while it is unclaimed or
    /// claimed for the saver's session, and otherwise the saver's own list
    /// stands — a cell a resume has not yet re-seeded is the ended
    /// session's, and the target's own recall rides instead. The caller
    /// that pins the live cell moves it onto the copy
    /// ([`send_pair_as`](Self::send_pair_as), [`pin_metadata`](Self::pin_metadata)):
    /// the copy's list is the baseline the next pin's additions are counted
    /// from, so an unchanged list records none. Under a baseline left where
    /// the launch or the resume set it, every later save recorded the same
    /// submissions again, and a file written under redaction — whose entries
    /// no longer match the raw text the additions carry — took each for a
    /// new one and appended it once more.
    fn with_history_from_cell(
        &self,
        saver: &Arc<crate::session::SessionSaver>,
    ) -> Arc<crate::session::SessionSaver> {
        let id = saver.session_id();
        let model = saver.model.clone();
        let history = {
            let cell = self
                .history_cell
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            cell.as_ref().and_then(|cell| cell.snapshot_for(id))
        };
        let history = history.unwrap_or_else(|| saver.history().to_vec());
        Arc::new(saver.with_identity(id, model).with_history(history))
    }

    /// Publish one machine-history snapshot for the writer.
    ///
    /// Same per-session replacement as [`send`](Self::send), for the
    /// engine's committed history; the writer persists it under its
    /// own sibling file, so the display half in flight beside it is
    /// never held back by this half or vice versa. A closed target
    /// takes none: with no prompt behind it, the history is no
    /// session's record either.
    pub(crate) fn send_machine(&self, machine: MachineSnapshot) {
        let saver_cell = self
            .saver
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !self.opened.load(Ordering::SeqCst) {
            return;
        }
        let saver = saver_cell.clone();
        drop(saver_cell);
        self.queue_machine(machine, saver);
    }

    /// Publish a machine-history snapshot on its own, taken now.
    ///
    /// The driver's republishes: the loop's committed history read after a
    /// run, or the folded history after a compaction — no transcript beside
    /// them, so the snapshot pairs with the display file as it stands when
    /// the writer reaches it ([`paired`](MachineSnapshot::paired) `None`).
    pub(crate) fn publish_machine(
        &self,
        messages: Arc<Vec<loopctl::message::Message>>,
        compactions: u32,
    ) {
        self.send_machine(MachineSnapshot {
            messages,
            saved_at: chrono::Utc::now(),
            compactions,
            saver: None,
            paired: None,
        });
    }

    /// Put one machine-history snapshot in the writer's queue under the saver it was pinned to.
    ///
    /// The pin is the destination: the writer persists the snapshot under
    /// that saver's session whatever the cell holds by the time it is
    /// taken, so a rotation or a retarget between the publish and the
    /// write cannot redirect it.
    fn queue_machine(
        &self,
        mut machine: MachineSnapshot,
        saver: Arc<crate::session::SessionSaver>,
    ) {
        machine.saver = Some(saver);
        let mut pending = self
            .pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        pending.push_machine(machine);
        drop(pending);
        self.signal.notify_one();
    }

    /// The newest queued state of `id`: its envelope, and the transcript when one waits.
    ///
    /// A live resume reads the target's latest queued state through here
    /// before falling back to disk: a snapshot still waiting on the writer
    /// is newer than the file it will become, and resuming from the stale
    /// file would replace it. The envelope — the model, the overlay, the
    /// hash, the mode, the title, the recall — is read on its own, off the
    /// newest display save of the session in either half: a metadata save
    /// still waiting names it, a published snapshot's saver does, and a
    /// commit whose transcript the writer already drained still reaches the
    /// resume through the save it queued. The published transcript is the
    /// newest of either half when one stands, and `None` when none does —
    /// the file's content is then the freshest, and the resume keeps it
    /// under the queued envelope. The read clones and leaves the queue
    /// untouched — the writer still persists what it holds while the
    /// resumed runner builds on the newer content. A machine half older
    /// than the display half it would pair with is left out, the same
    /// staleness judgment the disk path applies. Snapshots the writer has
    /// taken and is writing stay visible here until their write lands.
    pub(crate) fn latest_queued_for(&self, id: uuid::Uuid) -> Option<QueuedForResume> {
        let pending = self
            .pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let envelope = newest_for(&pending, id)?;
        let saved_at = envelope.stamped_at();
        let saver = Arc::clone(envelope.saver());
        let read_through = pending.read_through();
        let (model, permission_mode, title, overlay, history, defaults_hash) = match envelope {
            WaitingDisplay::Published(snapshot) => {
                snapshot.saver.settings_over_the_file().into_parts()
            }
            WaitingDisplay::Metadata { saver, .. } => saver.settings_over_the_file().into_parts(),
        };
        let transcript = newest_published(&pending, id).map(|display| QueuedTranscript {
            messages: display.messages.clone(),
            tokens: display.tokens,
            machine: pending
                .machine
                .iter()
                .rev()
                .find(|waiting| {
                    waiting.saver.as_ref().map(|pinned| pinned.session_id()) == Some(id)
                })
                .or_else(|| {
                    pending.in_flight_machine.iter().rev().find(|waiting| {
                        waiting.saver.as_ref().map(|pinned| pinned.session_id()) == Some(id)
                    })
                })
                .filter(|waiting| waiting.saved_at >= display.saved_at)
                .map(|waiting| {
                    (
                        std::sync::Arc::clone(&waiting.messages),
                        waiting.compactions,
                    )
                }),
            saved_at: display.saved_at,
            retried: display.retried,
        });
        Some(QueuedForResume {
            saver,
            read_through,
            transcript,
            saved_at,
            model,
            overlay,
            history,
            defaults_hash,
            permission_mode,
            title,
        })
    }

    /// The queue's watermark for `id`'s next publish, read for a resume.
    ///
    /// [`QueuedForResume::read_through`](QueuedForResume) for a session
    /// whose queue read answered nothing: the retarget takes the watermark
    /// either way, so a publish that lands between the read and the adoption
    /// is reported whatever the queue held.
    pub(crate) fn read_through(&self) -> u64 {
        self.pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .read_through()
    }

    /// A handle with no writer behind it, for resume-flow tests.
    ///
    /// Published snapshots wait in the queue untouched — there is no
    /// thread to drain them — so a test drives the exact state a
    /// stalled writer leaves behind without racing one.
    #[cfg(test)]
    pub(crate) fn handle_without_writer(saver: Arc<crate::session::SessionSaver>) -> Self {
        Self {
            pending: Arc::new(std::sync::Mutex::new(PendingSaves::default())),
            signal: Arc::new(std::sync::Condvar::new()),
            saver: Arc::new(std::sync::Mutex::new(saver)),
            naming_in_flight: Arc::new(std::sync::Mutex::new(None)),
            naming_task: Arc::new(std::sync::Mutex::new(None)),
            opened: Arc::new(AtomicBool::new(false)),
            history_cell: Arc::new(std::sync::Mutex::new(None)),
            metadata_unsaved: Arc::new(AtomicBool::new(false)),
            retired: Arc::new(std::sync::Mutex::new(None)),
            last_tokens: Arc::new(std::sync::Mutex::new(
                crate::session::SessionTokens::default(),
            )),
        }
    }

    /// Relabel the saver's model without moving its session id.
    ///
    /// A `/model` switch changes the model the session runs, and the
    /// envelope's model field must follow: the file a later
    /// `--resume` reads names the model this session ended on, which
    /// is the model the next run of that session defaults to. The
    /// id stays exactly where it is — the switch moves the model,
    /// never the identity.
    pub(crate) fn relabel_model(&self, model: &str) {
        let mut saver = self
            .saver
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let moved = saver.model != model;
        let id = saver.session_id();
        self.swap_saver(&mut saver, moved, |held| {
            held.with_identity(id, model.to_string())
        });
    }

    /// Record a launch flag's model as the adopted layer's own, as a launch does.
    ///
    /// A live resume under `--model` runs the flag's model while the adopted
    /// layer still names the saved session's; the retarget settles that layer
    /// without marking the difference, so the next saves keep the file's old
    /// model and an unflagged restart selects it rather than the model that
    /// ran. The layer's `api.model` entry is marked to the flag's name
    /// ([`with_named_model`](crate::session::SessionSaver::with_named_model)),
    /// and the unsaved mark rises when it moved, so the next save lands it.
    pub(crate) fn name_model(&self, model: &str) {
        let mut saver = self
            .saver
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let moved = saver
            .settings()
            .into_parts()
            .3
            .get("api.model")
            .and_then(toml::Value::as_str)
            != Some(model);
        self.swap_saver(&mut saver, moved, |held| held.with_named_model(model));
    }

    /// Move the writer's save target to a brand-new session, returning its id.
    ///
    /// A `/clear` calls this at rest once the loop's rewind emptied the
    /// history: the fresh identity sends every *later* save to a new file
    /// while the ended one stands whole, and a save already published keeps
    /// the destination it was published under — the pin lives in the
    /// snapshot, not the cell. The swap lives in the saver cell shared with
    /// the writer thread, so the turn-end hook's own handle — a clone of
    /// this one — begins writing under the new id from its next publish.
    /// The recorded model is the loop's current one, so the fresh file's
    /// provenance names the loop that writes it, and the fresh identity
    /// drops any permission-mode override — a fresh session runs the
    /// configuration's default, and stands closed as a launch's does:
    /// nothing is written under it until its own first prompt opens it
    /// ([`send`](Self::send)). Before the target moves, the ended
    /// session's envelope is queued for its own file whenever a stamp
    /// moved it since its last save ([`pin_metadata`](Self::pin_metadata)),
    /// so an accepted setting does not depend on a later publish to reach
    /// the file. `final_usage` is the ended session's accounting as the
    /// shared counters stand at the rotation: it is filed beside the retired
    /// saver for a completion that drains late, and the fresh session's
    /// fallback starts at zero, so no publish of the one carries the other's
    /// totals. Returns the new session id as the status bar renders it, so
    /// the driver can publish it to the display.
    pub(crate) fn rotate(&self, model: &str, final_usage: crate::session::SessionTokens) -> String {
        let mut saver = self
            .saver
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        self.hold_history_to(saver.session_id());
        self.pin_metadata(&mut saver);
        self.retire(Arc::clone(&saver), final_usage);
        let fresh = saver
            .with_identity(uuid::Uuid::new_v4(), model.to_string())
            .with_title(None)
            .with_naming_subject(None)
            .with_permission_mode(None)
            .with_history(Vec::new());
        let id = fresh.session_id().to_string();
        *saver = Arc::new(fresh);
        *self
            .last_tokens
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) =
            crate::session::SessionTokens::default();
        self.metadata_unsaved.store(false, Ordering::SeqCst);
        self.opened.store(false, Ordering::SeqCst);
        id
    }

    /// Move the writer's save target onto an existing session's file.
    ///
    /// A live resume calls this at rest: the session being adopted
    /// already has a file, and the writes that follow belong to it —
    /// the continued conversation appends to the identity it resumed
    /// rather than orphaning it under a fresh one. Like a rotation, a
    /// save already published keeps its own destination. The model
    /// recorded is the loop's current one, the same provenance a
    /// launch resume files under, and the adopted session's own
    /// permission-mode override rides along — `None` when it never
    /// carried one, dropping whatever the ended session had. The
    /// adopted session's file already stands, so the swap opens the
    /// target: the writes that follow land from the start. Before the
    /// target moves, the ended session's envelope is queued for its own
    /// file whenever a stamp moved it since its last save
    /// ([`pin_metadata`](Self::pin_metadata)): a setting that committed in
    /// it is written whether or not the display has published for it.
    /// What the writer holds for the adopted session is settled with the
    /// swap, by `adopted_at`, the stamp of the record the adoption kept:
    /// when the session's newest queued record was that record — at least as
    /// new as the file — the adoption took its content, and the entry is
    /// reborn as the adoption's own save under the saver built here, the
    /// filtered layer included, so the resumed session's file carries what it
    /// resumed with even if the run publishes nothing before it quits; when
    /// the file was written after everything queued, the queued entries are
    /// stale and the owed ones are dropped, since an entry left standing
    /// would write an old transcript back over the file the resumed run
    /// publishes into. The refused paths are marked removed on the resumed
    /// saver and nothing else of the layer is, so the file's other entries
    /// stand as the file has them.
    ///
    /// When the adoption refused or dropped entries of the saved layer, the
    /// adopted envelope's own save is queued before the target is let go:
    /// the file still carries the layer as it was saved, every refused entry
    /// included, and nothing else would write the adoption back — a run that
    /// publishes nothing before it quits, and a clean exit that flushes
    /// nothing, would leave the refused setting on disk to take effect on a
    /// later resume under defaults that accept it.
    /// Returns the id as the status bar renders it, so the driver can
    /// publish it to the display.
    pub(crate) fn retarget(
        &self,
        id: uuid::Uuid,
        model: &str,
        title: Option<String>,
        permission_mode: Option<dch_config::PermissionMode>,
        adopted: AdoptedState,
    ) -> Vec<LatePublish> {
        let AdoptedState {
            overlay,
            history,
            adopted_at,
            tokens,
            refused,
            standing,
            superseded,
            read_through,
        } = adopted;
        let mut saver = self
            .saver
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        self.hold_history_to(saver.session_id());
        self.pin_metadata(&mut saver);
        let last = *self
            .last_tokens
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        self.retire(Arc::clone(&saver), last);
        *self
            .last_tokens
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = tokens;
        let resumed = saver
            .with_identity(id, model.to_string())
            .settled()
            .with_title(title)
            .with_naming_subject(None)
            .with_permission_mode(permission_mode)
            .with_overlay(overlay.clone())
            .with_history(history)
            .settled()
            .with_overlay_entries_removed(&refused);
        let resumed = match saver.workdir() {
            Some(dir) => resumed.with_workdir(std::path::Path::new(dir)),
            None => resumed,
        };
        let filtered = !refused.is_empty();
        *saver = Arc::new(match standing {
            Some(mode) => resumed.with_standing_override(mode, &overlay),
            None => resumed,
        });
        let standing = standing.map(|mode| (mode, overlay.clone()));
        let (restamped, set_aside) = self.adopt_queued_of(
            id,
            &saver,
            adopted_at,
            standing.as_ref(),
            superseded,
            read_through,
        );
        if filtered || (standing.is_some() && !restamped) {
            self.metadata_unsaved.store(true, Ordering::SeqCst);
            self.pin_metadata(&mut saver);
        }
        self.metadata_unsaved.store(false, Ordering::SeqCst);
        self.opened.store(true, Ordering::SeqCst);
        set_aside
    }

    /// Settle what the writer holds for `session` against `saver`, under the saver lock the caller holds.
    ///
    /// The retarget's last step
    /// ([`PendingSaves::adopt_queued_of`]): the resume read took the
    /// session's newest queued record into the adopted saver when that
    /// record was the newer one, and the entry is re-queued or restamped
    /// under it; otherwise the owed entries are spent. Behind it the
    /// pending lock alone — the order every stamp keeps. Returns whether an
    /// entry was restamped, for the retarget's standing pin, queued only
    /// when none was.
    fn adopt_queued_of(
        &self,
        session: uuid::Uuid,
        saver: &Arc<crate::session::SessionSaver>,
        adopted_at: chrono::DateTime<chrono::Utc>,
        standing: Option<&Standing>,
        superseded: bool,
        read_through: u64,
    ) -> (bool, Vec<LatePublish>) {
        self.pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .adopt_queued_of(
                session,
                saver,
                adopted_at,
                standing,
                superseded,
                read_through,
            )
    }

    /// Whether the session's name has landed on the save target.
    ///
    /// The claim path reads this through
    /// [`name_session_if_owed`](crate::tui::driver::name_session_if_owed):
    /// a session with a title is never renamed, and one without
    /// tries again on its next claimed prompt.
    pub(crate) fn has_title(&self) -> bool {
        self.saver
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .title()
            .is_some()
    }

    /// The session identity the save target currently writes under.
    ///
    /// Read under the saver lock alone — never nested with the
    /// naming slot — so the claim path can arm the slot for exactly
    /// the session it is about to name.
    pub(crate) fn current_session_id(&self) -> uuid::Uuid {
        self.saver
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .session_id()
    }

    /// Open the target: its session's file already stands.
    ///
    /// A launch `--resume` names a session the store holds. The
    /// snapshot that re-seeds its file is written whatever it holds,
    /// as every later save is.
    pub(crate) fn mark_opened(&self) {
        self.opened.store(true, Ordering::SeqCst);
    }

    /// Whether the target's session stands open for writing.
    ///
    /// The host's write-throughs ask this before they touch the session
    /// directory: a rule remembered while the target is closed is
    /// withheld — there is no file to write beside — and the publish
    /// that opens the target replays it.
    #[must_use]
    pub(crate) fn is_opened(&self) -> bool {
        self.opened.load(Ordering::SeqCst)
    }

    /// The session the save target stands on.
    ///
    /// Read under the saver lock: the identity a writer stamps a stored
    /// machine history with ([`store_machine_history`](crate::tui::session::store_machine_history)).
    pub(crate) fn session_id(&self) -> uuid::Uuid {
        self.saver
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .session_id()
    }

    /// Arm the naming slot for `id` unless its call is in flight.
    ///
    /// Returns whether the caller owes the call: `false` only when
    /// the slot already holds this session, the shape that keeps a
    /// quick second prompt in one session from buying a second call.
    /// A slot held for a different session — the one a rotation or
    /// retarget just retired — gives way, so the fresh session's
    /// first prompt always fires its own naming.
    pub(crate) fn arm_naming(&self, id: uuid::Uuid) -> bool {
        let mut slot = self
            .naming_in_flight
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if *slot == Some(id) {
            return false;
        }
        *slot = Some(id);
        true
    }

    /// Settle the naming slot for `id`.
    ///
    /// The spawned task calls this when its call answers or fails,
    /// clearing the slot only when it still names that session. A
    /// session swapped in meanwhile owns the slot now, and disarming
    /// its in-flight call is not the stale task's to do — its own
    /// settle must leave that session's naming armed.
    /// Hold the running naming call's task, handing back any it replaces.
    pub(crate) fn hold_naming(
        &self,
        task: tokio::task::JoinHandle<()>,
    ) -> Option<tokio::task::JoinHandle<()>> {
        self.naming_task
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .replace(task)
    }

    /// End the naming call in flight, whatever session it was fired for.
    ///
    /// A session boundary's call: the task is aborted and its dropping
    /// waited for, so no late answer lands on a transcript that moved on,
    /// and no record of the call — the request's on the wire, a last word
    /// said as the task is dropped — is stamped under the session that
    /// followed. An abort alone is lazy: the task would be dropped at its
    /// next poll, after the boundary moved on. The in-flight slot is
    /// cleared with it, so the boundary's own session owes a call of its
    /// own.
    pub(crate) async fn reap_naming(&self) {
        let task = self
            .naming_task
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        if let Some(task) = task {
            task.abort();
            drop(task.await);
        }
        *self
            .naming_in_flight
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
    }

    pub(crate) fn settle_naming(&self, id: uuid::Uuid) {
        let mut slot = self
            .naming_in_flight
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if *slot == Some(id) {
            *slot = None;
        }
    }

    /// Record the session's name on the save target, if it still is that session.
    ///
    /// The naming task calls this when its one-shot call answers —
    /// usually mid-run, between two publishes — with the identity it
    /// captured at spawn. The cell may have moved meanwhile: a
    /// `/clear` rotated it onto a fresh session, a live resume onto
    /// an adopted one, and words coined for the retired conversation
    /// belong to neither. The compare-and-set applies the title only
    /// when the cell still holds the named session, so a stale
    /// answer strands itself while the ended session's file stands as
    /// it saved. The identity and model ride untouched: a name
    /// changes nothing about where or as whom the session saves.
    pub(crate) fn set_title_for(&self, id: uuid::Uuid, title: String) {
        let mut saver = self
            .saver
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if saver.session_id() != id {
            return;
        }
        let moved = saver.title() != Some(title.as_str());
        self.swap_saver(&mut saver, moved, |held| held.with_title(Some(title)));
    }

    /// The task-only subject the save target's naming call coins from.
    ///
    /// `None` until the session's naming arms and on sessions saved before
    /// the record existed. Read under the saver lock alone, as the title
    /// is: the naming path prefers a recorded subject over the one it
    /// derives from the conversation, so a resumed session names from the
    /// ask its opening turn carried rather than the skill body a `--skill`
    /// flag wrapped round it.
    pub(crate) fn naming_subject(&self) -> Option<String> {
        self.saver
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .naming_subject()
            .map(str::to_owned)
    }

    /// Record the task-only naming subject on the save target, if it still
    /// is that session.
    ///
    /// The naming path calls this as it arms the call — before the answer
    /// lands — so a call that fails still leaves the subject on disk for
    /// the retry a restarted session makes. The compare-and-set mirrors
    /// [`set_title_for`](Self::set_title_for): a cell that moved onto
    /// another session in the meantime is left carrying that session's own
    /// subject, never the one armed for the retired conversation.
    pub(crate) fn set_naming_subject_for(&self, id: uuid::Uuid, subject: String) {
        let mut saver = self
            .saver
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if saver.session_id() != id {
            return;
        }
        let moved = saver.naming_subject() != Some(subject.as_str());
        self.swap_saver(&mut saver, moved, |held| {
            held.with_naming_subject(Some(subject))
        });
    }

    /// Record the session's permission-mode override on the save target.
    ///
    /// A `/mode` move's remembering half: the mode the loop enforces is
    /// the session's own from the next save on. The identity, model,
    /// workdir, and title ride untouched — like a title, the override
    /// belongs to whatever session the cell currently targets — and
    /// passing `None` drops the override, which a `/clear`'s fresh
    /// identity does on purpose.
    pub(crate) fn set_permission_mode(&self, mode: Option<dch_config::PermissionMode>) {
        let mut saver = self
            .saver
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let moved = saver.permission_mode != mode;
        self.swap_saver(&mut saver, moved, |held| held.with_permission_mode(mode));
    }

    /// Record the session's configuration overlay on the save target.
    ///
    /// The value commands' remembering half: the choices the session
    /// made — every `/set` and `/preset`, and the absence a `/unset`
    /// left — ride the saver from the next save on, as the driver
    /// committed them, so a resume resolves the session's own layer
    /// again. The
    /// identity, model, workdir, and title ride untouched — like the
    /// mode, the overlay belongs to whatever session the cell currently
    /// targets — and an empty overlay drops every recorded choice, which
    /// a `/clear`'s fresh identity does on purpose.
    pub(crate) fn set_overlay(&self, overlay: dch_config::SessionOverlay) {
        let mut saver = self
            .saver
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let moved = saver.overlay != overlay;
        self.swap_saver(&mut saver, moved, |held| held.with_overlay(overlay));
    }

    /// Record the defaults file's hash on the save target.
    ///
    /// A `/setg` or `/unsetg` rewrote the defaults file and the driver
    /// adopted the result: the session's file then says the defaults it
    /// was saved against are the written file's, so a later resume
    /// compares like with like instead of calling a move this session
    /// itself made an outside change. An adoption the layers refuse
    /// hands the previous hash back, so the file never names defaults
    /// the session did not run. The identity and every recorded fact
    /// ride untouched — the hash belongs to whatever session the cell
    /// currently targets.
    pub(crate) fn set_defaults_hash(&self, defaults_hash: Option<u64>) {
        let mut saver = self
            .saver
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let moved = saver.defaults_hash != defaults_hash;
        self.swap_saver(&mut saver, moved, |held| {
            held.with_defaults_hash(defaults_hash)
        });
    }

    /// Judge this session's writes against the configuration's pair of
    /// coupled runner limits as the session now stands under it.
    ///
    /// The defaults commit's last fact for the saver
    /// ([`refresh_coupling`](Self::refresh_coupling)): the pair from the
    /// layer below the session overlay as the adopted defaults state it, so
    /// an edit the driver accepts against the new defaults is not judged
    /// against the launch's. The cell is the line's: no saver is swapped and
    /// nothing is marked moved, the pair being a rule and not a change, so
    /// every copy already made — one the writer has taken, one waiting, one
    /// owed a retry — reads the new pair at its write.
    pub(crate) fn refresh_coupling(&self, coupling: dch_config::fields::RunnerCoupling) {
        let saver = self
            .saver
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if saver.coupling() == Some(coupling) {
            return;
        }
        saver.set_coupling(coupling);
    }

    /// Move the saved recall's scrubbing to `security.redact_secrets` as
    /// the session now stands under it.
    ///
    /// Every commit path's word for the saver when the setting moved
    /// (`commit_running_config` moves the telemetry's with it): the policy
    /// is the line's own cell, moved in place through the live saver, so
    /// every copy already made — a transcript the writer has taken, one
    /// still waiting, one owed a retry — reads the new one at its write, and
    /// no saver is swapped. A line already under the setting is left alone.
    pub(crate) fn refresh_recall_redaction(&self, on: bool) {
        let saver = self
            .saver
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if saver.recalls_redacted() == on {
            return;
        }
        saver.set_redaction(on);
    }

    /// Apply a model switch's stamps and queue its metadata save under one hold of the saver lock.
    ///
    /// The switch's three steps — the overlay the session's layer takes,
    /// the model the envelope is relabelled to, and the save that carries
    /// both to the file — are one locked section: no publish pins a saver
    /// between the stamps, so none reaches the queue or the file carrying
    /// one stamp and lacking the other, and the save that closes the
    /// section restamps a transcript of the session still waiting or queues
    /// the envelope on its own. The model is the one the loop runs — the
    /// resolved spelling of the switch, not the command's — so the file
    /// names an entry the profiles list. Answers whether anything was
    /// queued, as [`persist_metadata`](Self::persist_metadata) does: a
    /// switch that lands the values already held queues nothing.
    pub(crate) fn commit_model_switch(
        &self,
        overlay: dch_config::SessionOverlay,
        model: &str,
    ) -> bool {
        let mut saver = self
            .saver
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let overlay_moved = saver.overlay != overlay;
        let model_moved = saver.model != model;
        self.swap_saver(&mut saver, overlay_moved, |held| held.with_overlay(overlay));
        self.swap_saver(&mut saver, model_moved, |held| {
            held.with_identity(held.session_id(), model.to_string())
        });
        self.pin_metadata(&mut saver)
    }

    /// Swap the save target to the saver `restamp` builds from it, noting whether the envelope moved.
    ///
    /// The one body of the five stamps — the model, the title, the mode,
    /// the overlay and the defaults hash: the caller holds the saver lock
    /// and says whether its stamp changes the envelope, the target takes
    /// the restamped saver, and the unsaved mark rises only when something
    /// actually moved. A stamp that lands the value already held queues no
    /// metadata save, so a rollback restoring what never left costs
    /// nothing.
    fn swap_saver(
        &self,
        saver: &mut std::sync::MutexGuard<'_, Arc<crate::session::SessionSaver>>,
        moved: bool,
        restamp: impl FnOnce(crate::session::SessionSaver) -> crate::session::SessionSaver,
    ) {
        let held = &**saver;
        let copy = held.with_identity(held.session_id(), held.model().to_string());
        **saver = Arc::new(restamp(copy));
        if moved {
            self.metadata_unsaved.store(true, Ordering::SeqCst);
        }
    }

    /// Keep the panel's composer history with the session it was recorded under.
    ///
    /// Done as the target leaves that session — the move's first half,
    /// ahead of the saver swap. The list in the cell is `outgoing`'s
    /// prompts — recorded under it, or seeded for
    /// it by the resume that adopted it — and is claimed for it, so a
    /// publish before the panel's own half (the resume arm's re-seed,
    /// the `/clear`'s emptying) files the target's own list in
    /// [`send`](Self::send) rather than this one under the new id.
    fn hold_history_to(&self, outgoing: uuid::Uuid) {
        if let Some(cell) = self
            .history_cell
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
        {
            cell.claim(outgoing);
        }
    }

    /// Hand the save lane the composer-history cell to read at publish.
    ///
    /// The host's wiring: one cell shared with the panel's submit path.
    /// Installable any time — the cell sits behind an arc-and-mutex, so
    /// handles cloned before the wiring read the same slot after it.
    pub(crate) fn set_history_cell(&self, history: dch_tui::ComposerHistory) {
        *self
            .history_cell
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(history);
    }
}

/// One turn-end snapshot: the conversation and its accounting.
///
/// What the hook publishes and the writer persists together, so the
/// newest file always pairs the transcript with the totals the
/// status bar showed when it was taken — the two halves of a
/// session's state that a resume restores as one.
#[derive(Clone)]
struct TranscriptSnapshot {
    /// The conversation at turn end.
    ///
    /// The display model verbatim, ordered as rendered; the writer
    /// serializes it as the file's `messages` array unchanged.
    messages: Vec<TuiMessage>,

    /// The cumulative token totals at turn end.
    ///
    /// The session's accounting — lifetime input and output plus
    /// the last turn's input — read from the shared counters at
    /// publish time, so the file never carries a total the bar did
    /// not show.
    tokens: crate::session::SessionTokens,

    /// When this snapshot's content became true.
    ///
    /// The publish moment — the hook's fire time — so the machine
    /// sibling's read-time stamp beside it compares content against
    /// content, never write order.
    saved_at: chrono::DateTime<chrono::Utc>,

    /// The destination this snapshot was published under.
    ///
    /// Pinned at publish time: a rotation that lands after the publish
    /// cannot redirect a save already in flight — the ended session's
    /// last turn lands in the ended session's file, never in the fresh
    /// one that replaced it.
    saver: Arc<crate::session::SessionSaver>,

    /// This snapshot's place in the writer's queue order.
    ///
    /// A monotonic count the queue assigns as it takes the snapshot — never
    /// the clock — so a save queued later always outranks one queued
    /// earlier, whatever the system clock did in between. In-process
    /// supersession reads this; the file's own stamp stays `saved_at`.
    revision: u64,

    /// The freshness of the envelope this publish carries, in queue counts.
    ///
    /// Its own revision at the publish, and a fresh count whenever a commit
    /// restamps the waiting transcript in place
    /// ([`push_metadata`](PendingSaves::push_metadata)): the resume reads
    /// the newest envelope by it ([`newest_for`]) while the pairing revision
    /// stands, so an envelope a newer metadata save knows nothing of is not
    /// passed over for that save's.
    envelope_revision: u64,

    /// The live record this publish's landed write settles, when an
    /// adoption restamped it under a standing flag.
    ///
    /// `None` for every publish the hook queues and every envelope the
    /// writer re-queues; [`restamp`](WaitingDisplay::restamp) alone sets it.
    settles: Option<StandingSettle>,

    /// Whether this write retries a publish the writer failed to land.
    ///
    /// `false` at the publish; set when the queue moves an owed entry back
    /// into the writer's way
    /// ([`resettle_retry`](PendingSaves::resettle_retry),
    /// [`requeue_failed_of`](PendingSaves::requeue_failed_of)). A fresh
    /// publish lands as the newest save of the session whatever the clock
    /// says; a retried one is judged against the file's rows
    /// ([`save_at_typed`](crate::session::SessionSaver::save_at_typed)), since
    /// another saver may have advanced the session while this one was owed.
    retried: bool,
}

/// The session the target just left, with the accounting a late completion falls back to.
///
/// What a rotation or a retarget files in
/// [`retired`](TranscriptHandle::retired): the saver a late completion is
/// published under and the accounting that publication carries when the
/// hook could not vouch for the shared counters, so the rows and their
/// totals stay one session's. A rotation files the ended session's final
/// usage as the shared counters stood; a retarget files its last publish's.
#[derive(Clone)]
struct Retired {
    /// The outgoing session's saver, the destination of a late completion.
    ///
    /// Taken from the saver cell at the transition's first half, under the
    /// saver lock; the writer aims the publish at that session's file
    /// whatever the cell holds by then.
    saver: Arc<crate::session::SessionSaver>,

    /// The totals a publication under this saver carries when the hook had none to vouch for.
    ///
    /// Filed beside the saver by [`retire`](TranscriptHandle::retire) and
    /// carried by every publish under it, so the rows and their accounting
    /// stay one session's.
    tokens: crate::session::SessionTokens,
}

/// One machine-history snapshot: the engine's committed conversation.
///
/// What the turn-end hook publishes at every turn boundary and the
/// submission driver re-publishes when a run resolves; the writer
/// persists it under the sibling `machine.json`. The stamp is the
/// moment the snapshot was taken for persistence, so the pair rule on
/// resume judges content age rather than write order.
pub(crate) struct MachineSnapshot {
    /// The engine's history at the snapshot's turn boundary.
    ///
    /// The event's own coherent set — full on a successful turn,
    /// committed-only on a failed one, engine truth either way —
    /// shared behind an Arc so publishing never clones the history.
    pub(crate) messages: Arc<Vec<loopctl::message::Message>>,

    /// When this snapshot was taken for persistence.
    ///
    /// Carried through to the file's `saved_at` unchanged — except by a
    /// paired publish ([`TranscriptHandle::send_pair_as`]), which moves
    /// it forward to its display half's stamp when that is later: the
    /// pair rule on resume reads an engine half older than the display
    /// file beside it as stale.
    pub(crate) saved_at: chrono::DateTime<chrono::Utc>,

    /// How many compaction passes the conversation had recorded at this publish.
    ///
    /// Counted from the display transcript's Compacted rows — the
    /// TUI transcript carries them, so the count and the rows agree;
    /// the driver's post-run republish passes zero, which loses
    /// nothing because the transcript's rows carry the exemption on
    /// this path.
    pub(crate) compactions: u32,

    /// The destination this snapshot was published under.
    ///
    /// Pinned by the publish itself: the handle's send path stamps the
    /// saver it read under its lock into the snapshot, so a later
    /// rotation or retarget cannot redirect a save already waiting.
    /// `None` only between construction and that stamp.
    pub(crate) saver: Option<Arc<crate::session::SessionSaver>>,

    /// The revision of the transcript this snapshot was published with.
    ///
    /// `Some` for a pair the turn-end hook publishes as one
    /// ([`send_pair_as`](TranscriptHandle::send_pair_as)): the writer holds
    /// the snapshot until that transcript's write lands, and writes it under
    /// the publication the transcript landed with, so the two files share one
    /// id whatever sits ahead of either in the queues. `None` for a snapshot
    /// published on its own, which pairs with the display file as it stands.
    pub(crate) paired: Option<u64>,
}

/// Count the compaction rows a conversation has recorded.
///
/// The TUI's machine snapshots source their compaction count from the
/// display transcript's own Compacted rows, so the snapshot file and
/// the transcript beside it always tell the guard the same story.
pub(crate) fn recorded_compactions(conversation: &[dch_tui::TuiMessage]) -> u32 {
    u32::try_from(
        conversation
            .iter()
            .filter(|message| matches!(message, dch_tui::TuiMessage::Compacted { .. }))
            .count(),
    )
    .unwrap_or(u32::MAX)
}

/// What one waiting display save carries: a published transcript, or the
/// saver's envelope alone.
///
/// The two ways a session's file is written. A published snapshot carries
/// the conversation and its accounting beneath the saver it pinned; a
/// metadata save carries the saver alone and no content of its own — the
/// writer restamps a transcript of the session still waiting ahead of it,
/// or writes the envelope over the file as it stands — so a setting the
/// session accepted reaches the file without a transcript publish, and
/// never beneath another session's history or totals.
#[derive(Clone)]
enum WaitingDisplay {
    /// A transcript the hook published, beneath the saver it pinned.
    ///
    /// The content and the envelope together, both as they stood at the
    /// publish: the writer persists the one under the other, unchanged.
    Published(TranscriptSnapshot),

    /// The saver's envelope alone, for the session it targets.
    ///
    /// No content of its own. The writer writes it over whatever the
    /// session's file holds once every transcript queued ahead of it has
    /// landed, so the file ends in the newest content under the newest
    /// envelope; a session whose file does not stand is left alone.
    Metadata {
        /// The envelope to write, for the session it targets.
        ///
        /// The saver as the commit stamped it — the model, the layer, the
        /// mode, the title, the recall, the defaults hash — with no content
        /// of its own; the writer hands it to
        /// [`rewrite_metadata`](crate::session::SessionSaver::rewrite_metadata)
        /// to lay over the file as it stands, and a resume reads it as the
        /// newest envelope known for the session.
        saver: Arc<crate::session::SessionSaver>,

        /// When the save was queued.
        ///
        /// The freshness a resume compares the disk record's own stamp
        /// against: a record written after this moment carries this
        /// envelope already, since a publish clones the saver as it stands,
        /// and the adoption leaves the record alone.
        queued_at: chrono::DateTime<chrono::Utc>,

        /// This save's place in the writer's queue order.
        ///
        /// The count the queue assigned the envelope, the same count a
        /// published snapshot carries ([`WaitingDisplay::revision`]).
        revision: u64,

        /// The live record this envelope's landed write settles, when an
        /// adoption restamped it under a standing flag.
        ///
        /// As a published snapshot's ([`TranscriptSnapshot::settles`]).
        settles: Option<StandingSettle>,
    },
}

/// A launch flag's standing override as the retarget holds it: the mode, and
/// the adopted layer carrying the entry it resolves to.
///
/// Passed by reference down the adoption to every entry it rebinds, so each
/// rebound copy marks the override afresh on its own record.
type Standing = (dch_config::PermissionMode, dch_config::SessionOverlay);

/// The live record a restamped entry's landed write settles, through the
/// revision its standing marks reached.
///
/// A launch flag's standing override is marked twice at a resume: on the
/// resumed saver's own record, and again — at the copy's own revisions — on
/// every entry the adoption rebinds ([`rebound`]). The rebound save writes
/// the marks and acknowledges the copy's line alone; the live record's would
/// stand until some later live save wrote them over whatever another
/// instance had saved meanwhile. So the restamp notes the live saver and
/// the revision its standing marks reached here, and the writer's settle,
/// once the copy's write lands, acknowledges the live record through it
/// ([`acknowledged_through`]): the standing marks go as written, a mark
/// made on the live record before or after stands, and the running
/// process's mode does not move. A failed write keeps the note on the owed
/// entry, for the retry's settle.
///
/// [`acknowledged_through`]: crate::session::SessionSaver::acknowledged_through
#[derive(Clone)]
struct StandingSettle {
    /// The resumed saver, whose record carries the standing marks.
    ///
    /// The saver the retarget built, before the copy was taken from the
    /// entry it rebinds; its record is its own line, and only the writer's
    /// settle writes to it from here.
    live: Arc<crate::session::SessionSaver>,

    /// The revision those marks reached on that record.
    ///
    /// The mode mark's own number
    /// ([`mode_marked_at`](crate::session::SessionSaver::mode_marked_at)):
    /// a removal the resume marked before the standing override stands
    /// below it, and a commit marked after it above.
    through: u64,
}

/// The saver a queued entry is rebound to: the resumed saver carrying the
/// queued saver's pending marks, and a standing launch flag's override
/// marked on top, on the copy's own record.
///
/// `with_pending_of` installs the queued record in the copy, so the
/// standing marks the resumed saver carried — the flag's mode and its
/// overlay entry — are not in it; they are marked again here, with the
/// copy's own revisions, so the rebound save writes them and the copy's
/// acknowledgement line stays its own.
fn rebound(
    saver: &crate::session::SessionSaver,
    queued: &crate::session::SessionSaver,
    standing: Option<&Standing>,
) -> crate::session::SessionSaver {
    let copy = saver.with_pending_of(queued);
    match standing {
        Some((mode, overlay)) => copy.with_standing_override(*mode, overlay),
        None => copy,
    }
}

impl WaitingDisplay {
    /// Whether `self` carries at least what `other` does, as a later save of
    /// its session.
    ///
    /// The kind rule the queue's supersession reads: a transcript carries
    /// rows and the envelope, so it supersedes a transcript or an envelope; an
    /// envelope carries no rows, so it supersedes an envelope alone — an owed
    /// transcript stays owed behind a newer envelope until a transcript save
    /// lands, as [`retire_superseded_debt`](PendingSaves::retire_superseded_debt)
    /// already read it. Another session's entry supersedes nothing here. The
    /// revision is not this rule's: a caller compares it beside
    /// ([`owed_is_superseded`](PendingSaves::owed_is_superseded)), since a
    /// written entry retires what was queued before it whatever its own place.
    fn supersedes(&self, other: &WaitingDisplay) -> bool {
        self.session_id() == other.session_id()
            && (matches!(self, Self::Published(_)) || matches!(other, Self::Metadata { .. }))
    }

    /// The session this save is destined for.
    ///
    /// Read off the pinned saver in both arms — the one identity the
    /// queue's newest-wins rule and the writer's aim share.
    fn session_id(&self) -> uuid::Uuid {
        match self {
            Self::Published(snapshot) => snapshot.saver.session_id(),
            Self::Metadata { saver, .. } => saver.session_id(),
        }
    }

    /// When this save was handed to the writer.
    ///
    /// A published transcript's publish moment, a metadata save's queue
    /// moment: the stamp a resume reads off the newest display save of a
    /// session to judge whether the file on disk was written after it.
    fn stamped_at(&self) -> chrono::DateTime<chrono::Utc> {
        match self {
            Self::Published(snapshot) => snapshot.saved_at,
            Self::Metadata { queued_at, .. } => *queued_at,
        }
    }

    /// This entry's place in the writer's queue order, in either arm.
    ///
    /// What in-process supersession compares
    /// ([`PendingSaves::retire_superseded_debt`]): the
    /// higher count outranks, whatever the clock did.
    fn revision(&self) -> u64 {
        match self {
            Self::Published(snapshot) => snapshot.revision,
            Self::Metadata { revision, .. } => *revision,
        }
    }

    /// The freshness of the envelope this entry carries, in queue counts.
    ///
    /// What the resume's envelope read compares ([`newest_for`]): a publish
    /// takes its own count and a fresh one each time a commit restamps it in
    /// place, so the envelope it carries is judged newer than a metadata
    /// save queued before that commit, whatever the pairing revision says;
    /// a metadata save's envelope is as fresh as its queue count.
    fn envelope_revision(&self) -> u64 {
        match self {
            Self::Published(snapshot) => snapshot.envelope_revision,
            Self::Metadata { revision, .. } => *revision,
        }
    }

    /// The saver this entry carries, in either arm.
    ///
    /// The one identity a clone and the entry it was cloned from are
    /// compared by after a write: a commit that restamped the queue's
    /// entry meanwhile swapped its saver for a new one, and the two
    /// pointers part.
    fn saver(&self) -> &Arc<crate::session::SessionSaver> {
        match self {
            Self::Published(snapshot) => &snapshot.saver,
            Self::Metadata { saver, .. } => saver,
        }
    }

    /// The live record this entry's landed write settles, in either arm.
    ///
    /// Set by a restamp under a standing flag alone
    /// ([`StandingSettle`]); the writer's settle reads it once the write
    /// lands.
    fn settles(&self) -> Option<&StandingSettle> {
        match self {
            Self::Published(snapshot) => snapshot.settles.as_ref(),
            Self::Metadata { settles, .. } => settles.as_ref(),
        }
    }

    /// Mark a published transcript as the retry of a write that failed.
    ///
    /// The queue's word when a write fails and the entry goes owed, read
    /// again when the queue moves it back into the writer's way: the write
    /// that follows is judged against the file's rows, where a fresh publish
    /// is not, and a resume reads the same mark to judge the entry as that
    /// write would go.
    fn mark_retried(&mut self) {
        if let Self::Published(snapshot) = self {
            snapshot.retried = true;
        }
    }

    /// Carry `saver` from now on, content and place unchanged.
    ///
    /// A commit's restamp of an entry already queued, and a resume's
    /// adoption of one: the entry keeps what it holds and where it stands,
    /// and only the saver it will land under changes — so a write that
    /// fails later comes back owed under the saver that is current. The
    /// entry's pending changes ride to the new saver, a settings entry's
    /// and a publish's alike
    /// ([`crate::session::SessionSaver::with_pending_of`]): a key the user
    /// set before the resume, not yet on disk, lands under the resumed
    /// saver as it would have under the one it was queued with. Under a
    /// standing flag the live record and the revision its standing marks
    /// reached are noted on the entry too
    /// ([`StandingSettle`]), for the writer's settle once this entry's
    /// write lands.
    fn restamp(&mut self, saver: &Arc<crate::session::SessionSaver>, standing: Option<&Standing>) {
        let settles = standing
            .and_then(|_| saver.mode_marked_at())
            .map(|through| StandingSettle {
                live: Arc::clone(saver),
                through,
            });
        match self {
            Self::Published(snapshot) => {
                snapshot.saver = Arc::new(rebound(saver, &snapshot.saver, standing));
                snapshot.settles = settles;
            }
            Self::Metadata {
                saver: held,
                settles: note,
                ..
            } => {
                *held = Arc::new(rebound(saver, held, standing));
                *note = settles;
            }
        }
    }
}

/// The writer's pending halves, newest-wins per session identity.
///
/// Display and machine snapshots arrive from different tasks on
/// different schedules — the hook fires from observer events while
/// the run future is still resolving, the driver's machine read
/// follows the resolution — so each half queues only its own kind.
/// Within a session the newest snapshot replaces the waiting one; a
/// rotation or retarget that swaps the identity in preserves the
/// outgoing session's snapshot beside the fresh one until both
/// persist — a stalled writer cannot lose the ended session's last
/// turn because the fresh session published behind it. A snapshot the
/// writer has taken stays visible in the in-flight half until its
/// write lands, so a resume read never falls back to the file the
/// write has not reached yet.
///
/// A display write that fails is owed, not dropped: its entry moves to
/// [`retry`](Self::retry), and nothing retries it until new work arrives
/// or a commit asks — every arrival splices the owed entries back ahead of
/// itself, and a commit with nothing new to queue puts its own session's
/// owed entries back. A failed machine write is out of this: it is logged
/// and dropped as before, since the next turn's snapshot carries the whole
/// history again.
#[derive(Default)]
struct PendingSaves {
    /// Display saves waiting to persist, newest per session.
    ///
    /// One entry per waiting session identity — a published transcript or
    /// the envelope alone: the session's own next publish or metadata save
    /// replaces it, a swap in identity appends. Bounded by the sessions a
    /// swap strands while the writer stalls.
    display: Vec<WaitingDisplay>,

    /// Machine-history snapshots waiting to persist, newest per session.
    ///
    /// The same per-session rule on the engine half; the two halves
    /// never block each other.
    machine: Vec<MachineSnapshot>,

    /// Display saves the writer has taken and is writing.
    ///
    /// Held here — not in a local — so a resume read between the take
    /// and the write still sees the newest queued state instead of
    /// falling back to the file the write has not reached yet.
    in_flight_display: Vec<WaitingDisplay>,

    /// Machine snapshots the writer has taken and is writing.
    ///
    /// The same visibility rule on the engine half.
    in_flight_machine: Vec<MachineSnapshot>,

    /// Display saves whose write failed, oldest first, waiting for a way back.
    ///
    /// The debt a failed write leaves: the entry as it was handed to the
    /// writer, content and pinned saver together, kept in the order the
    /// writes were attempted. Not the writer's to retry on its own — a
    /// storage that just refused a write would be asked again at once —
    /// so the condvar's predicate reads this as nothing owed to the
    /// thread, and the entries return through
    /// [`resettle_retry`](Self::resettle_retry) on the next arrival or
    /// [`requeue_failed_of`](Self::requeue_failed_of) on the next commit
    /// for their session. The writer's shutdown asks once for what stands
    /// here before it answers the join ([`TranscriptWorker::join`]).
    retry: Vec<WaitingDisplay>,

    /// The next place in the queue order, for the entry taken next.
    ///
    /// Counted up by one on every take and never read otherwise: the figure
    /// is only ever compared with another of its kind, so a save queued
    /// later outranks one queued earlier, whatever the clock did. Kept
    /// across a re-splice of the owed entries, which keep the places they
    /// were first given.
    next_revision: u64,

    /// The transcript writes that landed, by session and queue revision.
    ///
    /// A machine snapshot published with a transcript can reach the writer's
    /// turn after its transcript has left the queue — another session's save
    /// ahead of it, or a transcript that landed in a turn which took another
    /// machine snapshot first. The publication of the write it was taken with
    /// is what its file must name, and the file may already have moved past
    /// it by then, so the writer remembers the landing here until the
    /// snapshot has been paired to it or dropped. Bounded to the newest
    /// landings; the record of a snapshot settled is dropped with it.
    landed: Vec<(uuid::Uuid, u64, u64)>,

    /// The display publication each failed transcript attempt read, by
    /// session and revision.
    ///
    /// The reference the snapshot's fallback is judged against
    /// ([`MachineWrite::AfterFailure`]): the snapshot is written only while
    /// the display file still carries it, under the writer lock. Bounded as
    /// `landed` is.
    failed_reads: Vec<(uuid::Uuid, u64, u64)>,
}

impl PendingSaves {
    /// Where the transcript a machine snapshot was published with stands.
    ///
    /// Read by the writer before it writes the snapshot
    /// ([`write_taken`](TranscriptWorker::write_taken)): queued, the
    /// snapshot waits for that write; owed, it waits for the retry while the
    /// run is still arriving work, and gives way at the quit, when nothing
    /// will ask again.
    fn transcript_of(&self, session: uuid::Uuid, revision: u64) -> Option<TranscriptPlace> {
        let is_it = |waiting: &WaitingDisplay| {
            matches!(waiting, WaitingDisplay::Published(_))
                && waiting.session_id() == session
                && waiting.revision() == revision
        };
        if self
            .display
            .iter()
            .chain(self.in_flight_display.iter())
            .any(is_it)
        {
            Some(TranscriptPlace::Queued)
        } else if self.retry.iter().any(is_it) {
            Some(TranscriptPlace::Owed)
        } else {
            None
        }
    }

    /// Whether the writer can write `snapshot` in this pass.
    ///
    /// The one progress rule the writer's machine selection
    /// ([`machine_front`](Self::machine_front)) and its sleep
    /// ([`parked`](Self::parked)) both read. A snapshot published with a
    /// transcript waits for that transcript's write: it lands beside it in
    /// the turn the transcript is the display front, it is paired to the
    /// publication that write left — or dropped — once the transcript is
    /// gone, and it is held while the transcript still waits in the queue for
    /// the next take, or is owed to a retry the writer does not start on its
    /// own. A snapshot published on its own is always the writer's.
    fn machine_ready(&self, snapshot: &MachineSnapshot) -> bool {
        let Some(paired) = snapshot.paired else {
            return true;
        };
        let Some(session) = snapshot.saver.as_ref().map(|pinned| pinned.session_id()) else {
            return true;
        };
        match self.transcript_of(session, paired) {
            Some(TranscriptPlace::Queued) => self.in_flight_display.first().is_some_and(|front| {
                matches!(front, WaitingDisplay::Published(_))
                    && front.session_id() == session
                    && front.revision() == paired
            }),
            Some(TranscriptPlace::Owed) => false,
            None => true,
        }
    }

    /// Remember the publication a transcript landed at, for its machine snapshot.
    ///
    /// The newest kept, so a long-lived writer with no machine snapshots
    /// behind it grows nothing: the record a snapshot settles is dropped
    /// through [`forget_landed`](Self::forget_landed), and the tail bounds
    /// what no snapshot ever claimed.
    fn remember_landed(&mut self, session: uuid::Uuid, revision: u64, publication: u64) {
        self.landed.push((session, revision, publication));
        let over = self.landed.len().saturating_sub(16);
        self.landed.drain(..over);
    }

    /// Remember the display publication `session`'s transcript at `revision`
    /// read before its write failed.
    ///
    /// The fallback's reference for the snapshot taken with that transcript
    /// ([`MachineWrite::AfterFailure`]): read under the writer lock by the
    /// attempt itself, and kept until the snapshot is settled.
    fn remember_failed(&mut self, session: uuid::Uuid, revision: u64, read: u64) {
        self.failed_reads.push((session, revision, read));
        let over = self.failed_reads.len().saturating_sub(16);
        self.failed_reads.drain(..over);
    }

    /// The display publication `session`'s transcript at `revision` read
    /// before its write failed.
    ///
    /// The id a failed pair's snapshot is written under at the quit
    /// ([`MachineWrite::AfterFailure`]), when the write's own pass did not
    /// already write it; newest record first, since a transcript can fail
    /// more than once.
    fn failed_read(&self, session: uuid::Uuid, revision: u64) -> Option<u64> {
        self.failed_reads
            .iter()
            .rev()
            .find(|(recorded, recorded_revision, _)| {
                (*recorded, *recorded_revision) == (session, revision)
            })
            .map(|(_, _, read)| *read)
    }

    /// Drop the record of a failed transcript whose machine snapshot is settled.
    ///
    /// Settled once its snapshot landed or gave way: a record left behind
    /// would pair a later failure of the same revision with a stale id.
    fn forget_failed(&mut self, session: uuid::Uuid, revision: u64) {
        self.failed_reads
            .retain(|(recorded, recorded_revision, _)| {
                (*recorded, *recorded_revision) != (session, revision)
            });
    }

    /// The publication the transcript of `session` at `revision` landed at, when it did.
    fn landed_publication(&self, session: uuid::Uuid, revision: u64) -> Option<u64> {
        self.landed
            .iter()
            .rev()
            .find(|(recorded, recorded_revision, _)| {
                (*recorded, *recorded_revision) == (session, revision)
            })
            .map(|(_, _, publication)| *publication)
    }

    /// Drop the record of a landed transcript whose machine snapshot is settled.
    fn forget_landed(&mut self, session: uuid::Uuid, revision: u64) {
        self.landed.retain(|(recorded, recorded_revision, _)| {
            (*recorded, *recorded_revision) != (session, revision)
        });
    }

    /// The display entry the writer takes next, as a clone it can write.
    ///
    /// `None` when the writer holds none in flight.
    fn display_front(&self) -> Option<WaitingDisplay> {
        self.in_flight_display.first().cloned()
    }

    /// The place in the in-flight queue of the machine snapshot the writer
    /// writes next.
    ///
    /// A snapshot that can progress ([`machine_ready`](Self::machine_ready))
    /// and is the oldest held for its session: a newer snapshot of the same
    /// session waits behind it, so a blocked paired snapshot is never
    /// bypassed by that session's own later history — a folded compaction
    /// queued while the transcript was in flight must not be replaced by the
    /// older pre-fold snapshot when the blocked one finally lands. Snapshots
    /// of other sessions are independent and never wait on it.
    ///
    /// `None` when nothing held can progress — the writer then yields, so the
    /// take or the quit's owed retry runs, and [`parked`](Self::parked)
    /// sleeps on the same answer.
    fn machine_next(&self) -> Option<usize> {
        let mut held_sessions: Vec<uuid::Uuid> = Vec::new();
        for (at, snapshot) in self.in_flight_machine.iter().enumerate() {
            let session = snapshot.saver.as_ref().map(|pinned| pinned.session_id());
            if session.is_some_and(|session| held_sessions.contains(&session)) {
                continue;
            }
            if self.machine_ready(snapshot) {
                return Some(at);
            }
            if let Some(session) = session {
                held_sessions.push(session);
            }
        }
        None
    }

    /// The machine snapshot the writer takes next, its parts read off the
    /// queue's entry: the history shared, the stamp, the compaction count,
    /// the pinned saver, the transcript it was published with, and its place
    /// in the in-flight queue ([`machine_next`](Self::machine_next)).
    fn machine_front(&self) -> Option<TakenMachine> {
        let at = self.machine_next()?;
        let snapshot = self.in_flight_machine.get(at)?;
        Some((
            Arc::clone(&snapshot.messages),
            snapshot.saved_at,
            snapshot.compactions,
            snapshot.saver.clone(),
            snapshot.paired,
            at,
        ))
    }

    /// The next place in the queue order.
    ///
    /// Counted up by one on every take; the places are only ever compared
    /// with each other ([`next_revision`](Self::next_revision)).
    fn next_revision(&mut self) -> u64 {
        self.next_revision = self.next_revision.wrapping_add(1);
        self.next_revision
    }

    /// The first count an entry published from now on could carry.
    ///
    /// The resume's watermark over the queue
    /// ([`QueuedForResume::read_through`]): an entry numbered from it was
    /// published after the resume read the queue, and whatever the resume
    /// does with the session's older entries, that one is reported.
    fn read_through(&self) -> u64 {
        self.next_revision.wrapping_add(1)
    }

    /// Whether the writer has nothing it can write now.
    ///
    /// [`is_empty`](Self::is_empty), or only machine snapshots it cannot
    /// write in this pass — each paired with a transcript still waiting in
    /// the queue for the next take, or owed to a retry the writer does not
    /// start on its own. Read with the same rule the inner loop's machine
    /// selection reads ([`machine_ready`](Self::machine_ready)), so the loop
    /// and the sleep can never disagree: a snapshot the loop would defer
    /// forever is one the take or the quit's owed retry has to move, and the
    /// writer waits for that instead of polling.
    ///
    /// The quit is not a wait: it parks here too, asks once more for every
    /// owed transcript while the snapshot is still held, and the two land
    /// together or the snapshot is dropped with the failure.
    fn parked(&self) -> bool {
        self.is_empty()
            || (self.display.is_empty()
                && self.machine.is_empty()
                && self.in_flight_display.is_empty()
                && self.machine_next().is_none())
    }

    /// Whether neither half is waiting.
    ///
    /// The writer's condvar predicate: sleep only when there is
    /// nothing of either kind to persist. A failed save owed in
    /// [`retry`](Self::retry) does not count — it is not the writer's to
    /// retry on its own, and the thread sleeps until an arrival or a
    /// commit puts it back in the queue, or the quit asks for it once.
    fn is_empty(&self) -> bool {
        self.display.is_empty()
            && self.machine.is_empty()
            && self.in_flight_display.is_empty()
            && self.in_flight_machine.is_empty()
    }

    /// Queue one display snapshot, newest-wins within its session.
    ///
    /// The session the snapshot is pinned to decides which waiting
    /// entry it replaces — its own next publish, so a stalled writer
    /// persists only the newest transcript of a session — while an
    /// entry pinned to another identity stays queued beside it, so a
    /// rotation or retarget cannot silently drop the outgoing
    /// session's last turn. A metadata save waiting for the session goes
    /// with what it replaces: the publish pinned the saver as it stood,
    /// the envelope included. What the replaced entries carried beyond it
    /// — a rebound copy's adopted setting, on a record of its own — is
    /// carried into the snapshot's saver first
    /// ([`carry_pending_of`](crate::session::SessionSaver::carry_pending_of)),
    /// the publish's own rows and marks standing over it, and so is whatever
    /// an entry the writer holds in flight for the session carries: read,
    /// never touched, so its later failure costs nothing. The carried marks
    /// keep their provenance — a write of the copy that lands takes them out
    /// of the snapshot's saver as landed, and one that fails leaves them for
    /// the publish to write. The answer is the place the snapshot took in the
    /// queue order, for the machine snapshot published with it to be paired
    /// by.
    fn push_display(&mut self, mut snapshot: TranscriptSnapshot) -> u64 {
        self.resettle_retry();
        snapshot.revision = self.next_revision();
        snapshot.envelope_revision = snapshot.revision;
        let revision = snapshot.revision;
        let id = snapshot.saver.session_id();
        let carried: Vec<_> = self
            .display
            .iter()
            .chain(self.in_flight_display.iter())
            .filter(|waiting| waiting.session_id() == id)
            .map(|waiting| Arc::clone(waiting.saver()))
            .collect();
        for carried in &carried {
            snapshot.saver.carry_pending_of(carried);
        }
        self.display.retain(|waiting| waiting.session_id() != id);
        self.display.push(WaitingDisplay::Published(snapshot));
        revision
    }

    /// Queue one metadata save, or restamp the transcript waiting for its session.
    ///
    /// A transcript of the session still waiting already holds the newest
    /// content, so it takes the new envelope in place, keeping its place in
    /// the queue, and the session's waiting metadata saves yield to it: the
    /// transcript carries their envelope. One the writer is writing is left
    /// alone: its saver may be a restamped copy the adoption built, and
    /// replacing it with the live record would drop the queued marks the
    /// copy carries — and the worker's settle, finding the copy restamped,
    /// would transfer the landed revision into a record that never shared
    /// the write's line. The envelope queues on its own instead, behind
    /// that in-flight transcript, which lands first, replacing a metadata
    /// save waiting for the same session and never a transcript. What the
    /// replaced entries carried — a rebound copy's queued key, an envelope's
    /// own marks — is carried into the saver first
    /// ([`carry_pending_of`](crate::session::SessionSaver::carry_pending_of)):
    /// a transcript waiting for the session takes the new envelope in place
    /// under the same carry, and an entry the writer holds in flight for the
    /// session is read for its marks too, never touched, with the provenance
    /// that lets a landed write of it take them back out. The waiting entries
    /// are read before the in-flight ones, so a newer queued setting claims
    /// its key and an older in-flight mark fills only what it leaves. The
    /// owed entries of every session return to the queue first, so a failed
    /// transcript of this one is restamped rather than written later under
    /// the envelope it failed with.
    fn push_metadata(
        &mut self,
        saver: Arc<crate::session::SessionSaver>,
        settles: Option<StandingSettle>,
    ) {
        self.resettle_retry();
        let id = saver.session_id();
        let overwritten = self.display.iter().position(|waiting| {
            waiting.session_id() == id && matches!(waiting, WaitingDisplay::Published(_))
        });
        let replaced: Vec<_> = self
            .display
            .iter()
            .enumerate()
            .filter(|(at, waiting)| {
                waiting.session_id() == id
                    && (Some(*at) == overwritten
                        || matches!(waiting, WaitingDisplay::Metadata { .. }))
            })
            .map(|(_, waiting)| std::sync::Arc::clone(waiting.saver()))
            .collect();
        for replaced in &replaced {
            saver.carry_pending_of(replaced);
        }
        let in_flight: Vec<_> = self
            .in_flight_display
            .iter()
            .filter(|waiting| waiting.session_id() == id)
            .map(|waiting| Arc::clone(waiting.saver()))
            .collect();
        for in_flight in &in_flight {
            saver.carry_pending_of(in_flight);
        }
        self.display.retain(|waiting| {
            waiting.session_id() != id || matches!(waiting, WaitingDisplay::Published(_))
        });
        let restamped_as = overwritten.map(|_| self.next_revision());
        let waiting = self
            .display
            .iter_mut()
            .find(|waiting| waiting.session_id() == id);
        if let Some(WaitingDisplay::Published(snapshot)) = waiting {
            snapshot.envelope_revision = restamped_as.unwrap_or(snapshot.envelope_revision);
            snapshot.saver = saver;
            return;
        }
        let revision = self.next_revision();
        self.display.push(WaitingDisplay::Metadata {
            settles,
            saver,
            queued_at: chrono::Utc::now(),
            revision,
        });
    }

    /// Put the owed entries back in the queue, ahead of what waits, oldest first.
    ///
    /// Every arrival runs this before it queues itself, so a failed write is
    /// retried by the next work rather than by a loop. An owed entry whose
    /// session already has a waiting entry is dropped: the waiting one is
    /// newer and was pinned from a saver at least as stamped, so an older
    /// failure never supersedes a newer save. Two owed entries of one
    /// session keep the newer alone, for the same reason.
    fn resettle_retry(&mut self) {
        if self.retry.is_empty() {
            return;
        }
        let owed = std::mem::take(&mut self.retry);
        let mut front = Vec::new();
        for (index, entry) in owed.iter().enumerate() {
            if !self.owed_is_superseded(&owed, index) {
                let mut again = entry.clone();
                again.mark_retried();
                front.push(again);
            }
        }
        front.extend(std::mem::take(&mut self.display));
        self.display = front;
    }

    /// Whether the owed entry at `index` gives way to a newer save of its session.
    ///
    /// The one supersession rule both ways back read, so an arrival and a
    /// commit cannot part on it: an entry the session has waiting or in
    /// flight is newer than anything owed — it was pinned from a saver at
    /// least as stamped, and a publish after a stamp clones the stamped
    /// saver — and among the owed entries themselves only a session's
    /// newest survives. Newer is judged by kind and by revision, never by
    /// place ([`supersedes`](WaitingDisplay::supersedes)): a transcript gives
    /// way only to a transcript, since only a transcript carries its rows,
    /// while an envelope gives way to either; and only to one queued after
    /// it, since the pool's order is the order writes failed in — an older
    /// transcript that failed after a newer envelope sits behind it in the
    /// vector, and supersedes nothing. Superseded entries are dropped, never
    /// written: an older failure must not stand beside or behind a newer
    /// save, where a later metadata save's newest-wins rule would take the
    /// newer entry with it. Read against the pool and the queue as they
    /// stand when the caller walks them, before any entry is put back.
    fn owed_is_superseded(&self, owed: &[WaitingDisplay], index: usize) -> bool {
        owed.get(index).is_some_and(|entry| {
            owed.iter()
                .skip(index.saturating_add(1))
                .any(|later| later.supersedes(entry) && later.revision() > entry.revision())
                || self
                    .display
                    .iter()
                    .chain(self.in_flight_display.iter())
                    .any(|waiting| {
                        waiting.supersedes(entry) && waiting.revision() > entry.revision()
                    })
        })
    }

    /// Settle the in-flight display write of `attempted`, the clone the writer wrote.
    ///
    /// The writer writes a clone and the queue moves on while it does: a
    /// commit that lands meanwhile restamps the queue's entry in place, and
    /// the clone never sees it. The entry as it now stands is what settles.
    /// On a failed write it is what goes back owed — the restamped one, not
    /// the stale clone. On a successful one the file carries the clone's
    /// saver, so an entry whose saver was swapped meanwhile is queued again
    /// as the envelope alone, behind whatever waits — unless a save of the
    /// session newer than this one already stands in the queue, pinned from
    /// a saver at least as stamped, which carries that envelope and would
    /// only be set back by it; one that did not move is simply done. The
    /// restamped saver is settled first through the revision the landed
    /// write acknowledged
    /// ([`crate::session::SessionSaver::acknowledged_through`]): a copy
    /// holding the marks the write carried finds them landed and keeps only
    /// its own later ones, and a copy with nothing left marked is not
    /// queued again at all, the note of a live record riding the envelope
    /// it is queued as. An entry the adoption restamped under a standing
    /// flag settles the live record's standing marks when the worker's write
    /// is that entry's — it carried them — and only those two marks
    /// ([`settle_standing`](crate::session::SessionSaver::settle_standing)):
    /// a removal the resume marked below them stands for the live entry
    /// carrying it, a later live save writes only what moved after, the mode
    /// another instance saved meanwhile stands, and the running process's
    /// mode does not move. A write the worker started before the restamp
    /// settles nothing of the live record: it carried none of the resume's
    /// marks, and the note stays on the copy for the envelope's own settle. A
    /// transcript that landed retires the older transcripts the writer still
    /// owes its session ([`retire_superseded_debt`](Self::retire_superseded_debt)).
    /// Nothing else is dropped on either path.
    fn settle_display_write(&mut self, attempted: &WaitingDisplay, succeeded: bool) {
        let Some(mut current) = self.in_flight_display.first().cloned() else {
            return;
        };
        self.in_flight_display.remove(0);
        let restamped = !Arc::ptr_eq(current.saver(), attempted.saver());
        if !succeeded {
            current.mark_retried();
            self.retry.push(current);
            return;
        }
        self.retire_superseded_debt(&current);
        if !restamped {
            if let Some(settle) = current.settles() {
                settle.live.settle_standing(settle.through);
            }
            return;
        }
        if current.saver().detached_from(attempted.saver()) {
            current
                .saver()
                .acknowledged_through(attempted.saver().acknowledged_revision());
        }
        if !self.newer_save_stands_for(&current) && current.saver().has_pending() {
            let saver = Arc::clone(current.saver());
            let settles = current.settles().cloned();
            self.push_metadata(saver, settles);
        }
    }

    /// Settle the in-flight display write the file gave way to.
    ///
    /// Another saver wrote the session under the write, or the file already
    /// held a transcript newer than the one it carried
    /// ([`save_at_typed`](crate::session::SessionSaver::save_at_typed)): the
    /// entry is neither written nor owed — a retry would put older turns
    /// back over the file, and a later publish of the session carries the
    /// conversation. The envelope it carried is not lost with it: a saver
    /// whose record still holds marks queues them as the envelope alone,
    /// reconciled over the file as it stands
    /// ([`rewrite_metadata`](crate::session::SessionSaver::rewrite_metadata)),
    /// unless a newer save of the session already stands in a queue half to
    /// carry them. The older entries the session owes are left to their own
    /// writes, which the file judges the same way.
    fn settle_display_given_way(&mut self) {
        let Some(current) = self.in_flight_display.first().cloned() else {
            return;
        };
        self.in_flight_display.remove(0);
        if current.saver().has_pending() && !self.newer_save_stands_for(&current) {
            let saver = Arc::clone(current.saver());
            let settles = current.settles().cloned();
            self.push_metadata(saver, settles);
        }
    }

    /// Retire the owed entries of the written session that `written` supersedes.
    ///
    /// A transcript that reached disk retires everything older the writer
    /// still owes its session, content and envelopes alike: the file now
    /// holds turns past them under the newest envelope, and a later retry —
    /// the next arrival's resettle, a commit's requeue — would write the
    /// older turns or the older settings back over it. An envelope written
    /// alone retires only the older envelopes — a replayed one would restore
    /// the previous settings on disk — and leaves a failed transcript owed:
    /// the file's content is still what stood before it, and its turns
    /// remain newer than the file's.
    fn retire_superseded_debt(&mut self, written: &WaitingDisplay) {
        self.retry
            .retain(|owed| !written.supersedes(owed) || owed.revision() > written.revision());
    }

    /// Whether a save of `written`'s session stamped after it already stands in a queue half.
    ///
    /// What a completion's envelope is judged against: a transcript published
    /// later, or an envelope queued later, was pinned from the saver as it
    /// stood after the stamps the completion carries, so it already carries
    /// them and the completion's push would only replace a newer saver with
    /// an older one.
    fn newer_save_stands_for(&self, written: &WaitingDisplay) -> bool {
        self.display
            .iter()
            .chain(self.in_flight_display.iter())
            .chain(self.retry.iter())
            .any(|waiting| {
                waiting.session_id() == written.session_id()
                    && waiting.revision() > written.revision()
            })
    }

    /// Settle what the writer holds for `session` against the saver a resume adopted it under.
    ///
    /// The retarget's settlement, by the stamp of the record the adoption
    /// kept — `adopted_at`, the queued record's own when the queue was the
    /// record adopted, the file's when the file was. The entry carrying
    /// that exact stamp, in whichever half it stands, is the record the
    /// resume read into the adopted saver, and it is reborn as the
    /// adoption's own save: an owed transcript is queued again under the
    /// adopted saver, an owed envelope as a metadata save, and a waiting or
    /// in-flight entry restamped where it stands, so the resumed session's
    /// file carries what it resumed with even if the run publishes nothing
    /// before it quits. Everything older the session owed is spent: the
    /// record adopted supersedes it. Everything newer is left exactly as it
    /// stands — a publish that arrived after the resume read keeps its own
    /// saver and recall, and an owed failure newer than the record stays
    /// owed. When no entry carries the stamp — the file was the record, or
    /// the record has left the queue — only the older owed entries are
    /// spent, and nothing is restamped; an older entry left standing would
    /// write an old transcript back over the file the resumed run publishes
    /// into. One older entry is never spent: the transcript the resume took
    /// its rows from ([`newest_published`]) — the resumed display shows those
    /// rows and nothing else would land them. Moved back ahead of the adoption
    /// by the retarget's own pin, it is restamped where it stands, under the
    /// adopted saver, so its write carries the rows and the adopted envelope
    /// together and depends on no newer entry to land — a detached record
    /// holds no mark of the commit. Returns whether an entry was restamped:
    /// the retarget's standing pin queues the live saver only when none was,
    /// for a restamped entry's own record carries the standing marks beside
    /// the queued ones, and its save writes both.
    fn adopt_queued_of(
        &mut self,
        session: uuid::Uuid,
        saver: &Arc<crate::session::SessionSaver>,
        adopted_at: chrono::DateTime<chrono::Utc>,
        standing: Option<&Standing>,
        superseded: bool,
        read_through: u64,
    ) -> (bool, Vec<LatePublish>) {
        let is_adopted = |waiting: &WaitingDisplay| {
            waiting.session_id() == session && waiting.stamped_at() == adopted_at
        };
        let adopted_revision = self
            .display
            .iter()
            .chain(self.in_flight_display.iter())
            .chain(self.retry.iter())
            .find(|waiting| is_adopted(waiting))
            .map(WaitingDisplay::revision);
        let newer = |waiting: &WaitingDisplay| match adopted_revision {
            Some(revision) => waiting.revision() > revision,
            None => waiting.stamped_at() > adopted_at,
        };
        let adopted_rows = display_halves(self)
            .filter(|waiting| waiting.session_id() == session && !newer(waiting))
            .find_map(|waiting| published_for(session, waiting))
            .map(|snapshot| snapshot.revision);
        let newer_waits = self
            .display
            .iter()
            .chain(self.in_flight_display.iter())
            .any(|waiting| waiting.session_id() == session && newer(waiting));
        let mut restamped = self
            .display
            .iter_mut()
            .chain(self.in_flight_display.iter_mut())
            .find(|waiting| is_adopted(waiting))
            .map(|waiting| waiting.restamp(saver, standing));
        if superseded {
            if restamped.is_none()
                && let Some(at) = self.retry.iter().position(is_adopted)
                && matches!(self.retry.get(at), Some(WaitingDisplay::Metadata { .. }))
            {
                let mut adopted = self.retry.remove(at);
                adopted.restamp(saver, standing);
                if let WaitingDisplay::Metadata { queued_at, .. } = &mut adopted {
                    *queued_at = adopted_at;
                }
                self.display.push(adopted);
                restamped = Some(());
            }
            let set_aside = self.retire_superseded_rows_of(session, saver, read_through);
            return (restamped.is_some(), set_aside);
        }
        if restamped.is_none()
            && let Some(at) = self.retry.iter().position(is_adopted)
        {
            let mut adopted = self.retry.remove(at);
            adopted.mark_retried();
            if !newer_waits {
                adopted.restamp(saver, standing);
                if let WaitingDisplay::Metadata { queued_at, .. } = &mut adopted {
                    *queued_at = adopted_at;
                }
                self.display.push(adopted);
                restamped = Some(());
            }
        }
        if let Some(rows) = adopted_rows
            && let Some(rows) = self
                .display
                .iter_mut()
                .find(|entry| entry.session_id() == session && entry.revision() == rows)
        {
            rows.restamp(saver, standing);
        }
        self.retry
            .retain(|entry| entry.session_id() != session || newer(entry));
        (restamped.is_some(), Vec::new())
    }

    /// Retire the session's transcript entries that a superseding record leaves behind.
    ///
    /// The resume kept a disk record the queue's transcript does not extend:
    /// the file already carries its rows, or another lineage's record stands.
    /// A waiting or owed transcript is dropped — its write would land over
    /// the record the resume selected — and one the writer holds in flight is
    /// marked as a retry, so its write is judged against the file's rows and
    /// gives way. Every mark a set-aside entry's saver still carries — a
    /// commit that restamped it, an envelope riding on it — is carried into
    /// the adopted saver first
    /// ([`carry_pending_of`](crate::session::SessionSaver::carry_pending_of)),
    /// the waiting and owed ones before the in-flight ones as
    /// [`push_metadata`](Self::push_metadata) reads them, so a newer
    /// waiting mark claims its key before an older in-flight one can. A
    /// metadata save of the adopted saver is queued for what was carried,
    /// since the retarget pins nothing for a resume without refused settings
    /// or a standing override and an idle exit would otherwise take the
    /// marks with it; the transcript rows stay excluded. Answers the
    /// publishes numbered from `read_through`
    /// ([`LatePublish`]): published after the resume read the queue, set
    /// aside with the rest because their lineage predates the kept record,
    /// and the caller's to report. A metadata save is left to the adoption's
    /// own restamp: it carries the envelope and no rows.
    fn retire_superseded_rows_of(
        &mut self,
        session: uuid::Uuid,
        saver: &Arc<crate::session::SessionSaver>,
        read_through: u64,
    ) -> Vec<LatePublish> {
        let mut set_aside = Vec::new();
        for waiting in self
            .display
            .iter()
            .chain(self.retry.iter())
            .filter(|waiting| waiting.session_id() == session)
        {
            saver.carry_pending_of(waiting.saver());
            if let WaitingDisplay::Published(snapshot) = waiting
                && snapshot.revision >= read_through
            {
                set_aside.push(LatePublish::of(snapshot));
            }
        }
        for waiting in self
            .in_flight_display
            .iter_mut()
            .filter(|waiting| waiting.session_id() == session)
        {
            saver.carry_pending_of(waiting.saver());
            waiting.mark_retried();
            if let WaitingDisplay::Published(snapshot) = &*waiting
                && snapshot.revision >= read_through
            {
                set_aside.push(LatePublish::of(snapshot));
            }
        }
        let retired = self.display.iter().chain(self.retry.iter()).any(|waiting| {
            waiting.session_id() == session && matches!(waiting, WaitingDisplay::Published(_))
        }) || self
            .in_flight_display
            .iter()
            .any(|waiting| waiting.session_id() == session);
        self.display.retain(|waiting| {
            waiting.session_id() != session || matches!(waiting, WaitingDisplay::Metadata { .. })
        });
        self.retry.retain(|waiting| {
            waiting.session_id() != session || matches!(waiting, WaitingDisplay::Metadata { .. })
        });
        if retired {
            self.push_metadata(Arc::clone(saver), None);
        }
        set_aside
    }

    /// Move the owed entries of `session` back to the front of the queue, the newer ones alone.
    ///
    /// The commit's way back for a failed save, run when the mark is down
    /// and there is nothing new to queue: the entries the writer failed to
    /// land for this session return oldest first, ahead of what waits —
    /// except those a newer save of the session supersedes
    /// ([`owed_is_superseded`](Self::owed_is_superseded)): one whose session
    /// has an entry waiting or in flight is dropped, as on an arrival, since
    /// that entry was pinned from a saver at least as stamped and already
    /// carries what the failed save was to land. Answers whether anything
    /// moved, so a commit that found neither a moved envelope nor an owed
    /// save still standing is the no-op it was.
    fn requeue_failed_of(&mut self, session: uuid::Uuid) -> bool {
        let (owed, kept): (Vec<WaitingDisplay>, Vec<WaitingDisplay>) =
            std::mem::take(&mut self.retry)
                .into_iter()
                .partition(|entry| entry.session_id() == session);
        self.retry = kept;
        let mut front = Vec::new();
        for (index, entry) in owed.iter().enumerate() {
            if !self.owed_is_superseded(&owed, index) {
                let mut again = entry.clone();
                again.mark_retried();
                front.push(again);
            }
        }
        let moved = !front.is_empty();
        if moved {
            front.extend(std::mem::take(&mut self.display));
            self.display = front;
        }
        moved
    }

    /// Queue one machine snapshot, newest-wins within its session.
    ///
    /// The same per-identity rule as the display half, judged by the
    /// pin the publish stamped. A snapshot that carries no pin is
    /// dropped here: the writer could not aim it at any file, and no
    /// send path produces one — the stamp happens before the queue is
    /// reached.
    fn push_machine(&mut self, snapshot: MachineSnapshot) {
        self.resettle_retry();
        let Some(saver) = snapshot.saver.as_ref() else {
            return;
        };
        let id = saver.session_id();
        self.machine
            .retain(|waiting| waiting.saver.as_ref().map(|pinned| pinned.session_id()) != Some(id));
        self.machine.push(snapshot);
    }
}

/// Whether a machine write's error is the pairing's refusal, not a failure.
///
/// [`MachinePairing::AfterFailure`](crate::session::MachinePairing::AfterFailure)
/// answers `Superseded` when the display moved past the id the attempt read:
/// the snapshot gave way to a newer pair, and is settled, not owed.
fn is_refused(err: &(dyn std::error::Error + 'static)) -> bool {
    matches!(
        err.downcast_ref::<crate::session::SessionError>(),
        Some(crate::session::SessionError::Superseded(_))
    )
}

/// The display publication `session`'s failed transcript at `paired` read,
/// as the queue remembers it.
///
/// Read under the queue's lock, where the writer reads nothing else: the
/// decision in [`write_taken`](TranscriptWorker::write_taken) otherwise runs
/// without one.
fn guard_failed_read(
    pending: &Arc<std::sync::Mutex<PendingSaves>>,
    session: Option<uuid::Uuid>,
    paired: u64,
) -> Option<u64> {
    pending
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .failed_read(session?, paired)
}

/// The published transcript a waiting display save carries, for `id` alone.
///
/// The resume read's filter over the waiting and the in-flight halves: a
/// published snapshot of the session answers, a metadata save names no
/// content and answers `None`, and a save of another session is passed over.
fn published_for(id: uuid::Uuid, waiting: &WaitingDisplay) -> Option<&TranscriptSnapshot> {
    match waiting {
        WaitingDisplay::Published(snapshot) if snapshot.saver.session_id() == id => Some(snapshot),
        _ => None,
    }
}

/// The three display halves of the queue, newest first.
///
/// The order every resume read walks them in: what waits was handed over
/// after what the writer holds in flight, which was handed over before
/// anything it failed to land — so the first published match is the newest
/// transcript of a session whichever half it stands in, and an owed failure is
/// read rather than skipped, since the process still holds it as the
/// session's debt. The envelope is chosen from the same walk by revision
/// ([`newest_for`]), by envelope freshness rather than pairing revision,
/// since a transcript moved back ahead of a newer envelope breaks the order
/// for envelopes.
fn display_halves(pending: &PendingSaves) -> impl Iterator<Item = &WaitingDisplay> {
    pending
        .display
        .iter()
        .rev()
        .chain(pending.in_flight_display.iter().rev())
        .chain(pending.retry.iter().rev())
}

/// The newest display save of `id`, whichever half it stands in.
///
/// The resume read's answer for the session's envelope: a published
/// snapshot's saver or a metadata save's, so a setting the session accepted
/// reaches the resume although the writer has not landed it, and a save the
/// writer failed and still owes is read rather than passed over for an older
/// file. Newest by envelope freshness
/// ([`envelope_revision`](WaitingDisplay::envelope_revision)), the maximum
/// across the three pools — never by queue location, since the pools do not
/// order saves by hand-over: a transcript spliced back ahead of a newer
/// envelope waiting in flight would otherwise shadow the envelope, and the
/// resume would adopt a setting the session has already moved past. Nor by
/// the pairing revision alone: a commit that restamps a waiting transcript
/// in place moves its envelope past a metadata save queued before it
/// without touching the revision its snapshot is paired by.
fn newest_for(pending: &PendingSaves, id: uuid::Uuid) -> Option<&WaitingDisplay> {
    display_halves(pending)
        .filter(|waiting| waiting.session_id() == id)
        .max_by_key(|waiting| waiting.envelope_revision())
}

/// The newest published transcript of `id`, whichever half it stands in.
///
/// The content half of the resume read, and the reason it is asked apart
/// from the envelope: a metadata save carries an envelope and no content, so
/// the resume overlays the envelope on the disk transcript when the newest
/// save names none, and takes the queued transcript only when a published
/// snapshot of the session waits.
fn newest_published(pending: &PendingSaves, id: uuid::Uuid) -> Option<&TranscriptSnapshot> {
    display_halves(pending).find_map(|waiting| published_for(id, waiting))
}

/// The newest queued state of one session, read for a live resume.
///
/// A resume that is about to adopt an identity reads this before it
/// trusts the file on disk: the envelope is newer than the file's whenever
/// a commit queued a save the writer has not landed, and a transcript still
/// waiting on the writer is newer than the file it will become. The whole
/// of it is folded over the file only when it is at least as new as the
/// file: a record the writer wrote after the newest queued save was handed
/// over already carries that save's envelope, since a publish clones the
/// saver as it stands, and its recall is the fresher.
pub(crate) struct QueuedForResume {
    /// The newest queued entry's saver, carried for the live resume.
    ///
    /// The one whose pending marks the resume reconciles over the envelope
    /// it decided from ([`settings_over`](crate::session::SessionSaver::settings_over)),
    /// rather than over a read of its own: the fields below are this saver's
    /// settings as the file stood when the queue was read, for the callers
    /// that read the queue alone.
    pub(crate) saver: Arc<crate::session::SessionSaver>,

    /// The first revision count an entry published after this read could carry.
    ///
    /// The watermark the retarget judges lateness by
    /// ([`retire_superseded_rows_of`](PendingSaves::retire_superseded_rows_of)):
    /// a completion that published between this read and the adoption is
    /// set aside with the session's superseded rows, since preserving it
    /// would let its older lineage overwrite the record the resume kept,
    /// but is reported rather than silently dropped.
    pub(crate) read_through: u64,

    /// The published transcript of the newest waiting publish, when one stands.
    ///
    /// `None` once the writer has drained every transcript of the session:
    /// the file's content is then the freshest there is, and the resume
    /// keeps it under the envelope read here.
    pub(crate) transcript: Option<QueuedTranscript>,

    /// When the newest display save of the session was handed to the writer.
    ///
    /// A published transcript's publish moment, a metadata save's queue
    /// moment — the stamp the adoption compares the disk record's own
    /// against, and stands down when the record is the newer.
    pub(crate) saved_at: chrono::DateTime<chrono::Utc>,

    /// The model the queued state was saved under.
    ///
    /// Read from the newest saver of the session: a relabel that landed
    /// after the last save reached the disk is newer than the file's own
    /// record, and the adoption trusts the newer one.
    pub(crate) model: String,
    /// The session's own layer as the queued state carried it.
    ///
    /// Read from the newest saver: the `/set` choices the session held
    /// when the save was queued are newer than the file's stored layer
    /// whenever the writer stalled, and a resume that adopts them
    /// continues under the values the session actually ran.
    pub(crate) overlay: dch_config::SessionOverlay,
    /// The composer recall the queued state carried.
    ///
    /// The session's own prompts as the newest saver held them — newer
    /// than the file's whenever the writer stalled, for the same
    /// reason the layer is.
    pub(crate) history: Vec<String>,

    /// The defaults hash the queued state carried.
    ///
    /// A `/setg` that landed after the file's last write made the
    /// running session newer than the file; the adoption takes the
    /// hash with the rest, so the resumed session's next save says
    /// what it was saved against.
    pub(crate) defaults_hash: Option<u64>,

    /// The permission-mode override the queued state carried.
    ///
    /// `None` leaves the file's own record standing; a recorded mode
    /// is what the conversation actually ran under when the save was
    /// queued.
    pub(crate) permission_mode: Option<dch_config::PermissionMode>,

    /// The session's recorded name in the newest saver.
    ///
    /// Read from the newest saver: a naming answer that landed between
    /// the disk write and the save is newer than the file's own
    /// record, and the adoption carries it instead of leaving the
    /// resumed session untitled.
    pub(crate) title: Option<String>,
}

/// The published content a resume reads from the queue: the transcript and its accounting.
///
/// What one publish handed the writer, newer than the file until its write
/// lands. The machine half rides with the display it was published beside,
/// judged fresh against it; the stamp is the boundary the disk machine is
/// re-judged against once this transcript becomes the adopted truth.
pub(crate) struct QueuedTranscript {
    /// The display transcript at the newest waiting publish.
    ///
    /// Verbatim as the hook published it, ordered as rendered — the
    /// state the resumed display re-seeds from instead of the older
    /// contents a stalled writer has not written to the file yet.
    pub(crate) messages: Vec<TuiMessage>,

    /// The token totals that publish paired with the transcript.
    ///
    /// The session's accounting at publish time — lifetime input and
    /// output plus the last turn's input — so the resumed display
    /// continues the figures the conversation actually carried rather
    /// than restarting from the older file's.
    pub(crate) tokens: crate::session::SessionTokens,

    /// The engine's committed history at the newest waiting publish, when one waits.
    ///
    /// The history rides with the compaction count its snapshot
    /// recorded, so the resumed runner continues process-identically
    /// and the staleness guard reads the same story the snapshot
    /// tells.
    pub(crate) machine: Option<(std::sync::Arc<Vec<loopctl::message::Message>>, u32)>,

    /// The publish moment of the transcript.
    ///
    /// The freshness boundary the disk machine snapshot is re-judged
    /// against once this transcript becomes the adopted truth.
    pub(crate) saved_at: chrono::DateTime<chrono::Utc>,

    /// Whether the publish is the retry of a failed write.
    ///
    /// Read by the resume's provenance judgment
    /// ([`disk_supersedes_queued`](crate::resume::disk_supersedes_queued))
    /// for a transcript whose rows neither extend the disk record's nor
    /// are extended by them: a retry's write gives way to such a file and
    /// the disk supersedes it, while a first publish lands over it.
    pub(crate) retried: bool,
}

/// A transcript published after the resume read the queue, set aside by it.
///
/// The one thing a superseded retirement does in silence's stead
/// ([`PendingSaves::retire_superseded_rows_of`]): the publish's lineage
/// predates the disk record the resume kept, so its write is not let
/// through, but a reply that completed during the resume is the operator's
/// to know about. Named by the prompt it answered and sized by its rows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct LatePublish {
    /// The text of the publish's last user row, when it holds one.
    ///
    /// The prompt the reply answered, as the display showed it: what the
    /// notice names so the operator knows which turn to ask for again.
    /// `None` for a publish with no user row, named by its size instead.
    pub(crate) prompt: Option<String>,

    /// How many rows the publish carried.
    ///
    /// The size of what was set aside, for a publish named by nothing else.
    pub(crate) rows: usize,
}

impl LatePublish {
    fn of(snapshot: &TranscriptSnapshot) -> Self {
        Self {
            prompt: snapshot
                .messages
                .iter()
                .rev()
                .find_map(|message| match message {
                    TuiMessage::User { text, .. } => Some(text.clone()),
                    _ => None,
                }),
            rows: snapshot.messages.len(),
        }
    }
}

/// The single writer thread that persists turn-end snapshots.
///
/// One thread takes the queued snapshots — one per waiting session —
/// writes each under the destination it was published under, and
/// waits for the next — so the newest transcript of a session always
/// lands last and an older, slower save can never rename over a
/// newer one. Retention is bounded at one snapshot per waiting
/// session identity even while a write is stalled. Joining waits out
/// the in-flight write and anything still queued, so a quitting
/// session persists its last turn.
///
/// A display write that fails is owed, not dropped: its entry moves to the
/// queue's retry half, and the next arrival or the next commit for its
/// session puts it back in front of the writer. The thread never retries
/// on its own — a storage that has just refused a write would be asked
/// again at once — and the join does not either: a quitting process has
/// no later work to ride, and what stood owed goes with it.
pub(crate) struct TranscriptWorker {
    /// The mailbox the writer drains, shared with the handles.
    ///
    /// The same lock every publish goes through: newest-wins per
    /// session identity, so the writer persists the newest snapshot
    /// of each waiting session and never a stack of stale ones.
    pending: Arc<std::sync::Mutex<PendingSaves>>,

    /// The condvar the writer waits on between snapshots.
    ///
    /// Its predicate is the slot sitting empty and the stop flag
    /// down, re-checked on every wake, so a shutdown notification
    /// cannot land unseen between the check and the wait.
    signal: Arc<std::sync::Condvar>,

    /// The writer's stop flag, set by a join or a drop.
    ///
    /// The loop leaves after draining whatever the slot still
    /// holds — a quitting session persists its final turn — and the
    /// drop path sets the same flag so an early-failure exit parks
    /// the writer off its wait.
    shutdown: Arc<AtomicBool>,

    /// The writer thread's join handle, taken at join.
    ///
    /// `None` once joined, so the idempotent drop finds nothing to
    /// wait on; before a spawn completes it is absent for the same
    /// reason. The thread answers the saves it still owed at its exit.
    handle: Option<std::thread::JoinHandle<usize>>,
}

/// How the writer waits for the next snapshot.
///
/// Takes the locked slot and returns it re-acquired — the condvar
/// wait in production, anything a test needs to interpose in
/// between.
type WaitFn = std::sync::Arc<
    dyn Fn(std::sync::MutexGuard<'_, PendingSaves>) -> std::sync::MutexGuard<'_, PendingSaves>
        + Send
        + Sync,
>;

/// What the writer does with the machine snapshot at the front.
///
/// Decided once per iteration in [`write_taken`](TranscriptWorker::write_taken)
/// from where the snapshot's transcript stands; one of the four, and the two
/// that keep the snapshot are told apart by whether anything will bring its
/// transcript back.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MachineWrite {
    /// Written under the publication its transcript just landed with.
    ///
    /// The pair's own case: the snapshot and the display share one id.
    Under(u64),

    /// Written on its own, paired with the display file as it stands.
    ///
    /// A snapshot published without a transcript; it takes the display's
    /// current publication.
    OnItsOwn,

    /// Written beside a transcript that failed, under the publication that
    /// attempt read, while the display still carries it.
    ///
    /// The merge-base's independent write, kept from overwriting a newer
    /// pair: the attempt is the one read of the display under the lock, and
    /// the write under that id happens only if the display has not moved
    /// since, whatever a clock says.
    AfterFailure(u64),

    /// Left in place for a later iteration: its transcript is still to land.
    ///
    /// Queued ahead of it, or owed and coming back with the next arrival.
    Deferred,

    /// Dropped unwritten: the transcript it was taken with gave way.
    ///
    /// The file holds rows that transcript lacked; an engine history read
    /// beside it would be older than the file, and is not written over the
    /// one that stands.
    Withheld,

    /// Dropped unwritten: its transcript is owed at the quit, or nowhere.
    ///
    /// Nothing will bring that transcript back to pair with it.
    Orphaned,
}

/// Where a machine snapshot's transcript stands in the queue.
///
/// Read by [`transcript_of`](PendingSaves::transcript_of) for the snapshot's
/// session and paired revision, and by nothing else: the two places are the
/// two ways a transcript that has not landed can still come back.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TranscriptPlace {
    /// Waiting for the writer or in its hands: the write is coming.
    ///
    /// The snapshot waits for the iteration that writes it.
    Queued,

    /// Owed after a failed write: it comes back with the next arrival, or
    /// gives way at the quit.
    ///
    /// Read by the writer as a wait while the run is still arriving work,
    /// and as nothing at the quit, when the one more ask has been made.
    Owed,
}

/// A machine snapshot as the writer takes it.
///
/// The history shared behind its `Arc`, the stamp it was read at, the
/// compaction count, the saver it is pinned to, the revision of the
/// transcript it was published with, and its place in the in-flight queue —
/// read off the queue's entry under the lock, so the write runs without one.
type TakenMachine = (
    Arc<Vec<loopctl::message::Message>>,
    chrono::DateTime<chrono::Utc>,
    u32,
    Option<Arc<crate::session::SessionSaver>>,
    Option<u64>,
    usize,
);

/// What the pass's display write did, for the snapshot taken with it.
///
/// Read by the pairing decision through [`taken_with`], which hands it out
/// only to the snapshot the display was taken with.
#[derive(Default)]
struct DisplayOutcome {
    /// The publication the pass's transcript landed under, when it landed.
    ///
    /// The id the snapshot taken with that transcript is written under
    /// ([`MachineWrite::Under`]). `None` for a metadata save, which moves no
    /// publication, and for a write that did not land.
    landed: Option<u64>,

    /// Whether the entry gave way to a newer save of the file.
    ///
    /// A refusal — [`Moved`](crate::session::SessionError::Moved) or
    /// [`Superseded`](crate::session::SessionError::Superseded) — on a
    /// transcript: another writer's newer file stands, so the snapshot taken
    /// with it is withheld ([`MachineWrite::Withheld`]) rather than paired
    /// with a display it was not taken with.
    gave_way: bool,

    /// The display publication the failed attempt read, when it read one.
    ///
    /// The transcript's write failed against the file as it stood at that
    /// publication; the snapshot taken with it is written under the same id
    /// in this pass, or held for the retry or the quit
    /// ([`MachineWrite::AfterFailure`]). `None` for a failed attempt that
    /// read no publication, and for a metadata save, which pairs nothing.
    failed: Option<u64>,
}

/// The outcome of the display write taken with the given pair, if it was written.
///
/// The pair is identified by its session and revision, so a snapshot never
/// reads the outcome of a display it was not taken with.
fn taken_with(
    display: Option<&(uuid::Uuid, u64, DisplayOutcome)>,
    session: Option<uuid::Uuid>,
    paired: Option<u64>,
) -> Option<&DisplayOutcome> {
    display
        .filter(|(at, revision, _)| Some(*at) == session && Some(*revision) == paired)
        .map(|(_, _, outcome)| outcome)
}

impl TranscriptWorker {
    /// Spawn the writer for `saver` and return its publish handle.
    ///
    /// Constructs the session's single writer thread together with
    /// the handle the turn-end hook publishes through; the worker
    /// half is joined at teardown so the last transcript is on disk
    /// before the session returns.
    pub(crate) fn spawn(saver: Arc<crate::session::SessionSaver>) -> (TranscriptHandle, Self) {
        let signal = Arc::new(std::sync::Condvar::new());
        let wait_signal = Arc::clone(&signal);
        Self::spawn_inner(
            saver,
            signal,
            Arc::new(move |guard| {
                wait_signal
                    .wait(guard)
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
            }),
        )
    }

    /// Spawn a writer whose wait runs `park` first, holding the slot.
    ///
    /// Test seam: `park` runs while the slot lock is held, between
    /// the predicate check and the condvar wait — the exact state in
    /// which a notification fired without that lock would be lost.
    /// A test holds the writer there for exactly as long as it
    /// needs.
    #[cfg(test)]
    fn spawn_gated(
        saver: Arc<crate::session::SessionSaver>,
        park: std::sync::Arc<dyn Fn() + Send + Sync>,
    ) -> (TranscriptHandle, Self) {
        let signal = Arc::new(std::sync::Condvar::new());
        let wait_signal = Arc::clone(&signal);
        Self::spawn_inner(
            saver,
            signal,
            Arc::new(move |guard| {
                park();
                wait_signal
                    .wait(guard)
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
            }),
        )
    }

    /// Writes the pass's transcript or metadata save and settles its entry.
    ///
    /// A landed write is remembered for the snapshot taken with it, a refusal
    /// settles the entry as having given way, and a failure keeps the entry
    /// owed and records the publication the attempt read.
    fn write_display(
        pending: &Arc<std::sync::Mutex<PendingSaves>>,
        waiting: &WaitingDisplay,
    ) -> DisplayOutcome {
        let revision = waiting.revision();
        let session = waiting.session_id();
        let mut read = None;
        let written: Result<Option<u64>, crate::session::SessionError> = match waiting {
            WaitingDisplay::Published(snapshot) => snapshot
                .saver
                .save_at_read(
                    &snapshot.messages,
                    snapshot.tokens,
                    snapshot.saved_at,
                    snapshot.retried,
                    &mut read,
                )
                .map(Some),
            WaitingDisplay::Metadata { saver, .. } => saver.rewrite_metadata().map(|_| None),
        };
        let mut guard = pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        match written {
            Ok(publication) => {
                if let Some(at) = publication {
                    guard.remember_landed(session, revision, at);
                }
                guard.settle_display_write(waiting, true);
                DisplayOutcome {
                    landed: publication,
                    ..Default::default()
                }
            }
            Err(
                err @ (crate::session::SessionError::Moved(_)
                | crate::session::SessionError::Superseded(_)),
            ) => {
                tracing::warn!(
                    error = %err,
                    "session transcript gave way to a newer save of the file"
                );
                let gave_way = matches!(waiting, WaitingDisplay::Published(_));
                guard.settle_display_given_way();
                DisplayOutcome {
                    gave_way,
                    ..Default::default()
                }
            }
            Err(err) => {
                tracing::warn!(error = %err, "session transcript could not be saved");
                if let Some(read) = read {
                    guard.remember_failed(session, revision, read);
                }
                guard.settle_display_write(waiting, false);
                DisplayOutcome {
                    failed: read,
                    ..Default::default()
                }
            }
        }
    }

    /// One iteration of the writer's loop: the display entry at the front and
    /// the machine snapshot at the front of its half, written and settled.
    ///
    /// A transcript that lands hands its publication to the machine snapshot
    /// published with it — the one whose recorded revision is the
    /// transcript's, wherever either stood in the two queues, never the one
    /// that happens to sit beside it — and that snapshot waits, unwritten,
    /// until its transcript's write lands: a metadata save of another
    /// session ahead of the pair, or a failed write the retry will bring
    /// back, defers it rather than pairing it with a display it was not
    /// taken with. A transcript that gave way takes its snapshot out of the
    /// way, and a snapshot published on its own pairs with the display file
    /// as it stands. A transcript that fails writes its snapshot in the same
    /// pass, under the publication the attempt read and only while the
    /// display still carries it
    /// ([`MachinePairing::AfterFailure`](crate::session::MachinePairing::AfterFailure)):
    /// the history is on disk before an abrupt end can lose it, and a newer
    /// pair another instance landed meanwhile is never overwritten. That
    /// early write is a safety net, not the pair: while the run goes on the
    /// snapshot stays taken, unwritten again until its transcript's retry
    /// lands, and is then written a second time under the publication the
    /// retry published — so the file keeps a pair the resume restores rather
    /// than one it rejects for an older publication. A retry that gives way
    /// drops it with the transcript, and the quit's own last attempt is the
    /// one case that writes it and lets it go. A snapshot whose transcript is
    /// gone — superseded by a newer publish — is dropped: its history
    /// predates the display beside it.
    fn write_taken(
        pending: &Arc<std::sync::Mutex<PendingSaves>>,
        display: Option<WaitingDisplay>,
        machine: Option<TakenMachine>,
        quitting: bool,
    ) {
        let display = display.map(|waiting| {
            let session = waiting.session_id();
            let revision = waiting.revision();
            let outcome = Self::write_display(pending, &waiting);
            (session, revision, outcome)
        });
        let Some((messages, saved_at, compactions, saver, paired, at)) = machine else {
            return;
        };
        let pinned = saver.as_ref();
        let session = pinned.map(|pinned| pinned.session_id());
        let (transcript, remembered) = {
            let guard = pending
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            (
                paired.and_then(|paired| guard.transcript_of(session?, paired)),
                paired.and_then(|paired| guard.landed_publication(session?, paired)),
            )
        };
        let landed_here =
            taken_with(display.as_ref(), session, paired).and_then(|outcome| outcome.landed);
        let failed_here =
            taken_with(display.as_ref(), session, paired).and_then(|outcome| outcome.failed);
        let failed_read = paired.and_then(|paired| guard_failed_read(pending, session, paired));
        let gave_way_here = display.as_ref().is_some_and(|(at, revision, outcome)| {
            Some(*at) == session
                && (paired.is_none() || Some(*revision) == paired)
                && outcome.gave_way
        });
        let under = match (landed_here.or(remembered), transcript) {
            (Some(publication), _) => MachineWrite::Under(publication),
            (None, _) if gave_way_here => MachineWrite::Withheld,
            (None, _) if let Some(read) = failed_here => MachineWrite::AfterFailure(read),
            (None, Some(TranscriptPlace::Queued)) => MachineWrite::Deferred,
            (None, Some(TranscriptPlace::Owed)) if !quitting => MachineWrite::Deferred,
            (None, None) if paired.is_some() => MachineWrite::Orphaned,
            (None, Some(TranscriptPlace::Owed)) => {
                failed_read.map_or(MachineWrite::OnItsOwn, MachineWrite::AfterFailure)
            }
            (None, None) => MachineWrite::OnItsOwn,
        };
        let mut guard = pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        match under {
            MachineWrite::Deferred => {}
            MachineWrite::Withheld | MachineWrite::Orphaned => {
                tracing::debug!(
                    "the machine snapshot is not written: {}",
                    if under == MachineWrite::Withheld {
                        "taken with a transcript that gave way"
                    } else {
                        "its transcript is gone from the queue"
                    }
                );
                guard.in_flight_machine.remove(at);
                if let (Some(session), Some(paired)) = (session, paired) {
                    guard.forget_landed(session, paired);
                    guard.forget_failed(session, paired);
                }
            }
            MachineWrite::Under(publication) => {
                drop(guard);
                let written = pinned.map(|pinned| {
                    pinned.save_machine(
                        &messages,
                        saved_at,
                        compactions,
                        crate::session::MachinePairing::Under(publication),
                    )
                });
                if let Some(Err(err)) = written {
                    tracing::warn!(error = %err, "machine history could not be saved");
                }
                let mut guard = pending
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                guard.in_flight_machine.remove(at);
                if let (Some(session), Some(paired)) = (session, paired) {
                    guard.forget_landed(session, paired);
                    guard.forget_failed(session, paired);
                }
            }
            MachineWrite::OnItsOwn | MachineWrite::AfterFailure(_) => {
                drop(guard);
                let after_failure = matches!(under, MachineWrite::AfterFailure(_));
                let pairing = match under {
                    MachineWrite::AfterFailure(read) => {
                        crate::session::MachinePairing::AfterFailure(read)
                    }
                    _ => crate::session::MachinePairing::Display,
                };
                let written = pinned
                    .map(|pinned| pinned.save_machine(&messages, saved_at, compactions, pairing));
                let landed_early = matches!(written, Some(Ok(())));
                let settled = match written {
                    Some(Ok(())) | None => true,
                    Some(Err(err)) if after_failure && is_refused(err.as_ref()) => {
                        tracing::debug!(
                            "the machine snapshot of a failed transcript is not written: the display moved past it"
                        );
                        true
                    }
                    Some(Err(err)) => {
                        tracing::warn!(error = %err, "machine history could not be saved");
                        !after_failure
                    }
                };
                let kept_for_the_retry = after_failure && !quitting && landed_early;
                if kept_for_the_retry {
                    tracing::debug!(
                        "the machine snapshot of a failed transcript is written under the publication its \
                         attempt read, and kept for the retry's landing"
                    );
                }
                let mut guard = pending
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if settled && !kept_for_the_retry {
                    guard.in_flight_machine.remove(at);
                    if let (Some(session), Some(paired)) = (session, paired) {
                        guard.forget_failed(session, paired);
                    }
                }
            }
        }
    }

    /// The writer body every spawn variant shares.
    ///
    /// Runs the loop — wait through the injected `wait`, take the
    /// newest snapshot, save it — and returns the handle/worker pair
    /// wired to one slot, signal, and shutdown flag. The variants
    /// differ only in the wait they inject. Each turn of the loop writes one
    /// display entry and one machine snapshot
    /// ([`write_taken`](Self::write_taken)).
    fn spawn_inner(
        saver: Arc<crate::session::SessionSaver>,
        signal: Arc<std::sync::Condvar>,
        wait: WaitFn,
    ) -> (TranscriptHandle, Self) {
        let pending = Arc::new(std::sync::Mutex::new(PendingSaves::default()));
        let shutdown = Arc::new(AtomicBool::new(false));
        let thread_pending = Arc::clone(&pending);
        let thread_shutdown = Arc::clone(&shutdown);
        let saver_cell = Arc::new(std::sync::Mutex::new(saver));
        let handle = std::thread::spawn(move || -> usize {
            let mut owed_attempted = false;
            loop {
                let mut guard = thread_pending
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                while guard.parked() && !thread_shutdown.load(Ordering::SeqCst) {
                    guard = wait(guard);
                }
                let queued_display = std::mem::take(&mut guard.display);
                let queued_machine = std::mem::take(&mut guard.machine);
                guard.in_flight_display.extend(queued_display);
                guard.in_flight_machine.extend(queued_machine);
                drop(guard);
                loop {
                    let (display, machine) = {
                        let guard = thread_pending
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        (guard.display_front(), guard.machine_front())
                    };
                    if display.is_none() && machine.is_none() {
                        break;
                    }
                    Self::write_taken(
                        &thread_pending,
                        display,
                        machine,
                        thread_shutdown.load(Ordering::SeqCst) && owed_attempted,
                    );
                    let guard = thread_pending
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    if guard.display.is_empty()
                        && guard.machine.is_empty()
                        && guard.in_flight_display.is_empty()
                        && guard.in_flight_machine.is_empty()
                        && thread_shutdown.load(Ordering::SeqCst)
                    {
                        break;
                    }
                }
                let mut guard = thread_pending
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if thread_shutdown.load(Ordering::SeqCst) && guard.parked() {
                    if !guard.retry.is_empty() && !owed_attempted {
                        owed_attempted = true;
                        guard.resettle_retry();
                        continue;
                    }
                    return guard.retry.len();
                }
            }
        });
        let worker_pending = Arc::clone(&pending);
        (
            TranscriptHandle {
                pending,
                signal: Arc::clone(&signal),
                saver: saver_cell,
                naming_in_flight: Arc::new(std::sync::Mutex::new(None)),
                naming_task: Arc::new(std::sync::Mutex::new(None)),
                opened: Arc::new(AtomicBool::new(false)),
                history_cell: Arc::new(std::sync::Mutex::new(None)),
                metadata_unsaved: Arc::new(AtomicBool::new(false)),
                retired: Arc::new(std::sync::Mutex::new(None)),
                last_tokens: Arc::new(std::sync::Mutex::new(
                    crate::session::SessionTokens::default(),
                )),
            },
            TranscriptWorker {
                pending: worker_pending,
                signal,
                shutdown,
                handle: Some(handle),
            },
        )
    }

    /// Store the shutdown flag under the slot lock and wake the writer.
    ///
    /// The store must hold the lock — a notification fired between
    /// the writer's predicate check and its wait would otherwise be
    /// lost, and the writer would sleep forever. A snapshot still in
    /// the slot when the writer wakes is written before the thread
    /// exits.
    fn signal_shutdown(&self) {
        {
            let _pending = self
                .pending
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            self.shutdown.store(true, Ordering::SeqCst);
        }
        self.signal.notify_all();
    }

    /// Wait for the writer to drain and exit, and say what it still owes.
    ///
    /// Runs the shutdown sequence and joins the thread; when this
    /// returns, the last published transcript is on disk, or is owed:
    /// the writer asks once more for every save it owed when the quit
    /// came — storage may have recovered — and the count it answers is
    /// what stood after that ask, for the exit line to say. A writer
    /// that panicked joins to its failure and answers `0`.
    pub(crate) fn join(mut self) -> usize {
        self.signal_shutdown();
        self.handle
            .take()
            .map_or(0, |handle| handle.join().unwrap_or(0))
    }
}

impl Drop for TranscriptWorker {
    /// Park off the writer even when no join happens.
    ///
    /// The early-failure paths return without joining; without this
    /// the writer would wait on its condvar forever. Idempotent with
    /// [`TranscriptWorker::join`], which takes the handle first and
    /// leaves this nothing to do.
    fn drop(&mut self) {
        self.signal_shutdown();
        if let Some(handle) = self.handle.take() {
            drop(handle.join());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tui::driver::DriverContext;
    use crate::tui::driver::RunOverrides;
    use crate::tui::driver::run_driver_loop;
    use crate::tui::permissions_bridge::InteractiveLanes;
    use crate::tui::test_support::*;
    use dch_tui::SessionCommand;
    use dch_tui::Submission;
    use dch_tui::TuiMessage;
    use dch_tui::TuiObserverState;
    use std::sync::Arc;
    use tokio::sync::mpsc;

    /// A user row carrying `text`.
    fn user(text: &str) -> TuiMessage {
        TuiMessage::User {
            text: text.to_string(),
            timestamp: chrono::Utc::now(),
            steered: false,
            unsent: false,
        }
    }

    fn reply(text: &str) -> TuiMessage {
        TuiMessage::Assistant {
            blocks: vec![dch_tui::message::ContentBlock::Text {
                text: text.to_string(),
            }],
            timestamp: chrono::Utc::now(),
            duration_ms: None,
        }
    }

    /// A machine snapshot of `messages`, taken now.
    fn machine(messages: Vec<loopctl::message::Message>) -> MachineSnapshot {
        MachineSnapshot {
            messages: Arc::new(messages),
            saved_at: chrono::Utc::now(),
            compactions: 0,
            saver: None,
            paired: None,
        }
    }

    #[test]
    fn a_metadata_save_writes_the_envelope_over_the_file_as_it_stands() {
        // A turn is published and written, and the session then accepts a
        // setting that changes only the saver's envelope. The metadata save
        // writes that envelope over the file as it stands: the conversation
        // and the totals stay what the publish wrote, beneath the accepted
        // overlay — with no transcript published for the setting at all.
        let (saver, dir, id) = worker_saver();
        let (handle, worker) = TranscriptWorker::spawn(Arc::clone(&saver));
        assert!(
            handle.send(
                vec![user("the turn")],
                crate::session::SessionTokens {
                    cumulative_input: 11,
                    ..crate::session::SessionTokens::default()
                },
            ),
            "the first prompt opens the target"
        );
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !saver.exists() && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(saver.exists(), "the fixture: the published turn is on disk");
        let mut overlay = dch_config::SessionOverlay::new();
        overlay.set("display.theme", toml::Value::String("nord".to_string()));
        handle.set_overlay(overlay.clone());
        assert!(
            handle.persist_metadata(),
            "a moved envelope queues its save"
        );
        worker.join();
        let loaded =
            crate::session::load_with_meta_in(id, dir.path()).expect("the file reads back");
        assert_eq!(
            loaded.messages.len(),
            1,
            "the conversation is the one the publish wrote"
        );
        assert_eq!(loaded.tokens.cumulative_input, 11, "and the totals with it");
        assert_eq!(loaded.overlay, overlay, "beneath the accepted envelope");
    }

    /// A publish landed the way the writer lands one: through the saver the
    /// entry carries, with the rows and the stamp the entry holds.
    ///
    /// The first publish waiting for the session, whatever else waits beside
    /// it: the pin reads the file as the writer would have left it, so the
    /// saver the entry was rebound to is the one proven to carry its marks.
    fn land(pending: &std::sync::MutexGuard<'_, PendingSaves>, id: uuid::Uuid) {
        let Some(WaitingDisplay::Published(snapshot)) = pending.display.iter().find(|waiting| {
            matches!(waiting, WaitingDisplay::Published(_)) && waiting.session_id() == id
        }) else {
            panic!(
                "the session's publish waits: {} entries",
                pending.display.len()
            )
        };
        snapshot
            .saver
            .save_at(&snapshot.messages, snapshot.tokens, snapshot.saved_at)
            .expect("the publish lands");
    }

    #[test]
    fn an_adoption_rebinding_a_waiting_publish_keeps_the_change_it_carried() {
        // `theme=nord` is stamped on the saver while the turn's publish
        // waits for the writer — the waiting publish carries the accepted
        // overlay beside its turn — and the session is left and resumed
        // before the writer takes it. The adoption settles the resumed
        // saver, and the publish is rebound to it: the marks the queued
        // publish carried ride along, so the landed file carries `nord`
        // beside the queued rows, where a settled saver with nothing
        // recorded would have kept the file's old theme.
        let (saver, dir, id) = worker_saver();
        let mut old = dch_config::SessionOverlay::new();
        old.set("display.theme", toml::Value::String("dark".to_string()));
        crate::session::SessionSaver::with_base_dir(
            id,
            "worker-model".to_string(),
            dir.path().to_path_buf(),
        )
        .with_overlay(old)
        .settled()
        .save_at(
            &[user("the stored turn")],
            crate::session::SessionTokens::default(),
            chrono::Utc::now(),
        )
        .expect("the file stands on the old theme");
        let handle = TranscriptHandle::handle_without_writer(saver);
        assert!(
            handle.send(
                vec![user("A's turn")],
                crate::session::SessionTokens::default(),
            ),
            "the prompt opens the session"
        );
        let mut nord = dch_config::SessionOverlay::new();
        nord.set("display.theme", toml::Value::String("nord".to_string()));
        handle.set_overlay(nord.clone());
        assert!(
            handle.persist_metadata(),
            "the theme rides the waiting publish"
        );
        let adopted_at = {
            let pending = handle
                .pending
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let Some(WaitingDisplay::Published(snapshot)) = pending
                .display
                .iter()
                .find(|waiting| waiting.session_id() == id)
            else {
                panic!("the turn's publish waits")
            };
            snapshot.saved_at
        };
        handle.retarget(
            id,
            "worker-model",
            None,
            None,
            AdoptedState {
                overlay: nord,
                history: Vec::new(),
                adopted_at,
                tokens: crate::session::SessionTokens::default(),
                refused: Vec::new(),
                standing: None,
                superseded: false,
                read_through: 0,
            },
        );
        {
            let pending = handle
                .pending
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            assert!(
                pending
                    .display
                    .iter()
                    .any(|waiting| waiting.session_id() == id),
                "the publish waits under the resumed saver"
            );
            land(&pending, id);
        }
        let held = crate::session::load_with_meta_in(id, dir.path()).expect("the file");
        assert_eq!(
            held.overlay.get("display.theme"),
            Some(&toml::Value::String("nord".to_string())),
            "the change the queued publish carried lands beside its rows"
        );
        assert!(
            held.messages.iter().any(|message| matches!(message, dch_tui::TuiMessage::User { text, .. } if text == "A's turn")),
            "and the queued rows with it"
        );
    }

    #[test]
    fn an_adoption_rebinding_an_owed_publish_keeps_the_change_it_carried() {
        // The same through the retry path. A runs; B's publish is owed — the
        // writer failed to land it — with `theme=nord` stamped on its saver
        // and not yet on disk; the user resumes B. The retarget's pin
        // touches A's lane, so B's owed publish reaches the adoption still
        // owed, and the adoption re-queues it under the resumed saver with
        // the marks riding along: the landed file carries `nord` beside the
        // owed rows.
        let (saver, dir, _a) = worker_saver();
        let target = uuid::Uuid::new_v4();
        let mut old = dch_config::SessionOverlay::new();
        old.set("display.theme", toml::Value::String("dark".to_string()));
        crate::session::SessionSaver::with_base_dir(
            target,
            "worker-model".to_string(),
            dir.path().to_path_buf(),
        )
        .with_overlay(old)
        .settled()
        .save_at(
            &[user("the stored turn")],
            crate::session::SessionTokens::default(),
            chrono::Utc::now(),
        )
        .expect("B's file stands on the old theme");
        let mut nord = dch_config::SessionOverlay::new();
        nord.set("display.theme", toml::Value::String("nord".to_string()));
        let owed = Arc::new(
            crate::session::SessionSaver::with_base_dir(
                target,
                "worker-model".to_string(),
                dir.path().to_path_buf(),
            )
            .with_overlay(nord.clone()),
        );
        let adopted_at = chrono::Utc::now();
        let handle = TranscriptHandle::handle_without_writer(saver);
        {
            let mut pending = handle
                .pending
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            pending
                .retry
                .push(WaitingDisplay::Published(TranscriptSnapshot {
                    settles: None,
                    messages: vec![user("the owed turn")],
                    tokens: crate::session::SessionTokens::default(),
                    saver: Arc::clone(&owed),
                    saved_at: adopted_at,
                    revision: 1,
                    envelope_revision: 1,
                    retried: false,
                }));
        }
        handle.retarget(
            target,
            "worker-model",
            None,
            None,
            AdoptedState {
                overlay: nord,
                history: Vec::new(),
                adopted_at,
                tokens: crate::session::SessionTokens::default(),
                refused: Vec::new(),
                standing: None,
                superseded: false,
                read_through: 0,
            },
        );
        {
            let pending = handle
                .pending
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            assert!(
                pending.retry.is_empty(),
                "nothing stays owed: it waits under the resumed saver"
            );
            land(&pending, target);
        }
        let held = crate::session::load_with_meta_in(target, dir.path()).expect("the file");
        assert_eq!(
            held.overlay.get("display.theme"),
            Some(&toml::Value::String("nord".to_string())),
            "the owed publish's change lands under the resumed saver"
        );
    }

    #[test]
    fn a_live_resume_under_a_standing_flag_writes_the_mode_and_its_entry_over_the_file() {
        // A launch flag stands and the session is resumed live: the adoption
        // settles the resumed saver, and the standing override is marked
        // over the settle — the mode and the overlay entry it resolves to,
        // nothing else — so the first save writes them over the file's, and
        // the file's other settings stand as they were.
        let (saver, dir, id) = worker_saver();
        crate::session::SessionSaver::with_base_dir(
            id,
            "worker-model".to_string(),
            dir.path().to_path_buf(),
        )
        .with_title(Some("the saved title".to_string()))
        .settled()
        .save_at(
            &[user("the stored turn")],
            crate::session::SessionTokens::default(),
            chrono::Utc::now(),
        )
        .expect("the file stands with the saved title");
        let handle = TranscriptHandle::handle_without_writer(Arc::new(
            saver.with_identity(id, "worker-model".to_string()),
        ));
        let mut adopted = dch_config::SessionOverlay::new();
        adopted.set(
            "runner.permission_mode",
            toml::Value::String(dch_config::PermissionMode::ReadOnly.as_str().to_string()),
        );
        handle.retarget(
            id,
            "worker-model",
            None,
            Some(dch_config::PermissionMode::ReadOnly),
            AdoptedState {
                overlay: adopted,
                history: Vec::new(),
                adopted_at: chrono::Utc::now(),
                tokens: crate::session::SessionTokens::default(),
                refused: Vec::new(),
                standing: Some(dch_config::PermissionMode::ReadOnly),
                superseded: false,
                read_through: 0,
            },
        );
        let live = handle
            .saver
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        assert!(
            live.rewrite_metadata().expect("the save lands"),
            "the file stood"
        );
        let held = crate::session::load_with_meta_in(id, dir.path()).expect("the file");
        assert_eq!(
            held.permission_mode,
            Some(dch_config::PermissionMode::ReadOnly),
            "the flag's mode is written over the file's"
        );
        assert_eq!(
            held.overlay.get("runner.permission_mode"),
            Some(&toml::Value::String("read_only".to_string())),
            "and the entry it resolves to"
        );
        assert_eq!(
            held.title.as_deref(),
            Some("the saved title"),
            "and no unrelated field: the file's title stands"
        );
    }

    #[test]
    fn a_queued_settings_entry_hands_the_resume_the_file_s_settings_under_its_marks() {
        // Two instances: B saves a tighter mode to disk; A, its saver still
        // holding the looser one, queues an unrelated setting and the
        // session is resumed. The resume reads the entry as a save of it
        // would land — the file's settings with the entry's marks over them —
        // so the runner rebuilds under B's mode with A's key over it, not
        // under the stale mode A's saver holds in memory.
        let (_saver, dir, id) = worker_saver();
        let mut stored = dch_config::SessionOverlay::new();
        stored.set("display.theme", toml::Value::String("dark".to_string()));
        crate::session::SessionSaver::with_base_dir(
            id,
            "worker-model".to_string(),
            dir.path().to_path_buf(),
        )
        .with_overlay(stored)
        .with_permission_mode(Some(dch_config::PermissionMode::Interactive))
        .settled()
        .save_at(
            &[user("the stored turn")],
            crate::session::SessionTokens::default(),
            chrono::Utc::now(),
        )
        .expect("the file stands under the tighter mode");
        let stale = Arc::new(
            crate::session::SessionSaver::with_base_dir(
                id,
                "worker-model".to_string(),
                dir.path().to_path_buf(),
            )
            .with_permission_mode(Some(dch_config::PermissionMode::Auto))
            .settled(),
        );
        let handle = TranscriptHandle::handle_without_writer(stale);
        let mut key = dch_config::SessionOverlay::new();
        key.set("runner.max_turns", toml::Value::Integer(9));
        handle.set_overlay(key);
        assert!(
            handle.persist_metadata(),
            "the unrelated setting queues a settings save"
        );
        let queued = handle.latest_queued_for(id).expect("the entry waits");
        assert_eq!(
            queued.permission_mode,
            Some(dch_config::PermissionMode::Interactive),
            "the file's mode, not the saver's stale one"
        );
        assert_eq!(
            queued.overlay.get("runner.max_turns"),
            Some(&toml::Value::Integer(9)),
            "with the queued change over it"
        );
        assert_eq!(
            queued.overlay.get("display.theme"),
            Some(&toml::Value::String("dark".to_string())),
            "and the file's other keys as they stand"
        );
    }

    /// A flag-named live resume over the session's queued entry, with the
    /// entry's save landed on its own: the standing mode must be on the
    /// rebound entry's record, for no later save from the live saver comes.
    fn standing_flag_lands_through_the_queued_entry(queued: Queued) {
        let (saver, dir, id) = worker_saver();
        crate::session::SessionSaver::with_base_dir(
            id,
            "worker-model".to_string(),
            dir.path().to_path_buf(),
        )
        .with_permission_mode(Some(dch_config::PermissionMode::Auto))
        .settled()
        .save_at(
            &[user("the stored turn")],
            crate::session::SessionTokens::default(),
            chrono::Utc::now(),
        )
        .expect("the file stands under the looser mode");
        let handle = TranscriptHandle::handle_without_writer(saver);
        let adopted_at = match queued {
            Queued::Published => {
                assert!(
                    handle.send(
                        vec![user("the queued turn")],
                        crate::session::SessionTokens::default(),
                    ),
                    "the prompt queues a publish"
                );
                let pending = handle
                    .pending
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                let Some(WaitingDisplay::Published(snapshot)) = pending
                    .display
                    .iter()
                    .find(|waiting| waiting.session_id() == id)
                else {
                    panic!("the publish waits")
                };
                snapshot.saved_at
            }
            Queued::Metadata => {
                let mut key = dch_config::SessionOverlay::new();
                key.set("runner.max_turns", toml::Value::Integer(9));
                handle.set_overlay(key);
                assert!(handle.persist_metadata(), "the setting queues a save");
                let pending = handle
                    .pending
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                let Some(WaitingDisplay::Metadata { queued_at, .. }) = pending
                    .display
                    .iter()
                    .find(|waiting| waiting.session_id() == id)
                else {
                    panic!("the settings save waits")
                };
                *queued_at
            }
        };
        let mut adopted = dch_config::SessionOverlay::new();
        adopted.set(
            "runner.permission_mode",
            toml::Value::String(dch_config::PermissionMode::ReadOnly.as_str().to_string()),
        );
        handle.retarget(
            id,
            "worker-model",
            None,
            Some(dch_config::PermissionMode::ReadOnly),
            AdoptedState {
                overlay: adopted,
                history: Vec::new(),
                adopted_at,
                tokens: crate::session::SessionTokens::default(),
                refused: Vec::new(),
                standing: Some(dch_config::PermissionMode::ReadOnly),
                superseded: false,
                read_through: 0,
            },
        );
        let pending = handle
            .pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let waiting = pending
            .display
            .iter()
            .find(|waiting| waiting.session_id() == id)
            .expect("the entry waits under the resumed saver");
        match waiting {
            WaitingDisplay::Published(_) => land(&pending, id),
            WaitingDisplay::Metadata { saver, .. } => {
                assert!(
                    saver.rewrite_metadata().expect("the settings save lands"),
                    "the file stood"
                );
            }
        }
        drop(pending);
        let held = crate::session::load_with_meta_in(id, dir.path()).expect("the file");
        assert_eq!(
            held.permission_mode,
            Some(dch_config::PermissionMode::ReadOnly),
            "the flag's mode is written by the entry's own save"
        );
        assert_eq!(
            held.overlay.get("runner.permission_mode"),
            Some(&toml::Value::String("read_only".to_string())),
            "and the entry it resolves to"
        );
    }

    #[derive(Clone, Copy, Debug)]
    enum Queued {
        Published,
        Metadata,
    }

    #[test]
    fn a_flag_named_resume_keeps_the_standing_mode_on_the_rebound_publish() {
        // A flag-named live resume over a queued publish: the resumed saver
        // is marked, and the adoption rebinds the publish to a copy whose
        // record is the publish's own — the standing marks would be gone
        // with the resumed record. They are marked again on the copy, so
        // the publish's own save writes them with no later save from the
        // live saver.
        standing_flag_lands_through_the_queued_entry(Queued::Published);
    }

    #[test]
    fn a_flag_named_resume_keeps_the_standing_mode_on_the_rebound_settings_entry() {
        // The same through a queued settings entry.
        standing_flag_lands_through_the_queued_entry(Queued::Metadata);
    }

    #[test]
    fn a_queued_publish_hands_the_resume_the_file_s_policy_and_keeps_its_conversation() {
        // A full publish is queued while another instance tightens the mode
        // on disk, without advancing the transcript stamp: the resume takes
        // the publish's conversation and the policy its save will land — the
        // file's under the publish's marks — not the saver's stale local
        // block; and a standing flag on the entry's record reads back as the
        // flag's.
        let (saver, dir, id) = worker_saver();
        crate::session::SessionSaver::with_base_dir(
            id,
            "worker-model".to_string(),
            dir.path().to_path_buf(),
        )
        .with_permission_mode(Some(dch_config::PermissionMode::Auto))
        .settled()
        .save_at(
            &[user("the stored turn")],
            crate::session::SessionTokens::default(),
            chrono::Utc::now(),
        )
        .expect("the file stands under the looser mode");
        let handle = TranscriptHandle::handle_without_writer(saver);
        assert!(
            handle.send(
                vec![user("the queued turn")],
                crate::session::SessionTokens::default(),
            ),
            "the prompt queues a publish"
        );
        assert!(
            crate::session::SessionSaver::with_base_dir(
                id,
                "worker-model".to_string(),
                dir.path().to_path_buf()
            )
            .with_permission_mode(Some(dch_config::PermissionMode::ReadOnly))
            .rewrite_metadata()
            .expect("the other instance lands"),
            "the file stood"
        );
        let queued = handle.latest_queued_for(id).expect("the publish waits");
        assert_eq!(
            queued.permission_mode,
            Some(dch_config::PermissionMode::ReadOnly),
            "the file's mode, which the publish's save will keep"
        );
        assert!(
            queued
                .transcript
                .as_ref()
                .is_some_and(|transcript| transcript.messages.iter().any(|message| matches!(message, dch_tui::TuiMessage::User { text, .. } if text == "the queued turn"))),
            "and the queued conversation, the newer one"
        );

        let mut adopted = dch_config::SessionOverlay::new();
        adopted.set(
            "runner.permission_mode",
            toml::Value::String(dch_config::PermissionMode::Interactive.as_str().to_string()),
        );
        let adopted_at = {
            let pending = handle
                .pending
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let Some(WaitingDisplay::Published(snapshot)) = pending
                .display
                .iter()
                .find(|waiting| waiting.session_id() == id)
            else {
                panic!("the publish waits")
            };
            snapshot.saved_at
        };
        handle.retarget(
            id,
            "worker-model",
            None,
            Some(dch_config::PermissionMode::Interactive),
            AdoptedState {
                overlay: adopted,
                history: Vec::new(),
                adopted_at,
                tokens: crate::session::SessionTokens::default(),
                refused: Vec::new(),
                standing: Some(dch_config::PermissionMode::Interactive),
                superseded: false,
                read_through: 0,
            },
        );
        let queued = handle.latest_queued_for(id).expect("the publish waits");
        assert_eq!(
            queued.permission_mode,
            Some(dch_config::PermissionMode::Interactive),
            "a standing flag's mode on the entry's record reads back as the flag's"
        );
    }

    #[test]
    fn a_restamped_entry_s_recall_is_the_list_the_resume_adopted() {
        // A queued publish carries history `[A, B]` with `A, B` as the
        // additions it gained, and the resume adopts `[A, B]`. The rebound
        // entry's recall is reconciled by occurrence — `[A, B]`, the
        // additions not appended again — so a second resume before the save
        // lands reads back the list the first adopted, not every prompt
        // twice.
        let (saver, _dir, id) = worker_saver();
        let handle = TranscriptHandle::handle_without_writer(saver);
        let cell = dch_tui::ComposerHistory::new();
        cell.push("A".to_string());
        cell.push("B".to_string());
        handle.set_history_cell(cell);
        assert!(
            handle.send(
                vec![user("A"), user("B")],
                crate::session::SessionTokens::default(),
            ),
            "the prompts queue a publish"
        );
        let adopted_at = {
            let pending = handle
                .pending
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let Some(WaitingDisplay::Published(snapshot)) = pending
                .display
                .iter()
                .find(|waiting| waiting.session_id() == id)
            else {
                panic!("the publish waits")
            };
            snapshot.saved_at
        };
        let history = vec!["A".to_string(), "B".to_string()];
        handle.retarget(
            id,
            "worker-model",
            None,
            None,
            AdoptedState {
                overlay: dch_config::SessionOverlay::new(),
                history: history.clone(),
                adopted_at,
                tokens: crate::session::SessionTokens::default(),
                refused: Vec::new(),
                standing: None,
                superseded: false,
                read_through: 0,
            },
        );
        let queued = handle.latest_queued_for(id).expect("the publish waits");
        assert_eq!(
            queued.history, history,
            "the list the first resume adopted, every prompt once"
        );
    }

    #[test]
    fn a_restamped_entry_writes_only_what_the_active_write_did_not_land() {
        // The provenance seam end to end: an active settings save carrying
        // `theme=nord` is restamped by a resume, so the entry's saver is a
        // detached copy holding the same mark. The active write lands and
        // acknowledges on its own record; another instance lands
        // `gruvbox`; the restamped entry's save, scheduled again because its
        // saver moved, reads the line's acknowledgement and writes nothing —
        // the file keeps `gruvbox`. When the active write fails instead, the
        // entry's save writes `nord`.
        let (saver, dir, id) = worker_saver();
        crate::session::SessionSaver::with_base_dir(
            id,
            "worker-model".to_string(),
            dir.path().to_path_buf(),
        )
        .settled()
        .save_at(
            &[user("the stored turn")],
            crate::session::SessionTokens::default(),
            chrono::Utc::now(),
        )
        .expect("the file stands");
        let mut nord = dch_config::SessionOverlay::new();
        nord.set("display.theme", toml::Value::String("nord".to_string()));
        let handle = TranscriptHandle::handle_without_writer(saver);
        handle.set_overlay(nord.clone());
        assert!(
            handle.persist_metadata(),
            "the theme queues a settings save"
        );
        let adopted_at = {
            let pending = handle
                .pending
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let Some(WaitingDisplay::Metadata { queued_at, .. }) = pending
                .display
                .iter()
                .find(|waiting| waiting.session_id() == id)
            else {
                panic!("the settings save waits")
            };
            *queued_at
        };
        let active = {
            let pending = handle
                .pending
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let Some(WaitingDisplay::Metadata { saver, .. }) = pending
                .display
                .iter()
                .find(|waiting| waiting.session_id() == id)
            else {
                panic!("the settings save waits")
            };
            std::sync::Arc::clone(saver)
        };
        handle.retarget(
            id,
            "worker-model",
            None,
            None,
            AdoptedState {
                overlay: nord,
                history: Vec::new(),
                adopted_at,
                tokens: crate::session::SessionTokens::default(),
                refused: Vec::new(),
                standing: None,
                superseded: false,
                read_through: 0,
            },
        );
        let restamped = {
            let pending = handle
                .pending
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let Some(WaitingDisplay::Metadata { saver, .. }) = pending
                .display
                .iter()
                .find(|waiting| waiting.session_id() == id)
            else {
                panic!("the restamped entry waits")
            };
            assert!(
                !std::sync::Arc::ptr_eq(saver, &active),
                "the entry's saver is the detached copy"
            );
            std::sync::Arc::clone(saver)
        };
        assert!(
            active.rewrite_metadata().expect("the active write lands"),
            "the file stood"
        );
        let mut gruvbox = dch_config::SessionOverlay::new();
        gruvbox.set("display.theme", toml::Value::String("gruvbox".to_string()));
        assert!(
            crate::session::SessionSaver::with_base_dir(
                id,
                "worker-model".to_string(),
                dir.path().to_path_buf()
            )
            .settled()
            .with_overlay(gruvbox)
            .rewrite_metadata()
            .expect("the other instance lands"),
            "the file stood"
        );
        assert!(
            restamped
                .rewrite_metadata()
                .expect("the restamped save lands"),
            "the file stood"
        );
        let held = crate::session::load_with_meta_in(id, dir.path()).expect("the file");
        assert_eq!(
            held.overlay.get("display.theme"),
            Some(&toml::Value::String("gruvbox".to_string())),
            "the restamped save writes nothing of the landed mark: the other's value stands"
        );
    }

    #[test]
    fn a_flag_named_resume_queues_the_save_that_writes_the_mode() {
        // A session resumed live under `--permission-mode` and left without
        // a turn or a commit: the standing mode is marked on the resumed
        // saver, and the resume queues the settings save that writes it, as
        // the filtered adoption queues its own — so the file carries the
        // flag's mode at the idle exit, and the next resume without a flag
        // finds it. Without a flag nothing is queued: the document's
        // settings stand as the file's own.
        let (saver, dir, id) = worker_saver();
        crate::session::SessionSaver::with_base_dir(
            id,
            "worker-model".to_string(),
            dir.path().to_path_buf(),
        )
        .with_permission_mode(Some(dch_config::PermissionMode::Auto))
        .settled()
        .save_at(
            &[user("the stored turn")],
            crate::session::SessionTokens::default(),
            chrono::Utc::now(),
        )
        .expect("the file stands under the looser mode");
        let handle = TranscriptHandle::handle_without_writer(saver);
        let mut adopted = dch_config::SessionOverlay::new();
        adopted.set(
            "runner.permission_mode",
            toml::Value::String(dch_config::PermissionMode::ReadOnly.as_str().to_string()),
        );
        handle.retarget(
            id,
            "worker-model",
            None,
            Some(dch_config::PermissionMode::ReadOnly),
            AdoptedState {
                overlay: adopted,
                history: Vec::new(),
                adopted_at: chrono::Utc::now(),
                tokens: crate::session::SessionTokens::default(),
                refused: Vec::new(),
                standing: Some(dch_config::PermissionMode::ReadOnly),
                superseded: false,
                read_through: 0,
            },
        );
        let queued = {
            let pending = handle
                .pending
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let Some(WaitingDisplay::Metadata { saver, .. }) = pending
                .display
                .iter()
                .find(|waiting| waiting.session_id() == id)
            else {
                panic!(
                    "the resume queues a settings save, with no turn behind it: {} entries",
                    pending.display.len()
                )
            };
            std::sync::Arc::clone(saver)
        };
        assert!(
            queued.rewrite_metadata().expect("the queued save lands"),
            "the file stood"
        );
        let held = crate::session::load_with_meta_in(id, dir.path()).expect("the file");
        assert_eq!(
            held.permission_mode,
            Some(dch_config::PermissionMode::ReadOnly),
            "the file carries the flag's mode with no turn or commit behind it"
        );

        let (saver, dir, plain) = worker_saver();
        crate::session::SessionSaver::with_base_dir(
            plain,
            "worker-model".to_string(),
            dir.path().to_path_buf(),
        )
        .settled()
        .save_at(
            &[user("the stored turn")],
            crate::session::SessionTokens::default(),
            chrono::Utc::now(),
        )
        .expect("the file stands");
        let handle = TranscriptHandle::handle_without_writer(saver);
        handle.retarget(
            plain,
            "worker-model",
            None,
            None,
            AdoptedState {
                overlay: dch_config::SessionOverlay::new(),
                history: Vec::new(),
                adopted_at: chrono::Utc::now(),
                tokens: crate::session::SessionTokens::default(),
                refused: Vec::new(),
                standing: None,
                superseded: false,
                read_through: 0,
            },
        );
        let pending = handle
            .pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        assert!(
            !pending
                .display
                .iter()
                .any(|waiting| waiting.session_id() == plain),
            "no flag, no filter: nothing is queued, the document stands as the file's own"
        );
    }

    #[test]
    fn a_restamped_entry_whose_marks_the_active_write_landed_is_not_queued_again() {
        // The writer's settle of a restamped entry: the active write lands
        // and acknowledged the marks the copy carries, so the copy is settled
        // through that revision and, with nothing left marked, is not queued
        // again — the replay that would have put a landed mark over a newer
        // value is dropped at the source. A failed active write leaves every
        // mark on the copy, which goes back owed.
        let dir = tempfile::tempdir().expect("sessions tempdir");
        let id = uuid::Uuid::new_v4();
        let mut nord = dch_config::SessionOverlay::new();
        nord.set("display.theme", toml::Value::String("nord".to_string()));
        crate::session::SessionSaver::with_base_dir(
            id,
            "worker-model".to_string(),
            dir.path().to_path_buf(),
        )
        .settled()
        .save_at(
            &[user("the stored turn")],
            crate::session::SessionTokens::default(),
            chrono::Utc::now(),
        )
        .expect("the file stands");
        let active = Arc::new(
            crate::session::SessionSaver::with_base_dir(
                id,
                "worker-model".to_string(),
                dir.path().to_path_buf(),
            )
            .settled()
            .with_overlay(nord.clone()),
        );
        let copy = Arc::new(
            crate::session::SessionSaver::with_base_dir(
                id,
                "worker-model".to_string(),
                dir.path().to_path_buf(),
            )
            .settled()
            .with_pending_of(&active),
        );
        let entry =
            |saver: &Arc<crate::session::SessionSaver>, revision: u64| WaitingDisplay::Metadata {
                settles: None,
                saver: Arc::clone(saver),
                queued_at: chrono::Utc::now(),
                revision,
            };
        assert!(
            active.rewrite_metadata().expect("the active write lands"),
            "the file stood"
        );
        let mut pending = PendingSaves::default();
        pending.in_flight_display.push(entry(&copy, 1));
        pending.settle_display_write(&entry(&active, 1), true);
        assert!(
            pending
                .display
                .iter()
                .all(|waiting| waiting.session_id() != id),
            "nothing left marked on the copy: no replay is queued"
        );

        let active = Arc::new(
            crate::session::SessionSaver::with_base_dir(
                id,
                "worker-model".to_string(),
                dir.path().to_path_buf(),
            )
            .settled()
            .with_title(Some("the failed write's title".to_string())),
        );
        let copy = Arc::new(
            crate::session::SessionSaver::with_base_dir(
                id,
                "worker-model".to_string(),
                dir.path().to_path_buf(),
            )
            .settled()
            .with_pending_of(&active),
        );
        let mut pending = PendingSaves::default();
        pending.in_flight_display.push(entry(&copy, 2));
        pending.settle_display_write(&entry(&active, 2), false);
        assert_eq!(pending.retry.len(), 1, "the restamped copy goes back owed");
        assert!(
            std::sync::Arc::ptr_eq(pending.retry[0].saver(), &copy),
            "the entry as it stands, not the clone the writer captured"
        );
        assert!(
            pending.retry[0].saver().has_pending(),
            "with every mark the failed write carried"
        );
    }

    #[test]
    fn a_landed_write_does_not_settle_a_record_of_another_line() {
        // A resume that refused an entry rebuilds the live saver on a record
        // of its own line — the refused path marked removed, nothing else of
        // the layer — while a full save of the session is in flight; the pin
        // queues that record's envelope behind the copy the adoption made of
        // the write. The write lands without the cleanup, and its revision is
        // a number on another sequence: the settle leaves that record alone.
        // Another instance moves the theme before the envelope's turn; the
        // envelope takes the refused entry out of the file and leaves the
        // theme as that instance saved it.
        let (saver, dir, id) = worker_saver();
        let mut stored = dch_config::SessionOverlay::new();
        stored.set(
            "runner.max_turns",
            toml::Value::String("not-a-number".to_string()),
        );
        stored.set("display.theme", toml::Value::String("dark".to_string()));
        crate::session::SessionSaver::with_base_dir(
            id,
            "worker-model".to_string(),
            dir.path().to_path_buf(),
        )
        .with_overlay(stored.clone())
        .settled()
        .save_at(
            &[user("the stored turn")],
            crate::session::SessionTokens::default(),
            chrono::Utc::now(),
        )
        .expect("the file stands with the refused entry");
        let handle = TranscriptHandle::handle_without_writer(saver);
        let mut local = dch_config::SessionOverlay::new();
        local.set("display.theme", toml::Value::String("dark".to_string()));
        handle.set_overlay(local);
        handle.send(
            vec![user("the turn")],
            crate::session::SessionTokens::default(),
        );
        let attempted = take_as_the_writer(&handle);
        let mut adopted = stored.clone();
        adopted.remove("runner.max_turns");
        let adopted_at = attempted.stamped_at();
        handle.retarget(
            id,
            "worker-model",
            None,
            None,
            AdoptedState {
                overlay: adopted,
                history: Vec::new(),
                adopted_at,
                tokens: crate::session::SessionTokens::default(),
                refused: vec![(
                    vec!["runner".to_string(), "max_turns".to_string()],
                    toml::Value::String("not-a-number".to_string()),
                )],
                standing: None,
                superseded: false,
                read_through: 0,
            },
        );
        let cleanup = {
            let pending = handle
                .pending
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            assert!(
                pending.in_flight_display[0]
                    .saver()
                    .detached_from(attempted.saver()),
                "the adoption restamped the in-flight entry into a detached copy, and the filtered pin left that copy alone"
            );
            pending
                .display
                .iter()
                .find(|waiting| waiting.session_id() == id)
                .map(|waiting| match waiting {
                    WaitingDisplay::Metadata { saver, .. } => std::sync::Arc::clone(saver),
                    WaitingDisplay::Published(_) => {
                        panic!("the cleanup's envelope waits as an envelope alone")
                    }
                })
                .expect("the cleanup's envelope waits")
        };
        let follow_up = settled_as_the_writer(&handle, &attempted);
        assert!(
            attempted.saver().acknowledged_revision() > 0,
            "the write landed a revision on its line, nothing less"
        );
        {
            let pending = handle
                .pending
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            assert!(pending.in_flight_display.is_empty(), "the write settled");
            assert!(
                !pending
                    .display
                    .iter()
                    .any(|waiting| waiting.session_id() == id
                        && waiting.revision() == attempted.revision()),
                "and the entry as it stood is gone: the write carried it"
            );
        }
        let follow_up = follow_up.expect("the pin's envelope waits behind the copy");
        assert!(
            std::sync::Arc::ptr_eq(follow_up.saver(), &cleanup),
            "the settle left it where the pin queued it, on its own line"
        );
        assert!(
            cleanup.has_pending(),
            "a record of another line keeps its marks through a landed number of a different sequence"
        );
        let mut light = dch_config::SessionOverlay::new();
        light.set("display.theme", toml::Value::String("light".to_string()));
        crate::session::SessionSaver::with_base_dir(
            id,
            "worker-model".to_string(),
            dir.path().to_path_buf(),
        )
        .with_overlay(light)
        .rewrite_metadata()
        .expect("another instance's save lands");
        assert!(
            follow_up
                .saver()
                .rewrite_metadata()
                .expect("the cleanup's envelope lands"),
            "the file stood"
        );
        let held = crate::session::load_with_meta_in(id, dir.path()).expect("the file");
        assert!(
            held.overlay.get("runner.max_turns").is_none(),
            "the refused entry leaves the file: {:?}",
            held.overlay.entries()
        );
        assert_eq!(
            held.overlay
                .get("display.theme")
                .and_then(toml::Value::as_str),
            Some("light"),
            "and the file's other entries stand as the file has them: the saver's copy of an earlier read does not go over them"
        );
    }

    #[test]
    fn a_restamped_copy_keeps_its_own_marks_through_the_transfer() {
        // The worker's write carries a pending `nord` at revision 1; a
        // flag-named resume restamps its entry into a copy and marks the
        // standing override on the copy's own record at its own revision 2.
        // The write lands with `nord` and not the standing marks, and
        // acknowledges revision 1 on the line; the copy reads it, bounded by
        // the revision it was taken through, so `nord` goes as landed and the
        // standing marks stand: the settle queues the copy again, as an
        // envelope. Another instance moves the theme before that envelope's
        // turn; its save writes the mode and leaves the newer theme, `nord`
        // not re-applied under the number the write landed.
        let (saver, dir, id) = worker_saver();
        let mut stored = dch_config::SessionOverlay::new();
        stored.set("display.theme", toml::Value::String("dark".to_string()));
        crate::session::SessionSaver::with_base_dir(
            id,
            "worker-model".to_string(),
            dir.path().to_path_buf(),
        )
        .with_overlay(stored)
        .settled()
        .save_at(
            &[user("the stored turn")],
            crate::session::SessionTokens::default(),
            chrono::Utc::now(),
        )
        .expect("the file stands on the old theme");
        let handle = TranscriptHandle::handle_without_writer(saver);
        let mut nord = dch_config::SessionOverlay::new();
        nord.set("display.theme", toml::Value::String("nord".to_string()));
        handle.set_overlay(nord.clone());
        assert!(handle.send(
            vec![user("the turn")],
            crate::session::SessionTokens::default(),
        ));
        let attempted = take_as_the_writer(&handle);
        let adopted_at = attempted.stamped_at();
        let mut flagged = nord.clone();
        flagged.set(
            "runner.permission_mode",
            toml::Value::String(dch_config::PermissionMode::ReadOnly.as_str().to_string()),
        );
        handle.retarget(
            id,
            "worker-model",
            None,
            Some(dch_config::PermissionMode::ReadOnly),
            AdoptedState {
                overlay: flagged,
                history: Vec::new(),
                adopted_at,
                tokens: crate::session::SessionTokens::default(),
                refused: Vec::new(),
                standing: Some(dch_config::PermissionMode::ReadOnly),
                superseded: false,
                read_through: 0,
            },
        );
        let copy = {
            let pending = handle
                .pending
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            assert!(
                pending
                    .display
                    .iter()
                    .all(|waiting| waiting.session_id() != id),
                "the standing marks ride the restamped entry: no second pin"
            );
            assert!(
                pending.in_flight_display[0]
                    .saver()
                    .detached_from(attempted.saver()),
                "the fixture: the in-flight entry is a detached copy of the write's saver"
            );
            let Some(WaitingDisplay::Published(snapshot)) = pending.in_flight_display.first()
            else {
                panic!("the publish is in flight")
            };
            std::sync::Arc::clone(&snapshot.saver)
        };
        let follow_up = settled_as_the_writer(&handle, &attempted);
        assert!(
            attempted.saver().acknowledged_revision() > 0,
            "the write landed a revision on the line, nothing less"
        );
        let follow_up = follow_up.expect(
            "the settle queues the copy's save: its own marks stand above the landed revision",
        );
        assert!(
            std::sync::Arc::ptr_eq(follow_up.saver(), &copy),
            "under the copy itself, the entry the adoption rebuilt"
        );
        let mut light = dch_config::SessionOverlay::new();
        light.set("display.theme", toml::Value::String("light".to_string()));
        crate::session::SessionSaver::with_base_dir(
            id,
            "worker-model".to_string(),
            dir.path().to_path_buf(),
        )
        .with_overlay(light)
        .rewrite_metadata()
        .expect("another instance's save lands");
        assert!(
            follow_up
                .saver()
                .rewrite_metadata()
                .expect("the envelope's save lands"),
            "the file stood"
        );
        let held = crate::session::load_with_meta_in(id, dir.path()).expect("the file");
        assert_eq!(
            held.permission_mode,
            Some(dch_config::PermissionMode::ReadOnly),
            "the standing mode the landed write never carried is written by the envelope the settle queued"
        );
        assert_eq!(
            held.overlay.get("display.theme"),
            Some(&toml::Value::String("light".to_string())),
            "`nord`, landed at the line's number, is not re-applied over another instance's theme"
        );
    }

    #[test]
    fn a_transfer_reaches_no_further_than_the_copy_s_boundary() {
        // The worker's write carries `nord` at revision 1; a flag-named
        // resume restamps its entry into a copy taken through 1, the
        // standing marks at the copy's own revision 2. Before the write
        // reads its record, the original takes a mark of its own at 2 — a
        // model moved under it — and the write lands at 2. The transfer
        // reaches the copy only through 1: `nord` goes, the standing marks
        // at the same number stand, and the envelope the settle queues
        // writes the mode.
        let (saver, dir, id) = worker_saver();
        let handle = TranscriptHandle::handle_without_writer(saver);
        let mut nord = dch_config::SessionOverlay::new();
        nord.set("display.theme", toml::Value::String("nord".to_string()));
        handle.set_overlay(nord.clone());
        assert!(handle.send(
            vec![user("the turn")],
            crate::session::SessionTokens::default(),
        ));
        let attempted = take_as_the_writer(&handle);
        let adopted_at = attempted.stamped_at();
        let mut flagged = nord.clone();
        flagged.set(
            "runner.permission_mode",
            toml::Value::String(dch_config::PermissionMode::ReadOnly.as_str().to_string()),
        );
        handle.retarget(
            id,
            "worker-model",
            None,
            Some(dch_config::PermissionMode::ReadOnly),
            AdoptedState {
                overlay: flagged,
                history: Vec::new(),
                adopted_at,
                tokens: crate::session::SessionTokens::default(),
                refused: Vec::new(),
                standing: Some(dch_config::PermissionMode::ReadOnly),
                superseded: false,
                read_through: 0,
            },
        );
        let moved = attempted
            .saver()
            .with_identity(id, "other-model".to_string());
        assert!(
            moved.has_pending(),
            "the fixture: the original's record marks its model past the copy's boundary"
        );
        let follow_up = settled_as_the_writer(&handle, &attempted);
        assert!(
            attempted.saver().acknowledged_revision() >= 2,
            "the write landed at a revision the copy's own marks share"
        );
        let follow_up = follow_up.expect(
            "the standing marks stand at the number the write reached: the copy is queued again",
        );
        assert!(
            follow_up
                .saver()
                .rewrite_metadata()
                .expect("the envelope's save lands"),
            "the file stood"
        );
        let held = crate::session::load_with_meta_in(id, dir.path()).expect("the file");
        assert_eq!(
            held.permission_mode,
            Some(dch_config::PermissionMode::ReadOnly),
            "the envelope the settle queued writes the standing mode"
        );
    }

    #[test]
    fn a_rebound_save_s_land_settles_the_live_standing_marks() {
        // A flag-named resume restamps a waiting entry into a copy carrying
        // the standing marks beside its own, and pins no live save. The
        // copy's save lands the mode, and the settle acknowledges the live
        // record's standing marks through the revision they reached.
        // Another instance then saves `Interactive`; a local theme commit's
        // live save writes the theme alone, and the file keeps `Interactive`
        // — the live record holds no standing mark by then, where a live
        // save still carrying them writes `ReadOnly` back over it. The
        // running process's mode does not move.
        for queued in [Queued::Published, Queued::Metadata] {
            let (saver, dir, id) = worker_saver();
            let mut stored = dch_config::SessionOverlay::new();
            stored.set("display.theme", toml::Value::String("dark".to_string()));
            crate::session::SessionSaver::with_base_dir(
                id,
                "worker-model".to_string(),
                dir.path().to_path_buf(),
            )
            .with_overlay(stored)
            .settled()
            .save_at(
                &[user("the stored turn")],
                crate::session::SessionTokens::default(),
                chrono::Utc::now(),
            )
            .expect("the file stands on the old theme");
            let handle = TranscriptHandle::handle_without_writer(saver);
            let mut nord = dch_config::SessionOverlay::new();
            nord.set("display.theme", toml::Value::String("nord".to_string()));
            let adopted_at = match queued {
                Queued::Published => {
                    handle.set_overlay(nord.clone());
                    assert!(handle.send(
                        vec![user("the queued turn")],
                        crate::session::SessionTokens::default(),
                    ));
                    let pending = handle
                        .pending
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    let Some(WaitingDisplay::Published(snapshot)) = pending
                        .display
                        .iter()
                        .find(|waiting| waiting.session_id() == id)
                    else {
                        panic!("the publish waits")
                    };
                    snapshot.saved_at
                }
                Queued::Metadata => {
                    handle.set_overlay(nord.clone());
                    assert!(handle.persist_metadata(), "the theme queues a save");
                    let pending = handle
                        .pending
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    let Some(WaitingDisplay::Metadata { queued_at, .. }) = pending
                        .display
                        .iter()
                        .find(|waiting| waiting.session_id() == id)
                    else {
                        panic!("the settings save waits")
                    };
                    *queued_at
                }
            };
            let mut flagged = nord.clone();
            flagged.set(
                "runner.permission_mode",
                toml::Value::String(dch_config::PermissionMode::ReadOnly.as_str().to_string()),
            );
            handle.retarget(
                id,
                "worker-model",
                None,
                Some(dch_config::PermissionMode::ReadOnly),
                AdoptedState {
                    overlay: flagged.clone(),
                    history: Vec::new(),
                    adopted_at,
                    tokens: crate::session::SessionTokens::default(),
                    refused: Vec::new(),
                    standing: Some(dch_config::PermissionMode::ReadOnly),
                    superseded: false,
                    read_through: 0,
                },
            );
            let attempted = take_as_the_writer(&handle);
            assert!(
                settled_as_the_writer(&handle, &attempted).is_none(),
                "{queued:?}: every mark the copy carried landed: nothing is queued again"
            );
            {
                let live = handle
                    .saver
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                assert!(
                    !live.has_pending(),
                    "{queued:?}: the live record's standing marks went as the copy's write landed them"
                );
                assert_eq!(
                    live.permission_mode(),
                    Some(dch_config::PermissionMode::ReadOnly),
                    "{queued:?}: and the running process's mode does not move"
                );
            }
            crate::session::SessionSaver::with_base_dir(
                id,
                "worker-model".to_string(),
                dir.path().to_path_buf(),
            )
            .with_permission_mode(Some(dch_config::PermissionMode::Interactive))
            .rewrite_metadata()
            .expect("another instance's save lands");
            let mut light = flagged;
            light.set("display.theme", toml::Value::String("light".to_string()));
            handle.set_overlay(light);
            assert!(
                handle.persist_metadata(),
                "{queued:?}: the commit queues its save"
            );
            let attempted = take_as_the_writer(&handle);
            assert!(
                settled_as_the_writer(&handle, &attempted).is_none(),
                "{queued:?}: the live save lands and settles"
            );
            let held = crate::session::load_with_meta_in(id, dir.path()).expect("the file");
            assert_eq!(
                held.overlay.get("display.theme"),
                Some(&toml::Value::String("light".to_string())),
                "{queued:?}: the theme commit's save writes the theme"
            );
            assert_eq!(
                held.permission_mode,
                Some(dch_config::PermissionMode::Interactive),
                "{queued:?}: and keeps the mode another instance saved, the live standing marks settled"
            );
        }
    }

    #[test]
    fn a_filtered_flag_named_resume_s_one_save_carries_the_removal_the_theme_and_the_mode() {
        // A resume under `--permission-mode` that refused an entry marks the
        // refused path removed on the live record and the standing marks
        // above it, and its pin queues the live saver's own save in the
        // waiting entry's place, carrying the entry's queued theme. That one
        // save takes the refused entry out of the file with the theme and
        // the mode, and settles the live record whole. Another instance then
        // saves `Interactive`; a local theme commit's live save writes the
        // theme alone and keeps that mode.
        for queued in [Queued::Published, Queued::Metadata] {
            let (saver, dir, id) = worker_saver();
            let mut stored = dch_config::SessionOverlay::new();
            stored.set(
                "runner.max_turns",
                toml::Value::String("not-a-number".to_string()),
            );
            crate::session::SessionSaver::with_base_dir(
                id,
                "worker-model".to_string(),
                dir.path().to_path_buf(),
            )
            .with_overlay(stored)
            .settled()
            .save_at(
                &[user("the stored turn")],
                crate::session::SessionTokens::default(),
                chrono::Utc::now(),
            )
            .expect("the file stands with the refused entry");
            let handle = TranscriptHandle::handle_without_writer(saver);
            let mut nord = dch_config::SessionOverlay::new();
            nord.set("display.theme", toml::Value::String("nord".to_string()));
            let adopted_at = match queued {
                Queued::Published => {
                    handle.set_overlay(nord.clone());
                    assert!(handle.send(
                        vec![user("the queued turn")],
                        crate::session::SessionTokens::default(),
                    ));
                    let pending = handle
                        .pending
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    let Some(WaitingDisplay::Published(snapshot)) = pending
                        .display
                        .iter()
                        .find(|waiting| waiting.session_id() == id)
                    else {
                        panic!("the publish waits")
                    };
                    snapshot.saved_at
                }
                Queued::Metadata => {
                    handle.set_overlay(nord.clone());
                    assert!(handle.persist_metadata(), "the theme queues a save");
                    let pending = handle
                        .pending
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    let Some(WaitingDisplay::Metadata { queued_at, .. }) = pending
                        .display
                        .iter()
                        .find(|waiting| waiting.session_id() == id)
                    else {
                        panic!("the settings save waits")
                    };
                    *queued_at
                }
            };
            let mut flagged = nord;
            flagged.set(
                "runner.permission_mode",
                toml::Value::String(dch_config::PermissionMode::ReadOnly.as_str().to_string()),
            );
            handle.retarget(
                id,
                "worker-model",
                None,
                Some(dch_config::PermissionMode::ReadOnly),
                AdoptedState {
                    overlay: flagged,
                    history: Vec::new(),
                    adopted_at,
                    tokens: crate::session::SessionTokens::default(),
                    refused: vec![(
                        vec!["runner".to_string(), "max_turns".to_string()],
                        toml::Value::String("not-a-number".to_string()),
                    )],
                    standing: Some(dch_config::PermissionMode::ReadOnly),
                    superseded: false,
                    read_through: 0,
                },
            );
            {
                let pending = handle
                    .pending
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                let mine = pending
                    .display
                    .iter()
                    .filter(|waiting| waiting.session_id() == id)
                    .count();
                assert_eq!(mine, 1, "{queued:?}: one save of the session, the pin's");
            }
            let attempted = take_as_the_writer(&handle);
            assert!(
                settled_as_the_writer(&handle, &attempted).is_none(),
                "{queued:?}: the one save lands and settles"
            );
            let held = crate::session::load_with_meta_in(id, dir.path()).expect("the file");
            assert!(
                held.overlay.get("runner.max_turns").is_none(),
                "{queued:?}: the refused entry leaves the file: {:?}",
                held.overlay.entries()
            );
            assert_eq!(
                held.overlay.get("display.theme"),
                Some(&toml::Value::String("nord".to_string())),
                "{queued:?}: with the queued theme the entry carried"
            );
            assert_eq!(
                held.permission_mode,
                Some(dch_config::PermissionMode::ReadOnly),
                "{queued:?}: and the standing mode"
            );
            crate::session::SessionSaver::with_base_dir(
                id,
                "worker-model".to_string(),
                dir.path().to_path_buf(),
            )
            .with_permission_mode(Some(dch_config::PermissionMode::Interactive))
            .rewrite_metadata()
            .expect("another instance's save lands");
            let mut light = dch_config::SessionOverlay::new();
            light.set("display.theme", toml::Value::String("light".to_string()));
            handle.set_overlay(light);
            assert!(
                handle.persist_metadata(),
                "{queued:?}: the commit queues its save"
            );
            let attempted = take_as_the_writer(&handle);
            assert!(
                settled_as_the_writer(&handle, &attempted).is_none(),
                "{queued:?}: the live save lands and settles"
            );
            let held = crate::session::load_with_meta_in(id, dir.path()).expect("the file");
            assert_eq!(
                held.overlay.get("display.theme"),
                Some(&toml::Value::String("light".to_string())),
                "{queued:?}: the theme commit's save writes the theme"
            );
            assert_eq!(
                held.permission_mode,
                Some(dch_config::PermissionMode::Interactive),
                "{queued:?}: and keeps the mode another instance saved, the live record settled by its own write"
            );
        }
    }

    #[test]
    fn a_failed_rebound_write_keeps_the_live_standing_marks_for_the_retry_s_land() {
        // The writer holds an entry in flight when a flag-named resume
        // restamps it into a copy and notes the live record on it. The write
        // fails: the entry as it stands goes back owed, note and all — not
        // the clone the writer captured — and the live record keeps its
        // standing marks, both sets standing until a write lands one. The
        // next arrival puts the owed entry back; its write lands the mode,
        // and the settle acknowledges the live record through the standing
        // marks.
        for queued in [Queued::Published, Queued::Metadata] {
            let (saver, dir, id) = worker_saver();
            let mut stored = dch_config::SessionOverlay::new();
            stored.set("display.theme", toml::Value::String("dark".to_string()));
            crate::session::SessionSaver::with_base_dir(
                id,
                "worker-model".to_string(),
                dir.path().to_path_buf(),
            )
            .with_overlay(stored)
            .settled()
            .save_at(
                &[user("the stored turn")],
                crate::session::SessionTokens::default(),
                chrono::Utc::now(),
            )
            .expect("the file stands on the old theme");
            let handle = TranscriptHandle::handle_without_writer(saver);
            let mut nord = dch_config::SessionOverlay::new();
            nord.set("display.theme", toml::Value::String("nord".to_string()));
            let adopted_at = match queued {
                Queued::Published => {
                    handle.set_overlay(nord.clone());
                    assert!(handle.send(
                        vec![user("the queued turn")],
                        crate::session::SessionTokens::default(),
                    ));
                    let pending = handle
                        .pending
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    let Some(WaitingDisplay::Published(snapshot)) = pending
                        .display
                        .iter()
                        .find(|waiting| waiting.session_id() == id)
                    else {
                        panic!("the publish waits")
                    };
                    snapshot.saved_at
                }
                Queued::Metadata => {
                    handle.set_overlay(nord.clone());
                    assert!(handle.persist_metadata(), "the theme queues a save");
                    let pending = handle
                        .pending
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    let Some(WaitingDisplay::Metadata { queued_at, .. }) = pending
                        .display
                        .iter()
                        .find(|waiting| waiting.session_id() == id)
                    else {
                        panic!("the settings save waits")
                    };
                    *queued_at
                }
            };
            let mut flagged = nord;
            flagged.set(
                "runner.permission_mode",
                toml::Value::String(dch_config::PermissionMode::ReadOnly.as_str().to_string()),
            );
            let attempted = take_as_the_writer(&handle);
            handle.retarget(
                id,
                "worker-model",
                None,
                Some(dch_config::PermissionMode::ReadOnly),
                AdoptedState {
                    overlay: flagged,
                    history: Vec::new(),
                    adopted_at,
                    tokens: crate::session::SessionTokens::default(),
                    refused: Vec::new(),
                    standing: Some(dch_config::PermissionMode::ReadOnly),
                    superseded: false,
                    read_through: 0,
                },
            );
            {
                let mut pending = handle
                    .pending
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                assert!(
                    !std::sync::Arc::ptr_eq(
                        pending.in_flight_display[0].saver(),
                        attempted.saver()
                    ),
                    "{queued:?}: the fixture: the in-flight entry was restamped under the writer"
                );
                pending.settle_display_write(&attempted, false);
                assert_eq!(
                    pending.retry.len(),
                    1,
                    "{queued:?}: the entry goes back owed"
                );
                assert!(
                    pending.retry[0].settles().is_some(),
                    "{queued:?}: with the note the restamp made"
                );
                assert!(
                    !std::sync::Arc::ptr_eq(pending.retry[0].saver(), attempted.saver()),
                    "{queued:?}: the entry as it stands, not the clone the writer captured"
                );
            }
            {
                let live = handle
                    .saver
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                assert!(
                    live.has_pending(),
                    "{queued:?}: a failed write keeps the live standing marks"
                );
            }
            let attempted = {
                let mut pending = handle
                    .pending
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                pending.resettle_retry();
                drop(pending);
                take_as_the_writer(&handle)
            };
            assert!(
                settled_as_the_writer(&handle, &attempted).is_none(),
                "{queued:?}: the retry lands and settles"
            );
            {
                let live = handle
                    .saver
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                assert!(
                    !live.has_pending(),
                    "{queued:?}: the retry's land settles the live standing marks"
                );
            }
            let held = crate::session::load_with_meta_in(id, dir.path()).expect("the file");
            assert_eq!(
                held.permission_mode,
                Some(dch_config::PermissionMode::ReadOnly),
                "{queued:?}: the mode the retry's write landed"
            );
        }
    }

    #[test]
    fn an_owed_entry_restamped_under_a_standing_flag_settles_the_live_marks_when_it_lands() {
        // A's run holds the target; B's publish is owed, and the user
        // resumes B under `--permission-mode`. The retarget's pin touches
        // A's lane, so B's owed publish reaches the adoption still owed and
        // is restamped there: the copy carries the standing marks, and the
        // note of the live record rides it as on a waiting entry. Its save
        // lands the mode, and the settle acknowledges the live record.
        let (saver, dir, _a) = worker_saver();
        let target = uuid::Uuid::new_v4();
        let mut old = dch_config::SessionOverlay::new();
        old.set("display.theme", toml::Value::String("dark".to_string()));
        crate::session::SessionSaver::with_base_dir(
            target,
            "worker-model".to_string(),
            dir.path().to_path_buf(),
        )
        .with_overlay(old)
        .settled()
        .save_at(
            &[user("the stored turn")],
            crate::session::SessionTokens::default(),
            chrono::Utc::now(),
        )
        .expect("B's file stands on the old theme");
        let mut nord = dch_config::SessionOverlay::new();
        nord.set("display.theme", toml::Value::String("nord".to_string()));
        let owed = Arc::new(
            crate::session::SessionSaver::with_base_dir(
                target,
                "worker-model".to_string(),
                dir.path().to_path_buf(),
            )
            .with_overlay(nord.clone()),
        );
        let adopted_at = chrono::Utc::now();
        let handle = TranscriptHandle::handle_without_writer(saver);
        {
            let mut pending = handle
                .pending
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            pending
                .retry
                .push(WaitingDisplay::Published(TranscriptSnapshot {
                    settles: None,
                    messages: vec![user("the owed turn")],
                    tokens: crate::session::SessionTokens::default(),
                    saver: Arc::clone(&owed),
                    saved_at: adopted_at,
                    revision: 1,
                    envelope_revision: 1,
                    retried: false,
                }));
        }
        let mut flagged = nord;
        flagged.set(
            "runner.permission_mode",
            toml::Value::String(dch_config::PermissionMode::ReadOnly.as_str().to_string()),
        );
        handle.retarget(
            target,
            "worker-model",
            None,
            Some(dch_config::PermissionMode::ReadOnly),
            AdoptedState {
                overlay: flagged,
                history: Vec::new(),
                adopted_at,
                tokens: crate::session::SessionTokens::default(),
                refused: Vec::new(),
                standing: Some(dch_config::PermissionMode::ReadOnly),
                superseded: false,
                read_through: 0,
            },
        );
        {
            let pending = handle
                .pending
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            assert!(pending.retry.is_empty(), "the owed entry left the debt");
            let mine: Vec<_> = pending
                .display
                .iter()
                .filter(|waiting| waiting.session_id() == target)
                .collect();
            assert_eq!(mine.len(), 1, "one save of the target: the restamped entry");
            assert!(
                mine[0].settles().is_some(),
                "with the live record noted on it, as on a waiting entry"
            );
        }
        let attempted = take_as_the_writer(&handle);
        assert!(
            settled_as_the_writer(&handle, &attempted).is_none(),
            "every mark the copy carried landed: nothing is queued again"
        );
        {
            let live = handle
                .saver
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            assert!(
                !live.has_pending(),
                "the live record's standing marks went as the copy's write landed them"
            );
        }
        let held = crate::session::load_with_meta_in(target, dir.path()).expect("the file");
        assert_eq!(
            held.permission_mode,
            Some(dch_config::PermissionMode::ReadOnly),
            "the standing mode"
        );
        assert_eq!(
            held.overlay.get("display.theme"),
            Some(&toml::Value::String("nord".to_string())),
            "beside the owed publish's own change"
        );
    }

    #[test]
    fn a_commit_replacing_an_owed_rebound_entry_carries_its_marks() {
        // A live resume restamps a settings save carrying `theme=nord` into
        // a copy on a line of its own, and the copy's write fails: it lies
        // owed, the queued theme on its record alone. A local commit on
        // another key queues the live saver; the owed copy comes back to the
        // queue ahead of the commit's envelope and is replaced by it, the
        // queued theme carried into the live record, and the one save writes
        // both.
        let (saver, dir, id) = worker_saver();
        let mut stored = dch_config::SessionOverlay::new();
        stored.set("display.theme", toml::Value::String("dark".to_string()));
        crate::session::SessionSaver::with_base_dir(
            id,
            "worker-model".to_string(),
            dir.path().to_path_buf(),
        )
        .with_overlay(stored)
        .settled()
        .save_at(
            &[user("the stored turn")],
            crate::session::SessionTokens::default(),
            chrono::Utc::now(),
        )
        .expect("the file stands on the old theme");
        let handle = TranscriptHandle::handle_without_writer(saver);
        let mut nord = dch_config::SessionOverlay::new();
        nord.set("display.theme", toml::Value::String("nord".to_string()));
        handle.set_overlay(nord.clone());
        assert!(handle.persist_metadata(), "the theme queues a save");
        let (queued, adopted_at) = {
            let pending = handle
                .pending
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let Some(WaitingDisplay::Metadata {
                saver: queued,
                queued_at,
                ..
            }) = pending
                .display
                .iter()
                .find(|waiting| waiting.session_id() == id)
            else {
                panic!("the settings save waits")
            };
            (std::sync::Arc::clone(queued), *queued_at)
        };
        handle.retarget(
            id,
            "worker-model",
            None,
            None,
            AdoptedState {
                overlay: nord.clone(),
                history: Vec::new(),
                adopted_at,
                tokens: crate::session::SessionTokens::default(),
                refused: Vec::new(),
                standing: None,
                superseded: false,
                read_through: 0,
            },
        );
        let attempted = take_as_the_writer(&handle);
        {
            let mut pending = handle
                .pending
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            pending.settle_display_write(&attempted, false);
            assert_eq!(pending.retry.len(), 1, "the copy's write lies owed");
            assert!(
                pending.retry[0].saver().detached_from(&queued),
                "the fixture: the owed entry is a copy, taken from the queued saver's line"
            );
            assert!(
                !std::sync::Arc::ptr_eq(pending.retry[0].saver(), &queued),
                "and a record of its own, not the queued saver's"
            );
        }
        let mut committed = nord;
        committed.set(
            "display.statusline",
            toml::Value::String("short".to_string()),
        );
        handle.set_overlay(committed);
        assert!(handle.persist_metadata(), "the commit queues its save");
        let saver = {
            let pending = handle
                .pending
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let mine = pending
                .display
                .iter()
                .filter(|waiting| waiting.session_id() == id)
                .count();
            assert_eq!(mine, 1, "one save of the session: the commit's envelope");
            let Some(WaitingDisplay::Metadata { saver, .. }) = pending
                .display
                .iter()
                .find(|waiting| waiting.session_id() == id)
            else {
                panic!("the settings save waits")
            };
            std::sync::Arc::clone(saver)
        };
        assert!(
            saver.rewrite_metadata().expect("the save lands"),
            "the file stood"
        );
        let held = crate::session::load_with_meta_in(id, dir.path()).expect("the file");
        assert_eq!(
            held.overlay.get("display.theme"),
            Some(&toml::Value::String("nord".to_string())),
            "the owed entry's queued theme rides the commit's save"
        );
        assert_eq!(
            held.overlay.get("display.statusline"),
            Some(&toml::Value::String("short".to_string())),
            "with the commit's own key"
        );
    }

    #[test]
    fn a_publish_replacing_a_rebound_entry_carries_its_adopted_setting() {
        // `theme=nord` is accepted for the session and queued, unsaved; a
        // live resume restamps the waiting entry into a copy on a line of
        // its own, the live record settled and marking nothing of the
        // theme. A turn is published before the writer saves it: the
        // publish replaces the waiting copy and carries its mark — the
        // adopted theme, on the copy's record alone — into the snapshot's
        // saver, so the transcript save lands `nord` beside the new rows.
        let (saver, dir, id) = worker_saver();
        let mut stored = dch_config::SessionOverlay::new();
        stored.set("display.theme", toml::Value::String("dark".to_string()));
        crate::session::SessionSaver::with_base_dir(
            id,
            "worker-model".to_string(),
            dir.path().to_path_buf(),
        )
        .with_overlay(stored)
        .settled()
        .save_at(
            &[user("the stored turn")],
            crate::session::SessionTokens::default(),
            chrono::Utc::now(),
        )
        .expect("the file stands on the old theme");
        let handle = TranscriptHandle::handle_without_writer(saver);
        let mut nord = dch_config::SessionOverlay::new();
        nord.set("display.theme", toml::Value::String("nord".to_string()));
        handle.set_overlay(nord.clone());
        assert!(handle.persist_metadata(), "the theme queues a save");
        let adopted_at = {
            let pending = handle
                .pending
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let Some(WaitingDisplay::Metadata { queued_at, .. }) = pending
                .display
                .iter()
                .find(|waiting| waiting.session_id() == id)
            else {
                panic!("the settings save waits")
            };
            *queued_at
        };
        handle.retarget(
            id,
            "worker-model",
            None,
            None,
            AdoptedState {
                overlay: nord,
                history: Vec::new(),
                adopted_at,
                tokens: crate::session::SessionTokens::default(),
                refused: Vec::new(),
                standing: None,
                superseded: false,
                read_through: 0,
            },
        );
        assert!(
            !handle
                .saver
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .has_pending(),
            "the fixture: the live record marks nothing; the theme rides the copy"
        );
        assert!(handle.send(
            vec![user("the new turn")],
            crate::session::SessionTokens::default(),
        ));
        let attempted = take_as_the_writer(&handle);
        assert!(
            settled_as_the_writer(&handle, &attempted).is_none(),
            "the publish lands and settles"
        );
        let held = crate::session::load_with_meta_in(id, dir.path()).expect("the file");
        assert!(
            held
                .messages
                .iter()
                .any(|message| matches!(message, dch_tui::TuiMessage::User { text, .. } if text == "the new turn")),
            "the publish's own rows"
        );
        assert_eq!(
            held.overlay.get("display.theme"),
            Some(&toml::Value::String("nord".to_string())),
            "beside the adopted theme the replaced copy carried"
        );
    }

    #[test]
    fn a_write_started_before_the_resume_settles_no_standing_mark_it_never_carried() {
        // A metadata write is in flight — the theme the session accepted —
        // when a resume that refused an entry and runs under a flag rebuilds
        // the live saver: the refused path marked removed, the standing mode
        // marked above it, the in-flight entry restamped, and the live
        // record's envelope pinned behind it. The worker's write lands the
        // theme alone; it carried neither of the resume's marks, so the
        // settle leaves the live record alone and the envelope pinned writes
        // them — the refused key leaves the file and the mode reaches disk
        // with that write, not before.
        let (saver, dir, id) = worker_saver();
        let mut stored = dch_config::SessionOverlay::new();
        stored.set(
            "runner.max_turns",
            toml::Value::String("not-a-number".to_string()),
        );
        crate::session::SessionSaver::with_base_dir(
            id,
            "worker-model".to_string(),
            dir.path().to_path_buf(),
        )
        .with_overlay(stored.clone())
        .settled()
        .save_at(
            &[user("the stored turn")],
            crate::session::SessionTokens::default(),
            chrono::Utc::now(),
        )
        .expect("the file stands with the refused entry");
        let handle = TranscriptHandle::handle_without_writer(saver);
        let mut nord = dch_config::SessionOverlay::new();
        nord.set("display.theme", toml::Value::String("nord".to_string()));
        handle.set_overlay(nord.clone());
        assert!(handle.persist_metadata(), "the theme queues a save");
        let attempted = take_as_the_writer(&handle);
        let adopted_at = attempted.stamped_at();
        let mut adopted = stored;
        adopted.remove("runner.max_turns");
        adopted.set(
            "runner.permission_mode",
            toml::Value::String(dch_config::PermissionMode::ReadOnly.as_str().to_string()),
        );
        handle.retarget(
            id,
            "worker-model",
            None,
            Some(dch_config::PermissionMode::ReadOnly),
            AdoptedState {
                overlay: adopted,
                history: Vec::new(),
                adopted_at,
                tokens: crate::session::SessionTokens::default(),
                refused: vec![(
                    vec!["runner".to_string(), "max_turns".to_string()],
                    toml::Value::String("not-a-number".to_string()),
                )],
                standing: Some(dch_config::PermissionMode::ReadOnly),
                superseded: false,
                read_through: 0,
            },
        );
        let envelope = {
            let mut pending = handle
                .pending
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            assert!(
                !std::sync::Arc::ptr_eq(pending.in_flight_display[0].saver(), attempted.saver()),
                "the fixture: the in-flight entry was restamped under the writer"
            );
            attempted
                .saver()
                .rewrite_metadata()
                .expect("the worker's write lands");
            pending.settle_display_write(&attempted, true);
            let mine: Vec<_> = pending
                .display
                .iter()
                .filter(|waiting| waiting.session_id() == id)
                .collect();
            assert_eq!(
                mine.len(),
                1,
                "the copy is not queued again: the pinned envelope stands newer"
            );
            let Some(WaitingDisplay::Metadata { saver, .. }) = pending
                .display
                .iter()
                .find(|waiting| waiting.session_id() == id)
            else {
                panic!("the pinned entry is the live record's envelope")
            };
            std::sync::Arc::clone(saver)
        };
        {
            let live = handle
                .saver
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            assert!(
                live.has_pending(),
                "the write carried none of the resume's marks: the live record keeps them all"
            );
        }
        let held = crate::session::load_with_meta_in(id, dir.path()).expect("the file");
        assert_eq!(
            held.overlay.get("display.theme"),
            Some(&toml::Value::String("nord".to_string())),
            "the worker's write landed the theme it carried"
        );
        assert!(
            held.overlay.contains("runner.max_turns"),
            "and not the removal: the refused entry stands until a write carries it"
        );
        assert_eq!(held.permission_mode, None, "nor the standing mode");
        assert!(
            envelope
                .rewrite_metadata()
                .expect("the pinned envelope lands"),
            "the file stood"
        );
        let held = crate::session::load_with_meta_in(id, dir.path()).expect("the file");
        assert!(
            !held.overlay.contains("runner.max_turns"),
            "the refused entry leaves the file with the write that carries its removal: {:?}",
            held.overlay.entries()
        );
        assert_eq!(
            held.permission_mode,
            Some(dch_config::PermissionMode::ReadOnly),
            "and the standing mode reaches disk with it"
        );
    }

    #[test]
    fn a_copy_queued_again_keeps_the_note_for_its_own_envelope_s_land() {
        // The worker holds an entry in flight when a flag-named resume
        // restamps it into a copy and notes the live record on it. The
        // worker's write lands the clone it captured — none of the resume's
        // marks — so the settle leaves the live record alone and queues the
        // copy again, the note riding the envelope it is queued as. That
        // envelope's write carries the standing marks, and its settle
        // acknowledges the live record through them.
        let (saver, dir, id) = worker_saver();
        let mut stored = dch_config::SessionOverlay::new();
        stored.set("display.theme", toml::Value::String("dark".to_string()));
        crate::session::SessionSaver::with_base_dir(
            id,
            "worker-model".to_string(),
            dir.path().to_path_buf(),
        )
        .with_overlay(stored)
        .settled()
        .save_at(
            &[user("the stored turn")],
            crate::session::SessionTokens::default(),
            chrono::Utc::now(),
        )
        .expect("the file stands on the old theme");
        let handle = TranscriptHandle::handle_without_writer(saver);
        let mut nord = dch_config::SessionOverlay::new();
        nord.set("display.theme", toml::Value::String("nord".to_string()));
        handle.set_overlay(nord.clone());
        assert!(handle.persist_metadata(), "the theme queues a save");
        let attempted = take_as_the_writer(&handle);
        let adopted_at = attempted.stamped_at();
        let mut flagged = nord;
        flagged.set(
            "runner.permission_mode",
            toml::Value::String(dch_config::PermissionMode::ReadOnly.as_str().to_string()),
        );
        handle.retarget(
            id,
            "worker-model",
            None,
            Some(dch_config::PermissionMode::ReadOnly),
            AdoptedState {
                overlay: flagged,
                history: Vec::new(),
                adopted_at,
                tokens: crate::session::SessionTokens::default(),
                refused: Vec::new(),
                standing: Some(dch_config::PermissionMode::ReadOnly),
                superseded: false,
                read_through: 0,
            },
        );
        let follow_up = settled_as_the_writer(&handle, &attempted);
        {
            let live = handle
                .saver
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            assert!(
                live.has_pending(),
                "the worker's write carried none of the resume's marks: the live record keeps them"
            );
        }
        let follow_up = follow_up.expect("the copy is queued again: its standing marks remain");
        assert!(
            follow_up.settles().is_some(),
            "with the note riding the envelope it is queued as"
        );
        handle
            .pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .display
            .push(follow_up);
        let attempted = take_as_the_writer(&handle);
        assert!(
            settled_as_the_writer(&handle, &attempted).is_none(),
            "the envelope lands and settles"
        );
        {
            let live = handle
                .saver
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            assert!(
                !live.has_pending(),
                "the envelope's land settles the live record through the standing marks"
            );
        }
        let held = crate::session::load_with_meta_in(id, dir.path()).expect("the file");
        assert_eq!(
            held.permission_mode,
            Some(dch_config::PermissionMode::ReadOnly),
            "the standing mode the envelope's write carried"
        );
    }

    #[test]
    fn a_live_resume_marks_the_run_s_working_directory() {
        // The session's file names `/repo/a`; the run holds the saver the
        // launch built under `/repo/b`, and the user resumes the session
        // live. The saver the retarget builds marks the run's directory
        // after settling, so the next publish moves the file's working
        // directory to the one the runner uses.
        let (_saver, dir, id) = worker_saver();
        let saver = Arc::new(
            crate::session::SessionSaver::with_base_dir(
                id,
                "worker-model".to_string(),
                dir.path().to_path_buf(),
            )
            .with_workdir(std::path::Path::new("/repo/b")),
        );
        crate::session::SessionSaver::with_base_dir(
            id,
            "worker-model".to_string(),
            dir.path().to_path_buf(),
        )
        .with_workdir(std::path::Path::new("/repo/a"))
        .save_at(
            &[user("the stored turn")],
            crate::session::SessionTokens::default(),
            chrono::Utc::now(),
        )
        .expect("the file stands under the old directory");
        let handle = TranscriptHandle::handle_without_writer(saver);
        handle.retarget(
            id,
            "worker-model",
            None,
            None,
            AdoptedState {
                overlay: dch_config::SessionOverlay::new(),
                history: Vec::new(),
                adopted_at: chrono::Utc::now(),
                tokens: crate::session::SessionTokens::default(),
                refused: Vec::new(),
                standing: None,
                superseded: false,
                read_through: 0,
            },
        );
        assert!(handle.send(
            vec![user("the resumed turn")],
            crate::session::SessionTokens::default(),
        ));
        let attempted = take_as_the_writer(&handle);
        assert!(
            settled_as_the_writer(&handle, &attempted).is_none(),
            "the publish lands and settles"
        );
        let written: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(dir.path().join(id.to_string()).join("session.json"))
                .expect("the file reads"),
        )
        .expect("the file parses");
        assert_eq!(
            written["workdir"],
            serde_json::json!("/repo/b"),
            "the run's working directory, not the file's old one"
        );
    }

    #[test]
    fn a_publish_carries_an_in_flight_copy_s_preset_and_its_failure_costs_nothing() {
        // A settings save carrying the session's preset selection is in
        // flight when a live resume adopts it: the entry is restamped into a
        // copy holding the preset on a line of its own, the live record
        // settled. A turn is published before the writer's write lands, so
        // the publish reads the in-flight copy and carries the preset; the
        // copy's write then fails and lies owed under a newer publish. The
        // file ends with the adopted preset beside the new rows: the copy's
        // failure costs nothing.
        let (saver, dir, id) = worker_saver();
        let mut stored = dch_config::SessionOverlay::new();
        stored.set("permissions.preset", toml::Value::String("old".to_string()));
        crate::session::SessionSaver::with_base_dir(
            id,
            "worker-model".to_string(),
            dir.path().to_path_buf(),
        )
        .with_overlay(stored)
        .settled()
        .save_at(
            &[user("the stored turn")],
            crate::session::SessionTokens::default(),
            chrono::Utc::now(),
        )
        .expect("the file stands on the old preset");
        let handle = TranscriptHandle::handle_without_writer(saver);
        let mut work = dch_config::SessionOverlay::new();
        work.set(
            "permissions.preset",
            toml::Value::String("work".to_string()),
        );
        handle.set_overlay(work.clone());
        assert!(handle.persist_metadata(), "the preset queues a save");
        let attempted = take_as_the_writer(&handle);
        let adopted_at = attempted.stamped_at();
        handle.retarget(
            id,
            "worker-model",
            None,
            None,
            AdoptedState {
                overlay: work,
                history: Vec::new(),
                adopted_at,
                tokens: crate::session::SessionTokens::default(),
                refused: Vec::new(),
                standing: None,
                superseded: false,
                read_through: 0,
            },
        );
        assert!(handle.send(
            vec![user("the new turn")],
            crate::session::SessionTokens::default(),
        ));
        {
            let mut pending = handle
                .pending
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            pending.settle_display_write(&attempted, false);
            assert_eq!(pending.retry.len(), 1, "the copy's write lies owed");
        }
        let attempted = take_as_the_writer(&handle);
        assert!(
            settled_as_the_writer(&handle, &attempted).is_none(),
            "the publish lands and settles"
        );
        let held = crate::session::load_with_meta_in(id, dir.path()).expect("the file");
        assert_eq!(
            held.overlay.get("permissions.preset"),
            Some(&toml::Value::String("work".to_string())),
            "the adopted preset rides the publish that read the in-flight copy"
        );
        assert!(
            held.messages.iter().any(|message| matches!(message, dch_tui::TuiMessage::User { text, .. } if text == "the new turn")),
            "beside the new rows"
        );
    }

    #[test]
    fn a_carried_mark_goes_as_landed_when_its_own_line_lands_it() {
        // A settings save carrying `nord` is in flight on the live record,
        // and a later commit queues another on the same record. A live
        // resume restamps the waiting one into a copy sharing the in-flight
        // save's line; the live record, settled, marks nothing of the theme.
        // A publish reads the copy and carries `nord` into the live record
        // with its provenance. The in-flight write lands `nord` and
        // acknowledges the line; another instance then saves `gruvbox`. The
        // publish, its carried mark gone as landed, writes its rows alone
        // and `gruvbox` stands.
        let (saver, dir, id) = worker_saver();
        let mut stored = dch_config::SessionOverlay::new();
        stored.set("display.theme", toml::Value::String("dark".to_string()));
        crate::session::SessionSaver::with_base_dir(
            id,
            "worker-model".to_string(),
            dir.path().to_path_buf(),
        )
        .with_overlay(stored)
        .settled()
        .save_at(
            &[user("the stored turn")],
            crate::session::SessionTokens::default(),
            chrono::Utc::now(),
        )
        .expect("the file stands on the old theme");
        let handle = TranscriptHandle::handle_without_writer(saver);
        let mut nord = dch_config::SessionOverlay::new();
        nord.set("display.theme", toml::Value::String("nord".to_string()));
        handle.set_overlay(nord.clone());
        assert!(handle.persist_metadata(), "the first settings save queues");
        let first = take_as_the_writer(&handle);
        let mut again = nord.clone();
        again.set(
            "display.statusline",
            toml::Value::String("short".to_string()),
        );
        handle.set_overlay(again);
        assert!(handle.persist_metadata(), "the later commit queues another");
        let adopted_at = {
            let pending = handle
                .pending
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let Some(WaitingDisplay::Metadata { queued_at, .. }) = pending
                .display
                .iter()
                .find(|waiting| waiting.session_id() == id)
            else {
                panic!("the later save waits")
            };
            *queued_at
        };
        handle.retarget(
            id,
            "worker-model",
            None,
            None,
            AdoptedState {
                overlay: nord,
                history: Vec::new(),
                adopted_at,
                tokens: crate::session::SessionTokens::default(),
                refused: Vec::new(),
                standing: None,
                superseded: false,
                read_through: 0,
            },
        );
        assert!(handle.send(
            vec![user("the new turn")],
            crate::session::SessionTokens::default(),
        ));
        assert!(
            first
                .saver()
                .rewrite_metadata()
                .expect("the in-flight write lands"),
            "the file stood"
        );
        {
            let mut pending = handle
                .pending
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            assert!(
                std::sync::Arc::ptr_eq(pending.in_flight_display[0].saver(), first.saver()),
                "the fixture: the in-flight entry was not the one restamped"
            );
            pending.settle_display_write(&first, true);
        }
        let mut gruvbox = dch_config::SessionOverlay::new();
        gruvbox.set("display.theme", toml::Value::String("gruvbox".to_string()));
        crate::session::SessionSaver::with_base_dir(
            id,
            "worker-model".to_string(),
            dir.path().to_path_buf(),
        )
        .with_overlay(gruvbox)
        .rewrite_metadata()
        .expect("another instance's save lands");
        let attempted = take_as_the_writer(&handle);
        assert!(
            settled_as_the_writer(&handle, &attempted).is_none(),
            "the publish lands and settles"
        );
        let held = crate::session::load_with_meta_in(id, dir.path()).expect("the file");
        assert_eq!(
            held.overlay.get("display.theme"),
            Some(&toml::Value::String("gruvbox".to_string())),
            "the carried nord went as its own line landed it: the publish writes no theme over another instance's"
        );
        assert!(
            held.messages.iter().any(|message| matches!(message, dch_tui::TuiMessage::User { text, .. } if text == "the new turn")),
            "and the publish's rows"
        );
    }

    #[test]
    fn a_carried_mark_stands_for_the_publish_when_its_own_line_fails_to_land_it() {
        // The same, with the in-flight write failing instead: the carried
        // mark's line never lands it, so the publish writes `nord` — the
        // setting reaches disk once, by the write that carries it.
        let (saver, dir, id) = worker_saver();
        let mut stored = dch_config::SessionOverlay::new();
        stored.set("display.theme", toml::Value::String("dark".to_string()));
        crate::session::SessionSaver::with_base_dir(
            id,
            "worker-model".to_string(),
            dir.path().to_path_buf(),
        )
        .with_overlay(stored)
        .settled()
        .save_at(
            &[user("the stored turn")],
            crate::session::SessionTokens::default(),
            chrono::Utc::now(),
        )
        .expect("the file stands on the old theme");
        let handle = TranscriptHandle::handle_without_writer(saver);
        let mut nord = dch_config::SessionOverlay::new();
        nord.set("display.theme", toml::Value::String("nord".to_string()));
        handle.set_overlay(nord.clone());
        assert!(handle.persist_metadata(), "the first settings save queues");
        let first = take_as_the_writer(&handle);
        let mut again = nord.clone();
        again.set(
            "display.statusline",
            toml::Value::String("short".to_string()),
        );
        handle.set_overlay(again);
        assert!(handle.persist_metadata(), "the later commit queues another");
        let adopted_at = {
            let pending = handle
                .pending
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let Some(WaitingDisplay::Metadata { queued_at, .. }) = pending
                .display
                .iter()
                .find(|waiting| waiting.session_id() == id)
            else {
                panic!("the later save waits")
            };
            *queued_at
        };
        handle.retarget(
            id,
            "worker-model",
            None,
            None,
            AdoptedState {
                overlay: nord,
                history: Vec::new(),
                adopted_at,
                tokens: crate::session::SessionTokens::default(),
                refused: Vec::new(),
                standing: None,
                superseded: false,
                read_through: 0,
            },
        );
        assert!(handle.send(
            vec![user("the new turn")],
            crate::session::SessionTokens::default(),
        ));
        {
            let mut pending = handle
                .pending
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            pending.settle_display_write(&first, false);
            assert_eq!(pending.retry.len(), 1, "the in-flight write lies owed");
        }
        let attempted = take_as_the_writer(&handle);
        assert!(
            settled_as_the_writer(&handle, &attempted).is_none(),
            "the publish lands and settles"
        );
        let held = crate::session::load_with_meta_in(id, dir.path()).expect("the file");
        assert_eq!(
            held.overlay.get("display.theme"),
            Some(&toml::Value::String("nord".to_string())),
            "the carried mark stands for the publish: its own line never landed it"
        );
    }

    #[test]
    fn a_commit_s_envelope_carries_an_in_flight_copy_s_preset() {
        // The same with a commit in place of the publish: its envelope reads
        // the in-flight copy and carries the preset, the copy's write fails,
        // and the envelope's save lands the preset beside the commit's key.
        let (saver, dir, id) = worker_saver();
        let mut stored = dch_config::SessionOverlay::new();
        stored.set("permissions.preset", toml::Value::String("old".to_string()));
        crate::session::SessionSaver::with_base_dir(
            id,
            "worker-model".to_string(),
            dir.path().to_path_buf(),
        )
        .with_overlay(stored)
        .settled()
        .save_at(
            &[user("the stored turn")],
            crate::session::SessionTokens::default(),
            chrono::Utc::now(),
        )
        .expect("the file stands on the old preset");
        let handle = TranscriptHandle::handle_without_writer(saver);
        let mut work = dch_config::SessionOverlay::new();
        work.set(
            "permissions.preset",
            toml::Value::String("work".to_string()),
        );
        handle.set_overlay(work.clone());
        assert!(handle.persist_metadata(), "the preset queues a save");
        let attempted = take_as_the_writer(&handle);
        let adopted_at = attempted.stamped_at();
        handle.retarget(
            id,
            "worker-model",
            None,
            None,
            AdoptedState {
                overlay: work.clone(),
                history: Vec::new(),
                adopted_at,
                tokens: crate::session::SessionTokens::default(),
                refused: Vec::new(),
                standing: None,
                superseded: false,
                read_through: 0,
            },
        );
        let mut committed = work;
        committed.set(
            "display.statusline",
            toml::Value::String("short".to_string()),
        );
        handle.set_overlay(committed);
        assert!(handle.persist_metadata(), "the commit queues its envelope");
        {
            let mut pending = handle
                .pending
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            pending.settle_display_write(&attempted, false);
            assert_eq!(pending.retry.len(), 1, "the copy's write lies owed");
        }
        let attempted = take_as_the_writer(&handle);
        assert!(
            settled_as_the_writer(&handle, &attempted).is_none(),
            "the envelope lands and settles"
        );
        let held = crate::session::load_with_meta_in(id, dir.path()).expect("the file");
        assert_eq!(
            held.overlay.get("permissions.preset"),
            Some(&toml::Value::String("work".to_string())),
            "the adopted preset rides the envelope that read the in-flight copy"
        );
        assert_eq!(
            held.overlay.get("display.statusline"),
            Some(&toml::Value::String("short".to_string())),
            "beside the commit's own key"
        );
    }

    #[test]
    fn a_later_local_word_on_a_carried_key_stands_when_the_source_lands() {
        // A publish carries `nord` from an in-flight copy with its
        // provenance, and a local commit then sets the theme again, to
        // `light`, before the copy's write lands. The copy's write lands
        // `nord` on its own line; the carried mark has been superseded by
        // the local word, which stands: another instance's `gruvbox` is
        // written over by `light`, never kept as if nothing were owed.
        let (saver, dir, id) = worker_saver();
        let mut stored = dch_config::SessionOverlay::new();
        stored.set("display.theme", toml::Value::String("dark".to_string()));
        crate::session::SessionSaver::with_base_dir(
            id,
            "worker-model".to_string(),
            dir.path().to_path_buf(),
        )
        .with_overlay(stored)
        .settled()
        .save_at(
            &[user("the stored turn")],
            crate::session::SessionTokens::default(),
            chrono::Utc::now(),
        )
        .expect("the file stands on the old theme");
        let handle = TranscriptHandle::handle_without_writer(saver);
        let mut nord = dch_config::SessionOverlay::new();
        nord.set("display.theme", toml::Value::String("nord".to_string()));
        handle.set_overlay(nord.clone());
        assert!(handle.persist_metadata(), "the first settings save queues");
        let first = take_as_the_writer(&handle);
        let mut again = nord.clone();
        again.set(
            "display.statusline",
            toml::Value::String("short".to_string()),
        );
        handle.set_overlay(again);
        assert!(handle.persist_metadata(), "the later commit queues another");
        let adopted_at = {
            let pending = handle
                .pending
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let Some(WaitingDisplay::Metadata { queued_at, .. }) = pending
                .display
                .iter()
                .find(|waiting| waiting.session_id() == id)
            else {
                panic!("the later save waits")
            };
            *queued_at
        };
        handle.retarget(
            id,
            "worker-model",
            None,
            None,
            AdoptedState {
                overlay: nord.clone(),
                history: Vec::new(),
                adopted_at,
                tokens: crate::session::SessionTokens::default(),
                refused: Vec::new(),
                standing: None,
                superseded: false,
                read_through: 0,
            },
        );
        assert!(handle.send(
            vec![user("the new turn")],
            crate::session::SessionTokens::default(),
        ));
        let mut light = nord;
        light.set("display.theme", toml::Value::String("light".to_string()));
        handle.set_overlay(light);
        assert!(
            handle.persist_metadata(),
            "the local word queues its envelope"
        );
        assert!(
            first
                .saver()
                .rewrite_metadata()
                .expect("the in-flight write lands"),
            "the file stood"
        );
        {
            let mut pending = handle
                .pending
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            assert!(
                std::sync::Arc::ptr_eq(pending.in_flight_display[0].saver(), first.saver()),
                "the fixture: the in-flight entry was not the one restamped"
            );
            pending.settle_display_write(&first, true);
        }
        let mut gruvbox = dch_config::SessionOverlay::new();
        gruvbox.set("display.theme", toml::Value::String("gruvbox".to_string()));
        crate::session::SessionSaver::with_base_dir(
            id,
            "worker-model".to_string(),
            dir.path().to_path_buf(),
        )
        .with_overlay(gruvbox)
        .rewrite_metadata()
        .expect("another instance's save lands");
        let attempted = take_as_the_writer(&handle);
        assert!(
            settled_as_the_writer(&handle, &attempted).is_none(),
            "the publish under the local word lands and settles"
        );
        let held = crate::session::load_with_meta_in(id, dir.path()).expect("the file");
        assert_eq!(
            held.overlay.get("display.theme"),
            Some(&toml::Value::String("light".to_string())),
            "the later local word stands: the source landing the carried mark takes back only the mark it carried"
        );
    }

    #[test]
    fn a_recarried_mark_keeps_its_line_through_a_second_resume() {
        // The reviewer's six steps, through two resumes. A settings save W
        // carrying `nord` is in flight, and a later commit queues another; a
        // first resume restamps the waiting one into a copy on W's line. A
        // commit pins the live saver, and its carry from the copy brings
        // `nord` across with W's line; a second resume restamps that envelope
        // into a copy of the live record, and a further commit carries `nord`
        // from it again — the note still naming W's line, not the live
        // record's. W lands, another instance saves `gruvbox`, and the last
        // envelope's save leaves it alone.
        let (saver, dir, id) = worker_saver();
        let mut stored = dch_config::SessionOverlay::new();
        stored.set("display.theme", toml::Value::String("dark".to_string()));
        crate::session::SessionSaver::with_base_dir(
            id,
            "worker-model".to_string(),
            dir.path().to_path_buf(),
        )
        .with_overlay(stored)
        .settled()
        .save_at(
            &[user("the stored turn")],
            crate::session::SessionTokens::default(),
            chrono::Utc::now(),
        )
        .expect("the file stands on the old theme");
        let handle = TranscriptHandle::handle_without_writer(saver);
        let mut nord = dch_config::SessionOverlay::new();
        nord.set("display.theme", toml::Value::String("nord".to_string()));
        handle.set_overlay(nord.clone());
        assert!(handle.persist_metadata(), "W queues");
        let first = take_as_the_writer(&handle);
        let mut layer = nord;
        layer.set(
            "display.statusline",
            toml::Value::String("short".to_string()),
        );
        handle.set_overlay(layer.clone());
        assert!(handle.persist_metadata(), "the later commit queues another");
        let adopted_at = queued_at_of(&handle, id);
        handle.retarget(
            id,
            "worker-model",
            None,
            None,
            AdoptedState {
                overlay: layer.clone(),
                history: Vec::new(),
                adopted_at,
                tokens: crate::session::SessionTokens::default(),
                refused: Vec::new(),
                standing: None,
                superseded: false,
                read_through: 0,
            },
        );
        layer.set("display.border", toml::Value::String("thin".to_string()));
        handle.set_overlay(layer.clone());
        assert!(
            handle.persist_metadata(),
            "the first commit pins the live saver"
        );
        let adopted_at = queued_at_of(&handle, id);
        handle.retarget(
            id,
            "worker-model",
            None,
            None,
            AdoptedState {
                overlay: layer.clone(),
                history: Vec::new(),
                adopted_at,
                tokens: crate::session::SessionTokens::default(),
                refused: Vec::new(),
                standing: None,
                superseded: false,
                read_through: 0,
            },
        );
        layer.set("display.margin", toml::Value::String("none".to_string()));
        handle.set_overlay(layer);
        assert!(handle.persist_metadata(), "the second commit carries again");
        assert!(
            first.saver().rewrite_metadata().expect("W lands"),
            "the file stood"
        );
        {
            let mut pending = handle
                .pending
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            pending.settle_display_write(&first, true);
        }
        let mut gruvbox = dch_config::SessionOverlay::new();
        gruvbox.set("display.theme", toml::Value::String("gruvbox".to_string()));
        crate::session::SessionSaver::with_base_dir(
            id,
            "worker-model".to_string(),
            dir.path().to_path_buf(),
        )
        .with_overlay(gruvbox)
        .rewrite_metadata()
        .expect("another instance's save lands");
        let attempted = take_as_the_writer(&handle);
        assert!(
            settled_as_the_writer(&handle, &attempted).is_none(),
            "the last envelope lands and settles"
        );
        let held = crate::session::load_with_meta_in(id, dir.path()).expect("the file");
        assert_eq!(
            held.overlay.get("display.theme"),
            Some(&toml::Value::String("gruvbox".to_string())),
            "W's landing took the mark out through both carries: the last envelope leaves the newer theme alone"
        );
    }

    #[test]
    fn a_newer_waiting_mark_claims_its_key_before_an_older_in_flight_one() {
        // An older write is in flight and a newer entry waits when a resume
        // restamps each into a copy on a line of its own — the in-flight one
        // holding `nord`, the waiting one `light`. A commit then pins the
        // live saver, which marks no theme of its own: the carry reads the
        // waiting copy first, so `light` claims the theme and the older
        // in-flight `nord` fills nothing, and the envelope's save writes
        // `light`.
        let (saver, dir, id) = worker_saver();
        let mut stored = dch_config::SessionOverlay::new();
        stored.set("display.theme", toml::Value::String("dark".to_string()));
        crate::session::SessionSaver::with_base_dir(
            id,
            "worker-model".to_string(),
            dir.path().to_path_buf(),
        )
        .with_overlay(stored)
        .settled()
        .save_at(
            &[user("the stored turn")],
            crate::session::SessionTokens::default(),
            chrono::Utc::now(),
        )
        .expect("the file stands on the old theme");
        let handle = TranscriptHandle::handle_without_writer(saver);
        let mut nord = dch_config::SessionOverlay::new();
        nord.set("display.theme", toml::Value::String("nord".to_string()));
        handle.set_overlay(nord.clone());
        assert!(handle.persist_metadata(), "the older write queues");
        let older = take_as_the_writer(&handle);
        let adopted_at = older.stamped_at();
        handle.retarget(
            id,
            "worker-model",
            None,
            None,
            AdoptedState {
                overlay: nord,
                history: Vec::new(),
                adopted_at,
                tokens: crate::session::SessionTokens::default(),
                refused: Vec::new(),
                standing: None,
                superseded: false,
                read_through: 0,
            },
        );
        {
            let pending = handle
                .pending
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            assert!(
                pending.in_flight_display[0]
                    .saver()
                    .detached_from(older.saver()),
                "the fixture: the older write was restamped into a copy"
            );
        }
        let mut light = dch_config::SessionOverlay::new();
        light.set("display.theme", toml::Value::String("light".to_string()));
        handle.set_overlay(light.clone());
        assert!(handle.persist_metadata(), "the newer entry queues");
        let adopted_at = queued_at_of(&handle, id);
        let first_live = std::sync::Arc::clone(
            &*handle
                .saver
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        );
        handle.retarget(
            id,
            "worker-model",
            None,
            None,
            AdoptedState {
                overlay: light.clone(),
                history: Vec::new(),
                adopted_at,
                tokens: crate::session::SessionTokens::default(),
                refused: Vec::new(),
                standing: None,
                superseded: false,
                read_through: 0,
            },
        );
        {
            let pending = handle
                .pending
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let Some(WaitingDisplay::Metadata { saver, .. }) = pending
                .display
                .iter()
                .find(|waiting| waiting.session_id() == id)
            else {
                panic!("the newer entry waits")
            };
            assert!(
                saver.detached_from(&first_live),
                "the fixture: the newer entry was restamped into a copy on the line it queued on"
            );
        }
        light.set("display.border", toml::Value::String("thin".to_string()));
        handle.set_overlay(light);
        assert!(handle.persist_metadata(), "the commit pins the live saver");
        let attempted = take_as_the_writer(&handle);
        assert!(
            settled_as_the_writer(&handle, &attempted).is_none(),
            "the envelope lands and settles"
        );
        let held = crate::session::load_with_meta_in(id, dir.path()).expect("the file");
        assert_eq!(
            held.overlay.get("display.theme"),
            Some(&toml::Value::String("light".to_string())),
            "the newer waiting mark claims the theme; the older in-flight one fills nothing"
        );
    }

    #[test]
    fn a_clear_s_first_prompt_is_not_repeated_in_the_fresh_file_s_recall() {
        // The session was resumed on `[A, B, A]` and the user `/clear`s:
        // the fresh identity drops the history, and with it the counts the
        // resumed saver kept. One `A` is sent; the fresh file's recall holds
        // it once, and Up after a restart recalls it once — a carried count
        // records it as the third, and the first file's fallback list holds
        // it twice.
        let (saver, dir, _id) = worker_saver();
        let saver = Arc::new(
            Arc::try_unwrap(saver)
                .unwrap_or_else(|_| panic!("the saver is held here alone"))
                .with_history(vec!["A".to_string(), "B".to_string(), "A".to_string()])
                .settled(),
        );
        let handle = TranscriptHandle::handle_without_writer(saver);
        let fresh = handle.rotate("worker-model", crate::session::SessionTokens::default());
        let cell = dch_tui::ComposerHistory::new();
        cell.push("A".to_string());
        handle.set_history_cell(cell);
        assert!(handle.send(vec![user("A")], crate::session::SessionTokens::default(),));
        let attempted = take_as_the_writer(&handle);
        assert!(
            settled_as_the_writer(&handle, &attempted).is_none(),
            "the fresh session's publish lands"
        );
        let held = crate::session::load_with_meta_in(
            uuid::Uuid::parse_str(&fresh).expect("the fresh id"),
            dir.path(),
        )
        .expect("the fresh file");
        assert_eq!(
            held.history,
            vec!["A".to_string()],
            "the cleared session's first A stands once in its own file"
        );
    }

    #[test]
    fn a_redaction_flip_reaches_a_save_the_writer_already_took() {
        let (saver, dir, id) = worker_saver();
        let saver = Arc::new(
            Arc::try_unwrap(saver)
                .unwrap_or_else(|_| panic!("the saver is held here alone"))
                .with_redaction(false),
        );
        let handle = TranscriptHandle::handle_without_writer(saver);
        let cell = dch_tui::ComposerHistory::new();
        cell.push("the key sk-live-abcdef0123456789".to_string());
        handle.set_history_cell(cell);
        assert!(
            handle.send(
                vec![user("the key sk-live-abcdef0123456789")],
                crate::session::SessionTokens::default(),
            ),
            "the publish is taken"
        );
        let attempted = take_as_the_writer(&handle);
        assert!(
            !attempted.saver().recalls_redacted(),
            "the taken copy was pinned under redaction off"
        );
        // The second publish makes the live saver another saver than the taken copy.
        assert!(
            handle.send(
                vec![user("the key sk-live-abcdef0123456789")],
                crate::session::SessionTokens::default(),
            ),
            "the second publish is taken"
        );
        {
            let live = handle
                .saver
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            assert!(
                !std::sync::Arc::ptr_eq(attempted.saver(), &*live),
                "the target moved on: the taken copy is another saver"
            );
        }
        handle.refresh_recall_redaction(true);
        assert!(
            attempted.saver().recalls_redacted(),
            "and the flip reached the taken copy all the same: the policy is the line's cell"
        );
        assert!(
            settled_as_the_writer(&handle, &attempted).is_none(),
            "the publish lands"
        );
        let held = crate::session::load_with_meta_in(id, dir.path()).expect("the file");
        assert_eq!(
            held.history,
            vec!["the key [REDACTED:api_key]".to_string()],
            "the write scrubbed under the policy as it stood at the write"
        );
    }

    #[test]
    fn an_unchanged_history_pinned_again_appends_nothing_under_redaction() {
        let (saver, dir, id) = worker_saver();
        let saver = Arc::new(
            Arc::try_unwrap(saver)
                .unwrap_or_else(|_| panic!("the saver is held here alone"))
                .with_redaction(true),
        );
        let handle = TranscriptHandle::handle_without_writer(saver);
        let cell = dch_tui::ComposerHistory::new();
        cell.push("the key sk-live-abcdef0123456789".to_string());
        cell.push("plain B".to_string());
        handle.set_history_cell(cell);
        assert!(handle.send(
            vec![user("the key sk-live-abcdef0123456789")],
            crate::session::SessionTokens::default(),
        ));
        let attempted = take_as_the_writer(&handle);
        assert!(
            settled_as_the_writer(&handle, &attempted).is_none(),
            "the publish lands"
        );
        let held = crate::session::load_with_meta_in(id, dir.path()).expect("the file");
        assert_eq!(
            held.history,
            vec![
                "the key [REDACTED:api_key]".to_string(),
                "plain B".to_string()
            ],
            "A scrubbed once, then B"
        );
        assert_eq!(
            handle
                .saver
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .history()
                .to_vec(),
            vec![
                "the key sk-live-abcdef0123456789".to_string(),
                "plain B".to_string()
            ],
            "and the target's baseline is the list just pinned"
        );
        handle.set_permission_mode(Some(dch_config::PermissionMode::Interactive));
        assert!(handle.persist_metadata(), "the envelope's save is queued");
        let attempted = take_as_the_writer(&handle);
        assert!(
            settled_as_the_writer(&handle, &attempted).is_none(),
            "the metadata save lands"
        );
        let held = crate::session::load_with_meta_in(id, dir.path()).expect("the file");
        assert_eq!(
            held.history,
            vec![
                "the key [REDACTED:api_key]".to_string(),
                "plain B".to_string()
            ],
            "an unchanged list records no additions: A once, B last"
        );
        handle.set_permission_mode(Some(dch_config::PermissionMode::ReadOnly));
        assert!(
            handle.persist_metadata(),
            "the second envelope's save is queued"
        );
        let attempted = take_as_the_writer(&handle);
        assert!(
            settled_as_the_writer(&handle, &attempted).is_none(),
            "the second metadata save lands"
        );
        let held = crate::session::load_with_meta_in(id, dir.path()).expect("the file");
        assert_eq!(
            held.history,
            vec![
                "the key [REDACTED:api_key]".to_string(),
                "plain B".to_string()
            ],
            "still A once, B last: each pin advanced the baseline itself"
        );
    }
    #[test]
    fn metadata_saves_alone_advance_the_baseline_they_pin() {
        let (saver, dir, id) = worker_saver();
        let saver = Arc::new(
            Arc::try_unwrap(saver)
                .unwrap_or_else(|_| panic!("the saver is held here alone"))
                .with_redaction(true),
        );
        saver
            .save_at(
                &[user("the seed")],
                crate::session::SessionTokens::default(),
                chrono::Utc::now(),
            )
            .expect("the seed write lands");
        let handle = TranscriptHandle::handle_without_writer(Arc::clone(&saver));
        handle.mark_opened();
        let cell = dch_tui::ComposerHistory::new();
        cell.push("the key sk-live-abcdef0123456789".to_string());
        cell.push("plain B".to_string());
        handle.set_history_cell(cell);
        for mode in [
            dch_config::PermissionMode::Interactive,
            dch_config::PermissionMode::ReadOnly,
        ] {
            handle.set_permission_mode(Some(mode));
            assert!(handle.persist_metadata(), "the envelope's save is queued");
            let attempted = take_as_the_writer(&handle);
            assert!(
                settled_as_the_writer(&handle, &attempted).is_none(),
                "the metadata save lands"
            );
        }
        let held = crate::session::load_with_meta_in(id, dir.path()).expect("the file");
        assert_eq!(
            held.history,
            vec![
                "the key [REDACTED:api_key]".to_string(),
                "plain B".to_string()
            ],
            "A once, B last: the second pin found the baseline the first left"
        );
    }

    #[test]
    fn a_refreshed_coupling_judges_the_next_edit_against_the_adopted_defaults() {
        // The session launched under a cap of 70 000. A read limit of 75 000
        // is dropped at the write — over the launch cap. The defaults are
        // then edited to a cap of 100 000 and adopted: the handle refreshes
        // the pair the live saver judges against, and a read limit of 80 000,
        // set after, lands — a value the launch pair also refused.
        let (saver, dir, id) = worker_saver();
        crate::session::SessionSaver::with_base_dir(
            id,
            "worker-model".to_string(),
            dir.path().to_path_buf(),
        )
        .settled()
        .save_at(
            &[user("the stored turn")],
            crate::session::SessionTokens::default(),
            chrono::Utc::now(),
        )
        .expect("the file stands with nothing pending");
        let saver = Arc::new(
            Arc::try_unwrap(saver)
                .unwrap_or_else(|_| panic!("the saver is held here alone"))
                .with_coupling(dch_config::fields::RunnerCoupling {
                    read_max_bytes: 40_000,
                    max_tool_output_chars: 70_000,
                }),
        );
        let handle = TranscriptHandle::handle_without_writer(saver);
        let key = "runner.read_max_bytes";
        let set_and_land = |handle: &TranscriptHandle, limit: i64| {
            let mut overlay = dch_config::SessionOverlay::new();
            overlay.set(key, toml::Value::Integer(limit));
            handle.set_overlay(overlay);
            assert!(handle.persist_metadata(), "the edit queues its save");
            let attempted = take_as_the_writer(handle);
            assert!(
                settled_as_the_writer(handle, &attempted).is_none(),
                "the save lands"
            );
            crate::session::load_with_meta_in(id, dir.path())
                .expect("the file")
                .overlay
                .get(key)
                .cloned()
        };
        assert_eq!(
            set_and_land(&handle, 75_000),
            None,
            "over the launch cap, the edit is dropped at the write"
        );
        handle.refresh_coupling(dch_config::fields::RunnerCoupling {
            read_max_bytes: 40_000,
            max_tool_output_chars: 100_000,
        });
        assert_eq!(
            set_and_land(&handle, 80_000),
            Some(toml::Value::Integer(80_000)),
            "judged against the adopted cap, the edit lands"
        );
    }

    #[test]
    fn a_live_resume_seeds_the_resumed_recall_s_counts_whatever_the_outgoing_session_recalled() {
        // Two sessions each recall `[A, B]`. The second is resumed live:
        // its new saver drops the outgoing session's history with the counts,
        // and the resumed list seeds the counts whole — `A` once, `B` once.
        // The user sends `A`; it is the second submission of `A`, the file
        // appends it, and Up after a restart recalls it.
        let (saver, dir, _id) = worker_saver();
        let saver = Arc::new(
            Arc::try_unwrap(saver)
                .unwrap_or_else(|_| panic!("the saver is held here alone"))
                .with_history(vec!["A".to_string(), "B".to_string()])
                .settled(),
        );
        let handle = TranscriptHandle::handle_without_writer(saver);
        let target = uuid::Uuid::new_v4();
        crate::session::SessionSaver::with_base_dir(
            target,
            "worker-model".to_string(),
            dir.path().to_path_buf(),
        )
        .with_history(vec!["A".to_string(), "B".to_string()])
        .save_at(
            &[user("the earlier turn")],
            crate::session::SessionTokens::default(),
            chrono::Utc::now(),
        )
        .expect("the resumed file stands on its recall");
        handle.retarget(
            target,
            "worker-model",
            None,
            None,
            AdoptedState {
                overlay: dch_config::SessionOverlay::new(),
                history: vec!["A".to_string(), "B".to_string()],
                adopted_at: chrono::Utc::now(),
                tokens: crate::session::SessionTokens::default(),
                refused: Vec::new(),
                standing: None,
                superseded: false,
                read_through: 0,
            },
        );
        let cell = dch_tui::ComposerHistory::new();
        cell.push("A".to_string());
        cell.push("B".to_string());
        cell.push("A".to_string());
        handle.set_history_cell(cell);
        assert!(handle.send(vec![user("A")], crate::session::SessionTokens::default(),));
        let attempted = take_as_the_writer(&handle);
        assert!(
            settled_as_the_writer(&handle, &attempted).is_none(),
            "the resumed session's publish lands"
        );
        let held = crate::session::load_with_meta_in(target, dir.path()).expect("the file");
        assert_eq!(
            held.history,
            vec!["A".to_string(), "B".to_string(), "A".to_string()],
            "the re-sent A is the resumed session's second: appended, not merged into the first"
        );
    }

    /// When the session's waiting envelope was queued, for a resume to adopt
    /// it by.
    fn queued_at_of(handle: &TranscriptHandle, id: uuid::Uuid) -> chrono::DateTime<chrono::Utc> {
        let pending = handle
            .pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(WaitingDisplay::Metadata { queued_at, .. }) = pending
            .display
            .iter()
            .find(|waiting| waiting.session_id() == id)
        else {
            panic!("the settings save waits")
        };
        *queued_at
    }

    /// Write `attempted` as the worker does, settle it, and hand back the
    /// envelope the settle queued.
    ///
    /// The worker's steps for a publish the adoption restamped while the
    /// write was out: the write lands under the saver the worker captured,
    /// so its line acknowledges the revision it read; the settle then
    /// settles the copy against that revision and queues its save when marks
    /// remain on it. The envelope queued comes back as the worker's next
    /// turn would take it, for the caller to land and judge the file by.
    fn settled_as_the_writer(
        handle: &TranscriptHandle,
        attempted: &WaitingDisplay,
    ) -> Option<WaitingDisplay> {
        match attempted {
            WaitingDisplay::Published(snapshot) => snapshot
                .saver
                .save_at(&snapshot.messages, snapshot.tokens, snapshot.saved_at)
                .expect("the publish lands"),
            WaitingDisplay::Metadata { saver, .. } => {
                saver.rewrite_metadata().expect("the envelope lands");
            }
        }
        let mut pending = handle
            .pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        pending.settle_display_write(attempted, true);
        let at = pending.display.iter().position(|waiting| {
            waiting.session_id() == attempted.session_id()
                && matches!(waiting, WaitingDisplay::Metadata { .. })
        })?;
        Some(pending.display.remove(at))
    }

    #[test]
    fn a_flag_named_resume_keeps_the_queued_theme_beside_the_standing_mode() {
        // `theme=nord` is stamped on a waiting publish and a waiting settings
        // entry, unsaved; a live resume under `--permission-mode` restamps
        // both into copies carrying the queued mark and the standing marks,
        // and pins nothing more: one save a piece lands both, where a second
        // pin of the live saver would have replaced the entry and lost the
        // theme.
        for queued in [Queued::Published, Queued::Metadata] {
            let (saver, dir, id) = worker_saver();
            let mut stored = dch_config::SessionOverlay::new();
            stored.set("display.theme", toml::Value::String("dark".to_string()));
            crate::session::SessionSaver::with_base_dir(
                id,
                "worker-model".to_string(),
                dir.path().to_path_buf(),
            )
            .with_overlay(stored)
            .settled()
            .save_at(
                &[user("the stored turn")],
                crate::session::SessionTokens::default(),
                chrono::Utc::now(),
            )
            .expect("the file stands on the old theme");
            let handle = TranscriptHandle::handle_without_writer(saver);
            let mut nord = dch_config::SessionOverlay::new();
            nord.set("display.theme", toml::Value::String("nord".to_string()));
            let adopted_at = match queued {
                Queued::Published => {
                    handle.set_overlay(nord.clone());
                    assert!(handle.send(
                        vec![user("the queued turn")],
                        crate::session::SessionTokens::default(),
                    ));
                    let pending = handle
                        .pending
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    let Some(WaitingDisplay::Published(snapshot)) = pending
                        .display
                        .iter()
                        .find(|waiting| waiting.session_id() == id)
                    else {
                        panic!("the publish waits")
                    };
                    snapshot.saved_at
                }
                Queued::Metadata => {
                    handle.set_overlay(nord.clone());
                    assert!(handle.persist_metadata(), "the theme queues a save");
                    let pending = handle
                        .pending
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    let Some(WaitingDisplay::Metadata { queued_at, .. }) = pending
                        .display
                        .iter()
                        .find(|waiting| waiting.session_id() == id)
                    else {
                        panic!("the settings save waits")
                    };
                    *queued_at
                }
            };
            let mut flagged = nord.clone();
            flagged.set(
                "runner.permission_mode",
                toml::Value::String(dch_config::PermissionMode::ReadOnly.as_str().to_string()),
            );
            handle.retarget(
                id,
                "worker-model",
                None,
                Some(dch_config::PermissionMode::ReadOnly),
                AdoptedState {
                    overlay: flagged,
                    history: Vec::new(),
                    adopted_at,
                    tokens: crate::session::SessionTokens::default(),
                    refused: Vec::new(),
                    standing: Some(dch_config::PermissionMode::ReadOnly),
                    superseded: false,
                    read_through: 0,
                },
            );
            {
                let pending = handle
                    .pending
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                let mine = pending
                    .display
                    .iter()
                    .filter(|waiting| waiting.session_id() == id)
                    .count();
                assert_eq!(
                    mine, 1,
                    "one save of the session: the restamped entry alone"
                );
                match queued {
                    Queued::Published => land(&pending, id),
                    Queued::Metadata => {
                        let Some(WaitingDisplay::Metadata { saver, .. }) = pending
                            .display
                            .iter()
                            .find(|waiting| waiting.session_id() == id)
                        else {
                            panic!("the settings save waits")
                        };
                        assert!(
                            saver.rewrite_metadata().expect("the save lands"),
                            "the file stood"
                        );
                    }
                }
            }
            let held = crate::session::load_with_meta_in(id, dir.path()).expect("the file");
            assert_eq!(
                held.overlay.get("display.theme"),
                Some(&toml::Value::String("nord".to_string())),
                "{queued:?}: the queued theme lands with the standing mode"
            );
            assert_eq!(
                held.permission_mode,
                Some(dch_config::PermissionMode::ReadOnly),
                "{queued:?}: and the mode"
            );
        }
    }

    #[test]
    fn a_commit_replacing_a_rebound_entry_carries_its_queued_marks() {
        // `theme=nord` is stamped on a waiting publish and a waiting settings
        // entry, unsaved; a live resume under `--permission-mode` restamps
        // each into a copy carrying the queued mark. A local commit on
        // another key then queues the live saver in its place: the live
        // overlay already holds `nord`, so its record marks only the
        // commit's key, and the copy's mark would leave the queue with the
        // copy. The replacement carries it, and the one save writes both
        // beside the standing mode.
        for queued in [Queued::Published, Queued::Metadata] {
            let (saver, dir, id) = worker_saver();
            let mut stored = dch_config::SessionOverlay::new();
            stored.set("display.theme", toml::Value::String("dark".to_string()));
            crate::session::SessionSaver::with_base_dir(
                id,
                "worker-model".to_string(),
                dir.path().to_path_buf(),
            )
            .with_overlay(stored)
            .settled()
            .save_at(
                &[user("the stored turn")],
                crate::session::SessionTokens::default(),
                chrono::Utc::now(),
            )
            .expect("the file stands on the old theme");
            let handle = TranscriptHandle::handle_without_writer(saver);
            let mut nord = dch_config::SessionOverlay::new();
            nord.set("display.theme", toml::Value::String("nord".to_string()));
            let adopted_at = match queued {
                Queued::Published => {
                    handle.set_overlay(nord.clone());
                    assert!(handle.send(
                        vec![user("the queued turn")],
                        crate::session::SessionTokens::default(),
                    ));
                    let pending = handle
                        .pending
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    let Some(WaitingDisplay::Published(snapshot)) = pending
                        .display
                        .iter()
                        .find(|waiting| waiting.session_id() == id)
                    else {
                        panic!("the publish waits")
                    };
                    snapshot.saved_at
                }
                Queued::Metadata => {
                    handle.set_overlay(nord.clone());
                    assert!(handle.persist_metadata(), "the theme queues a save");
                    let pending = handle
                        .pending
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    let Some(WaitingDisplay::Metadata { queued_at, .. }) = pending
                        .display
                        .iter()
                        .find(|waiting| waiting.session_id() == id)
                    else {
                        panic!("the settings save waits")
                    };
                    *queued_at
                }
            };
            let mut flagged = nord.clone();
            flagged.set(
                "runner.permission_mode",
                toml::Value::String(dch_config::PermissionMode::ReadOnly.as_str().to_string()),
            );
            handle.retarget(
                id,
                "worker-model",
                None,
                Some(dch_config::PermissionMode::ReadOnly),
                AdoptedState {
                    overlay: flagged.clone(),
                    history: Vec::new(),
                    adopted_at,
                    tokens: crate::session::SessionTokens::default(),
                    refused: Vec::new(),
                    standing: Some(dch_config::PermissionMode::ReadOnly),
                    superseded: false,
                    read_through: 0,
                },
            );
            let mut committed = flagged;
            committed.set(
                "display.statusline",
                toml::Value::String("short".to_string()),
            );
            handle.set_overlay(committed);
            assert!(
                handle.persist_metadata(),
                "{queued:?}: the commit queues its save"
            );
            {
                let pending = handle
                    .pending
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                let mine = pending
                    .display
                    .iter()
                    .filter(|waiting| waiting.session_id() == id)
                    .count();
                assert_eq!(mine, 1, "{queued:?}: one save of the session, the commit's");
                match queued {
                    Queued::Published => land(&pending, id),
                    Queued::Metadata => {
                        let Some(WaitingDisplay::Metadata { saver, .. }) = pending
                            .display
                            .iter()
                            .find(|waiting| waiting.session_id() == id)
                        else {
                            panic!("the settings save waits")
                        };
                        assert!(
                            saver.rewrite_metadata().expect("the save lands"),
                            "the file stood"
                        );
                    }
                }
            }
            let held = crate::session::load_with_meta_in(id, dir.path()).expect("the file");
            assert_eq!(
                held.overlay.get("display.theme"),
                Some(&toml::Value::String("nord".to_string())),
                "{queued:?}: the queued theme rides the commit's save"
            );
            assert_eq!(
                held.overlay.get("display.statusline"),
                Some(&toml::Value::String("short".to_string())),
                "{queued:?}: with the commit's own key"
            );
            assert_eq!(
                held.permission_mode,
                Some(dch_config::PermissionMode::ReadOnly),
                "{queued:?}: and the standing mode"
            );
        }
    }

    #[test]
    fn a_carried_mark_yields_to_the_live_record_s_own_word() {
        // `theme=nord` is queued on a settings entry and restamped by a
        // resume into a copy; a local commit then sets the theme again, to
        // `light`, and its save replaces the copy. Both records mark the key:
        // the live record's word is the later one, and the carried mark does
        // not put `nord` back over it.
        let (saver, dir, id) = worker_saver();
        let mut stored = dch_config::SessionOverlay::new();
        stored.set("display.theme", toml::Value::String("dark".to_string()));
        crate::session::SessionSaver::with_base_dir(
            id,
            "worker-model".to_string(),
            dir.path().to_path_buf(),
        )
        .with_overlay(stored)
        .settled()
        .save_at(
            &[user("the stored turn")],
            crate::session::SessionTokens::default(),
            chrono::Utc::now(),
        )
        .expect("the file stands on the old theme");
        let handle = TranscriptHandle::handle_without_writer(saver);
        let mut nord = dch_config::SessionOverlay::new();
        nord.set("display.theme", toml::Value::String("nord".to_string()));
        handle.set_overlay(nord.clone());
        assert!(handle.persist_metadata(), "the theme queues a save");
        let adopted_at = {
            let pending = handle
                .pending
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let Some(WaitingDisplay::Metadata { queued_at, .. }) = pending
                .display
                .iter()
                .find(|waiting| waiting.session_id() == id)
            else {
                panic!("the settings save waits")
            };
            *queued_at
        };
        handle.retarget(
            id,
            "worker-model",
            None,
            None,
            AdoptedState {
                overlay: nord,
                history: Vec::new(),
                adopted_at,
                tokens: crate::session::SessionTokens::default(),
                refused: Vec::new(),
                standing: None,
                superseded: false,
                read_through: 0,
            },
        );
        let mut light = dch_config::SessionOverlay::new();
        light.set("display.theme", toml::Value::String("light".to_string()));
        handle.set_overlay(light);
        assert!(handle.persist_metadata(), "the commit queues its save");
        let saver = {
            let pending = handle
                .pending
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let Some(WaitingDisplay::Metadata { saver, .. }) = pending
                .display
                .iter()
                .find(|waiting| waiting.session_id() == id)
            else {
                panic!("the settings save waits")
            };
            std::sync::Arc::clone(saver)
        };
        assert!(
            saver.rewrite_metadata().expect("the save lands"),
            "the file stood"
        );
        let held = crate::session::load_with_meta_in(id, dir.path()).expect("the file");
        assert_eq!(
            held.overlay.get("display.theme"),
            Some(&toml::Value::String("light".to_string())),
            "the live record's later word stands; the carried mark does not restore nord"
        );
    }

    #[test]
    fn an_adoption_rebinding_a_queued_settings_entry_keeps_its_pending_change() {
        // `/set theme nord` queues a settings save for the session, and
        // before the writer lands it a resume adopts that very record. The
        // resumed saver is built from the file as it stood — no theme — and
        // the entry is rebound to it: the change the entry was carrying
        // rides to the new saver, so the save that lands under it writes
        // the theme, where a settled saver with nothing recorded would have
        // answered success and left the file as it was.
        let (saver, dir, id) = worker_saver();
        saver
            .save_at(
                &[user("the first turn")],
                crate::session::SessionTokens::default(),
                chrono::Utc::now(),
            )
            .expect("the file stands");
        let handle = TranscriptHandle::handle_without_writer(saver);
        let mut overlay = dch_config::SessionOverlay::new();
        overlay.set("display.theme", toml::Value::String("nord".to_string()));
        handle.set_overlay(overlay);
        assert!(
            handle.persist_metadata(),
            "the theme queues a settings save"
        );
        let adopted_at = {
            let pending = handle
                .pending
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let Some(WaitingDisplay::Metadata { queued_at, .. }) = pending
                .display
                .iter()
                .find(|waiting| waiting.session_id() == id)
            else {
                panic!(
                    "the theme's save waits: {} entries, none the settings save",
                    pending.display.len()
                )
            };
            *queued_at
        };
        handle.retarget(
            id,
            "worker-model",
            None,
            None,
            AdoptedState {
                overlay: dch_config::SessionOverlay::new(),
                history: Vec::new(),
                adopted_at,
                tokens: crate::session::SessionTokens::default(),
                refused: Vec::new(),
                standing: None,
                superseded: false,
                read_through: 0,
            },
        );
        let rebound = {
            let pending = handle
                .pending
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let Some(WaitingDisplay::Metadata { saver, .. }) = pending
                .display
                .iter()
                .find(|waiting| waiting.session_id() == id)
            else {
                panic!(
                    "the entry waits under the resumed saver: {} entries, none the settings save",
                    pending.display.len()
                )
            };
            std::sync::Arc::clone(saver)
        };
        assert!(
            rebound.rewrite_metadata().expect("the rebound save lands"),
            "the file stood"
        );
        let held = crate::session::load_with_meta_in(id, dir.path()).expect("the file");
        assert_eq!(
            held.overlay.get("display.theme"),
            Some(&toml::Value::String("nord".to_string())),
            "the change the queued save carried lands under the resumed saver"
        );
    }

    #[test]
    fn a_move_off_the_session_queues_its_unsaved_envelope_for_its_own_file() {
        // A setting is stamped on session A's saver, and the target moves
        // onto B while A's turn still waits for the writer — a stalled
        // writer stands in for a display that has not drained the commit.
        // The move itself queues A's envelope: A's waiting save carries the
        // accepted overlay beside its turn, and nothing is queued under B,
        // whose file does not stand.
        let (saver, _dir, a) = worker_saver();
        let handle = TranscriptHandle::handle_without_writer(saver);
        assert!(
            handle.send(
                vec![user("A's turn")],
                crate::session::SessionTokens::default(),
            ),
            "the first prompt opens A"
        );
        let mut overlay = dch_config::SessionOverlay::new();
        overlay.set("display.theme", toml::Value::String("nord".to_string()));
        handle.set_overlay(overlay.clone());
        let b = uuid::Uuid::new_v4();
        handle.retarget(
            b,
            "worker-model",
            None,
            None,
            AdoptedState {
                overlay: dch_config::SessionOverlay::new(),
                history: Vec::new(),
                adopted_at: chrono::Utc::now(),
                tokens: crate::session::SessionTokens::default(),
                refused: Vec::new(),
                standing: None,
                superseded: false,
                read_through: 0,
            },
        );
        let pending = handle
            .pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        assert_eq!(
            pending.display.len(),
            1,
            "one save waits, for the session that left: {:?}",
            pending
                .display
                .iter()
                .map(WaitingDisplay::session_id)
                .collect::<Vec<_>>()
        );
        let WaitingDisplay::Published(waiting) = &pending.display[0] else {
            panic!("the waiting save is A's published turn, not an envelope alone")
        };
        assert_eq!(waiting.saver.session_id(), a, "and it is A's own");
        assert_eq!(
            waiting.saver.overlay(),
            &overlay,
            "beneath the envelope stamped on A before the move"
        );
        assert_eq!(
            waiting.messages.len(),
            1,
            "with the turn the publish carried, not another session's content"
        );
    }
    #[test]
    fn an_unmoved_envelope_queues_no_metadata_save() {
        // The metadata save is owed by a stamp that moved the envelope and
        // by nothing else: a saver as it stands owes none, a stamp landing
        // the value already held owes none, and the save that carries a
        // moved envelope settles the debt — a second call queues nothing.
        let (saver, _dir, _id) = worker_saver();
        let (handle, worker) = TranscriptWorker::spawn(saver);
        assert!(
            !handle.persist_metadata(),
            "an envelope nothing moved owes no save"
        );
        let mut overlay = dch_config::SessionOverlay::new();
        overlay.set("display.theme", toml::Value::String("nord".to_string()));
        handle.set_overlay(overlay.clone());
        handle.set_overlay(overlay.clone());
        assert!(
            handle.persist_metadata(),
            "the stamp that moved the envelope is carried once"
        );
        assert!(
            !handle.persist_metadata(),
            "and the debt it settled is not owed again"
        );
        handle.set_overlay(overlay);
        assert!(
            !handle.persist_metadata(),
            "nor by a stamp that lands the value already held"
        );
        worker.join();
    }
    #[test]
    fn an_empty_snapshot_writes_no_session_file() {
        // A launch publishes its conversation before any prompt is sent,
        // and a `/model` switch republishes it: with no user row behind
        // it nothing stands for a file to record, so the writer takes
        // neither half and the store holds no empty session.
        let (saver, dir, id) = worker_saver();
        let (handle, worker) = TranscriptWorker::spawn(saver);
        assert!(
            !handle.send(Vec::new(), crate::session::SessionTokens::default()),
            "an empty snapshot opens nothing"
        );
        assert!(
            !handle.send(
                vec![TuiMessage::System {
                    text: "a notice".to_string(),
                    timestamp: chrono::Utc::now(),
                }],
                crate::session::SessionTokens::default(),
            ),
            "a row that is no prompt opens nothing"
        );
        handle.send_machine(machine(Vec::new()));
        worker.join();
        assert!(
            !dir.path().join(id.to_string()).exists(),
            "nothing is written for a session no prompt opened"
        );
    }

    #[test]
    fn the_first_user_row_opens_the_session_and_a_rotation_closes_it() {
        // The opening rule and its one move: the first user row opens
        // the target and its snapshot is written; a `/clear` rotates
        // onto a fresh identity that is closed again until its own first
        // prompt, so the cleared conversation's empty republish writes
        // no successor file.
        let (saver, dir, id) = worker_saver();
        let (handle, worker) = TranscriptWorker::spawn(saver);
        assert!(handle.send(
            vec![user("the first question")],
            crate::session::SessionTokens::default()
        ));
        let rotated = handle.rotate("worker-model", crate::session::SessionTokens::default());
        assert!(!handle.is_opened(), "a rotation closes the fresh identity");
        assert!(
            !handle.send(Vec::new(), crate::session::SessionTokens::default()),
            "the cleared conversation writes nothing under the fresh id"
        );
        assert!(handle.send(
            vec![user("after the clear")],
            crate::session::SessionTokens::default()
        ));
        worker.join();
        let first = saved_messages(dir.path(), id);
        assert!(
            matches!(first.as_slice(), [TuiMessage::User { text, .. }] if text == "the first question"),
            "the first prompt's snapshot is the first session's record"
        );
        let fresh = uuid::Uuid::parse_str(&rotated).expect("the rotation names its id");
        let second = saved_messages(dir.path(), fresh);
        assert!(
            matches!(second.as_slice(), [TuiMessage::User { text, .. }] if text == "after the clear"),
            "the fresh identity's own first prompt opens it"
        );
        let written: Vec<String> = std::fs::read_dir(dir.path())
            .expect("the store")
            .flatten()
            .map(|entry| entry.file_name().to_string_lossy().to_string())
            .collect();
        assert_eq!(
            written.len(),
            2,
            "the two sessions alone stand: {written:?}"
        );
    }

    #[test]
    fn a_retarget_opens_the_resumed_session() {
        // A live resume moves the target onto a session whose file
        // already stands: the swap opens it, so the machine half it
        // publishes right after lands in that session.
        let (saver, dir, _id) = worker_saver();
        let (handle, worker) = TranscriptWorker::spawn(saver);
        let resumed = uuid::Uuid::new_v4();
        handle.retarget(
            resumed,
            "worker-model",
            None,
            None,
            AdoptedState {
                overlay: dch_config::SessionOverlay::new(),
                history: Vec::new(),
                adopted_at: chrono::Utc::now(),
                tokens: crate::session::SessionTokens::default(),
                refused: Vec::new(),
                standing: None,
                superseded: false,
                read_through: 0,
            },
        );
        assert!(handle.is_opened(), "a retarget opens the resumed session");
        handle.send_machine(machine(vec![loopctl::message::Message::user("resumed")]));
        worker.join();
        assert!(
            dir.path()
                .join(resumed.to_string())
                .join("machine.json")
                .is_file(),
            "the machine half lands under the resumed session"
        );
    }

    #[test]
    fn a_completion_drained_after_a_retarget_files_both_halves_under_the_saver_it_retired() {
        // A's completion drains after the target moved onto B and B's
        // machine history is queued: the one pinned publish files A's rows
        // and history under the saver the retarget retired, never under B's,
        // and B's snapshot keeps its place; the history is stamped no earlier
        // than the rows beside it. A session the target never held and did
        // not just leave files nothing.
        let dir = tempfile::tempdir().expect("sessions tempdir");
        let first = uuid::Uuid::new_v4();
        let handle = TranscriptHandle::handle_without_writer(Arc::new(
            crate::session::SessionSaver::with_base_dir(
                first,
                "m".to_string(),
                dir.path().to_path_buf(),
            ),
        ));
        assert_eq!(
            handle.send_pair_as(
                Some(first),
                vec![user("A's first question")],
                Some(crate::session::SessionTokens::default()),
                Some(machine(vec![loopctl::message::Message::user(
                    "A's first history"
                )])),
            ),
            Some(true),
            "the first prompt opens the target, both halves queued under it"
        );
        let second = uuid::Uuid::new_v4();
        handle.retarget(
            second,
            "m",
            None,
            None,
            AdoptedState {
                overlay: dch_config::SessionOverlay::new(),
                history: Vec::new(),
                adopted_at: chrono::Utc::now(),
                tokens: crate::session::SessionTokens::default(),
                refused: Vec::new(),
                standing: None,
                superseded: false,
                read_through: 0,
            },
        );
        handle.send_machine(machine(vec![loopctl::message::Message::user(
            "B's resumed history",
        )]));
        assert_eq!(
            handle.send_pair_as(
                Some(first),
                vec![
                    user("A's first question"),
                    reply("A's reply, drained after the saver moved"),
                ],
                Some(crate::session::SessionTokens::default()),
                Some(machine(vec![loopctl::message::Message::user(
                    "A's history, both turns"
                )])),
            ),
            Some(true),
            "the late completion is published under the saver the retarget retired"
        );
        assert_eq!(
            handle.send_pair_as(
                Some(uuid::Uuid::new_v4()),
                vec![user("a stranger's prompt")],
                Some(crate::session::SessionTokens::default()),
                None,
            ),
            None,
            "a session the target never held and did not just leave files nothing"
        );
        let pending = handle
            .pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let waiting: Vec<uuid::Uuid> = pending
            .display
            .iter()
            .map(WaitingDisplay::session_id)
            .collect();
        assert_eq!(
            waiting,
            vec![first],
            "A's rows wait for A's file, and nothing of A waits for B's"
        );
        assert!(
            pending
                .in_flight_display
                .iter()
                .all(|entry| entry.session_id() != second),
            "nothing of A's was filed in flight for B either"
        );
        let aimed: Vec<(uuid::Uuid, usize)> = pending
            .machine
            .iter()
            .map(|snapshot| {
                (
                    snapshot
                        .saver
                        .as_ref()
                        .expect("the publish pins every snapshot")
                        .session_id(),
                    snapshot.messages.len(),
                )
            })
            .collect();
        assert_eq!(
            aimed,
            vec![(second, 1), (first, 1)],
            "B's machine history keeps its place, and A's is filed under A behind it"
        );
        let a_history = pending
            .machine
            .iter()
            .find(|snapshot| {
                snapshot
                    .saver
                    .as_ref()
                    .is_some_and(|saver| saver.session_id() == first)
            })
            .expect("A's history is queued");
        let a_rows = pending.display.first().expect("A's rows wait").stamped_at();
        assert!(
            a_history.saved_at >= a_rows,
            "the machine half is stamped no earlier than the rows beside it"
        );
    }

    #[test]
    fn a_marked_target_writes_the_conversation_it_is_given() {
        // A launch resume marks its target opened — its file stands — and
        // the snapshot that re-seeds it is written whatever it holds: an
        // empty conversation is still a resumed file's record.
        let (saver, dir, id) = worker_saver();
        let (handle, worker) = TranscriptWorker::spawn(saver);
        handle.mark_opened();
        assert!(
            handle.send(Vec::new(), crate::session::SessionTokens::default()),
            "a marked target writes what it is given"
        );
        worker.join();
        assert!(
            saved_messages(dir.path(), id).is_empty(),
            "the empty conversation is the resumed file's record"
        );
    }

    #[test]
    fn a_resumed_launch_keeps_the_restored_token_totals() {
        // A launch resume stands opened — its file is the one further
        // saves append to — and seeds all three counters before the
        // first frame; an exit with no new turn must keep the triple in
        // the file.
        let (saver, dir, id) = worker_saver();
        let (handle, worker) = TranscriptWorker::spawn(saver);
        handle.mark_opened();
        let state = TuiObserverState::new();
        {
            let mut tokens = state.tokens.lock().expect("the tokens lock");
            tokens.cumulative_input = 9_999;
            tokens.cumulative_output = 111;
            tokens.input = 777;
        }
        handle.send(Vec::new(), snapshot_tokens(&state.tokens));
        worker.join();
        let tokens = saved_tokens(dir.path(), id);
        assert_eq!(
            tokens.cumulative_input, 9_999,
            "the restored input total survives a turnless exit"
        );
        assert_eq!(
            tokens.cumulative_output, 111,
            "the restored output total survives a turnless exit"
        );
        assert_eq!(
            tokens.last_input_tokens, 777,
            "the restored last-turn figure survives a turnless exit"
        );
    }

    #[test]
    fn an_older_snapshot_never_overwrites_a_newer_one() {
        let (saver, dir, id) = worker_saver();
        let (handle, worker) = TranscriptWorker::spawn(saver);
        let now = chrono::Utc::now();
        let bulky = vec![
            TuiMessage::User {
                text: "x".repeat(20_000),
                timestamp: now,
                steered: false,
                unsent: false,
            };
            100
        ];
        let final_turn = vec![TuiMessage::User {
            text: "final turn".to_string(),
            timestamp: now,
            steered: false,
            unsent: false,
        }];
        handle.send(bulky, crate::session::SessionTokens::default());
        handle.send(final_turn, crate::session::SessionTokens::default());
        drop(handle);
        worker.join();
        let messages = saved_messages(dir.path(), id);
        assert_eq!(
            messages.len(),
            1,
            "the transcript is the newest snapshot, however the queue interleaved"
        );
        assert!(
            matches!(&messages.first().expect("the one message"), TuiMessage::User { text, .. } if text == "final turn"),
            "a slow older snapshot must not rename over a completed newer one"
        );
    }

    #[test]
    fn joining_the_writer_flushes_the_final_snapshot() {
        let (saver, dir, id) = worker_saver();
        let (handle, worker) = TranscriptWorker::spawn(saver);
        handle.send(
            vec![TuiMessage::User {
                text: "the last turn".to_string(),
                timestamp: chrono::Utc::now(),
                steered: false,
                unsent: false,
            }],
            crate::session::SessionTokens::default(),
        );
        drop(handle);
        worker.join();
        let messages = saved_messages(dir.path(), id);
        assert_eq!(
            messages.len(),
            1,
            "join returns only after the final write is on disk"
        );
        assert!(
            matches!(&messages.first().expect("the one message"), TuiMessage::User { text, .. } if text == "the last turn"),
            "the persisted transcript is the joined snapshot"
        );
    }

    #[test]
    fn a_shutdown_notification_is_never_lost_between_check_and_wait() {
        let (saver, dir, id) = worker_saver();
        let gate = Arc::new(Gate::closed());
        let hold = Arc::clone(&gate);
        let (_handle, worker) = TranscriptWorker::spawn_gated(saver, Arc::new(move || hold.hold()));

        // Park the writer in the exact state the race lives in:
        // predicate checked false, slot lock still held, not yet
        // waiting on the writer's own signal.
        gate.wait_parked();

        let (done_tx, done_rx) = std::sync::mpsc::channel::<()>();
        let joiner = std::thread::spawn(move || {
            worker.join();
            // A failed send means the test already gave up on this
            // joiner.
            let _sent = done_tx.send(());
        });
        // Let join meet the held lock (or, on the unfixed shape,
        // fire its notification into the vacant window).
        std::thread::sleep(std::time::Duration::from_millis(100));
        gate.release();

        if done_rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .is_err()
        {
            panic!(
                "join hung: the shutdown notification fired while the \
                 writer sat between its predicate check and its wait, and \
                 was lost — the flag must be stored under the slot lock"
            );
        }
        drop(joiner.join());
        drop((dir, id));
    }

    #[test]
    fn a_dropped_writer_takes_no_late_publish() {
        let (saver, dir, id) = worker_saver();
        let gate = Arc::new(Gate::closed());
        let hold = Arc::clone(&gate);
        let (handle, worker) = TranscriptWorker::spawn_gated(saver, Arc::new(move || hold.hold()));
        gate.wait_parked();

        let (done_tx, done_rx) = std::sync::mpsc::channel::<()>();
        let dropper = std::thread::spawn(move || {
            // Dropping, not joining — the early-failure path's shape.
            // With the shutdown store under the lock, this blocks
            // until the gate opens, then parks the writer off.
            drop(worker);
            let _sent = done_tx.send(());
        });
        std::thread::sleep(std::time::Duration::from_millis(100));
        gate.release();
        if done_rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .is_err()
        {
            panic!("drop hung: an unjoined worker must still be parked off");
        }
        drop(dropper.join());

        // The writer is gone: a publish after the drop has no
        // consumer and must never reach the disk.
        handle.send(
            vec![TuiMessage::User {
                text: "late".to_string(),
                timestamp: chrono::Utc::now(),
                steered: false,
                unsent: false,
            }],
            crate::session::SessionTokens::default(),
        );
        std::thread::sleep(std::time::Duration::from_millis(300));
        let path = dir.path().join(id.to_string()).join("session.json");
        assert!(
            !path.exists(),
            "a dropped worker must not leave a writer behind to consume a late publish"
        );
    }

    #[test]
    fn a_published_snapshot_keeps_the_destination_it_was_published_with() {
        // A save published before a rotation keeps the destination it was
        // published under: the pin rides in the snapshot itself, so a
        // mid-flight swap of the saver cell cannot redirect it. Driven
        // without a writer so the pending slot — where the pin lives —
        // is inspectable exactly across the rotation boundary.
        let dir = tempfile::tempdir().expect("sessions tempdir");
        let first = uuid::Uuid::new_v4();
        let saver = Arc::new(crate::session::SessionSaver::with_base_dir(
            first,
            "m".to_string(),
            dir.path().to_path_buf(),
        ));
        let handle = TranscriptHandle::handle_without_writer(saver);
        handle.send(
            vec![dch_tui::TuiMessage::User {
                text: "the ended session's last turn".to_string(),
                timestamp: chrono::Utc::now(),
                steered: false,
                unsent: false,
            }],
            crate::session::SessionTokens::default(),
        );
        let rotated = handle.rotate("m", crate::session::SessionTokens::default());
        let pending = handle
            .pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let pinned = pending
            .display
            .first()
            .expect("the published snapshot waits in the slot")
            .session_id();
        drop(pending);
        assert_eq!(
            pinned, first,
            "the waiting save keeps the destination it was published under"
        );
        let cell = handle
            .saver
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        assert_eq!(
            cell.session_id().to_string(),
            rotated,
            "the cell itself moved to the fresh identity"
        );
    }

    #[test]
    fn a_rotation_preserves_the_outgoing_sessions_pending_snapshots() {
        // The stall the one-slot mailbox lost: the ended session's
        // last publish is still waiting when the rotation swaps the
        // identity, and the fresh session's opening prompt arrives
        // behind it, its machine half after — a closed target takes
        // no machine half, and the first prompt's publish opens it.
        // Both sessions' snapshots wait — each pinned to its own
        // destination — so the writer drains the ended session's
        // final turn and the fresh session's opening, not only the
        // fresh one.
        let dir = tempfile::tempdir().expect("sessions tempdir");
        let first = uuid::Uuid::new_v4();
        let saver = Arc::new(crate::session::SessionSaver::with_base_dir(
            first,
            "m".to_string(),
            dir.path().to_path_buf(),
        ));
        let handle = TranscriptHandle::handle_without_writer(saver);
        handle.send(
            vec![dch_tui::TuiMessage::User {
                text: "the ended session's last turn".to_string(),
                timestamp: chrono::Utc::now(),
                steered: false,
                unsent: false,
            }],
            crate::session::SessionTokens::default(),
        );
        handle.send_machine(MachineSnapshot {
            messages: Arc::new(vec![loopctl::message::Message::user(
                "the engine's history",
            )]),
            saved_at: chrono::Utc::now(),
            compactions: 0,
            saver: None,
            paired: None,
        });
        let rotated = handle.rotate("m", crate::session::SessionTokens::default());
        handle.send(
            vec![dch_tui::TuiMessage::User {
                text: "the fresh session's opening".to_string(),
                timestamp: chrono::Utc::now(),
                steered: false,
                unsent: false,
            }],
            crate::session::SessionTokens::default(),
        );
        handle.send_machine(MachineSnapshot {
            messages: Arc::new(vec![loopctl::message::Message::user(
                "the fresh engine's history",
            )]),
            saved_at: chrono::Utc::now(),
            compactions: 0,
            saver: None,
            paired: None,
        });
        let rotated_id = uuid::Uuid::parse_str(&rotated).expect("the rotation mints an id");
        let pending = handle
            .pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let display_ids: Vec<uuid::Uuid> = pending
            .display
            .iter()
            .map(WaitingDisplay::session_id)
            .collect();
        let machine_ids: Vec<uuid::Uuid> = pending
            .machine
            .iter()
            .map(|waiting| {
                waiting
                    .saver
                    .as_ref()
                    .expect("the publish pinned its saver")
                    .session_id()
            })
            .collect();
        drop(pending);
        assert_eq!(
            display_ids,
            vec![first, rotated_id],
            "both sessions' snapshots wait — the outgoing one is not replaced"
        );
        assert_eq!(
            machine_ids,
            vec![first, rotated_id],
            "the machine half queues per identity the same way"
        );
    }

    #[test]
    fn the_resume_reads_the_newest_queued_snapshot_for_its_identity() {
        // The live resume's read path: the newest queued halves of the
        // identity it adopts — display, totals, and the machine
        // history with its compaction count — cloned out while the
        // queue itself stays intact, so the writer still persists what
        // it holds and no other session's snapshot is mistaken for
        // this one.
        let dir = tempfile::tempdir().expect("sessions tempdir");
        let first = uuid::Uuid::new_v4();
        let saver = Arc::new(
            crate::session::SessionSaver::with_base_dir(
                first,
                "m".to_string(),
                dir.path().to_path_buf(),
            )
            .with_title(Some("the recorded title".to_string())),
        );
        let handle = TranscriptHandle::handle_without_writer(saver);
        handle.send(
            vec![dch_tui::TuiMessage::User {
                text: "the ended session's last turn".to_string(),
                timestamp: chrono::Utc::now(),
                steered: false,
                unsent: false,
            }],
            crate::session::SessionTokens::default(),
        );
        handle.send_machine(MachineSnapshot {
            messages: Arc::new(vec![loopctl::message::Message::user(
                "the engine's history",
            )]),
            saved_at: chrono::Utc::now(),
            compactions: 3,
            saver: None,
            paired: None,
        });
        let rotated = handle.rotate("m", crate::session::SessionTokens::default());
        let rotated_id = uuid::Uuid::parse_str(&rotated).expect("the rotation mints an id");
        handle.send_machine(MachineSnapshot {
            messages: Arc::new(vec![loopctl::message::Message::user(
                "the fresh engine's history",
            )]),
            saved_at: chrono::Utc::now(),
            compactions: 1,
            saver: None,
            paired: None,
        });
        handle.send(
            vec![dch_tui::TuiMessage::User {
                text: "the fresh session's opening".to_string(),
                timestamp: chrono::Utc::now(),
                steered: false,
                unsent: false,
            }],
            crate::session::SessionTokens::default(),
        );

        let ended = handle
            .latest_queued_for(first)
            .expect("the ended session's snapshot waits");
        let ended_transcript = ended
            .transcript
            .as_ref()
            .expect("the ended session's publish waits or is being written");
        assert!(
            format!("{:?}", ended_transcript.messages).contains("the ended session's last turn"),
            "the read reaches the newest publish of the identity asked for"
        );
        assert_eq!(
            ended.title.as_deref(),
            Some("the recorded title"),
            "the pinned saver's recorded name rides with the queued state"
        );
        assert!(
            matches!(&ended_transcript.machine, Some((history, 3)) if format!("{history:?}").contains("the engine's history")),
            "the machine half rides with its own compaction count"
        );
        let fresh = handle
            .latest_queued_for(rotated_id)
            .expect("the fresh session's snapshot waits");
        let fresh_transcript = fresh
            .transcript
            .as_ref()
            .expect("the fresh session's publish waits");
        assert!(
            format!("{:?}", fresh_transcript.messages).contains("the fresh session's opening"),
            "the fresh identity reads its own opening, not the ended one"
        );
        assert!(
            fresh_transcript.machine.is_none(),
            "a machine half older than the display it would pair with is judged \
             stale — the resume's derive walk covers the difference"
        );
        assert!(
            handle.latest_queued_for(uuid::Uuid::new_v4()).is_none(),
            "a stranger's identity reads nothing"
        );

        let pending = handle
            .pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        assert_eq!(
            pending.display.len(),
            2,
            "the read clones — the queue stays intact for the writer"
        );
        drop(pending);

        // The writer's take: queue entries move to the in-flight half
        // and the resume read follows them there — a write still
        // running hides nothing from the identity it belongs to.
        {
            let mut pending = handle
                .pending
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let drained_display = std::mem::take(&mut pending.display);
            let drained_machine = std::mem::take(&mut pending.machine);
            pending.in_flight_display.extend(drained_display);
            pending.in_flight_machine.extend(drained_machine);
        }
        let in_flight = handle
            .latest_queued_for(first)
            .expect("the taken snapshot stays visible while its write runs");
        assert!(
            format!(
                "{:?}",
                in_flight
                    .transcript
                    .as_ref()
                    .expect("the taken publish stays visible")
                    .messages
            )
            .contains("the ended session's last turn"),
            "the in-flight half answers the identity's read"
        );
        assert!(
            handle.latest_queued_for(uuid::Uuid::new_v4()).is_none(),
            "a stranger's identity still reads nothing from the in-flight half"
        );
    }

    #[test]
    fn a_commit_whose_transcript_the_writer_drained_still_reaches_the_resume() {
        // The transcript was written and the metadata save a later commit
        // queued still waits: no published snapshot remains in either half,
        // and a read that stopped at the transcript would answer nothing and
        // leave the resume on the file's older model and layer. The envelope
        // answers on its own, with no transcript beside it, so the resume
        // keeps the file's content under the committed overlay and model.
        let dir = tempfile::tempdir().expect("sessions tempdir");
        let id = uuid::Uuid::new_v4();
        let saver = Arc::new(crate::session::SessionSaver::with_base_dir(
            id,
            "the file's model".to_string(),
            dir.path().to_path_buf(),
        ));
        let handle = TranscriptHandle::handle_without_writer(saver);
        handle.send(
            vec![user("the written turn")],
            crate::session::SessionTokens::default(),
        );
        {
            let mut pending = handle
                .pending
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            pending.display.clear();
        }
        let mut committed = dch_config::SessionOverlay::new();
        committed.set("display.theme", toml::Value::String("nord".to_string()));
        handle.set_overlay(committed);
        handle.relabel_model("the committed model");
        assert!(
            handle.persist_metadata(),
            "the fixture: the commit's save is queued"
        );

        let queued = handle
            .latest_queued_for(id)
            .expect("the queued envelope answers with no transcript beside it");
        assert!(
            queued.transcript.is_none(),
            "nothing published remains in either half: the file's content stands"
        );
        assert_eq!(
            queued.model, "the committed model",
            "the commit's model reaches the resume ahead of the file's"
        );
        assert_eq!(
            queued.overlay.get("display.theme"),
            Some(&toml::Value::String("nord".to_string())),
            "and so does its layer"
        );
    }

    #[test]
    fn a_metadata_save_the_writer_took_names_the_envelope_of_a_transcript_in_flight() {
        // A transcript the writer took and is writing, and behind it a
        // metadata save the writer took too: both are in flight, and the
        // save is the newer envelope. The read follows the save into the
        // in-flight half rather than stopping at the transcript's older
        // saver, and the transcript is still read for its content.
        let dir = tempfile::tempdir().expect("sessions tempdir");
        let id = uuid::Uuid::new_v4();
        let saver = Arc::new(crate::session::SessionSaver::with_base_dir(
            id,
            "the file's model".to_string(),
            dir.path().to_path_buf(),
        ));
        let handle = TranscriptHandle::handle_without_writer(saver);
        handle.send(
            vec![user("the written turn")],
            crate::session::SessionTokens::default(),
        );
        let take_waiting = |handle: &TranscriptHandle| {
            let mut pending = handle
                .pending
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let drained = std::mem::take(&mut pending.display);
            pending.in_flight_display.extend(drained);
        };
        take_waiting(&handle);
        let mut committed = dch_config::SessionOverlay::new();
        committed.set("display.theme", toml::Value::String("nord".to_string()));
        handle.set_overlay(committed);
        handle.relabel_model("the committed model");
        assert!(
            handle.persist_metadata(),
            "the fixture: the save queues behind the transcript"
        );
        take_waiting(&handle);

        let queued = handle
            .latest_queued_for(id)
            .expect("the in-flight halves answer the identity's read");
        let transcript = queued
            .transcript
            .as_ref()
            .expect("the transcript in flight is still read for its content");
        assert!(
            format!("{:?}", transcript.messages).contains("the written turn"),
            "the transcript's content rides the read"
        );
        assert_eq!(
            queued.model, "the committed model",
            "and the envelope is the save's, not the transcript's older saver"
        );
        assert_eq!(
            queued.overlay.get("display.theme"),
            Some(&toml::Value::String("nord".to_string())),
            "the committed layer rides it"
        );
    }

    #[test]
    fn a_model_switch_stamps_its_layer_and_model_and_queues_one_save() {
        // The switch's stamps and its save are one locked section: with a
        // transcript waiting, the save restamps it in place with both
        // stamps and the mark comes down; with none waiting, the envelope
        // queues on its own carrying both; and a switch landing the values
        // already held queues nothing.
        let dir = tempfile::tempdir().expect("sessions tempdir");
        let id = uuid::Uuid::new_v4();
        let saver = Arc::new(crate::session::SessionSaver::with_base_dir(
            id,
            "the first model".to_string(),
            dir.path().to_path_buf(),
        ));
        let handle = TranscriptHandle::handle_without_writer(saver);
        handle.send(
            vec![user("the turn")],
            crate::session::SessionTokens::default(),
        );
        let mut switched = dch_config::SessionOverlay::new();
        switched.set(
            "api.model",
            toml::Value::String("the second model".to_string()),
        );
        assert!(
            handle.commit_model_switch(switched.clone(), "the second model"),
            "the switch queues its save over the waiting transcript"
        );
        {
            let pending = handle
                .pending
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let [WaitingDisplay::Published(waiting)] = pending.display.as_slice() else {
                panic!("one entry waits, the transcript restamped in place")
            };
            assert_eq!(
                waiting.saver.model(),
                "the second model",
                "the model is stamped on it"
            );
            assert_eq!(
                waiting.saver.overlay.get("api.model"),
                Some(&toml::Value::String("the second model".to_string())),
                "and so is the layer"
            );
        }
        assert!(
            !handle.metadata_unsaved.load(Ordering::SeqCst),
            "the mark comes down with the save"
        );

        handle.rotate("the second model", crate::session::SessionTokens::default());
        let fresh = handle.current_session_id();
        let mut moved = switched.clone();
        moved.set("display.theme", toml::Value::String("nord".to_string()));
        assert!(
            handle.commit_model_switch(moved.clone(), "the third model"),
            "with no transcript waiting, the envelope queues on its own"
        );
        {
            let pending = handle
                .pending
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let Some(WaitingDisplay::Metadata { saver: queued, .. }) = pending
                .display
                .iter()
                .find(|waiting| waiting.session_id() == fresh)
            else {
                panic!("the fresh session's save waits as the envelope alone")
            };
            assert_eq!(queued.model(), "the third model");
            assert_eq!(
                queued.overlay.get("display.theme"),
                Some(&toml::Value::String("nord".to_string()))
            );
        }
        assert!(
            !handle.commit_model_switch(moved, "the third model"),
            "a switch landing the values already held queues nothing"
        );
    }

    fn wait_until(what: &str, mut holds: impl FnMut() -> bool) {
        let started = std::time::Instant::now();
        while !holds() {
            assert!(
                started.elapsed() < std::time::Duration::from_secs(5),
                "{what} did not land within the bound"
            );
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    }

    fn owed(handle: &TranscriptHandle) -> Vec<(uuid::Uuid, String)> {
        handle
            .pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .retry
            .iter()
            .map(|entry| (entry.session_id(), entry_model(entry)))
            .collect()
    }

    fn entry_model(entry: &WaitingDisplay) -> String {
        match entry {
            WaitingDisplay::Published(snapshot) => snapshot.saver.model().to_string(),
            WaitingDisplay::Metadata { saver, .. } => saver.model().to_string(),
        }
    }

    fn written_session(
        base: &std::path::Path,
        model: &str,
    ) -> (
        uuid::Uuid,
        TranscriptHandle,
        TranscriptWorker,
        std::path::PathBuf,
    ) {
        let id = uuid::Uuid::new_v4();
        let saver = Arc::new(crate::session::SessionSaver::with_base_dir(
            id,
            model.to_string(),
            base.to_path_buf(),
        ));
        let (handle, worker) = TranscriptWorker::spawn(saver);
        handle.send(
            vec![user("the opening turn")],
            crate::session::SessionTokens::default(),
        );
        let file = base.join(id.to_string()).join("session.json");
        wait_until("the opening turn reaches the file", || file.exists());
        let dir = base.join(id.to_string());
        (id, handle, worker, dir)
    }

    fn model_on_disk(base: &std::path::Path, id: uuid::Uuid) -> Option<String> {
        crate::session::load_with_meta_in(id, base)
            .ok()
            .map(|loaded| loaded.model)
    }

    #[cfg(unix)]
    #[test]
    fn a_failed_metadata_save_stays_owed_and_is_retried() {
        use std::os::unix::fs::PermissionsExt as _;
        let base = tempfile::tempdir().expect("sessions tempdir");
        let (id, handle, worker, dir) = written_session(base.path(), "the file's model");
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o555))
            .expect("the session directory goes read-only");
        handle.relabel_model("the committed model");
        assert!(
            handle.persist_metadata(),
            "the commit queues its save over the stalled storage"
        );
        wait_until("the writer has attempted and failed the save", || {
            owed(&handle).len() == 1
        });
        assert_eq!(
            owed(&handle),
            vec![(id, "the committed model".to_string())],
            "the failed entry is owed as it was handed over, envelope and all"
        );
        assert_eq!(
            model_on_disk(base.path(), id).as_deref(),
            Some("the file's model"),
            "and the failed write changed nothing on disk"
        );

        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755))
            .expect("the directory is writable again");
        assert!(
            handle.persist_metadata(),
            "a commit with no new stamp to carry still answers true: the failed save is owed"
        );
        wait_until("the retried save lands", || {
            model_on_disk(base.path(), id).as_deref() == Some("the committed model")
        });
        assert!(owed(&handle).is_empty(), "and nothing stands owed");
        worker.join();
    }

    #[cfg(unix)]
    #[test]
    fn a_newer_save_supersedes_a_failed_older_one() {
        use std::os::unix::fs::PermissionsExt as _;
        let base = tempfile::tempdir().expect("sessions tempdir");
        let (id, handle, worker, dir) = written_session(base.path(), "the file's model");
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o555))
            .expect("the session directory goes read-only");
        handle.relabel_model("the older model");
        assert!(handle.persist_metadata(), "the older save is queued");
        wait_until("the writer owes the older save", || {
            owed(&handle).len() == 1
        });
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755))
            .expect("the directory is writable again");
        std::thread::sleep(std::time::Duration::from_millis(100));
        assert_eq!(
            model_on_disk(base.path(), id).as_deref(),
            Some("the file's model"),
            "nothing retries on its own once the storage recovers: an arrival or a commit asks"
        );

        let mut overlay = dch_config::SessionOverlay::new();
        overlay.set(
            "api.model",
            toml::Value::String("the newer model".to_string()),
        );
        assert!(
            handle.commit_model_switch(overlay, "the newer model"),
            "the newer save queues"
        );
        wait_until("the newer save lands", || {
            model_on_disk(base.path(), id).as_deref() == Some("the newer model")
        });
        assert!(
            owed(&handle).is_empty(),
            "and the older failure gave way to the newer save instead of being written behind it"
        );
        worker.join();
        assert_eq!(
            model_on_disk(base.path(), id).as_deref(),
            Some("the newer model"),
            "the file the writer left names the newer model alone"
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_quitting_writer_asks_once_more_for_what_it_owes_and_lands_it_once_storage_recovered() {
        use std::os::unix::fs::PermissionsExt as _;
        // An accepted setting whose save the storage refused is owed, and
        // nothing of the session's own asks for it again before the quit.
        // The quitting writer asks once — storage may have recovered — and
        // the join answers that nothing stands owed.
        let base = tempfile::tempdir().expect("sessions tempdir");
        let (id, handle, worker, dir) = written_session(base.path(), "the file's model");
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o555))
            .expect("the session directory goes read-only");
        handle.relabel_model("the committed model");
        assert!(
            handle.persist_metadata(),
            "the commit queues its save over the stalled storage"
        );
        wait_until("the writer has attempted and failed the save", || {
            owed(&handle).len() == 1
        });
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755))
            .expect("the directory is writable again");
        drop(handle);
        assert_eq!(
            worker.join(),
            0,
            "the quit asks once more for the owed save, the storage answers, and nothing \
             stands owed"
        );
        assert_eq!(
            model_on_disk(base.path(), id).as_deref(),
            Some("the committed model"),
            "with no publication or commit after the failure: the join's own ask landed it"
        );
    }

    fn file_of(base: &std::path::Path, id: uuid::Uuid) -> std::path::PathBuf {
        base.join(id.to_string()).join("session.json")
    }

    fn user_texts(held: &crate::session::LoadedSession) -> Vec<String> {
        held.messages
            .iter()
            .filter_map(|message| match message {
                TuiMessage::User { text, .. } => Some(text.clone()),
                _ => None,
            })
            .collect()
    }

    fn drained(handle: &TranscriptHandle) -> bool {
        let pending = handle
            .pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        pending.display.is_empty()
            && pending.in_flight_display.is_empty()
            && pending.retry.is_empty()
    }

    #[cfg(unix)]
    #[test]
    fn a_retry_gives_way_to_another_instance_s_newer_save_of_the_session() {
        use std::os::unix::fs::PermissionsExt as _;
        let base = tempfile::tempdir().expect("sessions tempdir");
        let id = uuid::Uuid::new_v4();
        let saver = Arc::new(crate::session::SessionSaver::with_base_dir(
            id,
            "the file's model".to_string(),
            base.path().to_path_buf(),
        ));
        let (handle, worker) = TranscriptWorker::spawn(Arc::clone(&saver));
        let opening = user("the opening turn");
        handle.send(
            vec![opening.clone()],
            crate::session::SessionTokens::default(),
        );
        let dir = base.path().join(id.to_string());
        wait_until("the opening turn reaches the file", || {
            crate::session::load_with_meta_in(id, base.path()).is_ok()
        });
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o555))
            .expect("the session directory goes read-only");
        handle.send(
            vec![opening.clone(), user("A's unsaved turn")],
            crate::session::SessionTokens::default(),
        );
        wait_until("A's publish is attempted and fails", || {
            owed(&handle).len() == 1
        });
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755))
            .expect("the directory is writable again");
        // B's rows share the opening turn's value: the give-way is about its own turn.
        let other = crate::session::SessionSaver::with_base_dir(
            id,
            "the file's model".to_string(),
            base.path().to_path_buf(),
        )
        .settled();
        other
            .save_at(
                &[opening.clone(), user("B's newer turn")],
                crate::session::SessionTokens::default(),
                chrono::Utc::now(),
            )
            .expect("the other instance's save lands");
        assert!(
            handle.persist_metadata(),
            "the commit asks for the owed save back, and the retry fires"
        );
        wait_until("the retry is attempted and gives way", || drained(&handle));
        assert!(
            owed(&handle).is_empty(),
            "not owed again: a retry would write older turns over the newer file"
        );
        let held = crate::session::load_with_meta_in(id, base.path()).expect("the file");
        assert_eq!(
            user_texts(&held),
            vec!["the opening turn".to_string(), "B's newer turn".to_string()],
            "the file holds the other instance's newer rows"
        );
        handle.send(
            vec![opening, user("A's unsaved turn"), user("A's later turn")],
            crate::session::SessionTokens::default(),
        );
        wait_until("A's next publish lands", || {
            crate::session::load_with_meta_in(id, base.path())
                .is_ok_and(|held| user_texts(&held).contains(&"A's later turn".to_string()))
        });
        drop(handle);
        assert_eq!(worker.join(), 0, "nothing stands owed at the quit");
    }

    #[cfg(unix)]
    #[test]
    fn a_retry_lands_when_nothing_moved_under_it() {
        use std::os::unix::fs::PermissionsExt as _;
        let base = tempfile::tempdir().expect("sessions tempdir");
        let id = uuid::Uuid::new_v4();
        let saver = Arc::new(crate::session::SessionSaver::with_base_dir(
            id,
            "the file's model".to_string(),
            base.path().to_path_buf(),
        ));
        let (handle, worker) = TranscriptWorker::spawn(Arc::clone(&saver));
        let opening = user("the opening turn");
        let later = user("the unsaved turn");
        handle.send(
            vec![opening.clone()],
            crate::session::SessionTokens::default(),
        );
        let dir = base.path().join(id.to_string());
        wait_until("the opening turn reaches the file", || {
            crate::session::load_with_meta_in(id, base.path()).is_ok()
        });
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o555))
            .expect("the session directory goes read-only");
        handle.send(
            vec![opening.clone(), later.clone()],
            crate::session::SessionTokens::default(),
        );
        wait_until("the publish is attempted and fails", || {
            owed(&handle).len() == 1
        });
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755))
            .expect("the directory is writable again");
        assert!(handle.persist_metadata(), "the owed save is queued again");
        wait_until("the retry lands", || drained(&handle));
        let held = crate::session::load_with_meta_in(id, base.path()).expect("the file");
        assert_eq!(
            held.messages,
            vec![opening, later],
            "the file as it stood was the retry's own past: the retry's rows land over it"
        );
        drop(handle);
        assert_eq!(worker.join(), 0);
    }

    fn owed_kinds(handle: &TranscriptHandle) -> Vec<&'static str> {
        let pending = handle
            .pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        pending
            .retry
            .iter()
            .map(|waiting| match waiting {
                WaitingDisplay::Published(_) => "transcript",
                WaitingDisplay::Metadata { .. } => "envelope",
            })
            .collect()
    }

    fn waiting_kinds(handle: &TranscriptHandle) -> Vec<&'static str> {
        let pending = handle
            .pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        pending
            .display
            .iter()
            .map(|waiting| match waiting {
                WaitingDisplay::Published(_) => "transcript",
                WaitingDisplay::Metadata { .. } => "envelope",
            })
            .collect()
    }

    #[test]
    fn an_older_owed_transcript_behind_a_newer_envelope_in_the_pool_supersedes_nothing() {
        let (saver, dir, id) = worker_saver();
        let handle = TranscriptHandle::handle_without_writer(Arc::clone(&saver));
        let opened = user("the opening turn");
        handle.send(
            vec![opened.clone()],
            crate::session::SessionTokens::default(),
        );
        let transcript = take_as_the_writer(&handle);
        let mut theme = dch_config::SessionOverlay::new();
        theme.set("display.theme", toml::Value::String("nord".to_string()));
        handle.set_overlay(theme.clone());
        assert!(
            handle.persist_metadata(),
            "the envelope waits behind the transcript"
        );
        let envelope = take_as_the_writer(&handle);
        {
            let mut pending = handle
                .pending
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            pending.retry.push(envelope.clone());
            pending.retry.push(transcript.clone());
            pending.in_flight_display.clear();
            drop(pending);
            assert!(
                envelope.revision() > transcript.revision(),
                "the envelope was queued after the transcript"
            );
        }
        assert_eq!(
            owed_kinds(&handle),
            vec!["envelope", "transcript"],
            "the pool in the order the writes failed"
        );
        assert!(handle.persist_metadata(), "the commit moves both back");
        assert_eq!(
            waiting_kinds(&handle),
            vec!["envelope", "transcript"],
            "both: the older transcript behind the newer envelope supersedes nothing"
        );
        take_both(&handle);
        let pending = Arc::clone(&handle.pending);
        let envelope = pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .display_front()
            .expect("the envelope first");
        let WaitingDisplay::Metadata { saver, .. } = &envelope else {
            panic!("the envelope first")
        };
        saver
            .save_at(
                std::slice::from_ref(&opened),
                crate::session::SessionTokens::default(),
                envelope.stamped_at(),
            )
            .expect("the envelope's write carries its theme");
        pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .settle_display_write(&envelope, true);
        let transcript = pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .display_front()
            .expect("the transcript behind it");
        let WaitingDisplay::Published(snapshot) = &transcript else {
            panic!("the transcript")
        };
        snapshot
            .saver
            .save_at_typed(
                &[opened, user("the unsaved turn")],
                snapshot.tokens,
                snapshot.saved_at,
                true,
            )
            .expect("the transcript's rows land under the theme");
        let held = crate::session::load_with_meta_in(id, dir.path()).expect("the file");
        assert_eq!(
            held.overlay.get("display.theme"),
            Some(&toml::Value::String("nord".to_string())),
            "the newer envelope's setting stands"
        );
        assert_eq!(
            user_texts(&held),
            vec![
                "the opening turn".to_string(),
                "the unsaved turn".to_string()
            ],
            "and the older transcript's rows beneath it"
        );
    }

    #[test]
    fn an_owed_transcript_stays_owed_behind_a_newer_envelope() {
        let (saver, _dir, _id) = worker_saver();
        let handle = TranscriptHandle::handle_without_writer(Arc::clone(&saver));
        handle.send(
            vec![user("the completed turn")],
            crate::session::SessionTokens::default(),
        );
        let transcript = take_as_the_writer(&handle);
        handle.relabel_model("the committed model");
        assert!(
            handle.persist_metadata(),
            "the commit queues its envelope behind the transcript in flight"
        );
        let envelope = take_as_the_writer(&handle);
        {
            let mut pending = handle
                .pending
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            pending.settle_display_write(&transcript, false);
            pending.settle_display_write(&envelope, false);
        }
        assert_eq!(
            owed_kinds(&handle),
            vec!["transcript", "envelope"],
            "both writes failed: the transcript and the envelope are owed"
        );
        assert!(
            handle.persist_metadata(),
            "the commit moves the owed saves back"
        );
        assert_eq!(
            waiting_kinds(&handle),
            vec!["transcript", "envelope"],
            "the transcript goes back first and the envelope behind it: an envelope carries no rows and retires none"
        );
    }

    #[test]
    fn an_owed_envelope_gives_way_to_a_waiting_transcript_but_not_vice_versa() {
        let (saver, _dir, _id) = worker_saver();
        let handle = TranscriptHandle::handle_without_writer(Arc::clone(&saver));
        handle.send(
            vec![user("the completed turn")],
            crate::session::SessionTokens::default(),
        );
        let transcript = take_as_the_writer(&handle);
        handle.relabel_model("the committed model");
        assert!(
            handle.persist_metadata(),
            "the envelope waits behind the transcript"
        );
        {
            let mut pending = handle
                .pending
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            pending.settle_display_write(&transcript, false);
        }
        assert_eq!(
            owed_kinds(&handle),
            vec!["transcript"],
            "the transcript alone is owed"
        );
        assert_eq!(
            waiting_kinds(&handle),
            vec!["envelope"],
            "behind the envelope that waits"
        );
        assert!(
            handle.persist_metadata(),
            "the transcript moves back; the waiting envelope does not retire it"
        );
        assert_eq!(owed_kinds(&handle), Vec::<&str>::new());
        assert_eq!(
            waiting_kinds(&handle),
            vec!["transcript", "envelope"],
            "ahead of the envelope that waits"
        );

        let (saver, _dir, _id) = worker_saver();
        let handle = TranscriptHandle::handle_without_writer(Arc::clone(&saver));
        handle.send(
            vec![user("the completed turn")],
            crate::session::SessionTokens::default(),
        );
        let transcript = take_as_the_writer(&handle);
        handle.relabel_model("the committed model");
        assert!(
            handle.persist_metadata(),
            "the envelope waits behind the transcript"
        );
        {
            let mut pending = handle
                .pending
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            pending.settle_display_write(&transcript, true);
            let envelope = pending.display.remove(0);
            pending.in_flight_display.push(envelope.clone());
            pending.settle_display_write(&envelope, false);
        }
        assert_eq!(owed_kinds(&handle), vec!["envelope"]);
        handle.send(
            vec![user("the completed turn"), user("the next turn")],
            crate::session::SessionTokens::default(),
        );
        assert!(
            owed_kinds(&handle).is_empty(),
            "the owed envelope gives way"
        );
        assert_eq!(
            waiting_kinds(&handle),
            vec!["transcript"],
            "to the waiting transcript, which carries its envelope"
        );
    }

    // The writer owes T0 — the completed turn's rows, on a detached saver a
    // first resume restamped it into — and, behind it, M1, a theme commit's
    // envelope. A second live resume reads T0's rows and M1's envelope and
    // adopts by M1's stamp; the resumed display shows T0's rows, and only a
    // transcript write lands them. T0 is requeued under the adopted saver —
    // its fields, so its write carries the adopted theme with the rows; a
    // detached record holds no mark of the commit — and an idle exit's drain
    // lands it.
    #[test]
    fn a_resume_over_an_owed_transcript_keeps_its_rows_owed_until_they_land() {
        let (saver, dir, id) = worker_saver();
        let handle = TranscriptHandle::handle_without_writer(Arc::clone(&saver));
        let completed = user("the completed turn");
        handle.send(
            vec![completed.clone()],
            crate::session::SessionTokens::default(),
        );
        let first = take_as_the_writer(&handle);
        let first_at = first.stamped_at();
        handle.retarget(
            id,
            "worker-model",
            None,
            None,
            AdoptedState {
                overlay: dch_config::SessionOverlay::new(),
                history: Vec::new(),
                adopted_at: first_at,
                tokens: crate::session::SessionTokens::default(),
                refused: Vec::new(),
                standing: None,
                superseded: false,
                read_through: 0,
            },
        );
        let transcript = {
            let mut pending = handle
                .pending
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let restamped = pending.in_flight_display.remove(0);
            assert!(
                restamped.saver().detached_from(&saver),
                "the fixture: the first resume restamped the transcript into a detached saver"
            );
            pending.in_flight_display.push(restamped.clone());
            restamped
        };
        let mut nord = dch_config::SessionOverlay::new();
        nord.set("display.theme", toml::Value::String("nord".to_string()));
        handle.set_overlay(nord.clone());
        assert!(
            handle.persist_metadata(),
            "the envelope waits behind the transcript"
        );
        let envelope = take_as_the_writer(&handle);
        {
            let mut pending = handle
                .pending
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            pending.settle_display_write(&transcript, false);
            pending.settle_display_write(&envelope, false);
        }
        assert_eq!(owed_kinds(&handle), vec!["transcript", "envelope"]);
        let read = handle.latest_queued_for(id).expect("the queued state");
        assert_eq!(
            read.overlay.get("display.theme"),
            Some(&toml::Value::String("nord".to_string())),
            "the envelope is the commit's"
        );
        assert!(
            read.transcript
                .as_ref()
                .is_some_and(|queued| queued.messages == vec![completed.clone()]),
            "and the rows are the owed transcript's: the display the resume adopts"
        );
        handle.retarget(
            id,
            "worker-model",
            None,
            None,
            AdoptedState {
                overlay: nord.clone(),
                history: Vec::new(),
                adopted_at: envelope.stamped_at(),
                tokens: crate::session::SessionTokens::default(),
                refused: Vec::new(),
                standing: None,
                superseded: false,
                read_through: 0,
            },
        );
        assert!(owed_kinds(&handle).is_empty(), "nothing stays owed");
        let rows = take_as_the_writer(&handle);
        let WaitingDisplay::Published(snapshot) = &rows else {
            panic!("the transcript goes back first")
        };
        assert!(snapshot.retried, "as the retry of its failed write");
        assert!(
            settled_as_the_writer(&handle, &rows).is_none(),
            "an idle exit's drain lands it"
        );
        let held = crate::session::load_with_meta_in(id, dir.path()).expect("the file");
        assert_eq!(
            user_texts(&held),
            vec!["the completed turn".to_string()],
            "the completed turn's rows reach the file"
        );
        assert_eq!(
            held.overlay.get("display.theme"),
            Some(&toml::Value::String("nord".to_string())),
            "with the adopted theme, from the adopted saver the transcript was requeued under"
        );
    }

    // A's file stands, and the writer owes M1 for A, a theme commit's envelope
    // whose write failed. The handle switches to B, and M1, back in the queue
    // behind the switch, fails again: it stays owed for A while B stands open.
    // Switching back to A under a standing flag resumes M1 — the newest queued
    // record: M1 is requeued from the owed half under the adopted saver, whose
    // standing mark its write lands with the theme. The retarget pins nothing
    // more, since M1 was restamped — M1's own saver carries the theme alone.
    #[test]
    fn an_owed_envelope_the_resume_adopted_is_requeued_under_the_adopted_saver() {
        let (saver, dir, id) = worker_saver();
        let handle = TranscriptHandle::handle_without_writer(Arc::clone(&saver));
        handle.send(
            vec![user("the completed turn")],
            crate::session::SessionTokens::default(),
        );
        let rows = take_as_the_writer(&handle);
        assert!(
            settled_as_the_writer(&handle, &rows).is_none(),
            "A's file stands"
        );
        let mut nord = dch_config::SessionOverlay::new();
        nord.set("display.theme", toml::Value::String("nord".to_string()));
        handle.set_overlay(nord.clone());
        assert!(handle.persist_metadata(), "the envelope waits");
        let owed = take_as_the_writer(&handle);
        let owed_at = owed.stamped_at();
        {
            let mut pending = handle
                .pending
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            pending.settle_display_write(&owed, false);
        }
        assert_eq!(owed_kinds(&handle), vec!["envelope"]);
        let other = uuid::Uuid::new_v4();
        handle.retarget(
            other,
            "worker-model",
            None,
            None,
            AdoptedState {
                overlay: dch_config::SessionOverlay::new(),
                history: Vec::new(),
                adopted_at: chrono::Utc::now(),
                tokens: crate::session::SessionTokens::default(),
                refused: Vec::new(),
                standing: None,
                superseded: false,
                read_through: 0,
            },
        );
        let again = take_as_the_writer(&handle);
        assert_eq!(
            again.session_id(),
            id,
            "the switch put M1 back in the queue ahead of it"
        );
        {
            let mut pending = handle
                .pending
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            pending.settle_display_write(&again, false);
        }
        assert_eq!(
            owed_kinds(&handle),
            vec!["envelope"],
            "M1 is owed for A while B stands open"
        );
        let mut adopted = nord.clone();
        adopted.set(
            "runner.permission_mode",
            toml::Value::String(dch_config::PermissionMode::ReadOnly.as_str().to_string()),
        );
        handle.retarget(
            id,
            "worker-model",
            None,
            Some(dch_config::PermissionMode::ReadOnly),
            AdoptedState {
                overlay: adopted,
                history: Vec::new(),
                adopted_at: owed_at,
                tokens: crate::session::SessionTokens::default(),
                refused: Vec::new(),
                standing: Some(dch_config::PermissionMode::ReadOnly),
                superseded: false,
                read_through: 0,
            },
        );
        assert!(
            owed_kinds(&handle).is_empty(),
            "the owed envelope is requeued"
        );
        let envelope = take_as_the_writer(&handle);
        assert!(
            matches!(envelope, WaitingDisplay::Metadata { .. }),
            "the envelope goes back first"
        );
        assert!(
            settled_as_the_writer(&handle, &envelope).is_none(),
            "an idle exit's drain lands it"
        );
        let held = crate::session::load_with_meta_in(id, dir.path()).expect("the file");
        assert_eq!(
            held.permission_mode,
            Some(dch_config::PermissionMode::ReadOnly),
            "the flag's mode, from the adopted saver the envelope was requeued under"
        );
        assert_eq!(
            held.overlay.get("display.theme"),
            Some(&toml::Value::String("nord".to_string())),
            "over the commit's theme"
        );
    }

    #[test]
    fn a_superseded_retirement_carries_the_waiting_marks_before_the_in_flight_ones() {
        // A commit restamps nord onto the waiting T0, and an adoption
        // restamps it again onto a record of its own that carries nord; the
        // writer takes it. T1 then waits and a later commit restamps light
        // onto it. A superseded retarget carries the waiting T1's marks
        // before the in-flight T0's, as push_metadata reads them: light
        // claims the theme, and the save that lands the carried marks
        // writes light.
        let (saver, dir, id) = worker_saver();
        saver
            .save_at_typed(
                &[user("the opening turn")],
                crate::session::SessionTokens::default(),
                chrono::Utc::now(),
                false,
            )
            .expect("the file stands");
        let handle = TranscriptHandle::handle_without_writer(Arc::clone(&saver));
        handle.send(
            vec![user("T0's turn")],
            crate::session::SessionTokens::default(),
        );
        let mut nord = dch_config::SessionOverlay::new();
        nord.set("display.theme", toml::Value::String("nord".to_string()));
        handle.set_overlay(nord.clone());
        assert!(
            handle.persist_metadata(),
            "the commit restamps nord onto the waiting T0"
        );
        let adopted_at = handle.latest_queued_for(id).expect("T0 waits").saved_at;
        handle.retarget(
            id,
            "worker-model",
            None,
            None,
            AdoptedState {
                overlay: nord.clone(),
                history: Vec::new(),
                adopted_at,
                tokens: crate::session::SessionTokens::default(),
                refused: Vec::new(),
                standing: None,
                superseded: false,
                read_through: 0,
            },
        );
        let t0 = take_as_the_writer(&handle);
        assert!(
            t0.saver().detached_from(&saver),
            "the fixture: the adoption restamped T0 onto a record of its own"
        );
        handle.send(
            vec![user("T1's turn")],
            crate::session::SessionTokens::default(),
        );
        let mut light = dch_config::SessionOverlay::new();
        light.set("display.theme", toml::Value::String("light".to_string()));
        handle.set_overlay(light.clone());
        assert!(
            handle.persist_metadata(),
            "the later commit restamps light onto the waiting T1"
        );
        {
            let pending = handle
                .pending
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let [waiting] = &pending.display[..] else {
                panic!("the fixture: T1 alone waits: {}", pending.display.len())
            };
            let WaitingDisplay::Published(snapshot) = waiting else {
                panic!("T1 is a transcript")
            };
            assert_eq!(
                snapshot
                    .saver
                    .settings_over_the_file()
                    .into_parts()
                    .3
                    .get("display.theme"),
                Some(&toml::Value::String("light".to_string())),
                "the fixture: the waiting entry carries light"
            );
            assert_eq!(
                t0.saver()
                    .settings_over_the_file()
                    .into_parts()
                    .3
                    .get("display.theme"),
                Some(&toml::Value::String("nord".to_string())),
                "the fixture: the in-flight entry carries nord"
            );
        }
        handle.retarget(
            id,
            "worker-model",
            None,
            None,
            AdoptedState {
                overlay: dch_config::SessionOverlay::new(),
                history: Vec::new(),
                adopted_at: chrono::Utc::now(),
                tokens: crate::session::SessionTokens::default(),
                refused: Vec::new(),
                standing: None,
                superseded: true,
                read_through: 0,
            },
        );
        let adopted = handle
            .saver
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        assert_eq!(
            adopted
                .settings_over_the_file()
                .into_parts()
                .3
                .get("display.theme"),
            Some(&toml::Value::String("light".to_string())),
            "the newer waiting mark claims the theme before the older in-flight one"
        );
        assert!(
            adopted.rewrite_metadata().expect("the save lands"),
            "the file stood"
        );
        assert_eq!(
            crate::session::load_with_meta_in(id, dir.path())
                .expect("the file")
                .overlay
                .get("display.theme"),
            Some(&toml::Value::String("light".to_string())),
            "and the persisted theme is light"
        );
    }

    #[test]
    fn a_superseded_retirement_reports_only_the_publishes_after_the_read() {
        // The writer holds T0 in flight and T1 waits when the resume reads
        // the queue. Both are set aside with the superseded rows, and
        // neither is reported: the resume read them, and what it read was
        // the operator's to see adopted.
        let (saver, _dir, id) = worker_saver();
        let handle = TranscriptHandle::handle_without_writer(Arc::clone(&saver));
        handle.send(
            vec![user("turn A")],
            crate::session::SessionTokens::default(),
        );
        let held = take_as_the_writer(&handle);
        handle.send(
            vec![user("turn A"), user("turn B")],
            crate::session::SessionTokens::default(),
        );
        let read_through = handle.read_through();
        let set_aside = handle.retarget(
            id,
            "worker-model",
            None,
            None,
            AdoptedState {
                overlay: dch_config::SessionOverlay::new(),
                history: Vec::new(),
                adopted_at: held.stamped_at(),
                tokens: crate::session::SessionTokens::default(),
                refused: Vec::new(),
                standing: None,
                superseded: true,
                read_through,
            },
        );
        assert!(
            set_aside.is_empty(),
            "nothing the resume read is reported, in flight or waiting: {set_aside:?}"
        );

        // A reply publishes after the read instead, replacing the waiting
        // entry as the newest of its session. It is set aside with the
        // superseded rows all the same — its lineage predates the kept
        // record — and it is the one the operator would miss, so it alone
        // is reported, by the prompt it answered.
        let (saver, _dir, id) = worker_saver();
        let handle = TranscriptHandle::handle_without_writer(Arc::clone(&saver));
        handle.send(
            vec![user("turn A"), user("turn B")],
            crate::session::SessionTokens::default(),
        );
        let held = take_as_the_writer(&handle);
        handle.send(
            vec![user("turn A"), user("turn B")],
            crate::session::SessionTokens::default(),
        );
        let read_through = handle.read_through();
        handle.send(
            vec![
                user("turn A"),
                user("turn B"),
                user("turn C"),
                user("turn D's reply"),
            ],
            crate::session::SessionTokens::default(),
        );
        let set_aside = handle.retarget(
            id,
            "worker-model",
            None,
            None,
            AdoptedState {
                overlay: dch_config::SessionOverlay::new(),
                history: Vec::new(),
                adopted_at: held.stamped_at(),
                tokens: crate::session::SessionTokens::default(),
                refused: Vec::new(),
                standing: None,
                superseded: true,
                read_through,
            },
        );
        assert_eq!(
            set_aside,
            vec![LatePublish {
                prompt: Some("turn D's reply".to_string()),
                rows: 4,
            }],
            "the publish after the read alone is reported"
        );
    }

    #[test]
    fn a_superseded_in_flight_transcript_gives_way_at_its_write() {
        // The writer has taken T1 ([A, B]) when another instance lands
        // [A, B, C] and the resume keeps that record. The retarget marks the
        // in-flight T1 as a retry, so its write is judged against the file's
        // rows and gives way; a fresh publish lands over the record the
        // resume selected, rows unchecked.
        let (saver, dir, id) = worker_saver();
        let handle = TranscriptHandle::handle_without_writer(Arc::clone(&saver));
        let a = user("turn A");
        let b = user("turn B");
        handle.send(
            vec![a.clone(), b.clone()],
            crate::session::SessionTokens::default(),
        );
        let taken = take_as_the_writer(&handle);
        crate::session::SessionSaver::with_base_dir(
            id,
            "worker-model".to_string(),
            dir.path().to_path_buf(),
        )
        .save_at_typed(
            &[a, b, user("turn C")],
            crate::session::SessionTokens::default(),
            chrono::Utc::now(),
            false,
        )
        .expect("the other instance's record lands");
        handle.retarget(
            id,
            "worker-model",
            None,
            None,
            AdoptedState {
                overlay: dch_config::SessionOverlay::new(),
                history: Vec::new(),
                adopted_at: taken.stamped_at(),
                tokens: crate::session::SessionTokens::default(),
                refused: Vec::new(),
                standing: None,
                superseded: true,
                read_through: 0,
            },
        );
        {
            let pending = handle
                .pending
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let Some(WaitingDisplay::Published(snapshot)) = pending.in_flight_display.first()
            else {
                panic!("the writer still holds T1")
            };
            assert!(
                snapshot.retried,
                "marked as a retry, so its write is judged against the file"
            );
        }
        let pending = Arc::clone(&handle.pending);
        let front = {
            let guard = pending
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            guard.display_front()
        };
        TranscriptWorker::write_taken(&pending, front, None, false);
        let held = crate::session::load_with_meta_in(id, dir.path()).expect("the file stands");
        assert!(
            held.messages
                .iter()
                .any(|message| matches!(message, dch_tui::TuiMessage::User { text, .. } if text == "turn C")),
            "the kept record stands: T1's write gave way to the file's rows"
        );
        assert!(
            owed_kinds(&handle).is_empty(),
            "and nothing lies owed: a write that gave way is settled, not owed"
        );
    }

    #[test]
    fn the_resume_s_envelope_is_the_newest_by_revision_whatever_half_it_waits_in() {
        // T0 (revision 1) is spliced back ahead of M1 (revision 2, the theme),
        // which the writer holds in flight. By queue location T0 would be the
        // envelope and the resume would adopt the theme the session moved
        // past; by revision it is M1's, and the content is still T0's.
        let (saver, _dir, id) = worker_saver();
        let handle = TranscriptHandle::handle_without_writer(Arc::clone(&saver));
        handle.send(
            vec![user("the completed turn")],
            crate::session::SessionTokens::default(),
        );
        let transcript = take_as_the_writer(&handle);
        let mut nord = dch_config::SessionOverlay::new();
        nord.set("display.theme", toml::Value::String("nord".to_string()));
        handle.set_overlay(nord.clone());
        assert!(
            handle.persist_metadata(),
            "the envelope waits behind the transcript"
        );
        let envelope = take_as_the_writer(&handle);
        {
            let mut pending = handle
                .pending
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            pending.settle_display_write(&transcript, false);
        }
        assert!(handle.persist_metadata(), "the transcript moves back ahead");
        {
            let pending = handle
                .pending
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            assert!(
                matches!(pending.display.first(), Some(WaitingDisplay::Published(_)))
                    && matches!(
                        pending.in_flight_display.first(),
                        Some(WaitingDisplay::Metadata { .. })
                    ),
                "the fixture: the transcript waits, the envelope is in flight"
            );
            assert!(
                envelope.revision() > pending.display[0].revision(),
                "and the envelope is the newer by revision"
            );
        }
        let read = handle.latest_queued_for(id).expect("the queued state");
        assert_eq!(
            read.overlay.get("display.theme"),
            Some(&toml::Value::String("nord".to_string())),
            "the envelope is the newest by revision, not the first by location"
        );
        assert!(
            read.transcript.is_some(),
            "and the content is still the transcript's, read apart"
        );
    }

    #[test]
    fn a_commit_that_restamps_a_waiting_transcript_makes_its_envelope_the_newest() {
        // T0 (revision 1) waits while M1 (revision 2, the theme) is in
        // flight. A later commit of the statusline finds no waiting metadata
        // save to replace and no room beside the in-flight one, so it
        // restamps T0 in place: T0's envelope takes a fresh count and is the
        // newest — the resume adopts the statusline with M1's theme — while
        // the revision its snapshot is paired by stands where it was.
        let (saver, _dir, id) = worker_saver();
        let handle = TranscriptHandle::handle_without_writer(Arc::clone(&saver));
        handle.send(
            vec![user("the completed turn")],
            crate::session::SessionTokens::default(),
        );
        let transcript = take_as_the_writer(&handle);
        let mut nord = dch_config::SessionOverlay::new();
        nord.set("display.theme", toml::Value::String("nord".to_string()));
        handle.set_overlay(nord.clone());
        assert!(
            handle.persist_metadata(),
            "the envelope waits behind the transcript"
        );
        let envelope = take_as_the_writer(&handle);
        {
            let mut pending = handle
                .pending
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            pending.settle_display_write(&transcript, false);
        }
        assert!(handle.persist_metadata(), "the transcript moves back ahead");
        {
            let pending = handle
                .pending
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            assert!(
                matches!(pending.display.first(), Some(WaitingDisplay::Published(_)))
                    && matches!(
                        pending.in_flight_display.first(),
                        Some(WaitingDisplay::Metadata { .. })
                    ),
                "the fixture: the transcript waits, the envelope is in flight"
            );
        }
        let mut short = nord.clone();
        short.set(
            "display.statusline",
            toml::Value::String("short".to_string()),
        );
        handle.set_overlay(short);
        assert!(
            handle.persist_metadata(),
            "the commit restamps the waiting transcript in place"
        );
        {
            let pending = handle
                .pending
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let Some(WaitingDisplay::Published(snapshot)) = pending.display.first() else {
                panic!("the transcript still waits")
            };
            assert!(
                snapshot.revision < envelope.revision(),
                "its pairing revision stands below the in-flight save's"
            );
            assert_eq!(
                snapshot.envelope_revision,
                envelope.revision() + 1,
                "while its envelope took a fresh count past the in-flight save's"
            );
        }
        let read = handle.latest_queued_for(id).expect("the queued state");
        assert_eq!(
            read.overlay.get("display.statusline"),
            Some(&toml::Value::String("short".to_string())),
            "the resume adopts the accepted statusline"
        );
        assert_eq!(
            read.overlay.get("display.theme"),
            Some(&toml::Value::String("nord".to_string())),
            "with the in-flight save's theme, carried into the restamp"
        );
        assert!(
            read.transcript.is_some(),
            "and the content is still the transcript's, read apart"
        );
    }

    #[test]
    fn an_owed_transcript_moves_back_into_the_writer_s_way_as_a_retry() {
        let (saver, _dir, id) = worker_saver();
        let handle = TranscriptHandle::handle_without_writer(Arc::clone(&saver));
        let opened = user("the opening turn");
        handle.send(vec![opened], crate::session::SessionTokens::default());
        let attempted = take_as_the_writer(&handle);
        let WaitingDisplay::Published(fresh) = &attempted else {
            panic!("a publish is a transcript")
        };
        assert!(!fresh.retried, "a publish is fresh");
        let retried_flags = |handle: &TranscriptHandle| {
            handle
                .pending
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .display
                .iter()
                .map(|waiting| match waiting {
                    WaitingDisplay::Published(snapshot) => snapshot.retried,
                    WaitingDisplay::Metadata { .. } => false,
                })
                .collect::<Vec<_>>()
        };
        let fail = |attempted: &WaitingDisplay| {
            let mut pending = handle
                .pending
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            pending.settle_display_write(attempted, false);
        };
        fail(&attempted);
        assert_eq!(owed(&handle), vec![(id, "worker-model".to_string())]);
        assert!(
            handle.persist_metadata(),
            "the commit moves the owed save back into the writer's way"
        );
        assert_eq!(
            retried_flags(&handle),
            vec![true],
            "as the retry of a failed write"
        );
        let again = take_as_the_writer(&handle);
        fail(&again);
        handle.send_machine(machine(vec![loopctl::message::Message::user(
            "a machine read",
        )]));
        assert_eq!(
            retried_flags(&handle),
            vec![true],
            "and an arrival splices it back the same way, ahead of nothing newer"
        );
        let pending = handle
            .pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        assert!(pending.retry.is_empty(), "nothing stays owed");
        assert_eq!(pending.machine.len(), 1, "the machine read waits behind it");
    }

    fn take_both(handle: &TranscriptHandle) {
        let mut pending = handle
            .pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let display = std::mem::take(&mut pending.display);
        pending.in_flight_display.extend(display);
        let machine = std::mem::take(&mut pending.machine);
        pending.in_flight_machine.extend(machine);
    }

    #[test]
    fn a_machine_snapshot_waits_for_its_own_transcript_whatever_sits_ahead_of_it() {
        let (saver, dir, _first) = worker_saver();
        let handle = TranscriptHandle::handle_without_writer(Arc::clone(&saver));
        handle.relabel_model("A's committed model");
        assert!(
            handle.persist_metadata(),
            "A's envelope waits for the writer"
        );
        let second = handle.rotate("worker-model", crate::session::SessionTokens::default());
        let id = uuid::Uuid::parse_str(&second).expect("the fresh session's id");
        assert!(
            handle
                .send_pair_as(
                    Some(id),
                    vec![user("B's turn")],
                    Some(crate::session::SessionTokens::default()),
                    Some(machine(vec![loopctl::message::Message::user(
                        "B's history"
                    )]))
                )
                .unwrap_or(false),
            "B's turn is published with its history"
        );
        let pending = Arc::clone(&handle.pending);
        let fronts = || {
            let guard = pending
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            (guard.display_front(), guard.machine_front())
        };
        take_both(&handle);
        let (display, machine_front) = fronts();
        assert!(
            matches!(display, Some(WaitingDisplay::Metadata { .. })) && machine_front.is_none(),
            "A's envelope is at the display front, and B's history is nobody's write yet: \
             the transcript it was published with is not the front"
        );
        TranscriptWorker::write_taken(&pending, display, machine_front, false);
        {
            let guard = pending
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            assert_eq!(
                guard.in_flight_machine.len(),
                1,
                "B's history waits: A's envelope is not the transcript it was taken with"
            );
            assert!(matches!(
                guard.in_flight_display.first(),
                Some(WaitingDisplay::Published(_))
            ));
        }
        let (display, machine_front) = fronts();
        TranscriptWorker::write_taken(&pending, display, machine_front, false);
        {
            let guard = pending
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            assert!(
                guard.in_flight_machine.is_empty() && guard.in_flight_display.is_empty(),
                "the pair is written and nothing waits"
            );
        }
        let display = crate::session::load_with_meta_in(id, dir.path()).expect("B's file");
        let (history, _) =
            crate::session::load_machine_in(id, dir.path(), display.saved_at, display.publication)
                .expect("B's history shares its transcript's publication");
        assert_eq!(
            history
                .iter()
                .map(loopctl::message::Message::text_content)
                .collect::<Vec<_>>(),
            vec!["B's history".to_string()]
        );
        let later = user("B's later turn");
        let mut newest: Option<WaitingDisplay> = None;
        for turn in ["B's third turn", "B's fourth turn"] {
            handle.send(
                vec![later.clone(), user(turn)],
                crate::session::SessionTokens::default(),
            );
            newest = Some(take_as_the_writer(&handle));
        }
        let Some(WaitingDisplay::Published(fourth)) = newest.as_ref() else {
            panic!("the newest transcript")
        };
        let fourth = fourth.clone();
        handle.send_machine(machine(vec![loopctl::message::Message::user(
            "the fourth history",
        )]));
        take_both(&handle);
        {
            let mut guard = pending
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let held = guard.in_flight_machine.remove(0);
            assert_eq!(
                guard.in_flight_display.len(),
                2,
                "the third turn's transcript and the fourth's are both in the writer's hands"
            );
            let mut held = held;
            held.paired = Some(fourth.revision);
            guard.in_flight_machine.push(held);
        }
        let (display, machine_front) = fronts();
        TranscriptWorker::write_taken(&pending, display, machine_front, false);
        {
            let guard = pending
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            assert_eq!(
                guard.in_flight_machine.len(),
                1,
                "the third turn's landing is not the fourth's: the snapshot waits"
            );
        }
        let (display, machine_front) = fronts();
        TranscriptWorker::write_taken(&pending, display, machine_front, false);
        let display = crate::session::load_with_meta_in(id, dir.path()).expect("B's file");
        let (history, _) =
            crate::session::load_machine_in(id, dir.path(), display.saved_at, display.publication)
                .expect("the fourth turn's history under the fourth turn's publication");
        assert_eq!(
            history
                .iter()
                .map(loopctl::message::Message::text_content)
                .collect::<Vec<_>>(),
            vec!["the fourth history".to_string()]
        );
    }

    /// The writer's machine front as the pin reads it: the paired revision,
    /// its place in the in-flight queue, and the history's own text.
    fn machine_parts(handle: &TranscriptHandle) -> Option<(Option<u64>, usize, Vec<String>)> {
        handle
            .pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .machine_front()
            .map(|(messages, _, _, _, paired, at)| {
                (
                    paired,
                    at,
                    messages
                        .iter()
                        .map(loopctl::message::Message::text_content)
                        .collect(),
                )
            })
    }

    /// Whether the writer would sleep on this queue as it stands.
    fn parked_now(handle: &TranscriptHandle) -> bool {
        handle
            .pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .parked()
    }

    #[cfg(unix)]
    #[test]
    fn a_snapshot_waiting_on_its_owed_transcript_does_not_hold_back_one_published_on_its_own() {
        use std::os::unix::fs::PermissionsExt as _;
        // A's paired transcript fails and goes owed; B's standalone machine
        // history was taken into the writer's hands beside A's snapshot. The
        // snapshot waiting on an owed transcript is one the quit's owed retry
        // has to move, and it must neither spin the loop (the sleep and the
        // machine selection disagreeing) nor keep B from being written.
        let (saver, dir, first) = worker_saver();
        let handle = TranscriptHandle::handle_without_writer(Arc::clone(&saver));
        let second = uuid::Uuid::new_v4();
        let second_saver = Arc::new(crate::session::SessionSaver::with_base_dir(
            second,
            "worker-model".to_string(),
            dir.path().to_path_buf(),
        ));
        assert!(
            handle
                .send_pair_as(
                    Some(first),
                    vec![user("A's turn")],
                    Some(crate::session::SessionTokens::default()),
                    Some(machine(vec![loopctl::message::Message::user(
                        "A's history"
                    )])),
                )
                .unwrap_or(false),
            "A's turn is published with its history"
        );
        handle
            .pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push_machine(MachineSnapshot {
                saver: Some(second_saver),
                ..machine(vec![loopctl::message::Message::user("B's history")])
            });
        take_both(&handle);
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o555))
            .expect("the sessions store goes read-only");
        let fronts = || {
            let guard = handle
                .pending
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            (guard.display_front(), guard.machine_front())
        };
        let (display, machine_front) = fronts();
        assert!(
            matches!(display, Some(WaitingDisplay::Published(_)))
                && machine_front
                    .as_ref()
                    .is_some_and(|(_, _, _, _, paired, _)| paired.is_some()),
            "the fixture: A's transcript and its paired snapshot are the writer's fronts"
        );
        TranscriptWorker::write_taken(&handle.pending, display, machine_front, false);
        {
            let pending = handle
                .pending
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            assert_eq!(
                pending.retry.len(),
                1,
                "A's transcript write failed: it is owed"
            );
            assert_eq!(
                pending.in_flight_machine.len(),
                2,
                "A's snapshot waits on its owed transcript beside B's"
            );
        }
        assert_eq!(
            machine_parts(&handle),
            Some((None, 1, vec!["B's history".to_string()])),
            "B's standalone snapshot is the writer's, ahead of the one waiting on A's owed transcript"
        );
        assert!(
            !parked_now(&handle),
            "with B writable the writer does not sleep"
        );
        let (display, machine_front) = fronts();
        assert!(
            display.is_none(),
            "A's failed transcript left the display front"
        );
        TranscriptWorker::write_taken(&handle.pending, display, machine_front, false);
        {
            let pending = handle
                .pending
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            assert_eq!(
                pending.in_flight_machine.len(),
                1,
                "B was written and dropped from the writer's hands; A's snapshot still waits"
            );
            assert!(
                pending.parked(),
                "and with nothing left it can write the writer parks instead of polling"
            );
        }
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o755))
            .expect("the sessions store is writable again");
        let _ = second;
    }

    #[test]
    fn a_snapshot_yields_when_its_transcript_is_back_in_the_waiting_queue() {
        // A's transcript fails and is owed; a settings commit requeues it
        // into the waiting queue. The snapshot paired with it must yield —
        // only the outer take can promote the waiting transcript — so the
        // inner loop has nothing to write and breaks, instead of deferring
        // the same snapshot forever.
        let (saver, _dir, first) = worker_saver();
        let handle = TranscriptHandle::handle_without_writer(Arc::clone(&saver));
        assert!(
            handle
                .send_pair_as(
                    Some(first),
                    vec![user("A's turn")],
                    Some(crate::session::SessionTokens::default()),
                    Some(machine(vec![loopctl::message::Message::user(
                        "A's history"
                    )])),
                )
                .unwrap_or(false),
            "A's turn is published with its history"
        );
        take_both(&handle);
        {
            let mut pending = handle
                .pending
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let failed = std::mem::take(&mut pending.in_flight_display);
            pending.retry.extend(failed);
        }
        assert!(
            handle.persist_metadata(),
            "the commit requeues the owed transcript of its session"
        );
        let pending = handle
            .pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        assert!(
            matches!(pending.display.first(), Some(WaitingDisplay::Published(_))),
            "the requeued transcript waits in the queue for the take"
        );
        assert!(
            pending.display_front().is_none(),
            "and nothing is in flight for the inner loop to write beside it"
        );
        assert!(
            pending.machine_front().is_none(),
            "no machine snapshot is the inner loop's to write: the take moves the transcript first"
        );
        assert!(
            !pending.parked(),
            "the waiting transcript is the writer's next work"
        );
    }

    #[test]
    fn a_machine_snapshot_reaching_the_writer_late_pairs_with_its_landed_transcript() {
        // A live resume queues B's standalone machine history before A's late
        // completion publishes: display=[A], machine=[B, A]. The first turn
        // writes A's transcript and B's history; the second turn meets A's
        // snapshot with its transcript already gone from the queue. The
        // publication A's transcript landed at is what A's snapshot is
        // written under — not dropped as orphaned.
        let (saver, dir, first) = worker_saver();
        let handle = TranscriptHandle::handle_without_writer(Arc::clone(&saver));
        let second = uuid::Uuid::new_v4();
        let second_saver = Arc::new(crate::session::SessionSaver::with_base_dir(
            second,
            "worker-model".to_string(),
            dir.path().to_path_buf(),
        ));
        handle
            .pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push_machine(MachineSnapshot {
                saver: Some(second_saver),
                ..machine(vec![loopctl::message::Message::user("B's history")])
            });
        assert!(
            handle
                .send_pair_as(
                    Some(first),
                    vec![user("A's turn")],
                    Some(crate::session::SessionTokens::default()),
                    Some(machine(vec![loopctl::message::Message::user(
                        "A's history"
                    )])),
                )
                .unwrap_or(false),
            "A's late completion publishes with its history"
        );
        take_both(&handle);
        let fronts = || {
            let guard = handle
                .pending
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            (guard.display_front(), guard.machine_front())
        };
        let (display, machine_front) = fronts();
        TranscriptWorker::write_taken(&handle.pending, display, machine_front, false);
        let (display, machine_front) = fronts();
        assert!(display.is_none(), "A's transcript landed in the first turn");
        assert_eq!(
            machine_parts(&handle),
            Some((Some(1), 0, vec!["A's history".to_string()])),
            "A's snapshot is still the writer's, paired with the transcript that landed"
        );
        TranscriptWorker::write_taken(&handle.pending, display, machine_front, false);
        let held = crate::session::load_with_meta_in(first, dir.path()).expect("A's file");
        let (history, _) =
            crate::session::load_machine_in(first, dir.path(), held.saved_at, held.publication)
                .expect("A's history shares the publication its transcript landed at");
        assert_eq!(
            history
                .iter()
                .map(loopctl::message::Message::text_content)
                .collect::<Vec<_>>(),
            vec!["A's history".to_string()],
            "and it is A's own history, not a display-derived fallback"
        );
        let _ = second;
    }

    #[cfg(unix)]
    #[test]
    fn a_session_s_newer_snapshot_waits_behind_its_own_blocked_one() {
        use std::os::unix::fs::PermissionsExt as _;
        // A's paired snapshot is blocked behind the transcript it was taken
        // with while a newer snapshot of the same session — a folded
        // compaction queued while that transcript write was in flight — is in
        // the writer's hands. Written first, the older blocked snapshot would
        // later land under a fresh publication and replace the newer history,
        // so the newer one waits behind it; a snapshot of another session is
        // not held back by it.
        let (saver, dir, first) = worker_saver();
        let handle = TranscriptHandle::handle_without_writer(Arc::clone(&saver));
        assert!(
            handle
                .send_pair_as(
                    Some(first),
                    vec![user("A's turn")],
                    Some(crate::session::SessionTokens::default()),
                    Some(machine(vec![loopctl::message::Message::user(
                        "A's old history"
                    )])),
                )
                .unwrap_or(false),
            "A's turn is published with its history"
        );
        take_both(&handle);
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o555))
            .expect("the sessions store goes read-only");
        let fronts = || {
            let guard = handle
                .pending
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            (guard.display_front(), guard.machine_front())
        };
        let (display, machine_front) = fronts();
        TranscriptWorker::write_taken(&handle.pending, display, machine_front, false);
        handle.send_machine(machine(vec![loopctl::message::Message::user(
            "A's folded history",
        )]));
        {
            // The machine queue is taken into the writer's hands without
            // promoting the requeued transcript ahead of it.
            let mut pending = handle
                .pending
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let queued = std::mem::take(&mut pending.machine);
            pending.in_flight_machine.extend(queued);
            assert_eq!(
                pending.in_flight_machine.len(),
                2,
                "the fixture: A's blocked snapshot and its newer one are both held"
            );
        }
        assert_eq!(
            machine_parts(&handle),
            None,
            "the newer snapshot of the session waits behind its own blocked one"
        );
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o755))
            .expect("the sessions store is writable again");
        let _ = first;
    }

    #[test]
    fn a_quitting_writer_writes_the_history_its_failed_transcript_never_landed_with() {
        // The quit's owed retry was the transcript's last chance and it
        // failed: the machine snapshot is the engine's own history and its own
        // write, so it lands paired with the display file as it stands rather
        // than being dropped with the transcript it could not pair with.
        let (saver, dir, first) = worker_saver();
        let handle = TranscriptHandle::handle_without_writer(Arc::clone(&saver));
        assert!(
            handle
                .send_pair_as(
                    Some(first),
                    vec![user("A's turn")],
                    Some(crate::session::SessionTokens::default()),
                    Some(machine(vec![loopctl::message::Message::user(
                        "A's history"
                    )])),
                )
                .unwrap_or(false),
            "A's turn is published with its history"
        );
        take_both(&handle);
        let fronts = || {
            let guard = handle
                .pending
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            (guard.display_front(), guard.machine_front())
        };
        let (display, machine_front) = fronts();
        TranscriptWorker::write_taken(&handle.pending, display, machine_front, false);
        let held = crate::session::load_with_meta_in(first, dir.path()).expect("A's file");
        assert_eq!(
            held.publication, 1,
            "the fixture: the first turn landed at publication one"
        );

        // A later turn's transcript fails and goes owed; its machine snapshot
        // stays in the writer's hands.
        assert!(
            handle
                .send_pair_as(
                    Some(first),
                    vec![user("A's turn"), user("A's later turn")],
                    Some(crate::session::SessionTokens::default()),
                    Some(machine(vec![loopctl::message::Message::user(
                        "A's later history"
                    )])),
                )
                .unwrap_or(false),
            "A's later turn is published with its history"
        );
        take_both(&handle);
        {
            let mut pending = handle
                .pending
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let failed = std::mem::take(&mut pending.in_flight_display);
            pending.retry.extend(failed);
        }
        let machine_front = {
            let pending = handle
                .pending
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            assert!(
                pending.display_front().is_none() && pending.machine_front().is_none(),
                "the fixture: the owed transcript blocks its snapshot while the run arrives work"
            );
            let snapshot = pending
                .in_flight_machine
                .first()
                .expect("the paired snapshot is held");
            Some((
                Arc::clone(&snapshot.messages),
                snapshot.saved_at,
                snapshot.compactions,
                snapshot.saver.clone(),
                snapshot.paired,
                0,
            ))
        };
        // The quit's pass: the owed retry has had its last chance and the
        // writer settles the snapshot it was held with.
        TranscriptWorker::write_taken(&handle.pending, None, machine_front, true);
        let held = crate::session::load_with_meta_in(first, dir.path()).expect("A's file");
        let (history, _) =
            crate::session::load_machine_in(first, dir.path(), held.saved_at, held.publication)
                .expect("the history pairs with the display file as it stands");
        assert_eq!(
            history
                .iter()
                .map(loopctl::message::Message::text_content)
                .collect::<Vec<_>>(),
            vec!["A's later history".to_string()],
            "the failed transcript does not take the engine's history down with it"
        );
        assert!(
            handle
                .pending
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .in_flight_machine
                .is_empty(),
            "and the quit's write lets the snapshot go: no retry is left to land it under"
        );
    }

    #[test]
    fn a_machine_snapshot_published_on_its_own_pairs_with_the_display_as_it_stands() {
        let (saver, dir, id) = worker_saver();
        let handle = TranscriptHandle::handle_without_writer(Arc::clone(&saver));
        handle.send(
            vec![user("the turn")],
            crate::session::SessionTokens::default(),
        );
        let transcript = take_as_the_writer(&handle);
        let publication = transcript
            .saver()
            .save_at_typed(
                &[user("the turn")],
                crate::session::SessionTokens::default(),
                transcript.stamped_at(),
                false,
            )
            .expect("the transcript lands");
        {
            let mut pending = handle
                .pending
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            pending.settle_display_write(&transcript, true);
        }
        handle.send_machine(machine(vec![loopctl::message::Message::user(
            "the read on its own",
        )]));
        take_both(&handle);
        let pending = Arc::clone(&handle.pending);
        let (display, machine_front) = {
            let guard = pending
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            (guard.display_front(), guard.machine_front())
        };
        assert!(
            display.is_none() && machine_front.is_some(),
            "the snapshot stands alone"
        );
        TranscriptWorker::write_taken(&pending, display, machine_front, false);
        let (history, _) =
            crate::session::load_machine_in(id, dir.path(), transcript.stamped_at(), publication)
                .expect("paired with the display file's publication");
        assert_eq!(
            history
                .iter()
                .map(loopctl::message::Message::text_content)
                .collect::<Vec<_>>(),
            vec!["the read on its own".to_string()]
        );
    }

    #[cfg(unix)]
    #[test]
    fn the_quit_s_one_more_ask_lands_the_transcript_and_its_held_snapshot_together() {
        use std::os::unix::fs::PermissionsExt as _;
        let base = tempfile::tempdir().expect("sessions tempdir");
        let id = uuid::Uuid::new_v4();
        let saver = Arc::new(crate::session::SessionSaver::with_base_dir(
            id,
            "the file's model".to_string(),
            base.path().to_path_buf(),
        ));
        let (handle, worker) = TranscriptWorker::spawn(Arc::clone(&saver));
        let opening = user("the opening turn");
        handle.send(
            vec![opening.clone()],
            crate::session::SessionTokens::default(),
        );
        let dir = base.path().join(id.to_string());
        wait_until("the opening turn reaches the file", || {
            crate::session::load_with_meta_in(id, base.path()).is_ok()
        });
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o555))
            .expect("the session directory goes read-only");
        assert!(
            handle
                .send_pair_as(
                    None,
                    vec![opening, user("the unsaved turn")],
                    Some(crate::session::SessionTokens::default()),
                    Some(machine(vec![loopctl::message::Message::user(
                        "the unsaved history",
                    )]))
                )
                .unwrap_or(false),
            "the turn is published with its history"
        );
        wait_until("the transcript's write fails and is owed", || {
            owed(&handle).len() == 1
        });
        wait_until(
            "the writer holds the snapshot for the owed transcript",
            || {
                handle
                    .pending
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .in_flight_machine
                    .len()
                    == 1
            },
        );
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755))
            .expect("the directory is writable again");
        drop(handle);
        assert_eq!(
            worker.join(),
            0,
            "the quit's ask lands the owed transcript, and the snapshot with it"
        );
        let display = crate::session::load_with_meta_in(id, base.path()).expect("the file");
        assert_eq!(
            user_texts(&display),
            vec![
                "the opening turn".to_string(),
                "the unsaved turn".to_string()
            ]
        );
        let (history, _) =
            crate::session::load_machine_in(id, base.path(), display.saved_at, display.publication)
                .expect("the pair shares one publication");
        assert_eq!(
            history
                .iter()
                .map(loopctl::message::Message::text_content)
                .collect::<Vec<_>>(),
            vec!["the unsaved history".to_string()]
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_transcript_that_fails_writes_its_paired_snapshot_in_the_same_pass() {
        use std::os::unix::fs::PermissionsExt as _;
        // The transcript's write fails against a read-only store; its paired
        // snapshot, pinned here to a saver over a writable copy of the same
        // display file, is written in that very pass — under the publication
        // the failed attempt read — rather than held for a retry or an
        // orderly quit an abrupt end may not bring. That write is the safety
        // net, not the pair: the snapshot stays taken, and the retry's
        // landing writes it again under the publication the retry published,
        // into the store the pair belongs to.
        let (saver, dir, id) = worker_saver();
        let handle = TranscriptHandle::handle_without_writer(Arc::clone(&saver));
        let opening = user("the opening turn");
        saver
            .save_at_typed(
                std::slice::from_ref(&opening),
                crate::session::SessionTokens::default(),
                chrono::Utc::now(),
                false,
            )
            .expect("the opening turn lands at publication one");
        assert!(
            handle
                .send_pair_as(
                    Some(id),
                    vec![opening, user("the unsaved turn")],
                    Some(crate::session::SessionTokens::default()),
                    Some(machine(vec![loopctl::message::Message::user(
                        "the unsaved history",
                    )]))
                )
                .unwrap_or(false),
            "the turn is published with its history"
        );
        let writable = tempfile::tempdir().expect("a writable store");
        let copy = writable.path().join(id.to_string());
        std::fs::create_dir_all(&copy).expect("the copy's directory");
        std::fs::copy(file_of(dir.path(), id), copy.join("session.json"))
            .expect("the display file as the failed attempt will read it");
        let over_copy = Arc::new(crate::session::SessionSaver::with_base_dir(
            id,
            "worker-model".to_string(),
            writable.path().to_path_buf(),
        ));
        std::fs::set_permissions(
            dir.path().join(id.to_string()),
            std::fs::Permissions::from_mode(0o555),
        )
        .expect("the session directory goes read-only");
        take_both(&handle);
        let pending = Arc::clone(&handle.pending);
        let (display, machine_front) = {
            let guard = pending
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            (guard.display_front(), guard.machine_front())
        };
        let (messages, saved_at, compactions, _, paired, at) =
            machine_front.expect("the paired snapshot");
        TranscriptWorker::write_taken(
            &pending,
            display,
            Some((messages, saved_at, compactions, Some(over_copy), paired, at)),
            false,
        );
        assert_eq!(
            owed_kinds(&handle),
            vec!["transcript"],
            "the transcript is owed"
        );
        {
            let guard = pending
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            assert_eq!(
                guard.in_flight_machine.len(),
                1,
                "and its snapshot, written in the failed pass, stays taken for the retry"
            );
        }
        let copied = crate::session::load_with_meta_in(id, writable.path())
            .expect("the copied display stands");
        let (history, _) = crate::session::load_machine_in(
            id,
            writable.path(),
            copied.saved_at,
            copied.publication,
        )
        .expect("written beside the display the attempt read");
        assert_eq!(
            history
                .iter()
                .map(loopctl::message::Message::text_content)
                .collect::<Vec<_>>(),
            vec!["the unsaved history".to_string()]
        );
        std::fs::set_permissions(
            dir.path().join(id.to_string()),
            std::fs::Permissions::from_mode(0o755),
        )
        .expect("the session directory is writable again");
        // The retry: the owed transcript goes back to the front, and the pass
        // that lands it writes the held snapshot under its publication.
        {
            let mut guard = pending
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            assert!(
                guard.requeue_failed_of(id),
                "the owed transcript goes back to the queue"
            );
        }
        take_both(&handle);
        let (display, machine_front) = {
            let guard = pending
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            (guard.display_front(), guard.machine_front())
        };
        let taken = machine_front.expect("the held snapshot is the front");
        TranscriptWorker::write_taken(&pending, display, Some(taken), false);
        assert!(owed_kinds(&handle).is_empty(), "the retry landed");
        let held = crate::session::load_with_meta_in(id, dir.path()).expect("the retry's file");
        assert_eq!(
            held.publication, 2,
            "the retry published under the next publication"
        );
        let (history, _) =
            crate::session::load_machine_in(id, dir.path(), held.saved_at, held.publication)
                .expect("the snapshot was written again under the retry's publication");
        assert_eq!(
            history
                .iter()
                .map(loopctl::message::Message::text_content)
                .collect::<Vec<_>>(),
            vec!["the unsaved history".to_string()]
        );
        {
            let guard = pending
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            assert!(
                guard.in_flight_machine.is_empty(),
                "and nothing stays taken once the pair has landed"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_machine_snapshot_taken_with_a_transcript_that_gave_way_is_not_written() {
        use std::os::unix::fs::PermissionsExt as _;
        let base = tempfile::tempdir().expect("sessions tempdir");
        let id = uuid::Uuid::new_v4();
        let saver = Arc::new(crate::session::SessionSaver::with_base_dir(
            id,
            "the file's model".to_string(),
            base.path().to_path_buf(),
        ));
        let (handle, worker) = TranscriptWorker::spawn(Arc::clone(&saver));
        let opening = user("the opening turn");
        handle.send(
            vec![opening.clone()],
            crate::session::SessionTokens::default(),
        );
        let dir = base.path().join(id.to_string());
        wait_until("the opening turn reaches the file", || {
            crate::session::load_with_meta_in(id, base.path()).is_ok()
        });
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o555))
            .expect("the session directory goes read-only");
        handle.send(
            vec![opening.clone(), user("A's unsaved turn")],
            crate::session::SessionTokens::default(),
        );
        wait_until("A's publish is attempted and fails", || {
            owed(&handle).len() == 1
        });
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755))
            .expect("the directory is writable again");
        let other = crate::session::SessionSaver::with_base_dir(
            id,
            "the file's model".to_string(),
            base.path().to_path_buf(),
        )
        .settled();
        let publication = other
            .save_at_typed(
                &[opening, user("B's newer turn")],
                crate::session::SessionTokens::default(),
                chrono::Utc::now(),
                false,
            )
            .expect("the other instance's display lands");
        other
            .save_machine(
                &[loopctl::message::Message::user("B's machine read")],
                chrono::Utc::now(),
                0,
                crate::session::MachinePairing::Under(publication),
            )
            .expect("and its machine snapshot under it");
        handle.send_machine(machine(vec![loopctl::message::Message::user(
            "A's machine read",
        )]));
        wait_until("the retry is attempted and gives way", || drained(&handle));
        assert!(owed(&handle).is_empty(), "not owed again");
        let display =
            crate::session::load_with_meta_in(id, base.path()).expect("the other instance's file");
        let (messages, _) =
            crate::session::load_machine_in(id, base.path(), display.saved_at, publication)
                .expect("the other instance's pair still stands");
        assert_eq!(
            messages
                .iter()
                .map(loopctl::message::Message::text_content)
                .collect::<Vec<_>>(),
            vec!["B's machine read".to_string()],
            "the snapshot taken with the transcript that gave way never replaced it"
        );
        drop(handle);
        assert_eq!(worker.join(), 0);
    }

    #[cfg(unix)]
    #[test]
    fn a_quitting_writer_answers_what_it_still_owes_when_the_storage_stayed_down() {
        use std::os::unix::fs::PermissionsExt as _;
        // The same debt with the storage still refusing at the quit: the
        // one ask fails too, and the join counts it for the exit line.
        let base = tempfile::tempdir().expect("sessions tempdir");
        let (id, handle, worker, dir) = written_session(base.path(), "the file's model");
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o555))
            .expect("the session directory goes read-only");
        handle.relabel_model("the committed model");
        assert!(handle.persist_metadata(), "the commit queues its save");
        wait_until("the writer owes the save", || owed(&handle).len() == 1);
        drop(handle);
        assert_eq!(
            worker.join(),
            1,
            "the quit's one ask failed too, and the join says so for the exit line"
        );
        assert_eq!(
            model_on_disk(base.path(), id).as_deref(),
            Some("the file's model"),
            "the failed write changed nothing on disk"
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_quitting_writer_asks_once_for_an_unopened_session_s_owed_save_too() {
        use std::os::unix::fs::PermissionsExt as _;
        // A session no prompt opened can still owe a save the storage
        // refused, and nothing asks for it again before the quit: the
        // writer's one ask is its only retry, and with the root readable
        // again there is no file to write — nothing stands owed.
        let base = tempfile::tempdir().expect("sessions tempdir");
        let id = uuid::Uuid::new_v4();
        let saver = Arc::new(crate::session::SessionSaver::with_base_dir(
            id,
            "the model".to_string(),
            base.path().to_path_buf(),
        ));
        let (handle, worker) = TranscriptWorker::spawn(Arc::clone(&saver));
        std::fs::set_permissions(base.path(), std::fs::Permissions::from_mode(0o000))
            .expect("the sessions root goes unreadable");
        handle.relabel_model("the committed model");
        assert!(handle.persist_metadata(), "the commit queues its save");
        wait_until("the writer owes the save", || owed(&handle).len() == 1);
        std::fs::set_permissions(base.path(), std::fs::Permissions::from_mode(0o755))
            .expect("the sessions root is readable again");
        drop(handle);
        assert_eq!(
            worker.join(),
            0,
            "the quit's one ask finds no file to write: nothing stands owed"
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_failed_save_of_one_session_leaves_another_s_alone() {
        use std::os::unix::fs::PermissionsExt as _;
        let base = tempfile::tempdir().expect("sessions tempdir");
        let (first, handle, worker, dir) = written_session(base.path(), "A's first model");
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o555))
            .expect("A's directory goes read-only");
        handle.relabel_model("A's committed model");
        assert!(handle.persist_metadata(), "A's save is queued");
        wait_until("the writer owes A's save", || owed(&handle).len() == 1);

        let rotated = handle.rotate("B's first model", crate::session::SessionTokens::default());
        let second = uuid::Uuid::parse_str(&rotated).expect("the rotation mints an id");
        handle.send(
            vec![user("B's opening turn")],
            crate::session::SessionTokens::default(),
        );
        wait_until("B's file stands", || {
            base.path()
                .join(second.to_string())
                .join("session.json")
                .exists()
        });
        assert_eq!(
            model_on_disk(base.path(), second).as_deref(),
            Some("B's first model"),
            "B's save lands on B's file, owed A's entry ahead of it notwithstanding"
        );
        assert_eq!(
            owed(&handle),
            vec![(first, "A's committed model".to_string())],
            "and A's entry stays owed alone: B's work neither wrote it under B nor dropped it"
        );
        assert!(
            !handle.persist_metadata(),
            "a commit for B finds nothing of B's owed and is the no-op it was"
        );

        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755))
            .expect("A's directory is writable again");
        handle.send(
            vec![user("B's second turn")],
            crate::session::SessionTokens::default(),
        );
        wait_until("the arrival retries A's save", || {
            model_on_disk(base.path(), first).as_deref() == Some("A's committed model")
        });
        assert!(
            owed(&handle).is_empty(),
            "and the debt is paid by the next work, whichever session it is for"
        );
        worker.join();
        assert_eq!(
            model_on_disk(base.path(), second).as_deref(),
            Some("B's first model"),
            "B's file is B's own throughout"
        );
    }

    /// The writer's take on a writer-less handle: the waiting display entries
    /// move in flight.
    ///
    /// What the writer does to the queue as it takes a save, without the
    /// writer's task: every waiting display entry moves to the in-flight half
    /// in order, and the first — the one the take would write — comes back to
    /// the test. A commit landing afterwards meets the writer holding that
    /// entry, which is the interleaving the pins read back.
    fn take_as_the_writer(handle: &TranscriptHandle) -> WaitingDisplay {
        let mut pending = handle
            .pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let queued = std::mem::take(&mut pending.display);
        let first = queued
            .first()
            .cloned()
            .expect("a display save waits to be taken");
        pending.in_flight_display.extend(queued);
        first
    }

    #[test]
    fn a_commit_that_lands_during_a_write_is_queued_behind_it() {
        let dir = tempfile::tempdir().expect("sessions tempdir");
        let id = uuid::Uuid::new_v4();
        let saver = Arc::new(crate::session::SessionSaver::with_base_dir(
            id,
            "the file's model".to_string(),
            dir.path().to_path_buf(),
        ));
        let handle = TranscriptHandle::handle_without_writer(Arc::clone(&saver));
        handle.send(
            vec![user("the turn")],
            crate::session::SessionTokens::default(),
        );
        let attempted = take_as_the_writer(&handle);
        assert_eq!(
            entry_model(&attempted),
            "the file's model",
            "the fixture: the clone carries the saver as it stood at the take"
        );

        handle.relabel_model("the committed model");
        assert!(
            handle.persist_metadata(),
            "the commit lands while the write runs and queues behind it"
        );
        {
            let pending = handle
                .pending
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            assert_eq!(
                pending.display.iter().map(entry_model).collect::<Vec<_>>(),
                vec!["the committed model".to_string()],
                "the fixture: the envelope queues behind the in-flight entry, which keeps the saver the writer holds"
            );
            assert_eq!(
                pending.in_flight_display.len(),
                1,
                "the write still in flight"
            );
            assert!(
                std::sync::Arc::ptr_eq(pending.in_flight_display[0].saver(), attempted.saver()),
                "with the saver the writer holds: the commit did not reach into the write"
            );
        }
        handle
            .pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .settle_display_write(&attempted, true);

        let pending = handle
            .pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        assert!(
            pending.in_flight_display.is_empty(),
            "the write settled and its entry left the in-flight half"
        );
        assert_eq!(
            pending.display.iter().map(entry_model).collect::<Vec<_>>(),
            vec!["the committed model".to_string()],
            "and the envelope that overtook the write is queued alone behind it"
        );
        assert!(matches!(
            pending.display.first(),
            Some(WaitingDisplay::Metadata { .. })
        ));
        drop(pending);
    }

    #[test]
    fn a_failed_transcript_is_retired_by_the_newer_one_that_landed() {
        // T0 is taken by the writer and T1 queues behind it; T0's write
        // fails and goes back owed, T1's succeeds. The file now holds T1's
        // turns, so T0 is spent: a later commit finds nothing of the session
        // to put back, where a standing T0 would have written the older turns
        // back over the file.
        let dir = tempfile::tempdir().expect("sessions tempdir");
        let id = uuid::Uuid::new_v4();
        let handle = TranscriptHandle::handle_without_writer(Arc::new(
            crate::session::SessionSaver::with_base_dir(
                id,
                "the file's model".to_string(),
                dir.path().to_path_buf(),
            ),
        ));
        handle.send(
            vec![user("the first turn")],
            crate::session::SessionTokens::default(),
        );
        let first = take_as_the_writer(&handle);
        handle.send(
            vec![user("the second turn")],
            crate::session::SessionTokens::default(),
        );
        handle
            .pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .settle_display_write(&first, false);
        assert_eq!(
            owed(&handle),
            vec![(id, "the file's model".to_string())],
            "the fixture: T0 is owed"
        );
        let second = take_as_the_writer(&handle);
        assert!(
            matches!(second, WaitingDisplay::Published(_)),
            "the fixture: T1 is the write in flight"
        );
        handle
            .pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .settle_display_write(&second, true);
        assert!(
            owed(&handle).is_empty(),
            "the landed T1 retires the older failure"
        );
        assert!(
            !handle.persist_metadata(),
            "and a commit finds nothing of the session to put back"
        );
        assert!(
            handle
                .pending
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .display
                .is_empty(),
            "nothing waits: the older turns are not on their way to the file"
        );
    }

    #[test]
    fn an_envelope_written_alone_retires_no_failed_transcript() {
        // The writer owes T0, failed. An envelope queued after it is written
        // alone and succeeds; the file's content is still what stood before
        // T0, whose turns are newer than the file's — so T0 stays owed.
        let dir = tempfile::tempdir().expect("sessions tempdir");
        let id = uuid::Uuid::new_v4();
        let saver = Arc::new(crate::session::SessionSaver::with_base_dir(
            id,
            "the file's model".to_string(),
            dir.path().to_path_buf(),
        ));
        let handle = TranscriptHandle::handle_without_writer(Arc::clone(&saver));
        handle.send(
            vec![user("the turn")],
            crate::session::SessionTokens::default(),
        );
        let first = take_as_the_writer(&handle);
        handle
            .pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .settle_display_write(&first, false);
        {
            let mut pending = handle
                .pending
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            pending.display.push(WaitingDisplay::Metadata {
                settles: None,
                saver: Arc::new(crate::session::SessionSaver::with_base_dir(
                    id,
                    "the newer envelope's model".to_string(),
                    dir.path().to_path_buf(),
                )),
                queued_at: chrono::Utc::now(),
                // Queued behind the turn that failed: the newer save.
                revision: 2,
            });
        }
        let envelope = take_as_the_writer(&handle);
        assert!(
            matches!(envelope, WaitingDisplay::Metadata { .. }),
            "the fixture: the envelope is the write in flight"
        );
        handle
            .pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .settle_display_write(&envelope, true);
        assert_eq!(
            owed(&handle),
            vec![(id, "the file's model".to_string())],
            "the failed transcript stays owed: the file's content is still older than its turns"
        );
    }

    #[test]
    fn a_landed_envelope_retires_the_older_envelope_still_owed() {
        let dir = tempfile::tempdir().expect("sessions tempdir");
        let id = uuid::Uuid::new_v4();
        let saver = Arc::new(crate::session::SessionSaver::with_base_dir(
            id,
            "the file's model".to_string(),
            dir.path().to_path_buf(),
        ));
        let handle = TranscriptHandle::handle_without_writer(Arc::clone(&saver));
        let queued_at = chrono::Utc::now();
        let envelope = |model: &str, at, revision: u64| WaitingDisplay::Metadata {
            settles: None,
            saver: Arc::new(crate::session::SessionSaver::with_base_dir(
                id,
                model.to_string(),
                dir.path().to_path_buf(),
            )),
            queued_at: at,
            revision,
        };
        {
            let mut pending = handle
                .pending
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            pending
                .retry
                .push(WaitingDisplay::Published(TranscriptSnapshot {
                    settles: None,
                    messages: vec![user("the failed turn")],
                    tokens: crate::session::SessionTokens::default(),
                    saver: Arc::clone(&saver),
                    saved_at: queued_at - chrono::Duration::seconds(2),
                    revision: 1,
                    envelope_revision: 1,
                    retried: false,
                }));
            // The clock stepped back between M0 and M1: M1's stamp is the
            // earlier, its place the later.
            pending.retry.push(envelope("M0", queued_at, 2));
            pending
                .display
                .push(envelope("M1", queued_at - chrono::Duration::seconds(1), 3));
        }
        assert_eq!(
            owed(&handle).len(),
            2,
            "the fixture: the failed transcript and M0 are owed"
        );
        let m1 = take_as_the_writer(&handle);
        handle
            .pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .settle_display_write(&m1, true);
        assert_eq!(
            owed(&handle),
            vec![(id, "the file's model".to_string())],
            "M1's write spends M0; the failed transcript stays owed"
        );
        assert!(
            handle.persist_metadata(),
            "a commit puts the failed transcript back, as it still owes it"
        );
        let pending = handle
            .pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        assert!(
            pending
                .display
                .iter()
                .all(|waiting| matches!(waiting, WaitingDisplay::Published(_))),
            "and nothing of M0 with it: the older envelope is spent"
        );
    }

    #[test]
    fn a_retired_publish_takes_the_vouched_totals_over_the_retired_entry_s() {
        let dir = tempfile::tempdir().expect("sessions tempdir");
        let first = uuid::Uuid::new_v4();
        let saver = Arc::new(crate::session::SessionSaver::with_base_dir(
            first,
            "m".to_string(),
            dir.path().to_path_buf(),
        ));
        let (handle, worker) = TranscriptWorker::spawn(Arc::clone(&saver));
        handle.send(
            vec![user("A's first question")],
            crate::session::SessionTokens::default(),
        );
        let previous = crate::session::SessionTokens {
            cumulative_input: 7,
            cumulative_output: 3,
            last_input_tokens: 4,
            context_tokens: 20,
        };
        handle.rotate("m", previous);
        let final_usage = crate::session::SessionTokens {
            cumulative_input: 12,
            cumulative_output: 8,
            last_input_tokens: 6,
            context_tokens: 30,
        };
        assert_eq!(
            handle.send_pair_as(
                Some(first),
                vec![reply("A's reply, the turn's end behind the rotation")],
                Some(final_usage),
                None,
            ),
            Some(true),
            "the retired saver takes the publish"
        );
        worker.join();
        let a = crate::session::load_with_meta_in(first, dir.path()).expect("A's file stands");
        assert_eq!(
            (a.tokens.cumulative_input, a.tokens.cumulative_output),
            (12, 8),
            "the rows include the completed turn, and their accounting is its final figures"
        );
    }

    #[test]
    fn a_retarget_leaves_a_publish_that_arrived_after_the_resume_read_alone() {
        let dir = tempfile::tempdir().expect("sessions tempdir");
        let id = uuid::Uuid::new_v4();
        let read_at = chrono::Utc::now();
        let newer_turn = user("the turn published after the read");
        let handle = TranscriptHandle::handle_without_writer(Arc::new(
            crate::session::SessionSaver::with_base_dir(
                uuid::Uuid::new_v4(),
                "m".to_string(),
                dir.path().to_path_buf(),
            ),
        ));
        {
            let mut pending = handle
                .pending
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            pending
                .retry
                .push(WaitingDisplay::Published(TranscriptSnapshot {
                    settles: None,
                    messages: vec![user("the turn the resume read")],
                    tokens: crate::session::SessionTokens::default(),
                    saver: Arc::new(
                        crate::session::SessionSaver::with_base_dir(
                            id,
                            "the read record's model".to_string(),
                            dir.path().to_path_buf(),
                        )
                        .with_history(vec!["the read record's recall".to_string()]),
                    ),
                    saved_at: read_at,
                    revision: 1,
                    envelope_revision: 1,
                    retried: false,
                }));
            pending
                .display
                .push(WaitingDisplay::Published(TranscriptSnapshot {
                    settles: None,
                    messages: vec![newer_turn.clone()],
                    tokens: crate::session::SessionTokens::default(),
                    saver: Arc::new(
                        crate::session::SessionSaver::with_base_dir(
                            id,
                            "the newer publish's model".to_string(),
                            dir.path().to_path_buf(),
                        )
                        .with_history(vec!["the newer publish's recall".to_string()]),
                    ),
                    // The clock stepped back between the read and the
                    // publish: an earlier stamp, a later place.
                    saved_at: read_at - chrono::Duration::seconds(1),
                    revision: 2,
                    envelope_revision: 2,
                    retried: false,
                }));
        }
        handle.retarget(
            id,
            "the adopted model",
            None,
            None,
            AdoptedState {
                overlay: dch_config::SessionOverlay::new(),
                history: vec!["the resumed recall".to_string()],
                adopted_at: read_at,
                tokens: crate::session::SessionTokens::default(),
                refused: Vec::new(),
                standing: None,
                superseded: false,
                read_through: 0,
            },
        );
        let pending = handle
            .pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        assert!(
            pending.retry.is_empty(),
            "the read record's owed entry is spent"
        );
        let Some(WaitingDisplay::Published(snapshot)) = pending.display.first() else {
            panic!("the newer publish waits: {}", pending.display.len());
        };
        assert_eq!(pending.display.len(), 1, "and nothing was queued beside it");
        assert_eq!(snapshot.messages, vec![newer_turn], "the newer rows");
        assert_eq!(snapshot.saver.model(), "the newer publish's model");
        assert_eq!(
            snapshot.saver.history(),
            &["the newer publish's recall".to_string()],
            "under their own recall, never the resumed record's"
        );
    }

    #[test]
    fn a_completed_write_never_restamps_a_newer_queued_save() {
        // T0 is written while a commit restamps its entry; T1 publishes
        // behind it, pinned from the stamped saver, and a second commit
        // restamps T1. T0's write completes carrying the first envelope,
        // which T1's newer saver already holds — pushing it would set T1
        // back. T1 keeps the newer envelope and the completion queues
        // nothing.
        let dir = tempfile::tempdir().expect("sessions tempdir");
        let id = uuid::Uuid::new_v4();
        let handle = TranscriptHandle::handle_without_writer(Arc::new(
            crate::session::SessionSaver::with_base_dir(
                id,
                "the file's model".to_string(),
                dir.path().to_path_buf(),
            ),
        ));
        handle.send(
            vec![user("the first turn")],
            crate::session::SessionTokens::default(),
        );
        let first = take_as_the_writer(&handle);
        handle.relabel_model("the first envelope");
        assert!(
            handle.persist_metadata(),
            "the first commit restamps the write in flight"
        );
        handle.send(
            vec![user("the second turn")],
            crate::session::SessionTokens::default(),
        );
        handle.relabel_model("the second envelope");
        assert!(
            handle.persist_metadata(),
            "the second commit restamps T1 where it waits"
        );
        handle
            .pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .settle_display_write(&first, true);
        let pending = handle
            .pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        assert!(pending.in_flight_display.is_empty(), "the write settled");
        assert_eq!(
            pending.display.iter().map(entry_model).collect::<Vec<_>>(),
            vec!["the second envelope".to_string()],
            "T1 alone waits, under the newer envelope"
        );
        assert!(
            matches!(pending.display.first(), Some(WaitingDisplay::Published(_))),
            "and it is still the transcript, not an envelope the completion pushed"
        );
    }

    #[test]
    fn a_completed_write_never_restamps_a_newer_queued_save_however_the_clock_moved() {
        // T0 is written while a commit restamps its entry; the clock steps
        // back; T1 publishes behind it with the earlier stamp and the later
        // place, pinned from the stamped saver. T0's completion carries the
        // first envelope, which T1's saver already holds: by its place, T1
        // is the newer save, and nothing is queued over it.
        let dir = tempfile::tempdir().expect("sessions tempdir");
        let id = uuid::Uuid::new_v4();
        let handle = TranscriptHandle::handle_without_writer(Arc::new(
            crate::session::SessionSaver::with_base_dir(
                id,
                "the file's model".to_string(),
                dir.path().to_path_buf(),
            ),
        ));
        handle.send(
            vec![user("the first turn")],
            crate::session::SessionTokens::default(),
        );
        let first = take_as_the_writer(&handle);
        handle.relabel_model("the first envelope");
        assert!(
            handle.persist_metadata(),
            "the first commit restamps the write in flight"
        );
        let stamped = Arc::clone(
            &handle
                .saver
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        );
        {
            let mut pending = handle
                .pending
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            pending
                .display
                .push(WaitingDisplay::Published(TranscriptSnapshot {
                    settles: None,
                    messages: vec![user("the second turn")],
                    tokens: crate::session::SessionTokens::default(),
                    saver: stamped,
                    // The clock stepped back: an earlier stamp, a later place.
                    saved_at: first.stamped_at() - chrono::Duration::seconds(1),
                    revision: 2,
                    envelope_revision: 2,
                    retried: false,
                }));
        }
        handle.relabel_model("the second envelope");
        assert!(
            handle.persist_metadata(),
            "the second commit restamps T1 where it waits"
        );
        handle
            .pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .settle_display_write(&first, true);
        let pending = handle
            .pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        assert!(pending.in_flight_display.is_empty(), "the write settled");
        assert_eq!(
            pending.display.iter().map(entry_model).collect::<Vec<_>>(),
            vec!["the second envelope".to_string()],
            "T1 alone waits, under the newer envelope: its place in the queue makes it the \
             newer save, not its stamp"
        );
        assert!(
            matches!(pending.display.first(), Some(WaitingDisplay::Published(_))),
            "and it is still the transcript, not an envelope the completion pushed"
        );
    }

    #[test]
    fn a_failed_write_ows_the_entry_as_it_stands_not_the_clone() {
        let dir = tempfile::tempdir().expect("sessions tempdir");
        let id = uuid::Uuid::new_v4();
        let saver = Arc::new(crate::session::SessionSaver::with_base_dir(
            id,
            "the file's model".to_string(),
            dir.path().to_path_buf(),
        ));
        let handle = TranscriptHandle::handle_without_writer(Arc::clone(&saver));
        handle.send(
            vec![user("the turn")],
            crate::session::SessionTokens::default(),
        );
        let attempted = take_as_the_writer(&handle);
        handle.relabel_model("the committed model");
        assert!(
            handle.persist_metadata(),
            "the commit queues its envelope behind the in-flight entry"
        );
        handle
            .pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .settle_display_write(&attempted, false);
        assert_eq!(
            owed(&handle),
            vec![(id, "the file's model".to_string())],
            "the entry as the writer held it is what it owes: no restamp reached it"
        );
        let pending = handle
            .pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        assert_eq!(
            pending.display.iter().map(entry_model).collect::<Vec<_>>(),
            vec!["the committed model".to_string()],
            "and the commit's envelope still waits for its own write"
        );
    }

    #[test]
    fn the_resume_read_sees_what_the_writer_still_owes() {
        let dir = tempfile::tempdir().expect("sessions tempdir");
        let id = uuid::Uuid::new_v4();
        let saver = Arc::new(crate::session::SessionSaver::with_base_dir(
            id,
            "the model".to_string(),
            dir.path().to_path_buf(),
        ));
        let handle = TranscriptHandle::handle_without_writer(Arc::clone(&saver));
        let mut committed = dch_config::SessionOverlay::new();
        committed.set("display.theme", toml::Value::String("nord".to_string()));
        {
            let mut pending = handle
                .pending
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            pending.retry.push(WaitingDisplay::Metadata {
                settles: None,
                saver: Arc::new(
                    crate::session::SessionSaver::with_base_dir(
                        id,
                        "the model".to_string(),
                        dir.path().to_path_buf(),
                    )
                    .with_overlay(committed),
                ),
                queued_at: chrono::Utc::now(),
                revision: 1,
            });
        }
        let queued = handle
            .latest_queued_for(id)
            .expect("an owed save is still the session's queued state");
        assert_eq!(
            queued.overlay.get("display.theme"),
            Some(&toml::Value::String("nord".to_string())),
            "the resume adopts the theme the writer still owes"
        );
        assert!(
            queued.transcript.is_none(),
            "and reads no transcript off a metadata entry"
        );
    }

    #[test]
    fn a_retarget_spends_what_the_file_already_superseded() {
        // The file on disk was written after everything the writer held for
        // the adopted session, so the resume kept the file's record and the
        // queued entries are stale: the owed ones are spent, nothing is
        // re-queued, and the other session's debt stands.
        let dir = tempfile::tempdir().expect("sessions tempdir");
        let target = uuid::Uuid::new_v4();
        let other = uuid::Uuid::new_v4();
        let handle = TranscriptHandle::handle_without_writer(Arc::new(
            crate::session::SessionSaver::with_base_dir(
                uuid::Uuid::new_v4(),
                "m".to_string(),
                dir.path().to_path_buf(),
            ),
        ));
        let queued_at = chrono::Utc::now();
        {
            let mut pending = handle
                .pending
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            for session in [target, other] {
                pending.retry.push(WaitingDisplay::Metadata {
                    settles: None,
                    saver: Arc::new(crate::session::SessionSaver::with_base_dir(
                        session,
                        "the owed model".to_string(),
                        dir.path().to_path_buf(),
                    )),
                    queued_at,
                    revision: 1,
                });
            }
        }
        handle.retarget(
            target,
            "the adopted model",
            None,
            None,
            AdoptedState {
                overlay: dch_config::SessionOverlay::new(),
                history: Vec::new(),
                adopted_at: queued_at + chrono::Duration::seconds(1),
                tokens: crate::session::SessionTokens::default(),
                refused: Vec::new(),
                standing: None,
                superseded: false,
                read_through: 0,
            },
        );
        assert_eq!(
            owed(&handle),
            vec![(other, "the owed model".to_string())],
            "the adopted session's debt is spent; the other session's stands"
        );
        assert!(
            handle
                .pending
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .display
                .iter()
                .all(|waiting| waiting.session_id() != target),
            "and nothing of the stale queue is re-queued"
        );
    }

    #[test]
    fn a_retarget_queues_the_record_it_adopted_under_the_adopted_saver() {
        // B's display write failed and stayed owed — a transcript, and an
        // envelope older than it — while A ran, and the file on disk predates
        // both. The resume adopts the owed transcript and its envelope, and
        // the retarget settles the debt into the adoption's own save: the
        // transcript waits again under the adopted saver — the adopted model
        // and the filtered layer, never the ones the failed write carried,
        // for B's saver held its layer as its document's own, settled, with
        // no change of B's pending to carry — the older envelope is
        // superseded, and nothing of B stays owed.
        let dir = tempfile::tempdir().expect("sessions tempdir");
        let target = uuid::Uuid::new_v4();
        let handle = TranscriptHandle::handle_without_writer(Arc::new(
            crate::session::SessionSaver::with_base_dir(
                uuid::Uuid::new_v4(),
                "m".to_string(),
                dir.path().to_path_buf(),
            ),
        ));
        let mut saved_layer = dch_config::SessionOverlay::new();
        saved_layer.set("display.theme", toml::Value::String("gruvbox".to_string()));
        saved_layer.set(
            "api.base_url",
            toml::Value::String("http://saved.example/v1".to_string()),
        );
        let failed = Arc::new(
            crate::session::SessionSaver::with_base_dir(
                target,
                "the owed model".to_string(),
                dir.path().to_path_buf(),
            )
            .with_overlay(saved_layer)
            .settled(),
        );
        let queued_at = chrono::Utc::now();
        let recovered = user("B's recovered turn");
        {
            let mut pending = handle
                .pending
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            pending.retry.push(WaitingDisplay::Metadata {
                settles: None,
                saver: Arc::clone(&failed),
                queued_at: queued_at - chrono::Duration::seconds(2),
                revision: 1,
            });
            pending
                .retry
                .push(WaitingDisplay::Published(TranscriptSnapshot {
                    settles: None,
                    messages: vec![recovered.clone()],
                    tokens: crate::session::SessionTokens::default(),
                    saver: Arc::clone(&failed),
                    saved_at: queued_at,
                    revision: 2,
                    envelope_revision: 2,
                    retried: false,
                }));
        }
        let mut adopted_layer = dch_config::SessionOverlay::new();
        adopted_layer.set("display.theme", toml::Value::String("nord".to_string()));
        handle.retarget(
            target,
            "the adopted model",
            None,
            None,
            AdoptedState {
                overlay: adopted_layer.clone(),
                history: vec!["B's prompt".to_string()],
                adopted_at: queued_at,
                tokens: crate::session::SessionTokens::default(),
                refused: Vec::new(),
                standing: None,
                superseded: false,
                read_through: 0,
            },
        );
        let pending = handle
            .pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        assert!(
            pending
                .retry
                .iter()
                .all(|entry| entry.session_id() != target),
            "nothing of B stays owed: {} entries still owed",
            pending.retry.len()
        );
        let waiting: Vec<&WaitingDisplay> = pending
            .display
            .iter()
            .filter(|entry| entry.session_id() == target)
            .collect();
        let Some(WaitingDisplay::Published(snapshot)) = waiting.first() else {
            panic!(
                "the adopted transcript is the save that waits, {} found",
                waiting.len()
            );
        };
        assert_eq!(
            waiting.len(),
            1,
            "one save of the adopted state, the older envelope superseded"
        );
        assert_eq!(
            snapshot.messages,
            vec![recovered],
            "carrying the transcript the resume adopted"
        );
        assert_eq!(snapshot.saver.model(), "the adopted model");
        assert_eq!(
            snapshot.saver.overlay(),
            &adopted_layer,
            "under the filtered layer the adoption built, not the failed write's"
        );
        assert!(!handle.metadata_unsaved.load(Ordering::SeqCst));
    }

    #[test]
    fn a_retarget_restamps_a_waiting_record_in_place_and_spends_the_older_debt() {
        // B's newest record is a transcript still waiting on the writer, not
        // owed: it keeps its content and its place and takes the adopted
        // saver; the envelope older than it, owed from an earlier failure, is
        // superseded and spent.
        let dir = tempfile::tempdir().expect("sessions tempdir");
        let target = uuid::Uuid::new_v4();
        let handle = TranscriptHandle::handle_without_writer(Arc::new(
            crate::session::SessionSaver::with_base_dir(
                uuid::Uuid::new_v4(),
                "m".to_string(),
                dir.path().to_path_buf(),
            ),
        ));
        let stale = Arc::new(crate::session::SessionSaver::with_base_dir(
            target,
            "the owed model".to_string(),
            dir.path().to_path_buf(),
        ));
        let queued_at = chrono::Utc::now();
        let waiting_turn = user("B's waiting turn");
        {
            let mut pending = handle
                .pending
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            pending.retry.push(WaitingDisplay::Metadata {
                settles: None,
                saver: Arc::clone(&stale),
                queued_at: queued_at - chrono::Duration::seconds(2),
                revision: 1,
            });
            pending
                .display
                .push(WaitingDisplay::Published(TranscriptSnapshot {
                    settles: None,
                    messages: vec![waiting_turn.clone()],
                    tokens: crate::session::SessionTokens::default(),
                    saver: Arc::clone(&stale),
                    saved_at: queued_at,
                    revision: 2,
                    envelope_revision: 2,
                    retried: false,
                }));
        }
        let adopted_layer = dch_config::SessionOverlay::new();
        handle.retarget(
            target,
            "the adopted model",
            None,
            None,
            AdoptedState {
                overlay: adopted_layer.clone(),
                history: Vec::new(),
                adopted_at: queued_at,
                tokens: crate::session::SessionTokens::default(),
                refused: Vec::new(),
                standing: None,
                superseded: false,
                read_through: 0,
            },
        );
        let pending = handle
            .pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        assert!(pending.retry.is_empty(), "the older debt is spent");
        let Some(WaitingDisplay::Published(snapshot)) = pending.display.first() else {
            panic!(
                "the waiting transcript stays, {} entries found",
                pending.display.len()
            );
        };
        assert_eq!(
            snapshot.messages,
            vec![waiting_turn],
            "content and place unchanged"
        );
        assert_eq!(snapshot.saver.model(), "the adopted model");
        assert_eq!(snapshot.saver.overlay(), &adopted_layer);
        assert_eq!(pending.display.len(), 1, "and nothing was added beside it");
    }

    #[test]
    fn a_failed_save_is_not_requeued_over_a_newer_waiting_save() {
        let dir = tempfile::tempdir().expect("sessions tempdir");
        let id = uuid::Uuid::new_v4();
        let saver = Arc::new(crate::session::SessionSaver::with_base_dir(
            id,
            "the older model".to_string(),
            dir.path().to_path_buf(),
        ));
        let handle = TranscriptHandle::handle_without_writer(Arc::clone(&saver));
        let queued_at = chrono::Utc::now();
        {
            let mut pending = handle
                .pending
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            // The older failure, behind it the newer turn: by clock and
            // by place in the queue alike.
            pending.retry.push(WaitingDisplay::Metadata {
                settles: None,
                saver: Arc::clone(&saver),
                queued_at: queued_at - chrono::Duration::seconds(1),
                revision: 1,
            });
            pending
                .display
                .push(WaitingDisplay::Published(TranscriptSnapshot {
                    settles: None,
                    messages: vec![user("the newer turn")],
                    tokens: crate::session::SessionTokens::default(),
                    saver,
                    saved_at: queued_at,
                    revision: 2,
                    envelope_revision: 2,
                    retried: false,
                }));
        }

        let moved = handle.persist_metadata();
        {
            let pending = handle
                .pending
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let waiting: Vec<&WaitingDisplay> = pending
                .display
                .iter()
                .filter(|entry| entry.session_id() == id)
                .collect();
            assert_eq!(
                waiting.len(),
                1,
                "a commit with nothing new to queue puts nothing over the newer save already \
                 waiting: one entry per session"
            );
            let Some(WaitingDisplay::Published(snapshot)) = waiting.first() else {
                panic!("the newer published turn is the entry that stands")
            };
            assert!(
                format!("{:?}", snapshot.messages).contains("the newer turn"),
                "with its content intact"
            );
        }
        assert!(
            !moved,
            "and the commit answers that nothing moved: the failure was superseded, not re-queued"
        );

        handle.relabel_model("the newer model");
        assert!(
            handle.persist_metadata(),
            "the newer stamp queues over the waiting transcript"
        );
        let pending = handle
            .pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(WaitingDisplay::Published(snapshot)) = pending.display.first() else {
            panic!("the published entry still stands after the stamp")
        };
        assert_eq!(
            snapshot.saver.model(),
            "the newer model",
            "restamped in place with the newer envelope"
        );
        assert!(
            format!("{:?}", snapshot.messages).contains("the newer turn"),
            "and its content with it"
        );
        assert_eq!(pending.display.len(), 1, "alone in the queue");
        let everywhere = || {
            pending
                .display
                .iter()
                .chain(pending.in_flight_display.iter())
                .chain(pending.retry.iter())
                .map(entry_model)
                .collect::<Vec<_>>()
        };
        assert!(
            !everywhere().iter().any(|model| model == "the older model"),
            "and the older model is nowhere in the queue: {:?}",
            everywhere()
        );
    }

    #[test]
    fn a_publish_holds_the_saver_lock_through_the_queue() {
        // The window a publish's early release opened: the publish pinned
        // its saver and cleared the mark, a commit stamped the overlay and
        // queued its save, and the publish then queued its older saver over
        // that save — the accepted setting gone from the queue with the mark
        // clear. Held through the queue, the pin and the slot are one step
        // against the stamps: whichever lands first, the waiting entry
        // carries the stamped overlay and nothing stands owed. The window
        // sits between the pin and the queue and cannot be forced from a
        // test, so a bounded stress loop races a publish against a commit
        // on fresh writer-less handles and reads every round's entry.
        let dir = tempfile::tempdir().expect("sessions tempdir");
        for _ in 0..4_000 {
            let id = uuid::Uuid::new_v4();
            let saver = Arc::new(crate::session::SessionSaver::with_base_dir(
                id,
                "m".to_string(),
                dir.path().to_path_buf(),
            ));
            let handle = TranscriptHandle::handle_without_writer(saver);
            let mut committed = dch_config::SessionOverlay::new();
            committed.set("display.theme", toml::Value::String("nord".to_string()));
            let publisher = {
                let handle = handle.clone();
                std::thread::spawn(move || {
                    handle.send(
                        vec![user("the turn")],
                        crate::session::SessionTokens::default(),
                    );
                })
            };
            let stamper = {
                let handle = handle.clone();
                std::thread::spawn(move || {
                    handle.set_overlay(committed);
                    handle.persist_metadata();
                })
            };
            let _ = publisher.join();
            let _ = stamper.join();
            let pending = handle
                .pending
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let theme = pending
                .display
                .iter()
                .find(|waiting| waiting.session_id() == id)
                .map(|waiting| match waiting {
                    WaitingDisplay::Published(snapshot) => {
                        snapshot.saver.overlay.get("display.theme").cloned()
                    }
                    WaitingDisplay::Metadata { saver, .. } => {
                        saver.overlay.get("display.theme").cloned()
                    }
                });
            assert_eq!(
                theme,
                Some(Some(toml::Value::String("nord".to_string()))),
                "the session's waiting entry carries the stamped overlay, whatever the order"
            );
            assert!(
                !handle.metadata_unsaved.load(Ordering::SeqCst),
                "and nothing stands owed: the entry is the commit's or the publish carried it"
            );
        }
    }

    #[test]
    fn a_rotated_writer_lands_each_save_in_its_own_file() {
        // The write half, sequenced through the real writer: a save the
        // rotation overtakes lands in the ended session's file, and the
        // first save published after the swap opens the fresh one.
        let dir = tempfile::tempdir().expect("sessions tempdir");
        let first = uuid::Uuid::new_v4();
        let saver = Arc::new(crate::session::SessionSaver::with_base_dir(
            first,
            "m".to_string(),
            dir.path().to_path_buf(),
        ));
        let (handle, worker) = TranscriptWorker::spawn(Arc::clone(&saver));
        let now = chrono::Utc::now();
        handle.send(
            vec![dch_tui::TuiMessage::User {
                text: "the ended session's last turn".to_string(),
                timestamp: now,
                steered: false,
                unsent: false,
            }],
            crate::session::SessionTokens::default(),
        );
        let first_path = dir.path().join(first.to_string()).join("session.json");
        let written = std::time::Instant::now();
        while !first_path.exists()
            && std::time::Instant::now().duration_since(written) < std::time::Duration::from_secs(2)
        {
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        assert!(
            first_path.exists(),
            "the pre-rotation save reaches the ended session's file"
        );
        let rotated = handle.rotate("m", crate::session::SessionTokens::default());
        handle.send(
            vec![dch_tui::TuiMessage::User {
                text: "the fresh session's first turn".to_string(),
                timestamp: now,
                steered: false,
                unsent: false,
            }],
            crate::session::SessionTokens::default(),
        );
        worker.join();
        let first_save = std::fs::read_to_string(&first_path)
            .expect("the ended session's file stands with its last turn");
        assert!(
            first_save.contains("the ended session's last turn"),
            "got {first_save}"
        );
        let rotated_save = std::fs::read_to_string(dir.path().join(rotated).join("session.json"))
            .expect("the post-rotation save lands in the fresh session's file");
        assert!(
            rotated_save.contains("the fresh session's first turn"),
            "got {rotated_save}"
        );
    }

    #[tokio::test]
    async fn a_reaped_naming_call_ends_before_the_new_session_stands() {
        // The naming call in flight is the ended session's: a boundary — a
        // `/clear`, a resume — reaps it before the fresh session stands,
        // so its late answer lands on no transcript that moved on and no
        // wire record of it is stamped under the session that followed.
        // The task is aborted and its state released — read off the one
        // `Arc` it holds, released with it — and the in-flight slot clears.
        let saver = Arc::new(crate::session::SessionSaver::with_model(
            uuid::Uuid::from_u128(0x6000_0000_0000_0000_0000_0000_0000_0001),
            "m".to_string(),
        ));
        let (transcript, _worker) = TranscriptWorker::spawn(saver);
        let held = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&held);
        let task = tokio::spawn(async move {
            let held_flag = flag;
            std::future::pending::<()>().await;
            drop(held_flag);
        });
        assert_eq!(Arc::strong_count(&held), 2, "the task holds the one arc");
        assert!(
            transcript.arm_naming(uuid::Uuid::from_u128(1)),
            "a call is fired"
        );
        assert!(transcript.hold_naming(task).is_none(), "the first call");
        transcript.reap_naming().await;
        assert_eq!(
            Arc::strong_count(&held),
            1,
            "the task was aborted and its state released before the reap returned"
        );
        assert!(
            transcript.arm_naming(uuid::Uuid::from_u128(1)),
            "and the slot is clear, so the same session can name itself again"
        );
        transcript.reap_naming().await;
    }

    #[test]
    fn a_naming_slot_armed_for_one_session_does_not_disarm_another() {
        // The naming slot's compare-and-set, driven worker-free:
        // identity is the only thing that may arm, apply, or clear
        // it. A retired session's settle must leave the live
        // session's naming armed, and its late answer must not title
        // the session that replaced it.
        let dir = tempfile::tempdir().expect("sessions tempdir");
        let first = uuid::Uuid::new_v4();
        let saver = Arc::new(crate::session::SessionSaver::with_base_dir(
            first,
            "m".to_string(),
            dir.path().to_path_buf(),
        ));
        let (handle, _worker) = TranscriptWorker::spawn(saver);
        assert!(
            handle.arm_naming(first),
            "the first session's claim arms the slot"
        );
        assert!(
            !handle.arm_naming(first),
            "a second prompt in the same session buys no second call"
        );
        handle.rotate("m", crate::session::SessionTokens::default());
        let fresh = handle.current_session_id();
        assert_ne!(first, fresh, "the rotation moved the save target");
        assert!(
            handle.arm_naming(fresh),
            "the fresh session's first prompt arms its own call — a slot \
             held for the retired session does not stand it down"
        );
        handle.settle_naming(first);
        assert_eq!(
            *handle.naming_in_flight.lock().expect("naming slot"),
            Some(fresh),
            "the stale session's settle leaves the live session's naming armed"
        );
        handle.set_title_for(first, "a stale subject".to_string());
        assert!(
            !handle.has_title(),
            "a stale answer cannot title the session that replaced its own"
        );
        handle.set_title_for(fresh, "the fresh subject".to_string());
        assert!(
            handle.has_title(),
            "the live session's own answer titles it"
        );
        handle.settle_naming(fresh);
        assert_eq!(
            *handle.naming_in_flight.lock().expect("naming slot"),
            None,
            "settling the live session's call clears the slot for a retry"
        );
    }

    #[tokio::test]
    async fn a_late_naming_answer_titles_the_session_whose_prompt_coined_it() {
        // The first session's name is held past the turn it rode
        // beside, and the host rotates onto a fresh session before it
        // lands. The stale answer must strand itself: the fresh
        // session files a title its own prompt coined — proving its
        // first prompt bought a naming call at all — while the
        // retired session's file keeps the shape it saved.
        let server = SseServer::start_with_naming_delay(
            vec![
                (sse_text_turn("first answer"), std::time::Duration::ZERO),
                (
                    sse_text_turn("second answer"),
                    std::time::Duration::from_millis(2400),
                ),
            ],
            std::time::Duration::from_millis(1500),
        )
        .await;
        let dir = tempfile::tempdir().expect("workdir tempdir");
        let mut config = sse_config(server.port);
        config.api.context_window = Some(200_000);
        let runner = dch_loop::Runner::builder(&config, dir.path())
            .build()
            .await
            .expect("offline runner construction");
        let sessions = tempfile::tempdir().expect("sessions tempdir");
        let root = sessions.keep();
        let first = uuid::Uuid::new_v4();
        let saver = Arc::new(crate::session::SessionSaver::with_base_dir(
            first,
            "test-model".to_string(),
            root.clone(),
        ));
        let (transcript, worker) = TranscriptWorker::spawn(saver);
        let (_, state) = TuiObserverState::new().into_observer();
        let (tx, rx) = mpsc::unbounded_channel();
        queue_prompt(&state, &tx, "open the first conversation");
        let (session_tx, _session_rx) = mpsc::unbounded_channel();
        let driver = tokio::spawn(Box::pin(run_driver_loop(
            runner,
            rx,
            DriverContext {
                settled_mode: config.clone().runner.permission_mode,
                config: config.clone(),
                defaults: Arc::new(config),
                defaults_hash: None,
                overlay: dch_config::SessionOverlay::new(),
                flags: Arc::new(dch_config::SessionOverlay::new()),
                workdir: dir.path().to_path_buf(),
                sessions_root: root.clone(),
                state: state.clone(),
                shutting_down: shutdown_flag(false),
                lanes: InteractiveLanes::detached(),
                overrides: RunOverrides {
                    permission_named: false,
                },
            },
            transcript.clone(),
            session_tx,
            Vec::new(),
        )));
        let mut first_done = false;
        for _ in 0..1800 {
            if state
                .machine_history
                .lock()
                .expect("history lock")
                .is_some()
            {
                first_done = true;
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        assert!(
            first_done,
            "the first turn completes while its session's name is still held back"
        );
        transcript.send(
            vec![TuiMessage::User {
                text: "open the first conversation".to_string(),
                timestamp: chrono::Utc::now(),
                steered: false,
                unsent: false,
            }],
            crate::session::SessionTokens::default(),
        );
        tx.send(Submission::Command {
            command: SessionCommand::Clear,
        })
        .expect("driver channel open");
        let mut fresh = first;
        let mut rotated = false;
        for _ in 0..1800 {
            let current = transcript.current_session_id();
            if current != first {
                fresh = current;
                rotated = true;
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        assert!(
            rotated,
            "the clear moves the save target onto a fresh session"
        );
        queue_prompt(&state, &tx, "open the second conversation");
        // The display's half of the prompt: the publish that opens the fresh session.
        transcript.send(
            vec![user("open the second conversation")],
            crate::session::SessionTokens::default(),
        );
        drop(tx);
        let machine_path = root.join(fresh.to_string()).join("machine.json");
        let mut second_done = false;
        for _ in 0..1800 {
            if machine_path.exists() && transcript.has_title() {
                second_done = true;
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        assert!(
            second_done,
            "the fresh session's turn completed and its own naming answer landed \
             on the cell — the publish that follows files whichever title the \
             cell holds"
        );
        transcript.send(
            vec![user("open the second conversation")],
            crate::session::SessionTokens::default(),
        );
        let _ = driver.await;
        worker.join();
        let retired =
            crate::session::load_with_meta_in(first, &root).expect("the retired session's file");
        assert_eq!(
            retired.title, None,
            "the retired session's file keeps the shape it saved — a stale naming \
             answer never reaches it"
        );
        let fresh_file =
            crate::session::load_with_meta_in(fresh, &root).expect("the fresh session's file");
        assert_eq!(
            fresh_file.title.as_deref(),
            Some("Canned Session Title 2"),
            "the fresh session files the title its own prompt coined — the retired \
             conversation's words never land on it, and its first prompt always \
             buys a naming call"
        );
    }
    #[test]
    fn the_history_cell_stamps_the_pinned_saver_and_set_overlay_lands_on_it() {
        // The save-lane contract: the panel's history cell is read at
        // publish, so the pinned saver carries the prompts as of that
        // turn; set_overlay lands the session's choices on the save
        // target. Both ride the envelope beside the transcript.
        let dir = tempfile::tempdir().expect("tempdir");
        let saver = Arc::new(crate::session::SessionSaver::with_base_dir(
            uuid::Uuid::new_v4(),
            "m".to_string(),
            dir.path().to_path_buf(),
        ));
        let (handle, worker) = TranscriptWorker::spawn(Arc::clone(&saver));
        let cell = dch_tui::ComposerHistory::new();
        cell.push("p1".to_string());
        cell.push("p2".to_string());
        handle.set_history_cell(cell.clone());
        handle.mark_opened();
        // The overlay lands before the publish — the choice rides the
        // same save as the turn.
        handle.set_overlay({
            let mut overlay = dch_config::SessionOverlay::new();
            overlay.set("display.theme", toml::Value::String("nord".to_string()));
            overlay
        });
        let user = TuiMessage::User {
            text: "the turn".to_string(),
            timestamp: chrono::Utc::now(),
            steered: false,
            unsent: false,
        };
        assert!(
            handle.send(vec![user], crate::session::SessionTokens::default()),
            "the first prompt opens the target and is written"
        );
        // A prompt recorded after the publish waits for the next turn:
        // the file carries the history as of the snapshot, never a mix.
        cell.push("p3".to_string());
        // Drain: the writer persists what it holds.
        worker.join();
        let loaded = crate::session::load_with_meta_in(saver.session_id(), dir.path())
            .expect("the file loads");
        assert_eq!(
            loaded.history,
            vec!["p1".to_string(), "p2".to_string()],
            "the history stamped at publish is the file's — p3 waits for the next turn"
        );
        assert_eq!(
            loaded.overlay.get("display.theme"),
            Some(&toml::Value::String("nord".to_string())),
            "the overlay landed on the save target"
        );
    }

    #[test]
    fn a_history_another_session_claims_never_rides_the_targets_snapshot() {
        // The resume order, pinned at the seam: the driver moves the save
        // target onto the resumed session — its own list is that session's —
        // and the panel's arm re-seeds the cell after. A publish between the
        // two carries the target's own list, never the one the outgoing
        // session still claims — the snapshot a quit or a crash in that
        // window would leave on disk; once the arm lands, the cell answers
        // again. No writer: the snapshots are read as they wait.
        let dir = tempfile::tempdir().expect("tempdir");
        let saver = Arc::new(crate::session::SessionSaver::with_base_dir(
            uuid::Uuid::new_v4(),
            "m".to_string(),
            dir.path().to_path_buf(),
        ));
        let handle = TranscriptHandle::handle_without_writer(saver);
        let cell = dch_tui::ComposerHistory::new();
        cell.push("the ended session's prompt".to_string());
        handle.set_history_cell(cell.clone());
        let resumed = uuid::Uuid::new_v4();
        handle.retarget(
            resumed,
            "m",
            None,
            None,
            AdoptedState {
                overlay: dch_config::SessionOverlay::new(),
                history: vec!["the resumed session's prompt".to_string()],
                adopted_at: chrono::Utc::now(),
                tokens: crate::session::SessionTokens::default(),
                refused: Vec::new(),
                standing: None,
                superseded: false,
                read_through: 0,
            },
        );
        let user = |text: &str| TuiMessage::User {
            text: text.to_string(),
            timestamp: chrono::Utc::now(),
            steered: false,
            unsent: false,
        };
        let newest_history = |handle: &TranscriptHandle| {
            let pending = handle
                .pending
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            match pending.display.last() {
                Some(WaitingDisplay::Published(snapshot)) => snapshot.saver.history().to_vec(),
                Some(WaitingDisplay::Metadata { .. }) | None => {
                    panic!("a published snapshot waits in the slot")
                }
            }
        };
        assert!(
            handle.send(
                vec![user("before the arm")],
                crate::session::SessionTokens::default()
            ),
            "the retarget opened the resumed target"
        );
        assert_eq!(
            newest_history(&handle),
            vec!["the resumed session's prompt".to_string()],
            "the publish before the arm files the target's own list, not the cell the \
         ended session still claims"
        );
        cell.replace_session(
            resumed,
            vec![
                "the resumed session's prompt".to_string(),
                "typed after the arm".to_string(),
            ],
        );
        assert!(
            handle.send(
                vec![user("after the arm")],
                crate::session::SessionTokens::default()
            ),
            "the publish lands"
        );
        assert_eq!(
            newest_history(&handle),
            vec![
                "the resumed session's prompt".to_string(),
                "typed after the arm".to_string()
            ],
            "and once the arm claims the cell for the resumed session, its list rides again"
        );
    }

    #[test]
    fn a_rotation_starts_the_fresh_target_on_an_empty_history() {
        // The fresh identity's list starts empty: the ended session's
        // prompts are its own no longer, whichever path reads the target's
        // list — the panel's cell, which the /clear empties, or the target
        // itself when the cell is not the fresh session's.
        let saver = Arc::new(
            crate::session::SessionSaver::with_base_dir(
                uuid::Uuid::new_v4(),
                "m".to_string(),
                tempfile::tempdir().expect("tempdir").path().to_path_buf(),
            )
            .with_history(vec!["the ended session's prompt".to_string()]),
        );
        let handle = TranscriptHandle::handle_without_writer(Arc::clone(&saver));
        let fresh = handle.rotate("m", crate::session::SessionTokens::default());
        assert_eq!(
            handle
                .saver
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .history(),
            &[] as &[String],
            "the fresh target {fresh} carries no prompt of the ended session"
        );
    }

    #[test]
    fn set_overlay_replaces_the_recorded_choices_whole() {
        // An empty overlay drops every recorded choice — a `/clear`'s
        // fresh identity does that on purpose — and a fresh document
        // replaces the previous one, key for key.
        let dir = tempfile::tempdir().expect("tempdir");
        let saver = Arc::new(crate::session::SessionSaver::with_base_dir(
            uuid::Uuid::new_v4(),
            "m".to_string(),
            dir.path().to_path_buf(),
        ));
        let (handle, worker) = TranscriptWorker::spawn(Arc::clone(&saver));
        let mut first = dch_config::SessionOverlay::new();
        first.set("display.theme", toml::Value::String("nord".to_string()));
        handle.set_overlay(first);
        {
            // The swap replaces the Arc in the handle's cell; the pin
            // reads through the cell, not the spawn-time clone.
            let pinned = handle
                .saver
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .overlay()
                .get("display.theme")
                .cloned();
            assert_eq!(
                pinned,
                Some(toml::Value::String("nord".to_string())),
                "the first overlay landed"
            );
        }
        handle.set_overlay(dch_config::SessionOverlay::new());
        let after = handle
            .saver
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .overlay()
            .clone();
        assert!(after.is_empty(), "an empty overlay drops every choice");
        worker.join();
    }
}
