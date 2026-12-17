//! Editing the defaults file one key at a time.
//!
//! The default-changing commands' writer: it re-reads the file at the
//! moment of the write, changes one key in place with [`toml_edit`] so
//! every other byte — comments and the file's own line endings included —
//! survives — a multi-line string's body byte for byte, the lines in the
//! file's own line-ending convention, a file of mixed conventions in its
//! first line's — validates the edited
//! document through the loader's own entry point, and lands it atomically
//! with the same staging discipline the whole-document save uses. Nothing
//! session-scoped ever reaches this path: the defaults file changes only
//! by an explicit change-the-default command.

use std::path::{Path, PathBuf};

use super::save::{dangling_link, is_dangling_symlink, is_symlink};
use super::{DchConfig, DchConfigError};

/// Set one default in the file the session loaded, and answer the new defaults.
///
/// The file written is the one the session loaded: `source` — the path the
/// loader carried out — when one stood, else the local file if one stands
/// in `dir`, else the canonical `config.toml`. The file is re-read now, so
/// a change a parallel session landed microseconds ago is preserved rather
/// than overwritten by a stale startup copy; the one key is edited in
/// place, so every comment and every other line keeps its bytes; the
/// edited document is validated before anything is staged, so a write may
/// never land a config the next load would refuse; and the write is atomic
/// and owner-only, exactly as a whole save is. The config answered with is
/// the edited document as loaded back — the caller's new defaults, ready
/// to re-resolve the session against.
///
/// # Errors
///
/// Returns [`DchConfigError::Io`] when the file cannot be read, the staged
/// write fails, or another edit holds the file's lock past its wait — in
/// the last case nothing is read or written — [`DchConfigError::Invalid`]
/// when the file no longer
/// parses as TOML or the edited document fails the loader's validation —
/// in either case nothing is written — and the link refusals the atomic
/// save raises when the target (or its directory) is a dangling or
/// unresolvable symlink.
pub fn set_default(
    source: Option<&Path>,
    dir: &Path,
    key: &str,
    value: &toml::Value,
) -> Result<WrittenDefaults, DchConfigError> {
    edit_default(source, dir, key == "api.model", |document| {
        let item = item_for(value, key)?;
        assign(document, key, item)?;
        Ok(true)
    })
    .map(|(config, defaults_hash, _)| WrittenDefaults {
        config,
        defaults_hash,
    })
}

/// The defaults a write landed, with the hash a session records from it.
///
/// `config` is the edited document as loaded back — the caller's new
/// defaults, ready to re-resolve the session against. `defaults_hash` is
/// the hash of the file's own text as written, the eight bytes the
/// session stamps so the next resume can say when the defaults moved.
#[derive(Debug, Clone)]
pub struct WrittenDefaults {
    /// The edited document as loaded back.
    ///
    /// The defaults the session now follows: resolved from the file as
    /// it stands after the edit, so the caller's re-resolve reads what a
    /// fresh launch would.
    pub config: DchConfig,

    /// The hash of the written file's text.
    ///
    /// Eight bytes naming the bytes on disk, stamped into the session
    /// envelope so a later resume can say when the defaults moved.
    pub defaults_hash: u64,
}

/// The position a removal's key walk stands at.
///
/// The walk descends every parent, standard tables and inline tables
/// alike — an inline section one level up still holds the leaf, and a
/// deeper inline section is walked through the same way — so a key
/// spelled through nested sections is removed wherever the file spelled
/// it, whatever the loader makes of that spelling. Moving the position
/// by value keeps the mutable borrows flowing down the path.
enum Spot<'a> {
    /// A standard `[section]` table the walk stands in.
    ///
    /// The header's own table: its children are the keys under the
    /// header and the tables nested below it, each reachable by name.
    Table(&'a mut toml_edit::Table),

    /// An inline `{ ... }` section the walk stands in.
    ///
    /// A table written in braces on one line; its children are the
    /// comma-separated keys inside the braces, and the walk descends
    /// them exactly as a header's.
    Inline(&'a mut toml_edit::InlineTable),
}

impl Spot<'_> {
    /// Step one parent deeper along the removal's key path.
    ///
    /// Answers `None` when the parent is absent, or when it is something
    /// the walk cannot descend through: a scalar where a section was
    /// expected, or an array of tables, the one shape the command surface
    /// never reshapes one key at a time. A parent that is a standard
    /// table keeps the walk in the header's shape; one written inline
    /// keeps it inside the braces.
    fn descend<'b>(spot: Spot<'b>, parent: &str) -> Option<Spot<'b>> {
        match spot {
            Spot::Table(table) => {
                let item = table.get_mut(parent)?;
                if item.as_table().is_some() {
                    return Some(Spot::Table(item.as_table_mut()?));
                }
                Some(Spot::Inline(item.as_value_mut()?.as_inline_table_mut()?))
            }
            Spot::Inline(inline) => {
                let value = inline.get_mut(parent)?;
                Some(Spot::Inline(value.as_inline_table_mut()?))
            }
        }
    }

    /// Take the leaf key out of whichever section shape holds it.
    ///
    /// Answers whether the key stood there, which is what
    /// [`remove_default`] reports: a key the file never carried is a
    /// no-op the caller can name, not a rewrite of the file for nothing.
    fn take_leaf(&mut self, leaf: &str) -> bool {
        match self {
            Spot::Table(table) => table.remove(leaf).is_some(),
            Spot::Inline(inline) => inline.remove(leaf).is_some(),
        }
    }
}

/// Remove one default from the file the session loaded, and answer what stands.
///
/// The same read-edit-validate-write discipline as [`set_default`], taking
/// the key out instead of putting one in. The boolean answers whether the
/// key was there to remove: a default the file never carried changes
/// nothing — the file is not rewritten for a no-op — and the caller can say
/// so instead of claiming a drop. The config answered with is the file as
/// it stands after the edit, the defaults the session now follows.
///
/// # Errors
///
/// The same conditions as [`set_default`].
pub fn remove_default(
    source: Option<&Path>,
    dir: &Path,
    key: &str,
) -> Result<(WrittenDefaults, bool), DchConfigError> {
    let removed_cell = std::cell::Cell::new(false);
    edit_default(source, dir, false, |document| {
        let segments: Vec<&str> = path_segments(key).collect();
        let Some((leaf, parents)) = segments.split_last() else {
            return Ok(false);
        };
        let mut spot = Spot::Table(document.as_table_mut());
        for parent in parents {
            let Some(inner) = Spot::descend(spot, parent) else {
                return Ok(false);
            };
            spot = inner;
        }
        let removed = Spot::take_leaf(&mut spot, leaf);
        removed_cell.set(removed);
        Ok(removed)
    })
    .map(|(config, defaults_hash, _)| {
        (
            WrittenDefaults {
                config,
                defaults_hash,
            },
            removed_cell.get(),
        )
    })
}

/// Read, edit, validate, and land the defaults file; answer the new config.
///
/// The one body [`set_default`] and [`remove_default`] share, so the file
/// choice, the re-read, the validation gate, and the atomic landing stay
/// one discipline whichever direction a key moves. `edit` receives the
/// parsed document and answers whether it changed anything; a no-op skips
/// the write but still answers the document as it stands, and a caller
/// that does not want that reading — the `/unsetg` no-op answers in its
/// boolean instead — discards it.
///
/// # Errors
///
/// The conditions of [`set_default`], the lock's refusal among them: an
/// edit that cannot take the lock never reads or writes the file.
fn edit_default(
    source: Option<&Path>,
    dir: &Path,
    closed_model_set: bool,
    edit: impl FnOnce(&mut toml_edit::DocumentMut) -> Result<bool, DchConfigError>,
) -> Result<(DchConfig, u64, bool), DchConfigError> {
    let target = default_target(source, dir);
    let target = resolved_target(&target);
    let _guard = DefaultsLock::acquire(&target)?;
    edit_locked(&target, closed_model_set, edit)
}

