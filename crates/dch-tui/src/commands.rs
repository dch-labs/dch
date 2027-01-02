//! The composer's in-session command language, parsed locally.
//!
//! A submitted line whose first character is `/` is a command rather than a
//! prompt: it is parsed here and dispatched by the app without ever reaching
//! the model. This module is the whole parse and completion surface — pure,
//! with no knowledge of the loop, the queue, or the terminal — so the command
//! vocabulary has one definition that `parse`, the `/help` palette, `Tab`
//! completion, and the per-command help all read from a single registration
//! table and cannot drift apart.
//!
//! # The shape of the palette
//!
//! Every command is one row of `REGISTRY`: a name, optional aliases, a
//! category for grouping, how many arguments it takes, and the strings that
//! spell it out in `/help`. Adding a command means adding one row — nothing
//! else learns the vocabulary, which is what keeps the palette, completion,
//! and parsing in lockstep.

/// The category a command belongs to, the heading `/help` groups under.
///
/// A closed set chosen so the palette reads in a deliberate order — help,
/// then the acts that move the conversation's container (sessions, the
/// model), then appearance and configuration, then the context levers —
/// rather than the alphabetical accident of a name sort. The [`str`]
/// spelling is what `/help` prints and what the public
/// [`CommandSpec::category`] carries, so no caller needs this enum.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Category {
    /// Starting, clearing, and resuming sessions.
    ///
    /// The commands that move the conversation's container: opening a
    /// fresh session and adopting a saved one both land here.
    Sessions,

    /// The model the loop runs: listing it and switching it.
    ///
    /// Everything about which configured model answers — the listing
    /// that surveys them and the switch that moves the loop onto one.
    Models,

    /// The app's look: themes and their previews.
    ///
    /// The palette commands — stepping through themes live and setting
    /// one by name — read here in the listing.
    Appearance,

    /// The conversation's configuration values.
    ///
    /// The `/config` survey and the `/set` and `/unset` session
    /// overrides over the values the file gives.
    Config,

    /// The context the model is shown: manual compaction.
    ///
    /// The lever over how much of the conversation rides the next
    /// request — a compaction pass the user triggers rather than the
    /// threshold.
    Context,

    /// Discovering the palette itself.
    ///
    /// `/help` and its kin — the commands that explain the rest of the
    /// vocabulary — close the listing.
    Help,
}

impl Category {
    /// The heading this category prints under in `/help`.
    ///
    /// The listing's own spelling, friendlier than the variant's
    /// identifier; the only place the string exists.
    const fn label(self) -> &'static str {
        match self {
            Category::Sessions => "Sessions",
            Category::Models => "Models",
            Category::Appearance => "Appearance",
            Category::Config => "Configuration",
            Category::Context => "Context",
            Category::Help => "Help",
        }
    }

    /// The palette's display order: a smaller sort key groups earlier.
    ///
    /// The deliberate reading order — help first, then the acts that
    /// move the conversation, appearance and configuration after —
    /// which the sort in [`specs`] consumes.
    const fn sort_key(self) -> u8 {
        match self {
            Category::Help => 0,
            Category::Sessions => 1,
            Category::Models => 2,
            Category::Appearance => 3,
            Category::Config => 4,
            Category::Context => 5,
        }
    }
}

/// The argument a command accepts.
///
/// Commands otherwise share a shape — a bare name at the head of the line —
/// and differ only in what may follow it, so the whole variety is one choice
/// rather than per-command parsing code that could each drift out of step.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ArgShape {
    /// Takes no argument. A trailing word is a mistake the command has no
    /// reading for, so it is reported rather than run.
    None,

    /// Takes exactly one argument (or, for `/set`, a key and a value). A
    /// missing remainder is a command missing its point.
    One,

    /// Takes a zero-or-one argument. A command like `/theme` or `/help` does
    /// something useful bare *and* with a value: bare opens an interactive
    /// flow or a listing, the argument acts on a named target.
    Optional,
}

/// One command's registration: everything the palette and the parser share.
///
/// A row of this table is the single place a command exists: the same
/// name, argument shape, and wording serve `Tab`, `/help`, and the
/// parser, so the offered vocabulary and the accepted one cannot drift.
struct Spec {
    /// The name typed after the `/`, without the slash.
    ///
    /// Matched case-sensitively as typed: registered names are lowercase, and
    /// a differently-cased word reads as an unknown command rather than a
    /// relaxed match, so `/Help` reports itself instead of silently running.
    name: &'static str,

    /// Alternative names that reach the same command (e.g. `new` for `clear`).
    ///
    /// Recognised by [`parse`] and printed in `/help`, but `Tab` completes to
    /// the primary name — the palette shows canonical spellings.
    aliases: &'static [&'static str],

    /// The group this command lists under in `/help`.
    ///
    /// Chooses the heading and the listing's placement; the registry's
    /// physical order is irrelevant to where a command appears.
    category: Category,

    /// The argument this command takes.
    ///
    /// Drives the arity check in [`parse`] and the placeholder the
    /// palette's argument column shows.
    arg: ArgShape,

    /// The command spelled with its argument shape, the left column of the
    /// palette: `/model <name>`, `/resume [id]`, `/help [command]`.
    usage: &'static str,

    /// The one line saying what the command does, as the palette prints it.
    ///
    /// The `/help` row and the completion popup's description read this
    /// same string, so the two surfaces teach one wording.
    summary: &'static str,

    /// The longer explanation `/help <command>` shows — a sentence or two of
    /// behavior and any guard the command applies, not just the gist.
    detail: &'static str,
}

