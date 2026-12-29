//! Agent Skills for dch: the open `SKILL.md` standard, parsed, ranked, and rendered.
//!
//! A skill is a directory holding a `SKILL.md` — YAML frontmatter and a
//! Markdown body — plus whatever it bundles. This module is dch's whole
//! reading of the standard: [`frontmatter`] parses one file leniently and
//! decides the name a skill is invoked by; [`index`] ranks the sources a
//! skill may come from and keeps the one that wins a name; [`render`] draws
//! the catalog the system prompt carries and the text an activation returns.
//! All three are pure — text and values in, text and values out. The
//! `discover` module is the one that opens files: it scans the roots a host names into an
//! index and lists what a skill bundles; the `tool` module serves the `Skill` tool over
//! that index — touching no path it was not given. A
//! skill is data to dch and never code: nothing here executes anything a
//! skill says.

pub mod discover;
pub mod frontmatter;
pub mod index;
pub mod render;
pub mod tool;

pub use discover::DescriptionFilter;
pub use discover::DiscoverOptions;
pub use discover::DiscoveryReport;
pub use discover::MAX_ENTRIES;
pub use discover::MAX_FILE_BYTES;
pub use discover::MAX_RESOURCE_ENTRIES;
pub use discover::NoFilter;
pub use discover::RESOURCE_LIST_DEPTH;
pub use discover::Severity;
pub use discover::SkillDiagnostic;
pub use discover::SkillRoot;
pub use discover::discover;
pub use discover::list_resources;
pub use discover::read_capped;
pub use frontmatter::Frontmatter;
pub use frontmatter::FrontmatterError;
pub use frontmatter::InvocationName;
pub use frontmatter::NameWarning;
pub use frontmatter::SkillDocument;
pub use frontmatter::is_safe_name;
pub use frontmatter::parse_skill_document;
pub use frontmatter::repair_scalar_lines;
pub use frontmatter::resolve_invocation_name;
pub use frontmatter::sanitize_for_prompt;
pub use frontmatter::split_closing_marker;
pub use index::RootLabel;
pub use index::SkillIndex;
pub use index::SkillMeta;
pub use index::SkillScope;
pub use index::SkillSource;
pub use render::ActivationContext;
pub use render::activation_text;
pub use render::catalog_fragment;
pub use render::resource_text;
pub use render::truncate_at_char_boundary;
pub use tool::BINARY_RESOURCE_EXTENSIONS;
pub use tool::SKILL_TOOL_NAME;
pub use tool::SkillInput;
pub use tool::SkillTool;
pub use tool::SkillToolOptions;
pub use tool::load_resource;
pub use tool::load_skill;