/// The file a default edit locks, reads, and writes: `target` itself, or
/// the file it names when it stands as a link to one.
///
/// Every name of one file takes one lock. A `config.toml` symlinked into
/// a dotfiles directory and the target it names are one file to the
/// write — [`write_atomic`] resolves the link and replaces the target
/// through itself — so they must be one file to the lock too, or two
/// sessions reaching it by different names take two locks and each
/// lands over the other's key. A target that does not resolve — it does
/// not stand yet, or its link dangles — keeps its name, and the write's
/// own link checks refuse it by that name.
fn resolved_target(target: &Path) -> PathBuf {
    std::fs::canonicalize(target).unwrap_or_else(|_| target.to_path_buf())
}

/// How long a default edit waits for a holder to finish before it
/// gives the file back untouched.
///
/// A hold is one read-edit-rename, milliseconds by nature; a second is
/// a hundred of them. Past that the holder is stuck — a process stopped
/// mid-edit — and blocking the `/setg` caller forever would freeze the
/// terminal on a file that is not coming back.
const LOCK_WAIT: std::time::Duration = std::time::Duration::from_secs(1);

/// The pause between two tries of the lock a holder still holds.
///
/// Short by the same reasoning the wait is long: a holder that releases
/// is answered on the next try, and a stuck holder costs the caller one
/// small sleep per second, not a spin.
const LOCK_RETRY: std::time::Duration = std::time::Duration::from_millis(20);

/// The defaults file's interprocess edit lock.
///
/// One default edit at a time across processes: the guard is acquired
/// before the file is read and held through validation, editing, and the
/// rename, so two concurrent `/setg` calls cannot both read the old text
/// and silently lose each other's key. The lock file sits beside the
/// target as [`resolved_target`] names it — one file, one lock, whatever
/// name it is reached by — and persists; its contents are never read. The
/// advisory lock
/// is [`flock(2)`], taken non-blocking and retried for
/// [`LOCK_WAIT`], so a holder that never releases costs the caller a
/// bounded wait and an error naming the file, not a frozen terminal.
/// On a platform without `flock` the guard locks nothing and the edit
/// runs unguarded — the lock's promise holds where the kernel can make
/// it, and the file's own atomic staging is the only safety elsewhere.
///
/// [`flock(2)`]: https://man7.org/linux/man-pages/man2/flock.2.html
struct DefaultsLock<'a> {
    /// The lock file's open descriptor, which holds the advisory lock.
    ///
    /// The `flock` rides this descriptor for the guard's lifetime, and the
    /// kernel releases it as the descriptor closes with the drop; the
    /// file's contents are never read.
    file: std::fs::File,

    /// Ties the guard's lifetime to the borrow of the target path.
    ///
    /// The lock file's name derives from that borrow, so a guard cannot
    /// outlive the path it was named from; the marker itself is never
    /// read.
    _marker: std::marker::PhantomData<&'a ()>,
}

impl<'a> DefaultsLock<'a> {
    /// Lock the defaults file's companion lock file, waiting a bounded
    /// time for a holder to finish.
    ///
    /// # Errors
    ///
    /// Returns [`DchConfigError::Io`] when the lock file cannot be
    /// created, when the exclusive lock cannot be taken within
    /// [`LOCK_WAIT`], when the system refuses the lock outright — a
    /// filesystem or sandbox without `flock`, answered at once as the
    /// error it is and never as another edit's hold — or, where the
    /// platform has no advisory lock, never for the lock itself.
    fn acquire(target: &'a Path) -> Result<Self, DchConfigError> {
        let path = target.with_extension("toml.lock");
        // The lock sits in the target's own directory, so a first edit
        // into a directory that does not stand yet makes it — the write
        // would — and one whose directory is a dangling link is refused
        // by that name, as the write would refuse it.
        let dir = path
            .parent()
            .map_or_else(|| PathBuf::from("."), Path::to_path_buf);
        if is_dangling_symlink(&dir) {
            return Err(dangling_link(&dir));
        }
        std::fs::create_dir_all(&dir)?;
        let file = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(&path)
            .map_err(DchConfigError::Io)?;
        #[cfg(unix)]
        {
            use std::os::unix::io::AsRawFd as _;
            // SAFETY: flock on a file this process opened; the descriptor
            // stays open for the guard's lifetime, and the lock is
            // released by the kernel when the last descriptor closes.
            let deadline = std::time::Instant::now()
                .checked_add(LOCK_WAIT)
                .unwrap_or_else(std::time::Instant::now);
            loop {
                let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
                match flock_verdict(rc) {
                    Ok(true) => break,
                    Ok(false) => {}
                    Err(err) => {
                        return Err(DchConfigError::Io(std::io::Error::new(
                            err.kind(),
                            format!(
                                "the defaults file's lock could not be taken ({}) — {err}; \
                                 it was left untouched",
                                path.display()
                            ),
                        )));
                    }
                }
                if std::time::Instant::now() >= deadline {
                    return Err(DchConfigError::Io(std::io::Error::new(
                        std::io::ErrorKind::WouldBlock,
                        format!(
                            "the defaults file is locked by another edit ({}) — \
                             it was left untouched",
                            path.display()
                        ),
                    )));
                }
                std::thread::sleep(LOCK_RETRY);
            }
        }
        Ok(Self {
            file,
            _marker: std::marker::PhantomData,
        })
    }
}

/// What one `flock` try answered.
///
/// `Ok(true)` — the lock is taken; `Ok(false)` — another edit holds it,
/// to be tried again; `Err` — the system's own refusal, not a hold.
///
/// # Errors
///
/// The errno `flock` left, for a refusal that is not a hold.
#[cfg(unix)]
fn flock_verdict(rc: i32) -> std::io::Result<bool> {
    flock_verdict_for(rc, std::io::Error::last_os_error())
}

/// [`flock_verdict`] over an outcome the caller names.
///
/// The one `flock` left in the errno, or one a test injects: the verdict
/// is a function of `rc` and that errno alone, so the mapping is pinned
/// without a filesystem that refuses `flock`.
///
/// # Errors
///
/// The `errno` given, when `rc` is not a success and the errno is not a
/// hold.
#[cfg(unix)]
fn flock_verdict_for(rc: i32, errno: std::io::Error) -> std::io::Result<bool> {
    if rc == 0 {
        return Ok(true);
    }
    if errno.raw_os_error() == Some(libc::EWOULDBLOCK) {
        return Ok(false);
    }
    Err(errno)
}

impl Drop for DefaultsLock<'_> {
    fn drop(&mut self) {
        #[cfg(unix)]
        {
            use std::os::unix::io::AsRawFd as _;
            // SAFETY: same descriptor the acquire locked; release before
            // the close that would release it anyway.
            unsafe { libc::flock(self.file.as_raw_fd(), libc::LOCK_UN) };
        }
    }
}

