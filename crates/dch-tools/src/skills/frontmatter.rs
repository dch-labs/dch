//! `SKILL.md` frontmatter: split, parse leniently, repair, and the name rules.
//!
//! The frontmatter is the YAML block between two `---` lines at the top of a
//! `SKILL.md`; everything after the closing marker is the body. This module
//! never touches the filesystem: it takes a file's text and returns the fields
//! dch reads, the body, and the warnings a lenient reader owes the user — the
//! standard's own reference corpus violates its length caps, so a file that
//! is merely irregular loads, and only one that cannot be read at all fails.

use serde::Deserialize;
use serde::de::SeqAccess;
use serde::de::Visitor;
use serde_yaml::Value;

/// The scalar keys whose values are prose and may carry an unquoted colon.
///
/// Only these are candidates for [`repair_scalar_lines`]: a value such as `Use when: the user asks` is one string to a person and a nested mapping to YAML, and quoting it is the repair. Every other key is left as the file wrote it.
const PROSE_KEYS: &[&str] = &[
    "name",
    "description",
    "license",
    "compatibility",
    "when_to_use",
    "argument-hint",
];

/// The most characters a skill name may have, per the standard.
///
/// A longer declared name still loads, keyed as declared, with a [`NameWarning::TooLong`] — the reference corpus's own skills exceed it.
pub const MAX_NAME_CHARS: usize = 64;

/// The frontmatter fields dch reads.
///
/// Every field is optional and unknown keys are tolerated, so a file written
/// for another client parses here whether it carries the standard's fields,
/// Claude Code's extensions, or keys no client has heard of yet. A file
/// without frontmatter yields the default value of every field.
#[derive(Debug, Default, Clone, PartialEq, Eq, Deserialize)]
#[serde(default)]
pub struct Frontmatter {
    /// The invocation name the skill declares.
    ///
    /// The standard requires it to equal the parent directory's name; dch
    /// keys a skill by it when it is present and safe, and warns on a
    /// mismatch rather than refusing the file.
    pub name: Option<String>,

    /// What the skill does and when to use it.
    ///
    /// The one field the model sees for every discovered skill; when it is
    /// missing, discovery falls back to the first line of the body.
    pub description: Option<String>,

    /// The license the skill is distributed under, as free text.
    ///
    /// Kept and shown by `/skills`; dch never interprets it.
    pub license: Option<String>,

    /// The environment the skill expects, if it says so.
    ///
    /// Shown to the model at activation and to the user in `/skills`; most
    /// skills have none.
    pub compatibility: Option<String>,

    /// Arbitrary string-keyed metadata the standard reserves for clients.
    ///
    /// Kept as the YAML value the file carried, whatever its shape, and never
    /// acted on.
    pub metadata: Option<Value>,

    /// The tools the skill says it needs, space-separated in the file.
    ///
    /// Surfaced to the user and never enforced: a skill cannot pre-approve
    /// anything the session's permission mode would ask about.
    #[serde(rename = "allowed-tools")]
    pub allowed_tools: Option<StringOrList>,

    /// A Claude Code extension: when to use the skill.
    ///
    /// Appended to the description with a space at discovery, so the model sees one line in the catalog; never read again afterwards.
    #[serde(rename = "when_to_use")]
    pub when_to_use: Option<String>,

    /// A Claude Code extension: the argument hint `/skills <name>` prints beside the skill.
    ///
    /// Spelled `[file]` or `"<file> [action]"`; completion offers names only, so the hint reaches the user through the listing alone.
    #[serde(rename = "argument-hint")]
    pub argument_hint: Option<String>,

    /// A Claude Code extension: the skill is for the user to invoke, not the model.
    ///
    /// `true` hides the skill from the catalog and from the `Skill` tool's enum while `/skill` still reaches it.
    #[serde(rename = "disable-model-invocation")]
    pub disable_model_invocation: Option<LenientBool>,

    /// A Claude Code extension: the user may not invoke the skill directly.
    ///
    /// `false` hides it from `/skill`; the model can still load it.
    #[serde(rename = "user-invocable")]
    pub user_invocable: Option<LenientBool>,

    /// A Claude Code extension: the named placeholders the skill takes.
    ///
    /// The names resolve positionally against the arguments a user supplies
    /// with `/skill <name> <args>`; a body's `$name` outside this list is
    /// left as written.
    pub arguments: Option<StringOrList>,
}

