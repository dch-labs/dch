//! Session persistence — crash-atomic transcripts under `~/.dch/sessions`.
//!
//! [`SessionSaver`] writes a pair of JSON files per session
//! (`~/.dch/sessions/<uuid>/`): `session.json`, the display
//! conversation, and `machine.json`, the engine's committed history —
//! the working set the model carried. The display file is rewritten
//! atomically after every completed turn through a same-directory
//! temp file and rename; the machine file uses the same discipline
//! under its own stamp, the moment its content was read from the
//! runner. Resume seeds a new engine from the machine file whenever
//! it is at least as new as the display file beside it, so a resumed
//! session continues process-identically — the same messages the
//! model would have seen had the process never exited — and degrades
//! to deriving over the display transcript otherwise. The session id
//! always comes from the agent loop — the saver never mints one.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::Mutex;

use dch_tui::TuiMessage;
use uuid::Uuid;

/// The on-disk format tag this version writes and the only one it reads.
///
/// Everything this saver persists is namespaced by the tag, so a
/// future format change is a new tag rather than a silent
/// reinterpretation: a reader that meets a tag it does not know
/// refuses the file as corrupt instead of guessing at its shape.
const FORMAT: &str = "dch.v1";

/// The format tag of the machine-history sibling file.
///
/// Namespaces the engine-side snapshot the same way [`FORMAT`]
/// namespaces the display transcript, so a machine history written by
/// a future shape is refused rather than misread.
const MACHINE_FORMAT: &str = "dch.machine.v1";

/// The format tag of the remembered-permissions sibling file.
///
/// Pre-release there is no version history to carry: the file is v1
/// now and stays v1 — the rule shapes (tool names, shell verb
/// prefixes, exact command texts, write-path globs) are the format.
/// The two earlier pre-release spellings are read as aliases of the
/// same format, so a session saved before the rename keeps its
/// choices: a `v3` tag carried both lists, and a `v2` tag — allow
/// rules only, the deny list did not exist yet — loads wholesale into
/// the allow list. The oldest files (whole prompt strings, tagged v1
/// before the rename) carry no rule data and lapse into asking once
/// more rather than misread.
const PERMISSIONS_FORMAT: &str = "dch.permissions.v1";

/// The two pre-release aliases, still readable.
///
/// A `v3` file carried both lists under the same shapes this version
/// writes, and a `v2` file carried only allow rules (the deny list did not
/// exist yet), loading wholesale into the allow list.
const PERMISSIONS_FORMAT_V3: &str = "dch.permissions.v3";
const PERMISSIONS_FORMAT_V2: &str = "dch.permissions.v2";

/// How a machine-history snapshot is paired with the display file it is
/// written beside.
///
/// The resume pairs the two files by publication
/// ([`load_machine_in`]), so a snapshot carries the id of
/// the display it was written for. Which id that is depends on how the
/// snapshot reached its write, and the pairing names the case.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum MachinePairing {
    /// The publication the transcript it was taken with landed under.
    ///
    /// The pair's own case, known to the writer that wrote the transcript.
    Under(u64),

    /// The display file's publication as it stands, under the writer lock.
    ///
    /// A snapshot published on its own, with no transcript beside it.
    Display,

    /// The display file's publication, only while the file is still the one
    /// the failed transcript's write read.
    ///
    /// A transcript that failed left its display publication read and
    /// unanswered; the snapshot is written under that same id if the display
    /// has not moved since, so another instance's newer pair is never
    /// overwritten by an older history carrying its number, and refused
    /// otherwise.
    AfterFailure(u64),
}

/// Persists and restores conversation sessions under
/// `~/.dch/sessions/<uuid>/session.json`.
///
/// One directory per session holds `session.json` plus any sibling
/// artifacts the runtime writes alongside it; the saver owns only its
/// own file. Saves are whole-file rewrites through a same-directory
/// temp file and rename, with the staged bytes synced to the disk
/// before the rename lands — so a crash mid-write leaves the previous
/// good transcript intact, and a power loss in the same window
/// cannot leave a zero-length live file where the staged bytes never
/// settled. The session id is consumed, never created —
/// callers pass the identity the agent loop already carries.
pub struct SessionSaver {
    /// The session whose file this saver reads and writes.
    ///
    /// Names the on-disk directory; sourced from the runner, not
    /// minted here, so a saved file always matches the id the loop
    /// is using.
    session_id: Uuid,

    /// The model the session runs, recorded in the envelope.
    ///
    /// Read back by listing and resume so a session can be
    /// re-instantiated with the model it was started with, and
    /// rewritten by a rotation or retarget so the fresh identity
    /// carries the loop's current model rather than the ended
    /// session's.
    pub(crate) model: String,

    /// The working directory the session ran in, if the host named
    /// one.
    ///
    /// Recorded in the envelope beside the model so a listing row
    /// can show where the conversation happened; the host sets it
    /// through [`with_workdir`](Self::with_workdir) after
    /// construction.
    workdir: Option<String>,

    /// The session's name: a few words the model coined from the
    /// conversation's first prompt.
    ///
    /// Set once, asynchronously, when the first prompt of a session
    /// is claimed — the host swaps a titled saver in through
    /// [`with_title`](Self::with_title) the moment the naming call
    /// answers. `None` until then, on a naming call that failed, and
    /// on every session saved before titles existed; a listing row
    /// renders the absence as a dash. The title rides the envelope
    /// so a resume carries the name forward under the same id.
    title: Option<String>,

    /// The task-only subject the session's naming call coins from.
    ///
    /// The opening prompt with any `--skill` preload cut away, kept beside
    /// the title so a naming retry on a resumed session — whose own flags
    /// carry no `--skill` — still names from the user's ask rather than the
    /// skill body the first turn carried. `None` until a subject is
    /// computed and on every session saved before the field existed.
    naming_subject: Option<String>,

    /// The session's permission-mode override, when it carries one.
    ///
    /// Set at launch from `--permission-mode` or the resumed file's
    /// own record, and updated when a `/mode` move lands; written
    /// into every envelope the saver produces so a resume re-seats
    /// the session's own mode instead of the configuration's global
    /// default. `None` — the configuration governs — on a fresh
    /// start without the flag.
    pub(crate) permission_mode: Option<dch_config::PermissionMode>,

    /// The configuration values this session set for itself.
    ///
    /// The session's own layer — the sparse document every `/set` and
    /// `/preset` lands on, written beside the transcript and resolved
    /// over the defaults on a resume. Empty on a fresh session and on
    /// every file saved before the layer existed.
    pub(crate) overlay: dch_config::SessionOverlay,

    /// The prompts this session sent, oldest first.
    ///
    /// The composer's recall across a restart, capped like the editor's
    /// list; written beside the transcript so a resume seeds the editor
    /// with the session's own prompts and nothing else's.
    pub(crate) history: Vec<String>,

    /// How many times each text has been sent, as this saver has counted.
    ///
    /// Seeded by the first list the saver is given and advanced by every
    /// entry the composer appends, and never reduced by the composer's
    /// evictions: the number a re-sent text's occurrence is taken from, where
    /// the list's own count of it has shrunk back with the oldest copy gone.
    submitted: std::collections::HashMap<String, usize>,

    /// The defaults file's hash when this session last loaded it.
    ///
    /// Eight bytes, no values: a resume that finds a different hash says
    /// the defaults moved instead of letting the session silently behave
    /// differently. `None` on sessions saved before the record existed.
    pub(crate) defaults_hash: Option<u64>,

    /// The line's redaction policy: the transcript's own redactor, while
    /// `security.redact_secrets` is on.
    ///
    /// Shared by every copy this saver's line makes — the live saver, a
    /// transcript still waiting, one the writer has taken, one owed a retry —
    /// and read at each write ([`write_under_policy`](Self::write_under_policy)),
    /// under its lock until the write lands: the
    /// redactor is built once from the setting's pattern set when the policy
    /// moves, and a flip through [`set_redaction`](Self::set_redaction)
    /// reaches a save already in flight, whose copy took the cell and not
    /// the setting as it stood. A prompt carrying a secret is scrubbed in
    /// the file under the same rule the model's view and the display are, so
    /// the recall is no durable copy outside the setting's reach. The
    /// composer's own memory stays verbatim. `None` with the setting off.
    redaction: Arc<Mutex<Option<Arc<dch_telemetry::redact::Redactor>>>>,

    /// The configuration's pair of coupled runner limits, as the adopted
    /// defaults state it.
    ///
    /// What a write judges the merged layer's pair against
    /// ([`dch_config::fields::coupled_pair_broken`]): two edits each valid
    /// against the configuration their writer saw can meet on disk into a
    /// pair the loader refuses, and the write drops the one invalid against
    /// the file's newer companion rather than leaving it for a later resume
    /// to refuse. `None` for a saver built outside a launch, which judges
    /// nothing. The cell is the line's, as the redaction's is: a refresh
    /// through the live saver reaches every copy already made — a
    /// transcript the writer has taken, one waiting, one owed a retry — so
    /// a write never judges the layer against a pair a later defaults
    /// adoption has already replaced.
    coupling: Arc<Mutex<Option<dch_config::fields::RunnerCoupling>>>,

    /// The edits this saver's line has dropped at a write: the key, the
    /// revision the write refused, and why.
    ///
    /// Shared across the copies like the record, so a publish's temporary
    /// reports where the live saver reads; the operator's log carries each
    /// as it happens.
    dropped: Arc<Mutex<Vec<(String, u64, String)>>>,

    /// The root sessions directory, injectable for tests.
    ///
    /// Every path the saver touches derives from it, so pointing it
    /// at a throwaway directory moves the whole on-disk footprint —
    /// the seam that keeps tests off the real `~/.dch/sessions`.
    base_dir: PathBuf,

    /// What this saver changed of its settings since they last stood as
    /// the file's.
    ///
    /// Shared with every copy the `with_…` builders and
    /// [`with_identity`](Self::with_identity) make of this saver, behind a
    /// lock: the TUI rebuilds the saver for each setting it moves, and the
    /// writer thread saves through a copy — so the record is one for them
    /// all, the builders mark into it from whichever copy, and the save
    /// that lands clears it for the live saver too
    /// ([`Self::save_metadata`]). A poisoned lock is taken rather than
    /// propagated, as the record is the saver's own bookkeeping.
    /// [`settled`](Self::settled) starts a record of its own, as a saver
    /// built from a document shares nothing with the one before it.
    changes: Arc<Mutex<Changes>>,
}

/// Summary of one saved session, as returned by listing.
///
/// Read from the file's envelope rather than filesystem metadata, so
/// a transcript copied between machines keeps its real model and
/// activity time instead of the copy's.
#[derive(Debug, Clone, PartialEq)]
pub struct SessionSummary {
    /// The session identity, also the on-disk directory name.
    ///
    /// Reported from the directory rather than the envelope inside,
    /// so it is always the address a `--resume` can reach — the two
    /// agree for every file this saver writes and stay coherent for
    /// one copied or moved by hand.
    pub id: Uuid,

    /// The model the session ran.
    ///
    /// Read from the envelope so a listing shows what the session
    /// actually used, letting a user pick a session to resume
    /// without remembering which model it started with.
    pub model: String,

    /// When the session was last saved.
    ///
    /// Each save restamps this, so it tracks the last completed
    /// turn rather than the session's start.
    pub last_activity: chrono::DateTime<chrono::Utc>,

    /// How many messages the transcript holds.
    ///
    /// The user's submissions, one per prompt — not the raw entry
    /// count: tool calls, replies, and error rows stay out, and so do
    /// steered echo rows, which carry the session's own words (a
    /// steer, a hook-injected reminder) rather than a prompt the user
    /// submitted.
    pub user_message_count: usize,

    /// The working directory the session ran in, when the envelope
    /// recorded one.
    ///
    /// The picker's rows show it so two sessions on the same model
    /// in different repos read differently at a glance. `None` on
    /// sessions saved before the field existed.
    pub workdir: Option<String>,

    /// The session's name, when the naming call answered.
    ///
    /// A few words the model coined from the conversation's first
    /// prompt — the column a user actually picks a resume by, since
    /// ids and timestamps cannot say what a conversation was about.
    /// `None` on sessions saved before titles existed and on ones
    /// whose naming call never answered; the listing renders the
    /// absence as a dash.
    pub title: Option<String>,

    /// The engine's context-size estimate at the last save.
    ///
    /// The same figure a running TUI's usage bar fills against and a
    /// headless run's save records from the loop itself, so the
    /// listing's CONTEXT column and the session agree on what
    /// "context" means — approximately the context a resume
    /// re-loads, since a resume replays capped previews and
    /// re-estimates — not the session's lifetime token spend, which
    /// grows monotonically and can dwarf any window.
    pub context_tokens: u64,
}

/// The machine-history sibling's on-disk shape; private like
/// [`StoredSession`].
///
/// Carries the engine's committed conversation under its own format
/// tag and stamp. The stamp is the snapshot's read time, so the pair
/// rule — a machine history older than the display file beside it is
/// stale — judges content age, not write order.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
struct StoredMachine {
    /// The format tag; [`MACHINE_FORMAT`] for everything this version
    /// writes.
    ///
    /// Refused on read when unknown, exactly as the display file's
    /// tag is.
    format: String,

    /// When the runner's committed history was read for this
    /// snapshot.
    ///
    /// Written by the caller at read time and compared against the
    /// display file's save stamp on resume.
    saved_at: chrono::DateTime<chrono::Utc>,

    /// The engine's committed history, in conversation order.
    ///
    /// Verbatim loopctl messages — the working set the model carried
    /// — so seeding a new runner from it continues the session exactly
    /// where the process left off.
    messages: Vec<loopctl::message::Message>,

    /// How many compaction passes the session had run when this
    /// snapshot was taken.
    ///
    /// The display transcript is the usual witness — its Compacted
    /// rows explain why the engine half is small — but a headless
    /// session's transcript builder never records one, so the count
    /// rides the snapshot itself and the resume guard reads it as the
    /// same exemption. Absent in older files, reading as zero: a
    /// pre-count snapshot never claims a compaction it cannot show.
    #[serde(default)]
    compactions: u32,
    /// The display publication this snapshot was written for.
    ///
    /// The display file's id at the write, so the resume can tell a snapshot
    /// written for the file beside it from one an earlier save left behind,
    /// whatever either stamp says. `0` on files saved before it existed.
    #[serde(default)]
    publication: u64,
}

/// Errors arising while saving, loading, or listing sessions.
///
/// Typed so resume can tell "no such session" (start fresh) from
/// "the file is corrupt" (warn, offer salvage) instead of matching
/// on message text.
#[derive(Debug, thiserror::Error)]
pub enum SessionError {
    /// No session exists under the requested session id.
    ///
    /// A normal state — a typo'd id, a deleted file, or a stray
    /// regular file squatting on the directory's name — and distinct
    /// from corruption: the caller can degrade to a fresh session
    /// without warning about damaged history.
    #[error("session {0} not found")]
    NotFound(Uuid),

    /// The file exists but is not a readable session transcript.
    ///
    /// Covers unparseable JSON, a wrong envelope shape, and an
    /// unknown format tag — anything a future version or a foreign
    /// writer could leave behind.
    #[error("session file is corrupt: {0}")]
    Corrupt(String),

    /// The filesystem refused a read or write.
    ///
    /// Permissions, a full disk, a vanished directory — failures of
    /// the medium rather than the file's contents. Unlike the other
    /// variants this one tends to block every subsequent session
    /// operation too, so callers treat it as a hard stop.
    #[error("session I/O error: {0}")]
    Io(#[from] std::io::Error),

    /// The transcript could not be serialized.
    ///
    /// A write-side failure only — the in-memory conversation could
    /// not be turned into JSON. Loads never produce it: an
    /// unparseable file is reported as corruption instead.
    #[error("session serialization error: {0}")]
    Serde(#[from] serde_json::Error),

    /// A document another saver wrote first.
    ///
    /// The file moved under a write that had read it: another saver wrote
    /// the session between the read and the landing.
    ///
    /// The settings save finds it under the rename and puts its envelope over
    /// the newer document once; a second move is this error. A publish finds
    /// it once and gives way: the next one carries the conversation.
    #[error("session {0} was written by another saver as this one wrote")]
    Moved(Uuid),

    /// The file holds a save the write does not carry: rows a retried publish
    /// lacks, or a display file newer than a machine snapshot.
    ///
    /// A fresh publish is never judged this way — it is the newest save of
    /// its session whatever the clock says — but the retry of a failed one
    /// is: another saver may have advanced the session while this one was
    /// owed, and a write of the older rows would put them back over the
    /// newer ones. The rows are not merged; the publish gives way. A machine
    /// snapshot older than the display file gives way the same way, so the
    /// pair the resume reads is never split the wrong way round.
    #[error("session {0} holds a newer save than this one carries")]
    Superseded(Uuid),
}

/// The on-disk JSON shape; private — callers go through
/// [`SessionSaver`].
///
/// The envelope wraps the messages with the fields listing and resume
/// need, so a summary never requires parsing the message array. Field
/// order is fixed for diff-stability across saves; the `format` tag
/// versions the shape so a reader can refuse what it does not know.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub(crate) struct StoredSession {
    /// The format tag; [`FORMAT`] for everything this version writes.
    ///
    /// Checked on every read — an unknown tag is refused as
    /// corruption, which is what keeps a future format readable
    /// only by the version that understands it.
    format: String,

    /// The session identity the agent loop minted.
    ///
    /// Recorded for provenance and inspection; the directory name —
    /// not this field — is the addressable identity a resume or
    /// listing resolves by.
    session_id: Uuid,

    /// The model the session ran.
    ///
    /// Written by the host at saver construction so the envelope
    /// always carries it; the listing surfaces it, and a resume reads
    /// it as its default model — resolved through `[[models]]` onto
    /// the pre-selection base, an explicit `--model` still winning.
    model: String,

    /// When this save happened; restamped per save.
    ///
    /// The listing's last-activity column and its newest-first sort
    /// both read this stamp, never filesystem metadata — a
    /// transcript copied between machines keeps its real history.
    saved_at: chrono::DateTime<chrono::Utc>,

    /// The conversation in order, interleaving preserved.
    ///
    /// The display model verbatim: what renders in the TUI is what
    /// was saved, and resume seeds both the display and the agent
    /// reconstruction from this one array.
    messages: Vec<TuiMessage>,

    /// The session's cumulative token totals at save time.
    ///
    /// Restamped per save like the timestamp, so the newest file
    /// carries the whole session's accounting. Absent on files saved
    /// before totals were persisted; those read as zero and keep
    /// accumulating from the resume.
    #[serde(default)]
    tokens: SessionTokens,

    /// The working directory the session ran in.
    ///
    /// Written by the host at saver construction so the picker's
    /// rows can tell sessions apart at a glance — two sessions on
    /// the same model in different repos read differently. Absent on
    /// files saved before the field existed; those read as none.
    #[serde(default)]
    workdir: Option<String>,

    /// The session's name: a few words the model coined from the
    /// conversation's first prompt.
    ///
    /// Written by the host once the naming call answers, so every
    /// save after that carries it. Absent on files saved before
    /// titles existed and on sessions whose naming call never
    /// answered; those read as none and a listing renders the
    /// absence as a dash.
    #[serde(default)]
    title: Option<String>,

    /// The task-only opening prompt the session's naming call coins from.
    ///
    /// The opening prompt with any `--skill` preload cut away — written by
    /// the host when the session's naming arms, so a naming retry on a
    /// resumed session (whose own flags carry no `--skill`) still names
    /// from the user's ask rather than the skill body the first turn
    /// carried. Absent on files saved before the field existed; those fall
    /// back to the history's own reading.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    naming_subject: Option<String>,

    /// The permission mode this session runs under, when one was
    /// chosen for it.
    ///
    /// Written when the session carries its own override — a
    /// `--permission-mode` flag at launch or a `/mode` move — and
    /// adopted by a resume, so the session keeps its own mode whatever
    /// the configuration's global default says. Absent on sessions
    /// without an override and on files saved before the field
    /// existed; those read as none and the configuration governs.
    #[serde(default)]
    permission_mode: Option<dch_config::PermissionMode>,

    /// The configuration values this session set for itself.
    ///
    /// The session's own choices, in the file's own shape — only the keys
    /// it stated, values spelled as the file spells them. Skipped while
    /// empty, so an older file reads back exactly as it saved and a
    /// session that never chose carries nothing.
    #[serde(default, skip_serializing_if = "dch_config::SessionOverlay::is_empty")]
    config: dch_config::SessionOverlay,

    /// The prompts this session sent, oldest first.
    ///
    /// The composer's recall across a restart: the session's own
    /// prompts, the oldest evicted first at the cap. Skipped while
    /// empty, which is every file saved before the list existed.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    history: Vec<String>,

    /// The defaults file's hash when this session last loaded it.
    ///
    /// Eight bytes, no values, no secrets: a resume that finds a
    /// different hash says the defaults moved. Skipped while absent,
    /// which is every file saved before the record existed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    defaults_hash: Option<u64>,
    /// This save's place in the session's publication order.
    ///
    /// The greater of the file's own value and the machine-history sibling's,
    /// plus one, at every write under the writer lock: it rises by one per
    /// save whatever the clock does, and a display lost and republished while
    /// its snapshot survives resumes ahead of that snapshot rather than
    /// behind it, so the pair is never refused for lagging its own half.
    /// `0` on files saved before it existed. The sibling carries the id of
    /// the display it was written for, and the resume pairs the two by it.
    #[serde(default)]
    publication: u64,
}

/// A session's cumulative token accounting.
///
/// The settings a saver carries beside the conversation.
///
/// The block a save writes over the document — the model, the working
/// directory, the title, the naming subject, the permission mode, the
/// overlay, the defaults hash and the recall — read off the file at the
/// save, so that what the save puts over it is only what this saver
/// changed since its settings last stood as the file's ([`Changes`]),
/// never its whole block over another instance's. The recall is a list
/// that only grows: what the saver added since the file's list was its
/// own follows the file's entries, and the composer caps its own copy
/// of it on a resume.
#[derive(Clone, PartialEq)]
pub(crate) struct Settings {
    /// The model the session's requests name.
    ///
    /// The one the loop runs, as a launch or a resume settled it: a
    /// `/model` moves it, and the file names the loop that writes it.
    model: String,

    /// The directory the session serves, as the launch named it.
    ///
    /// A fact of the launch rather than of the conversation, carried so a
    /// resume shows the session under the directory it served.
    workdir: Option<String>,

    /// The session's name, when it has one.
    ///
    /// Coined by the first claimed prompt's naming call and dropped on a
    /// `/clear`'s fresh conversation; a resume carries the resumed
    /// session's own.
    title: Option<String>,

    /// The task-only opening prompt the session's naming call coins from.
    ///
    /// Computed when the session's naming arms — the opening prompt with
    /// any `--skill` preload cut away — and kept beside the title so a
    /// naming retry on a resumed session names from the ask, not the
    /// skill. Dropped on a `/clear`'s fresh conversation with the title; a
    /// resume carries the resumed session's own.
    naming_subject: Option<String>,

    /// The permission mode the session runs under, when it settled one.
    ///
    /// `None` until the session takes one — the configuration's default or
    /// a `/mode` — and from then on a fact of the session, so a later
    /// resume without a launch override runs the conversation under it.
    permission_mode: Option<dch_config::PermissionMode>,

    /// The session's overlay: its configuration over the defaults.
    ///
    /// The keys the session accepted through `/set` and its kin, flattened
    /// to dotted paths; reconciled key by key when another instance of the
    /// session moved some of them first.
    overlay: dch_config::SessionOverlay,

    /// The defaults file's hash when the session last loaded it.
    ///
    /// Eight bytes and no values: a resume that finds a different hash says
    /// the defaults moved instead of running the session as if they had
    /// not, and `None` marks a session saved before the record existed.
    defaults_hash: Option<u64>,

    /// The prompts this session sent, oldest first.
    ///
    /// The file's own list with the saver's additions after it, as a resume
    /// seeds the composer's recall from; written by a save as reconciled,
    /// never as the saver's copy over a longer list another instance left.
    recall: Vec<String>,
}

impl Settings {
    /// The settings the document on disk carries.
    ///
    /// Read off a loaded envelope, so a save can reconcile the saver's
    /// changes over what the file holds rather than over what it remembers.
    fn of(stored: &StoredSession) -> Self {
        Self {
            model: stored.model.clone(),
            workdir: stored.workdir.clone(),
            title: stored.title.clone(),
            naming_subject: stored.naming_subject.clone(),
            permission_mode: stored.permission_mode,
            overlay: stored.config.clone(),
            defaults_hash: stored.defaults_hash,
            recall: stored.history.clone(),
        }
    }

    /// Cut the recall to the editor's cap, the oldest entries first to go.
    ///
    /// The cap a written list keeps, not one the reconciliation reads: the
    /// composer evicts from its own list as it grows past
    /// [`dch_tui::InputHistory::max_entries`], and a save that merged the
    /// file's list with the additions since would otherwise write back every
    /// evicted prompt and keep rewriting them. Taken from the editor's own
    /// figure, so the two cannot drift.
    pub(crate) fn cap_the_recall(&mut self) {
        let cap = dch_tui::InputHistory::max_entries();
        if let Some(evicted) = self.recall.len().checked_sub(cap) {
            self.recall.drain(..evicted);
        }
    }

    /// The block as the resume reads it: the model, the mode, the title, the
    /// overlay, the recall and the defaults hash, each on its own.
    ///
    /// The shape a queued record hands the resume in, so the runner resolves
    /// its policy from what a save of that record would land.
    pub(crate) fn into_parts(
        self,
    ) -> (
        String,
        Option<dch_config::PermissionMode>,
        Option<String>,
        dch_config::SessionOverlay,
        Vec<String>,
        Option<u64>,
    ) {
        let Settings {
            model,
            workdir: _,
            title,
            naming_subject: _,
            permission_mode,
            overlay,
            defaults_hash,
            recall,
        } = self;
        (
            model,
            permission_mode,
            title,
            overlay,
            recall,
            defaults_hash,
        )
    }

    /// This block over `stored`'s: its rows, totals and stamp left as they are.
    ///
    /// The seven settings replace the document's; the conversation, its
    /// totals and the stamp the transcript check read stay as the document
    /// had them, since a save publishes nothing of the conversation the
    /// caller did not hand it.
    fn apply(self, stored: &mut StoredSession) {
        stored.model = self.model;
        stored.workdir = self.workdir;
        stored.title = self.title;
        stored.naming_subject = self.naming_subject;
        stored.permission_mode = self.permission_mode;
        stored.config = self.overlay;
        stored.defaults_hash = self.defaults_hash;
        stored.history = self.recall;
    }
}

/// What a saver changed of its settings since they last stood as the
/// file's: each change the value it took, stamped with the revision it was
/// marked at.
///
/// Every `with_…` that moves a setting marks the value here under a revision
/// the record advances, so no two marks share one, and every copy of the
/// saver — the TUI rebuilds it per setting, and the writer saves through a
/// copy — shares the record, so a mark made on any copy is seen by the next
/// save from any other, with its value: a copy older than the mark never
/// writes its own stale value under it. A save reads the record as a
/// snapshot and, once its write lands, acknowledges the snapshot's revision
/// ([`Self::acknowledge`]): every change marked at or before it is
/// forgotten, and one marked after it — a commit the TUI accepted while the
/// write was in flight — stands pending for the next save. A plain clear
/// would drop that later commit; no clear at all would re-apply a landed
/// change over a newer value another instance wrote. The overlay is marked
/// key by key against the saver's own previous overlay, and the recall by
/// the entries added to its list. A saver built from a document starts with
/// nothing recorded ([`SessionSaver::settled`]): its block is the file's,
/// not a change to it, and what the adoption refused is marked removed key
/// by key ([`SessionSaver::with_overlay_entries_removed`]) — no save puts a
/// whole block over the file's.
#[derive(Debug, Clone)]
struct Changes {
    /// The revision the next mark takes, advanced by every mark.
    ///
    /// Never reused within a record, so an acknowledgement at one revision
    /// names exactly the marks made up to it.
    revision: u64,

    /// The last revision a landed write on this record's line acknowledged.
    ///
    /// Shared with the detached copies [`SessionSaver::with_pending_of`]
    /// makes of a record, which carry the marks as they stood when copied:
    /// when the write they rode lands and acknowledges in the original, the
    /// copy reads it here and drops the marks it wrote
    /// ([`Self::settle_acknowledged`]); when that write fails, nothing
    /// lands here and the copy keeps them for its own save. The revision
    /// numbering is the original's, so a mark made on a copy after it was
    /// taken shares the line with the original's later marks: the TUI never
    /// marks on a copy, and a saver built from a document starts a record
    /// of its own. A copy's own write advances [`own`](Self::own), never
    /// this line — the marks it made are not the line's to settle.
    acknowledged: std::sync::Arc<std::sync::atomic::AtomicU64>,

    /// The last revision a landed write through this record acknowledged.
    ///
    /// A root record's own counter is its line — the same arc, so its
    /// writes settle its copies. A copy's is fresh: its own writes advance
    /// it, and a mark the copy made itself, carried into another record,
    /// names it — only a write that read that mark lands it, where an
    /// ancestor's write at the same number lands nothing of the copy's.
    own: std::sync::Arc<std::sync::atomic::AtomicU64>,

    /// The revision through which this record's marks were copied from
    /// another record, when it is a detached copy.
    ///
    /// `u64::MAX` on a record that is its own line. A copy
    /// ([`SessionSaver::with_pending_of`]) narrows it to the revision it
    /// copied through: the line may settle the copied marks, and never the
    /// marks the copy makes after — those carry the copy's own counter,
    /// which runs on from where the original's stood, so a later revision
    /// on the original's line can equal one of theirs without meaning it.
    /// A copy of a copy keeps the narrower of the two: its source's own
    /// later marks sit above the inherited cap, and a copy of it may not
    /// widen the boundary that protects them.
    copied_through: u64,

    /// The model moved to, and the revision marked at.
    ///
    /// `None` while the file's model stands; set by a `/model`, a switch of
    /// identity under another model, or a launch model flag over a resumed
    /// document.
    model: Option<(String, u64)>,

    /// The working directory moved to — `None` for none — and the revision.
    ///
    /// `None` for the slot while the file's stands; the inner `None` is a
    /// move to no directory, as a copy detached from one would record.
    workdir: Option<(Option<String>, u64)>,

    /// The title moved to — `None` for untitled — and the revision.
    ///
    /// The naming call's coinage, a relabel, or a `/clear`'s reset to
    /// untitled; the slot empty while the file's title stands.
    title: Option<(Option<String>, u64)>,

    /// The naming subject moved to — `None` for none — and the revision.
    ///
    /// The task-only opening prompt when the session's naming arms, or a
    /// `/clear`'s reset to none; the slot empty while the file's subject
    /// stands.
    naming_subject: Option<(Option<String>, u64)>,

    /// The permission mode moved to — `None` for none — and the revision.
    ///
    /// A `/mode` in this instance: only this mark lets a save put a mode
    /// over the file's, so another instance's tighter one stands under an
    /// unrelated commit here.
    mode: Option<(Option<dch_config::PermissionMode>, u64)>,

    /// The defaults hash moved to — `None` for none — and the revision.
    ///
    /// The commit that adopted new defaults lands the hash with them, and
    /// a save in between names the defaults the loop still runs.
    hash: Option<(Option<u64>, u64)>,

    /// The overlay leaves that moved: the mark each took
    /// ([`OverlayMark`]) and the revision marked at.
    ///
    /// Keyed by the leaf's own keys, one segment each, so a save puts a
    /// moved leaf over the file's and leaves every other of the file's
    /// overlay as it found them — and a key holding a dot is the one key it
    /// is, never the nested path it spells.
    overlay: std::collections::BTreeMap<Vec<String>, (OverlayMark, u64)>,

    /// The recall entries added since the saver's list last stood as the
    /// file's: the text, which submission of it this is — the first `A` of
    /// `A, B, A` the first, the last the second, a re-sent text after its
    /// oldest copy left the next — and the revision marked at.
    ///
    /// Append-only by construction: an entry the composer's cap dropped
    /// from the saver's list is no removal here, and the file's list only
    /// ever grows by these, each to its occurrence and never past it.
    recall: Vec<(String, usize, u64)>,

    /// The marks carried in from another record
    /// ([`carry_unmarked`](Self::carry_unmarked)), each with the line and
    /// revision it came from.
    ///
    /// A carried mark is owed to the record that marked it first: when a
    /// write on that line lands it, the mark goes from here too, read at
    /// every snapshot ([`settle_acknowledged`](Self::settle_acknowledged))
    /// as a copied record's marks are. Only while it still sits at the
    /// revision this record gave it — a later word on the same setting is
    /// this record's own and stands.
    carried: Vec<Carried>,
}

impl Default for Changes {
    /// A record that is its own line: nothing marked, nothing copied.
    ///
    /// Every saver's record starts here, and `settled` starts one afresh;
    /// only a copy ([`SessionSaver::with_pending_of`]) narrows
    /// `copied_through` from the whole range to the revision it took.
    fn default() -> Self {
        let line = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));
        Self {
            revision: 0,
            acknowledged: std::sync::Arc::clone(&line),
            own: line,
            copied_through: u64::MAX,
            model: None,
            workdir: None,
            title: None,
            naming_subject: None,
            mode: None,
            hash: None,
            overlay: std::collections::BTreeMap::new(),
            recall: Vec::new(),
            carried: Vec::new(),
        }
    }
}

impl Changes {
    /// Whether nothing stands marked.
    ///
    /// Read after the line's acknowledgements are settled, so a copied mark
    /// a landed write wrote counts as nothing; the writer's test before it
    /// queues a restamped entry again.
    fn is_empty(&self) -> bool {
        self.model.is_none()
            && self.workdir.is_none()
            && self.title.is_none()
            && self.naming_subject.is_none()
            && self.mode.is_none()
            && self.hash.is_none()
            && self.overlay.is_empty()
            && self.recall.is_empty()
    }

    /// Stamp the next mark's revision.
    ///
    /// Advanced by every mark, so a save that read the record at one
    /// revision can tell a later mark from the ones it wrote.
    fn mark(&mut self) -> u64 {
        self.revision = self.revision.saturating_add(1);
        self.revision
    }

    /// Record the overlay keys that differ between the saver's previous
    /// overlay and its next one.
    ///
    /// Both flattened to their leaves and compared path by path: a path
    /// whose value changed or appeared is recorded with its new value, one
    /// that vanished with `None`, and every other path is left out, so the
    /// file's value for it stands whoever wrote it.
    fn overlay_moved(
        &mut self,
        from: &dch_config::SessionOverlay,
        to: &dch_config::SessionOverlay,
    ) {
        let leaves = |overlay: &dch_config::SessionOverlay| {
            overlay
                .leaves()
                .into_iter()
                .collect::<std::collections::BTreeMap<_, _>>()
        };
        let (from, to) = (leaves(from), leaves(to));
        for keys in from.keys().chain(to.keys()) {
            let (was, is) = (from.get(keys), to.get(keys));
            if was != is {
                let at = self.mark();
                self.overlay.insert(
                    keys.clone(),
                    (
                        is.cloned().map_or(OverlayMark::Remove, OverlayMark::Set),
                        at,
                    ),
                );
            }
        }
    }

    /// Record the recall entries the composer appended, each under the
    /// submission number the saver counted for its text.
    ///
    /// An entry the composer evicted is no removal, since the file's list is
    /// only ever added to, and a text re-sent after its oldest copy left is
    /// an addition under its next number, not the one the list still shows.
    /// Whether the file's list already holds an addition is read where it
    /// lands ([`Self::over`]), by the same number.
    fn recall_added(&mut self, additions: &[(String, usize)]) {
        for (entry, occurrence) in additions {
            let at = self.mark();
            self.recall.push((entry.clone(), *occurrence, at));
        }
    }

    /// Forget every change marked at or before `written`, the revision a
    /// landed write read its record at; a change marked after it stands.
    ///
    /// A slot, a key and a recall entry are judged by the same line: the
    /// revision stamped into each when it was marked. The revision is
    /// published to this record's counter, and a copy's landing also
    /// publishes to the line what it persisted of the marks it inherited —
    /// every one at or below its boundary was in the record the write read —
    /// so a record carrying them watches the line and sees them landed; its
    /// own marks, above the boundary, stay on its counter alone. A carried
    /// mark the write read is published the same way to the line that owes
    /// it, so a copy's landing of a mark it took from its source settles
    /// every record carrying it from the source.
    fn acknowledge(&mut self, written: u64) {
        self.own
            .fetch_max(written, std::sync::atomic::Ordering::AcqRel);
        if self.copied_through != u64::MAX {
            let inherited = written.min(self.copied_through);
            self.acknowledged
                .fetch_max(inherited, std::sync::atomic::Ordering::AcqRel);
        }
        for carried in &self.carried {
            if carried.here <= written {
                carried
                    .line
                    .fetch_max(carried.at, std::sync::atomic::Ordering::AcqRel);
            }
        }
        Self::forget(&mut self.model, written);
        Self::forget(&mut self.workdir, written);
        Self::forget(&mut self.title, written);
        Self::forget(&mut self.naming_subject, written);
        Self::forget(&mut self.mode, written);
        Self::forget(&mut self.hash, written);
        self.overlay.retain(|_, (_, at)| *at > written);
        self.recall.retain(|(_, _, at)| *at > written);
        self.carried.retain(|carried| carried.here > written);
    }