/// The read-edit-validate-write body of [`edit_default`], run with the
/// defaults file's interprocess lock held.
///
/// # Errors
///
/// The same conditions [`edit_default`] documents; the lock is released
/// by the caller's drop whatever the outcome.
fn edit_locked(
    target: &Path,
    closed_model_set: bool,
    edit: impl FnOnce(&mut toml_edit::DocumentMut) -> Result<bool, DchConfigError>,
) -> Result<(DchConfig, u64, bool), DchConfigError> {
    let existing = match std::fs::read_to_string(target) {
        Ok(text) => text,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(err) => return Err(err.into()),
    };
    let mut document: toml_edit::DocumentMut = existing.parse().map_err(|error| {
        DchConfigError::Invalid(format!(
            "{} no longer parses as TOML: {error}",
            target.display()
        ))
    })?;
    let changed = edit(&mut document)?;
    let rendered = with_line_terminator(&document.to_string(), line_terminator(&existing));
    let config = DchConfig::from_toml_str(&rendered)?;
    if closed_model_set
        && !config.models.is_empty()
        && !config.models.iter().any(|entry| {
            entry
                .model
                .trim()
                .eq_ignore_ascii_case(config.api.model.trim())
        })
    {
        let names = config
            .models
            .iter()
            .map(|entry| entry.model.as_str())
            .collect::<Vec<_>>()
            .join(", ");
        return Err(DchConfigError::Invalid(format!(
            "with [[models]] declared the model default must be one of them — {names}"
        )));
    }
    if changed {
        write_atomic(target, &rendered)?;
    }
    let defaults_hash = crate::defaults_hash(if changed { &rendered } else { &existing });
    Ok((config, defaults_hash, changed))
}

/// The line terminator the file's lines are written with.
///
/// The terminator that ends its first line outside string values —
/// `"\r\n"` or `"\n"` — and `"\n"` for a file with no line to end
/// (a fresh one). Read off the document's lines and not off the bytes
/// as a whole: a multi-line string's body may carry either terminator
/// under either convention, and says nothing about the lines around
/// it. A file whose lines mix the two is written in its first line's,
/// the one convention it may be said to have.
fn line_terminator(text: &str) -> &'static str {
    let mut terminator = "\n";
    scan_lines(text, |_, crlf| {
        terminator = if crlf { "\r\n" } else { "\n" };
        false
    });
    terminator
}

/// `rendered` with every line of the document ending in `terminator`.
///
/// String values are left as they are: `toml_edit`'s rendering ends each
/// line with a bare LF and reproduces a multi-line string's body exactly,
/// and this walks the text knowing which is which, so a body's own
/// newlines — the value's bytes — are never rewritten and never doubled,
/// whichever terminator the lines take.
fn with_line_terminator(rendered: &str, terminator: &str) -> String {
    let mut ends = Vec::new();
    scan_lines(rendered, |at, crlf| {
        ends.push((at, crlf));
        true
    });
    let mut out = String::with_capacity(rendered.len());
    let mut cursor = 0;
    for (at, crlf) in ends {
        debug_assert!(rendered.is_char_boundary(cursor) && rendered.is_char_boundary(at));
        out.push_str(rendered.get(cursor..at).unwrap_or_default());
        out.push_str(terminator);
        cursor = at.saturating_add(if crlf { 2 } else { 1 });
    }
    out.push_str(rendered.get(cursor..).unwrap_or_default());
    out
}

/// Call `line` for every line end outside string values.
///
/// Each call names the byte where the terminator begins and whether that
/// terminator is CRLF, and the scan stops once `line` answers `false`.
/// It is the one reader of TOML's lexical shape the edit needs: a comment
/// runs to its line's end, a basic string's `\` escapes the byte after
/// it, and a multi-line string's body is the value — its newlines are
/// not line ends. Everything else is the document, where a newline
/// ends a line.
fn scan_lines(text: &str, mut line: impl FnMut(usize, bool) -> bool) {
    let bytes = text.as_bytes();
    let mut at = 0usize;
    let (mut comment, mut in_basic, mut in_literal, mut multi) = (false, false, false, false);
    let ends_line = |at: usize| {
        let crlf = bytes.get(at.saturating_sub(1)) == Some(&b'\r') && at > 0;
        (at.saturating_sub(usize::from(crlf)), crlf)
    };
    while let Some(&byte) = bytes.get(at) {
        if comment {
            if byte == b'\n' {
                let (start, crlf) = ends_line(at);
                if !line(start, crlf) {
                    return;
                }
                comment = false;
            }
            at = at.saturating_add(1);
        } else if in_basic || in_literal {
            let quote = if in_basic { b'"' } else { b'\'' };
            if in_basic && byte == b'\\' {
                at = at.saturating_add(2);
            } else if byte == quote {
                let mut run = 1usize;
                while bytes.get(at.saturating_add(run)) == Some(&quote) {
                    run = run.saturating_add(1);
                }
                if !multi || run >= 3 {
                    in_basic = false;
                    in_literal = false;
                }
                at = at.saturating_add(run);
            } else {
                at = at.saturating_add(1);
            }
        } else {
            match byte {
                b'#' => comment = true,
                b'"' | b'\'' => {
                    in_basic = byte == b'"';
                    in_literal = byte == b'\'';
                    let quote = byte;
                    multi = bytes.get(at.saturating_add(1)) == Some(&quote)
                        && bytes.get(at.saturating_add(2)) == Some(&quote);
                    at = at.saturating_add(if multi { 3 } else { 1 });
                    continue;
                }
                b'\n' => {
                    let (start, crlf) = ends_line(at);
                    if !line(start, crlf) {
                        return;
                    }
                }
                _ => {}
            }
            at = at.saturating_add(1);
        }
    }
}

/// The file a default write lands in.
///
/// The loaded file when the session knows its source — `--config PATH`
/// means PATH, and the local file that replaced means itself — else the
/// load precedence applied fresh: the local file if one stands now, else
/// the canonical `config.toml`. Computed at write time, so a local file
/// created since the load is honored rather than shadowed by a write into
/// `config.toml`.
fn default_target(source: Option<&Path>, dir: &Path) -> PathBuf {
    if let Some(source) = source {
        return source.to_path_buf();
    }
    let local = dir.join("config.local.toml");
    if local.exists() {
        return local;
    }
    dir.join("config.toml")
}

/// The dotted key's segments, for walking the document.
///
/// The command vocabulary and the file share the same dotted spelling, so
/// the split is the whole mapping.
fn path_segments(key: &str) -> impl Iterator<Item = &str> {
    key.split('.')
        .map(str::trim)
        .filter(|segment| !segment.is_empty())
}