/// A parsed `SKILL.md`: its fields and its body.
///
/// The result of [`parse_skill_document`]: what the file declared, whether it declared anything, and the instructions after the frontmatter — the three facts every later step, from discovery to activation, works from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkillDocument {
    /// The frontmatter fields, every one default when the file had no frontmatter block.
    ///
    /// The strict parse's result when the block was well-formed YAML, else the repaired block's; the same type either way, so no caller distinguishes the two.
    pub frontmatter: Frontmatter,

    /// Whether the file opened with a `---` line and carried a closing marker.
    ///
    /// `false` means the whole file is the body — the standard's spelling of
    /// a skill with no metadata, which dch still loads.
    pub has_frontmatter: bool,

    /// The Markdown after the closing marker, trimmed at both ends.
    ///
    /// Exactly what the model receives at activation, before substitution; a file without frontmatter yields its whole text here.
    pub body: String,
}

/// Why a `SKILL.md` could not be read as a skill at all.
///
/// The one failure of this module: a frontmatter block that is not YAML even
/// after the scalar repair. Everything else about a file is a warning.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum FrontmatterError {
    /// The frontmatter block failed to parse, before and after repair.
    ///
    /// Carries both parser messages so the diagnostic tells the user what
    /// the file said and what was tried.
    #[error("frontmatter is not valid YAML even after scalar repair: {0}")]
    Unparseable(String),
}

/// A boolean the way skill authors spell them.
///
/// The standard says `true` and `false`; the files in the wild say `yes`,
/// `on`, and `1`. Each of those loads as the boolean it means, in any case;
/// anything else is a parse error, because a skill that says `maybe` is
/// broken, not lenient.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LenientBool(pub bool);

/// A frontmatter value spelled either as one string or as a list.
///
/// `allowed-tools: Read Grep` and `allowed-tools: [Read, Grep]` mean the same
/// thing; the normalised form is the words joined by single spaces, so the
/// rest of dch never sees the difference.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StringOrList(pub String);

/// The name a skill is invoked by, and what was wrong with it, if anything.
///
/// [`resolve_invocation_name`]'s answer: the key the index uses, and the warning a reader is owed when the file or its directory named the skill irregularly.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InvocationName {
    /// The key the skill is indexed under.
    ///
    /// The frontmatter's name when it is usable, else the directory's; the model and `/skill` both spell it this way.
    pub name: String,

    /// What a reader should be told about the name; `None` when the file named its skill cleanly.
    ///
    /// Carried into discovery's `Warning` diagnostic, so the user hears of a mismatch or a long name and the skill loads all the same.
    pub warning: Option<NameWarning>,
}

/// What was irregular about a skill's name.
///
/// Every case loads the skill; only a name that is unusable with no usable directory behind it makes the caller skip one. The warning says which, so the diagnostic can say it too.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NameWarning {
    /// The declared name differs from the directory's.
    ///
    /// The standard requires equality; dch keeps the declared name and reports the mismatch, because the reference corpus itself disagrees with its directories.
    Mismatch {
        /// The name the frontmatter declared.
        ///
        /// The name the skill loads under.
        declared: String,

        /// The name of the directory holding the file.
        ///
        /// What the standard says the name should have been.
        directory: String,
    },

    /// The declared name is longer than the standard allows; it still loads.
    ///
    /// The payload is the length; the skill is keyed as declared.
    TooLong(usize),

    /// The declared name is usable but not in the standard's spelling.
    ///
    /// Uppercase letters, underscores, a doubled hyphen. Loaded under the declared name all the same: the reference corpus's own skills break the charset rule, and a name a user can type and see is a name dch can key.
    NonCanonical(String),

    /// The name cannot be a key or be shown safely.
    ///
    /// Control characters, angle brackets, or nothing at all. The skill loads under its directory's name instead; the payload is what the file declared.
    Unsafe(String),
}