    /// Forget every change a landed write on this line has acknowledged
    /// since the record was copied, as a detached copy reads it, and every
    /// carried mark its own line has landed since.
    ///
    /// The original's `acknowledge` forgets in place and publishes the
    /// revision; a copy made before it reads that revision here, at every
    /// snapshot, and holds only what no write has landed. A carried mark is
    /// read against the line it came from the same way, and goes only while
    /// it still sits at the revision this record gave it.
    fn settle_acknowledged(&mut self) {
        let landed = self.acknowledged.load(std::sync::atomic::Ordering::Acquire);
        let written = landed.min(self.copied_through);
        if written > 0 {
            self.acknowledge(written);
        }
        let mut kept = Vec::with_capacity(self.carried.len());
        for carried in std::mem::take(&mut self.carried) {
            let landed = carried
                .line
                .load(std::sync::atomic::Ordering::Acquire)
                .min(carried.bound);
            if landed < carried.at {
                kept.push(carried);
                continue;
            }
            if self.mark_revision(&carried.key) == Some(carried.here) {
                self.forget_mark(&carried.key);
            }
        }
        self.carried = kept;
    }

    /// Note every mark above this record's boundary that no note names yet,
    /// as a copy of this record is taken.
    ///
    /// The marks a copy takes whole from a source above the source's own
    /// boundary are the source's own, or ones it carried in: the copy's
    /// landing forgets them on the copy, and the source's landing of them
    /// must settle the copy too — so each is noted with its provenance
    /// ([`provenance_of`](Self::provenance_of)) while the source's boundary
    /// and counter still stand, the one input the lookup reads. A mark that
    /// already carries its note keeps it.
    fn note_above_boundary(&mut self) {
        let boundary = self.copied_through;
        let mut owed = Vec::new();
        let mut note = |key: CarriedKey, at: u64, changes: &Changes| {
            if at > boundary
                && !changes
                    .carried
                    .iter()
                    .any(|carried| carried.key == key && carried.here == at)
            {
                let (line, at, bound) = changes.provenance_of(&key, at);
                owed.push(Carried {
                    key,
                    line,
                    at,
                    here: at,
                    bound,
                });
            }
        };
        for slot in [
            (CarriedKey::Model, self.model.as_ref().map(|(_, at)| at)),
            (CarriedKey::Workdir, self.workdir.as_ref().map(|(_, at)| at)),
            (CarriedKey::Title, self.title.as_ref().map(|(_, at)| at)),
            (
                CarriedKey::NamingSubject,
                self.naming_subject.as_ref().map(|(_, at)| at),
            ),
            (CarriedKey::Mode, self.mode.as_ref().map(|(_, at)| at)),
            (CarriedKey::Hash, self.hash.as_ref().map(|(_, at)| at)),
        ] {
            if let Some(at) = slot.1 {
                note(slot.0, *at, self);
            }
        }
        for (keys, (_, at)) in &self.overlay {
            note(CarriedKey::Overlay(keys.clone()), *at, self);
        }
        for (entry, occurrence, at) in &self.recall {
            note(CarriedKey::Recall(entry.clone(), *occurrence), *at, self);
        }
        self.carried.extend(owed);
    }

    /// Add every mark `from` holds for a slot, an overlay leaf or a recall
    /// entry this record leaves unmarked, at this record's own revisions,
    /// each noted with the line and revision it is owed to.
    ///
    /// The carry of a replaced entry's pending changes: where both records
    /// mark the same one, this record's mark stands — the newer word — and
    /// nothing of `from`'s numbering reaches this line but as provenance
    /// ([`Carried`]): a write landing the mark on the line that owes it lands
    /// it here too, and the carried copy never writes it a second time over a
    /// value another instance put there meanwhile. A mark `from` itself
    /// imported keeps the line it was first marked on
    /// ([`provenance_of`](Self::provenance_of)), so the write that owes it is
    /// still the one on that line, however many records it has ridden through.
    fn carry_unmarked(&mut self, from: &Changes) {
        let Self {
            revision,
            model,
            workdir,
            title,
            naming_subject,
            mode,
            hash,
            overlay,
            recall,
            carried,
            ..
        } = self;
        let mut next = || {
            *revision = revision.saturating_add(1);
            *revision
        };
        Self::carry_slot(
            model,
            from.model.as_ref(),
            &mut next,
            from,
            CarriedKey::Model,
            carried,
        );
        Self::carry_slot(
            workdir,
            from.workdir.as_ref(),
            &mut next,
            from,
            CarriedKey::Workdir,
            carried,
        );
        Self::carry_slot(
            title,
            from.title.as_ref(),
            &mut next,
            from,
            CarriedKey::Title,
            carried,
        );
        Self::carry_slot(
            naming_subject,
            from.naming_subject.as_ref(),
            &mut next,
            from,
            CarriedKey::NamingSubject,
            carried,
        );
        Self::carry_slot(
            mode,
            from.mode.as_ref(),
            &mut next,
            from,
            CarriedKey::Mode,
            carried,
        );
        Self::carry_slot(
            hash,
            from.hash.as_ref(),
            &mut next,
            from,
            CarriedKey::Hash,
            carried,
        );
        for (keys, (mark, at)) in &from.overlay {
            if !overlay.contains_key(keys) {
                let key = CarriedKey::Overlay(keys.clone());
                let (line, at, bound) = from.provenance_of(&key, *at);
                let here = next();
                overlay.insert(keys.clone(), (mark.clone(), here));
                carried.push(Carried {
                    key,
                    line,
                    at,
                    here,
                    bound,
                });
            }
        }
        for (entry, occurrence, at) in &from.recall {
            if !recall
                .iter()
                .any(|(held, at, _)| held == entry && at == occurrence)
            {
                let key = CarriedKey::Recall(entry.clone(), *occurrence);
                let (line, at, bound) = from.provenance_of(&key, *at);
                let here = next();
                recall.push((entry.clone(), *occurrence, here));
                carried.push(Carried {
                    key,
                    line,
                    at,
                    here,
                    bound,
                });
            }
        }
    }

    /// Where a mark carried out of this record is owed: the line, the
    /// revision and the boundary its own carried note names when it holds
    /// one for the mark as it stands, else this record's line with the
    /// revision it marked and the boundary it was taken through.
    ///
    /// A mark this record imported keeps its first provenance through every
    /// later carry — the write that owes it is the one on the line it was
    /// first marked on, and a copy of a copy may not re-address it to a line
    /// no write of it will ever land on. The note is read only while the
    /// mark still sits at the revision the carry gave it: a setting marked
    /// again since is this record's own word, and the first write's landing
    /// takes nothing of it. A mark this record made itself is owed to the
    /// counter its own writes advance, unbounded — a copy's standing
    /// override is landed by the copy's write, not hidden behind the
    /// ancestor's line as an ancestor's number would hide it — and a mark it
    /// copied through is owed to the line, bounded as this record is.
    fn provenance_of(
        &self,
        key: &CarriedKey,
        at: u64,
    ) -> (std::sync::Arc<std::sync::atomic::AtomicU64>, u64, u64) {
        match self
            .carried
            .iter()
            .find(|carried| carried.key == *key && carried.here == at)
        {
            Some(carried) => (
                std::sync::Arc::clone(&carried.line),
                carried.at,
                carried.bound,
            ),
            None if at > self.copied_through => (std::sync::Arc::clone(&self.own), at, u64::MAX),
            None => (
                std::sync::Arc::clone(&self.acknowledged),
                at,
                self.copied_through,
            ),
        }
    }

    /// Take `from`'s mark into `slot` when `slot` stands empty, at the next
    /// revision, noted as owed where `source` owes it.
    ///
    /// The slot rule of [`carry_unmarked`](Self::carry_unmarked) for the five
    /// single-value settings; where `slot` already marks one, the record's
    /// own word stands and `from`'s is left where it is.
    fn carry_slot<T: Clone>(
        slot: &mut Option<(T, u64)>,
        from: Option<&(T, u64)>,
        next: &mut impl FnMut() -> u64,
        source: &Changes,
        key: CarriedKey,
        carried: &mut Vec<Carried>,
    ) {
        if slot.is_none()
            && let Some((value, at)) = from
        {
            let (line, at, bound) = source.provenance_of(&key, *at);
            let here = next();
            *slot = Some((value.clone(), here));
            carried.push(Carried {
                key,
                line,
                at,
                here,
                bound,
            });
        }
    }

    /// The revision the mark on `key` sits at, when the record holds one.
    ///
    /// Read as a carried mark's source lands it
    /// ([`settle_acknowledged`](Self::settle_acknowledged)): equal to the
    /// revision the carry gave it, the mark is still the carried one and
    /// goes; anything else is a later word on the setting and stands.
    fn mark_revision(&self, key: &CarriedKey) -> Option<u64> {
        match key {
            CarriedKey::Model => self.model.as_ref().map(|(_, at)| *at),
            CarriedKey::Workdir => self.workdir.as_ref().map(|(_, at)| *at),
            CarriedKey::Title => self.title.as_ref().map(|(_, at)| *at),
            CarriedKey::NamingSubject => self.naming_subject.as_ref().map(|(_, at)| *at),
            CarriedKey::Mode => self.mode.as_ref().map(|(_, at)| *at),
            CarriedKey::Hash => self.hash.as_ref().map(|(_, at)| *at),
            CarriedKey::Overlay(keys) => self.overlay.get(keys).map(|(_, at)| *at),
            CarriedKey::Recall(entry, occurrence) => self
                .recall
                .iter()
                .find(|(held, at, _)| held == entry && at == occurrence)
                .map(|(_, _, at)| *at),
        }
    }

    /// Forget the mark on `key`, landed by the line that marked it first.
    ///
    /// The carried mark's own forgetting, by the setting it sits on: a slot
    /// emptied in place, a leaf taken out of the map, a recall addition
    /// dropped from the list — the same end each meets when this record's
    /// own write lands it.
    fn forget_mark(&mut self, key: &CarriedKey) {
        match key {
            CarriedKey::Model => self.model = None,
            CarriedKey::Workdir => self.workdir = None,
            CarriedKey::Title => self.title = None,
            CarriedKey::NamingSubject => self.naming_subject = None,
            CarriedKey::Mode => self.mode = None,
            CarriedKey::Hash => self.hash = None,
            CarriedKey::Overlay(keys) => {
                self.overlay.remove(keys);
            }
            CarriedKey::Recall(entry, occurrence) => self
                .recall
                .retain(|(held, at, _)| !(held == entry && at == occurrence)),
        }
    }

    /// Empty a slot marked at or before `written`.
    ///
    /// In place, unlike `Option::take_if`, which hands the taken value back
    /// to a caller that would only put it where it was.
    fn forget<T>(slot: &mut Option<(T, u64)>, written: u64) {
        if slot.as_ref().is_some_and(|(_, at)| *at <= written) {
            *slot = None;
        }
    }

    /// A setting marked moved takes the value it was marked with, and
    /// every other setting stands as the file has it, whoever wrote it.
    ///
    /// The overlay key by key: a moved key over the file's, a removal
    /// taking its key out, a refused entry's removal only while the file
    /// still holds the refused value. The recall is the file's list under
    /// the entries added since; each addition lands to its occurrence and
    /// never past it, so a prompt re-sent after another is kept and an
    /// older envelope's replayed addition adds nothing.
    fn over(&self, mut file: Settings) -> Settings {
        if let Some((model, _)) = &self.model {
            file.model.clone_from(model);
        }
        if let Some((workdir, _)) = &self.workdir {
            file.workdir.clone_from(workdir);
        }
        if let Some((title, _)) = &self.title {
            file.title.clone_from(title);
        }
        if let Some((naming_subject, _)) = &self.naming_subject {
            file.naming_subject.clone_from(naming_subject);
        }
        if let Some((mode, _)) = &self.mode {
            file.permission_mode = *mode;
        }
        if let Some((hash, _)) = &self.hash {
            file.defaults_hash = *hash;
        }
        for (keys, (mark, _)) in &self.overlay {
            match mark {
                OverlayMark::Set(value) => {
                    file.overlay.set_segments(keys, value.clone());
                }
                OverlayMark::Remove => {
                    file.overlay.remove_segments(keys);
                }
                OverlayMark::RemoveIf(refused) => {
                    if file.overlay.get_segments(keys) == Some(refused) {
                        file.overlay.remove_segments(keys);
                    }
                }
            }
        }
        for (entry, occurrence, _) in &self.recall {
            Self::add_occurrence(&mut file.recall, entry, *occurrence);
        }
        file
    }

    /// Append `entry` to the recall unless it already holds `occurrence`
    /// of it.
    ///
    /// The nth re-sending of a prompt is the nth entry of it in the file,
    /// while an older envelope's addition, replayed over a file that
    /// already holds its occurrence, adds nothing.
    fn add_occurrence(recall: &mut Vec<String>, entry: &str, occurrence: usize) {
        let held = recall.iter().filter(|held| held.as_str() == entry).count();
        if held < occurrence {
            recall.push(entry.to_string());
        }
    }
}

/// What a marked overlay leaf takes at the write.
///
/// The three ways [`over`](Changes::over) answers a marked leaf against the
/// file's value, so the record never spells a removal as one kind of thing:
/// a `/unset` removes whatever stands, and a resume's cleanup removes only
/// what it refused.
#[derive(Debug, Clone)]
enum OverlayMark {
    /// The leaf is set to this value.
    ///
    /// A `/set`'s or a flag's word, over whatever the file holds.
    Set(toml::Value),

    /// The leaf leaves, whatever the file holds.
    ///
    /// A `/unset`'s removal: the leaf was the session's to drop, and no
    /// value another instance put there since is a reason to keep it.
    Remove,

    /// The leaf leaves only while the file holds this value.
    ///
    /// A refused entry's cleanup, which must not take a valid value
    /// another instance put at the leaf since the resume read the refused
    /// one.
    RemoveIf(toml::Value),
}

/// A mark carried in from another record: the setting it sits on, the line
/// it came from with the revision that line marked it at and the boundary
/// the source was taken through, and the revision this record gave it.
///
/// The provenance a carry keeps ([`Changes::carry_unmarked`]): when the
/// source line's write lands the mark, it goes from here too
/// ([`Changes::settle_acknowledged`]), so a setting is written once by
/// whichever write lands it and never replayed over a value another instance
/// saved meanwhile. The boundary is the source's own
/// ([`copied_through`](Changes::copied_through)): a mark the source made
/// above it on its own counter — a copy's standing override — is landed only
/// by a write that read it, never by an ancestor's at the same number.
#[derive(Debug, Clone)]
struct Carried {
    /// The setting the mark sits on.
    ///
    /// What [`forget_mark`](Changes::forget_mark) reaches when the source
    /// line lands the mark: the slot, the leaf by its keys, or the recall
    /// entry by its text and occurrence.
    key: CarriedKey,

    /// The acknowledgement counter of the line the mark is owed to.
    ///
    /// The arc every copy of the source's line shares for a mark the source
    /// copied through, so the ancestor's landing is read here at the next
    /// snapshot; the source's own counter for a mark it made itself, so
    /// only its writes are.
    line: std::sync::Arc<std::sync::atomic::AtomicU64>,

    /// The revision the source line marked it at.
    ///
    /// The figure the source line's counter is read against: landed at or
    /// past it, the mark has been written and goes from this record.
    at: u64,

    /// The revision this record gave it.
    ///
    /// What the mark must still sit at when the source lands it — a later
    /// word on the same setting has its own revision and is this record's.
    here: u64,

    /// The boundary the source record was taken through as the mark rode on
    /// it: `u64::MAX` on a record that is its own line.
    ///
    /// The line's counter is read against this before `at`, as the source's
    /// own settle reads it: a copy's later marks share the ancestor's
    /// numbering, and an ancestor's write at one of those numbers has landed
    /// nothing of theirs.
    bound: u64,
}

/// The setting a carried mark sits on.
///
/// One of the five single-value slots, an overlay leaf by its keys, or a
/// recall entry by its text and occurrence — what
/// [`mark_revision`](Changes::mark_revision) reads and
/// [`forget_mark`](Changes::forget_mark) reaches for a carried mark.
#[derive(Debug, Clone, PartialEq, Eq)]
enum CarriedKey {
    /// The model the session runs.
    ///
    /// The record's `model` slot, read and forgotten by
    /// [`mark_revision`](Changes::mark_revision) and
    /// [`forget_mark`](Changes::forget_mark) like every slot.
    Model,
    /// The directory the session runs in.
    ///
    /// The record's `workdir` slot.
    Workdir,
    /// The session's name.
    ///
    /// The record's `title` slot.
    Title,
    /// The task-only opening prompt the session's naming call coins from.
    ///
    /// The record's `naming_subject` slot.
    NamingSubject,
    /// The permission mode the session runs under.
    ///
    /// The record's `mode` slot; a standing override's marks are settled by
    /// [`settle_standing`](SessionSaver::settle_standing), never as carried.
    Mode,
    /// The defaults hash the session adopted.
    ///
    /// The record's `hash` slot.
    Hash,
    /// The overlay leaf at these keys.
    ///
    /// Keyed as the record's overlay map is, by the leaf's own keys, so a
    /// quoted key is reached as itself.
    Overlay(Vec<String>),
    /// The recall entry: its text, and which occurrence of it.
    ///
    /// Found among the record's recall additions by the pair, as the
    /// additions are written to their occurrences.
    Recall(String, usize),
}

/// An edit a write refused on the snapshot it read: the coupled pair's key,
/// as the snapshot carried it, with the revision it sat at and its value.
///
/// What [`settle_coupled`](SessionSaver::settle_coupled) hands the write and
/// [`retire_refused`](SessionSaver::retire_refused) acts on once it lands:
/// the revision names the exact mark refused, so a newer edit to the same
/// key is left standing, and the value and spelling say which edit it was.
#[derive(Debug, Clone)]
struct Refused {
    /// The overlay leaf refused.
    ///
    /// As the record's overlay map keys it, by the leaf's own keys: the
    /// read limit or the cap, found again on the live record at the retire.
    key: CarriedKey,

    /// The revision the snapshot carried the mark at.
    ///
    /// What the live mark must still sit at when the write lands: a newer
    /// edit to the same key, accepted while the write was out, sits above
    /// it and stands.
    revision: u64,

    /// The key's dotted spelling, for the report.
    ///
    /// The layer's own spelling of the leaf, as the operator's log and the
    /// dropped list name it.
    spelled: String,

    /// The value refused, as the layer stated it.
    ///
    /// The merged layer's value at the write — the edit's own, or the
    /// companion's the file had moved under it.
    value: String,
}

#[cfg(test)]
thread_local! {
    /// A pin's hook, run once between a publish's snapshot of the record
    /// and its write, where the TUI may still be marking a change.
    ///
    /// Taken when it runs, so one publish consumes one hook; the pin that
    /// sets it is the one proving a later mark survives the publish.
    static PUBLISH_SNAPSHOTTED: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
        const { std::cell::RefCell::new(None) };
}

/// Run and clear the publish's snapshot hook, for a pin.
///
/// Nothing to a run that set no hook: the publish's seam exists only where
/// a pin stands in it.
#[cfg(test)]
fn publish_snapshotted() {
    PUBLISH_SNAPSHOTTED.with_borrow_mut(|hook| {
        if let Some(hook) = hook.take() {
            hook();
        }
    });
}

#[cfg(test)]
thread_local! {
    /// A pin's hook, run once between a write's scrub of the recall and its
    /// staging, with the policy's lock held.
    ///
    /// Taken when it runs, so one write consumes one hook; the pin that sets
    /// it is the one proving a flip asked for meanwhile waits for the landing.
    static WRITE_SCRUBBED: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
        const { std::cell::RefCell::new(None) };
}

/// Run and clear the write's scrub hook, for a pin.
///
/// Nothing to a run that set no hook: the write's seam exists only where a
/// pin stands in it.
#[cfg(test)]
fn write_scrubbed() {
    WRITE_SCRUBBED.with_borrow_mut(|hook| {
        if let Some(hook) = hook.take() {
            hook();
        }
    });
}

#[cfg(test)]
thread_local! {
    /// A pin's hook, run once between a carry's snapshot of the replaced
    /// record and its merge into this one, where a write may land in the
    /// TUI.
    ///
    /// Taken when it runs, so one carry consumes one hook; the pin that
    /// sets it is the one proving a mark a write landed meanwhile does not
    /// come back from the snapshot.
    static CARRY_SNAPSHOTTED: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
        const { std::cell::RefCell::new(None) };
}

/// Run and clear the carry's snapshot hook, for a pin.
///
/// Nothing to a run that set no hook: the carry's seam exists only where a
/// pin stands in it.
#[cfg(test)]
fn carry_snapshotted() {
    CARRY_SNAPSHOTTED.with_borrow_mut(|hook| {
        if let Some(hook) = hook.take() {
            hook();
        }
    });
}

/// A document serialized and staged beside its target, ready to land.
///
/// The half of every write before the rename: the bytes on disk and
/// synced, the target not yet touched, so a write refused under the
/// transcript check drops the staged file and leaves the target as it
/// stood.
struct Staged {
    /// The temporary file holding the document.
    ///
    /// Named beside the target, so the rename that lands it stays on one
    /// filesystem; dropped unlanded, it takes the document with it, and a
    /// write refused under the rename leaves the target as it stood.
    temp: tempfile::NamedTempFile,

    /// The file the document replaces, once [`Staged::land`] renames it.
    ///
    /// The session's own `session.json`, resolved by the saver that staged
    /// the document and carried here so the landing needs nothing else.
    path: PathBuf,
}

impl Staged {
    /// Rename the staged document over its target.
    ///
    /// # Errors
    ///
    /// Fails when the rename cannot land — typed through a [`SessionError`].
    fn land(self) -> Result<(), SessionError> {
        drop(
            self.temp
                .persist(&self.path)
                .map_err(|err| SessionError::Io(err.error))?,
        );
        Ok(())
    }
}

/// What the status bar's running total shows.
///
/// The TUI persists and restores it, so a resumed session continues the
/// count instead of restarting it at zero. A headless single-run has no
/// live counter to carry, so it saves the spend halves as zeros — the
/// context figure is the exception, read off the run that just finished.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) struct SessionTokens {
    /// Input tokens since the session began.
    ///
    /// Summed across every turn the API reported — a monotonically
    /// growing spend figure, restamped per save and re-seeded on
    /// resume so the count continues rather than restarts.
    pub(crate) cumulative_input: u64,

    /// Output tokens since the session began.
    ///
    /// The output half of the same accounting; added to
    /// [`cumulative_input`](Self::cumulative_input) it is exactly the
    /// figure the status bar's total shows.
    pub(crate) cumulative_output: u64,

    /// The input tokens of the most recent turn.
    ///
    /// What the API was billed for reading last — the system
    /// prompt, the replayed history, the tool results — and so the
    /// approximate size of the context a resume re-loads. Zero on
    /// files saved before it was tracked.
    #[serde(default)]
    pub(crate) last_input_tokens: u64,

    /// The engine's context-size estimate at the moment of the save.
    ///
    /// The same figure the loop's `context_tokens` accessor reports —
    /// what the status bar's usage bar shows across a resume, before
    /// the first turn re-reports it. Absent on files saved before the
    /// field existed; those read as zero and the first turn refills
    /// the bar.
    #[serde(default)]
    pub(crate) context_tokens: u64,
}

/// The entries the composer appended to `from` to reach `to`, in order.
///
/// The composer's list is append-only with the oldest entry leaving first
/// at the cap, so `to` is `from` past its evictions followed by what was
/// appended: the shortest eviction prefix after which `from` begins `to`
/// names the fewest entries appended, and everything after that prefix is
/// new. A list that is a prefix of the next one has appended nothing to
/// nothing evicted, and a list the composer reset appends nothing.
#[must_use]
/// A display row's identity: which kind of row, and when it came to be.
///
/// Everything else about a row can change in place after it was published —
/// an assistant row's `duration_ms` at run end, a compaction's summary, a
/// retry notice's text — so none of it is consulted here. The timestamp is
/// fixed at the row's creation and no two rows of one transcript share one.
fn row_identity(
    row: &TuiMessage,
) -> (
    std::mem::Discriminant<TuiMessage>,
    chrono::DateTime<chrono::Utc>,
) {
    let timestamp = match row {
        TuiMessage::User { timestamp, .. }
        | TuiMessage::Assistant { timestamp, .. }
        | TuiMessage::System { timestamp, .. }
        | TuiMessage::Error { timestamp, .. }
        | TuiMessage::Compacted { timestamp, .. } => *timestamp,
    };
    (std::mem::discriminant(row), timestamp)
}

/// Whether `later`'s rows carry `earlier`'s as they stand: every row of
/// `earlier` matched, by identity and in place, in `later`.
///
/// The one rule the retry of a failed publish is judged by: a transcript the
/// saver itself published earlier, with rows updated in place since, still
/// extends, while another saver's history — which holds a row of its own
/// where this one holds none — does not. Row counts alone cannot tell the
/// two apart, and whole-row equality cannot let this saver's own updates
/// through.
pub(crate) fn rows_extend(earlier: &[TuiMessage], later: &[TuiMessage]) -> bool {
    later.len() >= earlier.len()
        && earlier
            .iter()
            .zip(later)
            .all(|(before, now)| row_identity(before) == row_identity(now))
}

fn appended_since(from: &[String], to: &[String]) -> Vec<String> {
    let begins = |dropped: usize| {
        from.len().saturating_sub(dropped) <= to.len()
            && from
                .iter()
                .skip(dropped)
                .zip(to)
                .all(|(kept, new)| kept == new)
    };
    let kept = (0..=from.len()).find(|dropped| begins(*dropped));
    let kept = kept.unwrap_or(from.len());
    to.iter()
        .skip(from.len().saturating_sub(kept))
        .cloned()
        .collect()
}

impl SessionSaver {
    /// Construct a saver that records the given model in the envelope.
    ///
    /// The constructor hosts use — they know the model from the
    /// config they just built the runner with, and listing and resume
    /// read it back.
    #[must_use]
    pub fn with_model(session_id: Uuid, model: String) -> Self {
        Self {
            session_id,
            model,
            workdir: None,
            title: None,
            naming_subject: None,
            permission_mode: None,
            overlay: dch_config::SessionOverlay::new(),
            history: Vec::new(),
            submitted: std::collections::HashMap::new(),
            coupling: Arc::default(),
            redaction: Arc::default(),
            dropped: Arc::default(),
            defaults_hash: None,
            base_dir: sessions_dir(),
            changes: Arc::new(Mutex::new(Changes::default())),
        }
    }

    /// Construct a saver rooted at `base_dir` instead of the default.
    ///
    /// The injection point every test path shares — the session
    /// suite and the headless test seam both point it at a throwaway
    /// directory so no test ever touches the real `~/.dch/sessions`.
    pub(crate) fn with_base_dir(session_id: Uuid, model: String, base_dir: PathBuf) -> Self {
        Self {
            session_id,
            model,
            workdir: None,
            title: None,
            naming_subject: None,
            permission_mode: None,
            overlay: dch_config::SessionOverlay::new(),
            history: Vec::new(),
            submitted: std::collections::HashMap::new(),
            coupling: Arc::default(),
            redaction: Arc::default(),
            dropped: Arc::default(),
            defaults_hash: None,
            base_dir,
            changes: Arc::new(Mutex::new(Changes::default())),
        }
    }

    /// Record the working directory the session runs in.
    ///
    /// The host calls this once at startup with the directory the
    /// session's tools dispatch through, so the envelope — and every
    /// listing row downstream — can tell where the conversation
    /// happened.
    pub fn with_workdir(mut self, workdir: &Path) -> Self {
        let moved = Some(workdir.display().to_string());
        self.workdir.clone_from(&moved);
        self.changed(|changes| changes.workdir = Some((moved, changes.mark())));
        self
    }

    /// Record one setting as moved.
    ///
    /// Into the record the saver shares with its copies, under its lock;
    /// the `with_…` builders call it as the TUI moves a setting, and the
    /// next settings save reads the record and clears it.
    fn changed(&self, mark: impl FnOnce(&mut Changes)) {
        let mut changes = self
            .changes
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        mark(&mut changes);
    }

    /// A sibling saver for a chosen identity: the given id and model,
    /// same root.
    ///
    /// A `/clear` starts a fresh conversation under a brand-new id while
    /// the ended session's file stands untouched, and a live resume
    /// moves the save target onto the resumed session's own id so later
    /// saves write its file. Both keep the root directory (so a test
    /// pointed at a throwaway directory stays there) and record the
    /// model the loop actually runs — the caller's current one, not
    /// the ended saver's — so the fresh file's provenance names the
    /// loop that writes it. The title is a fact about the
    /// conversation, not the identity: it rides to a same-id relabel
    /// and a resume's moved target, while a `/clear`'s fresh
    /// conversation starts untitled — that caller drops it explicitly
    /// with [`with_title`](Self::with_title). The record of what the saver
    /// changed of its settings ([`Changes`]) is shared with a copy under
    /// the same id — a relabel — so a save landing through either
    /// acknowledges for both, and a model that differs from the saver's
    /// joins the record as a setting moved. A different id gets a record of
    /// its own: a `/clear`'s fresh saver records its resets there, and the
    /// ended session's pending save applies only its own changes. The
    /// submission counts ([`submitted`](Self::submitted)) go the same way:
    /// a same-id copy keeps them, and a new identity starts both the
    /// history and the counts afresh — the first `A` a `/clear`'d session
    /// sends is its first, not the next of the session before it, and a
    /// resumed session's own list seeds its counts whole, whatever the
    /// session before it recalled. The caller hands the new identity its
    /// history next, as every path does.
    #[must_use]
    pub fn with_identity(&self, session_id: Uuid, model: String) -> Self {
        let changes = if session_id == self.session_id {
            if model != self.model {
                self.changed(|changes| changes.model = Some((model.clone(), changes.mark())));
            }
            Arc::clone(&self.changes)
        } else {
            Arc::new(Mutex::new(Changes::default()))
        };
        let same = session_id == self.session_id;
        let (history, submitted) = if same {
            (self.history.clone(), self.submitted.clone())
        } else {
            (Vec::new(), std::collections::HashMap::new())
        };
        Self {
            changes,
            session_id,
            model,
            workdir: self.workdir.clone(),
            title: self.title.clone(),
            naming_subject: self.naming_subject.clone(),
            permission_mode: self.permission_mode,
            overlay: self.overlay.clone(),
            history,
            submitted,
            coupling: Arc::clone(&self.coupling),
            redaction: Arc::clone(&self.redaction),
            dropped: Arc::clone(&self.dropped),
            defaults_hash: self.defaults_hash,
            base_dir: self.base_dir.clone(),
        }
    }

    /// Record the configuration values this session set for itself.
    ///
    /// The session's own layer — every `/set` and `/preset` the user made,
    /// as the sparse document a resume resolves from. A `/clear`'s fresh
    /// identity drops it, the way it drops the mode override.
    #[must_use]
    pub fn with_overlay(mut self, overlay: dch_config::SessionOverlay) -> Self {
        self.changed(|changes| changes.overlay_moved(&self.overlay, &overlay));
        self.overlay = overlay;
        self
    }

    /// Record the prompts this session sent, oldest first.
    ///
    /// The composer's recall across a restart: one session's own list,
    /// capped like the editor's, written beside the transcript so a
    /// resume seeds the editor with it. The entries the composer appended
    /// since the list the saver last held are recorded as additions
    /// ([`Changes`]), each under its submission number
    /// ([`submitted`](Self::submitted)), and a save lands them after the
    /// file's own list rather than its copy over it. The first list a
    /// saver is given seeds the count: the resumed document's, every entry
    /// of it a submission the file already holds.
    #[must_use]
    pub fn with_history(mut self, history: Vec<String>) -> Self {
        let mut additions = Vec::new();
        for entry in appended_since(&self.history, &history) {
            let count = self.submitted.entry(entry.clone()).or_default();
            *count = count.saturating_add(1);
            additions.push((entry, *count));
        }
        self.changed(|changes| changes.recall_added(&additions));
        self.history = history;
        self
    }

    /// The prompts this session sent, oldest first.
    ///
    /// The target's own list, read by a publish that cannot use the
    /// panel's cell — one another session claims, between a resume's
    /// move of the save target and the panel's re-seed — so the file
    /// never carries a list the target did not record. The same list
    /// [`with_history`](Self::with_history) sets and the envelope writes
    /// beside the transcript.
    #[must_use]
    pub(crate) fn history(&self) -> &[String] {
        &self.history
    }

    /// Record the defaults file's hash at the last load.
    ///
    /// Eight bytes, no values: a resume that finds a different hash says
    /// so, instead of a session silently behaving differently after the
    /// defaults moved under it.
    #[must_use]
    pub fn with_defaults_hash(mut self, defaults_hash: Option<u64>) -> Self {
        self.defaults_hash = defaults_hash;
        self.changed(|changes| changes.hash = Some((defaults_hash, changes.mark())));
        self
    }

    /// Judge this saver's writes against the configuration's pair of
    /// coupled runner limits.
    ///
    /// Set at the launch that builds the saver, from the configuration the
    /// run resolves under, and moved in place by a defaults adoption
    /// ([`set_coupling`](Self::set_coupling)); the cell is the line's, so
    /// every copy — a `/clear`'s fresh identity and a live resume's among
    /// them — shares it and reads the pair as it stands at its write.
    #[must_use]
    pub(crate) fn with_coupling(self, coupling: dch_config::fields::RunnerCoupling) -> Self {
        self.set_coupling(coupling);
        self
    }

    /// Move the line's coupled pair as the adopted defaults state it, in place.
    ///
    /// The builder's write without the rebuild: the cell is the line's, as
    /// the redaction's is, so the handle moves the pair through the live
    /// saver and every copy already made — a transcript the writer has
    /// taken, one waiting, one owed a retry — reads the new pair at its
    /// write, and no saver is swapped. A save taken under the launch pair
    /// can then never drop an edit the driver accepted under a newer one,
    /// nor retire its revision.
    pub(crate) fn set_coupling(&self, coupling: dch_config::fields::RunnerCoupling) {
        *self
            .coupling
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(coupling);
    }

