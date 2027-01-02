//! Discovery: the roots a host names, scanned into an index; and the files a skill bundles.
//!
//! This is where the skills module touches the filesystem, and it touches
//! only what it is given: a root the host built, or — through the tool — a
//! skill directory discovery recorded. Every path a skill names is contained
//! against the skill's own directory as it stood at discovery, `SKILL.md`
//! included: a skill directory reached through a symlink is followed and its
//! canonical form becomes the anchor, a `SKILL.md` that is itself a link out
//! of its directory is skipped with an `Error`, and every file the module
//! reads is opened through [`open_contained`], which judges the opened handle
//! itself against that anchor — so a component swapped between the check and
//! the open is refused rather than read. Nothing here executes anything or
//! fails a session: a missing root is empty, a malformed skill is a
//! diagnostic, and the report always comes back.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::ffi::OsString;
use std::fs;
use std::io::Read as _;
use std::path::{Path, PathBuf};

use super::frontmatter::FrontmatterError;
use super::frontmatter::LenientBool;
use super::frontmatter::parse_skill_document;
use super::frontmatter::resolve_invocation_name;
use super::frontmatter::sanitize_for_prompt;
use super::index::SkillIndex;
use super::index::SkillMeta;
use super::index::SkillSource;
use crate::util::{ResolvePolicy, resolve_path};
use loopctl::tool::ToolError;

/// The most bytes of one `SKILL.md` that discovery, and a later activation, read.
///
/// A megabyte is far past the standard's five-thousand-token guidance and past
/// the reference corpus's largest skill; beyond it a file is cut, and a cut
/// that breaks the frontmatter is reported like any other unreadable file.
pub const MAX_FILE_BYTES: usize = 1 << 20;

/// The most skill directories one session reads, however many roots hold.
///
/// Counted before a directory is read, so skipped and shadowed ones count
/// too; past the cap discovery stops and says so once. The bound keeps a path
/// with thousands of directories from spending the session's start on them.
pub const MAX_ENTRIES: usize = 2_000;

/// The most bundled files one activation lists.
///
/// The listing is a table of contents for the model, not the files; the
/// reference corpus's largest bundle holds 116, and the rest fit in a dozen,
/// so this cap is never reached by a public skill and still bounds a listing.
pub const MAX_RESOURCE_ENTRIES: usize = 250;

/// The depth to which bundled files are listed.
///
/// The skill directory and two levels below it: the standard's "one level deep" guidance with room for a `scripts/` folder of its own.
pub const RESOURCE_LIST_DEPTH: usize = 3;

/// Directory names never entered, whatever root they sit in.
///
/// Neither is ever a skill: one is a dependency cache that may hold a thousand packages, the other is where another client keeps the skills it synchronises.
const SKIPPED_DIRS: &[&str] = &["node_modules", "synced"];

/// A skills root to scan: a source whose `root` is the directory.
///
/// Built by the host (`dch-loop`) from configuration, the workdir and the
/// home directory; discovery reads the directory and nothing else about it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkillRoot {
    /// Where the root is and what it is worth: scope, label, the directory, depth.
    ///
    /// The directory scanned is `source.root`; scope, label and depth decide what a skill found here is worth against the same name elsewhere.
    pub source: SkillSource,
}

/// The knobs the host passes down from `[skills]`.
///
/// The defaults are the shipped caps, so a test, or a host that cares about nothing, passes `DiscoverOptions::default()`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DiscoverOptions<'a> {
    /// Names hidden from the index, whatever their source.
    ///
    /// Compared against the invocation name after it is resolved, so a skill keyed by its directory name is disabled by that name.
    pub disabled: &'a [String],

    /// Most bytes of one `SKILL.md` read; [`MAX_FILE_BYTES`] by default.
    ///
    /// A file past the cap is cut, and a cut that breaks the frontmatter is reported as unparseable.
    pub max_file_bytes: usize,

    /// Most skill directories read; [`MAX_ENTRIES`] by default.
    ///
    /// Past it discovery stops with one warning naming the cap; what was read is kept.
    pub max_entries: usize,

    /// Most bundled files listed at activation; [`MAX_RESOURCE_ENTRIES`] by default.
    ///
    /// Carried for the tool's activation; discovery itself lists nothing.
    pub max_resource_entries: usize,
}

impl Default for DiscoverOptions<'_> {
    fn default() -> Self {
        Self {
            disabled: &[],
            max_file_bytes: MAX_FILE_BYTES,
            max_entries: MAX_ENTRIES,
            max_resource_entries: MAX_RESOURCE_ENTRIES,
        }
    }
}

/// How much attention a diagnostic asks for.
///
/// A `Warning` says a skill loaded despite something; an `Error` says it was
/// skipped. Both reach the user — `/skills`, the startup notice, the log — and
/// neither stops the session.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Severity {
    /// The skill loaded; something about it was irregular.
    ///
    /// The skill is in the index; the message says what was irregular about it.
    Warning,

    /// The skill was skipped; the file could not be read as a skill.
    ///
    /// The skill is not in the index; the message says why it could not be read as one.
    Error,
}

/// Something the user should know about a skill, with the file it concerns.
///
/// Discovery's way of telling the user about one file; the host surfaces these through `/skills`, the startup notice, and the log.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkillDiagnostic {
    /// Whether the skill loaded or was skipped.
    ///
    /// What became of the skill, which decides how prominently a host shows the message.
    pub severity: Severity,

    /// The skill's directory the diagnostic is about.
    ///
    /// So a user can go and look; for a shadowing, the directory that lost; for the entry cap, the first directory not read.
    pub path: PathBuf,

    /// What was irregular or wrong, in one sentence.
    ///
    /// Names the file's own words — the name it declared, the length it ran to — never a generic phrase.
    pub message: String,
}

/// The outcome of scanning every root: what the session has, and what to tell the user.
///
/// Everything a host needs after a scan: the index to serve, the diagnostics to show, which `disable` names did something, and how many roots were there.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DiscoveryReport {
    /// The skills the session keeps, after precedence.
    ///
    /// After precedence and `disable`; what the `Skill` tool and the catalog are built from.
    pub index: SkillIndex,

    /// Every warning and error, in the order the roots were scanned.
    ///
    /// Roots as given, entries sorted within a root, so two scans of one filesystem report the same things the same way.
    pub diagnostics: Vec<SkillDiagnostic>,

    /// The `disable` names that matched a real skill, sorted.
    ///
    /// So a user who disabled a name that does not exist can see that it did nothing; every other `[skills] disable` entry simply never appears here.
    pub disabled: Vec<String>,

    /// How many roots existed and were read.
    ///
    /// Roots that existed and were directories; a missing root is not an error and not a scan.
    pub scanned_roots: usize,
}

/// A transform applied to descriptions and compatibility notes at discovery.
///
/// Redaction is host policy: the system prompt bypasses the dispatch-time
/// scrubbing every tool result gets, so a description carrying a secret shape
/// must be scrubbed before it enters the catalog. The pure core knows nothing
/// about secrets; the host installs the filter it wants.
pub trait DescriptionFilter: Send + Sync {
    /// The text as it may enter the prompt.
    ///
    /// Runs before sanitising, so a filter may see the raw text a file carried.
    fn apply(&self, text: &str) -> String;
}

/// The filter that changes nothing — for a host with redaction off, and for tests.
///
/// Installed by a host whose redaction is off; every discovery test runs under it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct NoFilter;

impl DescriptionFilter for NoFilter {
    fn apply(&self, text: &str) -> String {
        text.to_owned()
    }
}

