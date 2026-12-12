//! The settable configuration surface, under the TUI's own path.
//!
//! The vocabulary itself — the keys, their liveness classes, their value
//! tables, the set/get pair, the dotted paths — lives in
//! [`dch_config::fields`], where the binary, the TUI,
//! and the loop all read it: one vocabulary for `/set`, `/setg`, `/unset`,
//! `/unsetg`, `/config`, and `Tab`, spelled once. This module re-exports it
//! under the path the panel has always used, and adds the one check the
//! config crate cannot make: the theme fold, which needs the palette
//! registry that lives here.
pub use dch_config::fields::*;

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