    /// The pair this saver's writes judge the coupled limits against.
    ///
    /// A read-only view for the pins: `None` for a saver no launch or
    /// refresh has given a pair, which judges nothing.
    pub(crate) fn coupling(&self) -> Option<dch_config::fields::RunnerCoupling> {
        *self
            .coupling
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Move the line's recall scrubbing to `security.redact_secrets` as `on`
    /// states it.
    ///
    /// Set at the launch from the configuration's setting — the operator's,
    /// which no session layer carries — and moved by a defaults edit that
    /// adopts a new one, through the handle's `refresh_recall_redaction`.
    /// The policy is the line's ([`redaction`](Self::redaction)): written
    /// once here, it is every copy's from that moment, the ones made before
    /// it included, and the redactor is built here, its patterns compiled.
    #[must_use]
    pub(crate) fn with_redaction(self, on: bool) -> Self {
        self.set_redaction(on);
        self
    }

    /// Move the line's recall scrubbing to `security.redact_secrets` as `on`
    /// states it, in place.
    ///
    /// The builder's write without the rebuild: the cell is the line's, so
    /// the handle moves the policy through the live saver and every copy
    /// already made — a transcript the writer has taken, one owed a retry —
    /// reads the new one at its write.
    pub(crate) fn set_redaction(&self, on: bool) {
        *self
            .redaction
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = on.then(|| {
            Arc::new(dch_telemetry::redact::Redactor::new(
                dch_telemetry::Redaction::Common,
                usize::MAX,
            ))
        });
    }

    /// Whether the line's writes scrub the recall.
    ///
    /// Read by the handle as a defaults edit moves the setting: a line
    /// already under it is left alone.
    pub(crate) fn recalls_redacted(&self) -> bool {
        self.redaction
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_some()
    }

    /// Scrub a document's recall under the line's policy as it stands now,
    /// and land it with the policy's lock held until it has.
    ///
    /// The one scrub, at the write: the merged recall — the file's own
    /// entries and the additions alike — is scrubbed as the document is
    /// about to be staged, so a prompt saved before the setting was enabled
    /// is scrubbed by the next write under it, and a list is left exactly as
    /// it was with the setting off. The lock is held across `land`: a flip
    /// asked for meanwhile waits for the write, so no document lands after a
    /// flip under the policy the flip replaced, and one that lands before it
    /// is the old policy's by right — the write and the flip are ordered,
    /// where a policy read and released before the staging left a window a
    /// commit could land inside. Every copy of the line shares the policy,
    /// so the order holds for a write through any of them.
    ///
    /// # Errors
    ///
    /// Whatever `land` answers: a document that cannot be staged or landed,
    /// or one that moved under the settings save, typed through a
    /// [`SessionError`].
    fn write_under_policy<T>(
        &self,
        stored: &mut StoredSession,
        land: impl FnOnce(&StoredSession) -> Result<T, SessionError>,
    ) -> Result<T, SessionError> {
        let policy = self
            .redaction
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(redactor) = policy.as_ref() {
            for entry in &mut stored.history {
                *entry = redactor.scrub_text(entry);
            }
        }
        #[cfg(test)]
        write_scrubbed();
        land(stored)
    }

    /// The edits this saver's line has dropped at a write, each with why.
    ///
    /// A read-only view for the pins: the operator's log carries each drop
    /// as it happens, and this is the same list — the key, the revision the
    /// write refused, and why — newest last, shared across the copies so a
    /// publish's temporary reports where the live saver reads.
    #[cfg(test)]
    pub(crate) fn dropped_edits(&self) -> Vec<(String, u64, String)> {
        self.dropped
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// The saver whose settings stand as the file's own.
    ///
    /// Called around the chain that builds a saver from a document — a
    /// launch's, or a resume's rebinding: before it, so the chain's marks
    /// land in a record of this saver's own and never in the one the copies
    /// of the previous saver share, and after it, because the document's
    /// facts are what the file already holds, not changes to it. The next
    /// settings save then puts only what moves from there on over the
    /// file's settings.
    #[must_use]
    pub fn settled(mut self) -> Self {
        self.changes = Arc::new(Mutex::new(Changes::default()));
        self
    }

    /// Mark a launch flag's permission mode as this launch's own change.
    ///
    /// A `--permission-mode` flag is the process's standing override: the
    /// loop runs that mode over whatever the resumed document carried, and
    /// the file must come to say so. The mode and the overlay entry it
    /// resolves to are marked, and nothing else — the document's other
    /// settings stand as the file has them — so the first save writes the
    /// two and the next resume without a flag finds them on disk.
    #[must_use]
    pub(crate) fn with_standing_override(
        mut self,
        mode: dch_config::PermissionMode,
        overlay: &dch_config::SessionOverlay,
    ) -> Self {
        let entry = overlay
            .get("runner.permission_mode")
            .cloned()
            .unwrap_or_else(|| toml::Value::String(mode.as_str().to_string()));
        self.permission_mode = Some(mode);
        self.changed(|changes| {
            let at = changes.mark();
            changes.mode = Some((Some(mode), at));
            changes.overlay.insert(
                vec!["runner".to_string(), "permission_mode".to_string()],
                (OverlayMark::Set(entry), at),
            );
        });
        self
    }

    /// The settings a save from this saver would land now: the file's under
    /// the recorded changes, or the saver's own block where no file stands.
    ///
    /// The resume's read of a queued settings entry: its saver's local block
    /// may be older than the file — another instance may have saved a
    /// tighter mode since — so the resume takes what the entry's save would
    /// write, the file's settings with the entry's marks over them, and
    /// resolves the runner's policy from that. A file that cannot be read or
    /// locked answers the saver's own block, as a resume without a queue
    /// would have read the file's.
    #[must_use]
    pub(crate) fn settings_over_the_file(&self) -> Settings {
        let Ok(_lock) = self.writer_lock() else {
            return self.settings();
        };
        let path = self.session_path();
        match load_envelope(&path, self.session_id, &self.base_dir) {
            Ok(file) => self.settings_over(&file),
            Err(_) => self.settings(),
        }
    }

    /// The settings a save from this saver would land over `read`: the
    /// record's marks over the envelope as given, nothing read.
    ///
    /// The live resume's reconciliation of a queued saver's pending marks
    /// onto the envelope the resume decided from
    /// ([`load_for_resume_in_with_floor`](crate::resume::load_for_resume_in_with_floor)):
    /// one read serves the rows, the machine floor and the settings alike,
    /// where a second read of the file for the settings could carry another
    /// writer's newer mode away for an earlier reconciliation of it.
    #[must_use]
    pub(crate) fn settings_over(&self, read: &StoredSession) -> Settings {
        self.record().over(Settings::of(read))
    }

    /// A copy of this saver carrying `queued`'s pending changes as its own.
    ///
    /// An adoption's rebinding of a queued settings save: the entry's saver
    /// is replaced by the resumed saver, built from the file as it stood,
    /// and the change the queued save was carrying — a key the user set
    /// before the resume, not yet on disk — would be gone with it. The
    /// record is carried whole, and the saver's own fields take its values,
    /// so the rebound save lands them whether it reconciles or writes its
    /// whole block; `queued`'s record is left as it stands, for its own
    /// save to acknowledge, and this saver's live record is not touched. The
    /// copy keeps the line's acknowledgement
    /// ([`Changes::acknowledged`]): should the queued write it rode land
    /// first, the copy's save drops the marks that write already wrote, and
    /// should it fail, the copy keeps them.
    #[must_use]
    pub(crate) fn with_pending_of(&self, queued: &Self) -> Self {
        let mut pending = queued.record();
        let mut copy = Self {
            changes: Arc::new(Mutex::new(self.record())),
            session_id: self.session_id,
            model: self.model.clone(),
            workdir: self.workdir.clone(),
            title: self.title.clone(),
            naming_subject: self.naming_subject.clone(),
            permission_mode: self.permission_mode,
            overlay: self.overlay.clone(),
            history: self.history.clone(),
            submitted: self.submitted.clone(),
            coupling: Arc::clone(&self.coupling),
            redaction: Arc::clone(&self.redaction),
            dropped: Arc::clone(&self.dropped),
            defaults_hash: self.defaults_hash,
            base_dir: self.base_dir.clone(),
        };
        if let Some((model, _)) = &pending.model {
            copy.model.clone_from(model);
        }
        if let Some((workdir, _)) = &pending.workdir {
            copy.workdir.clone_from(workdir);
        }
        if let Some((title, _)) = &pending.title {
            copy.title.clone_from(title);
        }
        if let Some((naming_subject, _)) = &pending.naming_subject {
            copy.naming_subject.clone_from(naming_subject);
        }
        if let Some((mode, _)) = &pending.mode {
            copy.permission_mode = *mode;
        }
        if let Some((hash, _)) = &pending.hash {
            copy.defaults_hash = *hash;
        }
        for (keys, (mark, _)) in &pending.overlay {
            match mark {
                OverlayMark::Set(set) => {
                    copy.overlay.set_segments(keys, set.clone());
                }
                OverlayMark::Remove => {
                    copy.overlay.remove_segments(keys);
                }
                OverlayMark::RemoveIf(refused) => {
                    if copy.overlay.get_segments(keys) == Some(refused) {
                        copy.overlay.remove_segments(keys);
                    }
                }
            }
        }
        for (entry, occurrence, _) in &pending.recall {
            Changes::add_occurrence(&mut copy.history, entry, *occurrence);
        }
        pending.note_above_boundary();
        pending.copied_through = pending.copied_through.min(pending.revision);
        pending.own = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));
        *copy
            .changes
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = pending;
        copy
    }

    /// Carry into this saver's record every pending change `replaced`'s
    /// record holds that this one does not.
    ///
    /// The other direction of [`with_pending_of`](Self::with_pending_of): a
    /// commit's envelope replaces a queued entry whose saver is a copy on a
    /// line of its own, and a key the copy was carrying — set before, never
    /// yet on disk — would leave the queue with it. Every mark the copy
    /// holds for a slot, an overlay key or a recall entry this record
    /// leaves unmarked is added here at this record's own revisions, on
    /// this record's line; where both mark the same one, this record's
    /// stands. The copy's record is left as it stands, and nothing of its
    /// numbering is read here beyond the marks themselves: what its line
    /// has already landed it no longer holds
    /// ([`record`](Self::record)). A saver that shares this record carries
    /// nothing: the record holds every mark it had, less what a write has
    /// acknowledged since, and a mark a write landed between the snapshot
    /// and the merge must not come back from the snapshot.
    pub(crate) fn carry_pending_of(&self, replaced: &Self) {
        if Arc::ptr_eq(&self.changes, &replaced.changes) {
            return;
        }
        let from = replaced.record();
        #[cfg(test)]
        carry_snapshotted();
        self.changed(|changes| changes.carry_unmarked(&from));
    }

    /// Record a launch flag's model as the layer's own, over whatever name
    /// the layer carried.
    ///
    /// A `--model` flag names the run's model, and the envelope says so. The
    /// layer's `api.model` entry — the name a `/model` or an earlier resume
    /// left — would otherwise still name another model, and the next resume
    /// would resolve that one over the envelope's. The entry is marked to
    /// the flag's name, so the layer, the envelope and the next resume
    /// agree; nothing else of the layer moves.
    #[must_use]
    pub(crate) fn with_named_model(self, model: &str) -> Self {
        let mut named = self.overlay.clone();
        named.set("api.model", toml::Value::String(model.to_string()));
        self.with_overlay(named)
    }

    /// Mark the saved layer's refused `entries` out — each as the keys it
    /// was judged by with the value the document stated at it — while the
    /// file still holds that value: an adoption's cleanup, leaf by leaf.
    ///
    /// A resume that refused or dropped entries of the document's layer
    /// adopts the rest, and the file still carries every entry as it was
    /// saved. Each is marked removed on its value, and
    /// [`over`](Changes::over) takes the leaf out by those keys only while
    /// the file holds what was refused, leaving every other entry of the
    /// file's overlay, and its recall, as the file has them: a preset
    /// another instance selected, a prompt it saved, a valid value it put at
    /// a refused leaf, or a nested leaf a refused quoted key spells the
    /// name of, between the resume's read and this saver's write survives
    /// the cleanup. The saver's own overlay already lacks the entries;
    /// nothing else is marked.
    #[must_use]
    pub(crate) fn with_overlay_entries_removed(
        self,
        entries: &[(Vec<String>, toml::Value)],
    ) -> Self {
        self.changed(|changes| {
            for (keys, value) in entries {
                let at = changes.mark();
                changes
                    .overlay
                    .insert(keys.clone(), (OverlayMark::RemoveIf(value.clone()), at));
            }
        });
        self
    }

    /// The configuration values this session set for itself, as the
    /// envelope records them.
    ///
    /// A read-only view for the pins: the transcript's `set_overlay`
    /// writes through [`with_overlay`](Self::with_overlay), and the pin
    /// reads through here.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn overlay(&self) -> &dch_config::SessionOverlay {
        &self.overlay
    }

    /// The mode this saver runs under, as the envelope records it.
    ///
    /// A read-only view for the pins: the writer's settle of a rebound
    /// entry acknowledges the live record's standing marks and leaves the
    /// mode the saver runs under standing.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn permission_mode(&self) -> Option<dch_config::PermissionMode> {
        self.permission_mode
    }

    /// Record the session's name in the envelope.
    ///
    /// The host calls this when the naming call answers — usually
    /// between the first turn's start and its save, so the first save
    /// already carries the name, and at worst the next one does.
    /// Passing `None` drops the title, which a `/clear`'s fresh
    /// identity does on purpose.
    #[must_use]
    pub fn with_title(mut self, title: Option<String>) -> Self {
        self.title.clone_from(&title);
        self.changed(|changes| changes.title = Some((title, changes.mark())));
        self
    }

    /// Record the task-only subject the session's naming call coins from.
    ///
    /// The host calls this when the session's naming arms — before the
    /// naming call answers, so a call that fails still leaves the subject
    /// on disk for the retry a resumed session makes. The subject is the
    /// opening prompt with any `--skill` preload cut away; a session
    /// whose file already carries one keeps it, and a `/clear`'s fresh
    /// identity passes `None` to drop the ended conversation's.
    #[must_use]
    pub fn with_naming_subject(mut self, naming_subject: Option<String>) -> Self {
        self.naming_subject.clone_from(&naming_subject);
        self.changed(|changes| {
            changes.naming_subject = Some((naming_subject, changes.mark()));
        });
        self
    }

    /// Record the permission mode this session runs under.
    ///
    /// The session-level override: set at launch from
    /// `--permission-mode` or the resumed file's own record, and
    /// updated when a `/mode` move lands. `None` — a session with no
    /// override of its own, the configuration's global default
    /// governing — is what a fresh start without the flag carries and
    /// what a `/clear`'s fresh identity drops back to.
    #[must_use]
    pub fn with_permission_mode(
        mut self,
        permission_mode: Option<dch_config::PermissionMode>,
    ) -> Self {
        self.permission_mode = permission_mode;
        self.changed(|changes| changes.mode = Some((permission_mode, changes.mark())));
        self
    }

    /// The session's recorded name, if the naming call has answered.
    ///
    /// `None` until the first prompt's title lands, on a failed
    /// naming call, and on sessions saved before titles existed. The
    /// claim path reads this to know whether a name is still owed.
    #[must_use]
    pub fn title(&self) -> Option<&str> {
        self.title.as_deref()
    }

    /// The task-only subject the session's naming call coins from, when
    /// one was recorded.
    ///
    /// `None` until the session's naming arms and on sessions saved before
    /// the field existed: the naming paths fall back to the conversation's
    /// own reading there. A recorded subject outlives the run that coined
    /// it, so a resumed untitled session names from the ask its opening
    /// turn carried, never the skill body a `--skill` flag wrapped round
    /// it.
    #[must_use]
    pub fn naming_subject(&self) -> Option<&str> {
        self.naming_subject.as_deref()
    }

    /// The directory the session runs in, as the envelope records it.
    ///
    /// A read-only view for the retarget: the saver a live resume builds
    /// marks the run's working directory afresh, and this is the one the run
    /// has been using — `None` for a saver that never recorded one.
    pub(crate) fn workdir(&self) -> Option<&str> {
        self.workdir.as_deref()
    }

    /// The model the session runs, as the envelope records it.
    ///
    /// A queued snapshot's pinned saver reports its own model, so an
    /// adoption that trusts the snapshot's content reads the model
    /// that content was published under.
    #[must_use]
    pub fn model(&self) -> &str {
        &self.model
    }

    /// The session identity this saver writes under.
    ///
    /// The uuid that names the directory both files land in — the same
    /// id the status bar renders and a later `--resume` adopts.
    #[must_use]
    pub fn session_id(&self) -> Uuid {
        self.session_id
    }

    /// Whether the session's file stands on disk.
    ///
    /// The difference between a session and an identity that was only
    /// assigned: a fresh launch holds an id before any prompt opens its
    /// session, and until the first save lands no file answers for it.
    #[must_use]
    pub fn exists(&self) -> bool {
        self.session_path().is_file()
    }

    /// The file this saver writes: `<base>/<uuid>/session.json`.
    ///
    /// The layout is the addressing contract — a session is its
    /// directory, and everything that loads, lists, or resumes one
    /// builds this same path from the identity.
    fn session_path(&self) -> PathBuf {
        self.base_dir
            .join(self.session_id.to_string())
            .join("session.json")
    }

    /// The machine-history sibling: `<base>/<uuid>/machine.json`.
    ///
    /// Sits beside [`session.json`](Self::session_path) in the same
    /// directory so the pair travels with a copied session directory;
    /// the display file never references it, so its absence degrades
    /// resume to the derive walk rather than breaking the load.
    fn machine_path(&self) -> PathBuf {
        self.base_dir
            .join(self.session_id.to_string())
            .join("machine.json")
    }

    /// The remembered-permissions sibling:
    /// `<base>/<uuid>/permissions.json`.
    ///
    /// Sits beside the display and machine files so the choices
    /// travel with a copied session directory; its absence is a
    /// fresh session's honest state — nothing remembered yet.
    fn permissions_path(&self) -> PathBuf {
        self.base_dir
            .join(self.session_id.to_string())
            .join("permissions.json")
    }

    /// Serialize the engine's working set into the machine-history
    /// file, atomically, under the publication `pairing` names.
    ///
    /// The snapshot is the loop's committed history — exactly what the
    /// model would have carried had the process never exited — and
    /// `saved_at` is the moment the caller read it from the runner, not the
    /// moment of this write, so a resume comparing it against the
    /// display file's stamp judges the pair by when each half was
    /// true, never by how long the write queue was backed up. The id comes
    /// from the pairing: the publication the transcript it was taken with
    /// landed under, the display file's own for a snapshot published on its
    /// own, or — for a snapshot whose transcript failed — the display
    /// file's own only while that file is still the one the failed write
    /// read. The whole write runs under the writer lock, the display's own,
    /// and a machine snapshot that already stands under a newer id is left
    /// standing: admission and replacement are one step against every other
    /// writer, so a slower writer with an older snapshot never lands over a
    /// newer one.
    ///
    /// # Errors
    ///
    /// [`SessionError::Superseded`] when `machine.json` holds a snapshot
    /// written for a newer display, or the display file moved past the one a
    /// failed transcript's snapshot was read against; otherwise the
    /// conditions of [`SessionSaver::save_at_typed`], against the sibling
    /// path.
    pub fn save_machine(
        &self,
        machine: &[loopctl::message::Message],
        saved_at: chrono::DateTime<chrono::Utc>,
        compactions: u32,
        pairing: MachinePairing,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let _lock = self.writer_lock()?;
        let publication = match pairing {
            MachinePairing::Under(publication) => publication,
            MachinePairing::Display => self.display_publication()?,
            MachinePairing::AfterFailure(read) => {
                let standing = self.display_publication()?;
                if standing != read {
                    return Err(SessionError::Superseded(self.session_id).into());
                }
                standing
            }
        };
        if self.machine_publication() > publication {
            return Err(SessionError::Superseded(self.session_id).into());
        }
        let path = self.machine_path();
        let dir = path.parent().unwrap_or(Path::new("."));
        std::fs::create_dir_all(dir)?;
        let stored = StoredMachine {
            format: MACHINE_FORMAT.to_string(),
            saved_at,
            messages: machine.to_vec(),
            compactions,
            publication,
        };
        let json = serde_json::to_string(&stored)?;
        let mut temp = tempfile::NamedTempFile::new_in(dir)?;
        std::io::Write::write_all(&mut temp, json.as_bytes())?;
        std::fs::File::sync_all(temp.as_file())?;
        drop(
            temp.persist(&path)
                .map_err(|err| SessionError::Io(err.error))?,
        );
        Ok(())
    }

    /// The display file's publication as it stands, `0` when none stands.
    ///
    /// Read under the writer lock the caller holds, by the write that pairs a
    /// machine snapshot published on its own with the display beside it.
    ///
    /// # Errors
    ///
    /// A display file that cannot be read — typed through a [`SessionError`].
    fn display_publication(&self) -> Result<u64, SessionError> {
        match load_envelope(&self.session_path(), self.session_id, &self.base_dir) {
            Ok(file) => Ok(file.publication),
            Err(SessionError::NotFound(_) | SessionError::Corrupt(_)) => Ok(0),
            Err(err) => Err(err),
        }
    }

    /// The machine file's publication as it stands, `0` when none stands.
    ///
    /// What a machine write compares its own id against, under the writer
    /// lock: a snapshot already standing for a newer display is newer than
    /// this one whatever the clocks say. A file that cannot be read counts
    /// as none: the write replaces it, as the display write replaces a file
    /// it cannot parse.
    fn machine_publication(&self) -> u64 {
        read_stored_file::<StoredMachine>(&self.machine_path())
            .map_or(0, |stored| stored.publication)
    }

    /// Persist the remembered permission prompts, atomically.
    ///
    /// The "allow always" choices ride their own sibling beside the
    /// display and machine files — rewritten on every remember, since
    /// the list is tiny and the atomic discipline costs nothing at
    /// this size. The damage verdict rides beside the pair, so a
    /// save from a session whose restore failed closed writes a file
    /// that still says so — the next launch re-arms the restriction
    /// instead of reading the replaced lists as a recovery.
    ///
    /// # Errors
    ///
    /// Same conditions as [`SessionSaver::save_at_typed`], against the
    /// sibling path.
    pub fn save_permissions(
        &self,
        allow: &[dch_tui::PermissionRule],
        deny: &[dch_tui::PermissionRule],
        damaged: bool,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let path = self.permissions_path();
        let dir = path.parent().unwrap_or(Path::new("."));
        std::fs::create_dir_all(dir)?;
        let stored = StoredPermissions {
            format: PERMISSIONS_FORMAT.to_string(),
            allow: allow.to_vec(),
            deny: deny.to_vec(),
            damaged,
        };
        let json = serde_json::to_string(&stored)?;
        let mut temp = tempfile::NamedTempFile::new_in(dir)?;
        std::io::Write::write_all(&mut temp, json.as_bytes())?;
        std::fs::File::sync_all(temp.as_file())?;
        drop(
            temp.persist(&path)
                .map_err(|err| SessionError::Io(err.error))?,
        );
        Ok(())
    }

    /// The remembered permission prompts this session last saved.
    ///
    /// An absent sibling is a fresh session —
    /// [`PermissionsRestore::Fresh`], nothing remembered, not an
    /// error. A sibling that parses under a known format tag restores
    /// its lists ([`PermissionsRestore::Restored`]), the older
    /// spellings loading as aliases; a sibling carrying the standing
    /// damage marker restores its lists with the marker beside them,
    /// because the lists it holds are the re-answers made *after* the
    /// damage — real choices, never a recovery. A sibling that exists
    /// but cannot be trusted — unreadable, unparseable, or tagged
    /// with a format this build does not know — fails the restore
    /// closed ([`PermissionsRestore::Damaged`]): empty lists are not
    /// the verdict, because empty lists under `auto` would run the
    /// work a damaged file's denies had banned; the caller blocks
    /// side-effecting calls until the session re-answers.
    #[must_use]
    pub fn load_permissions(&self) -> PermissionsRestore {
        let stored = match read_stored_file::<StoredPermissions>(&self.permissions_path()) {
            Ok(stored) => stored,
            Err(StoredFileFault::Absent) => return PermissionsRestore::Fresh,
            Err(StoredFileFault::Unreadable(err)) => {
                tracing::warn!(
                    error = %err,
                    "remembered permissions unreadable; failing the restore closed"
                );
                return PermissionsRestore::Damaged;
            }
            Err(StoredFileFault::Unparseable(err)) => {
                tracing::warn!(
                    error = %err,
                    "remembered permissions unparseable; failing the restore closed"
                );
                return PermissionsRestore::Damaged;
            }
        };
        if stored.format == PERMISSIONS_FORMAT || stored.format == PERMISSIONS_FORMAT_V3 {
            if stored.deny.iter().any(|rule| match rule {
                dch_tui::PermissionRule::PathGlob { pattern } => {
                    dch_permissions::rule::PathGlob::new(pattern.clone()).is_err()
                }
                _ => false,
            }) {
                tracing::warn!(
                    "a remembered deny glob no longer compiles; failing the restore closed"
                );
                return PermissionsRestore::Damaged;
            }
            return PermissionsRestore::Restored {
                allow: stored.allow,
                deny: stored.deny,
                damage_standing: stored.damaged,
            };
        }
        if stored.format == PERMISSIONS_FORMAT_V2 {
            return PermissionsRestore::Restored {
                allow: stored.allow,
                deny: Vec::new(),
                damage_standing: false,
            };
        }
        tracing::warn!(
            format = %stored.format,
            "unknown remembered-permissions format; failing the restore closed"
        );
        PermissionsRestore::Damaged
    }

    /// Serialize `messages` into the session file, atomically, stamped
    /// at this call.
    ///
    /// The test-facing convenience: production paths stamp by content
    /// time through [`SessionSaver::save_at`] — the turn-end hook's
    /// fire time on the TUI path, the shared pair stamp on the
    /// headless path — so the machine-history sibling's read-time
    /// stamp beside it compares content against content.
    ///
    /// # Errors
    ///
    /// Fails when the directory or file cannot be created, written,
    /// or renamed — always through a boxed [`SessionError`].
    #[cfg(test)]
    pub fn save(
        &self,
        messages: &[TuiMessage],
        tokens: SessionTokens,
    ) -> Result<(), Box<dyn std::error::Error>> {
        self.save_at(messages, tokens, chrono::Utc::now())?;
        Ok(())
    }

    /// Publish the transcript stamped `saved_at`, its error boxed.
    ///
    /// The pins' entrance, where a refusal is not the thing under test and
    /// the boxed error reads shorter; the writer and the headless path take
    /// [`save_at_typed`](Self::save_at_typed) and handle the refusals as
    /// what they are.
    ///
    /// # Errors
    ///
    /// As [`save_at_typed`](Self::save_at_typed), boxed.
    #[cfg(test)]
    pub fn save_at(
        &self,
        messages: &[TuiMessage],
        tokens: SessionTokens,
        saved_at: chrono::DateTime<chrono::Utc>,
    ) -> Result<(), Box<dyn std::error::Error>> {
        self.save_at_typed(messages, tokens, saved_at, false)?;
        Ok(())
    }

    /// Publish `messages` as the session's transcript, stamped `saved_at`.
    ///
    /// `saved_at` is the moment this snapshot's content was true —
    /// the hook's fire time on the turn-end path, not the writer's
    /// write time — so the machine-history sibling's read-time stamp
    /// beside it compares content against content: a pair is fresh
    /// exactly when the engine half saw everything the display half
    /// recorded. It is never what the publish is judged by against the file:
    /// a clock stepped back must not keep a later turn from its file.
    ///
    /// `retried` says whether this write retries a publish the writer
    /// failed to land. A fresh publish lands as the newest save of the
    /// session. A retried one is judged against the file's rows: the file
    /// another saver advanced meanwhile holds turns the retry does not
    /// carry, and the retry gives way rather than putting older rows back
    /// over them; a file the retry's rows extend — this saver's own earlier
    /// save — is replaced. Every write is judged against the file moving
    /// under it, read again once the replacement is staged, as the settings
    /// save reads it.
    ///
    /// The answer is the publication the file landed under
    /// ([`StoredSession::publication`]): the machine-history snapshot taken
    /// with this transcript is written under the same one
    /// ([`save_machine`](Self::save_machine)), and the resume pairs the two
    /// files by it.
    ///
    /// # Errors
    ///
    /// [`SessionError::Superseded`] when a retried publish lacks rows the
    /// file holds ([`rows_extend`]), [`SessionError::Moved`] when the file
    /// moved under the write, and a file that cannot be read, a lock that
    /// cannot be taken and a write that cannot be landed — typed through a
    /// [`SessionError`].
    pub(crate) fn save_at_typed(
        &self,
        messages: &[TuiMessage],
        tokens: SessionTokens,
        saved_at: chrono::DateTime<chrono::Utc>,
        retried: bool,
    ) -> Result<u64, SessionError> {
        self.save_inner(messages, tokens, saved_at, retried, None)
    }

    /// [`save_at_typed`](Self::save_at_typed), reporting the display
    /// publication the attempt read, whatever its outcome.
    ///
    /// For the writer beside a paired machine snapshot: a transcript that
    /// fails leaves the snapshot to be written under the id the display file
    /// carried when the attempt read it
    /// ([`MachinePairing::AfterFailure`]), and the attempt is the one place
    /// that id is read under the writer lock.
    ///
    /// # Errors
    ///
    /// As [`save_at_typed`](Self::save_at_typed).
    pub(crate) fn save_at_read(
        &self,
        messages: &[TuiMessage],
        tokens: SessionTokens,
        saved_at: chrono::DateTime<chrono::Utc>,
        retried: bool,
        read: &mut Option<u64>,
    ) -> Result<u64, SessionError> {
        self.save_inner(messages, tokens, saved_at, retried, Some(read))
    }

    /// Decide, on the snapshot a write read, which of this record's marks
    /// of the coupled pair the write refuses: the merged layer's pair is
    /// judged as the loader judges it, and while it breaks, this record's
    /// mark for the read limit first and then for the cap is dropped from
    /// the written layer and named with the revision the snapshot carried.
    ///
    /// Two writers can each move one of the pair validly against the
    /// configuration they saw and meet on disk into a pair neither chose;
    /// the write that meets it forgoes the edit invalid against the file's
    /// newer companion, and the file keeps the other writer's choice, so
    /// the next resume adopts it whole. The runner's own value is untouched:
    /// only the file forgoes the edit. A first file's fallback carries this
    /// saver's block whatever the marks, so a dropped key leaves the layer
    /// there too. The live record is not touched here — the refusal is
    /// established by the write that carries it
    /// ([`retire_refused`](Self::retire_refused)). The pair the file holds
    /// broken on its own, with nothing of this record's in it, is written as
    /// it stands and said in the log.
    fn settle_coupled(
        record: &mut Changes,
        settings: &mut Settings,
        base: &Settings,
        first_file: bool,
        coupling: dch_config::fields::RunnerCoupling,
    ) -> Vec<Refused> {
        let mut refused = Vec::new();
        loop {
            if !dch_config::fields::coupled_pair_broken(&settings.overlay, coupling) {
                break;
            }
            let dropped = [
                ["runner", "read_max_bytes"],
                ["runner", "max_tool_output_chars"],
            ]
            .into_iter()
            .find_map(|keys| {
                let key = CarriedKey::Overlay(keys.iter().map(ToString::to_string).collect());
                let revision = record.mark_revision(&key)?;
                let spelled = keys.join(".");
                let value = settings
                    .overlay
                    .get(&spelled)
                    .map_or_else(|| "unset".to_string(), ToString::to_string);
                record.forget_mark(&key);
                Some(Refused {
                    key,
                    revision,
                    spelled,
                    value,
                })
            });
            let Some(dropped) = dropped else {
                break;
            };
            refused.push(dropped);
            *settings = record.over(base.clone());
            if first_file {
                for spelled in dch_config::fields::COUPLED_KEYS {
                    let marked = record.overlay.keys().any(|keys| keys.join(".") == spelled);
                    if !marked {
                        settings.overlay.remove(spelled);
                    }
                }
            }
        }
        if dch_config::fields::coupled_pair_broken(&settings.overlay, coupling) {
            tracing::warn!(
                target: "dch::session",
                "the file's own read limit stands above its tool-output cap; written as it stands"
            );
        }
        refused
    }

    /// Retire the edits a landed write refused, each by the revision the
    /// write refused: the live mark goes only while it still sits at that
    /// revision, and the drop is said.
    ///
    /// Called once the write that carried the refusal has landed, never
    /// before: a write that fails leaves the live mark, so the retry
    /// re-judges the edit against the file it then reads, and a newer edit
    /// to the same key accepted while the write was out — a revision above
    /// the refused one — stands for the next save, the refusal having been
    /// of the earlier value alone.
    fn retire_refused(&self, refused: &[Refused]) {
        let mut live = self
            .changes
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut dropped = self
            .dropped
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for refused in refused {
            if live.mark_revision(&refused.key) == Some(refused.revision) {
                live.forget_mark(&refused.key);
            }
            let why = "the file's newer value for its coupled companion refuses it";
            dropped.push((refused.spelled.clone(), refused.revision, why.to_string()));
            tracing::warn!(
                target: "dch::session",
                key = %refused.spelled,
                value = %refused.value,
                revision = refused.revision,
                "a settings edit was dropped at the write: {why}"
            );
        }
    }

    /// One turn's publish, the core [`save_at_typed`](Self::save_at_typed) hands.
    ///
    /// The rows, the totals and the stamp are the caller's, last writer
    /// wins, as ever. The settings and the recall are reconciled the way a
    /// settings save reconciles them: under the writer lock the file is read
    /// once, and only what this saver recorded as changed goes over its
    /// settings, so another instance's preset selection and its newer
    /// recall survive this publish; where no file stands, or the file is
    /// corrupt and holds nothing to preserve, the saver's whole block is
    /// written, as a first publish always did — the captured record applied
    /// over the fallback, so a change marked on a shared record before the
    /// snapshot is written by the publish that read it. The write
    /// acknowledges the revision of the record it read, so a change marked
    /// after that snapshot — a commit accepted while the publish was in
    /// flight — stands pending for the next save.
    ///
    /// # Errors
    ///
    /// As [`save_at_typed`](Self::save_at_typed), typed.
    fn save_inner(
        &self,
        messages: &[TuiMessage],
        tokens: SessionTokens,
        saved_at: chrono::DateTime<chrono::Utc>,
        retried: bool,
        read: Option<&mut Option<u64>>,
    ) -> Result<u64, SessionError> {
        let _lock = self.writer_lock()?;
        let path = self.session_path();
        let file = match load_envelope(&path, self.session_id, &self.base_dir) {
            Ok(stored) => Some(stored),
            Err(SessionError::NotFound(_) | SessionError::Corrupt(_)) => None,
            Err(err) => return Err(err),
        };
        if let Some(read) = read {
            *read = Some(file.as_ref().map_or(0, |file| file.publication));
        }
        if retried
            && let Some(file) = &file
            && !rows_extend(&file.messages, messages)
        {
            return Err(SessionError::Superseded(self.session_id));
        }
        let publication = file
            .as_ref()
            .map_or(0, |file| file.publication)
            .max(self.machine_publication())
            .saturating_add(1);
        let read_at = file.as_ref().map(|file| file.saved_at);
        let mut record = self.record();
        #[cfg(test)]
        publish_snapshotted();
        let first_file = file.is_none();
        let base = match &file {
            Some(file) => Settings::of(file),
            None => self.settings(),
        };
        let mut settings = record.over(base.clone());
        let refused = self.coupling().map_or_else(Vec::new, |coupling| {
            Self::settle_coupled(&mut record, &mut settings, &base, first_file, coupling)
        });
        settings.cap_the_recall();
        let mut stored = StoredSession {
            format: FORMAT.to_string(),
            session_id: self.session_id,
            model: settings.model,
            saved_at,
            messages: messages.to_vec(),
            tokens,
            workdir: settings.workdir,
            title: settings.title,
            naming_subject: settings.naming_subject,
            permission_mode: settings.permission_mode,
            config: settings.overlay,
            history: settings.recall,
            defaults_hash: settings.defaults_hash,
            publication,
        };
        self.write_locked(&mut stored, read_at)?;
        self.retire_refused(&refused);
        self.acknowledge(record.revision);
        Ok(publication)
    }

    /// Write this saver's envelope over the session's file as it stands.
    ///
    /// The metadata save: a fact the session accepted — its overlay, its
    /// defaults hash, its mode, its model, its title, its recall and its
    /// working directory — reaches the file without a transcript publish,
    /// so the conversation and the totals on disk are read back as they
    /// are and rewritten unchanged beneath the envelope this saver holds
    /// now. Two instances of one session can both write it, so the save
    /// holds the writer lock from the read to the replacement, over the
    /// document as it stands at the write and not only as it stood at the
    /// read ([`Self::save_metadata`]), and puts over the file's settings
    /// only what this saver changed since they last stood as the file's
    /// ([`Self::envelope_over`]), leaving another instance's changes where
    /// they are. A session
    /// whose file does not stand — closed, never opened by a prompt — has
    /// no record to carry an envelope, and nothing is written for it.
    ///
    /// # Errors
    ///
    /// A file that cannot be read, locked or parsed, and a write that
    /// cannot land, fail as every save does — typed through a
    /// [`SessionError`]; so does a document another saver replaced twice
    /// under the one save.
    pub(crate) fn rewrite_metadata(&self) -> Result<bool, SessionError> {
        if !self.session_path().try_exists()? {
            return Ok(false);
        }
        self.save_metadata(&|| {
            let path = self.session_path();
            load_envelope(&path, self.session_id, &self.base_dir)
        })
    }

    /// The settings save under the writer lock: the read, the check and
    /// the replacement, with nothing between them for another writer.
    ///
    /// Acknowledges the revision of the record the landed write read, so a
    /// change marked after it stands for the next save; a file that does
    /// not stand acknowledges nothing, and its record waits for the first
    /// publish.
    ///
    /// # Errors
    ///
    /// As [`Self::rewrite_metadata`]: the lock itself, when its file cannot
    /// be opened or taken, and every failure of the read, the check and
    /// the replacement — typed through a [`SessionError`].
    fn save_metadata(
        &self,
        current: &dyn Fn() -> Result<StoredSession, SessionError>,
    ) -> Result<bool, SessionError> {
        let _lock = self.writer_lock()?;
        let read = match current() {
            Ok(stored) => stored,
            Err(SessionError::NotFound(_)) => return Ok(false),
            Err(err) => return Err(err),
        };
        let written = self.write_metadata(&read, current)?;
        self.acknowledge(written);
        Ok(true)
    }

    /// The record as it stands: the snapshot a write reads, with the
    /// revision it acknowledges once it lands.
    ///
    /// Cloned under the record's lock and read after it: a mark made on any
    /// copy meanwhile carries a later revision and stands past the
    /// acknowledgement. A detached copy's record ([`Self::with_pending_of`])
    /// first forgets what the write it rode has acknowledged since it was
    /// taken, so it never writes a landed mark again.
    fn record(&self) -> Changes {
        let mut record = self
            .changes
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        record.settle_acknowledged();
        record
    }

    /// Acknowledge the changes a landed write read at `written`, every mark
    /// after it standing.
    ///
    /// On the record every copy of this saver shares, so a save landing
    /// through any of them settles the live saver's pending changes too.
    fn acknowledge(&self, written: u64) {
        self.changes
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .acknowledge(written);
    }

    /// The revision a landed write through this saver last acknowledged.
    ///
    /// What the writer's settle hands a restamped copy
    /// ([`Self::acknowledged_through`]): the revision the landed write read
    /// its record at, on the counter that write advanced — a root's line, a
    /// copy's own.
    pub(crate) fn acknowledged_revision(&self) -> u64 {
        self.changes
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .own
            .load(std::sync::atomic::Ordering::Acquire)
    }

    /// The revision this saver's record marked its permission mode at, when
    /// it marks one.
    ///
    /// The retarget's note for the writer's settle of a rebound entry: a
    /// standing launch flag's override marks the mode and its overlay entry
    /// at one revision on the live record
    /// ([`with_standing_override`](Self::with_standing_override)), and the
    /// copy's landed write settles the live record through exactly that —
    /// the standing marks as written, the marks before and after them
    /// standing.
    pub(crate) fn mode_marked_at(&self) -> Option<u64> {
        self.record().mode.map(|(_, at)| at)
    }

    /// Whether this saver's record is a detached copy of `of`'s: taken from
    /// it through a revision, on its line.
    ///
    /// The writer's test before it transfers an acknowledgement
    /// ([`Self::acknowledged_through`]): the copy shares the line's arc and
    /// is bounded by the revision it was taken through. A root record of the
    /// same line needs no transfer — its own writes settle it — and a record
    /// of another line, a `restated` or `settled` adoption, must keep every
    /// mark — an adoption's [`settled`](Self::settled) root, whose number
    /// belongs to a different sequence: clearing by it would retire a change
    /// the landed write never read.
    pub(crate) fn detached_from(&self, of: &Self) -> bool {
        let (copied_through, line) = {
            let mine = self
                .changes
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            (
                mine.copied_through,
                std::sync::Arc::clone(&mine.acknowledged),
            )
        };
        let theirs = of
            .changes
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        copied_through != u64::MAX && std::sync::Arc::ptr_eq(&line, &theirs.acknowledged)
    }

    /// Forget the standing override's marks — the mode and its overlay
    /// entry — when marked at or before `through`.
    ///
    /// The writer's settle of a restamped entry the worker wrote: the copy's
    /// save carried exactly those two marks of the live record's, so exactly
    /// those two go as written. A removal the resume marked below them, and
    /// a commit marked above, stand for the entry carrying them; the running
    /// process's mode does not move.
    pub(crate) fn settle_standing(&self, through: u64) {
        let mut record = self
            .changes
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if record.mode.as_ref().is_some_and(|(_, at)| *at <= through) {
            record.mode = None;
        }
        record.overlay.retain(|keys, (_, at)| {
            !(keys.as_slice() == ["runner", "permission_mode"] && *at <= through)
        });
    }

    /// Settle this saver's record through `written`, a revision another
    /// record on its line acknowledged, and no further than the copy's own
    /// boundary.
    ///
    /// The writer's settle of a restamped entry: the entry's saver is a copy
    /// holding the marks the active write carried, and the active write has
    /// landed; the copy forgets the marks up to the revision that write
    /// read, and keeps the ones marked after it was taken — its own, which
    /// the line may not settle ([`Changes::copied_through`]), whatever
    /// number the write reached: a mark the original took on after the copy
    /// was made lands the write at a revision the copy's own marks share.
    /// Called only on a copy of the write's own saver
    /// ([`Self::detached_from`]): a record of another line keeps its marks,
    /// and a failed write calls nothing here.
    pub(crate) fn acknowledged_through(&self, written: u64) {
        let mut record = self
            .changes
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let written = written.min(record.copied_through);
        record.acknowledge(written);
    }

    /// Whether anything stands marked on this saver's record, a detached
    /// copy's included once the line's acknowledgements are settled.
    ///
    /// The writer's test before it re-queues a restamped entry: a copy whose
    /// every mark the active write landed has nothing to save, and the
    /// replay is dropped rather than landed as a no-op.
    pub(crate) fn has_pending(&self) -> bool {
        !self.record().is_empty()
    }

    /// The settings this saver carries now.
    ///
    /// Its seven fields read together as the block a save takes each marked
    /// setting from: only the settings the record names go over the file's,
    /// and the rest of the block is never written over another instance's.
    pub(crate) fn settings(&self) -> Settings {
        Settings {
            model: self.model.clone(),
            workdir: self.workdir.clone(),
            title: self.title.clone(),
            naming_subject: self.naming_subject.clone(),
            permission_mode: self.permission_mode,
            overlay: self.overlay.clone(),
            defaults_hash: self.defaults_hash,
            recall: self.history.clone(),
        }
    }

    /// The document as read under this saver's recorded changes, and the
    /// revision of the record read.
    ///
    /// The file's settings under the record ([`Changes::over`]), its rows,
    /// totals and stamp as they were read, the coupled pair judged as a
    /// publish judges it ([`Self::settle_coupled`]); the revision is what
    /// the write of this envelope acknowledges once it lands.
    fn envelope_over(&self, read: &StoredSession) -> (StoredSession, u64, Vec<Refused>) {
        let mut record = self.record();
        let mut envelope = read.clone();
        let base = Settings::of(read);
        let mut settings = record.over(base.clone());
        let refused = self.coupling().map_or_else(Vec::new, |coupling| {
            Self::settle_coupled(&mut record, &mut settings, &base, false, coupling)
        });
        settings.cap_the_recall();
        settings.apply(&mut envelope);
        (envelope, record.revision, refused)
    }

    /// Land this saver's envelope over `read`, the document as it was read.
    ///
    /// The envelope is the file's document under this saver's reconciled
    /// settings ([`Self::envelope_over`]). The write checks, under the rename,
    /// that the file still carries the stamp `read` did; `current` reads the
    /// document as it stands. A document another saver replaced in between
    /// is read once more and the envelope reconciled over it again, and the
    /// write made again; one that moved a second time is left standing, and
    /// the save fails as [`SessionError::Moved`]. The revision of the
    /// record the landed write read is the answer, for the caller to
    /// acknowledge.
    ///
    /// # Errors
    ///
    /// A document that cannot be read through `current`, staged or landed,
    /// and one that moved twice — typed through a [`SessionError`].
    fn write_metadata(
        &self,
        read: &StoredSession,
        current: &dyn Fn() -> Result<StoredSession, SessionError>,
    ) -> Result<u64, SessionError> {
        let (mut envelope, written, refused) = self.envelope_over(read);
        let read_at = envelope.saved_at;
        match self.write_stored_over(&mut envelope, read_at, current) {
            Err(SessionError::Moved(_)) => {
                let newer = current()?;
                let (mut envelope, written, refused) = self.envelope_over(&newer);
                let read_at = envelope.saved_at;
                self.write_stored_over(&mut envelope, read_at, current)
                    .map(|()| self.retire_refused(&refused))
                    .map(|()| written)
            }
            landed => landed.map(|()| {
                self.retire_refused(&refused);
                written
            }),
        }
    }

    /// [`Self::write_locked`] over the document stamped `read_at`, for the
    /// settings save: the stamp is read through `current` once the
    /// replacement is staged and before it lands, and a document that
    /// moved is left standing.
    ///
    /// # Errors
    ///
    /// A document that cannot be read through `current`, staged or landed,
    /// and one that moved — typed through a [`SessionError`].
    fn write_stored_over(
        &self,
        stored: &mut StoredSession,
        read_at: chrono::DateTime<chrono::Utc>,
        current: &dyn Fn() -> Result<StoredSession, SessionError>,
    ) -> Result<(), SessionError> {
        self.write_under_policy(stored, |stored| {
            let staged = self.stage(stored)?;
            if current()?.saved_at != read_at {
                return Err(SessionError::Moved(self.session_id));
            }
            staged.land()
        })
    }

    /// Land one stored envelope on disk, whole and atomically, its recall
    /// scrubbed under the policy as it stands.
    ///
    /// The publish's landing, for a caller that holds the writer lock: the
    /// document's recall is scrubbed and the policy's lock held
    /// ([`write_under_policy`](Self::write_under_policy)) across the write
    /// itself — the document serialized, staged in a temporary file beside
    /// the target, synced, and renamed over the target in one step, so a
    /// crash mid-write leaves the previous good file standing and no reader
    /// sees a half-written one.
    ///
    /// The guard the settings save keeps under its rename
    /// ([`write_stored_over`](Self::write_stored_over)): the file's stamp is
    /// read again once the replacement is staged, and a file that moved
    /// since the caller read it — `read_at`, `None` when none stood — is left
    /// standing. A retried publish the file outgrew gives way at the read
    /// already ([`Superseded`](SessionError::Superseded)); this is the move
    /// that lands inside the one write.
    ///
    /// # Errors
    ///
    /// [`SessionError::Moved`] when the file moved under the write, and the
    /// directory or file failing to be created, written, synced or renamed —
    /// typed through a [`SessionError`].
    fn write_locked(
        &self,
        stored: &mut StoredSession,
        read_at: Option<chrono::DateTime<chrono::Utc>>,
    ) -> Result<(), SessionError> {
        self.write_under_policy(stored, |stored| {
            let staged = self.stage(stored)?;
            if self.file_stamp()? != read_at {
                return Err(SessionError::Moved(self.session_id));
            }
            staged.land()
        })
    }

    /// The file's stamp as it stands now, or `None` when no file stands.
    ///
    /// Read the way a write's first read reads: a file that is not there or
    /// cannot be parsed counts as none, so a corrupt file the write meant to
    /// replace is replaced, and one that became corrupt under the write is a
    /// move.
    ///
    /// # Errors
    ///
    /// A file that cannot be read for any other reason — typed through a
    /// [`SessionError`].
    fn file_stamp(&self) -> Result<Option<chrono::DateTime<chrono::Utc>>, SessionError> {
        match load_envelope(&self.session_path(), self.session_id, &self.base_dir) {
            Ok(file) => Ok(Some(file.saved_at)),
            Err(SessionError::NotFound(_) | SessionError::Corrupt(_)) => Ok(None),
            Err(err) => Err(err),
        }
    }

    /// The lock beside the transcript, taken exclusively and held by the
    /// returned file.
    ///
    /// `File::lock` is advisory and belongs to the open file, so two opens
    /// in one process exclude each other as two processes do: the TUI's
    /// saver lock orders its own lane, and this one orders every writer of
    /// the file against every other. The lock file is created on first use
    /// and never removed — an empty file the listing passes over, since it
    /// reads `session.json` alone.
    ///
    /// # Errors
    ///
    /// Fails when the directory or the lock file cannot be created or opened,
    /// or the lock cannot be taken — typed through a [`SessionError`].
    fn writer_lock(&self) -> Result<std::fs::File, SessionError> {
        let path = self.lock_path();
        let dir = path.parent().unwrap_or(Path::new("."));
        std::fs::create_dir_all(dir)?;
        let lock = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(&path)?;
        lock.lock()?;
        Ok(lock)
    }

    /// The lock file beside the transcript: `session.lock` in the session's
    /// directory, named after the file it guards.
    ///
    /// In the session's own directory, so the directory's existence is the
    /// file's; created empty on the first write and left standing, since
    /// removing it would race the next taker.
    fn lock_path(&self) -> PathBuf {
        self.base_dir
            .join(self.session_id.to_string())
            .join("session.lock")
    }

    /// Serialize `stored` and stage it beside its target, synced and ready
    /// to land.
    ///
    /// # Errors
    ///
    /// Fails when the directory or file cannot be created, written or
    /// synced — typed through a [`SessionError`].
    fn stage(&self, stored: &StoredSession) -> Result<Staged, SessionError> {
        let path = self.session_path();
        let dir = path.parent().unwrap_or(Path::new("."));
        std::fs::create_dir_all(dir)?;
        let json = serde_json::to_string_pretty(stored)?;
        let mut temp = tempfile::NamedTempFile::new_in(dir)?;
        std::io::Write::write_all(&mut temp, json.as_bytes())?;
        std::fs::File::sync_all(temp.as_file())?;
        Ok(Staged { temp, path })
    }

    /// Enumerate all saved sessions with summary metadata,
    /// newest-first.
    ///
    /// Scans UUID-named directories under the sessions root. A
    /// session whose file is missing or unreadable is skipped with a
    /// warning rather than failing the listing — one corrupt file
    /// must not blank the table.
    ///
    /// # Errors
    ///
    /// Fails only when the sessions root itself cannot be read;
    /// per-session problems are skipped, not propagated.
    pub fn list_sessions() -> Result<Vec<SessionSummary>, Box<dyn std::error::Error>> {
        Ok(list_sessions_in(&sessions_dir())?)
    }
}