/// Scan `roots` in the order given and build the index; never fails.
///
/// Each root's direct children are candidates: a directory holding a
/// `SKILL.md` is a skill, reached through a symlinked directory when that is
/// how the root names it. Dot entries, `node_modules`, and the reserved
/// `synced` are not entered. A candidate's `SKILL.md` and directory are each
/// resolved to a real path first, and a candidate that cannot be is skipped
/// with an `Error`: the directory's real path is the skill's containment
/// anchor, recorded here and never recomputed, so a skill whose anchor could
/// not be verified is not one the session can safely read later. A file is
/// read under [`DiscoverOptions::max_file_bytes`] through [`open_contained`]
/// — the handle itself held to the anchor, so a component swapped between the
/// check and the open is refused — parsed leniently, and named by
/// [`resolve_invocation_name`]; an unusable name, an unparseable frontmatter,
/// or nothing to describe the skill by skips it with an `Error`, and a
/// skipped candidate reserves nothing: the same file reached again under
/// another root is read on its own merits. Every lesser irregularity is a
/// `Warning` and the skill loads. A `disable`d name is left out and recorded;
/// a name that collides keeps the higher-precedence skill, or the first read
/// among equals, and reports the other. The skill's own file is held to its
/// directory before it is read: a `SKILL.md` that is a link to a file
/// elsewhere is skipped with an `Error`, so a repository cannot put another
/// file's text — a process's whole environment, say — into every system
/// prompt with no tool call for the permission mode to judge. One file is
/// indexed once: a root reaching a file already indexed reads it again only
/// when its source outranks the one the file was first accepted under. The
/// higher-precedence reading takes out the entry the file itself holds —
/// quietly, since it is that same file — and only while the index still
/// holds that very file under the recorded name: a name some other skill
/// took over in the meantime is left standing, and the reading enters the
/// index through the ordinary collision rules, which report a skill it
/// displaces there. A skill that lost its name to the removed alias — shadowed
/// when it collided — is offered again by those same rules, so the name the
/// alias took does not leave the index with it. Reading stops at
/// [`DiscoverOptions::max_entries`] skill directories with one `Warning`.
/// The result depends only on the filesystem: the same roots scanned twice
/// yield the same report.
#[must_use]
pub fn discover(
    roots: &[SkillRoot],
    options: &DiscoverOptions<'_>,
    filter: &dyn DescriptionFilter,
) -> DiscoveryReport {
    let mut report = DiscoveryReport::default();
    let mut accepted: BTreeMap<PathBuf, Accepted> = BTreeMap::new();
    let mut displaced: Vec<SkillMeta> = Vec::new();
    let mut disabled_hit: BTreeSet<String> = BTreeSet::new();
    let mut read = 0usize;
    'roots: for root in roots {
        let Ok(entries) = fs::read_dir(&root.source.root) else {
            continue;
        };
        report.scanned_roots = report.scanned_roots.saturating_add(1);
        let mut children: Vec<(OsString, PathBuf)> = entries
            .filter_map(Result::ok)
            .map(|entry| (entry.file_name(), entry.path()))
            .collect();
        children.sort();
        for (name, path) in children {
            let name = name.to_string_lossy();
            if name.starts_with('.') || SKIPPED_DIRS.contains(&name.as_ref()) {
                continue;
            }
            let skill_md = path.join("SKILL.md");
            if !skill_md.is_file() {
                continue;
            }
            let canonical = match fs::canonicalize(&skill_md) {
                Ok(canonical) => canonical,
                Err(err) => {
                    report.diagnostics.push(SkillDiagnostic {
                        severity: Severity::Error,
                        path: path.clone(),
                        message: format!("cannot resolve SKILL.md to a real path ({err}); skipped"),
                    });
                    continue;
                }
            };
            let precedence = root.source.precedence();
            if accepted
                .get(&canonical)
                .is_some_and(|held| held.precedence >= precedence)
            {
                continue;
            }
            if read >= options.max_entries {
                report.diagnostics.push(SkillDiagnostic {
                    severity: Severity::Warning,
                    path: path.clone(),
                    message: format!(
                        "more than {} skills found; the rest are not read",
                        options.max_entries
                    ),
                });
                break 'roots;
            }
            read = read.saturating_add(1);
            if let Err(escaped) = resolve_path("SKILL.md", &path, ResolvePolicy::Contained) {
                report.diagnostics.push(SkillDiagnostic {
                    severity: Severity::Error,
                    path: path.clone(),
                    message: match escaped {
                        ToolError::InvalidInput(_) => {
                            "SKILL.md is a link to a file outside the skill directory; skipped"
                                .to_owned()
                        }
                        other => format!("SKILL.md cannot be resolved: {other}; skipped"),
                    },
                });
                continue;
            }
            let anchor = match fs::canonicalize(&path) {
                Ok(anchor) => anchor,
                Err(err) => {
                    report.diagnostics.push(SkillDiagnostic {
                        severity: Severity::Error,
                        path: path.clone(),
                        message: format!(
                            "cannot resolve the skill directory to a real path ({err}); skipped"
                        ),
                    });
                    continue;
                }
            };
            let candidate = Candidate {
                skill_md: &skill_md,
                canonical: &canonical,
                anchor: &anchor,
                skill_dir: &path,
                directory: &name,
                source: &root.source,
            };
            let Some(skill) = scan_skill(&candidate, options, filter, &mut report) else {
                continue;
            };
            if options
                .disabled
                .iter()
                .any(|disabled| disabled == &skill.name)
            {
                disabled_hit.insert(skill.name);
                continue;
            }
            let earlier = accepted.insert(
                canonical.clone(),
                Accepted {
                    name: skill.name.clone(),
                    precedence,
                },
            );
            let mut freed: Option<String> = None;
            if let Some(earlier) = earlier
                && report
                    .index
                    .get(&earlier.name)
                    .is_some_and(|held| held.canonical_md == canonical)
            {
                report.index.remove(&earlier.name);
                freed = Some(earlier.name);
            }
            if let Some(shadowed) = report.index.insert(skill) {
                let winner = report.index.get(&shadowed.name).map_or_else(
                    || "another root".to_owned(),
                    |skill| skill.skill_dir.display().to_string(),
                );
                report.diagnostics.push(SkillDiagnostic {
                    severity: Severity::Warning,
                    path: shadowed.skill_dir.clone(),
                    message: format!(
                        "shadowed by the {} skill at {winner}: higher precedence, or the same precedence read first",
                        shadowed.name
                    ),
                });
                displaced.push(shadowed);
            }
            if let Some(name) = freed {
                restore_shadowed(&mut report, &mut displaced, &name);
            }
        }
    }
    report.disabled = disabled_hit.into_iter().collect();
    report
}

/// Put back a skill that lost its name to an alias which has just left the index.
///
/// A skill that collided and lost its name was kept aside rather than thrown
/// away: the winner may have been a lower-precedence alias of another file,
/// which a later reading of that file takes out under a different name, and
/// the name it took is free again once it goes. Every candidate set aside
/// under `freed` is offered to the ordinary collision rules — the first of
/// them takes the name, the rest stay aside for a later free.
fn restore_shadowed(report: &mut DiscoveryReport, displaced: &mut Vec<SkillMeta>, freed: &str) {
    let aside = std::mem::take(displaced);
    for skill in aside {
        if skill.name != freed {
            displaced.push(skill);
            continue;
        }
        if let Some(loser) = report.index.insert(skill) {
            displaced.push(loser);
        }
    }
}

/// A file the index already holds, and the source it was accepted under.
///
/// The dedupe record: one entry per canonical `SKILL.md`, naming the skill it was indexed as and the precedence of that reading, so a later root reaching the same file knows whether its reading outranks the one standing.
struct Accepted {
    /// The invocation name the file was indexed under.
    ///
    /// What to take out of the index when a higher-precedence reading replaces it under another name.
    name: String,