/// The registered commands, the palette's order within each category.
///
/// Registration order is what a bare `/` offers and the cycle `Tab`
/// walks; the listing re-sorts by category, but completion keeps this
/// table's own sequence.
const REGISTRY: &[Spec] = &[
    Spec {
        name: "help",
        aliases: &["commands", "?"],
        category: Category::Help,
        arg: ArgShape::Optional,
        usage: "/help [command]",
        summary: "List the commands, or explain one in depth.",
        detail: "Lists every command grouped by category. With a command name \
                 (`/help model`) shows that command's detail and aliases.",
    },
    Spec {
        name: "skills",
        aliases: &[],
        category: Category::Help,
        arg: ArgShape::Optional,
        usage: "/skills [<name>]",
        summary: "List the skills, or show one in detail.",
        detail: "Lists every skill the session discovered — project, user, and \
                 listed roots — one line each with its scope and description; \
                 with a name, shows that skill's location, compatibility, \
                 allowed-tools and invocation flags — the name is everything \
                 after the command, spaces included. Discovery's warnings are \
                 listed under the table. `/skill <name>` runs one.",
    },
    Spec {
        name: "skill",
        aliases: &[],
        category: Category::Help,
        arg: ArgShape::One,
        usage: "/skill <name> [arguments…]",
        summary: "Run a skill: its instructions load before your task.",
        detail: "Renders the named skill the way the Skill tool does — the body \
                 with its placeholders substituted from the arguments, and its \
                 bundled files listed — and runs it as your next turn, so the \
                 turn starts with the procedure in context. A name with spaces \
                 is quoted: `/skill \"my skill\" args`. Refused for an unknown \
                 name, a skill the model alone may invoke, and while a run is \
                 in flight.",
    },
    Spec {
        name: "clear",
        aliases: &["new"],
        category: Category::Sessions,
        arg: ArgShape::None,
        usage: "/clear",
        summary: "End this session and start a fresh, empty one.",
        detail: "Empties the transcript and the waiting queue, rewinds the \
                 loop, and opens a new session id to save under. The ended \
                 conversation stays on disk. Refused while a run is in flight.",
    },
    Spec {
        name: "resume",
        aliases: &[],
        category: Category::Sessions,
        arg: ArgShape::Optional,
        usage: "/resume [<id>]",
        summary: "Resume a saved session by id, taking over its file.",
        detail: "Loads the saved conversation back into the loop and the \
                 transcript; later saves write that session's own file. The \
                 id is the one `dch --resume` takes — the exit line prints \
                 it. Refused while a run is in flight.",
    },
    Spec {
        name: "models",
        aliases: &[],
        category: Category::Models,
        arg: ArgShape::None,
        usage: "/models",
        summary: "List the configured models and mark the live one.",
        detail: "Shows each `[[models]]` entry from configuration, marking the \
                 one the loop is on now. Names it offers can be passed to \
                 `/model`.",
    },
    Spec {
        name: "model",
        aliases: &[],
        category: Category::Models,
        arg: ArgShape::One,
        usage: "/model <name>",
        summary: "Switch the running conversation to a configured model.",
        detail: "Renames the model on the live loop between turns, keeping the \
                 conversation. An entry on another endpoint or protocol rebuilds \
                 the runner there and carries the conversation across; the \
                 switch lands when the loop accepts it and rides this session, \
                 so a resume keeps it — your default is `/setg model <name>`. \
                 Refused while a run is in flight, and for the whole run \
                 under a launch `--model`, which it cannot outrank.",
    },
    Spec {
        name: "theme",
        aliases: &[],
        category: Category::Appearance,
        arg: ArgShape::Optional,
        usage: "/theme [name]",
        summary: "Preview themes, or set the palette by name.",
        detail: "Bare steps to the next theme, live, each time you run it; \
                 the one showing when you stop is the one this session \
                 keeps. `/theme <name>` applies one palette directly, \
                 matched case-insensitively — for this session, like every \
                 value command; a palette meant to be your default is set \
                 with `/setg theme <key>`.",
    },
    Spec {
        name: "config",
        aliases: &["settings"],
        category: Category::Config,
        arg: ArgShape::None,
        usage: "/config",
        summary: "Show the configuration values in effect.",
        detail: "Prints the running configuration's editable values — model, \
                 verbosity, thresholds, endpoints and the like — with each \
                 key's origin marked: `s` set for this session, `f` from a \
                 launch flag, `*` differing from your default, whose value \
                 shows beside the row. Read a value before it is changed with \
                 `/set`, `/unset`, `/setg`, or `/unsetg`.",
    },
    Spec {
        name: "set",
        aliases: &[],
        category: Category::Config,
        arg: ArgShape::One,
        usage: "/set <key> <value>",
        summary: "Override a configuration value for this session.",
        detail: "Lays `key = value` on this session's own config layer: the \
                 value applies to the running session — display values on the \
                 spot, the permission mode through its shared cell, loop keys \
                 through a live rebuild, and terminal setup stored for the \
                 next launch — and rides the session file, so a resume keeps \
                 it. The operator's own keys — `api_key`, `base_url`, \
                 `copy_command`, `redact_secrets`, the logging and telemetry \
                 setup — are not session settings: `/set` names `/setg` for \
                 them, your defaults file being where every session reads \
                 them. `/set` does not touch that file; make a value the \
                 default with `/setg <key> <value>`. `/set model \
                 X` switches the live model (it is `/model X` in disguise), \
                 and `/config` lists every value with its origin marked.",
    },
    Spec {
        name: "setg",
        aliases: &[],
        category: Category::Config,
        arg: ArgShape::One,
        usage: "/setg <key> <value>",
        summary: "Make a configuration value your default, in your file.",
        detail: "Edits the defaults file (`~/.dch/config.toml`, a `config.local.toml` \
                 when one stands, or the `--config` file) one key in place — the \
                 comments around it survive — under a companion lock file, and \
                 validates the result before \
                 anything is written, so a value the next start would refuse \
                 never lands. A session that never overrode the key picks the \
                 new default up when the loop can run it; one that did keeps its \
                 own value. \
                 A launch flag that states the key still outranks both this run. \
                 `/unsetg <key>` drops it again.",
    },
    Spec {
        name: "mode",
        aliases: &[],
        category: Category::Config,
        arg: ArgShape::Optional,
        usage: "/mode [auto|read_only|interactive]",
        summary: "Show or set the permission mode.",
        detail: "Bare names the mode in effect and the spellings it takes. \
                 A value is `/set permission_mode` in short — validated and \
                 applied the same way — and it moves the running loop on the \
                 spot: even mid-run, the very next tool call runs under it. \
                 The mode is this session's own layer: it rides the session \
                 file, so a resume keeps it, and your defaults file never \
                 hears of it.",
    },
    Spec {
        name: "permissions",
        aliases: &[],
        category: Category::Config,
        arg: ArgShape::Optional,
        usage: "/permissions [forget <n> | forget all | repair]",
        summary: "Show the permission rules in force, forget one or all, or repair damage.",
        detail: "Bare lists the rules the gate evaluates — the config's \
                 [permissions] rules, then the session's remembered \
                 allow-always answers, numbered. `forget <n>` takes \
                 remembered rule n out of the memory and out of the \
                 session's permissions file in the same motion, so that \
                 work asks again the next time; `forget all` is the same \
                 motion over every remembered rule at once. `repair` \
                 clears a standing damage verdict — when the session's \
                 permissions file was unreadable, the session runs failed \
                 closed until this names the recovery. A configured rule \
                 is the config file's own text; it changes there, not \
                 here.",
    },
    Spec {
        name: "preset",
        aliases: &[],
        category: Category::Config,
        arg: ArgShape::Optional,
        usage: "/preset [name]",
        summary: "Select a [permissions.presets.<name>] bundle for this session.",
        detail: "Bare lists the configured presets and marks the live one. \
                 A name selects that bundle: its rules join the config layer \
                 ahead of remembered approvals, so every covered call resolves \
                 without prompting. The selection is session state, like \
                 /mode: it rides the session file, so a resume keeps it, and \
                 your defaults file never hears of it. Start under one with \
                 `--permissions-preset`, whose selection governs fresh \
                 sessions.",
    },
    Spec {
        name: "unset",
        aliases: &["reset"],
        category: Category::Config,
        arg: ArgShape::One,
        usage: "/unset <key>",
        summary: "Drop a session override, back to its default.",
        detail: "Takes one of this session's `/set` overrides away: the value \
                 returns to your default (or a launch flag's), applied to the \
                 running session exactly as the `/set` was — on the spot, \
                 through the shared cell, through a live rebuild, or stored \
                 for the next launch. Nothing is written to the config file. \
                 `/config` marks which values this session overrides.",
    },
    Spec {
        name: "unsetg",
        aliases: &[],
        category: Category::Config,
        arg: ArgShape::One,
        usage: "/unsetg <key>",
        summary: "Drop a default from your file, back to the value that stands without it.",
        detail: "Removes one key from the defaults file the session loaded, in \
                 place and atomically — a key the file never carried changes \
                 nothing and says so. Whatever the remaining layers name takes \
                 over at once for a session that never overrode the key — your \
                 file's next spelling, a launch flag's, or the built-in default; \
                 a session that did keeps its own. `/setg <key> <value>` puts one back. \
                 A launch-only setting — `mouse_capture`, the logging and \
                 terminal setup — is read when dch starts, so dropping it \
                 changes the next launch, not the open terminal.",
    },
    Spec {
        name: "compact",
        aliases: &[],
        category: Category::Context,
        arg: ArgShape::None,
        usage: "/compact",
        summary: "Compact the conversation context now.",
        detail: "Compaction runs automatically as the context nears the window; \
                 this runs one pass on demand, between turns — the next turn \
                 continues from the folded context, and the notice carries the \
                 token figures the pass measured.",
    },
    Spec {
        name: "exit",
        aliases: &["quit", "q"],
        category: Category::Sessions,
        arg: ArgShape::None,
        usage: "/exit",
        summary: "Quit the session and leave the terminal.",
        detail: "Ends the session and restores the terminal. Cancels a run in flight if one is going, then exits. Typing the command is itself the confirmation, so it does not ask you to press twice.",
    },
    Spec {
        name: "stop",
        aliases: &["cancel", "abort"],
        category: Category::Sessions,
        arg: ArgShape::None,
        usage: "/stop",
        summary: "Stop the run in flight, keep the session.",
        detail: "Cancels the current run — the answer being generated stops and the queue waits — but leaves the session and its history standing, unlike /exit. A no-op notice when nothing is running.",
    },
    Spec {
        name: "sessions",
        aliases: &[],
        category: Category::Sessions,
        arg: ArgShape::None,
        usage: "/sessions",
        summary: "List saved sessions and pick one to resume.",
        detail: "Lists the saved sessions — id, model, last activity, and \
                 prompt count, newest first — as a picker: the arrows walk \
                 the rows, Enter resumes the highlighted session, Esc \
                 closes. Refused while a run is in flight, like every \
                 conversation-moving command; `/resume <id>` takes an id \
                 directly.",
    },
    Spec {
        name: "themes",
        aliases: &[],
        category: Category::Appearance,
        arg: ArgShape::None,
        usage: "/themes",
        summary: "List every theme, marking the live one.",
        detail: "Lists all compiled-in palettes by name, the running one marked. Step through them live with a bare /theme, or set one directly with /theme <name>.",
    },
    Spec {
        name: "verbosity",
        aliases: &[],
        category: Category::Config,
        arg: ArgShape::Optional,
        usage: "/verbosity [quiet|normal|verbose]",
        summary: "Set or report the display verbosity.",
        detail: "With a level, sets how much detail the conversation shows (quiet, normal, verbose), applied to the display at once: each tool row's shape, and whether thinking sections render at all — quiet hides them. Without one, reports the current level. The level is this session's own — `/set verbosity` in short — and never touches your defaults file.",
    },
    Spec {
        name: "cost",
        aliases: &["tokens", "usage"],
        category: Category::Context,
        arg: ArgShape::None,
        usage: "/cost",
        summary: "Show the context fill and token totals.",
        detail: "Reports how full the model's context window is and the tokens this session has sent and received, so you can see where the run stands before it grows further.",
    },
    Spec {
        name: "copy",
        aliases: &["copy-answer"],
        category: Category::Context,
        arg: ArgShape::None,
        usage: "/copy",
        summary: "Copy the last answer to the clipboard.",
        detail: "Places the most recent assistant answer on the system clipboard, verbatim. Says so when there is nothing to copy yet, and never reaches the model.",
    },
    Spec {
        name: "version",
        aliases: &["v"],
        category: Category::Help,
        arg: ArgShape::None,
        usage: "/version",
        summary: "Print the dch version.",
        detail: "Reports the version of the running build.",
    },
];

