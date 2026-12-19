//! The session's own configuration overlay.
//!
//! A [`SessionOverlay`] is the sparse document of the keys a session set
//! by command — only the keys it states, values spelled as the config file
//! spells them, stored beside the transcript in the session envelope. An
//! absent key means "inherit from the defaults"; the effective config a
//! session runs on is recomputed from `defaults ⊕ overlay ⊕ flags` by
//! [`resolve`](crate::resolve), never stored as a whole document.

/// The configuration values a session set for itself, as a sparse document.
///
/// The document has the config file's own shape — sections holding the keys
/// that were set, nothing else — so `{"display": {"theme": "nord"}}` means
/// exactly what `display.theme = "nord"` means in the file. Values are
/// [`toml::Value`]s, so every scalar the file can spell the overlay can
/// carry, and a section may later hold a whole table of its own. The map is
/// ordered by key so a serialization is stable across saves.
#[derive(Debug, Clone, Default, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct SessionOverlay {
    /// The document's sections, each mapping key names to values.
    ///
    /// A value that is itself [`toml::Value::Table`] is a nested path —
    /// `runner.compaction.auto_compact` lives under `"runner"` as a table
    /// holding `"compaction"`. Every accessor in this module navigates and
    /// creates such nesting from the dotted paths callers hand it.
    ///
    /// Flattened into the overlay itself: the document's sections are the
    /// overlay's own keys in the envelope, never a wrapper table.
    #[serde(flatten)]
    root: toml::map::Map<String, toml::Value>,
}

impl SessionOverlay {
    /// An overlay carrying nothing: every key inherits from the defaults.
    ///
    /// The state of a fresh session before its first command, and of a
    /// `/clear`ed one — the empty document a serialization skips.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// An overlay carrying exactly the one entry at dotted `path`.
    ///
    /// The shape the per-entry adoptions and the candidate checks build:
    /// a single-key document, resolved on its own so one entry's refusal
    /// can be told apart from another's.
    #[must_use]
    pub fn new_with(path: &str, value: toml::Value) -> Self {
        let mut overlay = Self::new();
        overlay.set(path, value);
        overlay
    }

    /// Whether the overlay states nothing.
    ///
    /// `true` until a first key is set and again after the last one is
    /// removed; the envelope skips an empty overlay on write and an older
    /// file reads back as one.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.root.is_empty()
    }

    /// Set the value at the dotted `path`, creating its sections.
    ///
    /// The path's segments name the sections from the root — `"theme"` under
    /// `display` is `"display.theme"` — and each missing segment becomes a
    /// table on the way down, so a first set can land three levels deep. A
    /// value already standing at the path (a table grown for a deeper key
    /// included) is replaced.
    pub fn set(&mut self, path: &str, value: toml::Value) {
        let Some((head, tail)) = split_path(path) else {
            return;
        };
        if tail.is_empty() {
            self.root.insert(head, value);
            return;
        }
        let entry = self
            .root
            .entry(head)
            .or_insert_with(|| toml::Value::Table(toml::map::Map::new()));
        if !entry.is_table() {
            *entry = toml::Value::Table(toml::map::Map::new());
        }
        set_in_table(entry, &tail, value);
    }

    /// The value at the dotted `path`, or `None` when nothing stands there.
    ///
    /// A path whose middle segment holds a scalar rather than a table names
    /// nothing — `None`, the same answer as absence, because both read as
    /// "inherit from the defaults".
    #[must_use]
    pub fn get(&self, path: &str) -> Option<&toml::Value> {
        let (head, tail) = split_path(path)?;
        let mut value = self.root.get(&head)?;
        for segment in tail {
            value = value.as_table()?.get(&segment)?;
        }
        Some(value)
    }

    /// Whether a value stands at the dotted `path`.
    ///
    /// `/config`'s session mark reads this: a key the overlay states is
    /// this session's own, whatever the value — an override to `false`
    /// stands exactly like one to `true`.
    #[must_use]
    pub fn contains(&self, path: &str) -> bool {
        self.get(path).is_some()
    }

    /// Remove the value at the dotted `path`, returning it when it stood.
    ///
    /// Sections left holding nothing are pruned, so removing a session's
    /// last `display` key leaves the document exactly as it was before the
    /// first one was set — an empty overlay again, skipped on the next save.
    pub fn remove(&mut self, path: &str) -> Option<toml::Value> {
        let (head, tail) = split_path(path)?;
        if tail.is_empty() {
            return self.root.remove(&head);
        }
        let table = self.root.get_mut(&head)?.as_table_mut()?;
        let removed = remove_from_table(table, &tail);
        if table.is_empty() {
            self.root.remove(&head);
        }
        removed
    }

    /// Keep the entries a saved session may carry, refusing the rest by name.
    ///
    /// The trust boundary's cut, in path order: each stated leaf is read
    /// against [`session_may_carry`](crate::config::fields::session_may_carry)
    /// — the session keeps its own keys and loses the operator's — and the
    /// refused paths come back named, so a resume can say what the saved
    /// document tried to carry. An array the document states whole is one
    /// entry, refused or kept as a unit; a table is cut leaf by leaf, so a
    /// section holding both a session's key and the operator's keeps the one
    /// and refuses the other. Nothing of a refused entry is kept in part.
    #[must_use]
    pub fn session_owned(&self) -> (SessionOverlay, Vec<String>) {
        let mut kept = SessionOverlay::new();
        let mut refused = Vec::new();
        for (path, value) in self.entries() {
            if crate::config::fields::session_may_carry(&path) {
                kept.set(&path, value);
            } else {
                refused.push(path);
            }
        }
        (kept, refused)
    }

    /// Every stated path with its value, in path order.
    ///
    /// The walk a resume's per-entry adoption takes and a rendered document
    /// needs: one dotted path per leaf, sorted, whatever depth the leaf
    /// sits at.
    #[must_use]
    pub fn entries(&self) -> Vec<(String, toml::Value)> {
        let mut paths = Vec::new();
        for (section, value) in &self.root {
            collect_paths(section, value, &mut paths);
        }
        paths.sort_by(|left, right| left.0.cmp(&right.0));
        paths
    }
}