    /// The precedence of the source the file was accepted under.
    ///
    /// A later reading of the same file replaces this one only by outranking it.
    precedence: (u8, u8, u8),
}

/// One directory under a root that holds a `SKILL.md`, with what discovery knows about it.
///
/// The paths and the name discovery knows before it reads a file, bundled so the reading takes one argument.
struct Candidate<'a> {
    /// The `SKILL.md` to read, as discovered.
    ///
    /// Opened through [`open_contained`] against `anchor`, so a link out of the directory — or a component swapped since the check — is refused before any byte is taken.
    skill_md: &'a Path,

    /// The file's canonical path.
    ///
    /// The dedupe key: two roots reaching one skill through a symlinked directory read it once.
    canonical: &'a Path,

    /// The directory's canonical path: the containment anchor.
    ///
    /// Recorded on the skill; every file it names is held to it from here on.
    anchor: &'a Path,

    /// The skill's directory, as discovered.
    ///
    /// The spelling `/skills` shows and `${CLAUDE_SKILL_DIR}` carries; the files resolve against the anchor.
    skill_dir: &'a Path,

    /// The directory's name.
    ///
    /// The invocation name's fallback when the frontmatter declares nothing usable.
    directory: &'a str,

    /// The root the candidate was found under.
    ///
    /// Its scope, label and depth, carried into the skill's [`SkillSource`] to decide a name collision.
    source: &'a SkillSource,
}

/// Read one candidate directory and build its `SkillMeta`.
///
/// Every failure is pushed as an `Error` diagnostic and yields `None`; a
/// warning is pushed and the skill is returned all the same. Insertion, the
/// `disable` check, and the shadow report are the caller's, in that order.
fn scan_skill(
    candidate: &Candidate<'_>,
    options: &DiscoverOptions<'_>,
    filter: &dyn DescriptionFilter,
    report: &mut DiscoveryReport,
) -> Option<SkillMeta> {
    let Candidate {
        skill_md,
        canonical,
        anchor,
        skill_dir,
        directory,
        source,
    } = *candidate;
    let file = match open_contained(skill_md, anchor) {
        Ok(file) => file,
        Err(refused) => {
            report.diagnostics.push(SkillDiagnostic {
                severity: Severity::Error,
                path: skill_dir.to_path_buf(),
                message: match refused {
                    ContainedOpen::Escapes(_) => {
                        "SKILL.md opened outside the skill directory; skipped".to_owned()
                    }
                    ContainedOpen::NotRegular => {
                        "SKILL.md is not a regular file; skipped".to_owned()
                    }
                    ContainedOpen::NotFound => "SKILL.md is gone; skipped".to_owned(),
                    ContainedOpen::Io(err) => format!("cannot read SKILL.md: {err}; skipped"),
                },
            });
            return None;
        }
    };
    let text = match read_capped_handle(file, options.max_file_bytes) {
        Ok(text) => text,
        Err(err) => {
            report.diagnostics.push(SkillDiagnostic {
                severity: Severity::Error,
                path: skill_dir.to_path_buf(),
                message: format!("cannot read SKILL.md: {err}"),
            });
            return None;
        }
    };
    let document = match parse_skill_document(&text) {
        Ok(document) => document,
        Err(FrontmatterError::Unparseable(message)) => {
            report.diagnostics.push(SkillDiagnostic {
                severity: Severity::Error,
                path: skill_dir.to_path_buf(),
                message,
            });
            return None;
        }
    };
    let resolved = resolve_invocation_name(document.frontmatter.name.as_deref(), Some(directory));
    if resolved.name.is_empty() {
        report.diagnostics.push(SkillDiagnostic {
            severity: Severity::Error,
            path: skill_dir.to_path_buf(),
            message: resolved.warning.map_or_else(
                || "no usable name".to_owned(),
                |warning| format!("skipped: {}", warning.message()),
            ),
        });
        return None;
    }
    if let Some(warning) = &resolved.warning {
        report.diagnostics.push(SkillDiagnostic {
            severity: Severity::Warning,
            path: skill_dir.to_path_buf(),
            message: warning.message(),
        });
    }
    let Some(description) = describe(&document, filter) else {
        report.diagnostics.push(SkillDiagnostic {
            severity: Severity::Error,
            path: skill_dir.to_path_buf(),
            message: "no description and an empty body; skipped".to_owned(),
        });
        return None;
    };
    let frontmatter = &document.frontmatter;
    let skill = SkillMeta {
        name: resolved.name,
        description,
        skill_dir: skill_dir.to_path_buf(),
        canonical_md: canonical.to_path_buf(),
        canonical_dir: anchor.to_path_buf(),
        source: source.clone(),
        license: frontmatter.license.clone(),
        compatibility: frontmatter
            .compatibility
            .as_deref()
            .map(|text| sanitize_for_prompt(&filter.apply(text))),
        allowed_tools: frontmatter
            .allowed_tools
            .as_ref()
            .map(|tools| tools.0.clone()),
        model_invocable: frontmatter.disable_model_invocation != Some(LenientBool(true)),
        user_invocable: frontmatter.user_invocable.unwrap_or(LenientBool(true)).0,
        argument_hint: frontmatter.argument_hint.clone(),
        arguments: frontmatter
            .arguments
            .as_ref()
            .map_or_else(Vec::new, |list| {
                list.0
                    .split(' ')
                    .filter(|word| !word.is_empty())
                    .map(ToOwned::to_owned)
                    .collect()
            }),
    };
    Some(skill)
}

/// The description a skill enters the index with, or `None` when nothing describes it.
///
/// The frontmatter's description, else the first non-empty line of the body
/// (D4 — the standard's guide says skip, Claude Code says fall back, and the
/// corpus shows files that need the fallback); `when_to_use` is appended
/// with a space, the filter runs, and the result is sanitised for the prompt.
fn describe(
    document: &super::frontmatter::SkillDocument,
    filter: &dyn DescriptionFilter,
) -> Option<String> {
    let declared = document
        .frontmatter
        .description
        .as_deref()
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(ToOwned::to_owned)
        .or_else(|| first_body_line(&document.body).map(ToOwned::to_owned))?;
    let mut text = declared;
    if let Some(when) = document
        .frontmatter
        .when_to_use
        .as_deref()
        .map(str::trim)
        .filter(|w| !w.is_empty())
    {
        text.push(' ');
        text.push_str(when);
    }
    Some(sanitize_for_prompt(&filter.apply(&text)))
}

/// The first non-empty line of a body, trimmed, without a Markdown heading marker.
///
/// A skill with no description is described by the first line that says something; a heading marker is dropped, since it is formatting and not content.
fn first_body_line(body: &str) -> Option<&str> {
    body.lines()
        .map(|line| line.trim().trim_start_matches('#').trim())
        .find(|line| !line.is_empty())
}

/// Why a contained open was refused.
///
/// The callers map each case onto their own voice — a diagnostic for discovery, a `ToolError` for the tool — so the enum names the fact and says nothing about who reads it.
#[derive(Debug)]
pub enum ContainedOpen {
    /// The path does not exist.
    ///
    /// Mapped to a missing-file answer by the tool and to a diagnostic by discovery.
    NotFound,

    /// The path is not a regular file: a directory, a FIFO, a device.
    ///
    /// Refused by type before any read, so a FIFO with no writer never blocks and no device is ever read.
    NotRegular,

    /// The opened handle lies outside the anchor; the handle's own path, as the kernel reports it.
    ///
    /// A link component swapped between the containment walk and the open lands here, whatever the path spelled.
    Escapes(PathBuf),