/// The default sessions root: `~/.dch/sessions`.
///
/// Derived from the same `~/.dch` the config loader resolves, so
/// configuration and transcripts can never disagree about where the
/// user's data lives.
pub(crate) fn sessions_dir() -> PathBuf {
    dch_config::config_dir().join("sessions")
}

/// What loading a session's envelope yields: the conversation and
/// every fact recorded around it.
///
/// The resume path's read: one parse yields the display model, the
/// model the session ran, the accounting to continue, the stamp the
/// machine-history pair rule judges against, and the name the
/// session already owns — so a resumed host never re-reads the file
/// for a fact it already loaded.
#[derive(Debug)]
pub(crate) struct LoadedSession {
    /// The saved conversation in display form, verbatim.
    ///
    /// Ordered as it rendered; the resume path hands it to the
    /// display untouched, and the machine half — when the sibling
    /// pair is fresh — seeds the engine from its own snapshot
    /// rather than deriving from these rows.
    pub(crate) messages: Vec<TuiMessage>,

    /// The model the session ran, from the envelope.
    ///
    /// What the next run of this session defaults to: a resumed
    /// host adopts it over the configuration's own name, and the
    /// saver it rebuilds records it as the file's provenance.
    pub(crate) model: String,

    /// The session's cumulative token totals at save time.
    ///
    /// Seeds the resumed display's running count so the
    /// conversation continues the session's accounting instead of
    /// restarting at zero.
    pub(crate) tokens: SessionTokens,

    /// When this save happened.
    ///
    /// The stamp the machine-history pair rule judges against: a
    /// sibling snapshot older than this is stale, and resume
    /// derives from the display transcript instead of seeding from
    /// it.
    pub(crate) saved_at: chrono::DateTime<chrono::Utc>,

    /// The session's name, when it has one.
    ///
    /// `None` until the first prompt's naming call answers, on a
    /// call that failed, and on sessions saved before titles
    /// existed; the adopting host carries it into its own saver so
    /// a resume never renames.
    pub(crate) title: Option<String>,

    /// The task-only subject the session's naming call coins from.
    ///
    /// Carried out of the envelope so a resumed untitled session's naming
    /// retry names from the ask its opening turn carried — the subject the
    /// run that coined it recorded, with any `--skill` preload cut away —
    /// rather than from the preloaded message the history holds. `None` on
    /// sessions saved before the field existed.
    pub(crate) naming_subject: Option<String>,

    /// The session's permission-mode override, when it has one.
    ///
    /// What a resumed host seeds its gate with instead of the
    /// configuration's global default — the session keeps the mode it
    /// was moved to, whatever the configuration now says. `None` when
    /// the session never carried an override and on files saved
    /// before the field existed.
    pub(crate) permission_mode: Option<dch_config::PermissionMode>,

    /// The configuration values this session set for itself.
    ///
    /// The session's own layer, from the envelope; a resume resolves the
    /// effective config through it, so the session's choices ride the
    /// adoption. Empty on an older file.
    pub(crate) overlay: dch_config::SessionOverlay,

    /// The prompts this session sent, oldest first.
    ///
    /// The composer recall a resume seeds from; empty on an older file.
    pub(crate) history: Vec<String>,

    /// The defaults file's hash the session last recorded.
    ///
    /// Compared against the current file's hash at resume, so the
    /// changed-defaults notice can say so; `None` on an older file.
    pub(crate) defaults_hash: Option<u64>,
    /// The file's place in the session's publication order.
    ///
    /// What the resume hands the machine reader beside the stamp, so the
    /// pair is judged by id first.
    pub(crate) publication: u64,
}

/// Load a session's messages together with the facts its envelope
/// records, rooted at `base`.
///
/// The tests' read of a session the resume path loads through
/// [`load_with_envelope_in`]: one parse yields the display model and the
/// model the session ran. Rooted at `base` so test paths never touch the
/// real sessions directory.
///
/// # Errors
///
/// Same conditions as [`load_envelope`], with the envelope's model
/// carried out alongside the messages.
#[cfg(test)]
pub(crate) fn load_with_meta_in(id: Uuid, base: &Path) -> Result<LoadedSession, SessionError> {
    load_with_envelope_in(id, base).map(|(loaded, _)| loaded)
}

/// `load_with_meta_in`, answering the stored envelope beside the loaded view.
///
/// The live resume's read: the envelope as stored is what a queued saver's
/// pending marks are reconciled over
/// ([`SessionSaver::settings_over`]), so the settings the resume adopts come
/// from the same parse as the rows and the publication, never from a second
/// read another writer could land between.
///
/// # Errors
///
/// As `load_with_meta_in`.
pub(crate) fn load_with_envelope_in(
    id: Uuid,
    base: &Path,
) -> Result<(LoadedSession, StoredSession), SessionError> {
    let stored = load_envelope(&base.join(id.to_string()).join("session.json"), id, base)?;
    let loaded = LoadedSession {
        messages: stored.messages.clone(),
        model: stored.model.clone(),
        tokens: stored.tokens,
        saved_at: stored.saved_at,
        title: stored.title.clone(),
        naming_subject: stored.naming_subject.clone(),
        permission_mode: stored.permission_mode,
        overlay: stored.config.clone(),
        history: stored.history.clone(),
        defaults_hash: stored.defaults_hash,
        publication: stored.publication,
    };
    Ok((loaded, stored))
}

/// The remembered-permissions sibling's on-disk shape; private like
/// [`StoredSession`].
///
/// The "allow always" choices as typed rules under their own format
/// tag: one verb prefix per clean shell segment plus the exact text of
/// each complex one, or the tool itself, or a write-path scope. No
/// stamp: the list is advisory memory, not half of a freshness pair.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
struct StoredPermissions {
    /// The format tag; [`PERMISSIONS_FORMAT`] for everything this
    /// version writes.
    ///
    /// Refused on read when unknown, exactly as the display file's
    /// tag is.
    format: String,

    /// The always-allow rules, in the order they were remembered.
    ///
    /// Typed data, never the whole-prompt strings the oldest files
    /// carried: a tool rule remembers the tool by name, a shell-prefix rule
    /// one arity-trimmed verb prefix — `cargo test`, not
    /// `cargo test -p dch-tui` — a command-text rule one exact complex
    /// segment, and a path-glob rule one directory
    /// scope — `crates/dch-loop/**` — so every later variant of the
    /// same work runs without asking again.
    #[serde(default)]
    pub(crate) allow: Vec<dch_tui::PermissionRule>,

    /// The always-deny rules, same shapes, the other answer.
    ///
    /// Absent in a v2 file (the deny list did not exist yet); a
    /// matched deny blocks the call silently in every mode.
    #[serde(default)]
    pub(crate) deny: Vec<dch_tui::PermissionRule>,

    /// Whether the session that wrote this file was failing closed.
    ///
    /// Absent in every file a pre-marker build wrote, which reads as
    /// false — those sessions were never damaged. The marker rides
    /// every save a damaged session makes, so the lists it re-answers
    /// with can never masquerade as a recovery.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(crate) damaged: bool,
}

/// Why a stored-JSON sibling refused to hand back its struct.
///
/// The read-and-parse core [`read_stored_file`] returns this
/// instead of applying policy, so every loader below meets the same
/// three facts and answers them through one small policy function:
/// [`SessionSaver::load_permissions`] fails the damage closed through
/// [`PermissionsRestore`], [`no_machine_history`] warns and falls
/// back, [`session_error_from`] types each fault into a
/// [`SessionError`], and [`skip_session_entry`] warns the listing's
/// skip.
enum StoredFileFault {
    /// No file exists at the path.
    ///
    /// A fresh state rather than damage — most callers treat it
    /// silently, and only the strict loader reports it.
    Absent,

    /// The filesystem refused the read, the io error attached.
    ///
    /// Carried untyped so the callers that discriminate kinds — the
    /// `ENOTDIR` stray-file check in [`session_error_from`] — still
    /// can.
    Unreadable(std::io::Error),

    /// The bytes are not the struct's JSON.
    ///
    /// The file exists and reads; only the parse failed.
    Unparseable(serde_json::Error),
}

/// Read one stored-JSON sibling file and parse it into `T`.
///
/// The shared read-and-parse core of every loader in this module —
/// remembered permissions, machine history, transcripts both single
/// and listed — so the `NotFound` discrimination and the parse error
/// are derived once instead of re-spelled at each site. Format tags
/// and failure policy stay with the caller, each as one small
/// function over [`StoredFileFault`] that decides what degrades,
/// what errors, and what skips.
///
/// # Errors
///
/// Exactly one of the [`StoredFileFault`] variants and nothing else —
/// absent, unreadable, or unparseable — and never a format-tag
/// verdict, which is the caller's to make on the parsed struct.
fn read_stored_file<T: serde::de::DeserializeOwned>(path: &Path) -> Result<T, StoredFileFault> {
    let json = match std::fs::read_to_string(path) {
        Ok(json) => json,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return Err(StoredFileFault::Absent);
        }
        Err(err) => return Err(StoredFileFault::Unreadable(err)),
    };
    serde_json::from_str(&json).map_err(StoredFileFault::Unparseable)
}

/// What a remembered-permissions sibling restored to.
///
/// The verdict a restore hands its caller, which acts on all three
/// arms: a fresh session adopts nothing and says nothing, a restored
/// one adopts its lists, and a damaged one adopts nothing *and* fails
/// closed — the denies the damage hid were standing refusals, so the
/// caller blocks side-effecting calls until the session re-answers
/// them. Damage is never emptiness by another name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PermissionsRestore {
    /// No sibling existed — a fresh session, nothing remembered.
    ///
    /// Not damage and not an error: the session simply never saved a
    /// permissions file, so there is nothing to adopt and nothing to
    /// warn about.
    Fresh,

    /// The sibling parsed and its format tag is known.
    ///
    /// The lists exactly as last saved — an older format may carry an
    /// empty deny list (v2 predates denies), which is the format's
    /// truth, not damage. `damage_standing` carries the marker a
    /// damaged-then-reanswered session wrote: the lists are the
    /// re-answers made after the damage, real choices the session
    /// keeps, while the marker keeps the fail-closed posture armed
    /// until an explicit repair clears it.
    Restored {
        /// The always-allow rules, as saved.
        ///
        /// Exactly the list the session's last save recorded, in
        /// record order — empty when nothing was ever remembered on
        /// the allow side.
        allow: Vec<dch_tui::PermissionRule>,

        /// The always-deny rules, as saved.
        ///
        /// The standing refusals the session recorded, in record
        /// order — absent wholesale in a v2 file, which predates the
        /// deny list entirely.
        deny: Vec<dch_tui::PermissionRule>,

        /// Whether the damage marker the last save carried still
        /// stands.
        ///
        /// True when the session that wrote this file was failing
        /// closed: the launch re-arms the asking posture and the
        /// tightened config rules instead of reading the re-answered
        /// lists as a recovery, and only `/permissions repair` clears
        /// the marker.
        damage_standing: bool,
    },

    /// The sibling exists but cannot be trusted.
    ///
    /// Unreadable, unparseable, or tagged with a format this build
    /// does not know; nothing is adopted, one warn names the fault,
    /// and the caller must not let side-effecting calls run unasked —
    /// the refusals this file carried are unreadable, not gone by
    /// choice.
    Damaged,
}

impl PermissionsRestore {
    /// The lists to install, whatever the verdict.
    ///
    /// Empty on [`PermissionsRestore::Fresh`] and
    /// [`PermissionsRestore::Damaged`] alike — the difference between
    /// the two is not the lists but what the caller owes beside them:
    /// damage blocks side-effecting calls until the memory is
    /// re-established, a fresh session owes nothing.
    #[must_use]
    pub fn into_lists(self) -> (Vec<dch_tui::PermissionRule>, Vec<dch_tui::PermissionRule>) {
        match self {
            Self::Fresh | Self::Damaged => (Vec::new(), Vec::new()),
            Self::Restored {
                allow,
                deny,
                damage_standing: _,
            } => (allow, deny),
        }
    }

    /// Whether damage stands in any form — a refused sibling or a
    /// marker the last save carried.
    ///
    /// The hosts' one question when wiring a launch: does this
    /// session owe the fail-closed posture — the asking mode, the
    /// tightened config rules, the marker that keeps both armed
    /// across saves and launches until `/permissions repair`?
    #[must_use]
    pub fn damage_stands(&self) -> bool {
        match self {
            Self::Damaged => true,
            Self::Restored {
                damage_standing, ..
            } => *damage_standing,
            Self::Fresh => false,
        }
    }
}

/// The derive-not-seed answer a refused machine sibling earns.
///
/// [`load_machine_in`]'s fault policy: every fault ends in `None` —
/// the caller derives the resume from the display transcript — with
/// one warn for the two damaged kinds and silence for a fresh pair.
fn no_machine_history(fault: StoredFileFault) -> Option<(Vec<loopctl::message::Message>, u32)> {
    match fault {
        StoredFileFault::Absent => {}
        StoredFileFault::Unreadable(err) => {
            tracing::warn!(
                error = %err,
                "machine history unreadable; deriving resume from the display transcript"
            );
        }
        StoredFileFault::Unparseable(err) => {
            tracing::warn!(
                error = %err,
                "machine history unparseable; deriving resume from the display transcript"
            );
        }
    }
    None
}

/// The typed error a refused transcript read becomes.
///
/// [`load_envelope`]'s fault policy, the strict one: `Absent` and the
/// stray-file `ENOTDIR` spelling — when the sessions root itself is
/// a real directory — both say "nothing resumable under this id" and
/// map to [`SessionError::NotFound`]; an `ENOTDIR` whose broken
/// component is the root is layout damage worth stopping for and
/// maps to [`SessionError::Io`], as every other refused read does; a
/// parse failure is [`SessionError::Corrupt`].
fn session_error_from(fault: StoredFileFault, session_id: Uuid, base: &Path) -> SessionError {
    match fault {
        StoredFileFault::Absent => SessionError::NotFound(session_id),
        StoredFileFault::Unreadable(err) if err.kind() == std::io::ErrorKind::NotADirectory => {
            if base.is_dir() {
                SessionError::NotFound(session_id)
            } else {
                SessionError::Io(err)
            }
        }
        StoredFileFault::Unreadable(err) => SessionError::Io(err),
        StoredFileFault::Unparseable(err) => SessionError::Corrupt(err.to_string()),
    }
}

/// The one-warn skip a listed entry's refused read earns.
///
/// [`list_sessions_in`]'s fault policy: each refusal warns once, in
/// the entry's own words, and the table simply lacks the row — one
/// bad file never blanks the listing.
fn skip_session_entry(fault: StoredFileFault, id: Uuid) {
    match fault {
        StoredFileFault::Absent => {
            tracing::warn!(session = %id, "skipping absent session file");
        }
        StoredFileFault::Unreadable(err) => {
            tracing::warn!(session = %id, error = %err, "skipping unreadable session file");
        }
        StoredFileFault::Unparseable(err) => {
            tracing::warn!(session = %id, error = %err, "skipping corrupt session file");
        }
    }
}

/// Load a session's machine-history snapshot when the pair is fresh.
///
/// The pair rule, by id first: a snapshot carries the publication of the
/// display it was written for, and one written for another save is stale
/// whatever its stamp — left behind by a machine write that gave way while
/// the display moved on, it records turns the engine half never saw. Then by
/// stamp, for a pair whose ids match: a snapshot read before the display
/// file was saved is stale all the same. Either way resume derives from the
/// display transcript instead, which is lossy but complete, as an absent,
/// unreadable, or unknown-format snapshot does with one warn — the worst
/// case of any sibling-file problem is exactly the pre-snapshot resume
/// behavior.
///
/// Returns the committed history to seed a new runner with, or `None`
/// when the caller should derive.
pub(crate) fn load_machine_in(
    id: Uuid,
    base: &Path,
    session_saved_at: chrono::DateTime<chrono::Utc>,
    session_publication: u64,
) -> Option<(Vec<loopctl::message::Message>, u32)> {
    let path = base.join(id.to_string()).join("machine.json");
    let stored: StoredMachine = match read_stored_file(&path) {
        Ok(stored) => stored,
        Err(fault) => return no_machine_history(fault),
    };
    if stored.format != MACHINE_FORMAT {
        tracing::warn!(
            format = %stored.format,
            "unknown machine-history format; deriving resume from the display transcript"
        );
        return None;
    }
    if stored.publication != session_publication {
        tracing::warn!(
            session = %id,
            "machine history was written for another display save; deriving resume from the display transcript"
        );
        return None;
    }
    if stored.saved_at < session_saved_at {
        tracing::warn!(
            session = %id,
            "machine history predates the display file; deriving resume from the display transcript"
        );
        return None;
    }
    Some((stored.messages, stored.compactions))
}

/// Read and parse a transcript file into its full envelope.
///
/// The single parse every load path shares — messages-only loads and
/// metadata-carrying loads alike — so no caller re-reads the file.
///
/// # Errors
///
/// [`SessionError::NotFound`] when the file is absent or no path to
/// it can exist — a stray regular file occupying the session
/// directory's name reads as `ENOTDIR`, which is the same "nothing
/// resumable under this id" fact as an absent directory;
/// [`SessionError::Corrupt`] when it does not parse or its format
/// tag is unknown; [`SessionError::Io`] when the read fails —
/// including an `ENOTDIR` whose broken component is the sessions
/// root itself, which is a broken layout worth stopping for, not a
/// missing session: degrading to a fresh id there would silently
/// lose every later save to the same broken root.
fn load_envelope(
    path: &Path,
    session_id: Uuid,
    base: &Path,
) -> Result<StoredSession, SessionError> {
    let stored: StoredSession =
        read_stored_file(path).map_err(|fault| session_error_from(fault, session_id, base))?;
    if stored.format != FORMAT {
        return Err(SessionError::Corrupt(format!(
            "unknown format tag {:?}",
            stored.format
        )));
    }
    Ok(stored)
}

/// The listing core, rooted at `base`.
///
/// Returns summaries sorted newest-first by the envelope's save
/// stamp. Only canonically UUID-named directories count — anything
/// else (non-UUID names, non-canonical spellings, corrupt or
/// missing files) is warned about where meaningful and skipped, so
/// one bad entry never blanks the table.
///
/// # Errors
///
/// Fails only when the root directory cannot be read — per-session
/// problems skip the entry instead.
pub(crate) fn list_sessions_in(base: &Path) -> Result<Vec<SessionSummary>, SessionError> {
    let entries = match std::fs::read_dir(base) {
        Ok(entries) => entries,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return Ok(Vec::new());
        }
        Err(err) => return Err(SessionError::Io(err)),
    };
    let mut sessions = Vec::new();
    for entry in entries {
        let Ok(entry) = entry else {
            continue;
        };
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        let Ok(id) = Uuid::parse_str(name) else {
            continue;
        };
        if id.to_string() != name {
            tracing::warn!(session = %id, directory = %name, "skipping a non-canonical session directory name");
            continue;
        }
        let file = path.join("session.json");
        let stored: StoredSession = match read_stored_file(&file) {
            Ok(stored) => stored,
            Err(fault) => {
                skip_session_entry(fault, id);
                continue;
            }
        };
        if stored.format != FORMAT {
            tracing::warn!(session = %id, format = %stored.format, "skipping unknown session format");
            continue;
        }
        sessions.push(SessionSummary {
            id,
            model: stored.model,
            last_activity: stored.saved_at,
            user_message_count: stored
                .messages
                .iter()
                .filter(|message| {
                    matches!(
                        message,
                        dch_tui::TuiMessage::User {
                            steered: false,
                            unsent: false,
                            ..
                        }
                    )
                })
                .count(),
            context_tokens: stored.tokens.context_tokens,
            workdir: stored.workdir,
            title: stored.title,
        });
    }
    sessions.sort_by_key(|summary| std::cmp::Reverse(summary.last_activity));
    Ok(sessions)
}

#[cfg(test)]
mod tests {
    use super::*;
    use dch_tui::ContentBlock;

    fn saver(dir: &std::path::Path, id: Uuid) -> SessionSaver {
        SessionSaver::with_base_dir(id, "test-model".to_string(), dir.to_path_buf())
    }

    fn file_of(base: &std::path::Path, id: Uuid) -> std::path::PathBuf {
        base.join(id.to_string()).join("session.json")
    }

    #[test]
    fn the_envelope_round_trips_the_layers_history_and_defaults_hash() {
        // Everything beside the transcript survives a save and a load:
        // the session's own settings, its composer prompts, and the
        // defaults hash a later resume compares against. An older file
        // (none of the fields) reads as empty.
        let dir = tempfile::tempdir().expect("tempdir");
        let id = Uuid::new_v4();
        let mut overlay = dch_config::SessionOverlay::new();
        overlay.set("display.theme", toml::Value::String("nord".to_string()));
        overlay.set("runner.max_turns", toml::Value::Integer(42));
        let history = vec!["first".to_string(), "second".to_string()];
        let saver = saver(dir.path(), id)
            .with_overlay(overlay.clone())
            .with_history(history.clone())
            .with_defaults_hash(Some(0xABCD_1234));
        let user = TuiMessage::User {
            text: "the turn".to_string(),
            timestamp: chrono::Utc::now(),
            steered: false,
            unsent: false,
        };
        saver
            .save(&[user], crate::session::SessionTokens::default())
            .expect("the save lands");
        let loaded = load_with_meta_in(id, dir.path()).expect("the file loads");
        assert_eq!(loaded.overlay, overlay, "the session's choices ride");
        assert_eq!(loaded.history, history, "the recall rides");
        assert_eq!(
            loaded.defaults_hash,
            Some(0xABCD_1234),
            "the defaults hash rides"
        );
        // The file spells the layers as sections of their own, not a
        // wrapper table — the shape an older binary already parses.
        let raw = std::fs::read_to_string(dir.path().join(id.to_string()).join("session.json"))
            .expect("the file reads");
        assert!(
            raw.contains("\"config\": {") && raw.contains("\"theme\": \"nord\""),
            "the overlay serializes as the file's sections: {raw}"
        );
        assert!(
            raw.contains("\"defaults_hash\": 2882343476"),
            "the hash rides as a bare number: {raw}"
        );
    }

    #[test]
    fn a_session_saved_before_the_layers_reads_as_empty() {
        // Additive compat: an older binary's file has none of the new
        // fields; the load reads an empty overlay, an empty list, and
        // no hash — never an error.
        let dir = tempfile::tempdir().expect("tempdir");
        let id = Uuid::new_v4();
        let raw = format!(
            "{{\"format\": \"{FORMAT}\", \"session_id\": \"{id}\", \"model\": \"m\", \
             \"saved_at\": \"2026-01-01T00:00:00Z\", \"messages\": [], \"tokens\": \
             {{\"cumulative_input\": 0, \"cumulative_output\": 0}}}}"
        );
        std::fs::create_dir_all(dir.path().join(id.to_string())).expect("dir");
        std::fs::write(dir.path().join(id.to_string()).join("session.json"), raw).expect("write");
        let loaded = load_with_meta_in(id, dir.path()).expect("the old file loads");
        assert_eq!(
            loaded.overlay,
            dch_config::SessionOverlay::new(),
            "an older file reads as an empty layer"
        );
        assert_eq!(loaded.history, Vec::<String>::new());
        assert_eq!(loaded.defaults_hash, None);
    }

    #[test]
    fn a_saver_exists_once_its_file_stands() {
        // The exit line's question — whether the session's own file is
        // on disk: a saver built for an id nothing ever saved answers
        // false, and the first save turns it true.
        let dir = tempfile::tempdir().expect("tempdir");
        let id = Uuid::new_v4();
        let saver = saver(dir.path(), id);
        assert!(
            !saver.exists(),
            "nothing stands for a session nothing saved"
        );
        saver
            .save(&sample_messages(), SessionTokens::default())
            .expect("the save");
        assert!(saver.exists(), "the save stands the file");
    }

    #[test]
    fn remembered_permissions_round_trip_their_own_sibling() {
        // The "allow always" choices ride permissions.json beside the
        // display and machine files: saved atomically, loaded back
        // exactly, and an absent sibling is a fresh session's empty
        // list, not an error.
        let dir = tempfile::tempdir().expect("session tempdir");
        let id = Uuid::new_v4();
        let session = saver(dir.path(), id);
        assert_eq!(
            session.load_permissions(),
            PermissionsRestore::Fresh,
            "a fresh session has nothing remembered"
        );
        let rules = vec![
            dch_tui::PermissionRule::ShellPrefix {
                prefix: "cargo test".to_string(),
            },
            dch_tui::PermissionRule::Tool {
                tool: "Write".to_string(),
            },
        ];
        session
            .save_permissions(&rules, &[], false)
            .expect("the choices save");
        let reloaded = saver(dir.path(), id);
        let (allow, deny) = reloaded.load_permissions().into_lists();
        assert_eq!(allow, rules, "the allow choices round-trip");
        assert!(deny.is_empty(), "no deny rules were recorded");
        // A deny rule takes the other slot of the pair and round-trips
        // the same way.
        let deny_rules = vec![dch_tui::PermissionRule::Tool {
            tool: "WebFetch".to_string(),
        }];
        session
            .save_permissions(&rules, &deny_rules, false)
            .expect("the pair saves");
        let (allow, deny) = saver(dir.path(), id).load_permissions().into_lists();
        assert_eq!(allow, rules);
        assert_eq!(deny, deny_rules);
        // A deny glob the compiler cannot rebuild is a "never" the
        // restore must not silently drop: the whole restore stands
        // damaged, and the damaged posture asks instead of assuming
        // the dropped refusal never existed.
        let deny_glob = vec![dch_tui::PermissionRule::PathGlob {
            pattern: "[unclosed".to_string(),
        }];
        session
            .save_permissions(&rules, &deny_glob, false)
            .expect("the corrupt-deny pair saves");
        let reloaded = saver(dir.path(), id);
        assert!(
            reloaded.load_permissions().damage_stands(),
            "an uncompilable deny glob fails the restore closed"
        );
        // A corrupt *allow* glob keeps its lenient arm: the blessing
        // stops covering, the rest of the pair restores untouched.
        let allow_glob = vec![dch_tui::PermissionRule::PathGlob {
            pattern: "[unclosed".to_string(),
        }];
        session
            .save_permissions(&allow_glob, &deny_rules, false)
            .expect("the corrupt-allow pair saves");
        let (allow, deny) = saver(dir.path(), id).load_permissions().into_lists();
        assert_eq!(allow, allow_glob);
        assert_eq!(deny, deny_rules);
        // The file is v1, and the two pre-release spellings load as
        // aliases: a v3 file carries both lists, a v2 file loads
        // wholesale into the allow list, and the oldest prompt-string
        // shape carries no rules — it degrades to asking again.
        let path = dir.path().join(id.to_string()).join("permissions.json");
        let v3 = serde_json::json!({
            "format": "dch.permissions.v3",
            "allow": [{ "rule": "shell_prefix", "prefix": "git diff" }],
            "deny": [{ "rule": "tool", "tool": "WebFetch" }],
        });
        std::fs::write(&path, v3.to_string()).expect("the v3 sibling writes");
        let (allow, deny) = saver(dir.path(), id).load_permissions().into_lists();
        assert_eq!(
            allow,
            vec![dch_tui::PermissionRule::ShellPrefix {
                prefix: "git diff".to_string()
            }],
            "a v3 file loads both lists"
        );
        assert_eq!(
            deny,
            vec![dch_tui::PermissionRule::Tool {
                tool: "WebFetch".to_string()
            }]
        );
        let v2 = serde_json::json!({
            "format": "dch.permissions.v2",
            "allow": [{ "rule": "path_glob", "pattern": "crates/**" }],
        });
        std::fs::write(&path, v2.to_string()).expect("the v2 sibling writes");
        let (allow, deny) = saver(dir.path(), id).load_permissions().into_lists();
        assert_eq!(
            allow,
            vec![dch_tui::PermissionRule::PathGlob {
                pattern: "crates/**".to_string()
            }],
            "a v2 file loads wholesale into the allow list"
        );
        assert!(deny.is_empty(), "a v2 file has no deny list");
        let oldest = serde_json::json!({
            "format": "dch.permissions.v1",
            "prompts": ["cargo build --workspace"],
        });
        std::fs::write(&path, oldest.to_string()).expect("the oldest sibling writes");
        let (allow, deny) = saver(dir.path(), id).load_permissions().into_lists();
        assert!(
            allow.is_empty() && deny.is_empty(),
            "the prompt-string shape carries no rules — asking again"
        );
    }