/// One parsed in-session command.
///
/// The command carries everything needed to carry it out and nothing about
/// how: it states the act and its argument, leaving the app to decide which
/// of its lanes runs it. Construction is only ever through [`parse`], so a
/// value here has already cleared the arity check its variant stands for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Command {
    /// List the palette, or explain `topic` in depth when named.
    ///
    /// The listing groups by category in the palette's own order; a
    /// named topic resolves primary names and aliases alike.
    Help {
        /// A command name to explain, or `None` for the full listing.
        ///
        /// Kept exactly as typed so an unmatched topic can be said
        /// back to the user verbatim.
        topic: Option<String>,
    },

    /// End the session and start a fresh one (`/clear`, `/new`).
    ///
    /// Refused while a run holds the agent; at rest it rotates the
    /// session identity and empties the transcript and queue. The
    /// session's permission-mode override ends with it — the fresh
    /// session runs the configured default, live and on the record.
    Clear,

    /// Resume the saved session `target` names, or ask for an id.
    ///
    /// `None` asks for an id rather than acting; a target that is not a
    /// session id is refused where the command runs.
    Resume {
        /// A session id, as `dch --resume` takes it.
        ///
        /// Unvalidated here beyond the shape — the refusal for a
        /// well-formed but unknown id is the driver's to say, where
        /// the sessions root is known.
        target: Option<String>,
    },

    /// List the configured models, marking the live one.
    ///
    /// Reads the `[[models]]` table from configuration; names it
    /// prints are the ones `/model` accepts.
    Models,

    /// Switch the running conversation to the model `name`.
    ///
    /// The switch is a rebuild on the named entry — every field the
    /// entry states belongs to the engine — with the conversation
    /// carried, whether the entry names this provider or another.
    /// With no `[[models]]` entries it is a plain rename. Refused
    /// while a run is in flight.
    Model {
        /// The model name to switch to, as the user typed it.
        ///
        /// Matched case-insensitively against the configured profiles;
        /// a name matching nothing is refused with the accepted names.
        name: String,
    },

    /// Preview themes (`None`) or set the palette to `Some(name)`.
    ///
    /// The bare form steps to the next palette for this session; a
    /// named form lands and persists the palette it names.
    Theme {
        /// The theme to apply, or `None` to open the preview cycle.
        ///
        /// An unknown name is refused with the current palette kept.
        name: Option<String>,
    },

    /// Show the permission mode (`None`) or set it to `Some(spelling)`.
    ///
    /// The short door over `/set permission_mode`: the same machinery
    /// validates, mirrors, and persists the value, so the two doors
    /// cannot disagree; an unknown spelling is refused with the mode
    /// kept.
    Mode {
        /// The mode to set, in a configuration spelling (`auto`,
        /// `read_only`, `interactive` — the retired `plan`/
        /// `accept_edits` spellings still load, migrated), or `None`
        /// for the query half — bare
        /// `/mode` names the mode in effect and the spellings it
        /// takes, and changes nothing.
        name: Option<String>,
    },

    /// Select a permission preset, or list the configured ones.
    ///
    /// Bare lists the configured presets and marks the live selection; a
    /// name selects that bundle, joining its rules into the config layer
    /// ahead of remembered approvals. The selection is session state —
    /// it rides the session file and never reaches the defaults file.
    Preset {
        /// The preset name to select, or `None` for the listing.
        ///
        /// `None` lists the configured presets and the live selection,
        /// changing nothing; a name that matches no configured preset
        /// is refused with the names available, and the selection
        /// stands as it was.
        name: Option<String>,
    },

    /// Show the permission rules in force, or forget one remembered rule.
    ///
    /// Bare lists the rules the gate evaluates — configured first, then
    /// the session's remembered approvals, numbered. `forget <n>` takes
    /// the remembered rule the listing numbers out of the memory and out
    /// of the session's permissions file in one motion.
    Permissions {
        /// A `forget <n>` request as typed, or `None` for the listing.
        ///
        /// Kept as text so a mistyped request can be answered with the
        /// spelling it wanted rather than a parse guess.
        forget: Option<String>,
    },

    /// Show the configuration values in effect.
    ///
    /// The survey of every settable key with its current value and
    /// session-override mark — the same vocabulary `/set` accepts.
    Config,

    /// Override config `key` with `value` for this session.
    ///
    /// The value lands on the session's own layer and applies per its
    /// class — display values this frame, the permission mode through
    /// the shared cell, construction keys through a rebuild — and rides
    /// the session file; the defaults file never hears of it.
    Set {
        /// The config key to override.
        ///
        /// One of the keys `/config` lists; anything else is refused
        /// with the accepted spellings.
        key: String,

        /// The new value, kept verbatim to the end of the line.
        ///
        /// Parsed exactly as the config file would parse it, so the
        /// command cannot accept a word the file would reject.
        value: String,
    },

    /// Drop the session override on `key`, back to its default.
    ///
    /// The key leaves the session's own layer: the value returns to what
    /// the defaults (or a launch flag) spell, applied to the running
    /// session exactly as the `/set` was. Nothing touches the config
    /// file.
    Unset {
        /// The config key to restore.
        ///
        /// Only a key with a standing override can be unset; anything
        /// else says so rather than rewriting a value.
        key: String,
    },

    /// Make config `key = value` your default, in the defaults file.
    ///
    /// The one writer of the defaults file: the key is edited in place —
    /// comments kept — the edited document is validated before anything
    /// is written, and the session re-resolves so a key it never
    /// overrode picks the new default up once the loop can run it. A
    /// rebuild the loop refuses leaves the session on its previous
    /// layers and says so; the file keeps the written value.
    SetGlobal {
        /// The config key to make a default.
        ///
        /// One of the keys `/config` lists; anything else is refused
        /// with the accepted spellings.
        key: String,

        /// The new default value, kept verbatim to the end of the line.
        ///
        /// Parsed exactly as the config file would parse it, and the
        /// whole edited file is validated before the write lands.
        value: String,
    },

    /// Drop the default on `key`, back to the built-in value.
    ///
    /// The key is removed from the defaults file in place; a key the
    /// file never carried changes nothing and says so. The session
    /// re-resolves, so a key it never overrode follows what the file
    /// selects without it — the built-in value, or for the model the
    /// entry the file now names — once the loop can run it.
    UnsetGlobal {
        /// The config key to drop from the defaults.
        ///
        /// Any settable key is accepted; one the file never carried
        /// answers with a notice rather than a write.
        key: String,
    },

    /// Run a compaction pass on the live context.
    ///
    /// The manual seam over the engine's own compaction ceremony; a
    /// machine caught mid-turn refuses, and an honest decline changes
    /// nothing.
    Compact,

    /// Quit the TUI and exit the session (`/exit`, `/quit`, `/q`).
    ///
    /// Sets the shutdown flag before cancelling, so prompts queued
    /// behind the exit are not claimed on their way out.
    Exit,

    /// Stop the run in flight without leaving the session (`/stop`).
    ///
    /// The same cancel Esc-Esc fires, as a named command; the session
    /// and its queue stand.
    Stop,

    /// List every compiled-in theme, marking the live one (`/themes`).
    ///
    /// The full registry in construction order — the survey `/theme
    /// <name>` draws its accepted spellings from.
    Themes,

    /// Show token and context usage (`/cost`, `/tokens`).
    ///
    /// The session's accounting — cumulative and per-turn figures
    /// against the context window in effect.
    Cost,

    /// Copy the last answer to the clipboard (`/copy`).
    ///
    /// The final assistant message of the standing conversation, whole;
    /// a session with no answer yet says so.
    Copy,

    /// List the saved sessions and pick one to resume (`/sessions`).
    ///
    /// Asks the driver for the session catalog — the sessions root
    /// lives on its side of the crate boundary — and opens a picker
    /// on the answer: newest first, arrows walking, Enter resuming
    /// through the same lane `/resume` takes. Refused while a run is
    /// in flight.
    Sessions,

    /// Print the dch version (`/version`).
    ///
    /// The running build's own version string, nothing more.
    Version,

    /// Set or report the display verbosity (`/verbosity [level]`).
    ///
    /// The mode the transcript renders tool bodies in; the bare form
    /// reports the level in effect.
    Verbosity {
        /// The level to set (`quiet`/`normal`/`verbose`), or `None` to report.
        ///
        /// An unrecognised word is refused with the accepted levels.
        level: Option<String>,
    },

    /// List the session's skills, or show one in detail (the `/skills` command).
    ///
    /// The display's half only: the listing is local — the rows came from the binary — and nothing rides the command lane.
    Skills {
        /// The skill to show in detail; `None` lists every skill.
        ///
        /// The whole argument as one name, its surrounding double quotes removed; an unknown name lists the names there are.
        name: Option<String>,
    },

    /// Run a skill now: its instructions load into the coming turn (`/skill`).
    ///
    /// The display resolves the name and the flag, then sends `SessionCommand::LoadSkill`; the driver renders the body and runs it as the next turn, in the position this invocation holds.
    Skill {
        /// The skill's invocation name, as `/skills` lists it.
        ///
        /// The first word of the argument, or the quoted name when the argument opens with a double quote; the rest is the arguments.
        name: String,

        /// The user's arguments after the name, when any were given.
        ///
        /// `None` when nothing followed the name; otherwise the remaining text, trimmed of its leading spaces.
        args: Option<String>,
    },
}

/// What a submitted line parsed as.
///
/// The four outcomes are exhaustive: a line either carries no leading `/` and
/// is an ordinary prompt, carries one and names a registered command, or
/// carries one and names nothing — and a fourth reading covers a name that
/// matched but whose argument shape did not. Only
/// [`Parsed::NotACommand`] reaches the model.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Parsed {
    /// No leading `/`: an ordinary prompt, to flow exactly as any text does.
    ///
    /// The one variant that reaches the model — everything else is
    /// handled in session.
    NotACommand,

    /// A registered command with its argument, ready to dispatch.
    ///
    /// Construction is only through [`parse`], so the arity check has
    /// already passed for the variant carried.
    Command(Command),

    /// A `/`-prefixed line that names no command.
    ///
    /// A name nothing registered carries; a shape mistake is
    /// [`Parsed::Misused`], which knows the command it mistyped.
    Unknown {
        /// The word the user typed after the `/`, for the notice.
        ///
        /// Said back verbatim in the unknown-command notice so the
        /// user sees exactly what was not recognised.
        name: String,
    },

    /// A registered command typed with the wrong argument shape.
    ///
    /// The name matched; the argument did not fit — missing where one
    /// is required, present where none is taken, or the surplus second
    /// word a single-word command refuses. Carries the registry's own
    /// usage line so the panel can point the user at the shape, not at
    /// the command list a registered command does not belong in.
    Misused {
        /// The command's primary name, for the notice.
        ///
        /// The registry's own spelling, whatever alias reached it, so
        /// the notice names the command that was mistyped — the word
        /// itself registered fine, and saying so is what separates this
        /// outcome from [`Parsed::Unknown`].
        name: String,

        /// The registry's usage line, for the notice.
        ///
        /// The same string the palette and `/help` print, carried
        /// through here so the notice shows the exact shape the command
        /// takes without the panel re-deriving it from the spec — one
        /// spelling of the shape, taught everywhere.
        usage: &'static str,
    },
}

/// One registered command spelled out for display.
///
/// The view the palette and per-command help read without reaching past this
/// module into the private `REGISTRY`. Its rows come from the same table
/// that governs parsing, so a listing can never advertise a command the parser
/// would reject or omit one it would run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandSpec {
    /// The primary name typed after the `/`, without the slash.
    ///
    /// The canonical spelling `Tab` completes to, whatever alias
    /// reached the command.
    pub name: &'static str,

    /// Alternative names, in registration order.
    ///
    /// Recognised by the parser and printed in `/help`; each is
    /// printed with its own leading slash.
    pub aliases: &'static [&'static str],

    /// The category heading this command lists under.
    ///
    /// The label as `/help` prints it, not the enum identifier — the
    /// display spelling and nothing else.
    pub category: &'static str,

    /// The command spelled with its argument shape, the left palette column.
    ///
    /// What the user types to invoke it, placeholder included — the
    /// registry's own `usage` string carried through.
    pub usage: &'static str,

    /// The argument spelled alone: empty when none, `<name>` when required,
    /// `[name]` when optional. A placeholder, never a concrete example.
    pub args: &'static str,

    /// The one line saying what the command does.
    ///
    /// The same string the completion popup prints beside the name,
    /// so the palette and the panel teach one wording.
    pub summary: &'static str,

    /// The longer `/help <command>` explanation.
    ///
    /// A sentence or two of behavior and any guard the command
    /// applies — the depth the one-line summary cannot carry.
    pub detail: &'static str,
}