impl NameWarning {
    /// The diagnostic text for this warning, as discovery reports it.
    ///
    /// One sentence in the voice of the other discovery diagnostics, naming the skill and what was done despite the irregularity.
    #[must_use]
    pub fn message(&self) -> String {
        match self {
            Self::Mismatch {
                declared,
                directory,
            } => {
                format!(
                    "name {declared:?} differs from its directory {directory:?}; loaded as {declared:?}"
                )
            }
            Self::TooLong(len) => {
                format!(
                    "name is {len} characters, over the standard's {MAX_NAME_CHARS}; loaded anyway"
                )
            }
            Self::NonCanonical(name) => {
                format!(
                    "name {name:?} is not in the standard's spelling — lowercase letters, digits \
                     and single hyphens; loaded anyway"
                )
            }
            Self::Unsafe(name) => {
                format!(
                    "name {name:?} cannot be used: it holds control characters or angle brackets, or is empty"
                )
            }
        }
    }
}

impl<'de> Deserialize<'de> for LenientBool {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        struct BoolVisitor;

        impl Visitor<'_> for BoolVisitor {
            type Value = LenientBool;

            fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                formatter.write_str("a boolean: true/false, yes/no, on/off, or 1/0")
            }

            fn visit_bool<E>(self, v: bool) -> Result<Self::Value, E> {
                Ok(LenientBool(v))
            }

            fn visit_i64<E>(self, v: i64) -> Result<Self::Value, E>
            where
                E: serde::de::Error,
            {
                match v {
                    1 => Ok(LenientBool(true)),
                    0 => Ok(LenientBool(false)),
                    _ => Err(E::custom(format!("{v} is not a boolean"))),
                }
            }

            fn visit_u64<E>(self, v: u64) -> Result<Self::Value, E>
            where
                E: serde::de::Error,
            {
                self.visit_i64(i64::try_from(v).unwrap_or(i64::MAX))
            }

            fn visit_str<E>(self, v: &str) -> Result<Self::Value, E>
            where
                E: serde::de::Error,
            {
                match v.trim().to_ascii_lowercase().as_str() {
                    "true" | "yes" | "on" | "1" => Ok(LenientBool(true)),
                    "false" | "no" | "off" | "0" => Ok(LenientBool(false)),
                    _ => Err(E::custom(format!("{v:?} is not a boolean"))),
                }
            }
        }

        deserializer.deserialize_any(BoolVisitor)
    }
}

impl<'de> Deserialize<'de> for StringOrList {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        struct ListVisitor<'de>(std::marker::PhantomData<&'de ()>);

        impl<'de> Visitor<'de> for ListVisitor<'de> {
            type Value = StringOrList;

            fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                formatter.write_str("a string of words or a list of strings")
            }

            fn visit_str<E>(self, v: &str) -> Result<Self::Value, E> {
                Ok(StringOrList(split_words(v)))
            }

            fn visit_seq<A>(self, mut seq: A) -> Result<Self::Value, A::Error>
            where
                A: SeqAccess<'de>,
            {
                let mut words = Vec::new();
                while let Some(item) = seq.next_element::<String>()? {
                    words.extend(split_words(&item).split(' ').map(ToOwned::to_owned));
                }
                Ok(StringOrList(words.join(" ")))
            }
        }

        deserializer.deserialize_any(ListVisitor(std::marker::PhantomData))
    }
}