    #[test]
    fn an_unknown_or_broken_permissions_file_fails_the_restore_closed() {
        // The format tag's boundary: a file a future version wrote (a
        // tag this build never heard of) and a file that is not JSON at
        // all are both damage, not emptiness — never a load error,
        // never a misread rule, and never a quiet empty memory that
        // would run, under `auto`, the work a damaged file's denies
        // had banned. The verdict is `Damaged`; the lists are empty
        // and the caller owes the blocking posture. The known
        // spellings (v1, v2, v3, the oldest prompt-string shape) are
        // pinned by the round-trip test beside this one; these are the
        // two unknown cells that round-trip cannot reach.
        let dir = tempfile::tempdir().expect("session tempdir");
        let id = Uuid::new_v4();
        let path = dir.path().join(id.to_string()).join("permissions.json");
        std::fs::create_dir_all(path.parent().expect("the parent exists"))
            .expect("the session dir creates");

        let future = serde_json::json!({
            "format": "dch.permissions.v9",
            "allow": [{ "rule": "tool", "tool": "Write" }],
            "deny": [{ "rule": "tool", "tool": "WebFetch" }],
        });
        std::fs::write(&path, future.to_string()).expect("the future sibling writes");
        let restored = saver(dir.path(), id).load_permissions();
        assert_eq!(
            restored,
            PermissionsRestore::Damaged,
            "an unknown format tag never loads as rules: {restored:?}"
        );
        assert!(restored.into_lists().0.is_empty(), "damage adopts nothing");

        std::fs::write(&path, "not json at all").expect("the broken sibling writes");
        assert_eq!(
            saver(dir.path(), id).load_permissions(),
            PermissionsRestore::Damaged,
            "an unparseable file fails the restore closed"
        );
    }

    #[test]
    fn a_damaged_sibling_fails_the_restore_closed_not_empty() {
        // The reviewer's case, pinned at the loader: a session that
        // saved a deny — under `auto`, its only standing refusal — and
        // then truncated its sibling does not come back as a quiet
        // empty memory the way it once did. The restore is `Damaged`:
        // no lists, and the caller (pinned on the driver side) blocks
        // side-effecting calls until the memory is re-answered. The
        // intact sibling still carries the deny exactly as saved.
        let dir = tempfile::tempdir().expect("session tempdir");
        let id = Uuid::new_v4();
        let session = saver(dir.path(), id);
        let deny = vec![dch_tui::PermissionRule::ShellPrefix {
            prefix: "cargo publish".to_string(),
        }];
        session
            .save_permissions(&[], &deny, false)
            .expect("the deny saves");
        assert_eq!(
            session.load_permissions(),
            PermissionsRestore::Restored {
                allow: Vec::new(),
                deny,
                damage_standing: false,
            },
            "the intact sibling carries the deny"
        );
        let path = dir.path().join(id.to_string()).join("permissions.json");
        let intact = std::fs::read_to_string(&path).expect("the sibling reads");
        let cut = intact.len().saturating_sub(3);
        let truncated = intact.get(..cut).unwrap_or("");
        std::fs::write(&path, truncated).expect("the truncated sibling writes");
        assert_eq!(
            session.load_permissions(),
            PermissionsRestore::Damaged,
            "a truncated sibling fails the restore closed — the deny is not silently gone"
        );
    }

    #[test]
    fn a_standing_damage_marker_round_trips_and_re_arms_the_verdict() {
        // The marker's whole journey: a session whose restore failed
        // closed re-answers questions and saves — the file carries its
        // re-answers *and* the marker — and the next load restores the
        // lists with the marker standing, so the launch re-arms the
        // fail-closed instead of reading the replaced lists as a
        // recovery. A pre-marker file (no field at all) reads healthy,
        // as the sessions that wrote it were.
        let dir = tempfile::tempdir().expect("session tempdir");
        let id = Uuid::new_v4();
        let session = saver(dir.path(), id);
        let reanswers = vec![dch_tui::PermissionRule::Tool {
            tool: "Read".to_string(),
        }];
        session
            .save_permissions(&reanswers, &[], true)
            .expect("the damaged session's save lands");
        assert_eq!(
            session.load_permissions(),
            PermissionsRestore::Restored {
                allow: reanswers.clone(),
                deny: Vec::new(),
                damage_standing: true,
            },
            "the re-answers restore, and the marker stands beside them"
        );
        assert!(
            session.load_permissions().damage_stands(),
            "the hosts' one question answers yes — the fail-closed re-arms"
        );
        let raw = std::fs::read_to_string(dir.path().join(id.to_string()).join("permissions.json"))
            .expect("the sibling reads");
        assert!(
            raw.contains("\"damaged\":true"),
            "the marker is on disk in its own spelling: {raw}"
        );
        // The repair's save writes a healthy file.
        session
            .save_permissions(&reanswers, &[], false)
            .expect("the repaired session's save lands");
        assert_eq!(
            session.load_permissions(),
            PermissionsRestore::Restored {
                allow: reanswers,
                deny: Vec::new(),
                damage_standing: false,
            },
            "after the repair the same lists read healthy"
        );
        // A pre-marker file — no field at all — is a healthy session.
        let legacy = serde_json::json!({
            "format": "dch.permissions.v1",
            "allow": [],
            "deny": [],
        });
        std::fs::write(
            dir.path().join(id.to_string()).join("permissions.json"),
            legacy.to_string(),
        )
        .expect("the legacy sibling writes");
        assert!(
            !session.load_permissions().damage_stands(),
            "a file a pre-marker build wrote reads healthy, as it was"
        );
    }

    #[test]
    fn a_chosen_identity_keeps_the_root_and_records_the_given_model() {
        // A rotated save target keeps the root it had — a throwaway test
        // dir stays throwaway — and takes both halves of its identity
        // from the caller: the id the fresh session writes under, and
        // the model the loop actually runs when the rotation happens.
        // The recorded workdir survives the same move: it names where
        // the conversation ran, and a rotation is a new session of the
        // same work, not a move to a new tree.
        let dir = std::path::Path::new("/tmp/dch-session-test");
        let workdir = std::path::Path::new("/tmp/dch-session-workdir");
        let original = saver(dir, Uuid::new_v4()).with_workdir(workdir);
        let chosen = Uuid::new_v4();

        let fresh = original.with_identity(chosen, "switched-model".to_string());

        assert_eq!(
            fresh.session_id(),
            chosen,
            "the new saver writes under the id the caller chose"
        );
        assert_eq!(fresh.base_dir, original.base_dir, "same root");
        assert_eq!(
            fresh.workdir,
            Some(workdir.display().to_string()),
            "the rotation keeps the recorded workdir"
        );
        assert_eq!(
            fresh.model, "switched-model",
            "the provenance is the loop's current model, not the ended session's"
        );
    }

    /// Load through the path-injectable core so tests never read the
    /// real sessions root.
    fn load(dir: &std::path::Path, id: Uuid) -> Result<Vec<TuiMessage>, SessionError> {
        Ok(load_envelope(&dir.join(id.to_string()).join("session.json"), id, dir)?.messages)
    }

    fn user_row(text: &str) -> TuiMessage {
        TuiMessage::User {
            text: text.to_string(),
            timestamp: chrono::Utc::now(),
            steered: false,
            unsent: false,
        }
    }

    fn sample_messages() -> Vec<TuiMessage> {
        let now = chrono::Utc::now();
        vec![
            TuiMessage::User {
                text: "fix the leak".to_string(),
                timestamp: now,
                steered: false,
                unsent: false,
            },
            TuiMessage::Assistant {
                blocks: vec![
                    ContentBlock::Text {
                        text: "reading first".to_string(),
                    },
                    ContentBlock::Tool {
                        call_id: String::new(),
                        name: "Read".to_string(),
                        input_preview: "a.rs".to_string(),
                        success: true,
                        elapsed_secs: 0.25,
                        output_preview: "…".to_string(),
                        retained_input: String::new(),
                    },
                    ContentBlock::Text {
                        text: "done".to_string(),
                    },
                ],
                timestamp: now,
                duration_ms: Some(900),
            },
            TuiMessage::System {
                text: "resumed".to_string(),
                timestamp: now,
            },
            TuiMessage::Error {
                text: "boom".to_string(),
                timestamp: now,
            },
        ]
    }

    /// Write an envelope with a controlled save stamp, bypassing
    /// `save`'s `Utc::now()`.
    ///
    /// The fixture the saver pins start from: a document on disk stamped as
    /// the test names, over the default settings, for a saver to read back
    /// as the file's own — [`write_envelope_with`] for one under other
    /// settings.
    fn write_envelope(
        dir: &std::path::Path,
        id: Uuid,
        saved_at: chrono::DateTime<chrono::Utc>,
        messages: &[TuiMessage],
    ) {
        write_envelope_with(
            dir,
            id,
            saved_at,
            messages,
            dch_config::SessionOverlay::new(),
            None,
        );
    }

    /// [`write_envelope`] under the given overlay and permission mode: the
    /// document a launch hands a saver its settings from.
    ///
    /// The pins over two instances build each saver from the block this
    /// wrote, settled, and move one setting on one of them.
    fn write_envelope_with(
        dir: &std::path::Path,
        id: Uuid,
        saved_at: chrono::DateTime<chrono::Utc>,
        messages: &[TuiMessage],
        overlay: dch_config::SessionOverlay,
        permission_mode: Option<dch_config::PermissionMode>,
    ) {
        write_document(
            dir,
            id,
            saved_at,
            messages,
            overlay,
            permission_mode,
            Vec::new(),
        );
    }

    /// A second saver publishing `rows` under `saved_at`, moving the document.
    ///
    /// The other instance's write, as a stalled save's check reads it: each
    /// call lands a newer stamp than the last, so a save checking twice
    /// finds the document moved both times.
    fn second_saver_writes(
        dir: &std::path::Path,
        id: Uuid,
        rows: &[TuiMessage],
        saved_at: chrono::DateTime<chrono::Utc>,
    ) {
        saver(dir, id)
            .save_at(rows, SessionTokens::default(), saved_at)
            .expect("the second saver's publish lands");
    }

    /// [`write_envelope_with`] under a recall too: the whole document as a
    /// launch reads it, settings and prompts both.
    ///
    /// The two-instance pins start one saver from it settled, so what
    /// moves afterwards is the only thing its first save writes.
    fn write_document(
        dir: &std::path::Path,
        id: Uuid,
        saved_at: chrono::DateTime<chrono::Utc>,
        messages: &[TuiMessage],
        overlay: dch_config::SessionOverlay,
        permission_mode: Option<dch_config::PermissionMode>,
        recall: Vec<String>,
    ) {
        let stored = StoredSession {
            format: FORMAT.to_string(),
            session_id: id,
            model: "test-model".to_string(),
            saved_at,
            messages: messages.to_vec(),
            tokens: SessionTokens::default(),
            workdir: None,
            title: None,
            naming_subject: None,
            permission_mode,
            config: overlay,
            history: recall,
            defaults_hash: None,
            publication: 0,
        };
        let path = dir.join(id.to_string()).join("session.json");
        std::fs::create_dir_all(path.parent().expect("the session dir")).expect("mkdir");
        let json = serde_json::to_string_pretty(&stored).expect("serialize");
        std::fs::write(path, json).expect("write the envelope");
    }

    fn stamp(seconds: u32) -> chrono::DateTime<chrono::Utc> {
        chrono::DateTime::parse_from_rfc3339(&format!("2026-09-16T12:{seconds:02}:00Z"))
            .expect("a fixed stamp")
            .with_timezone(&chrono::Utc)
    }

    #[test]
    fn a_first_publish_applies_the_record_it_captured_over_its_fallback() {
        // The worker pins the opening publish, and the TUI accepts
        // `theme=nord` on the shared record before the publish takes its
        // snapshot. No file stands, so the publish writes its fallback —
        // the saver's own block — under the captured record, and the first
        // file carries the theme; a mark set after the snapshot survives
        // the publish and lands with the next save.
        let dir = tempfile::tempdir().expect("tempdir");
        let id = Uuid::new_v4();
        let rows = sample_messages();
        let pinned = saver(dir.path(), id).settled();
        let mut nord = dch_config::SessionOverlay::new();
        nord.set("display.theme", toml::Value::String("nord".to_string()));
        let _live = pinned
            .with_identity(id, "test-model".to_string())
            .with_overlay(nord.clone());
        let for_hook = pinned.with_identity(id, "test-model".to_string());
        let after = std::sync::Arc::new(std::sync::Mutex::new(None));
        let slot = std::sync::Arc::clone(&after);
        PUBLISH_SNAPSHOTTED.with(|hook| {
            *hook.borrow_mut() = Some(Box::new(move || {
                let marked = for_hook.with_title(Some("the in-flight title".to_string()));
                *slot
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(marked);
            }));
        });
        pinned
            .save_at(&rows, SessionTokens::default(), stamp(20))
            .expect("the opening publish lands");
        let path = dir.path().join(id.to_string()).join("session.json");
        let held = load_envelope(&path, id, dir.path()).expect("the first file");
        assert_eq!(
            held.config.get("display.theme"),
            Some(&toml::Value::String("nord".to_string())),
            "the captured record over the fallback: the first file carries the theme"
        );
        assert!(held.title.is_none(), "and not the mark after the snapshot");
        let after = after
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
            .expect("marked after the snapshot");
        assert!(
            after.rewrite_metadata().expect("the in-flight save lands"),
            "the file stood"
        );
        let held = load_envelope(&path, id, dir.path()).expect("the file");
        assert_eq!(
            held.title.as_deref(),
            Some("the in-flight title"),
            "the later mark stood pending and lands with its own save"
        );
    }

    #[test]
    fn a_prompt_re_sent_after_another_is_kept_by_its_occurrence() {
        // The composer keeps `A, B, A` — consecutive duplicates collapse, a
        // re-sending after another prompt does not — and a publish over a
        // file that holds `A` keeps it too: each addition lands to its
        // occurrence, the second `A` as the file's second. A saver re-loaded
        // from the file adds nothing of an unchanged list, and an older
        // envelope's replayed `A` adds nothing over a file that holds it.
        let dir = tempfile::tempdir().expect("tempdir");
        let id = Uuid::new_v4();
        let rows = sample_messages();
        let path = dir.path().join(id.to_string()).join("session.json");
        let first = saver(dir.path(), id)
            .settled()
            .with_history(vec!["A".to_string()]);
        first
            .save_at(&rows, SessionTokens::default(), stamp(20))
            .expect("the first publish lands");
        first
            .with_history(vec!["A".to_string(), "B".to_string(), "A".to_string()])
            .save_at(&rows, SessionTokens::default(), stamp(30))
            .expect("the publish over the file lands");
        let held = load_envelope(&path, id, dir.path()).expect("the file");
        assert_eq!(
            held.history,
            vec!["A".to_string(), "B".to_string(), "A".to_string()],
            "the re-sent prompt stands as the latest, by its occurrence"
        );
        let reloaded = saver(dir.path(), id).with_history(held.history).settled();
        reloaded
            .save_at(&rows, SessionTokens::default(), stamp(40))
            .expect("the publish lands");
        let held = load_envelope(&path, id, dir.path()).expect("the file");
        assert_eq!(
            held.history,
            vec!["A".to_string(), "B".to_string(), "A".to_string()],
            "an unchanged list adds nothing"
        );
        let older = saver(dir.path(), id)
            .settled()
            .with_history(vec!["A".to_string()]);
        older
            .save_at(&rows, SessionTokens::default(), stamp(50))
            .expect("the older envelope lands");
        let held = load_envelope(&path, id, dir.path()).expect("the file");
        assert_eq!(
            held.history,
            vec!["A".to_string(), "B".to_string(), "A".to_string()],
            "and its replayed first occurrence adds nothing over a file that holds it"
        );
    }

    #[test]
    fn a_copy_s_own_later_mark_survives_the_original_s_later_acknowledgement() {
        // The active write's saver and its restamped copy number their marks
        // on counters that run on from the same figure: the copy's standing
        // mark and the original's next theme mark can carry the same
        // revision. Only the marks the copy was taken through may be settled
        // by the original's line — the copied ones — and the copy's own
        // later mark stands through the original's acknowledgement of an
        // equal revision, so the copy's save writes its title and never
        // re-applies the landed theme.
        let dir = tempfile::tempdir().expect("tempdir");
        let id = Uuid::new_v4();
        let rows = sample_messages();
        write_envelope(dir.path(), id, stamp(10), &rows[..1]);
        let path = dir.path().join(id.to_string()).join("session.json");
        let mut nord = dch_config::SessionOverlay::new();
        nord.set("display.theme", toml::Value::String("nord".to_string()));
        let active = saver(dir.path(), id).settled().with_overlay(nord.clone());
        let copy = saver(dir.path(), id)
            .settled()
            .with_pending_of(&active)
            .with_title(Some("the copy's own".to_string()));
        let mut gruvbox = nord.clone();
        gruvbox.set("display.theme", toml::Value::String("gruvbox".to_string()));
        assert!(
            active
                .with_overlay(gruvbox)
                .rewrite_metadata()
                .expect("the original's later write lands"),
            "the file stood"
        );
        assert!(
            copy.rewrite_metadata().expect("the copy's save lands"),
            "the file stood"
        );
        let held = load_envelope(&path, id, dir.path()).expect("the file");
        assert_eq!(
            held.config.get("display.theme"),
            Some(&toml::Value::String("gruvbox".to_string())),
            "the landed theme is not re-applied under an equal revision"
        );
        assert_eq!(
            held.title.as_deref(),
            Some("the copy's own"),
            "and the copy's own later mark survives the original's acknowledgement"
        );
    }

    #[test]
    fn a_lingering_copy_does_not_resurrect_a_prompt_the_cap_evicted() {
        // A queued save carries `P` as its addition; the active write lands
        // it into a full file, and another writer — an older build's
        // whole-list save, a hand edit — then replaces the file's recall
        // with a list that never held `P`. The
        // copy taken before the active write still holds `(P, 1)`, and by
        // text count alone the file would look never to have held `P`: the
        // copy's save reads the line's acknowledgement instead, finds its
        // mark landed, and writes nothing — the prompt is not restored as
        // the newest.
        let dir = tempfile::tempdir().expect("tempdir");
        let id = Uuid::new_v4();
        let rows = sample_messages();
        let cap = dch_tui::InputHistory::max_entries();
        let full: Vec<String> = (0..cap).map(|n| format!("prompt {n}")).collect();
        write_document(
            dir.path(),
            id,
            stamp(10),
            &rows[..1],
            dch_config::SessionOverlay::new(),
            None,
            full.clone(),
        );
        let path = dir.path().join(id.to_string()).join("session.json");
        let mut with_p = full.clone();
        with_p.push("P".to_string());
        let active = saver(dir.path(), id)
            .with_history(full)
            .settled()
            .with_history(with_p);
        let copy = saver(dir.path(), id).settled().with_pending_of(&active);
        assert!(
            active.rewrite_metadata().expect("the active write lands"),
            "the file stood"
        );
        let held = load_envelope(&path, id, dir.path()).expect("the file");
        assert_eq!(held.history.len(), cap, "the file is capped after P lands");
        assert_eq!(
            held.history.last().map(String::as_str),
            Some("P"),
            "with P the newest"
        );
        let later: Vec<String> = (0..cap).map(|n| format!("later prompt {n}")).collect();
        write_document(
            dir.path(),
            id,
            stamp(20),
            &rows[..1],
            dch_config::SessionOverlay::new(),
            None,
            later.clone(),
        );
        let held = load_envelope(&path, id, dir.path()).expect("the file");
        assert!(
            !held.history.iter().any(|entry| entry == "P"),
            "another instance's list replaced the file's, and never held P: {:?}",
            held.history.last()
        );
        assert!(
            copy.rewrite_metadata().expect("the copy's save lands"),
            "the file stood"
        );
        let held = load_envelope(&path, id, dir.path()).expect("the file");
        assert_eq!(
            held.history, later,
            "the copy's mark was landed by the active write: nothing is re-added, P not restored as the newest"
        );
    }

    #[test]
    fn a_copy_of_a_copy_keeps_the_cap_that_protects_its_source_s_own_marks() {
        // A copy is taken through revision 1 and marks a standing override
        // of its own at revision 2; a second resume copies it. The nested
        // copy keeps the inherited cap of 1, not its source's current
        // revision: when the ancestor's line acknowledges 2 with an
        // unrelated change, the standing marks — the source's own, above
        // the cap — stand on the nested copy, and its save writes them.
        let dir = tempfile::tempdir().expect("tempdir");
        let id = Uuid::new_v4();
        let rows = sample_messages();
        write_envelope(dir.path(), id, stamp(10), &rows[..1]);
        let path = dir.path().join(id.to_string()).join("session.json");
        let mut nord = dch_config::SessionOverlay::new();
        nord.set("display.theme", toml::Value::String("nord".to_string()));
        let ancestor = saver(dir.path(), id).settled().with_overlay(nord);
        let first = saver(dir.path(), id).settled().with_pending_of(&ancestor);
        let mut flagged = dch_config::SessionOverlay::new();
        flagged.set(
            "runner.permission_mode",
            toml::Value::String(dch_config::PermissionMode::ReadOnly.as_str().to_string()),
        );
        let first = first.with_standing_override(dch_config::PermissionMode::ReadOnly, &flagged);
        let nested = saver(dir.path(), id).settled().with_pending_of(&first);
        let mut other = dch_config::SessionOverlay::new();
        other.set("runner.max_turns", toml::Value::Integer(9));
        assert!(
            ancestor
                .with_overlay(other)
                .rewrite_metadata()
                .expect("the ancestor's later write lands an unrelated change"),
            "the file stood"
        );
        assert!(
            nested
                .rewrite_metadata()
                .expect("the nested copy's save lands"),
            "the file stood"
        );
        let held = load_envelope(&path, id, dir.path()).expect("the file");
        assert_eq!(
            held.permission_mode,
            Some(dch_config::PermissionMode::ReadOnly),
            "the standing marks stand on the nested copy through the ancestor's acknowledgement of an equal revision"
        );
        assert_eq!(
            held.config.get("runner.permission_mode"),
            Some(&toml::Value::String("read_only".to_string())),
            "and the overlay entry with them"
        );
    }

    #[test]
    fn a_rebound_copy_takes_the_queued_additions_by_occurrence_not_wholesale() {
        // A queued save carries history `[A, B]` with `A, B` as the
        // additions it gained; the resume already adopted `[A, B]`. The
        // copy carries the additions by occurrence — the resumed list
        // holds the first `A` and the first `B`, so neither is appended
        // again — and a genuine re-submission, the second `A`, is: a copy
        // of `[A, B]` under `[A, B, A]`'s marks reads `[A, B, A]`.
        let dir = tempfile::tempdir().expect("tempdir");
        let id = Uuid::new_v4();
        let queued = saver(dir.path(), id)
            .settled()
            .with_history(vec!["A".to_string(), "B".to_string()]);
        let resumed = saver(dir.path(), id)
            .with_history(vec!["A".to_string(), "B".to_string()])
            .settled();
        let copy = resumed.with_pending_of(&queued);
        assert_eq!(
            copy.history(),
            ["A", "B"],
            "the adopted list, not the additions appended again"
        );
        let queued = queued.with_history(vec!["A".to_string(), "B".to_string(), "A".to_string()]);
        let copy = resumed.with_pending_of(&queued);
        assert_eq!(
            copy.history(),
            ["A", "B", "A"],
            "the re-sent prompt kept, by its occurrence"
        );
    }

    #[test]
    fn the_written_recall_is_capped_at_the_editor_s_figure_oldest_first() {
        // The file holds the editor's full list; the composer evicts the
        // oldest and the operator prompts once more. The save merges the
        // file's list with the new prompt and writes it back cut to the
        // editor's cap, the evicted prompt gone — a publish and a settings
        // save alike — where an uncapped merge would rewrite the evicted
        // prompt with every later one after it.
        let dir = tempfile::tempdir().expect("tempdir");
        let id = Uuid::new_v4();
        let rows = sample_messages();
        let cap = dch_tui::InputHistory::max_entries();
        let full: Vec<String> = (0..cap).map(|n| format!("prompt {n}")).collect();
        write_document(
            dir.path(),
            id,
            stamp(10),
            &rows[..1],
            dch_config::SessionOverlay::new(),
            None,
            full.clone(),
        );
        let path = dir.path().join(id.to_string()).join("session.json");
        let mut grown = full.clone();
        grown.remove(0);
        grown.push("prompt the latest".to_string());
        let latest = grown.last().cloned().expect("a latest prompt");
        let live = saver(dir.path(), id)
            .with_history(full.clone())
            .settled()
            .with_history(grown);
        live.save_at(&rows, SessionTokens::default(), stamp(20))
            .expect("the publish lands");
        let held = load_envelope(&path, id, dir.path()).expect("the file");
        assert_eq!(held.history.len(), cap, "cut to the editor's cap");
        assert_eq!(held.history.first(), full[1..].first(), "the oldest gone");
        assert_eq!(held.history.last(), Some(&latest), "and the latest in");
        let mut again = held.history;
        again.remove(0);
        again.push("prompt after that".to_string());
        assert!(
            live.with_history(again.clone())
                .rewrite_metadata()
                .expect("the settings save lands"),
            "the file stood"
        );
        let held = load_envelope(&path, id, dir.path()).expect("the file");
        assert_eq!(held.history, again, "a settings save caps it the same");
        let other = Uuid::new_v4();
        write_document(
            dir.path(),
            other,
            stamp(10),
            &rows[..1],
            dch_config::SessionOverlay::new(),
            None,
            vec!["x".to_string(), "y".to_string()],
        );
        let other_path = dir.path().join(other.to_string()).join("session.json");
        assert!(
            saver(dir.path(), other)
                .settled()
                .with_history(vec!["x".to_string(), "y".to_string(), "one".to_string(),])
                .rewrite_metadata()
                .expect("the save lands"),
            "the file stood"
        );
        let held = load_envelope(&other_path, other, dir.path()).expect("the file");
        assert_eq!(
            held.history,
            vec!["x".to_string(), "y".to_string(), "one".to_string()],
            "a file under the cap is changed only by the addition, never by the cut"
        );
    }

    #[test]
    fn a_detached_copy_writes_only_what_the_write_it_rode_did_not_land() {
        // A resume restamps an active settings save: the copy carries the
        // save's marks, and the active write lands and acknowledges in the
        // original. The copy's own save reads the line's acknowledgement
        // and drops the marks already written — another instance's `gruvbox`,
        // set in between, stands — where a copy without provenance would
        // put `nord` back over it. When the active write fails, nothing is
        // acknowledged, and the copy's save writes `nord`.
        let dir = tempfile::tempdir().expect("tempdir");
        let id = Uuid::new_v4();
        let rows = sample_messages();
        write_envelope(dir.path(), id, stamp(10), &rows[..1]);
        let path = dir.path().join(id.to_string()).join("session.json");
        let mut nord = dch_config::SessionOverlay::new();
        nord.set("display.theme", toml::Value::String("nord".to_string()));
        let active = saver(dir.path(), id).settled().with_overlay(nord.clone());
        let copy = saver(dir.path(), id).settled().with_pending_of(&active);
        assert!(
            active.rewrite_metadata().expect("the active write lands"),
            "the file stood"
        );
        let mut gruvbox = dch_config::SessionOverlay::new();
        gruvbox.set("display.theme", toml::Value::String("gruvbox".to_string()));
        assert!(
            saver(dir.path(), id)
                .settled()
                .with_overlay(gruvbox)
                .rewrite_metadata()
                .expect("the other instance lands"),
            "the file stood"
        );
        assert!(
            copy.rewrite_metadata().expect("the copy's save lands"),
            "the file stood"
        );
        let held = load_envelope(&path, id, dir.path()).expect("the file");
        assert_eq!(
            held.config.get("display.theme"),
            Some(&toml::Value::String("gruvbox".to_string())),
            "the copy drops the mark the active write landed: the other's value stands"
        );

        let active = saver(dir.path(), id).settled().with_overlay(nord.clone());
        let copy = saver(dir.path(), id).settled().with_pending_of(&active);
        let moves = std::cell::Cell::new(0u32);
        let current = || {
            let call = moves.get().saturating_add(1);
            moves.set(call);
            second_saver_writes(dir.path(), id, &rows, stamp(20 + call));
            load_envelope(&path, id, dir.path())
        };
        let read = load_envelope(&path, id, dir.path()).expect("the document as read");
        assert!(
            matches!(
                active.write_metadata(&read, &current),
                Err(SessionError::Moved(_))
            ),
            "the active write fails on a document that moved twice"
        );
        assert!(
            copy.rewrite_metadata().expect("the copy's save lands"),
            "the file stood"
        );
        let held = load_envelope(&path, id, dir.path()).expect("the file");
        assert_eq!(
            held.config.get("display.theme"),
            Some(&toml::Value::String("nord".to_string())),
            "nothing was acknowledged: the copy writes the mark the failed write carried"
        );
    }

    #[test]
    fn a_standing_override_marks_the_mode_and_its_entry_and_nothing_else() {
        // A `--permission-mode` flag over a resumed document: marked as the
        // launch's own change — the mode and the overlay entry it resolves to —
        // so the first publish writes them over the document's, and the
        // document's other settings, its title and theme, stand as they were.
        let dir = tempfile::tempdir().expect("tempdir");
        let id = Uuid::new_v4();
        let rows = sample_messages();
        let mut saved = dch_config::SessionOverlay::new();
        saved.set("display.theme", toml::Value::String("dark".to_string()));
        saved.set(
            "runner.permission_mode",
            toml::Value::String(dch_config::PermissionMode::Auto.as_str().to_string()),
        );
        write_envelope_with(dir.path(), id, stamp(10), &rows[..1], saved.clone(), None);
        let path = dir.path().join(id.to_string()).join("session.json");
        let mut flagged = saved.clone();
        flagged.set(
            "runner.permission_mode",
            toml::Value::String(dch_config::PermissionMode::ReadOnly.as_str().to_string()),
        );
        let launched = saver(dir.path(), id)
            .with_title(Some("the document's title".to_string()))
            .with_overlay(flagged.clone())
            .settled()
            .with_standing_override(dch_config::PermissionMode::ReadOnly, &flagged);
        assert!(
            launched.rewrite_metadata().expect("the save lands"),
            "the file stood"
        );
        let held = load_envelope(&path, id, dir.path()).expect("the file");
        assert_eq!(
            held.permission_mode,
            Some(dch_config::PermissionMode::ReadOnly),
            "the flag's mode is written over the document's"
        );
        assert_eq!(
            held.config.get("runner.permission_mode"),
            Some(&toml::Value::String("read_only".to_string())),
            "and the overlay entry it resolves to"
        );
        assert_eq!(
            held.title.as_deref(),
            None,
            "and no unrelated field: the document's title stands, not the saver's"
        );
        assert_eq!(
            held.config.get("display.theme"),
            Some(&toml::Value::String("dark".to_string())),
            "nor its theme"
        );
    }

    #[test]
    fn a_carry_takes_the_slots_the_record_leaves_unmarked_and_none_it_marks() {
        // A queued entry's saver marks its title and its model; the saver
        // that replaces it marks a title of its own. The carry takes the
        // model and leaves the title — the live record's own word stands
        // where both mark the same slot — each carried mark at the live
        // record's own revision, and the copy's record left as it stands.
        let dir = tempfile::tempdir().expect("tempdir");
        let id = Uuid::new_v4();
        let queued = saver(dir.path(), id)
            .with_title(Some("queued".to_string()))
            .with_identity(id, "queued-model".to_string());
        let live = saver(dir.path(), id).with_title(Some("later".to_string()));
        let copy = saver(dir.path(), id).settled().with_pending_of(&queued);
        live.carry_pending_of(&copy);
        assert!(copy.has_pending(), "the copy's record is left as it stands");
        live.save_at(&sample_messages()[..1], SessionTokens::default(), stamp(20))
            .expect("the live save lands");
        let path = dir.path().join(id.to_string()).join("session.json");
        let held = load_envelope(&path, id, dir.path()).expect("the file");
        assert_eq!(
            held.model, "queued-model",
            "the slot the live record left unmarked is carried"
        );
        assert_eq!(
            held.title.as_deref(),
            Some("later"),
            "the live record's own word stands where both mark the slot"
        );
        assert!(
            !live.has_pending(),
            "the carried marks were the live record's own by the time it wrote"
        );
    }

    #[test]
    fn a_carry_from_a_shared_record_does_not_bring_back_what_a_write_landed_meanwhile() {
        // A live saver marks `nord`, and an envelope is pinned from a saver
        // sharing its record. The envelope's write lands — `nord` on disk,
        // acknowledged on the shared record — another instance saves
        // `gruvbox`, and a commit's carry from the envelope precedes its
        // save. The carry takes nothing from a record the saver shares, so
        // the commit's save leaves `gruvbox`: where a snapshot is taken at
        // all, the pin's hook lands the envelope's write between it and the
        // merge, and a mark the write landed must not come back from the
        // snapshot; a carry from a shared record takes none, and the write is
        // landed after it.
        let dir = tempfile::tempdir().expect("tempdir");
        let id = Uuid::new_v4();
        let rows = sample_messages();
        let mut dark = dch_config::SessionOverlay::new();
        dark.set("display.theme", toml::Value::String("dark".to_string()));
        write_envelope_with(dir.path(), id, stamp(10), &rows[..1], dark, None);
        let path = dir.path().join(id.to_string()).join("session.json");
        let mut nord = dch_config::SessionOverlay::new();
        nord.set("display.theme", toml::Value::String("nord".to_string()));
        let live = saver(dir.path(), id).with_overlay(nord);
        let queued = live.with_identity(id, "test-model".to_string());
        let landed = std::rc::Rc::new(std::cell::Cell::new(false));
        {
            let for_hook = queued.with_identity(id, "test-model".to_string());
            let landed = std::rc::Rc::clone(&landed);
            CARRY_SNAPSHOTTED.with(|hook| {
                *hook.borrow_mut() = Some(Box::new(move || {
                    assert!(
                        for_hook
                            .rewrite_metadata()
                            .expect("the envelope's write lands"),
                        "the file stood"
                    );
                    landed.set(true);
                }));
            });
        }
        live.carry_pending_of(&queued);
        if !landed.get() {
            assert!(
                queued
                    .rewrite_metadata()
                    .expect("the envelope's write lands"),
                "the file stood"
            );
        }
        let mut gruvbox = dch_config::SessionOverlay::new();
        gruvbox.set("display.theme", toml::Value::String("gruvbox".to_string()));
        let other = saver(dir.path(), id).with_overlay(gruvbox);
        assert!(
            other
                .rewrite_metadata()
                .expect("another instance's save lands"),
            "the file stood"
        );
        assert!(
            live.rewrite_metadata().expect("the commit's save lands"),
            "the file stood"
        );
        let held = load_envelope(&path, id, dir.path()).expect("the file");
        assert_eq!(
            held.config.get("display.theme"),
            Some(&toml::Value::String("gruvbox".to_string())),
            "the landed nord is not re-marked from a stale snapshot: another instance's theme stands"
        );
    }

    #[test]
    fn a_standing_settle_forgets_the_two_standing_marks_and_nothing_below_them() {
        // A resume's saver marks a refused path removed, the standing
        // override above it, and a commit above that. Settled through the
        // standing marks' revision, the mode and its entry go; the removal
        // below and the commit above stand, and the mode the saver runs
        // under does not move.
        let dir = tempfile::tempdir().expect("tempdir");
        let id = Uuid::new_v4();
        let overlay = dch_config::SessionOverlay::new();
        let saver = saver(dir.path(), id)
            .settled()
            .with_overlay_entries_removed(&[(
                vec!["runner".to_string(), "max_turns".to_string()],
                toml::Value::String("not-a-number".to_string()),
            )])
            .with_standing_override(dch_config::PermissionMode::ReadOnly, &overlay)
            .with_title(Some("the later commit".to_string()));
        let through = saver
            .mode_marked_at()
            .expect("the standing marks are marked");
        assert_eq!(
            through, 2,
            "the removal below, the standing marks, the commit above"
        );
        saver.settle_standing(through);
        let record = saver.record();
        assert!(
            record.mode.is_none()
                && !record
                    .overlay
                    .keys()
                    .any(|keys| keys.as_slice() == ["runner", "permission_mode"]),
            "the two standing marks go as written"
        );
        assert!(
            record
                .overlay
                .keys()
                .any(|keys| keys.as_slice() == ["runner", "max_turns"])
                && record.title.is_some(),
            "the removal below and the commit above stand"
        );
        assert_eq!(
            saver.permission_mode(),
            Some(dch_config::PermissionMode::ReadOnly),
            "and the mode the saver runs under does not move"
        );
    }

    #[test]
    fn a_refused_entry_s_removal_spares_a_valid_value_another_instance_put_at_the_key() {
        // A resume dropped the saved layer's preset selection — today's
        // defaults refuse that preset — and marks it removed on its value.
        // Before the cleanup write lands, another instance selects a preset
        // the defaults accept, at the same key. The removal is the refused
        // entry's, not the key's: the file keeps the valid selection, and
        // the refused value is gone with the write that carried it.
        let dir = tempfile::tempdir().expect("tempdir");
        let id = Uuid::new_v4();
        let rows = sample_messages();
        let mut saved = dch_config::SessionOverlay::new();
        saved.set(
            "permissions.preset",
            toml::Value::String("gone".to_string()),
        );
        saved.set("display.theme", toml::Value::String("dark".to_string()));
        saver(dir.path(), id)
            .with_overlay(saved.clone())
            .save_at(&rows[..1], SessionTokens::default(), stamp(10))
            .expect("the file stands with the refused selection");
        let path = dir.path().join(id.to_string()).join("session.json");
        let mut adopted = saved;
        adopted.remove("permissions.preset");
        let resumed = saver(dir.path(), id)
            .with_overlay(adopted)
            .settled()
            .with_overlay_entries_removed(&[(
                vec!["permissions".to_string(), "preset".to_string()],
                toml::Value::String("gone".to_string()),
            )]);
        let mut valid = dch_config::SessionOverlay::new();
        valid.set(
            "permissions.preset",
            toml::Value::String("work".to_string()),
        );
        let other = saver(dir.path(), id).with_overlay(valid);
        assert!(
            other
                .rewrite_metadata()
                .expect("another instance's save lands"),
            "the file stood"
        );
        assert!(
            resumed.rewrite_metadata().expect("the cleanup write lands"),
            "the file stood"
        );
        let held = load_envelope(&path, id, dir.path()).expect("the file");
        assert_eq!(
            held.config.get("permissions.preset"),
            Some(&toml::Value::String("work".to_string())),
            "the removal takes the refused value alone: a valid selection at the key stands"
        );
    }