/// Where completion candidates come from.
///
/// A command's argument is not a fixed vocabulary but what the user's
/// configuration and session make available — the models and themes listed,
/// the config keys settable. This bundles those read-only sources so
/// [`complete`] offers real values without reaching into configuration itself,
/// keeping this module free of any dependency on how they are produced.
#[derive(Debug, Clone, Copy, Default)]
pub struct CompletionSources<'a> {
    /// The `[[models]]` names from configuration, for `/model`'s argument.
    ///
    /// Read from the user's own configuration at completion time, so
    /// the offered values are the switchable ones and nothing else.
    pub models: &'a [String],

    /// The theme constructor names, for `/theme`'s argument.
    ///
    /// The compiled-in registry's own spellings — the same list
    /// `/themes` prints.
    pub themes: &'a [String],

    /// The settable configuration keys, for the value commands' argument.
    ///
    /// One list shared with `/config`'s survey and the popup's
    /// descriptions, so every surface offers one vocabulary.
    pub keys: &'a [String],

    /// The configured `[permissions.presets]` names, for `/preset`'s
    /// argument.
    ///
    /// The user's own configuration at completion time — the same names
    /// a bare `/preset` lists — so what Tab offers is what the command
    /// accepts, nothing else.
    pub presets: &'a [String],

    /// The user-invocable skill names, for `/skill`'s and `/skills`' argument.
    ///
    /// The session's own index, filtered the way `/skill` filters it — a
    /// skill the user may not invoke is not offered.
    pub skills: &'a [String],
}

/// Parse one submitted line into what it asks for.
///
/// Only a `/` at the line's very first character opens a command; a line
/// starting any other way — including one that merely contains a `/` or is
/// preceded by whitespace — is [`Parsed::NotACommand`] and flows to the model
/// unchanged. A name or alias is matched against `REGISTRY` and its argument
/// checked against that command's `ArgShape`; a name matching nothing comes
/// back [`Parsed::Unknown`] carrying the typed word, and one matching with an
/// argument shape that does not fit comes back [`Parsed::Misused`] carrying
/// the registry's usage line. Total: every input yields one of the four
/// readings.
#[must_use]
pub fn parse(line: &str) -> Parsed {
    let Some(body) = line.strip_prefix('/') else {
        return Parsed::NotACommand;
    };
    let (name, argument) = split_command(body);
    let Some(spec) = find(name) else {
        return Parsed::Unknown {
            name: name.to_string(),
        };
    };
    build_command(spec, argument)
}

/// The registered, visible commands spelled out, in palette order.
///
/// Sorted by category (in its deliberate display order) then by name within
/// it, so the listing groups sensibly rather than by registration accident.
#[must_use]
pub fn specs() -> Vec<CommandSpec> {
    let mut visible: Vec<&Spec> = REGISTRY.iter().collect();
    visible.sort_by(|left, right| {
        left.category
            .sort_key()
            .cmp(&right.category.sort_key())
            .then_with(|| left.name.cmp(right.name))
    });
    visible
        .iter()
        .map(|spec| CommandSpec {
            name: spec.name,
            aliases: spec.aliases,
            category: spec.category.label(),
            usage: spec.usage,
            args: arg_hint(spec.arg),
            summary: spec.summary,
            detail: spec.detail,
        })
        .collect()
}

/// The visible command names, in registration order — what a lone `/` offers.
///
/// The cycle order `Tab` walks and the popup's window slices; hidden
/// commands never appear here.
#[must_use]
pub fn names() -> Vec<&'static str> {
    REGISTRY.iter().map(|spec| spec.name).collect()
}

/// The detail and aliases for the command named `name`, for `/help <name>`.
///
/// Matches a primary name or any alias, so `/help new` explains `/clear`.
/// Returns a [`SpecView`] plus the spelling the user asked about, so the
/// explanation can name what they typed. Every field is a `'static` borrow of
/// the `REGISTRY`, so the view is handed out by value with no allocation.
#[must_use]
pub fn detail_for(name: &str) -> Option<(SpecView, &'static str)> {
    let (spec, matched) = find_pair(name)?;
    Some((
        SpecView {
            name: spec.name,
            aliases: spec.aliases,
            usage: spec.usage,
            summary: spec.summary,
            detail: spec.detail,
        },
        matched,
    ))
}

/// The one-line summary for the command named `name`.
///
/// The same words [`specs`] lists under each command in `/help`, lent to
/// surfaces that label as they list — the completion popup above the
/// composer reads it, so the row it offers says what the command does in
/// the register `/help` already prints. Matches a primary name or any
/// alias, like [`detail_for`].
#[must_use]
pub fn summary_for(name: &str) -> Option<&'static str> {
    find(name).map(|spec| spec.summary)
}

/// The visible configuration keys a value command can complete, in order.
///
/// Derived here rather than restated at the app so the keys `Tab`
/// offers after `/set` and `/unset`, and the `/config` listing shows,
/// are one list. (The actual setting and validation of each key lives
/// with the config it edits, in the app — this is only the vocabulary
/// completion offers.)
#[must_use]
pub fn config_keys() -> Vec<&'static str> {
    crate::config_fields::KEYS.to_vec()
}

/// Candidate values for a `Tab` press at the end of `line`, in cycle order.
///
/// Without a leading `/` there is nothing to complete and the vector is empty,
/// the signal to let `Tab` indent as it otherwise would. With the slash,
/// completion has two positions: while the user is on the first word it offers
/// the command names matching the typed fragment — a leading match first, a
/// containing match after; once a space is typed it offers, for the commands
/// that take a value, the configured names from `sources` matching the
/// argument the same ranked way. A value already typed complete is
/// dropped, so a repeated `Tab` offers the rest rather than repeating itself.
#[must_use]
pub fn complete(line: &str, sources: CompletionSources<'_>) -> Vec<String> {
    let Some(body) = line.strip_prefix('/') else {
        return Vec::new();
    };
    // A space anywhere means the caret is past the command word, even before
    // any argument is typed, so `/model ` completes values, not the command
    // name again. `split_command` cannot tell the two apart on its own.
    if body.contains(char::is_whitespace) {
        for word in ["set", "setg"] {
            if let Some(rest) = body.strip_prefix(word)
                && rest.starts_with(char::is_whitespace)
            {
                return set_argument_candidates(rest.trim_start(), sources);
            }
        }
        let (name, argument) = split_command(body);
        argument_candidates(name, argument, sources)
    } else {
        let mut ranked: Vec<(MatchRank, &str)> = REGISTRY
            .iter()
            .filter_map(|spec| match_rank(spec.name, body).map(|rank| (rank, spec.name)))
            .collect();
        ranked.sort_by_key(|&(rank, _)| rank);
        ranked
            .into_iter()
            .map(|(_, name)| name.to_string())
            .collect()
    }
}

/// Where a candidate stands against a typed fragment.
///
/// `Prefix` leads the list — the shape a completion usually means —
/// and `Contains` follows, so a fragment that no candidate starts
/// with still finds the words carrying it inside: `/theme li` reaches
/// `gruvbox_light` and its `*_light` kin. Both compare
/// case-insensitively; the candidate is always offered in its own
/// spelling.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum MatchRank {
    /// The candidate starts with the fragment.
    ///
    /// The shape a completion usually means; these lead the offered
    /// list ahead of any containing match.
    Prefix,

    /// The fragment sits somewhere inside the candidate.
    ///
    /// The fallback that still finds a word carrying the fragment in
    /// its middle — `/theme li` reaching `gruvbox_light`.
    Contains,
}

/// Rank one candidate against a fragment, or `None` when the
/// candidate carries it nowhere. An empty fragment matches every
/// candidate as a prefix, as it always has.
fn match_rank(candidate: &str, fragment: &str) -> Option<MatchRank> {
    if fragment.is_empty() {
        return Some(MatchRank::Prefix);
    }
    let candidate_lower = candidate.to_lowercase();
    let fragment_lower = fragment.to_lowercase();
    if candidate_lower.starts_with(&fragment_lower) {
        Some(MatchRank::Prefix)
    } else if candidate_lower.contains(&fragment_lower) {
        Some(MatchRank::Contains)
    } else {
        None
    }
}

/// The argument candidates for a value-taking command.
///
/// Routes by name: `/model` draws from [`CompletionSources::models`], `/theme`
/// from [`CompletionSources::themes`], `/set` and `/unset` from
/// [`CompletionSources::keys`], `/preset` from [`CompletionSources::presets`],
/// `/skills` from [`CompletionSources::skills`] with the raw name matched
/// against the typed fragment and the candidate offered in its plain spelling
/// when [`whole_name`] reads that back unchanged, else in the quoted spelling
/// [`quoted_name`] writes — a name carrying a quote or a backslash is quoted so
/// the whole argument still names it, a name with only spaces stays plain —
/// and `/skill` from the same names matched raw and offered in the spelling
/// [`skill_invocation`] reads back ([`ranked_skill_candidates`]). A value
/// already typed complete is dropped, so a repeated `Tab` offers the rest
/// rather than repeating itself. Case-insensitive, so a differently-cased
/// fragment still finds its candidates, while the value itself is offered in
/// its own spelling.
fn argument_candidates(name: &str, argument: &str, sources: CompletionSources<'_>) -> Vec<String> {
    const VERBOSITY_LEVELS: &[&str] = &["quiet", "normal", "verbose"];
    if name == "verbosity" {
        let exact = argument.to_lowercase();
        let mut ranked: Vec<(MatchRank, &str)> = VERBOSITY_LEVELS
            .iter()
            .filter(|level| level.to_lowercase() != exact)
            .filter_map(|level| match_rank(level, argument).map(|rank| (rank, *level)))
            .collect();
        ranked.sort_by_key(|&(rank, _)| rank);
        return ranked
            .into_iter()
            .map(|(_, level)| level.to_string())
            .collect();
    }
    if name == "mode" {
        let exact = argument.to_lowercase();
        let Some(pool) = crate::config_fields::value_candidates("permission_mode") else {
            return Vec::new();
        };
        let mut ranked: Vec<(MatchRank, &str)> = pool
            .iter()
            .filter(|mode| mode.to_lowercase() != exact)
            .filter_map(|mode| match_rank(mode, argument).map(|rank| (rank, *mode)))
            .collect();
        ranked.sort_by_key(|&(rank, _)| rank);
        return ranked
            .into_iter()
            .map(|(_, mode)| mode.to_string())
            .collect();
    }
    if name == "permissions" {
        let mut pool: Vec<&str> = vec!["forget", "repair"];
        if argument.split_whitespace().next() == Some("forget") {
            pool.push("forget all");
        }
        let mut ranked: Vec<(MatchRank, &str)> = pool
            .iter()
            .filter(|candidate| **candidate != argument)
            .filter_map(|candidate| match_rank(candidate, argument).map(|rank| (rank, *candidate)))
            .collect();
        ranked.sort_by_key(|&(rank, _)| rank);
        return ranked
            .into_iter()
            .map(|(_, candidate)| candidate.to_string())
            .collect();
    }
    if name == "skills" {
        let fragment = name_fragment(argument).unwrap_or_else(|| argument.to_owned());
        return ranked_from_pool(sources.skills, &fragment)
            .into_iter()
            .map(|candidate| {
                if whole_name(&candidate).as_deref() == Some(candidate.as_str()) {
                    candidate
                } else {
                    quoted_name(&candidate)
                }
            })
            .collect();
    }
    if name == "skill" {
        return ranked_skill_candidates(sources.skills, argument);
    }
    let pool: &[String] = match name {
        "model" => sources.models,
        "theme" => sources.themes,
        "preset" => sources.presets,
        "unset" | "unsetg" => sources.keys,
        _ => return Vec::new(),
    };
    ranked_from_pool(pool, argument)
}