/// Split a dotted path into its first segment and the rest.
///
/// `"display.theme"` splits into `("display", ["theme"])`; a bare leaf has
/// an empty rest. `None` for an empty path — nothing names nothing.
fn split_path(path: &str) -> Option<(String, Vec<String>)> {
    let mut segments = path.split('.').map(str::trim).filter(|s| !s.is_empty());
    let head = segments.next()?;
    Some((head.to_string(), segments.map(str::to_string).collect()))
}

/// Set `value` at the remaining `path` inside `table`, creating sections.
///
/// The recursion behind [`SessionOverlay::set`]: each segment but the last
/// descends into (or replaces with) a table; the last receives the value.
fn set_in_table(table: &mut toml::Value, path: &[String], value: toml::Value) {
    if table.as_table_mut().is_none() {
        *table = toml::Value::Table(toml::map::Map::new());
    }
    let Some(entries) = table.as_table_mut() else {
        return;
    };
    let Some((head, tail)) = path.split_first() else {
        return;
    };
    if tail.is_empty() {
        entries.insert(head.clone(), value);
        return;
    }
    let entry = entries
        .entry(head.clone())
        .or_insert_with(|| toml::Value::Table(toml::map::Map::new()));
    set_in_table(entry, tail, value);
}

/// Remove the value at the remaining `path` inside `table`.
///
/// The recursion behind [`SessionOverlay::remove`]: the last segment is
/// taken out of its table; a middle segment names nothing when it does not
/// hold a table.
fn remove_from_table(
    table: &mut toml::map::Map<String, toml::Value>,
    path: &[String],
) -> Option<toml::Value> {
    let (head, tail) = path.split_first()?;
    if tail.is_empty() {
        return table.remove(head);
    }
    let inner = table.get_mut(head)?.as_table_mut()?;
    let removed = remove_from_table(inner, tail);
    if inner.is_empty() {
        table.remove(head);
    }
    removed
}

/// Collect every leaf of `value` as a dotted path prefixed by `prefix`.
///
/// A table descends into its entries; a scalar or an array is itself the
/// leaf at `prefix` — an array is one value the overlay states whole, the
/// way the file spells one.
fn collect_paths(prefix: &str, value: &toml::Value, paths: &mut Vec<(String, toml::Value)>) {
    if let toml::Value::Table(entries) = value {
        for (key, inner) in entries {
            let path = format!("{prefix}.{key}");
            collect_paths(&path, inner, paths);
        }
        return;
    }
    paths.push((prefix.to_string(), value.clone()));
}

#[cfg(test)]
mod tests {
    use super::*;

    fn overlay(pairs: &[(&str, &str)]) -> SessionOverlay {
        let mut overlay = SessionOverlay::new();
        for (path, value) in pairs {
            overlay.set(path, toml::Value::String((*value).to_string()));
        }
        overlay
    }

    #[test]
    fn a_set_lands_at_its_dotted_path() {
        let mut overlay = SessionOverlay::new();
        overlay.set("display.theme", toml::Value::String("nord".to_string()));
        assert_eq!(
            overlay.get("display.theme"),
            Some(&toml::Value::String("nord".to_string())),
        );
        assert!(
            overlay.contains("display.theme"),
            "the set key stands at its path"
        );
        assert!(!overlay.is_empty(), "one key set is an overlay");
    }