    #[test]
    fn a_refused_quoted_key_leaves_by_its_own_keys_and_not_the_path_it_spells() {
        // A saved layer states the literal key `"permissions.preset"` — the
        // operator's territory, refused by the trust boundary as the one key
        // it is — beside the nested `permissions.preset` selector, the
        // session's to carry, both holding the same value. The cleanup is
        // marked on the refused key's own keys, so the write takes the
        // literal out and the selector stands. The two share a dotted
        // spelling; a cleanup by it takes the selector and leaves the
        // refused key.
        let dir = tempfile::tempdir().expect("tempdir");
        let id = Uuid::new_v4();
        let rows = sample_messages();
        let work = toml::Value::String("work".to_string());
        let mut saved = dch_config::SessionOverlay::new();
        saved.set_segments(&["permissions.preset".to_string()], work.clone());
        saved.set("permissions.preset", work.clone());
        saver(dir.path(), id)
            .with_overlay(saved.clone())
            .save_at(&rows[..1], SessionTokens::default(), stamp(10))
            .expect("the file stands with the literal and the selector");
        let path = dir.path().join(id.to_string()).join("session.json");
        let mut adopted = saved;
        adopted.remove_segments(&["permissions.preset".to_string()]);
        let resumed = saver(dir.path(), id)
            .with_overlay(adopted)
            .settled()
            .with_overlay_entries_removed(&[(vec!["permissions.preset".to_string()], work)]);
        assert!(
            resumed.rewrite_metadata().expect("the cleanup write lands"),
            "the file stood"
        );
        let held = load_envelope(&path, id, dir.path()).expect("the file");
        assert!(
            held.config
                .get_segments(&["permissions.preset".to_string()])
                .is_none(),
            "the refused literal leaves by its own keys"
        );
        assert_eq!(
            held.config.get("permissions.preset"),
            Some(&toml::Value::String("work".to_string())),
            "and the selector it spells the name of stands"
        );
    }

    #[test]
    fn a_carried_mark_above_its_source_s_boundary_is_not_landed_by_an_ancestor_s_write() {
        // A copy of a record marks its standing override above the boundary
        // it was taken through, and a commit carries the copied mark and the
        // standing ones into the live record. The ancestor's write lands at
        // the standing marks' revision with an unrelated change — a number
        // the copy's own record reads as nothing landed, bounded as it is —
        // and the carried marks read the same bound: the copied mark goes as
        // landed, the standing marks stand, and the live record's save
        // writes them.
        let dir = tempfile::tempdir().expect("tempdir");
        let id = Uuid::new_v4();
        let rows = sample_messages();
        let mut nord = dch_config::SessionOverlay::new();
        nord.set("display.theme", toml::Value::String("nord".to_string()));
        saver(dir.path(), id)
            .settled()
            .save_at(&rows, SessionTokens::default(), stamp(10))
            .expect("the file stands with nothing pending");
        let root = saver(dir.path(), id).with_overlay(nord.clone());
        let copy = saver(dir.path(), id)
            .settled()
            .with_pending_of(&root)
            .with_standing_override(dch_config::PermissionMode::ReadOnly, &nord);
        assert_eq!(
            copy.mode_marked_at(),
            Some(2),
            "the fixture: the standing marks sit above the copy's boundary of 1"
        );
        let live = saver(dir.path(), id).settled();
        live.carry_pending_of(&copy);
        let ancestor = root.with_title(Some("the unrelated change".to_string()));
        assert!(
            ancestor
                .rewrite_metadata()
                .expect("the ancestor's write lands"),
            "the file stood"
        );
        let record = live.record();
        assert!(
            !record
                .overlay
                .keys()
                .any(|keys| keys.as_slice() == ["display", "theme"]),
            "the copied mark went as landed: the ancestor's write read it"
        );
        assert!(
            record.mode.is_some()
                && record
                    .overlay
                    .keys()
                    .any(|keys| keys.as_slice() == ["runner", "permission_mode"]),
            "the standing marks stand: no write has read them, the ancestor's number notwithstanding"
        );
        assert!(
            live.rewrite_metadata()
                .expect("the live record's save lands"),
            "the file stood"
        );
        let path = dir.path().join(id.to_string()).join("session.json");
        let held = load_envelope(&path, id, dir.path()).expect("the file");
        assert_eq!(
            held.permission_mode,
            Some(dch_config::PermissionMode::ReadOnly),
            "the standing mode reaches disk by the write that carried it"
        );
    }

    #[test]
    fn a_recarried_mark_keeps_the_line_it_was_first_marked_on() {
        // A record marks `nord`; a carry brings it into a second record, and
        // a carry from that record into a third. The third's note names the
        // line the mark was first marked on — not the second record's, which
        // no write of it will ever land on — so the first record's write
        // takes the mark out of the third, whose save then leaves another
        // instance's newer theme alone.
        let dir = tempfile::tempdir().expect("tempdir");
        let id = Uuid::new_v4();
        let rows = sample_messages();
        let mut dark = dch_config::SessionOverlay::new();
        dark.set("display.theme", toml::Value::String("dark".to_string()));
        write_envelope_with(dir.path(), id, stamp(10), &rows[..1], dark, None);
        let path = dir.path().join(id.to_string()).join("session.json");
        let mut nord = dch_config::SessionOverlay::new();
        nord.set("display.theme", toml::Value::String("nord".to_string()));
        let first = saver(dir.path(), id).with_overlay(nord);
        let second = saver(dir.path(), id).settled();
        second.carry_pending_of(&first);
        let third = saver(dir.path(), id).settled();
        third.carry_pending_of(&second);
        assert!(
            first
                .rewrite_metadata()
                .expect("the first record's write lands"),
            "the file stood"
        );
        let record = third.record();
        assert!(
            !record
                .overlay
                .keys()
                .any(|keys| keys.as_slice() == ["display", "theme"]),
            "the mark went from the third record as the first line landed it"
        );
        let mut gruvbox = dch_config::SessionOverlay::new();
        gruvbox.set("display.theme", toml::Value::String("gruvbox".to_string()));
        let other = saver(dir.path(), id).with_overlay(gruvbox);
        assert!(
            other
                .rewrite_metadata()
                .expect("another instance's save lands"),
            "the file stood"
        );
        assert!(
            third
                .rewrite_metadata()
                .expect("the third record's save lands"),
            "the file stood"
        );
        let held = load_envelope(&path, id, dir.path()).expect("the file");
        assert_eq!(
            held.config.get("display.theme"),
            Some(&toml::Value::String("gruvbox".to_string())),
            "the third record's save leaves the newer theme alone"
        );
    }

    #[test]
    fn a_remarked_setting_is_not_carried_on_the_note_of_the_mark_it_replaced() {
        // A write's record marks `nord`; a carry brings it into a live
        // record with the write's line noted. A local change then re-marks
        // the theme as `light` on the live record, and a carry from it into
        // a third record: the note beside `light` is the old mark's, and is
        // not reused — `light` is the live record's own word, owed to its
        // own line. The first write lands `nord`; the third record still
        // holds `light`, and its save writes it.
        let dir = tempfile::tempdir().expect("tempdir");
        let id = Uuid::new_v4();
        let rows = sample_messages();
        let mut dark = dch_config::SessionOverlay::new();
        dark.set("display.theme", toml::Value::String("dark".to_string()));
        write_envelope_with(dir.path(), id, stamp(10), &rows[..1], dark, None);
        let path = dir.path().join(id.to_string()).join("session.json");
        let mut nord = dch_config::SessionOverlay::new();
        nord.set("display.theme", toml::Value::String("nord".to_string()));
        let first = saver(dir.path(), id).with_overlay(nord.clone());
        let live = saver(dir.path(), id).settled();
        live.carry_pending_of(&first);
        let mut light = dch_config::SessionOverlay::new();
        light.set("display.theme", toml::Value::String("light".to_string()));
        let before = dch_config::SessionOverlay::new();
        live.changed(|changes| changes.overlay_moved(&before, &light));
        let third = saver(dir.path(), id).settled();
        third.carry_pending_of(&live);
        assert!(
            first
                .rewrite_metadata()
                .expect("the first record's write lands"),
            "the file stood"
        );
        let record = third.record();
        assert!(
            record.overlay.iter().any(|(keys, (mark, _))| {
                keys.as_slice() == ["display", "theme"]
                    && matches!(mark, OverlayMark::Set(value) if value.as_str() == Some("light"))
            }),
            "the newer local word stands on the third record: the first write never read it"
        );
        assert!(
            third
                .rewrite_metadata()
                .expect("the third record's save lands"),
            "the file stood"
        );
        let held = load_envelope(&path, id, dir.path()).expect("the file");
        assert_eq!(
            held.config.get("display.theme"),
            Some(&toml::Value::String("light".to_string())),
            "written by the save that carried it, the first write's landing notwithstanding"
        );
    }

    #[test]
    fn a_copy_s_own_write_lands_its_carried_standing_mark_where_an_ancestor_s_does_not() {
        // A copy taken through revision 1 marks its standing override at 2
        // on its own counter, and a commit carries that mark into the live
        // record. The ancestor's write reaches 2 with an unrelated change
        // first: it advances the line alone, and the live record still holds
        // the standing marks. The copy's write then lands them — on the
        // copy's counter, the one a write that read them advances — and the
        // live record reads them as written: another writer's mode stands
        // under the live record's save.
        let dir = tempfile::tempdir().expect("tempdir");
        let id = Uuid::new_v4();
        let rows = sample_messages();
        let mut nord = dch_config::SessionOverlay::new();
        nord.set("display.theme", toml::Value::String("nord".to_string()));
        saver(dir.path(), id)
            .settled()
            .save_at(&rows, SessionTokens::default(), stamp(10))
            .expect("the file stands with nothing pending");
        let root = saver(dir.path(), id).with_overlay(nord.clone());
        let copy = saver(dir.path(), id)
            .settled()
            .with_pending_of(&root)
            .with_standing_override(dch_config::PermissionMode::ReadOnly, &nord);
        let live = saver(dir.path(), id).settled();
        live.carry_pending_of(&copy);
        let ancestor = root.with_title(Some("the unrelated change".to_string()));
        assert!(
            ancestor
                .rewrite_metadata()
                .expect("the ancestor's write lands"),
            "the file stood"
        );
        let standing = |record: &Changes| {
            record.mode.is_some()
                && record
                    .overlay
                    .keys()
                    .any(|keys| keys.as_slice() == ["runner", "permission_mode"])
        };
        assert!(
            standing(&live.record()),
            "the ancestor's number lands nothing of the copy's: the standing marks stand"
        );
        assert!(
            copy.rewrite_metadata().expect("the copy's write lands"),
            "the file stood"
        );
        let held = load_envelope(
            &dir.path().join(id.to_string()).join("session.json"),
            id,
            dir.path(),
        )
        .expect("the file");
        assert_eq!(
            held.permission_mode,
            Some(dch_config::PermissionMode::ReadOnly),
            "the copy's write carried the standing mode"
        );
        assert!(
            !standing(&live.record()),
            "and the live record reads the mark as written: the write that read it landed it"
        );
        let other = saver(dir.path(), id)
            .with_permission_mode(Some(dch_config::PermissionMode::Interactive));
        assert!(
            other
                .rewrite_metadata()
                .expect("another writer's save lands"),
            "the file stood"
        );
        assert!(
            live.rewrite_metadata()
                .expect("the live record's save lands"),
            "the file stood"
        );
        let held = load_envelope(
            &dir.path().join(id.to_string()).join("session.json"),
            id,
            dir.path(),
        )
        .expect("the file");
        assert_eq!(
            held.permission_mode,
            Some(dch_config::PermissionMode::Interactive),
            "the live record's save leaves the other writer's mode alone"
        );
    }

    #[test]
    fn a_copy_s_landing_publishes_the_inherited_marks_it_persisted_to_the_line() {
        // A rebound copy carries an inherited `nord` below its boundary, and
        // a commit carries that mark from the copy into the live record, its
        // note naming the ancestor's line. The copy's write persists `nord`
        // and publishes it to the line — the write read the inherited mark —
        // so another instance's `gruvbox` stands under the live record's
        // save, its carried note gone as landed.
        let dir = tempfile::tempdir().expect("tempdir");
        let id = Uuid::new_v4();
        let rows = sample_messages();
        let mut dark = dch_config::SessionOverlay::new();
        dark.set("display.theme", toml::Value::String("dark".to_string()));
        write_envelope_with(dir.path(), id, stamp(10), &rows[..1], dark, None);
        let path = dir.path().join(id.to_string()).join("session.json");
        let mut nord = dch_config::SessionOverlay::new();
        nord.set("display.theme", toml::Value::String("nord".to_string()));
        let root = saver(dir.path(), id).with_overlay(nord);
        let copy = saver(dir.path(), id).settled().with_pending_of(&root);
        let live = saver(dir.path(), id).settled();
        live.carry_pending_of(&copy);
        assert!(
            copy.rewrite_metadata().expect("the copy's write lands"),
            "the file stood"
        );
        assert_eq!(
            load_envelope(&path, id, dir.path())
                .expect("the file")
                .config
                .get("display.theme"),
            Some(&toml::Value::String("nord".to_string())),
            "the fixture: the copy's write persisted the inherited mark"
        );
        let mut gruvbox = dch_config::SessionOverlay::new();
        gruvbox.set("display.theme", toml::Value::String("gruvbox".to_string()));
        let other = saver(dir.path(), id).with_overlay(gruvbox);
        assert!(
            other
                .rewrite_metadata()
                .expect("another instance's save lands"),
            "the file stood"
        );
        let record = live.record();
        assert!(
            !record
                .overlay
                .keys()
                .any(|keys| keys.as_slice() == ["display", "theme"]),
            "the carried nord went as the copy's write landed it on the line"
        );
        assert!(
            live.rewrite_metadata()
                .expect("the live record's save lands"),
            "the file stood"
        );
        let held = load_envelope(&path, id, dir.path()).expect("the file");
        assert_eq!(
            held.config.get("display.theme"),
            Some(&toml::Value::String("gruvbox".to_string())),
            "and the live record's save leaves the newer theme alone"
        );
    }

    #[test]
    fn a_copy_notes_the_marks_it_takes_above_its_source_s_boundary() {
        // A source copy taken through revision 1 marks its standing override
        // at 2 on its own counter, above its boundary, and a second copy is
        // taken of it: the standing marks ride along, noted as owed to the
        // source's counter — the copy's boundary cannot reach them. The
        // source's write lands them, and the copy reads them as landed. A
        // third copy that lands them itself forgets them on its own record,
        // and its landing settles them for a live record carrying them from
        // the source: either write that persisted them.
        let dir = tempfile::tempdir().expect("tempdir");
        let id = Uuid::new_v4();
        let rows = sample_messages();
        let mut nord = dch_config::SessionOverlay::new();
        nord.set("display.theme", toml::Value::String("nord".to_string()));
        saver(dir.path(), id)
            .settled()
            .save_at(&rows, SessionTokens::default(), stamp(10))
            .expect("the file stands with nothing pending");
        let standing = |record: &Changes| {
            record.mode.is_some()
                && record
                    .overlay
                    .keys()
                    .any(|keys| keys.as_slice() == ["runner", "permission_mode"])
        };
        let source = |theme: &str| {
            let mut overlay = dch_config::SessionOverlay::new();
            overlay.set("display.theme", toml::Value::String(theme.to_string()));
            let root = saver(dir.path(), id).with_overlay(overlay.clone());
            saver(dir.path(), id)
                .settled()
                .with_pending_of(&root)
                .with_standing_override(dch_config::PermissionMode::ReadOnly, &overlay)
        };
        let first = source("nord");
        let copy = saver(dir.path(), id).settled().with_pending_of(&first);
        assert!(
            standing(&copy.record()),
            "the fixture: the copy holds the source's standing marks above its boundary"
        );
        assert!(
            first.rewrite_metadata().expect("the source's write lands"),
            "the file stood"
        );
        assert!(
            !standing(&copy.record()),
            "the source's landing settles the copy: its note names the source's counter"
        );
        let again = saver(dir.path(), id).settled().with_pending_of(&first);
        assert!(
            again
                .rewrite_metadata()
                .expect("the copy's own write lands"),
            "the file stood"
        );
        assert!(
            !again.has_pending(),
            "a copy that lands them itself forgets them on its own record"
        );
        let second = source("light");
        let live = saver(dir.path(), id).settled();
        live.carry_pending_of(&second);
        assert!(
            standing(&live.record()),
            "the fixture: the live record carries the standing marks from the source"
        );
        let third = saver(dir.path(), id).settled().with_pending_of(&second);
        assert!(
            third
                .rewrite_metadata()
                .expect("the third copy's write lands"),
            "the file stood"
        );
        assert!(
            !standing(&live.record()),
            "and the copy's landing of them settles the live record too: the write published them to the source's counter"
        );
    }

    #[test]
    fn a_resent_prompt_whose_oldest_copy_left_is_recorded_under_its_next_number() {
        // The recall stands full: `P`, then the rest. The composer evicts
        // `P` as the user sends it again, so its list holds `P` once as
        // before — the oldest copy gone, the new one at the end. The entry
        // is found as appended past the eviction and recorded under its
        // second submission, not the one the list still shows, so the file
        // appends it: after a restart the recall ends in `P`, and Up
        // recalls it first.
        let dir = tempfile::tempdir().expect("tempdir");
        let id = Uuid::new_v4();
        let rows = sample_messages();
        let cap = dch_tui::InputHistory::max_entries();
        let full: Vec<String> = std::iter::once("P".to_string())
            .chain((1..cap).map(|n| format!("prompt {n}")))
            .collect();
        write_document(
            dir.path(),
            id,
            stamp(10),
            &rows[..1],
            dch_config::SessionOverlay::new(),
            None,
            full.clone(),
        );
        let path = dir.path().join(id.to_string()).join("session.json");
        let mut resent = full[1..].to_vec();
        resent.push("P".to_string());
        let saver = saver(dir.path(), id).with_history(full).settled();
        saver
            .with_history(resent.clone())
            .rewrite_metadata()
            .expect("the save lands");
        let held = load_envelope(&path, id, dir.path()).expect("the file");
        assert_eq!(
            held.history, resent,
            "the re-sent P lands under its next number, the oldest copy leaving at the cap"
        );
        assert_eq!(
            held.history.last().map(String::as_str),
            Some("P"),
            "and Up recalls it first after a restart"
        );
    }

    #[test]
    fn a_resent_prompt_below_the_cap_keeps_its_running_numbers() {
        // Below the cap nothing is evicted: `A` sent again after `B` is the
        // second `A`, `B` the first, as the lists themselves count them.
        let dir = tempfile::tempdir().expect("tempdir");
        let id = Uuid::new_v4();
        let rows = sample_messages();
        write_document(
            dir.path(),
            id,
            stamp(10),
            &rows[..1],
            dch_config::SessionOverlay::new(),
            None,
            vec!["A".to_string()],
        );
        let path = dir.path().join(id.to_string()).join("session.json");
        let saver = saver(dir.path(), id)
            .with_history(vec!["A".to_string()])
            .settled();
        saver
            .with_history(vec!["A".to_string(), "B".to_string(), "A".to_string()])
            .rewrite_metadata()
            .expect("the save lands");
        let held = load_envelope(&path, id, dir.path()).expect("the file");
        assert_eq!(
            held.history,
            vec!["A".to_string(), "B".to_string(), "A".to_string()],
            "B first, A second: the additions under their running numbers"
        );
    }

    #[test]
    fn a_new_identity_starts_its_submission_counts_afresh_and_a_relabel_keeps_them() {
        // A saver resumed on `[A, B, A]` has counted two submissions of `A`.
        // A `/clear`'s new identity starts its counts empty: the first `A`
        // it sends is recorded as its first, and the new file's recall is
        // `[A]` — a carried count makes it the third and the file `[A, A]`.
        // A copy under the same id keeps the counts: its next `A` is the
        // third, and the file grows by it.
        let dir = tempfile::tempdir().expect("tempdir");
        let id = Uuid::new_v4();
        let rows = sample_messages();
        write_document(
            dir.path(),
            id,
            stamp(10),
            &rows[..1],
            dch_config::SessionOverlay::new(),
            None,
            vec!["A".to_string(), "B".to_string(), "A".to_string()],
        );
        let resumed = saver(dir.path(), id)
            .with_history(vec!["A".to_string(), "B".to_string(), "A".to_string()])
            .settled();
        let fresh = resumed
            .with_identity(Uuid::new_v4(), "test-model".to_string())
            .with_history(Vec::new());
        let fresh_id = fresh.session_id();
        fresh
            .with_history(vec!["A".to_string()])
            .save_at(&rows, SessionTokens::default(), stamp(20))
            .expect("the fresh file stands with the one prompt");
        let path = dir.path().join(fresh_id.to_string()).join("session.json");
        let held = load_envelope(&path, fresh_id, dir.path()).expect("the file");
        assert_eq!(
            held.history,
            vec!["A".to_string()],
            "the new identity's first A is its first: no count carried over"
        );
        resumed
            .with_identity(id, "test-model".to_string())
            .with_history(vec![
                "A".to_string(),
                "B".to_string(),
                "A".to_string(),
                "A".to_string(),
            ])
            .rewrite_metadata()
            .expect("the relabel's save lands");
        let path = dir.path().join(id.to_string()).join("session.json");
        let held = load_envelope(&path, id, dir.path()).expect("the file");
        assert_eq!(
            held.history,
            vec![
                "A".to_string(),
                "B".to_string(),
                "A".to_string(),
                "A".to_string()
            ],
            "a same-id copy keeps the counts: its next A is the third, and the file grows by it"
        );
    }

    #[test]
    fn an_edit_that_breaks_the_coupled_pair_against_the_file_s_newer_companion_is_dropped_at_the_write()
     {
        // Two instances start from one configuration — the read limit at
        // 40 000, the tool-output cap at 70 000 — and one file. One raises
        // the read limit to 65 000, valid under the cap it saw; the other
        // lowers the cap to 50 000, valid over the read limit it saw. The
        // first edit lands. The second's write meets the raised limit on
        // disk and finds its own cap under it: the cap is dropped at the
        // write — the file keeps the read limit and forgoes the cap, a pair
        // the loader accepts — and the drop is reported where it happens,
        // never left for a resume to refuse silently.
        let dir = tempfile::tempdir().expect("tempdir");
        let id = Uuid::new_v4();
        let rows = sample_messages();
        write_envelope_with(
            dir.path(),
            id,
            stamp(10),
            &rows[..1],
            dch_config::SessionOverlay::new(),
            None,
        );
        let path = dir.path().join(id.to_string()).join("session.json");
        let coupling = dch_config::fields::RunnerCoupling {
            read_max_bytes: 40_000,
            max_tool_output_chars: 70_000,
        };
        let mut raised = dch_config::SessionOverlay::new();
        raised.set("runner.read_max_bytes", toml::Value::Integer(65_000));
        let first = saver(dir.path(), id)
            .with_coupling(coupling)
            .with_overlay(raised);
        assert!(
            first.rewrite_metadata().expect("the first edit lands"),
            "the file stood"
        );
        let mut lowered = dch_config::SessionOverlay::new();
        lowered.set("runner.max_tool_output_chars", toml::Value::Integer(50_000));
        let second = saver(dir.path(), id)
            .with_coupling(coupling)
            .with_overlay(lowered);
        assert!(
            second.rewrite_metadata().expect("the second write lands"),
            "the file stood"
        );
        let held = load_envelope(&path, id, dir.path()).expect("the file");
        assert_eq!(
            held.config.get("runner.read_max_bytes"),
            Some(&toml::Value::Integer(65_000)),
            "the other writer's read limit stands"
        );
        assert_eq!(
            held.config.get("runner.max_tool_output_chars"),
            None,
            "and the cap that would have broken the pair is forgone: the configuration's stands"
        );
        let dropped = second.dropped_edits();
        assert_eq!(
            dropped
                .iter()
                .map(|(key, _, _)| key.as_str())
                .collect::<Vec<_>>(),
            vec!["runner.max_tool_output_chars"],
            "the dropped edit is reported at the write, with why"
        );
        assert!(
            !second.has_pending(),
            "and acknowledged with the write: nothing is left to retry"
        );
        let mut defaults = dch_config::DchConfig::default();
        defaults.runner.read_max_bytes = 40_000;
        defaults.runner.max_tool_output_chars = 70_000;
        let dch_config::AdoptedOverlay {
            refused, dropped, ..
        } = dch_config::adopt_resumed_overlay(
            &defaults,
            &dch_config::SessionOverlay::new(),
            &held.config,
        )
        .expect("the next resume adopts the file");
        assert!(
            refused.is_empty() && dropped.is_empty(),
            "whole, with nothing refused: {refused:?} {dropped:?}"
        );
    }

    #[test]
    fn an_edit_accepted_under_the_refreshed_pair_survives_a_save_already_taken() {
        // The worker holds a save taken before the defaults adopted a raised
        // tool-output cap: its copy carries the launch pair (cap 70 000) and
        // shares the line's settings record. A `/set read_max_bytes 90000`
        // accepted under the new defaults is marked on that record while the
        // save is still in flight. The in-flight write judges the edit
        // against the pair the line now runs (cap 100 000) — not the one its
        // copy was made under — or it drops the accepted setting and retires
        // the revision, and the save that follows has nothing left to write.
        let dir = tempfile::tempdir().expect("tempdir");
        let id = Uuid::new_v4();
        let rows = sample_messages();
        write_envelope_with(
            dir.path(),
            id,
            stamp(10),
            &rows[..1],
            dch_config::SessionOverlay::new(),
            None,
        );
        let path = dir.path().join(id.to_string()).join("session.json");
        let launch = dch_config::fields::RunnerCoupling {
            read_max_bytes: 40_000,
            max_tool_output_chars: 70_000,
        };
        let raised = dch_config::fields::RunnerCoupling {
            read_max_bytes: 40_000,
            max_tool_output_chars: 100_000,
        };
        let first = saver(dir.path(), id).with_coupling(launch);
        // The save the worker already holds: same session, same record, the
        // pair its copy was made under.
        let in_flight = first.with_identity(id, "test-model".to_string());
        // The live saver after the defaults adoption: the pair moves through
        // the line's cell, which the copy already holds.
        let live = first
            .with_identity(id, "test-model".to_string())
            .with_coupling(raised);
        let mut edit = dch_config::SessionOverlay::new();
        edit.set("runner.read_max_bytes", toml::Value::Integer(90_000));
        let live = live.with_overlay(edit);
        assert!(
            in_flight
                .rewrite_metadata()
                .expect("the in-flight save lands"),
            "the file stood"
        );
        assert!(
            live.rewrite_metadata().expect("the live save lands"),
            "the file stood"
        );
        let held = load_envelope(&path, id, dir.path()).expect("the file");
        assert_eq!(
            held.config.get("runner.read_max_bytes"),
            Some(&toml::Value::Integer(90_000)),
            "the edit accepted under the adopted defaults is written, not refused against the launch pair"
        );
        assert!(
            in_flight.dropped_edits().is_empty(),
            "and nothing was dropped at the write: {:?}",
            in_flight.dropped_edits()
        );
        assert!(
            !live.has_pending(),
            "nothing is left pending: the write acknowledged the edit it carried"
        );
    }

    #[test]
    fn a_first_file_s_own_broken_pair_drops_the_read_limit_before_the_cap() {
        // A fresh session's first file carries its own block alone, and its
        // record marks both of the pair: a read limit of 65 000 over a cap
        // of 50 000. The write judges the pair as the loader would, drops
        // the read limit — the edit invalid against the companion — and
        // leaves it out of the first file's layer too, where the fallback
        // would otherwise have carried it: the file states the cap and the
        // configuration's read limit stands under it.
        let dir = tempfile::tempdir().expect("tempdir");
        let id = Uuid::new_v4();
        let rows = sample_messages();
        let coupling = dch_config::fields::RunnerCoupling {
            read_max_bytes: 40_000,
            max_tool_output_chars: 70_000,
        };
        let mut both = dch_config::SessionOverlay::new();
        both.set("runner.read_max_bytes", toml::Value::Integer(65_000));
        both.set("runner.max_tool_output_chars", toml::Value::Integer(50_000));
        let saver = saver(dir.path(), id)
            .with_coupling(coupling)
            .with_overlay(both);
        saver
            .save_at(&rows, SessionTokens::default(), stamp(10))
            .expect("the first file stands");
        let path = dir.path().join(id.to_string()).join("session.json");
        let held = load_envelope(&path, id, dir.path()).expect("the file");
        assert_eq!(
            held.config.get("runner.read_max_bytes"),
            None,
            "the read limit is dropped out of the first file's layer"
        );
        assert_eq!(
            held.config.get("runner.max_tool_output_chars"),
            Some(&toml::Value::Integer(50_000)),
            "and the cap stands"
        );
        assert_eq!(
            saver
                .dropped_edits()
                .iter()
                .map(|(key, _, _)| key.as_str())
                .collect::<Vec<_>>(),
            vec!["runner.read_max_bytes"],
            "reported at the write"
        );
    }

    #[test]
    fn a_newer_edit_to_the_key_a_write_refuses_stands_for_the_next_save() {
        // Defaults put the read limit at 40 000 and the cap at 70 000. This
        // saver marks a cap of 50 000, and another instance saves a read
        // limit of 65 000. The write snapshots the 50 000; while it is out,
        // the driver accepts a cap of 68 000 on the shared record. The
        // snapshotted 50 000 is under the file's 65 000 and is refused —
        // dropped from the written layer and reported by the revision the
        // snapshot carried — while the live mark, sitting at a newer
        // revision, stands: the next save writes 68 000.
        let dir = tempfile::tempdir().expect("tempdir");
        let id = Uuid::new_v4();
        let rows = sample_messages();
        let mut raised = dch_config::SessionOverlay::new();
        raised.set("runner.read_max_bytes", toml::Value::Integer(65_000));
        write_envelope_with(dir.path(), id, stamp(10), &rows[..1], raised, None);
        let path = dir.path().join(id.to_string()).join("session.json");
        let coupling = dch_config::fields::RunnerCoupling {
            read_max_bytes: 40_000,
            max_tool_output_chars: 70_000,
        };
        let mut lowered = dch_config::SessionOverlay::new();
        lowered.set("runner.max_tool_output_chars", toml::Value::Integer(50_000));
        let saver = saver(dir.path(), id)
            .with_coupling(coupling)
            .with_overlay(lowered);
        let for_hook = saver.with_identity(id, "test-model".to_string());
        PUBLISH_SNAPSHOTTED.with(|hook| {
            *hook.borrow_mut() = Some(Box::new(move || {
                let newer = dch_config::SessionOverlay::new();
                let _ = newer;
                for_hook.changed(|changes| {
                    let at = changes.mark();
                    changes.overlay.insert(
                        vec!["runner".to_string(), "max_tool_output_chars".to_string()],
                        (OverlayMark::Set(toml::Value::Integer(68_000)), at),
                    );
                });
            }));
        });
        saver
            .save_at(&rows, SessionTokens::default(), stamp(20))
            .expect("the write lands");
        let dropped = saver.dropped_edits();
        assert_eq!(
            dropped
                .iter()
                .map(|(key, _, _)| key.as_str())
                .collect::<Vec<_>>(),
            vec!["runner.max_tool_output_chars"],
            "the snapshotted cap is refused and reported"
        );
        let held = load_envelope(&path, id, dir.path()).expect("the file");
        assert_eq!(
            held.config.get("runner.max_tool_output_chars"),
            None,
            "the refused 50 000 is not written"
        );
        assert!(
            saver.rewrite_metadata().expect("the next save lands"),
            "the file stood"
        );
        let held = load_envelope(&path, id, dir.path()).expect("the file");
        assert_eq!(
            held.config.get("runner.max_tool_output_chars"),
            Some(&toml::Value::Integer(68_000)),
            "the newer accepted edit stands for the next save: the refusal was of the earlier revision alone"
        );
    }

    #[test]
    fn a_failed_write_leaves_the_refused_edit_for_the_retry_to_judge_again() {
        // This saver's cap of 50 000 meets another instance's read limit of
        // 65 000 on disk, and the write that would refuse it fails — the
        // session directory will not take the staging. The live mark stays.
        // Another instance then lowers the read limit to 40 000 on disk, and
        // the retry lands the 50 000 over it: the retry judged the edit
        // against the file it then read.
        let dir = tempfile::tempdir().expect("tempdir");
        let id = Uuid::new_v4();
        let rows = sample_messages();
        let mut raised = dch_config::SessionOverlay::new();
        raised.set("runner.read_max_bytes", toml::Value::Integer(65_000));
        write_envelope_with(dir.path(), id, stamp(10), &rows[..1], raised, None);
        let path = dir.path().join(id.to_string()).join("session.json");
        let coupling = dch_config::fields::RunnerCoupling {
            read_max_bytes: 40_000,
            max_tool_output_chars: 70_000,
        };
        let mut lowered = dch_config::SessionOverlay::new();
        lowered.set("runner.max_tool_output_chars", toml::Value::Integer(50_000));
        let edit = saver(dir.path(), id)
            .with_coupling(coupling)
            .with_overlay(lowered);
        let session_dir = dir.path().join(id.to_string());
        saver(dir.path(), id)
            .settled()
            .rewrite_metadata()
            .expect("a neutral save stands the lock file");
        assert!(
            session_dir.join("session.lock").exists(),
            "the fixture: the lock exists, so the closed directory refuses the staging alone"
        );
        let opened = std::fs::metadata(&session_dir)
            .expect("the directory")
            .permissions();
        let mut closed = opened.clone();
        closed.set_readonly(true);
        std::fs::set_permissions(&session_dir, closed).expect("the directory closes");
        assert!(
            edit.rewrite_metadata().is_err(),
            "the write fails before it lands"
        );
        std::fs::set_permissions(&session_dir, opened).expect("the directory opens");
        assert!(
            edit.dropped_edits().is_empty(),
            "a failed write refuses nothing: the edit is not reported dropped"
        );
        assert!(
            edit.has_pending(),
            "and the live mark stays with the record"
        );
        let mut lowered_read = dch_config::SessionOverlay::new();
        lowered_read.set("runner.read_max_bytes", toml::Value::Integer(40_000));
        let other = saver(dir.path(), id).with_overlay(lowered_read);
        assert!(
            other
                .rewrite_metadata()
                .expect("another instance's save lands"),
            "the file stood"
        );
        assert!(
            edit.rewrite_metadata().expect("the retry lands"),
            "the file stood"
        );
        let held = load_envelope(&path, id, dir.path()).expect("the file");
        assert_eq!(
            held.config.get("runner.max_tool_output_chars"),
            Some(&toml::Value::Integer(50_000)),
            "the retry judged the edit against the file it then read, and it stands"
        );
        assert!(
            edit.dropped_edits().is_empty(),
            "nothing was refused on either write"
        );
    }

    #[test]
    fn a_landed_write_forgets_the_refused_mark_by_its_revision() {
        // A first file's own pair is broken — a read limit of 65 000 over a
        // cap of 50 000 — and the write refuses the read limit. Once the
        // write lands, the live mark is gone by the revision the snapshot
        // refused: nothing is left pending for a save that would write it.
        let dir = tempfile::tempdir().expect("tempdir");
        let id = Uuid::new_v4();
        let rows = sample_messages();
        let coupling = dch_config::fields::RunnerCoupling {
            read_max_bytes: 40_000,
            max_tool_output_chars: 70_000,
        };
        let mut both = dch_config::SessionOverlay::new();
        both.set("runner.read_max_bytes", toml::Value::Integer(65_000));
        both.set("runner.max_tool_output_chars", toml::Value::Integer(50_000));
        let saver = saver(dir.path(), id)
            .with_coupling(coupling)
            .with_overlay(both);
        saver
            .save_at(&rows, SessionTokens::default(), stamp(10))
            .expect("the first file stands");
        assert_eq!(
            saver
                .dropped_edits()
                .iter()
                .map(|(key, revision, _)| (key.as_str(), *revision))
                .collect::<Vec<_>>(),
            vec![("runner.read_max_bytes", 2)],
            "the refusal is reported with the revision the snapshot carried: the read limit, marked after the cap"
        );
        let record = saver.record();
        assert!(
            !record
                .overlay
                .keys()
                .any(|keys| keys.as_slice() == ["runner", "read_max_bytes"]),
            "the live mark is gone after the write: by the refused revision"
        );
    }