/// `/set`'s candidates: the key while it is being typed, the key's
/// own accepted values once a second token begins.
///
/// Takes the tail after the command word with its spacing intact — a
/// value position is a space behind the key, and the trimmed argument
/// would erase exactly that signal for a just-typed space. With no
/// second token the fragment is still naming a key and the keys are
/// the candidates; once a value fragment begins, the key's own
/// vocabulary is — the fixed spellings
/// [`value_candidates`](crate::config_fields::value_candidates)
/// tables, or the live sources for the two keys whose values are
/// registries (`theme` the compiled-in palettes, `model` the
/// configured profiles). A key with no fixed vocabulary offers
/// nothing rather than guess.
fn set_argument_candidates(tail: &str, sources: CompletionSources<'_>) -> Vec<String> {
    let Some((key, value)) = tail.split_once(char::is_whitespace) else {
        return ranked_from_pool(sources.keys, tail);
    };
    let key = key.trim();
    let value = value.trim();
    if key == "theme" {
        return ranked_from_pool(sources.themes, value);
    }
    if key == "model" {
        return ranked_from_pool(sources.models, value);
    }
    match crate::config_fields::value_candidates(key) {
        Some(values) => {
            let pool: Vec<String> = values.iter().map(|value| (*value).to_string()).collect();
            ranked_from_pool(&pool, value)
        }
        None => Vec::new(),
    }
}

/// Rank a pool against a fragment, dropping an exact match.
///
/// The one shape every value position offers: prefix matches lead,
/// containing matches follow, and a fragment already typed complete is
/// dropped so a repeated `Tab` offers the rest rather than repeating
/// itself — dropped only when typed exactly as the value stands, so a
/// differently-cased fragment still finds its candidate and lands the
/// spelling the command selects by: `/preset rust` offers `Rust`.
/// Case-insensitive, so a differently-cased fragment still finds its
/// candidates, while the value is offered in its own spelling.
fn ranked_from_pool(pool: &[String], argument: &str) -> Vec<String> {
    let mut ranked: Vec<(MatchRank, &String)> = pool
        .iter()
        .filter(|candidate| candidate.as_str() != argument)
        .filter_map(|candidate| match_rank(candidate, argument).map(|rank| (rank, candidate)))
        .collect();
    ranked.sort_by_key(|&(rank, _)| rank);
    ranked
        .into_iter()
        .map(|(_, candidate)| candidate.clone())
        .collect()
}

/// The `/skill` candidates: every raw name matching the fragment, offered in the spelling `/skill` reads back.
///
/// The typed fragment matches the names the index holds, before
/// [`quoted_name`] escapes them — a name carrying a backslash or a space is
/// reached by what the user actually types: `a\b` finds `a\bc`, and `"my s`
/// finds `my skill` ([`name_fragment`] reads the quoted spelling's escapes
/// back first). The candidate is offered quoted where the name needs it,
/// since that is the spelling [`skill_invocation`] reads back, and a name
/// already typed complete in that spelling is dropped, as in every other
/// value position. A finished quoted name with argument words behind it
/// offers nothing: a candidate would replace the arguments with the name.
fn ranked_skill_candidates(skills: &[String], argument: &str) -> Vec<String> {
    let Some(fragment) = name_fragment(argument) else {
        return Vec::new();
    };
    let mut ranked: Vec<(MatchRank, &String)> = skills
        .iter()
        .filter(|skill| quoted_name(skill) != argument)
        .filter_map(|skill| match_rank(skill, &fragment).map(|rank| (rank, skill)))
        .collect();
    ranked.sort_by_key(|&(rank, _)| rank);
    ranked
        .into_iter()
        .map(|(_, skill)| quoted_name(skill))
        .collect()
}

/// Split the body after the `/` into the command word and its argument.
///
/// The word runs to the first whitespace; the argument is everything after it,
/// trimmed. An empty body yields two empty halves. Splitting on whitespace (not
/// a single space) tolerates a run of spaces or a tab between command and value.
fn split_command(body: &str) -> (&str, &str) {
    match body.split_once(char::is_whitespace) {
        Some((name, argument)) => (name, argument.trim()),
        None => (body.trim_end(), ""),
    }
}

/// Find the [`Spec`] a typed word names, by primary name or alias.
///
/// The parser's whole vocabulary lookup; `None` is the unknown-command
/// reading.
fn find(name: &str) -> Option<&'static Spec> {
    REGISTRY
        .iter()
        .find(|spec| spec.name == name || spec.aliases.contains(&name))
}

/// Find the [`Spec`] and the exact spelling matched (primary or alias).
///
/// [`detail_for`]'s companion: the second
/// half is what the user typed, so an explanation reached through an
/// alias can name the alias.
fn find_pair(name: &str) -> Option<(&'static Spec, &'static str)> {
    REGISTRY.iter().find_map(|spec| {
        if spec.name == name {
            Some((spec, spec.name))
        } else {
            spec.aliases
                .iter()
                .find(|alias| **alias == name)
                .map(|alias| (spec, *alias))
        }
    })
}

/// Resolve a matched [`Spec`] and its argument into a [`Parsed`].
///
/// Enforces arity from [`ArgShape`]: `None` rejects a non-empty remainder,
/// `One` rejects an empty one, `Optional` accepts either. A command needing
/// two parts (`/set`) checks for its second inside the builder. The
/// single-word commands (`/help`, `/resume`, `/unset`, `/unsetg`) refuse a surplus
/// second word the same way — a `/resume <id> new` is as much a mistake as
/// an argument to `/clear`, not a command whose trailing word deserves to
/// vanish. Either shape mistake comes back [`Parsed::Misused`] carrying
/// the registry's usage line, so the panel can name the shape the command
/// takes. When the shape fits, the matching [`Command`] is built carrying
/// the argument.
fn build_command(spec: &Spec, argument: &str) -> Parsed {
    let arity_ok = match spec.arg {
        ArgShape::None => argument.is_empty(),
        ArgShape::One => !argument.is_empty(),
        ArgShape::Optional => true,
    };
    if !arity_ok {
        return Parsed::Misused {
            name: spec.name.to_string(),
            usage: spec.usage,
        };
    }
    let single_word = matches!(spec.name, "help" | "resume" | "unset" | "unsetg");
    if single_word && argument.split_whitespace().nth(1).is_some() {
        return Parsed::Misused {
            name: spec.name.to_string(),
            usage: spec.usage,
        };
    }
    let command = match spec.name {
        "help" => Command::Help {
            topic: first_word(argument),
        },
        "skills" => Command::Skills {
            name: whole_name(argument),
        },
        "skill" => {
            let (name, args) = skill_invocation(argument);
            Command::Skill { name, args }
        }
        "clear" => Command::Clear,
        "resume" => Command::Resume {
            target: first_word(argument),
        },
        "models" => Command::Models,
        "model" => Command::Model {
            name: argument.to_string(),
        },
        "theme" => Command::Theme {
            name: non_empty(argument),
        },
        "mode" => Command::Mode {
            name: non_empty(argument),
        },
        "permissions" => Command::Permissions {
            forget: non_empty(argument),
        },
        "preset" => Command::Preset {
            name: non_empty(argument),
        },
        "config" => Command::Config,
        "set" | "setg" => match argument.split_once(char::is_whitespace) {
            Some((key, value)) if spec.name == "set" => Command::Set {
                key: key.to_string(),
                value: value.trim().to_string(),
            },
            Some((key, value)) => Command::SetGlobal {
                key: key.to_string(),
                value: value.trim().to_string(),
            },
            None => {
                return Parsed::Misused {
                    name: spec.name.to_string(),
                    usage: spec.usage,
                };
            }
        },
        "unset" => Command::Unset {
            key: first_word(argument).unwrap_or_default(),
        },
        "unsetg" => Command::UnsetGlobal {
            key: first_word(argument).unwrap_or_default(),
        },
        "compact" => Command::Compact,
        "exit" => Command::Exit,
        "stop" => Command::Stop,
        "sessions" => Command::Sessions,
        "themes" => Command::Themes,
        "verbosity" => Command::Verbosity {
            level: non_empty(argument),
        },
        "cost" => Command::Cost,
        "copy" => Command::Copy,
        "version" => Command::Version,
        _ => {
            return Parsed::Unknown {
                name: spec.name.to_string(),
            };
        }
    };
    Parsed::Command(command)
}

/// The first whitespace-delimited word, or `None` when there is none.
///
/// Splits the argument the way the shell would hand it to a program,
/// so a key with its value separates at the first space.
fn first_word(argument: &str) -> Option<String> {
    argument
        .split_whitespace()
        .next()
        .map(str::to_string)
        .filter(|word| !word.is_empty())
}

/// The argument as `Some` when it holds anything, else `None`.
///
/// The Optional shape's own gate: a bare command and a command with
/// only whitespace after it both read as acting bare.
fn non_empty(argument: &str) -> Option<String> {
    (!argument.is_empty()).then(|| argument.to_string())
}

/// The whole argument as one name, its surrounding double quotes removed.
///
/// How `/skills` and `/preset` read their argument: the name is everything
/// after the command, so a name with internal spaces is typed as it is —
/// and the quoted spelling is accepted too, its escapes read exactly as
/// [`quoted_name`] wrote them, so a name Tab quoted for `/skill` pastes into
/// `/skills` unchanged. Empty, and a value that is nothing but quotes, are
/// `None`.
fn whole_name(argument: &str) -> Option<String> {
    let trimmed = argument.trim();
    if trimmed.chars().all(|c| c == '"') {
        return None;
    }
    if let Some(quoted) = trimmed.strip_prefix('"')
        && let Some((name, rest)) = read_quoted_name(quoted)
        && rest.trim().is_empty()
        && !name.is_empty()
    {
        return Some(name);
    }
    non_empty(trimmed)
}