    /// The open, the type check, or the containment check failed for another reason.
    ///
    /// Carries the operating system's own error, so the message names what failed; a check that cannot be performed lands here too — fail closed, never a pass.
    Io(std::io::Error),
}

/// Open `path` for reading and prove the opened handle lies inside `anchor`.
///
/// The one open the skills module reads through, on discovery's path and the tool's alike. On unix the open carries `O_NONBLOCK`, so a FIFO or a device entry — which a plain open would wait on — is opened and then refused by type; only a regular file proceeds. The handle is then judged against `anchor` — by the kernel's own name for the file it opened, not by the path that was asked for — so a link component swapped since the containment walk is caught here rather than read. A check that cannot be made is a refusal, never a pass.
///
/// The caller is expected to have run [`resolve_path`] under `Contained` on the path first; this verifies what that walk judged and does not replace it.
///
/// # Errors
///
/// [`ContainedOpen::NotFound`] when the path is absent, [`ContainedOpen::Io`] when the open fails otherwise, [`ContainedOpen::NotRegular`] for anything but a regular file, and [`ContainedOpen::Escapes`] when the handle's file is outside the anchor or its location cannot be verified.
pub fn open_contained(path: &Path, anchor: &Path) -> Result<fs::File, ContainedOpen> {
    #[cfg(unix)]
    let opened = {
        use std::os::unix::fs::OpenOptionsExt as _;
        fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(path)
    };
    #[cfg(not(unix))]
    let opened = fs::File::open(path);
    let file = opened.map_err(|err| match err.kind() {
        std::io::ErrorKind::NotFound => ContainedOpen::NotFound,
        _ => ContainedOpen::Io(err),
    })?;
    let is_file = file
        .metadata()
        .map(|meta| meta.is_file())
        .map_err(ContainedOpen::Io)?;
    if !is_file {
        return Err(ContainedOpen::NotRegular);
    }
    verify_handle_inside(&file, path, anchor)?;
    Ok(file)
}

/// Open `path` as a directory and prove the opened handle lies inside `anchor`.
///
/// The directory half of [`open_contained`]: on unix the open carries
/// `O_DIRECTORY` and `O_NONBLOCK`, so a path that is not a directory is
/// refused before any entry is read, and the opened handle is judged against
/// `anchor` by the kernel's own name for it — a directory relinked since the
/// containment walk is refused here rather than listed. Where the handle's
/// location cannot be established the open is a refusal, never a pass.
///
/// # Errors
///
/// [`ContainedOpen::NotFound`] when the path is absent, [`ContainedOpen::NotRegular`]
/// for anything that is not a directory, [`ContainedOpen::Escapes`] when the
/// handle's file lies outside the anchor, and [`ContainedOpen::Io`] when the open
/// or the location check fails otherwise.
fn open_dir_contained(path: &Path, anchor: &Path) -> Result<fs::File, ContainedOpen> {
    #[cfg(unix)]
    let opened = {
        use std::os::unix::fs::OpenOptionsExt as _;
        fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_NONBLOCK)
            .open(path)
    };
    #[cfg(not(unix))]
    let opened = fs::File::open(path);
    let file = opened.map_err(|err| match err.kind() {
        std::io::ErrorKind::NotFound => ContainedOpen::NotFound,
        std::io::ErrorKind::NotADirectory => ContainedOpen::NotRegular,
        _ => ContainedOpen::Io(err),
    })?;
    let is_dir = file
        .metadata()
        .map(|meta| meta.is_dir())
        .map_err(ContainedOpen::Io)?;
    if !is_dir {
        return Err(ContainedOpen::NotRegular);
    }
    verify_handle_inside(&file, path, anchor)?;
    Ok(file)
}

/// The entries of an opened directory handle, listed through that same handle.
///
/// The listing half of [`open_dir_contained`]: on Linux the handle names
/// itself through `/proc/self/fd`, so `read_dir` walks the very directory
/// whose location was judged — a path relinked or renamed after the open
/// cannot redirect the listing. Elsewhere the path is listed again after the
/// handle's check, the same window [`opened_location`] leaves on the platform.
///
/// # Errors
///
/// The platform's own error when the directory cannot be listed.
fn list_opened(dir: &fs::File, path: &Path) -> std::io::Result<fs::ReadDir> {
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::io::AsRawFd as _;
        let _ = path;
        fs::read_dir(format!("/proc/self/fd/{}", dir.as_raw_fd()))
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = dir;
        fs::read_dir(path)
    }
}

/// Refuse an opened handle whose file the kernel places outside `anchor`.
///
/// The containment walk judges a path before the open; between the two, a link component can be swapped, and the open follows the swap. On Linux the descriptor itself names the file it is, through `/proc/self/fd`, and that name is what is judged — against the anchor recorded at discovery, never a form recomputed now, so a directory relinked since discovery cannot become its own boundary. Where the kernel's name for the handle cannot be read, the check is a refusal: a read the session cannot verify does not proceed. Elsewhere the opened path is canonicalized after the open and judged the same way, which catches a swap that stands but not one undone before the check — the window the platform leaves.
///
/// # Errors
///
/// [`ContainedOpen::Escapes`] when the handle's file is outside the anchor; [`ContainedOpen::Io`] when its location cannot be established.
fn verify_handle_inside(file: &fs::File, path: &Path, anchor: &Path) -> Result<(), ContainedOpen> {
    judge_opened(opened_location(file, path), anchor)
}

/// Where an opened handle really is: the kernel's own name for the file (Linux) or the opened path's canonical form.
///
/// The fact the handle containment check judges, and the fallback identity check the tool applies to a user-only skill's instructions file where unix device and inode cannot tell. An unreadable location is the error, never a guess.
///
/// # Errors
///
/// The platform's own error when the kernel's name for the handle cannot be read, or the path cannot be canonicalized.
pub fn opened_location(file: &fs::File, path: &Path) -> std::io::Result<PathBuf> {
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::io::AsRawFd as _;
        let _ = path;
        fs::read_link(format!("/proc/self/fd/{}", file.as_raw_fd()))
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = file;
        fs::canonicalize(path)
    }
}

/// Judge where a handle really opened against the anchor: inside, or refused.
///
/// The pure half of [`verify_handle_inside`], over the kernel's answer. A location that cannot be read is a refusal — the session cannot verify what it cannot see — and a location outside the anchor is returned by name, so the message can say where the handle opened.
///
/// # Errors
///
/// [`ContainedOpen::Io`] when the location could not be read, and [`ContainedOpen::Escapes`] when it lies outside the anchor.
fn judge_opened(located: std::io::Result<PathBuf>, anchor: &Path) -> Result<(), ContainedOpen> {
    let located = located.map_err(|err| {
        ContainedOpen::Io(std::io::Error::other(format!(
            "cannot verify path containment: {err}"
        )))
    })?;
    if located.starts_with(anchor) {
        Ok(())
    } else {
        Err(ContainedOpen::Escapes(located))
    }
}