/// The section shape a write's path stands in as it descends.
///
/// The mirror of the removal walk's [`Spot`]: a write descends standard
/// tables and inline sections alike, creating the parents it needs — a
/// missing standard table becomes a header, an inline section grows
/// inside its braces — and refuses an array of tables, the one shape
/// the command surface never reshapes one key at a time.
/// The position a write's key walk stands at.
///
/// The write's counterpart of [`Spot`]: where a removal only descends
/// what stands, a write creates the sections it needs on the way down,
/// and carries which kind it stands in so each parent lands in the
/// shape the file already uses around it.
enum Section<'a> {
    /// A standard `[section]` table the write stands in.
    ///
    /// A missing child here becomes a header of its own, or a key under
    /// the present one.
    Table(&'a mut toml_edit::Table),

    /// An inline `{ ... }` section the write stands in.
    ///
    /// A missing child here grows inside the braces, so a one-line
    /// table stays one line.
    Inline(&'a mut toml_edit::InlineTable),
}

impl Section<'_> {
    /// Step one parent deeper along the write's key path, creating it.
    ///
    /// An absent parent is inserted in the shape the walk stands in — a
    /// header under a standard table, an inline table inside the braces —
    /// and so is a parent that is some other value, which the write
    /// replaces. An array of tables under a standard table is the one
    /// shape refused, answered `None`: the command surface never reshapes
    /// a `[[models]]` block one key at a time.
    fn descend<'a>(section: Section<'a>, parent: &str) -> Option<Section<'a>> {
        match section {
            Section::Table(table) => {
                match table.get_mut(parent) {
                    Some(
                        toml_edit::Item::Table(_)
                        | toml_edit::Item::Value(toml_edit::Value::InlineTable(_)),
                    ) => {}
                    Some(toml_edit::Item::ArrayOfTables(_)) => return None,
                    _ => {
                        table.insert(parent, toml_edit::table());
                    }
                }
                Some(match table.get_mut(parent)? {
                    toml_edit::Item::Table(inner) => Section::Table(inner),
                    toml_edit::Item::Value(toml_edit::Value::InlineTable(inner)) => {
                        Section::Inline(inner)
                    }
                    _ => return None,
                })
            }
            Section::Inline(inline) => {
                match inline.get_mut(parent) {
                    Some(toml_edit::Value::InlineTable(_)) => {}
                    Some(_) | None => {
                        inline.insert(
                            parent.to_string(),
                            toml_edit::Value::InlineTable(toml_edit::InlineTable::new()),
                        );
                    }
                }
                match inline.get_mut(parent)? {
                    toml_edit::Value::InlineTable(inner) => Some(Section::Inline(inner)),
                    _ => None,
                }
            }
        }
    }
}

/// Assign `item` at the dotted `key` inside `document`.
///
/// Intermediate segments become sections on the way down, exactly as the
/// file would spell them; the last receives the item. A middle segment
/// already holding a section — a standard table or an inline table — is
/// descended into, so its siblings survive the edit whatever shape the
/// section was written in; a middle segment holding a scalar is replaced
/// by the section the deeper path needs — the file's own rule that a
/// stated path is what stands there; one holding an array of tables
/// refuses the path instead, because that array is a structured block
/// the edit must not reshape.
///
/// # Errors
///
/// Returns [`DchConfigError::Invalid`] naming the key when the path
/// crosses an array of tables — a structured block the command surface
/// never edits one key at a time.
fn assign(
    document: &mut toml_edit::DocumentMut,
    key: &str,
    item: toml_edit::Item,
) -> Result<(), DchConfigError> {
    let segments: Vec<&str> = path_segments(key).collect();
    let Some((leaf, parents)) = segments.split_last() else {
        return Ok(());
    };
    let mut section = Section::Table(document.as_table_mut());
    for parent in parents {
        let Some(inner) = Section::descend(section, parent) else {
            return Err(DchConfigError::Invalid(format!(
                "{key}: the section in the way is a structured block the command \
                 surface never edits — edit it in the file"
            )));
        };
        section = inner;
    }
    match section {
        Section::Table(table) => {
            let key_decor = table
                .key_mut(leaf)
                .map(|existing| existing.leaf_decor().clone());
            let value_decor = table
                .get(leaf)
                .and_then(toml_edit::Item::as_value)
                .map(|existing| existing.decor().clone());
            table.insert(leaf, item);
            if let Some(mut existing) = table.key_mut(leaf)
                && let Some(decor) = key_decor
            {
                *existing.leaf_decor_mut() = decor;
            }
            if let Some(decor) = value_decor
                && let Some(value) = table.get_mut(leaf).and_then(toml_edit::Item::as_value_mut)
            {
                *value.decor_mut() = decor;
            }
            Ok(())
        }
        Section::Inline(inline) => {
            let value = item_for_inline(item, key)?;
            inline.insert(leaf.to_string(), value);
            Ok(())
        }
    }
}

/// Spell a document item into an inline table's value shape.
///
/// The command surface is scalar-only — a string, an integer, a float, or
/// a boolean — and an item built from one already carries its value
/// shape; anything else names no command key.
///
/// # Errors
///
/// Returns [`DchConfigError::Invalid`] naming the key for a
/// non-scalar value.
fn item_for_inline(item: toml_edit::Item, key: &str) -> Result<toml_edit::Value, DchConfigError> {
    match item {
        toml_edit::Item::Value(value) => Ok(value),
        other => Err(DchConfigError::Invalid(format!(
            "{key}: only scalar values are settable by command, not {other:?}"
        ))),
    }
}

/// The document item for a command's parsed value.
///
/// The command surface is scalar-only — a string, an integer, a float, or
/// a boolean — so the conversion is one arm per TOML scalar; a structured
/// value names no command key and is refused rather than silently
/// flattened.
///
/// # Errors
///
/// Returns [`DchConfigError::Invalid`] naming the key when the value is
/// not a scalar the file can spell as one assignment.
fn item_for(value: &toml::Value, key: &str) -> Result<toml_edit::Item, DchConfigError> {
    let item = match value {
        toml::Value::String(text) => toml_edit::value(text.as_str()),
        toml::Value::Integer(raw) => toml_edit::value(*raw),
        toml::Value::Float(raw) => toml_edit::value(*raw),
        toml::Value::Boolean(raw) => toml_edit::value(*raw),
        other => {
            return Err(DchConfigError::Invalid(format!(
                "{key}: only scalar values are settable by command, not {other:?}"
            )));
        }
    };
    Ok(item)
}