/// The name and the argument string of a `/skill` invocation.
///
/// A leading double quote takes a name in the spelling [`quoted_name`]
/// writes — internal whitespace, quotes and backslashes and all — to its
/// closing quote, and everything after that quote is the argument string:
/// the one reading that tells `my skill` apart from `my` followed by
/// arguments. Without a quote the name is the first word and the argument
/// string is the rest, as a one-word skill has always been invoked. An
/// unterminated quote runs to the end of the argument, so a name is never
/// silently cut short.
fn skill_invocation(argument: &str) -> (String, Option<String>) {
    if let Some(quoted) = argument.strip_prefix('"') {
        return match read_quoted_name(quoted) {
            Some((name, rest)) => (name, non_empty(rest.trim_start())),
            None => (quoted.to_owned(), None),
        };
    }
    let name = first_word(argument).unwrap_or_default();
    let rest = argument.trim_start();
    let after = rest.get(name.len()..).unwrap_or("").trim_start();
    (name, non_empty(after))
}

/// A skill name in the spelling `/skill` and `/skills` read back for it.
///
/// Quoted — with `"` and `\` backslash-escaped inside — when the name holds
/// whitespace, a double quote or a backslash, the characters a bare spelling
/// would split on or misread; bare otherwise, so the common case stays
/// short. [`read_quoted_name`] is the one reader of the escape rule, and
/// [`skill_invocation`] and [`whole_name`] both go through it.
fn quoted_name(name: &str) -> String {
    if name
        .chars()
        .any(|c| c.is_whitespace() || c == '"' || c == '\\')
    {
        let escaped = name.replace('\\', "\\\\").replace('"', "\\\"");
        format!("\"{escaped}\"")
    } else {
        name.to_owned()
    }
}

/// The quoted skill name at the start of `text` — what sits after the opening quote — and the rest once it closes.
///
/// The escape rule [`quoted_name`] writes: inside the quotes `\"` and `\\`
/// stand for the character itself, and a backslash before anything else is
/// literal. `None` when the quote never closes, so the caller keeps its
/// lenient reading of an unterminated quote; [`read_quoted_prefix`] is the
/// same read without the closing requirement, for a name still being typed.
fn read_quoted_name(text: &str) -> Option<(String, &str)> {
    let (name, rest) = read_quoted_prefix(text);
    rest.map(|rest| (name, rest))
}

/// The quoted name at the start of `text` read as far as the text goes, and the rest once the quote closes.
///
/// The one reader of the escape rule [`quoted_name`] writes: inside the
/// quotes `\"` and `\\` stand for the character itself, and a backslash
/// before anything else is literal. The rest is `None` while the quote is
/// still open — a name the user has typed only halfway — so completion can
/// match what the finished quote will spell.
fn read_quoted_prefix(text: &str) -> (String, Option<&str>) {
    let mut name = String::new();
    let mut chars = text.char_indices().peekable();
    while let Some((index, c)) = chars.next() {
        match c {
            '"' => {
                return (
                    name,
                    Some(text.get(index.saturating_add(1)..).unwrap_or("")),
                );
            }
            '\\' => match chars.peek() {
                Some(&(_, next)) if next == '"' || next == '\\' => {
                    if let Some((_, escaped)) = chars.next() {
                        name.push(escaped);
                    }
                }
                _ => name.push('\\'),
            },
            other => name.push(other),
        }
    }
    (name, None)
}

/// The name fragment a `/skill` or `/skills` argument stands for, its quoting decoded.
///
/// A leading double quote takes the text in the spelling [`quoted_name`]
/// writes: the escapes read back through [`read_quoted_prefix`], and while
/// the quote is still open the fragment is what has been typed so far, so
/// completion matches a name against the characters the finished quote will
/// spell — `/skill "my s` reaches `my skill`. Without a leading quote the
/// argument is its own fragment. `None` once the quote closed and argument
/// words follow the name: the name is finished, and a candidate would
/// rewrite the arguments behind it.
fn name_fragment(argument: &str) -> Option<String> {
    let Some(quoted) = argument.strip_prefix('"') else {
        return Some(argument.to_owned());
    };
    let (name, rest) = read_quoted_prefix(quoted);
    match rest {
        Some(rest) if !rest.trim().is_empty() => None,
        _ => Some(name),
    }
}

/// The display spelling of an [`ArgShape`]: the argument column's placeholder.
///
/// Angle brackets name a required argument, square brackets an
/// optional one, and no hint at all a command that takes nothing.
const fn arg_hint(arg: ArgShape) -> &'static str {
    match arg {
        ArgShape::None => "",
        ArgShape::One => "<name>",
        ArgShape::Optional => "[name]",
    }
}

/// A command spelled out for `/help <command>`, the fields an explanation shows.
///
/// A small public view so the app can render a single command's help (its
/// usage, aliases, and detail) without touching the private `REGISTRY`. Every
/// field is a `'static` borrow of the table, so the view is `Copy` and handed
/// out by value.
#[derive(Debug, Clone, Copy)]
pub struct SpecView {
    /// The primary name.
    ///
    /// The canonical spelling, whatever alias the user asked about.
    pub name: &'static str,

    /// The aliases, in registration order.
    ///
    /// Printed with leading slashes so an explanation can list them
    /// exactly as they are typed.
    pub aliases: &'static [&'static str],

    /// The usage line.
    ///
    /// The invocation with its argument placeholder, as the registry
    /// spells it.
    pub usage: &'static str,

    /// The one-line summary.
    ///
    /// The same wording the palette row carries.
    pub summary: &'static str,

    /// The longer detail paragraph.
    ///
    /// The depth `/help <command>` exists to show — behavior and
    /// guards, not just the gist.
    pub detail: &'static str,
}

#[cfg(test)]
mod tests {
    use super::*;

    type SourceLists = (Vec<String>, Vec<String>, Vec<String>, Vec<String>);