    #[test]
    fn the_saved_recall_is_scrubbed_under_redact_secrets() {
        // With `security.redact_secrets` on, a prompt carrying a provider
        // key is scrubbed in the file's recall under the setting's own
        // placeholder — the rule the model's view and the display are held
        // to — while a prompt carrying no secret stands verbatim. With the
        // setting off the key is written as it was typed, and a file saved
        // before the setting was enabled is scrubbed by the next write under
        // it, the file's own entries and the additions alike.
        let secret = "rotate the key sk-live-0123456789abcdef now";
        let plain = "a prompt with nothing to hide";
        let dir = tempfile::tempdir().expect("tempdir");
        let rows = sample_messages();
        let redacting = |dir: &std::path::Path| {
            saver(dir, Uuid::new_v4())
                .with_redaction(true)
                .with_history(vec![secret.to_string(), plain.to_string()])
        };
        let first = redacting(dir.path());
        let first_id = first.session_id();
        first
            .save_at(&rows, SessionTokens::default(), stamp(10))
            .expect("the first file stands");
        let held = load_envelope(
            &dir.path().join(first_id.to_string()).join("session.json"),
            first_id,
            dir.path(),
        )
        .expect("the file");
        assert!(
            held.history[0].contains("[REDACTED") && !held.history[0].contains("sk-live"),
            "the key is scrubbed in the saved recall: {}",
            held.history[0]
        );
        assert_eq!(
            held.history[1], plain,
            "and a prompt with no secret stands verbatim"
        );

        let plain_saver = saver(dir.path(), Uuid::new_v4()).with_history(vec![secret.to_string()]);
        let plain_id = plain_saver.session_id();
        plain_saver
            .save_at(&rows, SessionTokens::default(), stamp(10))
            .expect("the unredacted file stands");
        let held = load_envelope(
            &dir.path().join(plain_id.to_string()).join("session.json"),
            plain_id,
            dir.path(),
        )
        .expect("the file");
        assert_eq!(
            held.history,
            vec![secret.to_string()],
            "with the setting off the key is written as it was typed"
        );

        let later = saver(dir.path(), plain_id)
            .with_redaction(true)
            .with_title(Some("the titled session".to_string()));
        later
            .rewrite_metadata()
            .expect("the next write under the setting lands");
        let held = load_envelope(
            &dir.path().join(plain_id.to_string()).join("session.json"),
            plain_id,
            dir.path(),
        )
        .expect("the file");
        assert!(
            held.history[0].contains("[REDACTED") && !held.history[0].contains("sk-live"),
            "a file saved before the setting was enabled is scrubbed by the next write under it: {}",
            held.history[0]
        );
    }
    #[test]
    fn a_fresh_publish_lands_whatever_the_clock_says_and_a_retry_is_judged_by_rows() {
        let dir = tempfile::tempdir().expect("tempdir");
        let id = Uuid::new_v4();
        let (first, second) = (user_row("the first turn"), user_row("the second turn"));
        let (third, other) = (user_row("the third turn"), user_row("the other turn"));
        saver(dir.path(), id)
            .save_at_typed(
                std::slice::from_ref(&first),
                SessionTokens::default(),
                stamp(20),
                false,
            )
            .expect("the first save stands");
        saver(dir.path(), id)
            .save_at_typed(
                &[first.clone(), second.clone()],
                SessionTokens::default(),
                stamp(10),
                false,
            )
            .expect("a fresh publish is the newest save of the session whatever the clock says");
        let held = load_with_meta_in(id, dir.path()).expect("the file");
        assert_eq!(
            held.messages,
            vec![first.clone(), second.clone()],
            "the later turn reached the file"
        );
        saver(dir.path(), id)
            .save_at_typed(
                &[first.clone(), second.clone(), third.clone()],
                SessionTokens::default(),
                stamp(10),
                true,
            )
            .expect("a retry whose rows extend the file's replaces it");
        let elsewhere = saver(dir.path(), id);
        elsewhere
            .save_at_typed(
                &[first.clone(), second.clone(), other.clone()],
                SessionTokens::default(),
                stamp(15),
                false,
            )
            .expect("the other saver's publish lands");
        let refused = saver(dir.path(), id)
            .save_at_typed(
                &[first.clone(), second.clone(), third.clone()],
                SessionTokens::default(),
                stamp(30),
                true,
            )
            .expect_err("a retry the file outgrew gives way, whatever its stamp");
        assert!(
            matches!(refused, SessionError::Superseded(moved) if moved == id),
            "by name and kind: {refused:?}"
        );
        let held = load_with_meta_in(id, dir.path()).expect("the file");
        assert_eq!(
            held.messages,
            vec![first.clone(), second.clone(), other],
            "the file holds the rows the retry lacked"
        );
        saver(dir.path(), id)
            .save_at_typed(
                &[first, second, third],
                SessionTokens::default(),
                stamp(30),
                false,
            )
            .expect("a fresh publish lands over another saver's rows");
    }