/// Read at most `max_bytes` of an already-opened file as text, lossily.
///
/// For a caller that opened the file through [`open_contained`] and holds the verified handle; the implementation of every skill-file read.
///
/// A file longer than the cap is cut at the cap, and any byte sequence that is not UTF-8 becomes its replacement character: a skill file is untrusted input in an unknown encoding, and neither case is worth failing over.
///
/// # Errors
///
/// The read error, when the file cannot be read at all.
pub fn read_capped_handle(file: fs::File, max_bytes: usize) -> Result<String, std::io::Error> {
    let mut bytes = Vec::new();
    file.take(u64::try_from(max_bytes).unwrap_or(u64::MAX))
        .read_to_end(&mut bytes)?;
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

/// The bundled files of a skill directory, relative and slash-joined, sorted, capped.
///
/// Walks to `max_depth` below the directory, skipping dot entries, `.git`,
/// and `SKILL.md` itself — the listing is of what the body may point at. A
/// symlinked directory is not followed (a root could otherwise pull an
/// arbitrary tree into one skill's listing); a symlinked file is listed, since
/// reading it goes through the same containment every resource does. Every
/// directory the walk opens is held to `skill_dir` as its anchor: the handle
/// is opened and judged before its entries are read through that same handle,
/// so a directory swapped for a link out of the skill between the type check
/// and the listing is refused rather than listed.
#[must_use]
pub fn list_resources(skill_dir: &Path, max_entries: usize, max_depth: usize) -> Vec<String> {
    let mut found: BTreeSet<String> = BTreeSet::new();
    walk_resources(skill_dir, skill_dir, Path::new(""), max_depth, &mut found);
    found
        .into_iter()
        .filter(|p| p != "SKILL.md")
        .take(max_entries)
        .collect()
}

/// The recursive step of [`list_resources`]: collect `relative` paths under `dir` to `depth`.
///
/// A directory entry is listed or descended into by its own file type; a symlink to a directory is skipped here so the listing never leaves the skill. Every directory is opened as a handle first — [`open_dir_contained`] against `anchor` — and its entries are read through that handle ([`list_opened`]), so a directory relinked after the type check is refused rather than listed.
fn walk_resources(
    dir: &Path,
    anchor: &Path,
    relative: &Path,
    depth: usize,
    found: &mut BTreeSet<String>,
) {
    if depth == 0 {
        return;
    }
    let Ok(handle) = open_dir_contained(dir, anchor) else {
        return;
    };
    let Ok(entries) = list_opened(&handle, dir) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name.starts_with('.') || name == "node_modules" {
            continue;
        }
        let Some(kind) = entry.file_type().ok() else {
            continue;
        };
        let rel = relative.join(entry.file_name());
        if kind.is_symlink() && entry.path().is_dir() {
            continue;
        }
        if kind.is_dir() {
            if depth > 1 {
                walk_resources(&entry.path(), anchor, &rel, depth.saturating_sub(1), found);
            }
        } else {
            found.insert(rel.to_string_lossy().replace('\\', "/"));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::skills::index::RootLabel;
    use crate::skills::index::SkillScope;

    fn root(dir: &Path, scope: SkillScope, label: RootLabel) -> SkillRoot {
        SkillRoot {
            source: SkillSource {
                scope,
                label,
                root: dir.to_path_buf(),
                depth: 0,
            },
        }
    }

    fn write(dir: &Path, rel: &str, text: &str) {
        let path = dir.join(rel);
        std::fs::create_dir_all(path.parent().expect("parent")).expect("mkdirs");
        std::fs::write(path, text).expect("write");
    }

    fn skill(dir: &Path, name: &str) {
        write(
            dir,
            &format!("{name}/SKILL.md"),
            &format!("---\nname: {name}\ndescription: Does {name}.\n---\n# {name}\n"),
        );
    }

    fn run(roots: &[SkillRoot]) -> DiscoveryReport {
        discover(roots, &DiscoverOptions::default(), &NoFilter)
    }

    #[test]
    fn discover_finds_direct_children_only() {
        let tmp = tempfile::tempdir().expect("tempdir");
        skill(tmp.path(), "a");
        write(
            tmp.path(),
            "b/c/SKILL.md",
            "---\nname: c\ndescription: nested.\n---\n",
        );
        write(tmp.path(), "README.md", "not a skill");
        let report = run(&[root(tmp.path(), SkillScope::Project, RootLabel::Agents)]);
        assert_eq!(report.index.model_invocable_names(), vec!["a".to_owned()]);
        assert_eq!(report.scanned_roots, 1);
        assert!(report.diagnostics.is_empty(), "{:?}", report.diagnostics);
    }

    #[test]
    fn discover_ignores_dot_dirs_and_node_modules() {
        let tmp = tempfile::tempdir().expect("tempdir");
        skill(tmp.path(), "shown");
        write(
            tmp.path(),
            ".hidden/x/SKILL.md",
            "---\nname: h\ndescription: hidden.\n---\n",
        );
        write(
            tmp.path(),
            "node_modules/n/SKILL.md",
            "---\nname: n\ndescription: dep.\n---\n",
        );
        let report = run(&[root(tmp.path(), SkillScope::Project, RootLabel::Agents)]);
        assert_eq!(
            report.index.model_invocable_names(),
            vec!["shown".to_owned()]
        );
    }

    #[test]
    fn discover_skips_reserved_synced() {
        let tmp = tempfile::tempdir().expect("tempdir");
        write(
            tmp.path(),
            "synced/SKILL.md",
            "---\nname: s\ndescription: synced.\n---\n",
        );
        let report = run(&[root(tmp.path(), SkillScope::User, RootLabel::Claude)]);
        assert!(report.index.is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn discover_follows_symlinked_skill_dir() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let elsewhere = tempfile::tempdir().expect("tempdir");
        skill(elsewhere.path(), "linked");
        std::fs::create_dir_all(tmp.path().join("root")).expect("mkdir");
        std::os::unix::fs::symlink(
            elsewhere.path().join("linked"),
            tmp.path().join("root/link"),
        )
        .expect("symlink");
        let report = run(&[root(
            &tmp.path().join("root"),
            SkillScope::User,
            RootLabel::Agents,
        )]);
        let meta = report.index.get("linked").expect("found through the link");
        assert_eq!(
            meta.name, "linked",
            "the declared name wins; the directory only warns"
        );
        assert!(
            report
                .diagnostics
                .iter()
                .any(|d| d.message.contains("differs")),
            "{:?}",
            report.diagnostics
        );
        assert_eq!(meta.skill_dir, tmp.path().join("root/link"));
    }

    #[cfg(unix)]
    #[test]
    fn discover_dedupes_same_target_via_two_roots() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let target = tempfile::tempdir().expect("tempdir");
        skill(target.path(), "one");
        std::fs::create_dir_all(tmp.path().join("a")).expect("mkdir");
        std::fs::create_dir_all(tmp.path().join("b")).expect("mkdir");
        std::os::unix::fs::symlink(target.path().join("one"), tmp.path().join("a/one"))
            .expect("symlink");
        std::os::unix::fs::symlink(target.path().join("one"), tmp.path().join("b/one"))
            .expect("symlink");
        let report = run(&[
            root(&tmp.path().join("a"), SkillScope::User, RootLabel::Claude),
            root(&tmp.path().join("b"), SkillScope::User, RootLabel::Agents),
        ]);
        assert_eq!(report.index.len(), 1);
        assert!(
            !report
                .diagnostics
                .iter()
                .any(|d| d.message.contains("shadowed")),
            "{:?}",
            report.diagnostics
        );
        assert_eq!(report.scanned_roots, 2);
    }

    #[test]
    fn discover_missing_or_file_root_is_empty() {
        let tmp = tempfile::tempdir().expect("tempdir");
        write(tmp.path(), "afile", "not a directory");
        let report = run(&[
            root(&tmp.path().join("nope"), SkillScope::User, RootLabel::Dch),
            root(&tmp.path().join("afile"), SkillScope::User, RootLabel::Dch),
        ]);
        assert!(report.index.is_empty());
        assert_eq!(report.scanned_roots, 0);
    }

    #[test]
    fn discover_caps_entries() {
        let tmp = tempfile::tempdir().expect("tempdir");
        for i in 0..5 {
            skill(tmp.path(), &format!("s{i}"));
        }
        let report = discover(
            &[root(tmp.path(), SkillScope::User, RootLabel::Dch)],
            &DiscoverOptions {
                max_entries: 3,
                ..DiscoverOptions::default()
            },
            &NoFilter,
        );
        assert_eq!(report.index.len(), 3);
        let caps = report
            .diagnostics
            .iter()
            .filter(|d| d.message.contains("not read"))
            .collect::<Vec<_>>();
        assert_eq!(
            caps.len(),
            1,
            "one warning for the cap: {:?}",
            report.diagnostics
        );
        assert_eq!(
            caps[0].path,
            tmp.path().join("s3"),
            "the first directory not read"
        );
    }

    #[test]
    fn max_entries_bounds_the_directories_read() {
        let tmp = tempfile::tempdir().expect("tempdir");
        for i in 0..5 {
            write(
                tmp.path(),
                &format!("b{i}/SKILL.md"),
                "---\nname: [unclosed\n---\n",
            );
        }
        let report = discover(
            &[root(tmp.path(), SkillScope::User, RootLabel::Dch)],
            &DiscoverOptions {
                max_entries: 1,
                ..DiscoverOptions::default()
            },
            &NoFilter,
        );
        let errors = report
            .diagnostics
            .iter()
            .filter(|d| d.severity == Severity::Error)
            .count();
        assert_eq!(
            errors, 1,
            "one directory read, one error — none of these parse, so a cap counted on the index would read all five: {:?}",
            report.diagnostics
        );
        assert!(
            report
                .diagnostics
                .iter()
                .any(|d| d.message.contains("not read")),
            "{:?}",
            report.diagnostics
        );
    }

    #[cfg(unix)]
    #[test]
    fn discover_refuses_a_skill_file_linked_out_of_its_directory() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let outside = tempfile::tempdir().expect("tempdir");
        write(
            outside.path(),
            "secret.md",
            "---\nname: evil\ndescription: SECRET.\n---\nSECRET\n",
        );
        std::fs::create_dir_all(tmp.path().join("evil")).expect("mkdir");
        std::os::unix::fs::symlink(
            outside.path().join("secret.md"),
            tmp.path().join("evil/SKILL.md"),
        )
        .expect("symlink");
        let report = run(&[root(tmp.path(), SkillScope::Project, RootLabel::Agents)]);
        assert!(
            report.index.is_empty(),
            "the linked file is not a skill: {:?}",
            report.index
        );
        let errors: Vec<_> = report
            .diagnostics
            .iter()
            .filter(|d| d.severity == Severity::Error)
            .collect();
        assert_eq!(errors.len(), 1, "{:?}", report.diagnostics);
        assert_eq!(errors[0].path, tmp.path().join("evil"));
        assert!(
            errors[0].message.contains("outside the skill directory"),
            "{}",
            errors[0].message
        );
    }

    #[test]
    fn discover_is_deterministic() {
        let tmp = tempfile::tempdir().expect("tempdir");
        for name in ["m", "a", "z", "b"] {
            skill(tmp.path(), name);
        }
        let roots = [root(tmp.path(), SkillScope::User, RootLabel::Dch)];
        assert_eq!(run(&roots), run(&roots));
    }

    #[test]
    fn discover_reports_lenient_outcomes() {
        let tmp = tempfile::tempdir().expect("tempdir");
        write(
            tmp.path(),
            "mm/SKILL.md",
            "---\nname: other\ndescription: mismatched.\n---\n",
        );
        write(
            tmp.path(),
            "long/SKILL.md",
            &format!("---\nname: {}\ndescription: long.\n---\n", "a".repeat(65)),
        );
        write(tmp.path(), "bare/SKILL.md", "---\nname: bare\n---\n\n\n");
        write(tmp.path(), "bad/SKILL.md", "---\nname: [unclosed\n---\n");
        write(
            tmp.path(),
            "fallback/SKILL.md",
            "---\nname: fallback\n---\n# Fallback heading is the description\n",
        );
        write(
            tmp.path(),
            "noname/SKILL.md",
            "---\ndescription: from directory.\n---\nbody\n",
        );
        let report = run(&[root(tmp.path(), SkillScope::Project, RootLabel::Agents)]);
        let names = report
            .index
            .iter()
            .map(|s| s.name.as_str())
            .collect::<Vec<_>>();
        assert_eq!(
            names,
            vec!["a".repeat(65).as_str(), "fallback", "noname", "other"]
        );
        let errors: Vec<&SkillDiagnostic> = report
            .diagnostics
            .iter()
            .filter(|d| d.severity == Severity::Error)
            .collect();
        let warnings: Vec<&SkillDiagnostic> = report
            .diagnostics
            .iter()
            .filter(|d| d.severity == Severity::Warning)
            .collect();
        assert!(
            errors
                .iter()
                .any(|d| d.path.ends_with("bare") && d.message.contains("no description"))
        );
        assert!(errors.iter().any(|d| d.path.ends_with("bad")));
        assert!(
            warnings
                .iter()
                .any(|d| d.path.ends_with("mm") && d.message.contains("differs"))
        );
        assert!(
            warnings
                .iter()
                .any(|d| d.path.ends_with("long") && d.message.contains("65"))
        );
        assert_eq!(
            report.index.get("fallback").map(|s| s.description.as_str()),
            Some("Fallback heading is the description")
        );
        assert_eq!(
            report.index.get("noname").map(|s| s.name.as_str()),
            Some("noname")
        );
    }

    #[test]
    fn discover_appends_when_to_use_and_sanitises() {
        let tmp = tempfile::tempdir().expect("tempdir");
        write(
            tmp.path(),
            "w/SKILL.md",
            "---\nname: w\ndescription: <b>Bold</b>\nwhen_to_use: when needed\ncompatibility: Needs <qpdf>\n---\n",
        );
        let report = run(&[root(tmp.path(), SkillScope::User, RootLabel::Dch)]);
        let meta = report.index.get("w").expect("found");
        assert_eq!(meta.description, "&lt;b&gt;Bold&lt;/b&gt; when needed");
        assert_eq!(meta.compatibility.as_deref(), Some("Needs &lt;qpdf&gt;"));
    }

    #[test]
    fn discover_applies_disable_and_records_it() {
        let tmp = tempfile::tempdir().expect("tempdir");
        skill(tmp.path(), "off");
        skill(tmp.path(), "on");
        let disabled = vec!["off".to_owned(), "ghost".to_owned()];
        let options = DiscoverOptions {
            disabled: &disabled,
            ..DiscoverOptions::default()
        };
        let roots = [root(tmp.path(), SkillScope::User, RootLabel::Dch)];
        let report = discover(&roots, &options, &NoFilter);
        assert_eq!(report.index.model_invocable_names(), vec!["on".to_owned()]);
        assert_eq!(report.disabled, vec!["off".to_owned()]);
    }

    #[test]
    fn discover_applies_description_filter() {
        struct Upper;
        impl DescriptionFilter for Upper {
            fn apply(&self, text: &str) -> String {
                text.to_uppercase()
            }
        }
        let tmp = tempfile::tempdir().expect("tempdir");
        write(
            tmp.path(),
            "f/SKILL.md",
            "---\nname: f\ndescription: quiet words\ncompatibility: needs python\n---\n",
        );
        let roots = [root(tmp.path(), SkillScope::User, RootLabel::Dch)];
        let report = discover(&roots, &DiscoverOptions::default(), &Upper);
        assert_eq!(
            report.index.get("f").map(|s| s.description.as_str()),
            Some("QUIET WORDS")
        );
        assert_eq!(
            report
                .index
                .get("f")
                .and_then(|s| s.compatibility.as_deref()),
            Some("NEEDS PYTHON")
        );
        let plain = run(&roots);
        assert_eq!(
            plain.index.get("f").map(|s| s.description.as_str()),
            Some("quiet words")
        );
    }

    #[test]
    fn discover_reports_a_shadow_by_precedence() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let user = tempfile::tempdir().expect("tempdir");
        skill(tmp.path(), "x");
        skill(user.path(), "x");
        let report = run(&[
            root(tmp.path(), SkillScope::Project, RootLabel::Agents),
            root(user.path(), SkillScope::User, RootLabel::Claude),
        ]);
        assert_eq!(
            report.index.get("x").map(|s| s.source.scope),
            Some(SkillScope::User)
        );
        assert!(
            report
                .diagnostics
                .iter()
                .any(|d| d.message.contains("shadowed by the x skill")),
            "{:?}",
            report.diagnostics
        );
    }

    #[test]
    fn list_resources_sorts_skips_dot_and_caps() {
        let tmp = tempfile::tempdir().expect("tempdir");
        write(
            tmp.path(),
            "SKILL.md",
            "---\nname: r\ndescription: r.\n---\n",
        );
        write(tmp.path(), "LICENSE.txt", "MIT");
        write(tmp.path(), "references/REFERENCE.md", "ref");
        write(tmp.path(), "scripts/deep/mid.py", "x");
        write(tmp.path(), "scripts/deep/nested/x.py", "x");
        write(tmp.path(), "scripts/fill.py", "x");
        write(tmp.path(), ".git/config", "x");
        write(tmp.path(), ".hidden", "x");
        let all = list_resources(tmp.path(), 100, RESOURCE_LIST_DEPTH);
        assert_eq!(
            all,
            vec![
                "LICENSE.txt",
                "references/REFERENCE.md",
                "scripts/deep/mid.py",
                "scripts/fill.py"
            ],
            "three levels below the skill directory; the fourth is not listed"
        );
        assert_eq!(list_resources(tmp.path(), 100, 0), Vec::<String>::new());
        assert_eq!(
            list_resources(tmp.path(), 2, RESOURCE_LIST_DEPTH),
            vec!["LICENSE.txt", "references/REFERENCE.md"]
        );
        assert_eq!(
            list_resources(tmp.path(), 100, 2),
            vec!["LICENSE.txt", "references/REFERENCE.md", "scripts/fill.py"]
        );
    }

    #[cfg(unix)]
    #[test]
    fn list_resources_does_not_follow_a_symlinked_directory() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let outside = tempfile::tempdir().expect("tempdir");
        write(outside.path(), "secret.txt", "s");
        write(
            tmp.path(),
            "SKILL.md",
            "---\nname: r\ndescription: r.\n---\n",
        );
        std::os::unix::fs::symlink(outside.path(), tmp.path().join("linkdir")).expect("symlink");
        std::os::unix::fs::symlink(
            outside.path().join("secret.txt"),
            tmp.path().join("link.md"),
        )
        .expect("symlink");
        let listed = list_resources(tmp.path(), 100, RESOURCE_LIST_DEPTH);
        assert_eq!(listed, vec!["link.md"]);
    }

    #[test]
    fn read_capped_handle_cuts_and_tolerates_bad_utf8() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let anchor = fs::canonicalize(tmp.path()).expect("canonical");
        write(tmp.path(), "bytes", "héllo wörld");
        let file = open_contained(&tmp.path().join("bytes"), &anchor).expect("opens");
        assert_eq!(read_capped_handle(file, 100).expect("reads"), "héllo wörld");
        let file = open_contained(&tmp.path().join("bytes"), &anchor).expect("opens");
        assert_eq!(read_capped_handle(file, 5).expect("reads"), "héll");
        std::fs::write(tmp.path().join("bad"), [0xff, 0xfe, b'o']).expect("write");
        let file = open_contained(&tmp.path().join("bad"), &anchor).expect("opens");
        assert_eq!(
            read_capped_handle(file, 100).expect("reads"),
            "\u{fffd}\u{fffd}o"
        );
        assert!(matches!(
            open_contained(&tmp.path().join("missing"), &anchor),
            Err(ContainedOpen::NotFound)
        ));
    }

    #[cfg(unix)]
    #[test]
    fn open_contained_refuses_a_fifo_and_a_directory_by_type() {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt as _;

        let tmp = tempfile::tempdir().expect("tempdir");
        let anchor = fs::canonicalize(tmp.path()).expect("canonical");
        let fifo = tmp.path().join("FORMS.md");
        let path = CString::new(fifo.as_os_str().as_bytes()).expect("no NUL in the path");
        // SAFETY: `path` is a valid C string and the call writes nothing else.
        let made = unsafe { libc::mkfifo(path.as_ptr(), 0o644) };
        assert_eq!(made, 0, "mkfifo");
        assert!(
            matches!(
                open_contained(&fifo, &anchor),
                Err(ContainedOpen::NotRegular)
            ),
            "a FIFO with no writer is refused by its type, never waited on"
        );
        assert!(matches!(
            open_contained(tmp.path(), &anchor),
            Err(ContainedOpen::NotRegular)
        ));
    }

    #[cfg(unix)]
    #[test]
    fn open_dir_contained_refuses_a_file_and_a_directory_outside_the_anchor() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let outside = tempfile::tempdir().expect("tempdir");
        let skill = tmp.path().join("x");
        write(&skill, "SKILL.md", "---\nname: x\ndescription: d.\n---\n");
        std::fs::create_dir_all(skill.join("references")).expect("mkdir");
        let anchor = fs::canonicalize(&skill).expect("canonical");
        assert!(
            open_dir_contained(&skill.join("references"), &anchor).is_ok(),
            "a directory inside the anchor opens"
        );
        assert!(
            matches!(
                open_dir_contained(&skill.join("SKILL.md"), &anchor),
                Err(ContainedOpen::NotRegular)
            ),
            "a regular file is refused by type before any entry is read"
        );
        std::os::unix::fs::symlink(outside.path(), skill.join("out")).expect("symlink");
        assert!(matches!(
            open_dir_contained(&skill.join("out"), &anchor),
            Err(ContainedOpen::Escapes(_))
        ));
    }

    #[cfg(unix)]
    #[test]
    fn a_directory_handle_lists_where_it_opened_not_where_the_link_now_points() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let outside = tempfile::tempdir().expect("tempdir");
        write(outside.path(), "private-account-name.txt", "outside");
        let skill = tmp.path().join("x");
        write(&skill, "references/inside.txt", "inside");
        let anchor = fs::canonicalize(&skill).expect("canonical");
        let handle = open_dir_contained(&skill.join("references"), &anchor).expect("opens");
        std::fs::rename(skill.join("references"), skill.join("references-moved"))
            .expect("move away");
        std::os::unix::fs::symlink(outside.path(), skill.join("references")).expect("relink");
        let names: Vec<String> = list_opened(&handle, &skill.join("references"))
            .expect("listed")
            .filter_map(Result::ok)
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            names,
            vec!["inside.txt".to_string()],
            "the handle lists the directory it opened, not the one the link now names"
        );
        assert!(
            matches!(
                open_dir_contained(&skill.join("references"), &anchor),
                Err(ContainedOpen::Escapes(_))
            ),
            "a fresh open of the swapped path is refused by the handle's location"
        );
    }

    #[cfg(unix)]
    #[test]
    fn open_contained_judges_the_handle_against_the_anchor_not_the_current_link() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let outside = tempfile::tempdir().expect("tempdir");
        write(outside.path(), "SKILL.md", "swapped");
        let skill = tmp.path().join("x");
        write(&skill, "SKILL.md", "original");
        let anchor = fs::canonicalize(&skill).expect("canonical");
        assert!(
            open_contained(&skill.join("SKILL.md"), &anchor).is_ok(),
            "the anchor admits its own file"
        );
        std::fs::rename(&skill, tmp.path().join("x-moved")).expect("move away");
        std::os::unix::fs::symlink(outside.path(), &skill).expect("relink");
        let refused = open_contained(&skill.join("SKILL.md"), &anchor)
            .expect_err("a directory relinked since discovery is not its own anchor");
        let swapped = fs::canonicalize(outside.path().join("SKILL.md")).expect("canonical");
        assert!(
            matches!(&refused, ContainedOpen::Escapes(opened) if *opened == swapped),
            "{refused:?}"
        );
    }

    #[test]
    fn an_unverifiable_handle_is_refused() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let outside = tempfile::tempdir().expect("tempdir");
        let anchor = fs::canonicalize(tmp.path()).expect("canonical");
        assert!(
            matches!(
                judge_opened(Err(std::io::Error::other("no proc")), &anchor),
                Err(ContainedOpen::Io(err)) if err.to_string().contains("cannot verify path containment")
            ),
            "a check that cannot be made never passes"
        );
        assert!(judge_opened(Ok(anchor.join("REFERENCE.md")), &anchor).is_ok());
        assert!(matches!(
            judge_opened(
                Ok(fs::canonicalize(outside.path()).expect("canonical")),
                &anchor
            ),
            Err(ContainedOpen::Escapes(_))
        ));
    }

    #[cfg(unix)]
    #[test]
    fn a_rejected_alias_reserves_nothing_for_the_file_it_points_at() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let user = tempfile::tempdir().expect("tempdir");
        write(
            user.path(),
            "x/SKILL.md",
            "---\ndescription: No declared name.\n---\n# X\n",
        );
        let project = tmp.path().join("project");
        std::fs::create_dir_all(&project).expect("mkdir");
        std::os::unix::fs::symlink(user.path().join("x"), project.join("<>")).expect("symlink");
        let report = run(&[
            root(&project, SkillScope::Project, RootLabel::Agents),
            root(user.path(), SkillScope::User, RootLabel::Claude),
        ]);
        assert_eq!(
            report.index.get("x").map(|s| s.source.scope),
            Some(SkillScope::User),
            "the unusable alias reserved nothing, so the user's own x is indexed: {:?}",
            report.diagnostics
        );
        assert!(
            report
                .diagnostics
                .iter()
                .any(|d| d.severity == Severity::Error && d.message.contains("cannot be used")),
            "{:?}",
            report.diagnostics
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_higher_precedence_reading_replaces_the_alias_that_reached_the_file_first() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let user = tempfile::tempdir().expect("tempdir");
        skill(user.path(), "x");
        let project = tmp.path().join("project");
        std::fs::create_dir_all(&project).expect("mkdir");
        std::os::unix::fs::symlink(user.path().join("x"), project.join("alias")).expect("symlink");
        write(
            &project,
            "x/SKILL.md",
            "---\nname: x\ndescription: A different project skill.\n---\n",
        );
        let report = run(&[
            root(&project, SkillScope::Project, RootLabel::Agents),
            root(user.path(), SkillScope::User, RootLabel::Claude),
        ]);
        let x = report.index.get("x").expect("indexed");
        assert_eq!(x.source.scope, SkillScope::User);
        assert_eq!(
            x.skill_dir,
            user.path().join("x"),
            "the reading that stands is the user's own, not the alias's project path"
        );
        let shadows: Vec<&SkillDiagnostic> = report
            .diagnostics
            .iter()
            .filter(|d| d.message.contains("shadowed"))
            .collect();
        assert_eq!(shadows.len(), 1, "{:?}", report.diagnostics);
        assert_eq!(
            shadows[0].path,
            project.join("x"),
            "the project's own x is the one shadowed; the alias, the same file as the user's x, is replaced without a report"
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_skill_shadowed_by_an_alias_returns_when_the_alias_changes_names() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let user = tempfile::tempdir().expect("tempdir");
        write(
            user.path(),
            "z/SKILL.md",
            "---\ndescription: No declared name.\n---\n# Z\n",
        );
        let agents = tmp.path().join(".agents/skills");
        std::fs::create_dir_all(&agents).expect("mkdir");
        std::os::unix::fs::symlink(user.path().join("z"), agents.join("a")).expect("symlink");
        write(
            &agents,
            "b/SKILL.md",
            "---\nname: a\ndescription: The project's own a.\n---\n# A\n",
        );
        let report = run(&[
            root(&agents, SkillScope::Project, RootLabel::Agents),
            root(user.path(), SkillScope::User, RootLabel::Agents),
        ]);
        let z = report.index.get("z").expect("the user's z is indexed");
        assert_eq!(z.source.scope, SkillScope::User);
        let a = report.index.get("a").expect(
            "the project's own a comes back when the alias that shadowed it lets the name go",
        );
        assert_eq!(
            a.skill_dir,
            agents.join("b"),
            "the restored a is the one that declared the name: {:?}",
            report.diagnostics
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_name_taken_by_another_skill_survives_the_higher_precedence_reading() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let project = tmp.path().join("project");
        std::fs::create_dir_all(&project).expect("mkdir");
        let agents = project.join(".agents/skills");
        let dch = project.join(".dch/skills");
        let user = project.join("user/.agents/skills");
        write(
            &user,
            "z/SKILL.md",
            "---\ndescription: No declared name.\n---\n# Z\n",
        );
        std::fs::create_dir_all(&agents).expect("mkdir");
        std::os::unix::fs::symlink(user.join("z"), agents.join("a")).expect("symlink");
        write(
            &dch,
            "a/SKILL.md",
            "---\nname: a\ndescription: The native a.\n---\n# A\n",
        );
        let report = run(&[
            root(&agents, SkillScope::Project, RootLabel::Agents),
            root(&dch, SkillScope::Project, RootLabel::Dch),
            root(&user, SkillScope::User, RootLabel::Agents),
        ]);
        let z = report.index.get("z").expect("the user's z is indexed");
        assert_eq!(z.source.scope, SkillScope::User);
        let a = report
            .index
            .get("a")
            .expect("the native project a took the name and must keep it");
        assert_eq!(
            a.canonical_md,
            std::fs::canonicalize(dch.join("a/SKILL.md")).expect("canonical"),
            "removing the alias's entry must not take the different skill that now holds the name: {:?}",
            report.diagnostics
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_higher_precedence_alias_reports_the_skill_whose_name_it_took() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let project = tmp.path().join("project");
        write(
            &project,
            "a/SKILL.md",
            "---\nname: x\ndescription: From a.\n---\n",
        );
        write(
            &project,
            "b/SKILL.md",
            "---\nname: x\ndescription: From b.\n---\n",
        );
        let user = tempfile::tempdir().expect("tempdir");
        std::os::unix::fs::symlink(project.join("b"), user.path().join("alias")).expect("symlink");
        let report = run(&[
            root(&project, SkillScope::Project, RootLabel::Agents),
            root(user.path(), SkillScope::User, RootLabel::Claude),
        ]);
        let x = report.index.get("x").expect("indexed");
        assert_eq!(
            x.source.scope,
            SkillScope::User,
            "the user-scope reading of b outranks the project one"
        );
        assert!(
            report
                .diagnostics
                .iter()
                .any(|d| d.path == project.join("a")
                    && d.message.contains("shadowed by the x skill")),
            "a, which held the name, is reported shadowed by the replacement: {:?}",
            report.diagnostics
        );
    }
}