    fn sources() -> CompletionSources<'static> {
        static DATA: std::sync::OnceLock<SourceLists> = std::sync::OnceLock::new();
        let (models, themes, keys, presets) = DATA.get_or_init(|| {
            (
                ["gpt-4o", "gpt-4o-mini", "claude-sonnet"]
                    .iter()
                    .map(|m| (*m).to_string())
                    .collect(),
                ["Dracula", "Gruvbox Dark", "Nord"]
                    .iter()
                    .map(|t| (*t).to_string())
                    .collect(),
                ["model", "verbosity", "temperature"]
                    .iter()
                    .map(|k| (*k).to_string())
                    .collect(),
                ["rust-dev", "docs-dev"]
                    .iter()
                    .map(|p| (*p).to_string())
                    .collect(),
            )
        });
        CompletionSources {
            models,
            themes,
            keys,
            presets,
            skills: &[],
        }
    }

    #[test]
    fn the_setg_completion_matches_the_set_completion_key_for_key() {
        // `/setg` is `/set`'s sibling: the keys, then the key's own
        // accepted values, one probe each — a vocabulary the sibling
        // completes and the global route refuses would teach a word the
        // user cannot use.
        assert_eq!(
            complete("/setg mod", sources()),
            vec!["model".to_string()],
            "the keys complete after /setg"
        );
        let candidates = complete("/setg verbosity ", sources());
        assert!(
            candidates.contains(&"quiet".to_string())
                && candidates.contains(&"normal".to_string())
                && candidates.contains(&"verbose".to_string()),
            "the key's own values complete once a value position begins: {candidates:?}"
        );
    }

    #[test]
    fn the_preset_completion_offers_the_configured_names() {
        // `/preset`'s argument is the configured presets — the same
        // names a bare `/preset` lists — so what Tab offers is what the
        // command accepts.
        assert_eq!(
            complete("/preset ", sources()),
            vec!["rust-dev".to_string(), "docs-dev".to_string(),],
            "the configured presets complete"
        );
        assert_eq!(
            complete("/preset rus", sources()),
            vec!["rust-dev".to_string()],
            "a fragment narrows to its preset"
        );
    }

    #[test]
    fn permissions_argument_completion_offers_both_verbs() {
        // `/permissions ` completes its own vocabulary — the forget
        // door and the repair door alike, so the recovery command a
        // damage notice names is also the one Tab can finish.
        let candidates = complete("/permissions ", sources());
        assert!(
            candidates.iter().any(|candidate| candidate == "forget"),
            "forget completes: {candidates:?}"
        );
        assert!(
            candidates.iter().any(|candidate| candidate == "repair"),
            "repair completes — the recovery is discoverable: {candidates:?}"
        );
        assert_eq!(
            complete("/permissions rep", sources()),
            vec!["repair".to_string()],
            "a typed fragment narrows to the repair alone"
        );
        assert_eq!(
            complete("/permissions forget", sources()),
            vec!["forget all".to_string()],
            "once the verb is typed, the sweep completes — the bare verb is
             the typed argument, so it filters itself out"
        );
    }

    #[test]
    fn plain_text_without_a_leading_slash_is_not_a_command() {
        assert_eq!(parse("hello"), Parsed::NotACommand);
        assert_eq!(parse("type /clear in the docs"), Parsed::NotACommand);
        assert_eq!(parse("  /help"), Parsed::NotACommand);
    }

    #[test]
    fn a_skill_name_with_spaces_is_quoted_for_skill_and_whole_for_skills() {
        assert_eq!(
            parse(r#"/skill "my skill" fill the form"#),
            Parsed::Command(Command::Skill {
                name: "my skill".to_string(),
                args: Some("fill the form".to_string()),
            }),
            "the quoted name runs to its closing quote; the rest is the argument string"
        );
        assert_eq!(
            parse(r#"/skill "my skill""#),
            Parsed::Command(Command::Skill {
                name: "my skill".to_string(),
                args: None,
            })
        );
        assert_eq!(
            parse(r#"/skill "unterminated"#),
            Parsed::Command(Command::Skill {
                name: "unterminated".to_string(),
                args: None,
            }),
            "an unterminated quote runs to the end rather than cutting the name"
        );
        assert_eq!(
            parse("/skill pdf a b"),
            Parsed::Command(Command::Skill {
                name: "pdf".to_string(),
                args: Some("a b".to_string()),
            }),
            "a bare name is still the first word"
        );
        for line in ["/skills my skill", "/skills \"my skill\""] {
            assert_eq!(
                parse(line),
                Parsed::Command(Command::Skills {
                    name: Some("my skill".to_string())
                }),
                "{line}: /skills takes the whole argument as the name"
            );
        }
        assert_eq!(
            parse("/skills"),
            Parsed::Command(Command::Skills { name: None })
        );
        assert_eq!(
            parse("/skills \""),
            Parsed::Command(Command::Skills { name: None }),
            "a lone quote is no name"
        );
    }

    #[test]
    fn a_name_carrying_quotes_or_backslashes_round_trips_through_the_quoted_spelling() {
        for name in [
            "my \"skill\"",
            "\"leading quote",
            "a\\b",
            "trailing \\",
            "my skill",
        ] {
            let spelled = quoted_name(name);
            assert_eq!(
                parse(&format!("/skill {spelled} an arg")),
                Parsed::Command(Command::Skill {
                    name: name.to_owned(),
                    args: Some("an arg".to_owned()),
                }),
                "{name}: via {spelled}"
            );
            assert_eq!(
                parse(&format!("/skill {spelled}")),
                Parsed::Command(Command::Skill {
                    name: name.to_owned(),
                    args: None,
                }),
                "{name}: via {spelled}"
            );
            assert_eq!(
                parse(&format!("/skills {spelled}")),
                Parsed::Command(Command::Skills {
                    name: Some(name.to_owned()),
                }),
                "{name}: via {spelled}"
            );
        }
        assert_eq!(quoted_name("pdf"), "pdf", "a plain name stays bare");
        assert_eq!(quoted_name("my \"skill\""), "\"my \\\"skill\\\"\"");
        assert_eq!(quoted_name("a\\b"), "\"a\\\\b\"");
        let names = ["my \"skill\"".to_string()];
        let sources = CompletionSources {
            models: &[],
            themes: &[],
            keys: &[],
            presets: &[],
            skills: &names,
        };
        assert_eq!(
            complete("/skill ", sources),
            vec!["\"my \\\"skill\\\"\"".to_string()],
            "completion emits the escaped spelling"
        );
    }

    #[test]
    fn skills_completion_quotes_a_name_whole_name_would_read_differently() {
        let names = ["\"quoted\"".to_string(), "my skill".to_string()];
        let sources = CompletionSources {
            models: &[],
            themes: &[],
            keys: &[],
            presets: &[],
            skills: &names,
        };
        assert_eq!(
            complete("/skills ", sources),
            vec!["\"\\\"quoted\\\"\"".to_string(), "my skill".to_string()],
            "a name the plain spelling would misread is offered quoted; a spaced name stays plain"
        );
        let spelled = quoted_name("\"quoted\"");
        assert_eq!(
            parse(&format!("/skills {spelled}")),
            Parsed::Command(Command::Skills {
                name: Some("\"quoted\"".to_string())
            }),
            "the offered spelling reads back as the name the index holds"
        );
    }

    #[test]
    fn skill_completion_offers_the_spelling_the_command_reads_back() {
        let names = ["pdf".to_string(), "my skill".to_string()];
        let sources = CompletionSources {
            models: &[],
            themes: &[],
            keys: &[],
            presets: &[],
            skills: &names,
        };
        assert_eq!(
            complete("/skill ", sources),
            vec!["pdf".to_string(), "\"my skill\"".to_string()],
            "a name with spaces is offered quoted"
        );
        assert_eq!(
            complete("/skill my", sources),
            vec!["\"my skill\"".to_string()],
            "a bare fragment still finds the quoted spelling, so Tab writes the readable form"
        );
        assert_eq!(
            complete("/skill \"my", sources),
            vec!["\"my skill\"".to_string()]
        );
        assert_eq!(
            complete("/skills my s", sources),
            vec!["my skill".to_string()],
            "/skills offers the plain name: its whole argument is the name"
        );
        assert_eq!(
            complete("/skills \"my", sources),
            vec!["my skill".to_string()],
            "a quoted fragment finds the plain name too"
        );
        assert!(
            complete("/skills \"my skill\"", sources).is_empty(),
            "typed complete, nothing to offer"
        );
    }

    #[test]
    fn skill_completion_matches_the_raw_name_and_reads_the_quoted_fragment_back() {
        let names = [
            "a\\bc".to_string(),
            "my skill".to_string(),
            "pdf".to_string(),
        ];
        let sources = CompletionSources {
            models: &[],
            themes: &[],
            keys: &[],
            presets: &[],
            skills: &names,
        };
        assert_eq!(
            complete("/skill a\\b", sources),
            vec!["\"a\\\\bc\"".to_string()],
            "a fragment carrying a backslash reaches the raw name the quoted spelling escaped"
        );
        assert_eq!(
            complete("/skill \"my s", sources),
            vec!["\"my skill\"".to_string()],
            "an open quote decodes to the fragment it will spell"
        );
        assert_eq!(
            complete("/skill \"pd", sources),
            vec!["pdf".to_string()],
            "a plain name stays bare under the open quote"
        );
        assert_eq!(
            complete("/skill \"a\\\\b", sources),
            vec!["\"a\\\\bc\"".to_string()],
            "the escapes inside an open quote read back to the characters they stand for"
        );
        assert!(
            complete("/skill \"my skill\"", sources).is_empty(),
            "typed complete in the quoted spelling, nothing to offer"
        );
        assert!(
            complete("/skill \"my skill\" done", sources).is_empty(),
            "a finished name with argument words behind it is not completed again"
        );
        assert_eq!(
            complete("/skills \"a\\\\b", sources),
            vec!["a\\bc".to_string()],
            "/skills reads the same quoted fragment and offers the plain name"
        );
    }

    #[test]
    fn every_registered_name_parses_to_its_command() {
        assert_eq!(
            parse("/help"),
            Parsed::Command(Command::Help { topic: None })
        );
        assert_eq!(parse("/clear"), Parsed::Command(Command::Clear));
        assert_eq!(
            parse("/mode"),
            Parsed::Command(Command::Mode { name: None })
        );
        assert_eq!(
            parse("/preset"),
            Parsed::Command(Command::Preset { name: None }),
            "bare /preset parses — the listing the detail promises"
        );
        assert_eq!(
            parse("/preset rust-dev"),
            Parsed::Command(Command::Preset {
                name: Some("rust-dev".to_string()),
            })
        );
        assert_eq!(
            parse("/mode plan"),
            Parsed::Command(Command::Mode {
                name: Some("plan".to_string()),
            })
        );
        assert_eq!(parse("/models"), Parsed::Command(Command::Models));
        assert_eq!(parse("/config"), Parsed::Command(Command::Config));
        assert_eq!(parse("/compact"), Parsed::Command(Command::Compact));
        assert_eq!(
            parse("/model gpt-4o"),
            Parsed::Command(Command::Model {
                name: "gpt-4o".to_string()
            })
        );
    }

    #[test]
    fn the_conversation_control_commands_parse() {
        assert_eq!(parse("/exit"), Parsed::Command(Command::Exit));
        assert_eq!(parse("/stop"), Parsed::Command(Command::Stop));
        assert_eq!(parse("/themes"), Parsed::Command(Command::Themes));
        assert_eq!(parse("/cost"), Parsed::Command(Command::Cost));
        assert_eq!(parse("/copy"), Parsed::Command(Command::Copy));
        assert_eq!(parse("/version"), Parsed::Command(Command::Version));
        // The `q` shorthand reaches the same command as `/exit`.
        assert_eq!(parse("/q"), Parsed::Command(Command::Exit));
    }

    #[test]
    fn verbosity_carries_the_level_only_when_one_is_given() {
        assert_eq!(
            parse("/verbosity"),
            Parsed::Command(Command::Verbosity { level: None })
        );
        assert_eq!(
            parse("/verbosity quiet"),
            Parsed::Command(Command::Verbosity {
                level: Some("quiet".to_string())
            })
        );
    }

    #[test]
    fn aliases_reach_their_command() {
        assert_eq!(
            parse("/commands"),
            Parsed::Command(Command::Help { topic: None })
        );
        assert_eq!(
            parse("/? gpt"),
            Parsed::Command(Command::Help {
                topic: Some("gpt".to_string())
            })
        );
        assert_eq!(parse("/new"), Parsed::Command(Command::Clear));
        assert_eq!(parse("/settings"), Parsed::Command(Command::Config));
        assert_eq!(
            parse("/reset verbosity"),
            Parsed::Command(Command::Unset {
                key: "verbosity".to_string()
            })
        );
    }

    #[test]
    fn value_argument_is_kept_whole_including_spaces() {
        // A theme name with a space survives as one argument, not two.
        assert_eq!(
            parse("/theme Gruvbox Dark"),
            Parsed::Command(Command::Theme {
                name: Some("Gruvbox Dark".to_string())
            })
        );
    }

    #[test]
    fn bare_optional_commands_do_the_bare_thing() {
        assert_eq!(
            parse("/theme"),
            Parsed::Command(Command::Theme { name: None })
        );
        assert_eq!(
            parse("/resume"),
            Parsed::Command(Command::Resume { target: None })
        );
    }

    #[test]
    fn resume_carries_a_target_and_help_carries_a_topic() {
        assert_eq!(
            parse("/resume 3"),
            Parsed::Command(Command::Resume {
                target: Some("3".to_string())
            })
        );
        assert_eq!(
            parse("/help model"),
            Parsed::Command(Command::Help {
                topic: Some("model".to_string())
            })
        );
    }

    #[test]
    fn set_splits_key_from_value_and_value_keeps_spaces() {
        assert_eq!(
            parse("/set verbosity high"),
            Parsed::Command(Command::Set {
                key: "verbosity".to_string(),
                value: "high".to_string()
            })
        );
        assert_eq!(
            parse("/set base_url http://x/y path"),
            Parsed::Command(Command::Set {
                key: "base_url".to_string(),
                value: "http://x/y path".to_string()
            })
        );
    }

    #[test]
    fn arity_mistakes_carry_the_usage_not_the_unknown_wording() {
        // A wrong-shape known command is a usage mistake, not an
        // unknown: the outcome carries the registry's usage line so the
        // panel can point at the argument, not at the command list.
        assert_eq!(
            parse("/clear me"),
            Parsed::Misused {
                name: "clear".to_string(),
                usage: "/clear"
            }
        );
        assert_eq!(
            parse("/compact now"),
            Parsed::Misused {
                name: "compact".to_string(),
                usage: "/compact"
            }
        );
        assert_eq!(
            parse("/model"),
            Parsed::Misused {
                name: "model".to_string(),
                usage: "/model <name>"
            }
        );
        assert_eq!(
            parse("/set"),
            Parsed::Misused {
                name: "set".to_string(),
                usage: "/set <key> <value>"
            }
        );
        assert_eq!(
            parse("/set model"),
            Parsed::Misused {
                name: "set".to_string(),
                usage: "/set <key> <value>"
            }
        );
        assert_eq!(
            parse("/resume here extra"),
            Parsed::Misused {
                name: "resume".to_string(),
                usage: "/resume [<id>]"
            }
        );
        // A name nothing carries stays Unknown, verbatim.
        assert_eq!(
            parse("/modelx now"),
            Parsed::Unknown {
                name: "modelx".to_string()
            }
        );
    }

    #[test]
    fn a_surplus_second_word_is_refused_for_the_single_word_commands() {
        // `/resume <id> new` and `/unset key extra` used to silently drop
        // the trailing word — a mistyped address or a pasted id with a
        // space in it read as the first word alone. A second word is as
        // much a mistake as an argument to `/clear`, so it refuses the
        // same way; the one-word forms still parse untouched.
        assert_eq!(
            parse("/resume 3c0f new"),
            Parsed::Misused {
                name: "resume".to_string(),
                usage: "/resume [<id>]"
            }
        );
        assert_eq!(
            parse("/unset theme junk"),
            Parsed::Misused {
                name: "unset".to_string(),
                usage: "/unset <key>"
            }
        );
        assert_eq!(
            parse("/help model extra"),
            Parsed::Misused {
                name: "help".to_string(),
                usage: "/help [command]"
            }
        );
        assert_eq!(
            parse("/resume 3c0f"),
            Parsed::Command(Command::Resume {
                target: Some("3c0f".to_string())
            })
        );
        assert_eq!(
            parse("/unset theme"),
            Parsed::Command(Command::Unset {
                key: "theme".to_string()
            })
        );
    }

    #[test]
    fn unsetg_takes_one_key_like_unset() {
        // `/unsetg` is `/unset`'s defaults-file sibling: one key, refused
        // with its usage when a second word rides along, and completing
        // from the same key vocabulary.
        assert_eq!(
            parse("/unsetg theme"),
            Parsed::Command(Command::UnsetGlobal {
                key: "theme".to_string()
            })
        );
        assert_eq!(
            parse("/unsetg theme extra"),
            Parsed::Misused {
                name: "unsetg".to_string(),
                usage: "/unsetg <key>"
            }
        );
        let candidates = complete("/unsetg tem", sources());
        assert!(
            candidates.contains(&"temperature".to_string()),
            "the key vocabulary completes the argument: {candidates:?}"
        );
    }

    #[test]
    fn help_takes_an_optional_topic() {
        // `/help` on its own lists the palette; with a word it names a topic.
        assert_eq!(
            parse("/help"),
            Parsed::Command(Command::Help { topic: None })
        );
        assert_eq!(
            parse("/help model"),
            Parsed::Command(Command::Help {
                topic: Some("model".to_string())
            })
        );
    }

    #[test]
    fn an_unknown_name_is_reported_with_the_typed_spelling() {
        assert_eq!(
            parse("/frobnicate"),
            Parsed::Unknown {
                name: "frobnicate".to_string()
            }
        );
    }

    #[test]
    fn completion_offers_command_names_for_a_first_word_prefix() {
        let none = CompletionSources::default();
        assert_eq!(complete("/", none), names());
        assert!(complete("/mo", none).contains(&"models".to_string()));
        // A first word no command begins with completes to nothing.
        assert_eq!(complete("/zz", none), Vec::<String>::new());
    }

    #[test]
    fn completion_offers_values_after_the_command() {
        assert_eq!(
            complete("/model gpt", sources()),
            vec!["gpt-4o".to_string(), "gpt-4o-mini".to_string()]
        );
        // A value typed complete in its own spelling is dropped; typed
        // complete only by case it is offered, in the registry's spelling.
        assert_eq!(complete("/theme Nord", sources()), Vec::<String>::new());
        assert_eq!(
            complete("/theme nord", sources()),
            vec!["Nord".to_string()],
            "a case-missed fragment lands the exact key"
        );
        assert_eq!(complete("/theme no", sources()), vec!["Nord".to_string()]);
        assert!(complete("/set ve", sources()).contains(&"verbosity".to_string()));
    }

    #[test]
    fn completion_of_a_complete_value_offers_nothing() {
        assert_eq!(
            complete("/model claude-sonnet", sources()),
            Vec::<String>::new()
        );
    }

    #[test]
    fn completion_matches_a_fragment_anywhere_not_just_at_the_start() {
        // `/theme li`: nothing starts with it, but the *_light family
        // carries it inside — contains matching reaches what prefix
        // matching cannot, and a prefix match (lilac) always leads the
        // contains matches that follow, pool order holding within each
        // tier.
        let themes: Vec<String> = ["github_light", "lilac", "gruvbox_light", "Nord"]
            .iter()
            .map(std::string::ToString::to_string)
            .collect();
        let sources = CompletionSources {
            models: &[],
            themes: &themes,
            keys: &[],
            presets: &[],
            skills: &[],
        };
        assert_eq!(
            complete("/theme li", sources),
            vec![
                "lilac".to_string(),
                "github_light".to_string(),
                "gruvbox_light".to_string()
            ],
            "a prefix match leads; contains matches follow in pool order"
        );
        assert_eq!(
            complete("/theme gh", sources),
            vec!["github_light".to_string(), "gruvbox_light".to_string()],
            "contains matching finds every word carrying the fragment"
        );
    }

    #[test]
    fn command_names_match_anywhere_too() {
        let none = CompletionSources::default();
        assert!(
            complete("/heme", none).contains(&"theme".to_string()),
            "a fragment inside the command word still finds the command"
        );
    }

    #[test]
    fn completion_offers_the_verbosity_levels_as_a_fixed_vocabulary() {
        // The three levels are a built-in set, not a value read from config, so
        // a bare `/verbosity ` lists all three and a start narrows to those it
        // begins with — independent of the sources passed in.
        let none = CompletionSources::default();
        assert_eq!(
            complete("/verbosity ", none),
            vec![
                "quiet".to_string(),
                "normal".to_string(),
                "verbose".to_string()
            ]
        );
        // Once the command word is complete, a start of a level narrows to it.
        assert_eq!(complete("/verbosity q", none), vec!["quiet".to_string()]);
        // A level already spelled out completes to nothing.
        assert_eq!(complete("/verbosity quiet", none), Vec::<String>::new());
    }

    #[test]
    fn set_completes_the_key_while_it_is_being_typed() {
        // The first token is the key's own name: the keys are the
        // candidates, exactly as before the value position existed.
        let keys: Vec<String> = ["diff_layout", "diff_palette", "theme", "model", "max_turns"]
            .iter()
            .map(std::string::ToString::to_string)
            .collect();
        let sources = CompletionSources {
            models: &[],
            themes: &[],
            keys: &keys,
            presets: &[],
            skills: &[],
        };
        let out = complete("/set dif", sources);
        assert!(out.contains(&"diff_layout".to_string()), "{out:?}");
        assert!(out.contains(&"diff_palette".to_string()), "{out:?}");
        assert_eq!(complete("/set ", sources), keys);
    }

    #[test]
    fn set_completes_the_keys_accepted_values_once_a_value_begins() {
        // The point of the value position: what can be pasted is
        // offered, not the current value — a bare fragment lists the
        // whole vocabulary, a start narrows to it, and a value already
        // typed complete is dropped like every other pool.
        let none = CompletionSources::default();
        assert_eq!(
            complete("/set diff_palette ", none),
            vec![
                "classic".to_string(),
                "soft".to_string(),
                "blue-orange".to_string()
            ]
        );
        assert_eq!(
            complete("/set diff_palette bl", none),
            vec!["blue-orange".to_string()]
        );
        assert_eq!(
            complete("/set diff_palette soft", none),
            Vec::<String>::new(),
            "a value already typed complete is not offered again"
        );
        assert_eq!(
            complete("/set mouse_capture ", none),
            vec!["true".to_string(), "false".to_string()]
        );
        assert_eq!(
            complete("/set permission_mode a", none),
            vec![
                "auto".to_string(),
                "read_only".to_string(),
                "interactive".to_string()
            ],
            "prefix matches lead, contains matches follow in pool order"
        );
    }

    #[test]
    fn set_completes_theme_and_model_from_the_live_sources() {
        // The two keys whose values are registries draw from the same
        // sources their dedicated commands complete against.
        assert_eq!(
            complete("/set theme no", sources()),
            vec!["Nord".to_string()]
        );
        assert_eq!(
            complete("/set model gpt", sources()),
            vec!["gpt-4o".to_string(), "gpt-4o-mini".to_string()]
        );
        // Free-form keys carry no fixed vocabulary and offer nothing
        // rather than guess.
        assert_eq!(complete("/set max_turns ", sources()), Vec::<String>::new());
        assert_eq!(
            complete("/set copy_command x", sources()),
            Vec::<String>::new()
        );
    }

    #[test]
    fn specs_group_and_cover_the_whole_visible_palette() {
        let specs = specs();
        assert_eq!(specs.len(), names().len(), "every visible name has a row");
        // Grouped: all Help rows sort before all Sessions rows, etc.
        let keys: Vec<&str> = specs.iter().map(|spec| spec.category).collect();
        assert_eq!(keys.first(), Some(&"Help"));
        let compact = specs
            .iter()
            .find(|spec| spec.name == "compact")
            .expect("compact row");
        assert_eq!(compact.category, "Context");
        assert!(compact.usage.contains("/compact"));
    }

    #[test]
    fn detail_for_matches_a_name_or_an_alias() {
        let (spec, matched) = detail_for("new").expect("new explains clear");
        assert_eq!(spec.name, "clear");
        assert_eq!(matched, "new");
        assert!(spec.detail.contains("session"));
    }

    #[test]
    fn help_unsetg_names_the_next_launch_exception_and_keeps_the_live_wording() {
        // A default dropped for a launch-only setting changes the next
        // launch, not the open terminal; the help says so where it used to
        // promise the inherited value at once. A session override dropped
        // for a live setting still reads as applied on the spot.
        let (unsetg, _) = detail_for("unsetg").expect("unsetg explains the drop");
        assert!(
            unsetg
                .detail
                .contains("changes the next launch, not the open terminal"),
            "the help names the launch-only exception: {}",
            unsetg.detail
        );
        assert!(
            !unsetg.detail.contains("on the spot"),
            "and no longer promises a drop at once for every key: {}",
            unsetg.detail
        );
        let (unset, _) = detail_for("unset").expect("unset explains the override");
        assert!(
            unset.detail.contains("applied to the running session"),
            "a live setting's drop is still worded as applied at once: {}",
            unset.detail
        );
    }

    #[test]
    fn config_keys_is_a_shared_nonempty_list() {
        let keys = config_keys();
        assert!(!keys.is_empty(), "there is something to set");
        assert!(keys.contains(&"model"));
    }
}