    #[test]
    fn a_machine_snapshot_is_paired_with_its_display_by_publication() {
        use loopctl::message::Message;
        let dir = tempfile::tempdir().expect("tempdir");
        let id = Uuid::new_v4();
        let rows = sample_messages();
        let first = saver(dir.path(), id)
            .save_at_typed(&rows, SessionTokens::default(), stamp(20), false)
            .expect("the display lands");
        assert_eq!(first, 1, "the first save of a session is publication one");
        saver(dir.path(), id)
            .save_machine(
                &[Message::user("the paired read")],
                stamp(20),
                0,
                MachinePairing::Under(first),
            )
            .expect("the snapshot written under the display's publication lands");
        let machine = |saved_at, publication: u64| {
            load_machine_in(id, dir.path(), saved_at, publication).map(|(messages, compactions)| {
                (
                    messages
                        .iter()
                        .map(Message::text_content)
                        .collect::<Vec<_>>(),
                    compactions,
                )
            })
        };
        assert_eq!(
            machine(stamp(20), first),
            Some((vec!["the paired read".to_string()], 0)),
            "the resume pairs the two files by id"
        );
        let second = saver(dir.path(), id)
            .save_at_typed(&rows, SessionTokens::default(), stamp(10), false)
            .expect("a fresh display lands whatever the clock says");
        assert_eq!(second, 2);
        saver(dir.path(), id)
            .save_machine(
                &[Message::user("the later read")],
                stamp(10),
                1,
                MachinePairing::Under(second),
            )
            .expect("the snapshot for the display that just landed is admitted");
        assert_eq!(
            machine(stamp(10), second),
            Some((vec!["the later read".to_string()], 1)),
            "and the resume takes it over the one the earlier save left"
        );
        assert_eq!(
            machine(stamp(10), first),
            None,
            "the earlier save's snapshot is no longer eligible under the new display"
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_failed_transcript_s_snapshot_is_written_under_the_id_its_attempt_read_while_the_display_keeps_it()
     {
        use loopctl::message::Message;
        use std::os::unix::fs::PermissionsExt as _;
        let dir = tempfile::tempdir().expect("tempdir");
        let id = Uuid::new_v4();
        let rows = sample_messages();
        let saver = saver(dir.path(), id);
        let first = saver
            .save_at_typed(&rows, SessionTokens::default(), stamp(10), false)
            .expect("the display stands at publication one");
        let session_dir = dir.path().join(id.to_string());
        std::fs::set_permissions(&session_dir, std::fs::Permissions::from_mode(0o555))
            .expect("the session directory goes read-only");
        let mut read = None;
        let mut retry_rows = rows;
        retry_rows.push(user_row("the unsaved turn"));
        let refused = saver.save_at_read(
            &retry_rows,
            SessionTokens::default(),
            stamp(20),
            true,
            &mut read,
        );
        assert!(
            matches!(refused, Err(SessionError::Io(_))),
            "the retry extends the saved rows, so it reaches the write and fails \
             there, against the read-only directory: {refused:?}"
        );
        assert_eq!(
            read,
            Some(first),
            "and the attempt reports the publication it read before failing"
        );
        std::fs::set_permissions(&session_dir, std::fs::Permissions::from_mode(0o755))
            .expect("the directory is writable again");
        saver
            .save_machine(
                &[Message::user("the unsaved history")],
                stamp(20),
                0,
                MachinePairing::AfterFailure(first),
            )
            .expect(
                "the display still carries the id the attempt read: the snapshot lands under it",
            );
        let (history, _) = load_machine_in(id, dir.path(), stamp(10), first)
            .expect("the pair shares the display's publication");
        assert_eq!(
            history
                .iter()
                .map(Message::text_content)
                .collect::<Vec<_>>(),
            vec!["the unsaved history".to_string()]
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_failed_transcript_s_snapshot_never_replaces_a_pair_another_instance_landed_after_it() {
        use loopctl::message::Message;
        use std::os::unix::fs::PermissionsExt as _;
        let dir = tempfile::tempdir().expect("tempdir");
        let id = Uuid::new_v4();
        let rows = sample_messages();
        let saver = saver(dir.path(), id);
        let first = saver
            .save_at_typed(&rows, SessionTokens::default(), stamp(10), false)
            .expect("the display stands at publication one");
        let session_dir = dir.path().join(id.to_string());
        std::fs::set_permissions(&session_dir, std::fs::Permissions::from_mode(0o555))
            .expect("the session directory goes read-only");
        let mut read = None;
        let mut retry_rows = rows.clone();
        retry_rows.push(user_row("the unsaved turn"));
        let refused = saver.save_at_read(
            &retry_rows,
            SessionTokens::default(),
            stamp(20),
            true,
            &mut read,
        );
        assert!(
            matches!(refused, Err(SessionError::Io(_))),
            "the retry extends the saved rows, so it reaches the write and fails \
             there, against the read-only directory: {refused:?}"
        );
        assert_eq!(read, Some(first), "the attempt read publication one");
        std::fs::set_permissions(&session_dir, std::fs::Permissions::from_mode(0o755))
            .expect("the directory is writable again");
        // Another instance lands a newer pair under the same session before the
        // failed transcript's snapshot is written.
        let other = crate::session::SessionSaver::with_base_dir(
            id,
            "test-model".to_string(),
            dir.path().to_path_buf(),
        );
        let second = other
            .save_at_typed(&rows, SessionTokens::default(), stamp(30), false)
            .expect("the other instance's display lands at publication two");
        other
            .save_machine(
                &[Message::user("the other instance's history")],
                stamp(30),
                0,
                MachinePairing::Under(second),
            )
            .expect("and its snapshot under it");
        let refused = saver
            .save_machine(
                &[Message::user("the unsaved history")],
                stamp(20),
                0,
                MachinePairing::AfterFailure(first),
            )
            .expect_err("the display moved past the id the attempt read: the snapshot gives way");
        assert!(
            matches!(
                refused.downcast_ref::<SessionError>(),
                Some(SessionError::Superseded(moved)) if *moved == id
            ),
            "by kind and name: {refused}"
        );
        let (history, _) = load_machine_in(id, dir.path(), stamp(30), second)
            .expect("the other instance's pair still stands");
        assert_eq!(
            history
                .iter()
                .map(Message::text_content)
                .collect::<Vec<_>>(),
            vec!["the other instance's history".to_string()],
            "its exact history was not overwritten by the older one"
        );
    }

    #[test]
    fn a_republished_display_resumes_ahead_of_the_snapshot_that_survived_it() {
        use loopctl::message::Message;
        let dir = tempfile::tempdir().expect("tempdir");
        let id = Uuid::new_v4();
        let rows = sample_messages();
        let saver = saver(dir.path(), id);
        let mut last = 0;
        for at in 1..=7 {
            last = saver
                .save_at_typed(&rows, SessionTokens::default(), stamp(at), false)
                .expect("the save lands");
        }
        assert_eq!(last, 7, "seven saves");
        saver
            .save_machine(
                &[Message::user("the seventh read")],
                stamp(7),
                0,
                MachinePairing::Under(last),
            )
            .expect("the pair's snapshot under it");
        std::fs::remove_file(file_of(dir.path(), id)).expect("the display is lost");
        let republished = saver
            .save_at_typed(&rows, SessionTokens::default(), stamp(8), false)
            .expect("the display is republished");
        assert_eq!(
            republished, 8,
            "ahead of the snapshot that survived, not back at one"
        );
        saver
            .save_machine(
                &[Message::user("the eighth read")],
                stamp(8),
                0,
                MachinePairing::Under(republished),
            )
            .expect("the snapshot for the republished display is not refused for lagging");
        let (messages, _) = load_machine_in(id, dir.path(), stamp(8), republished)
            .expect("the pair shares one publication");
        assert_eq!(
            messages
                .iter()
                .map(Message::text_content)
                .collect::<Vec<_>>(),
            vec!["the eighth read".to_string()],
            "and the resume restores the history rather than rebuilding from the display"
        );
    }

    #[test]
    fn a_machine_snapshot_under_an_older_publication_never_lands_over_a_newer_one() {
        use loopctl::message::Message;
        let dir = tempfile::tempdir().expect("tempdir");
        let id = Uuid::new_v4();
        let rows = sample_messages();
        let first = saver(dir.path(), id)
            .save_at_typed(&rows, SessionTokens::default(), stamp(10), false)
            .expect("the first display lands");
        let second = saver(dir.path(), id)
            .save_at_typed(&rows, SessionTokens::default(), stamp(20), false)
            .expect("the other writer's display lands");
        assert_eq!((first, second), (1, 2));
        saver(dir.path(), id)
            .save_machine(
                &[Message::user("the newer read")],
                stamp(20),
                0,
                MachinePairing::Under(second),
            )
            .expect("the snapshot for the newer display lands");
        let refused = saver(dir.path(), id)
            .save_machine(
                &[Message::user("the older read")],
                stamp(20),
                0,
                MachinePairing::Under(first),
            )
            .expect_err("a snapshot under an older publication never lands over a newer one");
        assert!(
            matches!(
                refused.downcast_ref::<SessionError>(),
                Some(SessionError::Superseded(moved)) if *moved == id
            ),
            "by kind and name: {refused}"
        );
        let (messages, _) = load_machine_in(id, dir.path(), stamp(20), second)
            .expect("the newer snapshot stands beside its display");
        assert_eq!(
            messages
                .iter()
                .map(Message::text_content)
                .collect::<Vec<_>>(),
            vec!["the newer read".to_string()]
        );
        saver(dir.path(), id)
            .save_machine(
                &[Message::user("the read on its own")],
                stamp(20),
                0,
                MachinePairing::Display,
            )
            .expect("a snapshot published on its own pairs with the display as it stands");
        let (messages, _) = load_machine_in(id, dir.path(), stamp(20), second).expect("paired");
        assert_eq!(
            messages
                .iter()
                .map(Message::text_content)
                .collect::<Vec<_>>(),
            vec!["the read on its own".to_string()]
        );
    }

    #[test]
    fn a_legacy_pair_is_judged_by_stamp_and_a_new_snapshot_is_not_paired_with_a_legacy_display() {
        use loopctl::message::Message;
        let dir = tempfile::tempdir().expect("tempdir");
        let id = Uuid::new_v4();
        write_envelope(dir.path(), id, stamp(10), &sample_messages());
        saver(dir.path(), id)
            .save_machine(
                &[Message::user("the legacy pair's read")],
                stamp(10),
                0,
                MachinePairing::Display,
            )
            .expect("pairs with the legacy display's zero");
        assert!(
            load_machine_in(id, dir.path(), stamp(10), 0).is_some(),
            "a pair written before ids existed is still a pair"
        );
        assert!(
            load_machine_in(id, dir.path(), stamp(20), 0).is_none(),
            "and the stamp rule still judges it"
        );
    }

    #[test]
    fn a_retry_lands_over_rows_updated_in_place_and_still_gives_way_to_a_foreign_row() {
        let dir = tempfile::tempdir().expect("tempdir");
        let id = Uuid::new_v4();
        let first = user_row("the first turn");
        let mut reply = TuiMessage::Assistant {
            blocks: vec![ContentBlock::Text {
                text: "working".to_string(),
            }],
            timestamp: chrono::Utc::now(),
            duration_ms: None,
        };
        saver(dir.path(), id)
            .save_at_typed(
                &[first.clone(), reply.clone()],
                SessionTokens::default(),
                stamp(20),
                false,
            )
            .expect("the publish lands with the reply still running");
        if let TuiMessage::Assistant { duration_ms, .. } = &mut reply {
            *duration_ms = Some(1_200);
        }
        let second = user_row("the second turn");
        let extending = [first.clone(), reply.clone(), second];
        saver(dir.path(), id)
            .save_at_typed(&extending, SessionTokens::default(), stamp(30), true)
            .expect("the retry lands over the saver's own rows, updated in place");
        let held = load_with_meta_in(id, dir.path()).expect("the file");
        assert_eq!(
            held.messages, extending,
            "the updated row and the turn reached the file"
        );
        let elsewhere = user_row("the other turn");
        saver(dir.path(), id)
            .save_at_typed(
                &[first, reply, elsewhere.clone()],
                SessionTokens::default(),
                stamp(40),
                false,
            )
            .expect("the other saver's publish lands");
        let refused = saver(dir.path(), id)
            .save_at_typed(&extending, SessionTokens::default(), stamp(50), true)
            .expect_err("a row of another history stands where the retry's own should");
        assert!(
            matches!(refused, SessionError::Superseded(moved) if moved == id),
            "{refused:?}"
        );
        let held = load_with_meta_in(id, dir.path()).expect("the file");
        assert_eq!(held.messages[2], elsewhere, "the other saver's row stands");
    }

    #[test]
    fn a_file_moved_under_a_publish_leaves_it_standing() {
        let dir = tempfile::tempdir().expect("tempdir");
        let id = Uuid::new_v4();
        let rows = sample_messages();
        let writing = saver(dir.path(), id);
        writing
            .save_at(&rows, SessionTokens::default(), stamp(10))
            .expect("the first file stands");
        // Landed by hand: the write holds the writer lock, which a second
        // saver in this process would wait on.
        let scratch = tempfile::tempdir().expect("scratch");
        let elsewhere = saver(scratch.path(), id);
        elsewhere
            .save_at(&rows, SessionTokens::default(), stamp(30))
            .expect("the other document stands");
        let moved = std::fs::read(file_of(scratch.path(), id)).expect("the other document's bytes");
        let path = file_of(dir.path(), id);
        WRITE_SCRUBBED.with(|hook| {
            *hook.borrow_mut() = Some(Box::new(move || {
                std::fs::write(&path, &moved).expect("the file moves under the write");
            }));
        });
        let refused = writing
            .save_at_typed(&rows, SessionTokens::default(), stamp(25), false)
            .expect_err("a file that moved under the write is left standing");
        assert!(
            matches!(refused, SessionError::Moved(moved) if moved == id),
            "by name and kind: {refused:?}"
        );
        let held = load_with_meta_in(id, dir.path()).expect("the file");
        assert_eq!(held.saved_at, stamp(30), "the move's document stands");
    }

    #[test]
    fn a_flip_asked_during_a_write_waits_for_the_write_to_land() {
        let secret = "rotate the key sk-live-0123456789abcdef now";
        let dir = tempfile::tempdir().expect("tempdir");
        let id = Uuid::new_v4();
        let writing = saver(dir.path(), id)
            .with_redaction(false)
            .with_history(vec![secret.to_string()]);
        let flipping = writing.with_identity(id, "test-model".to_string());
        let after = writing.with_identity(id, "test-model".to_string());
        let policy = std::sync::Arc::clone(&writing.redaction);
        let rows = sample_messages();
        let (paused_tx, paused_rx) = std::sync::mpsc::channel::<()>();
        let (go_tx, go_rx) = std::sync::mpsc::channel::<()>();
        let (flipped_tx, flipped_rx) = std::sync::mpsc::channel::<()>();
        let write = std::thread::spawn(move || {
            WRITE_SCRUBBED.with(|hook| {
                *hook.borrow_mut() = Some(Box::new(move || {
                    let _ = paused_tx.send(());
                    let _ = go_rx.recv();
                }));
            });
            writing
                .save_at(&rows, SessionTokens::default(), stamp(10))
                .expect("the write lands");
        });
        paused_rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("the write pauses between its scrub and its staging");
        assert!(
            policy.try_lock().is_err(),
            "the paused write holds the policy's lock"
        );
        let flip = std::thread::spawn(move || {
            flipping.set_redaction(true);
            let _ = flipped_tx.send(());
        });
        assert!(
            flipped_rx
                .recv_timeout(std::time::Duration::from_millis(300))
                .is_err(),
            "the flip waits for the landing: the write holds the policy's lock"
        );
        let _ = go_tx.send(());
        write.join().expect("the writing thread ends");
        flipped_rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("the flip proceeds once the write has landed");
        flip.join().expect("the flipping thread ends");
        let held = load_with_meta_in(id, dir.path()).expect("the file");
        assert_eq!(
            held.history,
            vec![secret.to_string()],
            "the write landed before the flip, under the policy it read"
        );
        after
            .save_at(&sample_messages(), SessionTokens::default(), stamp(20))
            .expect("the next write lands");
        let held = load_with_meta_in(id, dir.path()).expect("the file");
        assert_eq!(
            held.history,
            vec!["rotate the key [REDACTED:api_key] now".to_string()],
            "and the next write lands scrubbed under the policy the flip left"
        );
    }

    #[test]
    fn a_file_round_trips_its_layer_recall_and_hash() {
        // A file this version writes carries the session's own layer, its
        // recall and its defaults hash under the one tag, `dch.v1`, and
        // reads back whole.
        let dir = tempfile::tempdir().expect("tempdir");
        let mut layer = dch_config::SessionOverlay::new();
        layer.set("display.theme", toml::Value::String("nord".to_string()));
        let fresh = Uuid::new_v4();
        saver(dir.path(), fresh)
            .with_overlay(layer)
            .with_history(vec!["a prompt".to_string()])
            .with_defaults_hash(Some(7))
            .save_at(
                &[sample_messages()[0].clone()],
                SessionTokens::default(),
                stamp(10),
            )
            .expect("the file stands");
        let held = load_envelope(
            &dir.path().join(fresh.to_string()).join("session.json"),
            fresh,
            dir.path(),
        )
        .expect("the file reads");
        assert_eq!(held.format, "dch.v1", "tagged as this version writes it");
        assert_eq!(
            held.config.get("display.theme"),
            Some(&toml::Value::String("nord".to_string())),
            "with its layer"
        );
        assert_eq!(held.history, vec!["a prompt".to_string()], "its recall");
        assert_eq!(held.defaults_hash, Some(7), "and its hash");
    }

    #[test]
    fn a_record_is_detached_only_from_the_line_it_was_copied_on() {
        // The worker's qualification before it transfers an acknowledgement:
        // a copy is detached from its source and from whatever shares the
        // source's line, and from nothing else — a root record, the same
        // session's or another's, is never detached from anyone, and a
        // record of another line is never detached from a copy of it,
        // however its revision numbers read.
        let dir = tempfile::tempdir().expect("tempdir");
        let id = Uuid::new_v4();
        let root = saver(dir.path(), id).settled();
        let other_line = saver(dir.path(), id).settled();
        let copy = other_line.with_pending_of(&root);
        assert!(copy.detached_from(&root), "a copy of the root, on its line");
        assert!(
            copy.detached_from(&root.with_identity(id, "test-model".to_string())),
            "and of any copy of the root sharing its record"
        );
        assert!(!root.detached_from(&copy), "a root is detached from no one");
        assert!(
            !other_line.detached_from(&root),
            "nor a root of another line from the root"
        );
        assert!(
            !other_line.detached_from(&copy),
            "nor a record of another line from a copy on it, whatever numbers it carries"
        );
        let fresh = copy.with_identity(id, "test-model".to_string());
        assert!(
            fresh.detached_from(&root),
            "a same-id copy of a detached copy is detached from the root: the record is shared"
        );
        let second = root.with_pending_of(&other_line);
        assert!(
            !second.detached_from(&copy) && !copy.detached_from(&second),
            "two detached copies of two lines are not detached from each other, whatever their revisions"
        );
        assert!(
            copy.detached_from(&copy),
            "a copy compared with itself answers as on its own line: each record is read under its own lock"
        );
    }

    #[test]
    fn the_settings_over_the_file_are_the_file_s_under_the_saver_s_marks() {
        // What a save from this saver would land: the file's settings under
        // the recorded changes, for a resume to resolve the runner's policy
        // from; where no file stands, the saver's own block.
        let dir = tempfile::tempdir().expect("tempdir");
        let id = Uuid::new_v4();
        let rows = sample_messages();
        let mut saved = dch_config::SessionOverlay::new();
        saved.set("display.theme", toml::Value::String("dark".to_string()));
        write_envelope_with(
            dir.path(),
            id,
            stamp(10),
            &rows[..1],
            saved,
            Some(dch_config::PermissionMode::Interactive),
        );
        let mut key = dch_config::SessionOverlay::new();
        key.set("runner.max_turns", toml::Value::Integer(9));
        let queued = saver(dir.path(), id)
            .with_permission_mode(Some(dch_config::PermissionMode::Auto))
            .settled()
            .with_overlay(key.clone());
        let settings = queued.settings_over_the_file();
        assert_eq!(
            settings.permission_mode,
            Some(dch_config::PermissionMode::Interactive),
            "the file's mode, not the saver's stale one"
        );
        assert_eq!(
            settings.overlay.get("runner.max_turns"),
            Some(&toml::Value::Integer(9)),
            "with the saver's mark over it"
        );
        assert_eq!(
            settings.overlay.get("display.theme"),
            Some(&toml::Value::String("dark".to_string())),
            "and the file's other keys as they stand"
        );
        let fresh = saver(dir.path(), Uuid::new_v4()).with_overlay(key);
        assert_eq!(
            fresh
                .settings_over_the_file()
                .overlay
                .get("runner.max_turns"),
            Some(&toml::Value::Integer(9)),
            "no file: the saver's own block"
        );
    }

    #[test]
    fn a_settings_save_acknowledges_only_what_its_own_write_read() {
        // The writer's first save snapshots its record — `theme=nord`
        // pending — and stalls inside its check; the TUI accepts
        // `max_turns=42` on a copy sharing the record meanwhile. The first
        // write lands and acknowledges only the revision it read: the later
        // mark stands pending, and the second commit's own save writes it,
        // where a clear of the whole record would have let that save report
        // the setting landed without writing it.
        let dir = tempfile::tempdir().expect("tempdir");
        let id = Uuid::new_v4();
        let rows = sample_messages();
        write_envelope(dir.path(), id, stamp(10), &rows[..1]);
        let path = dir.path().join(id.to_string()).join("session.json");
        let mut nord = dch_config::SessionOverlay::new();
        nord.set("display.theme", toml::Value::String("nord".to_string()));
        let first = saver(dir.path(), id).settled().with_overlay(nord.clone());
        let live = first.with_identity(id, "test-model".to_string());
        let mut turns = dch_config::SessionOverlay::new();
        turns.set("runner.max_turns", toml::Value::Integer(42));
        let second = std::cell::RefCell::new(None);
        let (live, turns) = (
            std::cell::RefCell::new(Some(live)),
            std::cell::RefCell::new(Some(turns)),
        );
        let calls = std::cell::Cell::new(0);
        let current = || {
            let call = calls.get() + 1;
            calls.set(call);
            if call == 2 {
                let (live, turns) = (live.borrow_mut().take(), turns.borrow_mut().take());
                if let (Some(live), Some(turns)) = (live, turns) {
                    *second.borrow_mut() = Some(live.with_overlay(turns));
                }
            }
            load_envelope(&path, id, dir.path())
        };
        assert!(
            first.save_metadata(&current).expect("the first save lands"),
            "the file stood"
        );
        let second = second.into_inner().expect("marked during the stall");
        let held = load_envelope(&path, id, dir.path()).expect("the file");
        assert_eq!(
            held.config.get("display.theme"),
            Some(&toml::Value::String("nord".to_string())),
            "the first write landed its own change"
        );
        assert!(
            held.config.get("runner.max_turns").is_none(),
            "and not the one marked after its snapshot: {held:?}"
        );
        assert!(
            second.rewrite_metadata().expect("the second save lands"),
            "the file stood"
        );
        let held = load_envelope(&path, id, dir.path()).expect("the file");
        assert_eq!(
            held.config.get("runner.max_turns"),
            Some(&toml::Value::Integer(42)),
            "the later change stood pending and lands with its own save"
        );
    }

    #[test]
    fn a_publish_acknowledges_the_changes_it_wrote() {
        // A transcript publish writes its settings as a settings save
        // reconciles them, and acknowledges the revision it read: a model
        // and a mode the saver moved before the publish are not re-applied
        // over the ones another instance set after it, and a change marked
        // after the publish's snapshot — a commit accepted while it was in
        // flight — survives the publish for the next save.
        let dir = tempfile::tempdir().expect("tempdir");
        let id = Uuid::new_v4();
        let rows = sample_messages();
        write_envelope(dir.path(), id, stamp(10), &rows[..1]);
        let path = dir.path().join(id.to_string()).join("session.json");
        let s = saver(dir.path(), id)
            .settled()
            .with_identity(id, "m1".to_string());
        let s = s.with_permission_mode(Some(dch_config::PermissionMode::Auto));
        let live = s.with_identity(id, "m1".to_string());
        let after = std::sync::Arc::new(std::sync::Mutex::new(None));
        let slot = std::sync::Arc::clone(&after);
        PUBLISH_SNAPSHOTTED.with(|hook| {
            *hook.borrow_mut() = Some(Box::new(move || {
                let marked = live.with_title(Some("the in-flight title".to_string()));
                *slot
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(marked);
            }));
        });
        s.save_at(&rows, SessionTokens::default(), stamp(20))
            .expect("the publish lands");
        let after = after
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
            .expect("marked after the publish's snapshot");
        let b = saver(dir.path(), id)
            .settled()
            .with_identity(id, "m2".to_string())
            .with_permission_mode(Some(dch_config::PermissionMode::Interactive));
        assert!(
            b.rewrite_metadata().expect("B's save lands"),
            "the file stood"
        );
        let mut key = dch_config::SessionOverlay::new();
        key.set("runner.max_turns", toml::Value::Integer(7));
        assert!(
            s.with_overlay(key)
                .rewrite_metadata()
                .expect("S's unrelated save lands"),
            "the file stood"
        );
        let held = load_envelope(&path, id, dir.path()).expect("the file");
        assert_eq!(
            held.model, "m2",
            "the publish acknowledged the model it wrote; B's stands"
        );
        assert_eq!(
            held.permission_mode,
            Some(dch_config::PermissionMode::Interactive),
            "and the mode: B's tighter one stands over S's stale flag"
        );
        assert_eq!(
            held.config.get("runner.max_turns"),
            Some(&toml::Value::Integer(7)),
            "S's own change lands"
        );
        assert!(
            after.rewrite_metadata().expect("the in-flight save lands"),
            "the file stood"
        );
        let held = load_envelope(&path, id, dir.path()).expect("the file");
        assert_eq!(
            held.title.as_deref(),
            Some("the in-flight title"),
            "the change marked after the publish's snapshot survived it"
        );
    }

    #[test]
    fn a_publish_keeps_another_instance_s_selection_and_recall_over_its_own_stale_copy() {
        // B commits a preset selection and prompts on; A, launched from the
        // document as it stood before, publishes a turn. A's rows and
        // totals land last-writer-wins; its overlay and recall — stale
        // copies — reconcile instead, so B's selection and B's prompts
        // stand. A's own `/set` before a later publish lands its key and
        // no other.
        let dir = tempfile::tempdir().expect("tempdir");
        let id = Uuid::new_v4();
        let rows = sample_messages();
        let mut launch = dch_config::SessionOverlay::new();
        launch.set("runner.max_turns", toml::Value::Integer(5));
        write_document(
            dir.path(),
            id,
            stamp(10),
            &rows[..1],
            launch.clone(),
            None,
            vec!["one".to_string()],
        );
        let path = dir.path().join(id.to_string()).join("session.json");
        let launched = |overlay: dch_config::SessionOverlay, recall: Vec<String>| {
            saver(dir.path(), id)
                .with_overlay(overlay)
                .with_history(recall)
                .settled()
        };
        let mut preset = launch.clone();
        preset.set("permissions.preset", toml::Value::String("p2".to_string()));
        assert!(
            launched(launch.clone(), vec!["one".to_string()])
                .with_overlay(preset)
                .with_history(vec!["one".to_string(), "two".to_string()])
                .rewrite_metadata()
                .expect("B's commit lands"),
            "the file stood"
        );
        let a = launched(launch, vec!["one".to_string()]);
        let tokens = SessionTokens {
            cumulative_input: 40,
            cumulative_output: 9,
            ..SessionTokens::default()
        };
        a.save_at(&rows, tokens, stamp(20))
            .expect("A publishes a turn");
        let held = load_envelope(&path, id, dir.path()).expect("the file");
        assert_eq!(held.messages, rows, "A's rows land, last writer wins");
        assert_eq!(held.tokens, tokens);
        assert_eq!(
            held.config.get("permissions.preset"),
            Some(&toml::Value::String("p2".to_string())),
            "B's selection stands under A's stale overlay"
        );
        assert_eq!(
            held.history,
            vec!["one".to_string(), "two".to_string()],
            "and B's recall under A's stale list"
        );
        let mut set = a.overlay().clone();
        set.set("runner.max_turns", toml::Value::Integer(9));
        a.with_overlay(set)
            .save_at(&rows, tokens, stamp(30))
            .expect("A's publish after its /set lands");
        let held = load_envelope(&path, id, dir.path()).expect("the file");
        assert_eq!(
            held.config.get("runner.max_turns"),
            Some(&toml::Value::Integer(9)),
            "A's own key lands"
        );
        assert_eq!(
            held.config.get("permissions.preset"),
            Some(&toml::Value::String("p2".to_string())),
            "and no other: B's stands"
        );
        let mut older = launched(dch_config::SessionOverlay::new(), Vec::new());
        older = older.with_history(vec!["one".to_string()]);
        older
            .save_at(&rows, tokens, stamp(40))
            .expect("an older envelope lands after the newer recall");
        let held = load_envelope(&path, id, dir.path()).expect("the file");
        assert_eq!(
            held.history,
            vec!["one".to_string(), "two".to_string()],
            "the file's recall as the newer list left it: a prompt it already holds is not added again"
        );
    }

    #[test]
    fn a_clear_s_fresh_saver_records_its_resets_in_its_own_record() {
        // A's `theme=nord` save is pending when `/clear` rotates to a fresh
        // saver: the fresh saver inherits A's overlay, and the clear handler
        // strips the inherited entries. The fresh saver's resets are its
        // own: A's deferred save lands A's theme, where a record shared
        // across the identity change would have carried the reset to A's
        // file and removed the theme the user set there. A same-id relabel
        // shares the record, as a copy must.
        let dir = tempfile::tempdir().expect("tempdir");
        let id = Uuid::new_v4();
        let rows = sample_messages();
        write_envelope(dir.path(), id, stamp(10), &rows[..1]);
        let path = dir.path().join(id.to_string()).join("session.json");
        let mut nord = dch_config::SessionOverlay::new();
        nord.set("display.theme", toml::Value::String("nord".to_string()));
        let a = saver(dir.path(), id).with_overlay(nord.clone());
        let fresh = a
            .with_identity(Uuid::new_v4(), "test-model".to_string())
            .with_title(None)
            .with_permission_mode(None)
            .with_history(Vec::new())
            .with_overlay(dch_config::SessionOverlay::new());
        fresh
            .save_at(&rows, SessionTokens::default(), stamp(20))
            .expect("the fresh session's publish lands under its own file");
        assert!(
            a.rewrite_metadata().expect("A's deferred save lands"),
            "the file stood"
        );
        let held = load_envelope(&path, id, dir.path()).expect("the file");
        assert_eq!(
            held.config.get("display.theme"),
            Some(&toml::Value::String("nord".to_string())),
            "A's theme stands: the fresh saver's reset never reached A's record"
        );
        let mut other = dch_config::SessionOverlay::new();
        other.set("runner.max_turns", toml::Value::Integer(3));
        let _copy = a
            .with_identity(id, "test-model".to_string())
            .with_overlay(other);
        assert!(
            a.rewrite_metadata()
                .expect("A's save lands the copy's change"),
            "the file stood"
        );
        let held = load_envelope(&path, id, dir.path()).expect("the file");
        assert_eq!(
            held.config.get("runner.max_turns"),
            Some(&toml::Value::Integer(3)),
            "a same-id relabel shares the record"
        );
    }

    #[test]
    fn a_transcript_publish_waits_for_the_settings_save_and_lands_after_it() {
        // The interleaving the writer lock exists for: a settings save
        // staged and checked, and a transcript publish from a second saver
        // landing between its check and its replacement — the older staged
        // rows over the newer turn, the write answering success. The
        // publish is released from the save's first read, under the lock,
        // so it cannot land before the lock is held; under the lock it
        // waits while the save reads, checks and replaces, and lands after
        // it: the newer turn and totals stand, in every schedule.
        let dir = tempfile::tempdir().expect("tempdir");
        let id = Uuid::new_v4();
        let rows = sample_messages();
        write_envelope(dir.path(), id, stamp(10), &rows[..1]);
        let path = dir.path().join(id.to_string()).join("session.json");
        let first = saver(dir.path(), id).with_title(Some("the first's title".to_string()));
        let tokens = SessionTokens {
            cumulative_input: 40,
            cumulative_output: 9,
            ..SessionTokens::default()
        };
        let publish_dir = dir.path().to_path_buf();
        let publish_rows = rows.clone();
        let (done_tx, done_rx) = std::sync::mpsc::channel::<()>();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let publish = std::thread::spawn(move || {
            release_rx
                .recv()
                .expect("released once the save holds the lock");
            saver(&publish_dir, id)
                .save_at(&publish_rows, tokens, stamp(20))
                .expect("the second's publish lands");
            done_tx.send(()).expect("the test is listening");
        });
        let waited = std::cell::Cell::new(false);
        let current = || {
            if !waited.replace(true) {
                release_tx
                    .send(())
                    .expect("the publish is waiting to be released");
                assert!(
                    done_rx
                        .recv_timeout(std::time::Duration::from_millis(500))
                        .is_err(),
                    "the publish waits on the lock the save holds"
                );
            }
            load_envelope(&path, id, dir.path())
        };
        assert!(
            first
                .save_metadata(&current)
                .expect("the settings save lands"),
            "the file stood"
        );
        publish.join().expect("the publish thread ends");
        let held = load_envelope(&path, id, dir.path()).expect("the file");
        assert_eq!(
            held.messages, rows,
            "the newer turn stands: the publish landed after the save"
        );
        assert_eq!(held.tokens, tokens, "and its totals");
        assert_eq!(held.saved_at, stamp(20), "under the publish's stamp");
    }

    #[test]
    fn a_settings_save_keeps_another_instance_s_setting_it_never_moved() {
        // Two instances on one session: A tightens the mode and saves it;
        // B, launched from the document as it stood before, commits an
        // unrelated key. B's save puts only the key it moved over the
        // file's settings — A's mode stands where B moved nothing, where
        // its whole block would have put the looser mode back — and the
        // key B removed is gone while A's own key stands.
        let dir = tempfile::tempdir().expect("tempdir");
        let id = Uuid::new_v4();
        let rows = sample_messages();
        let mut launch = dch_config::SessionOverlay::new();
        launch.set("display.theme", toml::Value::String("dark".to_string()));
        launch.set("runner.max_turns", toml::Value::Integer(5));
        write_envelope_with(dir.path(), id, stamp(10), &rows[..1], launch.clone(), None);
        let path = dir.path().join(id.to_string()).join("session.json");
        let launched = |overlay: dch_config::SessionOverlay| {
            saver(dir.path(), id)
                .with_overlay(overlay)
                .with_permission_mode(Some(dch_config::PermissionMode::Auto))
                .settled()
        };
        launched(launch.clone())
            .with_permission_mode(Some(dch_config::PermissionMode::Interactive))
            .rewrite_metadata()
            .expect("A's mode lands");
        let mut committed = launch.clone();
        committed.remove("runner.max_turns");
        committed.set("display.theme", toml::Value::String("nord".to_string()));
        let read = load_envelope(&path, id, dir.path()).expect("B reads the file as it stands");
        launched(launch)
            .with_overlay(committed)
            .write_metadata(&read, &|| load_envelope(&path, id, dir.path()))
            .expect("B's commit lands");
        let held = load_envelope(&path, id, dir.path()).expect("the file");
        assert_eq!(
            held.permission_mode,
            Some(dch_config::PermissionMode::Interactive),
            "A's tightened mode stands"
        );
        assert_eq!(
            held.config.get("display.theme"),
            Some(&toml::Value::String("nord".to_string())),
            "with B's key over it"
        );
        assert!(
            !held.config.contains("runner.max_turns"),
            "and the key B removed gone"
        );
        assert_eq!(held.messages, rows[..1].to_vec(), "the rows as they stood");
    }

    #[test]
    fn a_refused_entry_leaves_by_its_key_and_what_another_saved_meanwhile_stands() {
        // An adoption's saver: built from a document that refused an entry,
        // so the file states an adoption the saver never made. Only the
        // refused key is marked removed. A preset another instance selected,
        // and a prompt it saved, between the resume's read and the cleanup
        // write stand as the file has them: the saver marks the refused key
        // alone and never its block over them. Nothing of the previous
        // session's pending rides along.
        let dir = tempfile::tempdir().expect("tempdir");
        let id = Uuid::new_v4();
        let rows = sample_messages();
        let mut saved = dch_config::SessionOverlay::new();
        saved.set("display.theme", toml::Value::String("nord".to_string()));
        saved.set(
            "runner.max_turns",
            toml::Value::String("not-a-number".to_string()),
        );
        saver(dir.path(), id)
            .with_title(Some("the stored title".to_string()))
            .with_overlay(saved.clone())
            .with_history(vec!["A".to_string()])
            .save_at(&rows[..1], SessionTokens::default(), stamp(10))
            .expect("the file stands as stored, the refused entry in it");
        let path = dir.path().join(id.to_string()).join("session.json");
        let mut adopted = saved;
        adopted.remove("runner.max_turns");
        let resumed = saver(dir.path(), id)
            .with_title(Some("the previous session's title".to_string()))
            .with_overlay(adopted)
            .settled()
            .with_defaults_hash(Some(7))
            .with_overlay_entries_removed(&[(
                vec!["runner".to_string(), "max_turns".to_string()],
                toml::Value::String("not-a-number".to_string()),
            )]);
        let mut preset = dch_config::SessionOverlay::new();
        preset.set("display.theme", toml::Value::String("light".to_string()));
        let other = saver(dir.path(), id)
            .with_overlay(preset)
            .with_history(vec!["A".to_string(), "B".to_string()]);
        assert!(
            other
                .rewrite_metadata()
                .expect("another instance's save lands"),
            "the file stood"
        );
        assert!(
            resumed.rewrite_metadata().expect("the cleanup write lands"),
            "the file stood"
        );
        let held = load_envelope(&path, id, dir.path()).expect("the file");
        assert!(
            held.config.get("runner.max_turns").is_none(),
            "the refused entry is gone: {:?}",
            held.config.entries()
        );
        assert_eq!(
            held.config.get("display.theme"),
            Some(&toml::Value::String("light".to_string())),
            "the preset another instance selected stands, not the saver's copy of an earlier read"
        );
        assert_eq!(
            held.history,
            vec!["A".to_string(), "B".to_string()],
            "and the prompt it saved"
        );
        assert_eq!(held.defaults_hash, Some(7), "the hash the launch read");
        assert_eq!(
            held.title,
            Some("the stored title".to_string()),
            "nothing of the previous session's pending rides along: the file's title stands"
        );
    }

    #[test]
    fn a_settings_save_forgets_what_it_landed_so_a_later_one_writes_only_what_moved_since() {
        // B commits a key and the save lands; A then changes that key and
        // saves; B commits a title. B's second save has nothing recorded of
        // the key — the first save forgot it once it landed — so A's value
        // stands, where a re-application of B's whole record would put B's
        // older value back.
        let dir = tempfile::tempdir().expect("tempdir");
        let id = Uuid::new_v4();
        let rows = sample_messages();
        write_envelope(dir.path(), id, stamp(10), &rows[..1]);
        let mut theme = dch_config::SessionOverlay::new();
        theme.set("display.theme", toml::Value::String("nord".to_string()));
        let b = saver(dir.path(), id).settled().with_overlay(theme);
        let b_live = b.with_identity(id, "test-model".to_string());
        b.rewrite_metadata().expect("B's key lands");
        let mut other = dch_config::SessionOverlay::new();
        other.set("display.theme", toml::Value::String("gruvbox".to_string()));
        saver(dir.path(), id)
            .settled()
            .with_overlay(other)
            .rewrite_metadata()
            .expect("A's key lands");
        b_live
            .with_title(Some("B's title".to_string()))
            .rewrite_metadata()
            .expect("B's title lands");
        let held = load_envelope(
            &dir.path().join(id.to_string()).join("session.json"),
            id,
            dir.path(),
        )
        .expect("the file");
        assert_eq!(
            held.config.get("display.theme"),
            Some(&toml::Value::String("gruvbox".to_string())),
            "A's value stands under B's later save"
        );
        assert_eq!(held.title.as_deref(), Some("B's title"));
    }

    #[test]
    fn a_settings_save_over_a_document_another_saver_replaced_keeps_its_rows_and_totals() {
        // Two instances on one session file: the first reads for a
        // settings save, the second lands a turn, the first replaces. Under
        // the rename the first finds the stamp moved, reads the newer
        // document, and puts its envelope over the second's rows and
        // totals — the file holds the turn and the settings both, where a
        // replacement of the document as read would have taken the turn
        // away.
        let dir = tempfile::tempdir().expect("tempdir");
        let id = Uuid::new_v4();
        let rows = sample_messages();
        let first_turn = rows[..1].to_vec();
        let both_turns = rows;
        write_envelope(dir.path(), id, stamp(10), &first_turn);
        let path = dir.path().join(id.to_string()).join("session.json");
        let first = saver(dir.path(), id).with_title(Some("the first's title".to_string()));
        let second = saver(dir.path(), id);
        let tokens = SessionTokens {
            cumulative_input: 40,
            cumulative_output: 9,
            ..SessionTokens::default()
        };
        let read = load_envelope(&path, id, dir.path()).expect("the document as read");
        let landed = std::cell::Cell::new(false);
        let current = || {
            if !landed.replace(true) {
                second
                    .save_at(&both_turns, tokens, stamp(20))
                    .expect("the second lands a turn between the read and the write");
            }
            load_envelope(&path, id, dir.path())
        };
        first
            .write_metadata(&read, &current)
            .expect("the settings save lands over the newer document");
        let held = load_envelope(&path, id, dir.path()).expect("the file");
        assert_eq!(held.messages, both_turns, "the second's rows stand");
        assert_eq!(held.tokens, tokens, "and its totals");
        assert_eq!(held.saved_at, stamp(20), "under the second's stamp");
        assert_eq!(
            held.title.as_deref(),
            Some("the first's title"),
            "with the first's envelope over them"
        );
    }

    #[test]
    fn a_settings_save_whose_document_moves_twice_refuses_and_leaves_the_newer_file_standing() {
        // The same two savers, and the second writing under every read:
        // the first re-applies once, as the pin above holds, and a second
        // move is refused — the save fails with the error the writer
        // reports, the staged replacement never lands, and the file holds
        // the second's latest rows with none of the first's envelope.
        let dir = tempfile::tempdir().expect("tempdir");
        let id = Uuid::new_v4();
        let rows = sample_messages();
        write_envelope(dir.path(), id, stamp(10), &rows[..1]);
        let path = dir.path().join(id.to_string()).join("session.json");
        let first = saver(dir.path(), id).with_title(Some("the first's title".to_string()));
        let second = saver(dir.path(), id);
        let read = load_envelope(&path, id, dir.path()).expect("the document as read");
        let writes = std::cell::Cell::new(0);
        let current = || {
            let write = writes.get() + 1;
            writes.set(write);
            second
                .save_at(&rows, SessionTokens::default(), stamp(20 + write))
                .expect("the second writes under the read");
            load_envelope(&path, id, dir.path())
        };
        let refused = first
            .write_metadata(&read, &current)
            .expect_err("a document that moved twice is refused");
        assert!(
            matches!(refused, SessionError::Moved(moved) if moved == id),
            "{refused}"
        );
        let held = load_envelope(&path, id, dir.path()).expect("the file");
        assert_eq!(held.messages, rows, "the second's latest rows stand");
        assert_eq!(held.title, None, "and the first's envelope never landed");
        let mut left: Vec<String> = std::fs::read_dir(dir.path().join(id.to_string()))
            .expect("the session dir")
            .map(|entry| {
                entry
                    .expect("an entry")
                    .file_name()
                    .to_string_lossy()
                    .into_owned()
            })
            .collect();
        left.sort();
        assert_eq!(
            left,
            ["session.json", "session.lock"],
            "the staged replacement left nothing behind, the writer lock beside the file"
        );
    }

    #[test]
    fn save_load_round_trips_interleaved_blocks() {
        let dir = tempfile::tempdir().expect("tempdir");
        let id = Uuid::new_v4();
        let messages = sample_messages();
        saver(dir.path(), id)
            .save(&messages, SessionTokens::default())
            .expect("save");
        let loaded = load(dir.path(), id).expect("load");
        assert_eq!(
            loaded, messages,
            "variants, blocks, and ordering survive the round trip"
        );
    }

    #[test]
    fn a_titled_saver_round_trips_its_name_through_the_listing() {
        // The envelope's title field, both directions through real
        // serialization: a titled saver's save lands the name in the
        // file, the listing and the load read it back out, and an
        // envelope written before the field existed loads untitled.
        let dir = tempfile::tempdir().expect("tempdir");
        let id = Uuid::new_v4();
        saver(dir.path(), id)
            .with_title(Some("Fix the login loop".to_string()))
            .save(&sample_messages(), SessionTokens::default())
            .expect("the titled save lands");

        let summaries = list_sessions_in(dir.path()).expect("the listing reads the root");
        let summary = summaries.first().expect("the saved session lists");
        assert_eq!(
            summary.title.as_deref(),
            Some("Fix the login loop"),
            "the name a session was saved under is the name the listing shows"
        );
        let loaded = load_with_meta_in(id, dir.path()).expect("the envelope loads");
        assert_eq!(
            loaded.title.as_deref(),
            Some("Fix the login loop"),
            "the load carries the same name to the resume path"
        );

        let legacy = Uuid::new_v4();
        let path = dir.path().join(legacy.to_string()).join("session.json");
        std::fs::create_dir_all(path.parent().expect("the session dir")).expect("mkdir");
        std::fs::write(
            &path,
            format!(
                "{{\"format\":\"{FORMAT}\",\"session_id\":\"{legacy}\",\
                 \"model\":\"test-model\",\"saved_at\":\"2026-09-16T12:00:00Z\",\
                 \"messages\":[],\"tokens\":{{\"cumulative_input\":0,\
                 \"cumulative_output\":0}}}}"
            ),
        )
        .expect("write a title-less envelope");
        assert_eq!(
            load_with_meta_in(legacy, dir.path())
                .expect("the legacy envelope loads")
                .title,
            None,
            "an envelope written before titles existed reads as untitled"
        );
    }

    #[test]
    fn a_saver_round_trips_its_naming_subject_through_the_envelope() {
        // The envelope's naming-subject field, both directions through real
        // serialization: a saver that recorded the task-only subject lands
        // it in the file and the load reads it back for the resume, and an
        // envelope written before the field existed loads without one — the
        // naming path then falls back to the history's own reading.
        let dir = tempfile::tempdir().expect("tempdir");
        let id = Uuid::new_v4();
        saver(dir.path(), id)
            .with_naming_subject(Some("fill the tax form".to_string()))
            .save(&sample_messages(), SessionTokens::default())
            .expect("the subject-bearing save lands");
        let loaded = load_with_meta_in(id, dir.path()).expect("the envelope loads");
        assert_eq!(
            loaded.naming_subject.as_deref(),
            Some("fill the tax form"),
            "the task-only subject rides the envelope to the resume path"
        );
        assert_eq!(
            loaded.title, None,
            "a recorded subject names no title: the retry is still owed"
        );

        let legacy = Uuid::new_v4();
        let path = dir.path().join(legacy.to_string()).join("session.json");
        std::fs::create_dir_all(path.parent().expect("the session dir")).expect("mkdir");
        std::fs::write(
            &path,
            format!(
                "{{\"format\":\"{FORMAT}\",\"session_id\":\"{legacy}\",\
                 \"model\":\"test-model\",\"saved_at\":\"2026-09-16T12:00:00Z\",\
                 \"messages\":[],\"tokens\":{{\"cumulative_input\":0,\
                 \"cumulative_output\":0}}}}"
            ),
        )
        .expect("write a subject-less envelope");
        assert_eq!(
            load_with_meta_in(legacy, dir.path())
                .expect("the legacy envelope loads")
                .naming_subject,
            None,
            "an envelope written before the field existed reads without a subject"
        );
    }

    #[test]
    fn the_message_count_skips_steered_rows() {
        // The listing's MSGS column names the user's submissions —
        // one per prompt. Steered echo rows are the session's own
        // words riding the transcript as user rows (a steer the run
        // read, a hook-injected reminder), and counting them would
        // tell the user they submitted prompts they never typed.
        let dir = tempfile::tempdir().expect("tempdir");
        let id = Uuid::new_v4();
        let messages = vec![
            dch_tui::TuiMessage::User {
                text: "the first prompt".to_string(),
                timestamp: chrono::Utc::now(),
                steered: false,
                unsent: false,
            },
            dch_tui::TuiMessage::User {
                text: "a steer the run read".to_string(),
                timestamp: chrono::Utc::now(),
                steered: true,
                unsent: false,
            },
            dch_tui::TuiMessage::User {
                text: "the second prompt".to_string(),
                timestamp: chrono::Utc::now(),
                steered: false,
                unsent: false,
            },
        ];
        crate::session::SessionSaver::with_base_dir(id, "m".to_string(), dir.path().to_path_buf())
            .save(&messages, crate::session::SessionTokens::default())
            .expect("save");
        let listed = list_sessions_in(dir.path()).expect("list");
        assert_eq!(
            listed.first().expect("the one session").user_message_count,
            2,
            "only the submitted prompts count — the steered row is \
             the session's own word, not the user's"
        );
    }

    #[test]
    fn the_recorded_workdir_round_trips_a_save_and_listing() {
        // The envelope's workdir names where the conversation ran; the
        // listing surfaces it for the session picker. A save records it
        // through with_workdir, the listing reads it back, and a legacy
        // file predating the field lists none.
        let dir = tempfile::tempdir().expect("tempdir");
        let id = Uuid::new_v4();
        let workdir = std::path::Path::new("/tmp/dch-session-workdir");
        crate::session::SessionSaver::with_base_dir(
            id,
            "test-model".to_string(),
            dir.path().to_path_buf(),
        )
        .with_workdir(workdir)
        .save(&sample_messages(), SessionTokens::default())
        .expect("save");
        let listed = list_sessions_in(dir.path()).expect("list");
        assert_eq!(
            listed.first().expect("the one session").workdir,
            Some(workdir.display().to_string()),
            "the listing carries the recorded workdir"
        );

        // A legacy envelope predating the field lists no workdir.
        let path = dir.path().join(id.to_string()).join("session.json");
        let mut envelope: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).expect("read")).expect("parse");
        envelope
            .as_object_mut()
            .expect("the envelope is an object")
            .remove("workdir");
        std::fs::write(&path, envelope.to_string()).expect("rewrite the legacy shape");
        let listed = list_sessions_in(dir.path()).expect("list the legacy file");
        assert_eq!(
            listed.first().expect("the one session").workdir,
            None,
            "a legacy envelope without the field lists no workdir"
        );
    }

    #[test]
    fn token_totals_survive_a_save_and_default_for_legacy_files() {
        let dir = tempfile::tempdir().expect("tempdir");
        let id = Uuid::new_v4();
        let totals = SessionTokens {
            cumulative_input: 12_345,
            cumulative_output: 678,
            last_input_tokens: 54_321,
            context_tokens: 45_678,
        };
        crate::session::SessionSaver::with_base_dir(
            id,
            "test-model".to_string(),
            dir.path().to_path_buf(),
        )
        .save(&sample_messages(), totals)
        .expect("save");
        let loaded = load_with_meta_in(id, dir.path()).expect("load").tokens;
        assert_eq!(loaded, totals, "the accounting rides the envelope");
        let listed = list_sessions_in(dir.path()).expect("list");
        assert_eq!(
            listed.first().expect("the one session").context_tokens,
            45_678,
            "the listing carries the context estimate the status bar \
             fills against — not the lifetime spend"
        );

        // A file saved before totals existed parses to zeros: the
        // envelope omits the key entirely, as the old writer did.
        let legacy = r#"{"format":"dch.v1","session_id":"ID","model":"m","saved_at":"2026-01-01T00:00:00Z","messages":[]}"#;
        let legacy_id = Uuid::new_v4();
        let legacy_dir = dir.path().join(legacy_id.to_string());
        std::fs::create_dir_all(&legacy_dir).expect("legacy dir");
        std::fs::write(
            legacy_dir.join("session.json"),
            legacy.replace("ID", &legacy_id.to_string()),
        )
        .expect("legacy file");
        let legacy_tokens = load_with_meta_in(legacy_id, dir.path())
            .expect("load legacy")
            .tokens;
        assert_eq!(
            legacy_tokens,
            SessionTokens::default(),
            "a pre-totals file reads as zero and keeps accumulating"
        );
    }

    #[test]
    fn envelope_fields_survive_a_save() {
        let dir = tempfile::tempdir().expect("tempdir");
        let id = Uuid::new_v4();
        saver(dir.path(), id)
            .save(&sample_messages(), SessionTokens::default())
            .expect("save");
        let raw = std::fs::read_to_string(dir.path().join(id.to_string()).join("session.json"))
            .expect("read raw");
        assert!(raw.contains(r#""format": "dch.v1""#), "tag written: {raw}");
        assert!(raw.contains(&format!("\"{id}\"")), "id written: {raw}");
        assert!(raw.contains("test-model"), "model written: {raw}");
        assert!(
            raw.contains("saved_at"),
            "the save stamp is part of the envelope: {raw}"
        );
    }

    #[test]
    fn the_file_lands_at_sessions_uuid_session_json() {
        let dir = tempfile::tempdir().expect("tempdir");
        let id = Uuid::new_v4();
        let path = dir.path().join(id.to_string()).join("session.json");
        assert!(!path.exists(), "nothing saved yet");
        saver(dir.path(), id)
            .save(&sample_messages(), SessionTokens::default())
            .expect("save into a missing directory");
        assert!(path.is_file(), "the layout is sessions/<uuid>/session.json");
    }

    #[test]
    fn an_atomic_save_leaves_no_temp_file() {
        let dir = tempfile::tempdir().expect("tempdir");
        let id = Uuid::new_v4();
        saver(dir.path(), id)
            .save(&sample_messages(), SessionTokens::default())
            .expect("save");
        let mut entries: Vec<String> = std::fs::read_dir(dir.path().join(id.to_string()))
            .expect("the session dir")
            .filter_map(|entry| {
                entry
                    .ok()
                    .and_then(|e| e.file_name().to_str().map(str::to_string))
            })
            .collect();
        entries.sort();
        assert_eq!(
            entries,
            ["session.json", "session.lock"],
            "the rename consumed the temp file; the writer lock sits beside the file"
        );
    }

    #[test]
    fn a_rapid_second_save_wins() {
        let dir = tempfile::tempdir().expect("tempdir");
        let id = Uuid::new_v4();
        let saver = saver(dir.path(), id);
        saver
            .save(&sample_messages(), SessionTokens::default())
            .expect("first save");
        let second = vec![TuiMessage::User {
            text: "second".to_string(),
            timestamp: chrono::Utc::now(),
            steered: false,
            unsent: false,
        }];
        saver
            .save(&second, SessionTokens::default())
            .expect("second save");
        assert_eq!(
            load(dir.path(), id).expect("load"),
            second,
            "the newest write is what loads"
        );
    }

    #[test]
    fn load_reports_a_missing_session_as_not_found() {
        let dir = tempfile::tempdir().expect("tempdir");
        let id = Uuid::new_v4();
        let err = load_envelope(
            &dir.path().join(id.to_string()).join("session.json"),
            id,
            dir.path(),
        )
        .map(|stored| stored.messages)
        .expect_err("nothing was saved");
        assert!(
            matches!(&err, SessionError::NotFound(missing) if *missing == id),
            "a missing file is typed NotFound, got {err:?}"
        );
    }

    #[test]
    fn a_stray_file_where_the_session_directory_would_be_is_not_found() {
        let dir = tempfile::tempdir().expect("tempdir");
        let id = Uuid::new_v4();
        // A regular file squatting on the directory name: reading
        // <id>/session.json fails with ENOTDIR, not ENOENT. The root is
        // sound, so this is the same "nothing resumable" fact as a
        // missing id — not a layout worth stopping for.
        std::fs::write(dir.path().join(id.to_string()), "not a directory")
            .expect("write the stray file");
        let err = load_envelope(
            &dir.path().join(id.to_string()).join("session.json"),
            id,
            dir.path(),
        )
        .map(|stored| stored.messages)
        .expect_err("no session can exist under the id");
        assert!(
            matches!(&err, SessionError::NotFound(missing) if *missing == id),
            "an unreachable path is typed NotFound like an absent one, got {err:?}"
        );
    }

    #[test]
    fn a_regular_file_where_the_sessions_root_belongs_is_an_io_failure() {
        // ENOTDIR with the root itself as the broken component is a
        // broken sessions layout, not a missing session: degrading to
        // fresh would hand the run a session id whose every later save
        // fails against the same file root, losing the transcript
        // silently. The load must surface Io — the arm resume exits on.
        let root = tempfile::NamedTempFile::new().expect("the root as a regular file");
        let id = Uuid::new_v4();
        let err = load_envelope(
            &root.path().join(id.to_string()).join("session.json"),
            id,
            root.path(),
        )
        .map(|stored| stored.messages)
        .expect_err("no session can load under a file root");
        assert!(
            matches!(err, SessionError::Io(ref io_err) if io_err.kind() == std::io::ErrorKind::NotADirectory),
            "the broken root is typed Io, got {err:?}"
        );
    }

    #[test]
    fn load_reports_garbage_as_corrupt() {
        let dir = tempfile::tempdir().expect("tempdir");
        let id = Uuid::new_v4();
        let path = dir.path().join(id.to_string()).join("session.json");
        std::fs::create_dir_all(path.parent().expect("dir")).expect("mkdir");
        std::fs::write(&path, "{not valid json").expect("write garbage");
        let err = load_envelope(&path, id, dir.path())
            .map(|stored| stored.messages)
            .expect_err("garbage must fail");
        assert!(
            matches!(err, SessionError::Corrupt(_)),
            "garbage is typed Corrupt, got {err:?}"
        );
    }

    #[test]
    fn load_reports_a_wrong_shape_as_corrupt() {
        let dir = tempfile::tempdir().expect("tempdir");
        let id = Uuid::new_v4();
        let path = dir.path().join(id.to_string()).join("session.json");
        std::fs::create_dir_all(path.parent().expect("dir")).expect("mkdir");
        std::fs::write(&path, r#"{"wrong":"shape"}"#).expect("write a wrong shape");
        let err = load_envelope(&path, id, dir.path())
            .map(|stored| stored.messages)
            .expect_err("a wrong shape must fail");
        assert!(
            matches!(err, SessionError::Corrupt(_)),
            "a wrong shape is typed Corrupt, got {err:?}"
        );
    }

    #[test]
    fn load_refuses_an_unknown_format_tag() {
        let dir = tempfile::tempdir().expect("tempdir");
        let id = Uuid::new_v4();
        let path = dir.path().join(id.to_string()).join("session.json");
        std::fs::create_dir_all(path.parent().expect("dir")).expect("mkdir");
        let future = format!(
            "{{\"format\":\"dch.v9\",\"session_id\":\"{id}\",\"model\":\"m\",\"saved_at\":\"2026-09-16T12:00:00Z\",\"messages\":[]}}"
        );
        std::fs::write(&path, future).expect("write a future format");
        let err = load_envelope(&path, id, dir.path())
            .map(|stored| stored.messages)
            .expect_err("an unknown tag must be refused");
        assert!(
            matches!(&err, SessionError::Corrupt(msg) if msg.contains("dch.v9")),
            "an unknown format tag is Corrupt, got {err:?}"
        );
    }

    #[test]
    fn list_sessions_on_an_empty_base_is_empty() {
        let dir = tempfile::tempdir().expect("tempdir");
        assert_eq!(
            list_sessions_in(dir.path()).expect("list"),
            Vec::new(),
            "an empty root lists nothing"
        );
        let missing = dir.path().join("never-created");
        assert_eq!(
            list_sessions_in(&missing).expect("list"),
            Vec::new(),
            "a missing root lists nothing"
        );
    }

    #[cfg(unix)]
    #[test]
    fn an_inaccessible_sessions_root_reports_the_io_error() {
        use std::os::unix::fs::PermissionsExt as _;
        if unsafe { libc::getuid() } == 0 {
            // Root ignores directory permissions, so the lock this
            // test forces would not block the stat it probes.
            return;
        }
        let parent = tempfile::tempdir().expect("tempdir");
        let root = parent.path().join("sessions");
        std::fs::create_dir_all(&root).expect("mkdir");
        let mut locked = std::fs::metadata(parent.path())
            .expect("the parent")
            .permissions();
        locked.set_mode(0o000);
        std::fs::set_permissions(parent.path(), locked).expect("lock the parent");
        let listed = list_sessions_in(&root);
        let mut open = std::fs::metadata(parent.path())
            .expect("the parent")
            .permissions();
        open.set_mode(0o755);
        std::fs::set_permissions(parent.path(), open).expect("unlock the parent");
        assert!(
            matches!(listed, Err(SessionError::Io(_))),
            "a root the process cannot reach is an error, not an empty listing: {listed:?}"
        );
    }

    #[test]
    fn list_sessions_sorts_newest_first() {
        let dir = tempfile::tempdir().expect("tempdir");
        let oldest = Uuid::new_v4();
        let middle = Uuid::new_v4();
        let newest = Uuid::new_v4();
        write_envelope(dir.path(), oldest, stamp(0), &sample_messages());
        write_envelope(dir.path(), newest, stamp(40), &sample_messages());
        write_envelope(dir.path(), middle, stamp(20), &sample_messages());
        let listed = list_sessions_in(dir.path()).expect("list");
        let ids: Vec<Uuid> = listed.iter().map(|summary| summary.id).collect();
        assert_eq!(
            ids,
            vec![newest, middle, oldest],
            "summaries arrive newest-first"
        );
    }

    #[test]
    fn list_sessions_skips_a_corrupt_sibling() {
        let dir = tempfile::tempdir().expect("tempdir");
        let good = Uuid::new_v4();
        let bad = Uuid::new_v4();
        write_envelope(dir.path(), good, stamp(0), &sample_messages());
        let bad_path = dir.path().join(bad.to_string()).join("session.json");
        std::fs::create_dir_all(bad_path.parent().expect("dir")).expect("mkdir");
        std::fs::write(&bad_path, "{broken").expect("write a corrupt sibling");
        let listed = list_sessions_in(dir.path()).expect("list");
        let ids: Vec<Uuid> = listed.iter().map(|summary| summary.id).collect();
        assert_eq!(ids, vec![good], "the corrupt sibling is skipped, not fatal");
    }

    #[test]
    fn list_sessions_ignores_non_uuid_directories() {
        let dir = tempfile::tempdir().expect("tempdir");
        let stray = dir.path().join("not-a-uuid");
        std::fs::create_dir_all(&stray).expect("mkdir");
        std::fs::write(stray.join("session.json"), "{}").expect("filler");
        let good = Uuid::new_v4();
        write_envelope(dir.path(), good, stamp(0), &sample_messages());
        let listed = list_sessions_in(dir.path()).expect("list");
        let ids: Vec<Uuid> = listed.iter().map(|summary| summary.id).collect();
        assert_eq!(ids, vec![good], "only UUID-named directories count");
    }

    #[test]
    fn list_sessions_skips_a_non_canonical_uuid_directory_name() {
        let dir = tempfile::tempdir().expect("tempdir");
        let reachable = Uuid::new_v4();
        write_envelope(dir.path(), reachable, stamp(0), &sample_messages());
        // The same id in a spelling resume would never build: the
        // canonical form is the only address the loader has.
        let mangled = Uuid::new_v4();
        write_envelope(dir.path(), mangled, stamp(10), &sample_messages());
        let upper = dir.path().join(mangled.to_string().to_uppercase());
        std::fs::rename(dir.path().join(mangled.to_string()), &upper).expect("rename");
        let listed = list_sessions_in(dir.path()).expect("list");
        let ids: Vec<Uuid> = listed.iter().map(|summary| summary.id).collect();
        assert_eq!(
            ids,
            vec![reachable],
            "a non-canonical name lists nothing — its id would not reach it on resume"
        );
    }

    #[test]
    fn list_sessions_counts_messages() {
        let dir = tempfile::tempdir().expect("tempdir");
        let id = Uuid::new_v4();
        let messages = sample_messages();
        let expected = messages
            .iter()
            .filter(|message| matches!(message, dch_tui::TuiMessage::User { .. }))
            .count();
        write_envelope(dir.path(), id, stamp(0), &messages);
        let listed = list_sessions_in(dir.path()).expect("list");
        assert_eq!(
            listed.first().expect("the one session").user_message_count,
            expected,
            "the summary counts the user's turns, not every entry"
        );
    }

    #[test]
    fn an_empty_transcript_saves_and_loads() {
        let dir = tempfile::tempdir().expect("tempdir");
        let id = Uuid::new_v4();
        saver(dir.path(), id)
            .save(&[], SessionTokens::default())
            .expect("save empty");
        assert_eq!(
            load(dir.path(), id).expect("load"),
            Vec::new(),
            "an empty transcript round-trips"
        );
    }

    #[test]
    fn the_on_disk_tags_are_the_frozen_schema() {
        let dir = tempfile::tempdir().expect("tempdir");
        let id = Uuid::new_v4();
        saver(dir.path(), id)
            .save(&sample_messages(), SessionTokens::default())
            .expect("save");
        let raw = std::fs::read_to_string(dir.path().join(id.to_string()).join("session.json"))
            .expect("read raw");
        assert!(
            raw.contains(r#""role": "user""#),
            "message tags are the frozen role tags: {raw}"
        );
        assert!(
            raw.contains(r#""type": "tool""#),
            "block tags are the frozen type tags: {raw}"
        );
    }

    #[test]
    fn a_copied_transcript_lists_under_its_directory_identity() {
        let dir = tempfile::tempdir().expect("tempdir");
        let original = Uuid::new_v4();
        write_envelope(dir.path(), original, stamp(0), &sample_messages());
        let copy = Uuid::new_v4();
        let copy_dir = dir.path().join(copy.to_string());
        std::fs::create_dir_all(&copy_dir).expect("mkdir");
        std::fs::copy(
            dir.path().join(original.to_string()).join("session.json"),
            copy_dir.join("session.json"),
        )
        .expect("copy the transcript");

        let listed = list_sessions_in(dir.path()).expect("list");
        let ids: Vec<Uuid> = listed.iter().map(|summary| summary.id).collect();
        assert!(
            ids.contains(&original) && ids.contains(&copy),
            "each directory lists under its own identity: {ids:?}"
        );
        assert_eq!(
            ids.len(),
            2,
            "a copied transcript does not duplicate the envelope's identity"
        );
    }

    /// A working set carrying a real tool-call id, as a tool-using
    /// turn leaves in the engine's committed history.
    fn machine_history() -> Vec<loopctl::message::Message> {
        use loopctl::message::Message;
        use loopctl::message::MessagePart;
        use loopctl::message::Role;
        vec![
            Message::new(Role::User, vec![MessagePart::text("read the note")]),
            Message::new(
                Role::Assistant,
                vec![MessagePart::tool_call(
                    "call_7f3a",
                    "Read",
                    serde_json::json!({"path": "note.txt"}),
                )],
            ),
        ]
    }

    /// The JSON rendering of a message list, for value equality.
    ///
    /// Messages are `#[non_exhaustive]` without `PartialEq`, but they
    /// are serializable — comparing renderings is the same equality
    /// a round trip must preserve, byte for byte.
    fn rendered(messages: &[loopctl::message::Message]) -> serde_json::Value {
        serde_json::to_value(messages).expect("messages serialize")
    }

    #[test]
    fn a_machine_snapshot_round_trips_its_compaction_count() {
        // The count is the headless transcript's only compaction
        // witness: what the saver writes is what the resume guard's
        // exemption reads, and a pre-count file loads as zero.
        let dir = tempfile::tempdir().expect("tempdir");
        let id = Uuid::new_v4();
        write_envelope(dir.path(), id, stamp(10), &sample_messages());
        saver(dir.path(), id)
            .save_machine(&machine_history(), stamp(10), 3, MachinePairing::Display)
            .expect("machine saved");
        let restored = load_machine_in(id, dir.path(), stamp(10), 0).expect("a fresh pair loads");
        assert_eq!(restored.1, 3, "the count survives the round trip");
        assert_eq!(
            restored.0.len(),
            machine_history().len(),
            "the count rides beside the history it describes"
        );
    }

    #[test]
    fn a_machine_snapshot_restores_the_working_set_exactly() {
        let dir = tempfile::tempdir().expect("tempdir");
        let id = Uuid::new_v4();
        write_envelope(dir.path(), id, stamp(10), &sample_messages());
        saver(dir.path(), id)
            .save_machine(&machine_history(), stamp(10), 0, MachinePairing::Display)
            .expect("machine saved");
        let restored = load_machine_in(id, dir.path(), stamp(10), 0).expect("a fresh pair loads");
        assert_eq!(rendered(&restored.0), rendered(&machine_history()));
        assert!(
            restored
                .0
                .iter()
                .flat_map(|message| &message.parts)
                .any(|part| matches!(part, loopctl::message::MessagePart::ToolCall { id, .. } if id == "call_7f3a")),
            "the model-issued call id survives the round trip"
        );
    }

    #[test]
    fn a_stale_pair_degrades_to_derive() {
        let dir = tempfile::tempdir().expect("tempdir");
        let id = Uuid::new_v4();
        saver(dir.path(), id)
            .save_machine(&machine_history(), stamp(10), 0, MachinePairing::Display)
            .expect("machine saved");
        write_envelope(dir.path(), id, stamp(20), &sample_messages());
        assert!(
            load_machine_in(id, dir.path(), stamp(20), 0).is_none(),
            "a snapshot older than the display file must not seed the resume"
        );
    }

    #[test]
    fn call_ids_survive_a_second_save_resume_cycle() {
        let dir = tempfile::tempdir().expect("tempdir");
        let id = Uuid::new_v4();
        let keeper = saver(dir.path(), id);
        keeper
            .save_machine(&machine_history(), stamp(10), 0, MachinePairing::Display)
            .expect("first machine save");
        write_envelope(dir.path(), id, stamp(10), &sample_messages());
        let first = load_machine_in(id, dir.path(), stamp(10), 0).expect("first cycle loads");
        keeper
            .save_machine(&first.0, stamp(30), first.1, MachinePairing::Display)
            .expect("second machine save");
        write_envelope(dir.path(), id, stamp(30), &sample_messages());
        let second = load_machine_in(id, dir.path(), stamp(30), 0).expect("second cycle loads");
        assert_eq!(
            rendered(&first.0),
            rendered(&second.0),
            "a save-resume-save cycle keeps the working set byte-stable"
        );
    }

    #[test]
    fn an_unknown_machine_format_degrades_to_derive() {
        let dir = tempfile::tempdir().expect("tempdir");
        let id = Uuid::new_v4();
        write_envelope(dir.path(), id, stamp(10), &sample_messages());
        // A complete envelope with an alien tag: the parse succeeds, so
        // the refusal below is genuinely the format check's verdict.
        std::fs::write(
            dir.path().join(id.to_string()).join("machine.json"),
            "{\"format\": \"dch.machine.v99\", \"saved_at\": \"2026-09-16T12:10:00Z\", \
             \"messages\": [], \"compactions\": 0}",
        )
        .expect("alien machine file written");
        assert!(
            load_machine_in(id, dir.path(), stamp(10), 0).is_none(),
            "an unknown tag degrades to the derive walk, never a guess"
        );
    }
}