/// Split `text` on whitespace and commas into one normalised, space-joined string.
///
/// The normal form of a `StringOrList`, so a string and a list spelling the same tools compare equal.
fn split_words(text: &str) -> String {
    text.split(|c: char| c.is_whitespace() || c == ',')
        .filter(|w| !w.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

/// Split a `SKILL.md`'s text into its frontmatter and body, parsing leniently.
///
/// A leading byte-order mark is stripped and CRLF line endings are read as LF.
/// Frontmatter counts only when the very first line is `---` and a later line
/// is exactly `---` again; otherwise the whole text is the body and every
/// field is default. The block is parsed with its prose scalars quoted first
/// ([`repair_scalar_lines`]) and as written when that fails — the order
/// matters, because strict YAML reads `description: Forms #1 and #2` as
/// `Forms` followed by a comment, and never reports an error to repair.
///
/// # Errors
///
/// [`FrontmatterError::Unparseable`] when the block is not YAML in either
/// form; the message carries both attempts.
pub fn parse_skill_document(text: &str) -> Result<SkillDocument, FrontmatterError> {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let text = text.replace("\r\n", "\n");
    let text = text.as_str();
    let Some(after_open) = text.strip_prefix("---") else {
        return Ok(all_body(text));
    };
    if !after_open.is_empty() && !after_open.starts_with('\n') {
        return Ok(all_body(text));
    }
    let Some((block, body)) = split_closing_marker(after_open) else {
        return Ok(all_body(text));
    };
    let frontmatter = match serde_yaml::from_str::<Frontmatter>(&repair_scalar_lines(block)) {
        Ok(parsed) => parsed,
        Err(first) => serde_yaml::from_str::<Frontmatter>(block).map_err(|second| {
            FrontmatterError::Unparseable(format!("{first}; as written: {second}"))
        })?,
    };
    Ok(SkillDocument {
        frontmatter,
        has_frontmatter: true,
        body: body.trim().to_owned(),
    })
}

/// The document for a file with no frontmatter: every field default, the text the body.
///
/// The standard's spelling of a skill with no metadata; dch loads it, taking the name from the directory and the description from the first body line.
fn all_body(text: &str) -> SkillDocument {
    SkillDocument {
        frontmatter: Frontmatter::default(),
        has_frontmatter: false,
        body: text.trim().to_owned(),
    }
}

/// Find the closing `---` in `rest` (the text after the opening marker).
///
/// The marker is the first line that is exactly `---` once trailing spaces
/// are dropped. Returns the block before it and the text after it; `None`
/// when no line closes the block.
#[must_use]
pub fn split_closing_marker(rest: &str) -> Option<(&str, &str)> {
    let mut offset = 0;
    for line in rest.split_inclusive('\n') {
        let content = line.strip_suffix('\n').unwrap_or(line);
        if content.trim_end() == "---" {
            let block = rest.get(..offset)?;
            let body = rest.get(offset.saturating_add(line.len())..).unwrap_or("");
            return Some((block, body));
        }
        offset = offset.saturating_add(line.len());
    }
    None
}

/// Quote the prose scalars of a frontmatter block so YAML reads them as prose.
///
/// A line such as `description: Use this skill when: the user asks` is one
/// mapping with a nested key to YAML and a description to a person, and
/// `argument-hint: [file]` — Claude Code's own spelling — is a one-element
/// list; the repair rewrites every `key: value` line of the prose keys whose
/// value holds `: ` or ` #`, and every bare `argument-hint` that opens with
/// `[`, into a double-quoted scalar, leaving quoted values, block scalars,
/// and every other key alone.
#[must_use]
pub fn repair_scalar_lines(block: &str) -> String {
    block
        .lines()
        .map(|line| match split_key_value(line) {
            Some((key, value)) if is_bare_prose(key, value) => {
                format!(
                    "{key}: \"{}\"",
                    value.replace('\\', "\\\\").replace('"', "\\\"")
                )
            }
            _ => line.to_owned(),
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Split a frontmatter line into its key and value when it is a `key: value` mapping.
///
/// Returns `None` for continuation lines, comments, and anything that is not a plain mapping, so the repair only ever rewrites what it should.
fn split_key_value(line: &str) -> Option<(&str, &str)> {
    let (key, rest) = line.split_once(':')?;
    if key.is_empty()
        || !key
            .chars()
            .all(|c| c.is_alphanumeric() || c == '_' || c == '-')
    {
        return None;
    }
    let value = rest.strip_prefix(' ').unwrap_or(rest);
    Some((key, value.trim_end()))
}

/// Whether a `key: value` line is one the repair should quote.
///
/// A prose key whose bare value holds `: ` or ` #` — the two spellings YAML
/// reads as structure or as a comment — and an `argument-hint` whose bare
/// value opens with `[`, which YAML would read as a list; quoted values,
/// block scalars, and every other opening bracket are already safe.
fn is_bare_prose(key: &str, value: &str) -> bool {
    if !PROSE_KEYS.contains(&key) || value.is_empty() {
        return false;
    }
    if key == "argument-hint" && value.starts_with('[') {
        return true;
    }
    !value.starts_with(['"', '\'', '|', '>', '[', '{'])
        && (value.contains(": ") || value.contains(" #"))
}

/// The form of a description that may enter the prompt.
///
/// Control characters are dropped, `<`, `>` and `&` are escaped so a
/// description cannot open a tag of its own inside the catalog, and every
/// run of whitespace collapses to one space. Applied to descriptions and
/// compatibility notes wherever they are rendered — never to a body, which
/// is the skill's own Markdown.
#[must_use]
pub fn sanitize_for_prompt(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '&' => out.push_str("&amp;"),
            _ if c.is_control() && !c.is_whitespace() => {}
            _ => out.push(c),
        }
    }
    out.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Whether `name` is a valid skill name by the standard's rules.
///
/// One to [`MAX_NAME_CHARS`] characters of lowercase letters, digits and
/// hyphens, with no hyphen at either end and no two in a row.
#[must_use]
pub fn is_safe_name(name: &str) -> bool {
    (1..=MAX_NAME_CHARS).contains(&name.chars().count())
        && name
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
        && !name.starts_with('-')
        && !name.ends_with('-')
        && !name.contains("--")
}

/// Whether `name` can serve as a key and be shown to a user at all.
///
/// The bar below [`is_safe_name`]: a name with a control character, an angle
/// bracket, or nothing in it cannot be typed, displayed, or matched, whatever
/// else is true of it; any other string is usable even when it breaks the
/// standard's spelling.
#[must_use]
pub fn is_usable_name(name: &str) -> bool {
    !name.is_empty() && !name.chars().any(|c| c.is_control() || c == '<' || c == '>')
}

/// Decide the name a skill is invoked by, from what the file and the directory say.
///
/// The frontmatter's name wins when it is usable: keyed as declared, with a
/// [`NameWarning::Mismatch`] when the directory says otherwise and a
/// [`NameWarning::TooLong`] when it runs past the standard's cap — loaded
/// either way, because the reference corpus's own skills do both. A declared
/// name that is not usable falls back to the directory's name with a
/// [`NameWarning::Unsafe`]; a file with no frontmatter name takes the
/// directory's silently; a directory that is not usable either way yields
/// the empty name and [`NameWarning::Unsafe`], and the caller skips the skill.
#[must_use]
pub fn resolve_invocation_name(frontmatter: Option<&str>, dir: Option<&str>) -> InvocationName {
    let declared = frontmatter.map(str::trim).filter(|n| !n.is_empty());
    match declared {
        Some(name) if is_usable_name(name) => {
            let warning = if name.chars().count() > MAX_NAME_CHARS {
                Some(NameWarning::TooLong(name.chars().count()))
            } else if dir.is_some_and(|d| d != name) {
                Some(NameWarning::Mismatch {
                    declared: name.to_owned(),
                    directory: dir.unwrap_or_default().to_owned(),
                })
            } else if !is_safe_name(name) {
                Some(NameWarning::NonCanonical(name.to_owned()))
            } else {
                None
            };
            InvocationName {
                name: name.to_owned(),
                warning,
            }
        }
        _ => match dir.filter(|d| is_usable_name(d)) {
            Some(directory) => InvocationName {
                name: directory.to_owned(),
                warning: declared.map(|d| NameWarning::Unsafe(d.to_owned())),
            },
            None => InvocationName {
                name: String::new(),
                warning: Some(NameWarning::Unsafe(declared.unwrap_or_default().to_owned())),
            },
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frontmatter_of(text: &str) -> Frontmatter {
        parse_skill_document(text).expect("parses").frontmatter
    }

    #[test]
    fn parse_reads_the_standard_fields_and_tolerates_unknown_keys() {
        let doc = parse_skill_document(
            "---\nname: pdf\ndescription: Extract PDF text.\nlicense: Complete terms in LICENSE.txt\ncompatibility: Requires qpdf\nmetadata:\n  author: example\nallowed-tools: Read Grep\nwhen_to_use: when PDFs appear\nargument-hint: \"[file]\"\ndisable-model-invocation: true\nuser-invocable: no\narguments: file, out\nfuture-key: anything\n---\n# Body\n",
        )
        .expect("parses");
        assert_eq!(doc.frontmatter.name.as_deref(), Some("pdf"));
        assert_eq!(
            doc.frontmatter.license.as_deref(),
            Some("Complete terms in LICENSE.txt")
        );
        assert_eq!(
            doc.frontmatter.compatibility.as_deref(),
            Some("Requires qpdf")
        );
        assert_eq!(
            doc.frontmatter.allowed_tools.as_ref().map(|t| t.0.as_str()),
            Some("Read Grep")
        );
        assert_eq!(
            doc.frontmatter.when_to_use.as_deref(),
            Some("when PDFs appear")
        );
        assert_eq!(doc.frontmatter.argument_hint.as_deref(), Some("[file]"));
        assert_eq!(
            doc.frontmatter.disable_model_invocation,
            Some(LenientBool(true))
        );
        assert_eq!(doc.frontmatter.user_invocable, Some(LenientBool(false)));
        assert_eq!(
            doc.frontmatter.arguments.as_ref().map(|a| a.0.as_str()),
            Some("file out")
        );
        assert!(doc.has_frontmatter);
        assert_eq!(doc.body, "# Body");
    }

    #[test]
    fn parse_reads_the_reference_corpus_pdf_skill() {
        let text = include_str!("fixtures/anthropic-pdf.SKILL.md");
        let doc = parse_skill_document(text).expect("parses");
        assert_eq!(doc.frontmatter.name.as_deref(), Some("pdf"));
        assert!(
            doc.frontmatter
                .description
                .as_deref()
                .is_some_and(|d| d.contains("PDF"))
        );
        assert_eq!(
            doc.frontmatter.license.as_deref(),
            Some("Complete terms in LICENSE.txt")
        );
        assert!(doc.body.contains("# PDF"));
    }

    #[test]
    fn parse_repairs_unquoted_colon_scalars() {
        let fm = frontmatter_of(
            "---\nname: x\ndescription: Use this skill when: the user asks\n---\nbody\n",
        );
        assert_eq!(
            fm.description.as_deref(),
            Some("Use this skill when: the user asks")
        );
    }

    #[test]
    fn parse_accepts_an_unquoted_bracketed_argument_hint() {
        let fm =
            frontmatter_of("---\nname: pdf\ndescription: d.\nargument-hint: [file]\n---\nbody\n");
        assert_eq!(fm.argument_hint.as_deref(), Some("[file]"));
        let fm = frontmatter_of(
            "---\nname: rm\ndescription: d.\nargument-hint: [from] [to]\n---\nbody\n",
        );
        assert_eq!(fm.argument_hint.as_deref(), Some("[from] [to]"));
        let fm =
            frontmatter_of("---\nname: q\ndescription: d.\nargument-hint: \"[file]\"\n---\nbody\n");
        assert_eq!(
            fm.argument_hint.as_deref(),
            Some("[file]"),
            "already quoted: untouched"
        );
    }

    #[test]
    fn parse_repairs_a_hash_inside_a_description() {
        let fm = frontmatter_of("---\nname: x\ndescription: Forms #1 and #2\n---\nbody\n");
        assert_eq!(fm.description.as_deref(), Some("Forms #1 and #2"));
    }

    #[test]
    fn parse_leaves_a_quoted_scalar_alone() {
        let repaired = repair_scalar_lines("description: \"when: x\"");
        assert_eq!(repaired, "description: \"when: x\"");
    }

    #[test]
    fn parse_without_marker_is_all_body() {
        let doc = parse_skill_document("# Just a body\nwith lines").expect("parses");
        assert!(!doc.has_frontmatter);
        assert_eq!(doc.body, "# Just a body\nwith lines");
        assert_eq!(doc.frontmatter, Frontmatter::default());
    }

    #[test]
    fn parse_without_closing_marker_is_all_body() {
        let doc = parse_skill_document("---\nname: x\nno closing marker").expect("parses");
        assert!(!doc.has_frontmatter);
        assert_eq!(doc.body, "---\nname: x\nno closing marker");
    }

    #[test]
    fn parse_unparseable_after_repair_is_error() {
        let err = parse_skill_document("---\nname: [unclosed\n---\nbody\n").expect_err("refuses");
        let FrontmatterError::Unparseable(message) = err;
        assert!(message.contains("as written"), "{message}");
    }

    #[test]
    fn parse_tolerates_bom_and_crlf() {
        let text = "\u{feff}---\r\nname: crlf\r\ndescription: lines\r\n---\r\nbody line\r\n";
        let doc = parse_skill_document(text).expect("parses");
        assert_eq!(doc.frontmatter.name.as_deref(), Some("crlf"));
        assert_eq!(doc.body, "body line");
    }

    #[test]
    fn parse_treats_a_dashed_first_line_that_is_not_a_marker_as_body() {
        let doc = parse_skill_document("----\nname: x\n").expect("parses");
        assert!(!doc.has_frontmatter);
    }

    #[test]
    fn lenient_bool_accepts_every_spelling() {
        for (text, expected) in [
            ("yes", true),
            ("on", true),
            ("1", true),
            ("TRUE", true),
            ("true", true),
            ("no", false),
            ("off", false),
            ("0", false),
            ("FALSE", false),
            ("False", false),
        ] {
            let fm = frontmatter_of(&format!(
                "---\nname: x\ndisable-model-invocation: {text}\n---\nb\n"
            ));
            assert_eq!(
                fm.disable_model_invocation,
                Some(LenientBool(expected)),
                "{text}"
            );
        }
    }

    #[test]
    fn lenient_bool_rejects_anything_else() {
        let err = parse_skill_document("---\nname: x\ndisable-model-invocation: maybe\n---\nb\n")
            .expect_err("refuses");
        assert!(matches!(err, FrontmatterError::Unparseable(_)));
    }

    #[test]
    fn string_or_list_accepts_both_spellings() {
        let words = frontmatter_of("---\nname: x\nallowed-tools: Read Grep, Bash\n---\nb\n");
        let list = frontmatter_of("---\nname: x\nallowed-tools: [Read, Grep, Bash]\n---\nb\n");
        assert_eq!(words.allowed_tools, list.allowed_tools);
        assert_eq!(
            words.allowed_tools.as_ref().map(|t| t.0.as_str()),
            Some("Read Grep Bash")
        );
    }

    #[test]
    fn sanitize_strips_control_and_escapes_angles() {
        assert_eq!(
            sanitize_for_prompt("a\u{0}b<c>&d\n\ne"),
            "ab&lt;c&gt;&amp;d e"
        );
    }

    #[test]
    fn safe_name_follows_the_standard() {
        for good in ["pdf", "data-analysis", "a1-b2"] {
            assert!(is_safe_name(good), "{good}");
        }
        for bad in [
            "",
            "PDF",
            "-pdf",
            "pdf-",
            "pdf--x",
            "pdf_x",
            &"a".repeat(65),
        ] {
            assert!(!is_safe_name(bad), "{bad}");
        }
        assert!(is_safe_name(&"a".repeat(64)));
    }

    #[test]
    fn name_resolution_follows_the_five_cases() {
        let clean = resolve_invocation_name(Some("pdf"), Some("pdf"));
        assert_eq!((clean.name.as_str(), clean.warning), ("pdf", None));

        let mismatch = resolve_invocation_name(Some("pdf-tools"), Some("pdf"));
        assert_eq!(mismatch.name, "pdf-tools");
        assert!(matches!(
            mismatch.warning,
            Some(NameWarning::Mismatch { .. })
        ));

        let long = resolve_invocation_name(Some(&"a".repeat(65)), Some("dir"));
        assert_eq!(long.name.len(), 65);
        assert!(matches!(long.warning, Some(NameWarning::TooLong(65))));

        let odd = resolve_invocation_name(Some("PDF-Tools"), Some("PDF-Tools"));
        assert_eq!(odd.name, "PDF-Tools", "usable, so keyed as declared");
        assert!(matches!(odd.warning, Some(NameWarning::NonCanonical(_))));

        let unsafe_declared = resolve_invocation_name(Some("bad<name>"), Some("dir"));
        assert_eq!(unsafe_declared.name, "dir");
        assert!(matches!(
            unsafe_declared.warning,
            Some(NameWarning::Unsafe(_))
        ));

        let none = resolve_invocation_name(None, Some("dir"));
        assert_eq!((none.name.as_str(), none.warning), ("dir", None));

        let neither = resolve_invocation_name(None, None);
        assert_eq!(neither.name, "");
        assert!(matches!(neither.warning, Some(NameWarning::Unsafe(_))));
    }

    #[test]
    fn every_name_warning_reads_as_a_sentence() {
        assert!(
            NameWarning::Mismatch {
                declared: "a".into(),
                directory: "b".into()
            }
            .message()
            .contains("differs")
        );
        assert!(NameWarning::TooLong(70).message().contains("70"));
        assert!(
            NameWarning::NonCanonical("PDF".into())
                .message()
                .contains("standard's spelling")
        );
        assert!(
            NameWarning::Unsafe("x".into())
                .message()
                .contains("cannot be used")
        );
    }
}
