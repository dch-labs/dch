//! The settable configuration surface, as the panel reaches it.
//!
//! The vocabulary — the keys, their liveness classes, their value tables,
//! the set/get pair, the dotted paths — is [`dch_config::fields`], one
//! table for `/set`, `/setg`, `/unset`, `/unsetg`, `/config`, and `Tab`.
//! This module re-exports it and adds the one check the config crate
//! cannot make: the theme fold, which needs the palette registry that
//! lives in this crate.
pub use dch_config::fields::*;

use dch_config::DchConfig;

/// The running configuration with the display keys of `layered` on it.
///
/// The display's reconciliation of a running snapshot: the engine's
/// configuration stands for everything a runner is built from, while the
/// display keys — which the panel applies itself, and which a local edit
/// accepted after the rollback may have moved — come from the panel's own
/// resolved layers, so an accepted theme change stays on screen. A display
/// value the layers no longer state — an optional one the user dropped —
/// leaves the running configuration with them: kept, the snapshot would
/// reinstall what the layers just unset. A `layered` document that fails to
/// serialize leaves the running configuration as it stands.
pub(crate) fn with_display_keys_from(running: &mut DchConfig, layered: &DchConfig) {
    let Ok(layered) = toml::Value::try_from(layered) else {
        return;
    };
    let Ok(mut document) = toml::Value::try_from(&*running) else {
        return;
    };
    for key in KEYS {
        if !matches!(live(key), Some(Live::Display)) {
            continue;
        }
        let Some(path) = path(key) else {
            continue;
        };
        match at_path(&layered, path) {
            Some(value) => set_path(&mut document, path, value.clone()),
            None => remove_path(&mut document, path),
        }
    }
    if let Ok(reconciled) = DchConfig::from_toml_value(document) {
        *running = reconciled;
    }
}

/// The value at a dotted `path`, when every table on the way stands.
///
/// A segment naming nothing, or naming a value rather than a table, ends
/// the walk with `None` — the caller leaves that key as the running config
/// has it.
fn at_path<'a>(document: &'a toml::Value, path: &str) -> Option<&'a toml::Value> {
    let mut cursor = document;
    for segment in path.split('.') {
        cursor = cursor.get(segment)?;
    }
    Some(cursor)
}

/// Put `value` at a dotted `path`, creating the tables on the way.
///
/// A parent standing as something other than a table ends the walk with
/// nothing set: the vocabulary's paths name tables all the way, so this is
/// a document of a shape it does not know.
fn set_path(document: &mut toml::Value, path: &str, value: toml::Value) {
    let segments: Vec<&str> = path.split('.').collect();
    let Some((leaf, parents)) = segments.split_last() else {
        return;
    };
    let mut cursor = document;
    for parent in parents {
        let Some(table) = cursor.as_table_mut() else {
            return;
        };
        cursor = table
            .entry(parent.to_string())
            .or_insert_with(|| toml::Value::Table(toml::Table::new()));
    }
    if let Some(table) = cursor.as_table_mut() {
        table.insert(leaf.to_string(), value);
    }
}

/// Take the value at a dotted `path` out of the document, when every table on the way stands.
///
/// A segment naming nothing ends the walk with nothing removed — the
/// document already lacks the leaf — and so does a parent standing as
/// something other than a table: the vocabulary's paths name tables all the
/// way, and a document of another shape is left as it is.
fn remove_path(document: &mut toml::Value, path: &str) {
    let segments: Vec<&str> = path.split('.').collect();
    let Some((leaf, parents)) = segments.split_last() else {
        return;
    };
    let mut cursor = document;
    for parent in parents {
        let Some(table) = cursor.as_table_mut() else {
            return;
        };
        match table.get_mut(*parent) {
            Some(next) => cursor = next,
            None => return,
        }
    }
    if let Some(table) = cursor.as_table_mut() {
        table.remove(*leaf);
    }
}

/// Fold a typed theme spelling to the registry key the config stores.
///
/// The palette registry is the terminal crate's, so the host validates the
/// name and folds it — a display spelling (`Gruvbox Dark`) and its
/// lowercase key (`gruvbox_dark`) resolve to the same palette, and the
/// stored spelling is the key, whatever casing the user typed. A name no
/// palette answers to is refused with the pointer at `/themes`, the
/// listing of every spelling that resolves.
///
/// # Errors
///
/// Returns a message naming the word and the listing command when no
/// palette answers to `value`.
pub(crate) fn fold_theme(value: &str) -> Result<String, String> {
    match crate::theme::Theme::by_name(value) {
        Some(theme) => Ok(crate::theme::Theme::key_for_name(theme.name)
            .map_or_else(|| theme.name.to_string(), str::to_string)),
        None => Err(format!(
            "theme: no theme named {value:?} — /themes lists every spelling"
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_theme_set_folds_the_spelling_to_the_registry_key() {
        // "Gruvbox Dark" resolves through the palette table; the stored
        // spelling must be the registry key it folds to, so the file and
        // /config carry one canonical form whatever casing the user
        // typed.
        let folded = fold_theme("Gruvbox Dark").expect("the display spelling resolves");
        assert_eq!(
            folded, "gruvbox_dark",
            "the stored spelling is the registry key"
        );
        assert_eq!(
            fold_theme("nord").expect("a registry key folds to itself"),
            "nord",
        );
    }

    #[test]
    fn a_theme_the_palette_table_cannot_resolve_is_refused() {
        // `/set theme nonsense` used to persist, claim "applied now",
        // and leave the next launch to silently fall back — the exact
        // lie `/theme` refuses for the same word. The fold is the host
        // check that keeps the registry the one authority.
        let refused = fold_theme("not-a-theme").expect_err("a spelling no palette answers to");
        assert!(
            refused.contains("theme")
                && refused.contains("not-a-theme")
                && refused.contains("/themes"),
            "the refusal names the field, the word, and the listing: {refused}"
        );
    }

    #[test]
    fn an_unset_display_value_leaves_the_running_snapshot_with_the_layers() {
        // The layers dropped an optional display value the running
        // snapshot still carries: the merge takes the leaf out with them,
        // so the panel does not reinstall a clipboard command the user
        // just unset. A value the layers still state is copied as before,
        // and a construction field stands untouched.
        let mut running = DchConfig::default();
        running.display.copy_command = Some("wl-copy".to_string());
        running.display.theme = "nord".to_string();
        running.runner.max_turns = 77;
        let mut layered = DchConfig::default();
        layered.display.copy_command = None;
        layered.display.theme = "dch".to_string();
        with_display_keys_from(&mut running, &layered);
        assert_eq!(
            running.display.copy_command, None,
            "the command the layers no longer state leaves the snapshot"
        );
        assert_eq!(
            running.display.theme, "dch",
            "a display value the layers state is copied"
        );
        assert_eq!(
            running.runner.max_turns, 77,
            "and a construction field stands as the engine runs it"
        );
    }

    #[test]
    fn the_shared_vocabulary_is_the_config_crates_own() {
        // The re-export is the whole point: the keys the panel completes,
        // /config lists, and the value commands accept are literally the
        // config crate's table, so the surfaces cannot drift.
        assert!(KEYS.contains(&"theme"));
        assert!(is_key("theme"));
        assert_eq!(
            value_candidates("verbosity"),
            Some(&["quiet", "normal", "verbose"][..]),
        );
        assert_eq!(live("theme"), Some(Live::Display));
    }
}