    #[test]
    fn a_path_through_a_scalar_names_nothing() {
        let mut overlay = SessionOverlay::new();
        overlay.set("api", toml::Value::String("blocker".to_string()));
        overlay.set("api.model", toml::Value::String("glm-4.6".to_string()));
        assert_eq!(
            overlay.get("api.model"),
            Some(&toml::Value::String("glm-4.6".to_string())),
            "a set through a scalar replaces it with the table the path needs"
        );
    }

    #[test]
    fn an_empty_path_sets_nothing_and_gets_nothing() {
        let mut overlay = SessionOverlay::new();
        overlay.set("", toml::Value::String("x".to_string()));
        overlay.set(".", toml::Value::String("x".to_string()));
        assert!(
            overlay.is_empty(),
            "an empty or bare-dotted path sets no key"
        );
        assert_eq!(overlay.get(""), None, "the empty path gets nothing");
    }

    #[test]
    fn a_removed_key_leaves_no_empty_sections_behind() {
        let mut subject = overlay(&[("display.theme", "nord"), ("api.model", "m")]);
        assert_eq!(
            subject.remove("display.theme"),
            Some(toml::Value::String("nord".to_string())),
        );
        assert!(
            !subject.contains("display.theme"),
            "the removed key no longer stands"
        );
        assert!(
            subject.get("display").is_none(),
            "the emptied section is pruned: {subject:?}"
        );
        assert!(subject.contains("api.model"), "the other section stands");
    }

    #[test]
    fn removing_the_last_key_empties_the_overlay() {
        let mut subject = overlay(&[("display.theme", "nord")]);
        subject.remove("display.theme");
        assert!(subject.is_empty(), "one key set and removed is no overlay");
    }

    #[test]
    fn removing_an_absent_path_removes_nothing() {
        let mut subject = overlay(&[("display.theme", "nord")]);
        assert_eq!(
            subject.remove("runner.max_turns"),
            None,
            "nothing stood at the absent path"
        );
        assert!(subject.contains("display.theme"), "untouched");
    }

    #[test]
    fn a_deep_path_round_trips_through_a_three_level_set() {
        let mut overlay = SessionOverlay::new();
        overlay.set(
            "runner.compaction.auto_compact",
            toml::Value::Boolean(false),
        );
        assert_eq!(
            overlay.get("runner.compaction.auto_compact"),
            Some(&toml::Value::Boolean(false)),
        );
    }

    #[test]
    fn entries_walks_every_leaf_sorted_by_path() {
        let mut subject = overlay(&[("display.theme", "nord"), ("api.model", "m")]);
        subject.set("runner.compaction.max_turns_total", toml::Value::Integer(5));
        let paths: Vec<String> = subject
            .entries()
            .into_iter()
            .map(|(path, _)| path)
            .collect();
        assert_eq!(
            paths,
            vec![
                "api.model".to_string(),
                "display.theme".to_string(),
                "runner.compaction.max_turns_total".to_string(),
            ],
        );
    }

    #[test]
    fn an_array_is_one_leaf_whole() {
        let mut overlay = SessionOverlay::new();
        overlay.set(
            "display.rows",
            toml::Value::Array(vec![toml::Value::Integer(1), toml::Value::Integer(2)]),
        );
        assert_eq!(
            overlay.get("display.rows"),
            Some(&toml::Value::Array(vec![
                toml::Value::Integer(1),
                toml::Value::Integer(2),
            ])),
            "an array the overlay states stands whole, never merged element-wise"
        );
    }

    #[test]
    fn the_document_shape_serializes_as_the_file_sections() {
        let subject = overlay(&[("display.theme", "nord"), ("api.model", "glm-4.6")]);
        let json = serde_json::to_value(&subject).expect("the overlay serializes");
        assert_eq!(
            json,
            serde_json::json!({
                "display": { "theme": "nord" },
                "api": { "model": "glm-4.6" },
            }),
            "the envelope shape is the file's own sections, nothing else"
        );
    }

    #[test]
    fn an_empty_overlay_serializes_to_an_empty_document() {
        let json = serde_json::to_value(SessionOverlay::new()).expect("serializes");
        assert_eq!(
            json,
            serde_json::json!({}),
            "the empty overlay is the empty document"
        );
    }

    #[test]
    fn a_saved_shape_loads_back_to_the_same_overlay() {
        let subject = overlay(&[("runner.max_turns", "50"), ("api.model", "glm-4.6")]);
        let json = serde_json::to_string(&subject).expect("serializes");
        let back: SessionOverlay = serde_json::from_str(&json).expect("parses back");
        assert_eq!(back, subject, "save then load is a lossless round trip");
    }
}