/// Land `document` at `target`, atomically and owner-only.
///
/// The same protections a whole save takes, applied to an explicit file:
/// a dangling link at the target or its directory is refused before
/// anything is staged, the link is resolved so a dotfiles-managed target
/// is replaced through itself, the staged file is created `0600`, and the
/// rename lands the bytes only after they settled to the disk. The
/// staging machinery is the whole-document save's own, shared here so a
/// one-key edit can never land less safely than a full write.
///
/// # Errors
///
/// The link refusals, a directory that cannot be created, and the
/// staging or rename failures of [`DchConfig::save_to_dir`].
fn write_atomic(target: &Path, document: &str) -> Result<(), DchConfigError> {
    static SAVE_SEQUENCE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    if is_dangling_symlink(target) {
        return Err(dangling_link(target));
    }
    let resolved = match std::fs::canonicalize(target) {
        Ok(resolved) => resolved,
        Err(_) if is_dangling_symlink(target) => return Err(dangling_link(target)),
        Err(err) if is_symlink(target) => {
            return Err(DchConfigError::UnresolvedLink {
                path: target.to_path_buf(),
                source: err,
            });
        }
        Err(_) => target.to_path_buf(),
    };
    let dir = resolved
        .parent()
        .map_or_else(|| PathBuf::from("."), std::path::Path::to_path_buf);
    if is_dangling_symlink(&dir) {
        return Err(dangling_link(&dir));
    }
    std::fs::create_dir_all(&dir)?;
    let staging = resolved.with_file_name(DchConfig::staging_name(
        SAVE_SEQUENCE.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
        DchConfig::staging_nonce(),
    ));
    DchConfig::write_staging_file(&staging, document)?;
    if let Err(err) = std::fs::rename(&staging, &resolved) {
        drop(std::fs::remove_file(&staging));
        return Err(err.into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(path: &Path) -> String {
        std::fs::read_to_string(path).expect("the file reads")
    }

    #[test]
    fn a_first_set_creates_the_canonical_file_with_the_key() {
        let dir = tempfile::tempdir().expect("tempdir");
        let written = set_default(
            None,
            dir.path(),
            "display.theme",
            &toml::Value::String("nord".to_string()),
        )
        .expect("the set lands");
        assert_eq!(
            written.config.display.theme, "nord",
            "the new defaults carry it"
        );
        let written = text(&dir.path().join("config.toml"));
        assert!(
            written.contains("theme = \"nord\""),
            "the key lands spelled as the file spells it: {written}"
        );
    }

    #[test]
    fn a_set_keeps_every_other_byte_of_the_file() {
        // The comment-preservation pin: the user's file carries prose a
        // re-rendering loses; a one-key edit leaves every comment and
        // every unrelated line byte for byte.
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("config.toml");
        std::fs::write(
            &path,
            "# my theme, chosen with care\n[display]\n# the palette\ntheme = \"dch\"\n\n\
             [runner]\nmax_turns = 200\n",
        )
        .expect("the file stands");
        set_default(
            None,
            dir.path(),
            "display.theme",
            &toml::Value::String("nord".to_string()),
        )
        .expect("the set lands");
        let written = text(&path);
        assert!(
            written.contains("# my theme, chosen with care") && written.contains("# the palette"),
            "the comments survive: {written}"
        );
        assert!(
            written.contains("max_turns = 200"),
            "the unrelated key survives: {written}"
        );
        assert!(
            written.contains("theme = \"nord\""),
            "the key changed: {written}"
        );
    }

    #[test]
    fn a_second_set_replaces_only_its_own_key() {
        let dir = tempfile::tempdir().expect("tempdir");
        set_default(
            None,
            dir.path(),
            "runner.max_turns",
            &toml::Value::Integer(50),
        )
        .expect("the first lands");
        set_default(
            None,
            dir.path(),
            "runner.max_turns",
            &toml::Value::Integer(80),
        )
        .expect("the second lands");
        let written = text(&dir.path().join("config.toml"));
        assert!(
            written.contains("max_turns = 80"),
            "the value replaced: {written}"
        );
        assert!(
            !written.contains("max_turns = 50"),
            "no stale line lingers: {written}"
        );
    }

    #[test]
    fn a_set_targets_the_local_file_when_one_stands() {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::write(
            dir.path().join("config.local.toml"),
            "[api]\nmodel = \"local\"\n",
        )
        .expect("the local file stands");
        set_default(
            None,
            dir.path(),
            "display.theme",
            &toml::Value::String("nord".to_string()),
        )
        .expect("the set lands");
        let local = text(&dir.path().join("config.local.toml"));
        assert!(
            local.contains("nord"),
            "the file the load prefers carries it: {local}"
        );
        assert!(
            !dir.path().join("config.toml").exists(),
            "no canonical file is created beside a standing local one"
        );
    }

    #[test]
    fn a_named_source_is_the_file_written_whatever_the_dir_holds() {
        // `--config PATH` means PATH: the write lands in the file the
        // session loaded, not in whichever file a fresh scan would pick.
        let dir = tempfile::tempdir().expect("tempdir");
        let named = dir.path().join("run.toml");
        std::fs::write(&named, "[api]\nmodel = \"named\"\n").expect("the named file stands");
        std::fs::write(dir.path().join("config.toml"), "[api]\nmodel = \"dir\"\n")
            .expect("the dir file stands");
        set_default(
            Some(&named),
            dir.path(),
            "display.theme",
            &toml::Value::String("nord".to_string()),
        )
        .expect("the set lands");
        assert!(text(&named).contains("nord"), "the named file carries it");
        assert_eq!(
            text(&dir.path().join("config.toml")),
            "[api]\nmodel = \"dir\"\n",
            "the dir file is untouched"
        );
    }

    #[test]
    fn a_set_that_the_loader_would_refuse_leaves_the_file_byte_identical() {
        // The validation gate: a default below the loader's floor never
        // lands, and the file the user keeps is not rewritten on the way
        // to the refusal.
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("config.toml");
        let original = "# keep\n[runner]\nmax_turns = 200\n";
        std::fs::write(&path, original).expect("the file stands");
        let error = set_default(
            None,
            dir.path(),
            "runner.turn_timeout_secs",
            &toml::Value::Integer(60),
        )
        .expect_err("the edited document fails validation");
        assert!(
            error.to_string().contains("turn_timeout_secs"),
            "the refusal names the field: {error}"
        );
        assert_eq!(text(&path), original, "the file keeps its bytes");
    }

    #[test]
    fn a_file_that_no_longer_parses_is_refused_before_any_edit() {
        // The re-read's guard: a hand-mangled file is refused with its
        // name, not half-edited or silently replaced by the key alone.
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("config.toml");
        std::fs::write(&path, "[api\nmodel = \"broken\"\n").expect("the mangled file stands");
        let error = set_default(
            None,
            dir.path(),
            "display.theme",
            &toml::Value::String("nord".to_string()),
        )
        .expect_err("a mangled file is refused");
        assert!(
            error.to_string().contains("no longer parses"),
            "the refusal names the fault: {error}"
        );
        assert_eq!(
            text(&path),
            "[api\nmodel = \"broken\"\n",
            "the mangled file is left for a hand fix"
        );
    }

    #[test]
    fn a_set_into_an_inline_table_section_keeps_its_siblings() {
        // An inline-table section (`api = { … }`) is a value, not a
        // table: descending must keep its siblings and land the new key
        // inside it, so the file's own shape survives whatever wrote it.
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("config.toml");
        std::fs::write(
            &path,
            "api = { model = \"gpt-4o\", base_url = \"https://a.example\", \
             api_key = \"sk-live-SECRET\", max_tokens = 999 }\n",
        )
        .expect("the file stands");
        let written = set_default(
            None,
            dir.path(),
            "api.request_timeout_secs",
            &toml::Value::Integer(120),
        )
        .expect("the set lands");
        assert_eq!(
            written.config.api.model, "gpt-4o",
            "the inline section's siblings survive"
        );
        assert_eq!(written.config.api.request_timeout_secs, 120);
        assert_eq!(
            written.config.api.api_key.as_deref(),
            Some("sk-live-SECRET"),
            "and the credential stays beside it"
        );
        let written = text(&path);
        assert!(
            written.contains("gpt-4o")
                && written.contains("sk-live-SECRET")
                && written.contains("request_timeout_secs = 120"),
            "the landed file keeps every key: {written}"
        );
    }

    #[test]
    fn a_replacement_keeps_the_value_s_own_comment() {
        // The value's own decor — a comment riding the value rather than
        // the key — survives the replacement beside the key's.
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("config.toml");
        std::fs::write(&path, "[display]\ntheme = \"dch\" # chosen palette\n")
            .expect("the file stands");
        set_default(
            None,
            dir.path(),
            "display.theme",
            &toml::Value::String("nord".to_string()),
        )
        .expect("the set lands");
        let written = text(&path);
        assert!(
            written.contains("# chosen palette"),
            "the value's comment survives: {written}"
        );
    }

    #[test]
    fn a_remove_descends_through_a_nested_inline_section() {
        // An inline section nested inside an inline section still holds
        // the leaf; the remove walks both levels and takes it out.
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("config.toml");
        std::fs::write(
            &path,
            "runner = { compaction = { auto_compact = true, threshold = 80 } }\n",
        )
        .expect("the file stands");
        let (written, removed) = remove_default(None, dir.path(), "runner.compaction.auto_compact")
            .expect("the remove lands");
        assert!(removed, "the nested key was there to remove");
        // The removal is proven by the text: the loader reads the flat
        // `runner.auto_compact`, not this nested spelling, so the value
        // would answer the built-in default before and after alike. The
        // leaf is out of the file and the sibling beside it stands.
        assert_eq!(
            text(&path),
            "runner = { compaction = { threshold = 80 } }\n",
            "the nested leaf is gone and the sibling inside the inline section stays"
        );
        let _ = written;
    }

    #[test]
    fn a_remove_inside_an_inline_table_section_takes_the_leaf_out() {
        // The remove walk descends inline tables the same way, so a key
        // written inside one is removable — not answered "absent".
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("config.toml");
        std::fs::write(
            &path,
            "api = { model = \"gpt-4o\", api_key = \"sk-live-SECRET\" }\n",
        )
        .expect("the file stands");
        let (written, removed) =
            remove_default(None, dir.path(), "api.api_key").expect("the remove lands");
        assert!(removed, "the key was there to remove");
        assert_eq!(written.config.api.api_key, None);
        assert_eq!(written.config.api.model, "gpt-4o", "the sibling stays");
        let written = text(&path);
        assert!(
            written.contains("gpt-4o") && !written.contains("sk-live-SECRET"),
            "the leaf is gone, the sibling stays: {written}"
        );
    }

    #[test]
    fn a_second_edit_reads_the_first_edits_key() {
        // The interprocess lock's reason: two edits to different keys
        // cannot both read the old text and lose each other's key — the
        // second edit sees the first one's write, because the lock is
        // held from the read through the rename.
        let dir = tempfile::tempdir().expect("tempdir");
        set_default(
            None,
            dir.path(),
            "runner.max_turns",
            &toml::Value::Integer(50),
        )
        .expect("the first lands");
        set_default(
            None,
            dir.path(),
            "display.theme",
            &toml::Value::String("nord".to_string()),
        )
        .expect("the second lands");
        let config = DchConfig::load_from_dir(dir.path()).expect("the file loads");
        assert_eq!(
            config.runner.max_turns, 50,
            "the first edit's key survives the second's write"
        );
        assert_eq!(
            config.display.theme, "nord",
            "and the second edit's key rides beside it"
        );
    }

    #[test]
    fn a_model_write_answers_to_the_file_being_written_not_a_stale_copy() {
        // The closed set is the file's own, checked at the moment of the
        // write: a session whose copy of the defaults predates a
        // hand edit cannot write a model name its stale copy declared
        // and the file no longer does — the next launch would silently
        // run the first entry instead.
        let dir = tempfile::tempdir().expect("tempdir");
        set_default(
            None,
            dir.path(),
            "api.model",
            &toml::Value::String("a".to_string()),
        )
        .expect("the first spelling lands");
        set_default(
            None,
            dir.path(),
            "model",
            &toml::Value::String("a".to_string()),
        )
        .expect("the key's own spelling lands the same way");
        std::fs::write(
            dir.path().join("config.toml"),
            "[api]\nmodel = \"b\"\n\n[[models]]\nmodel = \"b\"\n",
        )
        .expect("the hand edit lands");
        let refused = set_default(
            None,
            dir.path(),
            "api.model",
            &toml::Value::String("a".to_string()),
        )
        .expect_err("a name the file no longer declares is refused");
        assert!(
            refused.to_string().contains('b'),
            "the refusal names the entries the file declares now: {refused}"
        );
        let kept =
            std::fs::read_to_string(dir.path().join("config.toml")).expect("the file stands");
        assert!(
            kept.contains("model = \"b\""),
            "the refused write left the file untouched: {kept}"
        );
        set_default(
            None,
            dir.path(),
            "api.model",
            &toml::Value::String("b".to_string()),
        )
        .expect("a name the file declares lands");
    }

    #[test]
    fn a_model_write_without_declared_entries_is_free() {
        // The closed set closes only around declared entries: a file
        // with no [[models]] takes any model spelling, exactly as the
        // lenient boot selection always has.
        let dir = tempfile::tempdir().expect("tempdir");
        set_default(
            None,
            dir.path(),
            "api.model",
            &toml::Value::String("glm-4.6".to_string()),
        )
        .expect("an open set takes any spelling");
    }

    #[test]
    fn a_crlf_file_keeps_its_line_endings() {
        // The byte-preservation promise covers the endings too: a file
        // edited on Windows — or checked out with `core.autocrlf=true`
        // — must not turn into a whole-file diff the first time one key
        // is written. The untouched lines come back byte-identical and
        // the edited line lands in the file's own shape.
        let dir = tempfile::tempdir().expect("tempdir");
        let file = dir.path().join("config.toml");
        std::fs::write(&file, "[runner]\r\nmax_turns = 200\r\n").expect("the file stands");
        set_default(
            None,
            dir.path(),
            "runner.max_turns",
            &toml::Value::Integer(50),
        )
        .expect("the edit lands");
        let bytes = std::fs::read(&file).expect("the file reads back");
        let text = String::from_utf8(bytes).expect("the file is text");
        assert_eq!(
            text, "[runner]\r\nmax_turns = 50\r\n",
            "the endings survive and only the value moved"
        );
    }

    #[cfg(unix)]
    #[test]
    fn only_a_held_lock_reads_as_contention() {
        // The lock's one honest stall is another edit's hold; a system that
        // refuses `flock` — no locks on the filesystem, a sandbox — is
        // answered as the error it is, at once, and never after a second's
        // wait as a holder that does not exist.
        let refused = flock_verdict_for(-1, std::io::Error::from_raw_os_error(libc::ENOLCK))
            .expect_err("a refused lock is an error");
        assert!(
            refused.raw_os_error() != Some(libc::EWOULDBLOCK),
            "the refusal is not a hold"
        );
        assert!(
            !flock_verdict_for(-1, std::io::Error::from_raw_os_error(libc::EWOULDBLOCK))
                .expect("a hold is not an error"),
            "a held lock alone reads as contention"
        );
        assert!(
            flock_verdict_for(0, std::io::Error::from_raw_os_error(libc::ENOLCK))
                .expect("a taken lock is not an error"),
            "a taken lock is taken, whatever a stale errno says"
        );
    }

    #[test]
    fn a_multi_line_string_keeps_its_own_bytes_whatever_the_lines_carry() {
        // The four shapes a byte check conflated. A body's newlines are
        // the value's: the file's convention is read off its lines alone
        // and put back on its lines alone, so a CRLF file with a
        // CRLF-bodied string edits (its body was doubled into invalid
        // TOML before), an LF file with a CRLF body stays LF outside and
        // untouched inside, a CRLF file's LF body keeps its LF, and the
        // value read back is the file's own in every case.
        let rows: [(&str, &str, &str); 3] = [
            (
                "crlf lines, crlf body",
                "[api]\r\nsystem_prompt = \"\"\"\r\nline one\r\nline two\r\n\"\"\"\r\n[runner]\r\n",
                "[api]\r\nsystem_prompt = \"\"\"\r\nline one\r\nline two\r\n\"\"\"\r\n[runner]\r\nmax_turns = 7\r\n",
            ),
            (
                "lf lines, crlf body",
                "[api]\nsystem_prompt = \"\"\"\r\nline one\r\nline two\r\n\"\"\"\n[runner]\n",
                "[api]\nsystem_prompt = \"\"\"\r\nline one\r\nline two\r\n\"\"\"\n[runner]\nmax_turns = 7\n",
            ),
            (
                "crlf lines, lf body",
                "[api]\r\nsystem_prompt = \"\"\"\nline one\nline two\n\"\"\"\r\n[runner]\r\n",
                "[api]\r\nsystem_prompt = \"\"\"\nline one\nline two\n\"\"\"\r\n[runner]\r\nmax_turns = 7\r\n",
            ),
        ];
        for (label, before, after) in rows {
            let dir = tempfile::tempdir().expect("tempdir");
            let file = dir.path().join("config.toml");
            std::fs::write(&file, before).expect("the file stands");
            let written = set_default(
                Some(&file),
                dir.path(),
                "runner.max_turns",
                &toml::Value::Integer(7),
            )
            .unwrap_or_else(|err| panic!("{label}: the edit lands: {err}"));
            assert_eq!(written.config.runner.max_turns, 7, "{label}");
            assert_eq!(
                text(&file),
                after,
                "{label}: the lines take the file's convention, the body its own bytes"
            );
            let value = |source: &str| {
                source
                    .parse::<toml::Value>()
                    .expect("the document parses")
                    .get("api")
                    .and_then(|api| api.get("system_prompt"))
                    .cloned()
                    .expect("the prompt stands")
                    .as_str()
                    .map(str::to_owned)
            };
            assert_eq!(
                value(&text(&file)),
                value(before),
                "{label}: the value read back is the one the file carried"
            );
        }
    }

    #[test]
    fn a_file_of_mixed_line_endings_is_written_in_its_first_lines_convention() {
        // The one shape without a convention to keep: the first line's
        // is the one the file may be said to have, and every line takes
        // it — never the terminator of a string body, which is no line's.
        let dir = tempfile::tempdir().expect("tempdir");
        let file = dir.path().join("config.toml");
        let mixed = "[api]\r\nbase_url = \"\"\"\n\"\"\"\n[runner]\nmax_turns = 3\n";
        std::fs::write(&file, mixed).expect("the file stands");
        set_default(
            Some(&file),
            dir.path(),
            "runner.max_turns",
            &toml::Value::Integer(7),
        )
        .expect("the edit lands");
        let after = text(&file);
        assert_eq!(
            after, "[api]\r\nbase_url = \"\"\"\n\"\"\"\r\n[runner]\r\nmax_turns = 7\r\n",
            "every line ends CRLF, the first line's convention; the body keeps its LF"
        );
        let lf_first = "[api]\nbase_url = \"\"\"\r\n\"\"\"\r\n[runner]\r\n";
        std::fs::write(&file, lf_first).expect("the file stands");
        set_default(
            Some(&file),
            dir.path(),
            "runner.max_turns",
            &toml::Value::Integer(7),
        )
        .expect("the edit lands");
        assert_eq!(
            text(&file),
            "[api]\nbase_url = \"\"\"\r\n\"\"\"\n[runner]\nmax_turns = 7\n",
            "and LF when the first line says so — the body's CRLF decides nothing"
        );
    }

    #[test]
    #[cfg(unix)]
    fn a_second_edit_waits_for_a_held_lock_and_reads_its_key() {
        // The lock's contract against a live holder: a second edit blocks
        // until the holder releases, then reads the file the holder wrote —
        // it never races the holder's write with its own read. The holder
        // lands its key only once the second edit is under way: a file the
        // second edit read early would come back without it. The wait is
        // proven by the second edit's inability to finish under the hold,
        // not by a clock — the hold outlasts the check by construction.
        let dir = tempfile::tempdir().expect("tempdir");
        let dir_for_writer = dir.path().to_path_buf();
        let target = default_target(None, dir.path());
        let holder = DefaultsLock::acquire(&target).expect("the first lock takes");
        let started = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let started_for_writer = std::sync::Arc::clone(&started);
        let writer = std::thread::spawn(move || {
            started_for_writer.store(true, std::sync::atomic::Ordering::SeqCst);
            set_default(
                None,
                dir_for_writer.as_path(),
                "display.theme",
                &toml::Value::String("nord".to_string()),
            )
            .expect("the second edit lands once the holder lets go");
        });
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !started.load(std::sync::atomic::Ordering::SeqCst) {
            assert!(
                std::time::Instant::now() < deadline,
                "the second edit starts"
            );
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        // Several of the lock's retries: the second edit is at the lock
        // by now, and cannot be past it while the holder holds it.
        std::thread::sleep(LOCK_RETRY * 5);
        assert!(
            !writer.is_finished(),
            "the second edit waits: the hold is the only thing it can be waiting on"
        );
        std::fs::write(&target, "[display]\ncolour = \"solarized\"\n")
            .expect("the holder lands its key");
        drop(holder);
        writer.join().expect("the writer finishes");
        assert_eq!(
            text(&target),
            "[display]\ncolour = \"solarized\"\ntheme = \"nord\"\n",
            "the second edit read the file the holder wrote, and kept its key"
        );
    }

    #[test]
    fn a_set_whose_path_crosses_an_array_of_tables_is_refused_whole() {
        // `[[models]]` is a structured block the command surface
        // deliberately never edits one key at a time; a path crossing it
        // is refused and the file keeps its bytes.
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("config.toml");
        let original = "[[models]]\nmodel = \"a\"\n";
        std::fs::write(&path, original).expect("the file stands");
        let err = set_default(
            None,
            dir.path(),
            "models.model",
            &toml::Value::String("b".to_string()),
        )
        .expect_err("a structured block is no command key");
        assert!(
            err.to_string().contains("models.model"),
            "the refusal names the path: {err}"
        );
        assert_eq!(text(&path), original, "the file keeps its bytes");
    }

    #[test]
    fn a_remove_takes_the_key_out_and_answers_whether_it_stood() {
        let dir = tempfile::tempdir().expect("tempdir");
        set_default(
            None,
            dir.path(),
            "runner.max_turns",
            &toml::Value::Integer(50),
        )
        .expect("the set lands");
        let (written, removed) =
            remove_default(None, dir.path(), "runner.max_turns").expect("the remove lands");
        assert!(removed, "the key was there to remove");
        assert_eq!(
            written.config.runner.max_turns,
            DchConfig::default().runner.max_turns,
            "the defaults answer reads the built-in value again"
        );
        let text_of_file = text(&dir.path().join("config.toml"));
        assert!(
            !text_of_file.contains("max_turns"),
            "the key is gone from the file: {text_of_file}"
        );
    }

    #[test]
    fn a_remove_of_an_absent_key_writes_nothing_and_says_so() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("config.toml");
        std::fs::write(&path, "# mine\n[display]\ntheme = \"dch\"\n").expect("the file stands");
        let (_, removed) =
            remove_default(None, dir.path(), "runner.max_turns").expect("the remove is a no-op");
        assert!(!removed, "nothing stood to remove");
        assert_eq!(
            text(&path),
            "# mine\n[display]\ntheme = \"dch\"\n",
            "a no-op remove never rewrites the file"
        );
    }

    #[test]
    fn a_deep_remove_takes_the_nested_leaf_out() {
        let dir = tempfile::tempdir().expect("tempdir");
        set_default(
            None,
            dir.path(),
            "runner.compaction.auto_compact",
            &toml::Value::Boolean(false),
        )
        .expect("the deep set lands");
        let (_, removed) = remove_default(None, dir.path(), "runner.compaction.auto_compact")
            .expect("the deep remove lands");
        assert!(removed);
        let written = text(&dir.path().join("config.toml"));
        assert!(
            !written.contains("auto_compact"),
            "the nested key is gone: {written}"
        );
    }

    #[test]
    fn a_set_through_a_scalar_middle_segment_replaces_it_with_the_table() {
        // A stated path is what stands there: a hand-set scalar at a
        // section's name gives way to the table the deeper key needs,
        // the same rule the session overlay applies.
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("config.toml");
        std::fs::write(&path, "display = \"blocked\"\n").expect("the odd file stands");
        set_default(
            None,
            dir.path(),
            "display.theme",
            &toml::Value::String("nord".to_string()),
        )
        .expect("the set lands through the scalar");
        let written = text(&path);
        assert!(
            written.contains("theme = \"nord\""),
            "the key landed: {written}"
        );
    }

    #[test]
    fn a_non_scalar_value_is_refused_naming_the_key() {
        let dir = tempfile::tempdir().expect("tempdir");
        let error = set_default(
            None,
            dir.path(),
            "display.theme",
            &toml::Value::Array(vec![toml::Value::Integer(1)]),
        )
        .expect_err("a structured value names no command key");
        assert!(
            error.to_string().contains("display.theme") && error.to_string().contains("scalar"),
            "the refusal names the key and the rule: {error}"
        );
        assert!(
            !dir.path().join("config.toml").exists(),
            "the refused edit wrote nothing"
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_default_write_lands_owner_only() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("config.toml");
        std::fs::write(&path, "[api]\n").expect("the target stands");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644))
            .expect("the loose mode stands");
        set_default(
            None,
            dir.path(),
            "display.theme",
            &toml::Value::String("nord".to_string()),
        )
        .expect("the set lands");
        let mode = std::fs::metadata(&path)
            .expect("the file stands")
            .permissions()
            .mode();
        assert_eq!(
            mode & 0o777,
            0o600,
            "the defaults file is never loosened by a one-key write"
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_default_write_through_a_dangling_link_is_refused_and_the_link_stands() {
        let dir = tempfile::tempdir().expect("tempdir");
        let link = dir.path().join("config.toml");
        std::os::unix::fs::symlink(dir.path().join("missing.toml"), &link)
            .expect("a dangling symlink");
        let error = set_default(
            None,
            dir.path(),
            "display.theme",
            &toml::Value::String("nord".to_string()),
        )
        .expect_err("a dangling target is refused");
        assert!(
            error
                .to_string()
                .contains("symbolic link whose target is missing"),
            "the refusal is the link's own: {error}"
        );
        assert!(
            std::fs::symlink_metadata(&link)
                .expect("the link stands")
                .file_type()
                .is_symlink(),
            "the link was not replaced"
        );
    }

    #[test]
    fn the_edited_document_parses_back_to_the_answered_config() {
        // The answered config is the file as loaded back, not the edit's
        // own idea of it: a write that could not load back would hand the
        // session defaults the next launch would refuse.
        let dir = tempfile::tempdir().expect("tempdir");
        let written = set_default(
            None,
            dir.path(),
            "api.reasoning_effort",
            &toml::Value::String("low".to_string()),
        )
        .expect("the set lands");
        let reloaded = DchConfig::load_from_dir(dir.path()).expect("the file loads");
        assert_eq!(
            reloaded.api.reasoning_effort, written.config.api.reasoning_effort,
            "the answer and the file agree"
        );
    }

    #[cfg(unix)]
    /// Whether an edit came back as the lock's own timed-out refusal.
    fn refused_by_the_lock(outcome: &Result<impl std::fmt::Debug, DchConfigError>) -> bool {
        matches!(
            outcome,
            Err(DchConfigError::Io(err)) if err.kind() == std::io::ErrorKind::WouldBlock
        )
    }

    #[cfg(unix)]
    #[test]
    fn a_held_lock_refuses_the_edit_instead_of_running_past_it() {
        // The lock's refusal is the edit's: a holder that never lets go
        // costs the caller the bounded wait and an error, and the file
        // stands as the holder left it. An edit that could not take the
        // lock never reads or writes — the one discipline that keeps two
        // sessions from landing over each other's key.
        let dir = tempfile::tempdir().expect("tempdir");
        let target = default_target(None, dir.path());
        let standing = "display.theme = \"dch\"\n";
        std::fs::write(&target, standing).expect("the file stands");
        let holder = DefaultsLock::acquire(&target).expect("the first lock takes");
        let refused = set_default(
            None,
            dir.path(),
            "display.theme",
            &toml::Value::String("nord".to_string()),
        );
        assert!(
            refused_by_the_lock(&refused),
            "a lock another edit holds refuses this one: {refused:?}"
        );
        drop(holder);
        assert_eq!(text(&target), standing, "the refused edit wrote nothing");
    }

    #[cfg(unix)]
    #[test]
    fn a_symlink_and_its_target_take_one_lock() {
        // A config.toml linked into a dotfiles directory is one file
        // with two names: the write resolves the link and replaces the
        // target through itself, so the lock derives from the same
        // resolved path — a session holding the real name's lock stands
        // in the way of one reaching the file through the link, and the
        // lock file stands beside the target, never beside the link.
        let dir = tempfile::tempdir().expect("tempdir");
        let real = dir.path().join("real.toml");
        std::fs::write(&real, "").expect("the target stands");
        let link = dir.path().join("config.toml");
        std::os::unix::fs::symlink(&real, &link).expect("a symlink");
        let holder = DefaultsLock::acquire(&real).expect("the target's own lock takes");
        let refused = set_default(
            None,
            dir.path(),
            "display.theme",
            &toml::Value::String("nord".to_string()),
        );
        assert!(
            refused_by_the_lock(&refused),
            "the link's edit waits on the target's lock: {refused:?}"
        );
        drop(holder);
        assert_eq!(text(&real), "", "the refused edit wrote nothing");
        set_default(
            None,
            dir.path(),
            "display.theme",
            &toml::Value::String("nord".to_string()),
        )
        .expect("the edit lands once the target's lock is free");
        assert!(
            text(&real).contains("nord"),
            "the edit lands on the target, through the link"
        );
        assert!(
            real.with_extension("toml.lock").is_file(),
            "the lock stands beside the resolved target"
        );
        assert!(
            !link.with_extension("toml.lock").exists(),
            "and no second lock stands beside the link"
        );
    }

    #[test]
    fn a_first_set_into_a_missing_directory_makes_it_before_the_lock() {
        // The lock file sits in the target's directory, and a first edit
        // into a directory that does not stand yet must not be refused
        // for the lock's sake: the directory is made before the lock is
        // taken, as the write itself would make it.
        let dir = tempfile::tempdir().expect("tempdir");
        let nested = dir.path().join("missing").join("defaults");
        set_default(
            None,
            &nested,
            "display.theme",
            &toml::Value::String("nord".to_string()),
        )
        .expect("the first edit into a missing directory lands");
        assert!(
            nested.join("config.toml").is_file(),
            "the file stands where the edit put it"
        );
    }

    #[test]
    fn an_unchanged_file_answers_the_hash_of_its_own_bytes() {
        // The loader hashes the bytes it reads, and a no-op owes the same
        // figure: a file toml_edit would re-render — mixed line endings
        // here — keeps the hash of what stands on disk, or the session's
        // file records bytes that were never written and a later launch
        // calls the session's own non-edit a move of the defaults.
        let dir = tempfile::tempdir().expect("tempdir");
        let target = default_target(None, dir.path());
        let mixed = "[api]\r\nmodel = \"m\"\n";
        std::fs::write(&target, mixed).expect("the file stands");
        let (written, removed) =
            remove_default(None, dir.path(), "display.theme").expect("the no-op reads back");
        assert!(!removed, "nothing stood to remove");
        assert_eq!(
            written.defaults_hash,
            crate::defaults_hash(mixed),
            "the hash names the bytes on disk, not a re-rendering of them"
        );
        assert_eq!(text(&target), mixed, "and a no-op writes nothing");
    }
}
