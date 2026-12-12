//! Editing the defaults file one key at a time.
//!
//! The default-changing commands' writer: it re-reads the file at the
//! moment of the write, changes one key in place with [`toml_edit`] so
//! every other byte — comments included — survives, validates the edited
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
/// Returns [`DchConfigError::Io`] when the file cannot be read or the
/// staged write fails, [`DchConfigError::Invalid`] when the file no longer
/// parses as TOML or the edited document fails the loader's validation —
/// in either case nothing is written — and the link refusals the atomic
/// save raises when the target (or its directory) is a dangling or
/// unresolvable symlink.
pub fn set_default(
    source: Option<&Path>,
    dir: &Path,
    key: &str,
    value: &toml::Value,
) -> Result<DchConfig, DchConfigError> {
    edit_default(source, dir, |document| {
        let item = item_for(value, key)?;
        assign(document, key, item)?;
        Ok(true)
    })
    .map(|(config, _)| config)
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
) -> Result<(DchConfig, bool), DchConfigError> {
    edit_default(source, dir, |document| {
        let segments: Vec<&str> = path_segments(key).collect();
        let Some((leaf, parents)) = segments.split_last() else {
            return Ok(false);
        };
        let mut table = document.as_table_mut();
        for parent in parents {
            let inner = match table.get_mut(parent) {
                Some(toml_edit::Item::Table(inner)) => inner,
                Some(toml_edit::Item::Value(toml_edit::Value::InlineTable(inner))) => {
                    return Ok(inner.remove(leaf).is_some());
                }
                _ => return Ok(false),
            };
            table = inner;
        }
        Ok(table.remove(leaf).is_some())
    })
}

/// Read, edit, validate, and land the defaults file; answer the new config.
///
/// The one body [`set_default`] and [`remove_default`] share, so the file
/// choice, the re-read, the validation gate, and the atomic landing stay
/// one discipline whichever direction a key moves. `edit` receives the
/// parsed document and answers whether it changed anything; a no-op skips
/// the write but still answers the document as it stands, so the caller's
/// re-resolve reads the same defaults a fresh launch would.
///
/// # Errors
///
/// The conditions of [`set_default`].
fn edit_default(
    source: Option<&Path>,
    dir: &Path,
    edit: impl FnOnce(&mut toml_edit::DocumentMut) -> Result<bool, DchConfigError>,
) -> Result<(DchConfig, bool), DchConfigError> {
    let target = default_target(source, dir);
    let existing = match std::fs::read_to_string(&target) {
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
    let rendered = document.to_string();
    let config = DchConfig::from_toml_str(&rendered)?;
    if changed {
        write_atomic(&target, &rendered)?;
    }
    Ok((config, changed))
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
    enum Section<'a> {
        Table(&'a mut toml_edit::Table),
        Inline(&'a mut toml_edit::InlineTable),
    }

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

    let segments: Vec<&str> = path_segments(key).collect();
    let Some((leaf, parents)) = segments.split_last() else {
        return Ok(());
    };
    let mut section = Section::Table(document.as_table_mut());
    for parent in parents {
        let Some(inner) = descend(section, parent) else {
            return Err(DchConfigError::Invalid(format!(
                "{key}: the section in the way is a structured block the command \
                 surface never edits — edit it in the file"
            )));
        };
        section = inner;
    }
    match section {
        Section::Table(table) => {
            let decor = table
                .key_mut(leaf)
                .map(|existing| existing.leaf_decor().clone());
            table.insert(leaf, item);
            if let Some(decor) = decor
                && let Some(mut existing) = table.key_mut(leaf)
            {
                *existing.leaf_decor_mut() = decor;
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
        let config = set_default(
            None,
            dir.path(),
            "display.theme",
            &toml::Value::String("nord".to_string()),
        )
        .expect("the set lands");
        assert_eq!(config.display.theme, "nord", "the new defaults carry it");
        let written = text(&dir.path().join("config.toml"));
        assert!(
            written.contains("theme = \"nord\""),
            "the key lands spelled as the file spells it: {written}"
        );
    }

    #[test]
    fn a_set_keeps_every_other_byte_of_the_file() {
        // The comment-destruction pin: the user's file carries prose the
        // whole-document save used to strip; a one-key edit must leave
        // every comment and every unrelated line byte for byte.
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
        let config = set_default(
            None,
            dir.path(),
            "api.request_timeout_secs",
            &toml::Value::Integer(120),
        )
        .expect("the set lands");
        assert_eq!(
            config.api.model, "gpt-4o",
            "the inline section's siblings survive"
        );
        assert_eq!(config.api.request_timeout_secs, 120);
        assert_eq!(
            config.api.api_key.as_deref(),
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
        let (config, removed) =
            remove_default(None, dir.path(), "api.api_key").expect("the remove lands");
        assert!(removed, "the key was there to remove");
        assert_eq!(config.api.api_key, None);
        assert_eq!(config.api.model, "gpt-4o", "the sibling stays");
        let written = text(&path);
        assert!(
            written.contains("gpt-4o") && !written.contains("sk-live-SECRET"),
            "the leaf is gone, the sibling stays: {written}"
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
        let (config, removed) =
            remove_default(None, dir.path(), "runner.max_turns").expect("the remove lands");
        assert!(removed, "the key was there to remove");
        assert_eq!(
            config.runner.max_turns,
            DchConfig::default().runner.max_turns,
            "the defaults answer reads the built-in value again"
        );
        let written = text(&dir.path().join("config.toml"));
        assert!(
            !written.contains("max_turns"),
            "the key is gone from the file: {written}"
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
        let config = set_default(
            None,
            dir.path(),
            "api.reasoning_effort",
            &toml::Value::String("low".to_string()),
        )
        .expect("the set lands");
        let reloaded = DchConfig::load_from_dir(dir.path()).expect("the file loads");
        assert_eq!(
            reloaded.api.reasoning_effort, config.api.reasoning_effort,
            "the answer and the file agree"
        );
    }
}
