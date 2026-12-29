//! The slash-command application paths: `/help`, `/config`,
//! `/theme`, `/model`, `/resume`, and the rest of the command table's
//! handlers, with the session and model pickers they open.
use crate::cells::for_display;

use super::TuiApp;
use super::caches::BakeCause;
use super::clipboard::CopyState;
#[cfg(test)]
use super::copies::TransportFactory;

use super::keys::key_survives_the_sheet;
use crate::cells::{prefix_within, str_width};
use crate::commands;
use crate::commands::{Command, Parsed};
use crate::config_fields;
use crate::message::TuiMessage;
use crate::queue::{SessionCommand, SessionPick, Submission};
use crate::theme::Theme;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use dch_config::DchConfig;
use std::sync::atomic::Ordering;
use std::sync::{Arc, PoisonError};

impl TuiApp {
    /// Dispatch one locally-parsed command into its lane.
    ///
    /// A `/`-prefixed line never reaches the model: a recognised command is
    /// carried out here, an unrecognised one answers with a notice, and the
    /// composer clears either way. Only a line with no leading slash is left
    /// to the ordinary submit path, which the caller drives.
    pub(crate) fn handle_command(&mut self, parsed: Parsed) {
        match parsed {
            Parsed::Command(command) => self.run_command(command),
            Parsed::Unknown { name } => {
                self.post_notice(format!("unknown command /{name} — type /help for the list"));
            }
            Parsed::Misused { name, usage } => {
                self.post_notice(format!(
                    "/{name} is a command, but not with that shape — {usage} (see /help {name})"
                ));
            }
            Parsed::NotACommand => {}
        }
    }

    /// Route one recognised command to its handler.
    ///
    /// The dispatch table itself: every [`Command`] variant maps to
    /// exactly one handler here, so adding a command means adding the
    /// variant, the registration, and this arm — the compiler keeps
    /// the three in step.
    pub fn run_command(&mut self, command: Command) {
        match command {
            Command::Help { topic } => match topic {
                Some(topic) => self.show_command_detail(&topic),
                None => self.show_help(),
            },
            Command::Theme { name } => match name {
                Some(name) => self.set_theme_command(&name),
                None => self.begin_theme_preview(),
            },
            Command::Model { name } => self.switch_model_command(&name),
            Command::Clear => self.clear_command(),
            Command::Resume { target } => self.resume_command(target),
            Command::Models => self.list_models_command(),
            Command::Config => self.show_config_command(),
            Command::Set { key, value } => self.set_config_command(&key, &value),
            Command::SetGlobal { key, value } => self.set_global_config_command(&key, &value),
            Command::UnsetGlobal { key } => self.unset_global_config_command(&key),
            Command::Skills { name } => self.skills_command(name.as_deref()),
            Command::Skill { name, args } => self.skill_command(&name, args.as_deref()),
            Command::Mode { name } => self.mode_command(name.as_deref()),
            Command::Permissions { forget } => self.permissions_command(forget.as_deref()),
            Command::Preset { name } => self.preset_command(name.as_deref()),
            Command::Unset { key } => self.unset_config_command(&key),
            Command::Compact => self.compact_command(),
            Command::Exit => self.exit_command(),
            Command::Stop => self.stop_command(),
            Command::Sessions => self.sessions_command(),
            Command::Themes => self.list_themes_command(),
            Command::Verbosity { level } => self.verbosity_command(level),
            Command::Cost => self.cost_command(),
            Command::Copy => self.copy_command(),
            Command::Version => self.version_command(),
        }
    }

    /// Print the command listing into the transcript, grouped by category.
    ///
    /// Reads the same registration table `parse` matches against, so the
    /// listing cannot advertise a command the parser would reject or omit one
    /// it would run — the rows and the vocabulary stay one thing. Commands are
    /// gathered under their category headings in the palette's own order, each
    /// row showing the invocation and its one-line summary.
    fn show_help(&mut self) {
        let now = chrono::Utc::now();
        self.push_message(TuiMessage::System {
            text: "In-session commands — a line starting with / runs here, it is not sent:"
                .to_string(),
            timestamp: now,
        });
        let specs = commands::specs();
        let mut current: Option<&str> = None;
        for spec in specs {
            if current != Some(spec.category) {
                current = Some(spec.category);
                self.push_message(TuiMessage::System {
                    text: format!("{}:", spec.category),
                    timestamp: now,
                });
            }
            let shape = if spec.args.is_empty() {
                format!("/{}", spec.name)
            } else {
                format!("/{} {}", spec.name, spec.args)
            };
            let mut row = format!("  {shape:24} {}", spec.summary);
            if !spec.aliases.is_empty() {
                let alias: Vec<String> = spec.aliases.iter().map(|a| format!("/{a}")).collect();
                row.push_str("  (also ");
                row.push_str(&alias.join(", "));
                row.push(')');
            }
            self.push_message(TuiMessage::System {
                text: row,
                timestamp: now,
            });
        }
        self.push_message(TuiMessage::System {
            text: "Type /help <command> for detail on one; Tab completes a word.".to_string(),
            timestamp: now,
        });
        self.scroll.scroll_to_bottom();
    }

    /// Explain one command in depth, resolving a name or an alias.
    ///
    /// Reads the same table as the palette via [`commands::detail_for`], so an
    /// alias (`/help new`) explains the command it names (`/clear`). An
    /// unknown topic says so and points back at the listing rather than
    /// inventing an explanation.
    fn show_command_detail(&mut self, topic: &str) {
        let now = chrono::Utc::now();
        let Some((view, _matched)) = commands::detail_for(topic) else {
            self.post_notice(format!("no command /{topic} — type /help for the list"));
            return;
        };
        self.push_message(TuiMessage::System {
            text: format!("/{} — {}", view.name, view.summary),
            timestamp: now,
        });
        if !view.usage.is_empty() {
            self.push_message(TuiMessage::System {
                text: format!("  usage: {}", view.usage),
                timestamp: now,
            });
        }
        if !view.aliases.is_empty() {
            let alias: Vec<String> = view.aliases.iter().map(|a| format!("/{a}")).collect();
            self.push_message(TuiMessage::System {
                text: format!("  aliases: {}", alias.join(", ")),
                timestamp: now,
            });
        }
        if !view.detail.is_empty() {
            self.push_message(TuiMessage::System {
                text: format!("  {}", view.detail),
                timestamp: now,
            });
        }
        self.scroll.scroll_to_bottom();
    }

    /// List the configured models, marking the one the loop is running.
    ///
    /// Reads the `[[models]]` profiles so there is a set to point `/model` at.
    /// With none configured the notice says so plainly rather than printing an
    /// empty table, because there is genuinely nothing to list.
    fn list_models_command(&mut self) {
        if self.config.models.is_empty() {
            self.post_notice(
                "no [[models]] configured — /model renames the live model directly".to_string(),
            );
            return;
        }
        let names: Vec<String> = self
            .config
            .models
            .iter()
            .map(|profile| profile.model.clone())
            .collect();
        let running = self
            .config
            .models
            .iter()
            .position(|profile| profile.model == self.config.api.model)
            .unwrap_or(0);
        self.pickers.model_picker = Some(ModelPicker {
            rows: names,
            cursor: running,
        });
    }

    /// List the settable config keys and their values in effect.
    ///
    /// Every row is `key = value` read through [`config_fields`] off the
    /// effective config, with the key's origin marked — `s` when the
    /// session's overlay states it, `f` when a launch flag does, `*` when
    /// the value differs from the default, whose own spelling shows
    /// beside the row — so the survey answers not just "what runs" but
    /// "why". Secret keys are masked everywhere the value could show.
    fn show_config_command(&mut self) {
        let now = chrono::Utc::now();
        self.push_message(TuiMessage::System {
            text: "Configuration in effect  (s = set for this session, f = from a flag, \
                   * = differs from your default):"
                .to_string(),
            timestamp: now,
        });
        for key in config_fields::KEYS {
            let shown = Self::shown_value(key, &self.config);
            let default = Self::shown_value(key, &self.config_state.defaults);
            let session_set = self
                .config_state
                .overlay
                .contains(config_fields::path(key).unwrap_or_default());
            let flag_set = self
                .config_state
                .flags
                .contains(config_fields::path(key).unwrap_or_default());
            let differs = config_fields::get(&self.config_state.defaults, key)
                != config_fields::get(&self.config, key);
            let mut marks = String::new();
            if session_set {
                marks.push('s');
            }
            if flag_set {
                marks.push('f');
            }
            if differs {
                marks.push('*');
            }
            let mark = if marks.is_empty() {
                " ".repeat(3)
            } else {
                format!("{marks:3}")
            };
            self.push_message(TuiMessage::System {
                text: format!("  {mark} {key} = {shown}  (default: {default})"),
                timestamp: now,
            });
        }
        self.push_message(TuiMessage::System {
            text:
                "This session's values ride the session file and a resume keeps them; your defaults \
                   file only changes by /setg or /unsetg. /set <key> <value> · /setg <key> <value> · \
                   /unset <key> · /unsetg <key>."
                    .to_string(),
            timestamp: now,
        });
        self.scroll.scroll_to_bottom();
    }

    /// The value `key` renders as on `config`, masked when secret.
    ///
    /// The survey's one renderer: a secret never shows its value, an
    /// absent optional shows `unset`, and a key that names no settable
    /// value shows nothing — the same shape every row prints.
    fn shown_value(key: &str, config: &DchConfig) -> String {
        match config_fields::get(config, key) {
            Some(value)
                if config_fields::is_secret(key) && !value.is_empty() && value != "unset" =>
            {
                "••••".to_string()
            }
            Some(value) => value,
            None => String::new(),
        }
    }

    /// Override a config value for this session, or say why it cannot be.
    ///
    /// The value lands on the session's own layer — the overlay stored
    /// beside the transcript — and never on the defaults file: making a
    /// value the default is `/setg`'s act, and the notice names it. The
    /// merged document is resolved and run through the loader's own
    /// validation before the overlay stores anything, so a value the
    /// session could never run on is refused with the loader's reason
    /// and nothing changes. `api_key` is refused outright: a
    /// session file is copied and shared more casually than the config
    /// file, so a credential belongs in the defaults file or the
    /// provider's environment variable only.
    ///
    /// How the change lands depends on the key's class: a display value
    /// the panel re-reads applies on the spot; the permission mode moves
    /// through its shared cell the gate re-reads per dispatch; a
    /// construction key rides a live runner rebuild with the conversation
    /// carried; a process key is stored and read when dch starts. The
    /// notice names which of those landed rather than implying a liveness
    /// nothing delivers.
    ///
    /// The operator's own keys
    /// ([`OPERATOR_ONLY`](dch_config::fields::OPERATOR_ONLY)) are not session
    /// settings, and the same rule that refuses them on restore refuses them
    /// here, before the layer stores anything: the credential, the endpoint,
    /// the copy command, the redaction switch, logging and telemetry setup
    /// belong to the defaults file, where every session reads them, and the
    /// notice names `/setg` — the operator's door, which writes that file and
    /// applies a live key at once. A layer never holds what a resume would
    /// cut, so no accepted edit is silently lost on the way back.
    ///
    /// The model is one exception worth naming: the live conversation's model
    /// *can* be moved between turns, but through `/model`, which drives the
    /// running client — so `/set model X` is sugar for `/model X` rather than a
    /// silent config edit that would not reach the loop.
    pub(crate) fn set_config_command(&mut self, key: &str, value: &str) {
        if key == "model" {
            self.switch_model_command(value);
            return;
        }
        let Some(path) = config_fields::path(key) else {
            self.refuse_unknown_setting(key);
            return;
        };
        if config_fields::is_secret(key) {
            self.post_notice(
                "api_key is not a session setting — put it in your defaults file \
                 (/setg api_key …) or the provider's environment variable"
                    .to_string(),
            );
            return;
        }
        if !config_fields::session_may_carry(path) {
            self.post_notice(format!(
                "{key} is the operator's, not a session's — every session reads it from your \
                 defaults file (/setg {key} {value}), which applies it here at once when the \
                 key is live"
            ));
            return;
        }
        let folded = match Self::prepare_value(key, value) {
            Ok(folded) => folded,
            Err(why) => {
                self.post_notice(format!("could not set {key}: {why}"));
                return;
            }
        };
        let parsed = match config_fields::parse_value(&self.config, key, &folded) {
            Ok(parsed) => parsed,
            Err(why) => {
                self.post_notice(format!("could not set {key}: {why}"));
                return;
            }
        };
        let mut candidate = self.config_state.overlay.clone();
        candidate.set(path, parsed);
        let outcome = match self.send_reconfigure(key, candidate, None, None, false) {
            Err(why) => {
                self.post_notice(format!(
                    "could not set {key}: {why} — the session keeps its value"
                ));
                return;
            }
            Ok(outcome) => outcome,
        };
        let flagged = self.config_state.flags.contains(path);
        let flag_note = if flagged {
            " — a launch flag states this key and outranks it this run"
        } else {
            ""
        };
        let shown = Self::shown_value(key, &self.config);
        match config_fields::live(key) {
            Some(config_fields::Live::Display) => {
                self.post_notice(format!(
                    "{key} = {shown} — applied now, for this session{flag_note} \
                     (make it the default: /setg {key} {value})"
                ));
            }
            Some(config_fields::Live::Shared) => {
                self.post_notice(format!(
                    "{key} = {} — applies live, the next tool call runs under it; \
                     this session remembers it{flag_note}",
                    self.config.runner.permission_mode.as_str()
                ));
            }
            Some(config_fields::Live::Rebuild) => {
                // What the notice says is what happened: a loop took the
                // value, or nothing was running and the session stores it.
                let landing = match outcome {
                    ReconfigureOutcome::Sent { .. } => "sent to the running loop",
                    ReconfigureOutcome::NotSent => {
                        "stored with this session; no running loop to \
                                                     take it"
                    }
                };
                self.post_notice(format!(
                    "{key} = {shown} — {landing}, this session keeps it\
                     {flag_note} (make it the default: /setg {key} {value})"
                ));
            }
            _ => {
                self.post_notice(format!(
                    "{key} = {shown} — stored with this session; read when dch starts\
                     {flag_note} (make it the default: /setg {key} {value})"
                ));
            }
        }
    }

    /// Validate and fold a typed value before any layer stores it.
    ///
    /// The theme is the one value the vocabulary cannot check on its own:
    /// the palette registry is the panel's, so the spelling is validated
    /// and folded to the registry key here, before the parse. Every other
    /// value passes through untouched.
    ///
    /// # Errors
    ///
    /// Returns the fold's refusal for a theme spelling no palette
    /// answers to; every other value passes through.
    fn prepare_value(key: &str, value: &str) -> Result<String, String> {
        if key == "theme" {
            config_fields::fold_theme(value)
        } else {
            Ok(value.to_string())
        }
    }

    /// Refuse an unknown key with the surface's own pointers.
    ///
    /// One shape for every value command's miss: the word is said back,
    /// a few of the keys that exist are offered, and `/config` is named
    /// as the full list — a `/set -g …` typed out of habit lands here,
    /// and the `/setg` hint catches it.
    fn refuse_unknown_setting(&mut self, key: &str) {
        let keys: Vec<&str> = config_fields::KEYS.iter().copied().take(8).collect();
        self.post_notice(format!(
            "no such setting: {key} — /config lists them; try one of: {} \
             (a default is /setg <key> <value>)",
            keys.join(", ")
        ));
    }

    /// `/preset` — the permission presets' own door.
    ///
    /// Bare lists the configured presets and marks the live selection; a
    /// name swaps the session's selection. The swap is session state,
    /// like `/mode`: it lands on the session's overlay and, once the loop
    /// has taken it, the shared rules cell — the loop's policy re-reads
    /// the preset join per evaluation — and never reaches the
    /// configuration file, so a resume keeps it while the defaults file
    /// never hears of it. The cells have one writer, the driver's commit,
    /// and follow it rather than the keystroke or the panel's drain of its
    /// verdict: the commit writes the selection and its rules under the
    /// adoption guard as the loop takes the swap, a `/model` committing
    /// between the key and the verdict makes the selection stale — the
    /// driver refuses it, and the gate keeps reading the selection the
    /// driver kept — and a verdict the panel drains later writes nothing,
    /// since its config may by then stand on a session the driver has
    /// already left. The selection also rides the shared preset cell, so
    /// the driver's fresh adoptions — a `/clear`, a healthy resume —
    /// re-seed at the selection in effect, never the boot one. While a
    /// damage verdict stands the commit records the selection and re-seeds
    /// tightened: the config layer stays tightened until `/permissions
    /// repair` re-seeds it as chosen. The keystroke runs under the driver's
    /// adoption guard — the same lock a live adoption holds across its
    /// whole motion, and the one the commit's own damage check and rules
    /// write hold — so its notice reads the damage as the commit will. A
    /// swap no loop took — the driver gone, or none behind this session — is
    /// undone: no verdict can follow a command that never crossed and no
    /// commit will move the cells for it, so the layers go back to the
    /// selection in force and the refusal the send posted stands.
    pub(crate) fn preset_command(&mut self, name: Option<&str>) {
        if let Some(flag_preset) = name.and_then(|_| {
            self.config_state
                .flags
                .get("permissions.preset")
                .and_then(toml::Value::as_str)
        }) {
            self.post_notice(format!(
                "this run launched with --permissions-preset {flag_preset}, which outranks \
                 /preset for the whole process — restart with another flag to move"
            ));
            return;
        }
        let Some(selected) = name else {
            let names: Vec<&str> = self
                .config
                .permissions
                .presets
                .keys()
                .map(String::as_str)
                .collect();
            if names.is_empty() {
                self.post_notice(
                    "no [permissions.presets] configured — add one to the config file".to_string(),
                );
            } else {
                let live = self
                    .config
                    .permissions
                    .preset
                    .as_deref()
                    .unwrap_or("(none)");
                self.post_notice(format!("presets: {} — selected: {live}", names.join(", ")));
            }
            return;
        };
        if !self.config.permissions.presets.contains_key(selected) {
            let names: Vec<&str> = self
                .config
                .permissions
                .presets
                .keys()
                .map(String::as_str)
                .collect();
            let available = if names.is_empty() {
                "(none configured)".to_string()
            } else {
                names.join(", ")
            };
            self.post_notice(format!("no preset {selected:?} — configured: {available}"));
            return;
        }
        let mut candidate = self.config_state.overlay.clone();
        candidate.set(
            "permissions.preset",
            toml::Value::String(selected.to_string()),
        );
        let adoption = self.permission.permission_adoption_guard.clone();
        let _held = adoption.as_ref().map(|guard| {
            guard
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
        });
        let damaged = self.permission.permission_memory.damage_standing();
        if self.state.overlay_generation.load(Ordering::SeqCst)
            != self.config_state.overlay_generation
        {
            self.post_notice(
                "the session is changing under that command — run it again".to_string(),
            );
            return;
        }
        let previous_overlay = self.config_state.overlay.clone();
        let previous_config = self.config.clone();
        let outcome = match self.send_reconfigure("preset", candidate, None, None, false) {
            Ok(outcome) => outcome,
            Err(why) => {
                self.post_notice(format!(
                    "preset {selected:?} not adopted — the layers no longer resolve ({why})"
                ));
                return;
            }
        };
        if outcome == ReconfigureOutcome::NotSent {
            self.config_state.overlay = previous_overlay;
            self.config = previous_config;
            return;
        }
        if self.permission.permission_config_rules_cell.is_none() {
            self.post_notice("the loop adopts the selection on its next rebuild".to_string());
        }
        if damaged {
            self.post_notice(format!(
                "preset {selected:?} selected — its rules wait for /permissions repair"
            ));
            return;
        }
        self.post_notice(format!(
            "preset {selected:?} selected — its rules join the config layer as the loop takes \
             it, and this \
             session keeps it"
        ));
    }

    /// `/mode` — the permission mode's own short door.
    ///
    /// Bare names the mode in effect and the spellings it takes; a
    /// value rides the value-setting path — validation, the session's
    /// own layer — and then moves live: the shared cell the gate
    /// re-reads per dispatch flips on the spot, so even mid-run the
    /// next tool call runs under the new mode. The mode is session
    /// state: it rides the session file, and the defaults file never
    /// hears of it. A rebuild that cannot stand hands the old mode
    /// back to the cell — the driver writes that direction — and the
    /// notice names the mode kept.
    fn mode_command(&mut self, name: Option<&str>) {
        match name {
            Some(value) => self.set_config_command("permission_mode", value),
            None => self.post_notice(format!(
                "mode is {} — /mode <auto|read_only|interactive>",
                self.config.runner.permission_mode.as_str()
            )),
        }
    }

    /// Install the defaults the session resolves against.
    ///
    /// The host's wiring: the config as the file (or the built-in
    /// defaults) stated it, before any flag or session layer ran. The
    /// session follows it for every key its overlay does not state,
    /// `/config` reads it for the default column, and `/unset` returns
    /// a key to it.
    pub fn set_config_defaults(&mut self, defaults: DchConfig) {
        self.config_state.defaults = defaults;
    }

    /// Hand the panel the saved-session history cell.
    ///
    /// The host's wiring: one cell shared with the transcript's save
    /// lane. Every prompt the panel sends is recorded here before it
    /// queues; a resume seeds it and a `/clear` empties it with the
    /// conversation.
    pub fn set_composer_history(&mut self, history: crate::input::ComposerHistory) {
        self.composer_history = Some(history);
    }

    /// Seed the composer's recall list from a session's saved history.
    ///
    /// A launch resume's seed: the adopted session's own prompts,
    /// oldest first, become what Up recalls before anything runs.
    pub fn seed_composer_history(&mut self, entries: Vec<String>) {
        self.composer.input.set_history(entries);
    }

    /// Install the launch flags' layer.
    ///
    /// The host's wiring: the per-run statements the flags made, as the
    /// sparse layer that outranks the session overlay in the resolution.
    /// They are this run's words — nothing session-scoped writes them,
    /// and a `/clear`'d session still runs under them.
    pub fn set_config_flags(&mut self, flags: dch_config::SessionOverlay) {
        self.config_state.flags = flags;
    }

    /// Install the session's starting overlay.
    ///
    /// The host's wiring for a resume: the adopted session's own
    /// choices, seeded with the mirrors its envelope recorded. A fresh
    /// session starts with none, and a `/clear` drops it.
    pub fn set_session_overlay(&mut self, overlay: dch_config::SessionOverlay) {
        self.config_state.overlay = overlay;
    }

    /// Point the default-changing commands at the file to edit.
    ///
    /// The host's wiring: the file the defaults were loaded from — the
    /// exact path `/setg` and `/unsetg` edit in place — beside the
    /// directory a no-source load scanned, so a first default lands in
    /// the canonical `config.toml`. `None` (a bare test app) refuses
    /// the commands with a notice rather than writing anywhere.
    pub fn set_defaults_target(&mut self, target: Option<DefaultsTarget>) {
        self.config_state.defaults_target = target;
    }

    /// Re-resolve the session on a changed overlay, and tell the driver.
    ///
    /// The one throat every layer change swallows: `overlay` is the
    /// session's layer as the command would leave it, and the effective
    /// config is resolved from it and the other two layers exactly once —
    /// the overlay is committed only once the resolution stands, so a
    /// refusal changes nothing. Display keys are applied to the panel, the
    /// mode cell follows the mode key, and the driver is sent the
    /// session's authoritative overlay — dated with the driver-side
    /// changes the panel has applied, so the driver can tell it from a
    /// snapshot that predates one — with a rebuild asked for exactly when
    /// the key's class needs the loop rebuilt. Defaults a default-changing
    /// command landed commit only once the resolution against them stands,
    /// so the panel never holds a file the driver's layers refuse. A
    /// defaults file is read back whole, so a `/setg` applies every field
    /// the reload moved — the keyed one and any the user edited by hand
    /// since the launch — each by its own class: the display keys land on
    /// the panel, and a construction field moved beside the keyed write
    /// asks for the rebuild the keyed write alone would not. The mode key
    /// is the one exception to a single command: the cell moves on the
    /// spot and the loop rebuilds under the mode through the mode command,
    /// and when a default was written the adoption — the new defaults and
    /// their hash, no rebuild — is sent ahead of that command, so the
    /// driver's layers and the saver's hash follow the file too.
    ///
    /// The answer says whether the command crossed to a loop and whether it
    /// asked for a rebuild, so a caller's notice never says a value was sent
    /// when nothing was there to take it.
    ///
    /// # Errors
    ///
    /// The resolution's own refusal — a relation the layers break. Nothing
    /// is committed and nothing is sent; the caller words it for its
    /// command.
    fn send_reconfigure(
        &mut self,
        key: &str,
        overlay: dch_config::SessionOverlay,
        defaults: Option<DchConfig>,
        defaults_hash: Option<u64>,
        written: bool,
    ) -> Result<ReconfigureOutcome, dch_config::DchConfigError> {
        let reload = defaults.is_some();
        let layer_defaults = defaults.as_ref().unwrap_or(&self.config_state.defaults);
        let effective = dch_config::resolve(layer_defaults, &overlay, &self.config_state.flags)?;
        let previous = std::mem::replace(&mut self.config, effective);
        if let Some(new_defaults) = &defaults {
            self.config_state.defaults = new_defaults.clone();
        }
        self.config_state.overlay = overlay;
        let moved: Vec<&str> = if reload {
            config_fields::KEYS
                .iter()
                .copied()
                .filter(|path| {
                    config_fields::get(&previous, path) != config_fields::get(&self.config, path)
                })
                .collect()
        } else {
            vec![key]
        };
        for path in &moved {
            self.apply_live_config(path);
        }
        let rebuild = moved.iter().any(|path| {
            matches!(
                config_fields::live(path),
                Some(config_fields::Live::Rebuild)
            )
        }) || (reload
            && config_fields::runner_inputs_differ(&previous, &self.config));
        if moved.contains(&"permission_mode") {
            let sent = self.move_permission_mode_live(
                defaults.map(Box::new),
                defaults_hash,
                written,
                !reload,
            );
            return Ok(if sent {
                ReconfigureOutcome::Sent { rebuild: true }
            } else {
                ReconfigureOutcome::NotSent
            });
        }
        let sent = self.send_command(SessionCommand::Reconfigure {
            overlay: self.config_state.overlay.clone(),
            defaults: defaults.map(Box::new),
            defaults_hash,
            defaults_written: written,
            rebuild,
            generation: self.config_state.overlay_generation,
        });
        Ok(if sent {
            ReconfigureOutcome::Sent { rebuild }
        } else {
            ReconfigureOutcome::NotSent
        })
    }

    /// Say that a written default is not one this session's layers resolve against.
    ///
    /// The `/setg` and `/unsetg` refusal: the file has changed by then, so
    /// the notice names that beside the session's standing values.
    fn defaults_written_but_session_kept(&mut self, why: &dch_config::DchConfigError) {
        self.post_notice(format!(
            "the default was written to the defaults file, but the session keeps its values — \
             the layers no longer resolve ({why})"
        ));
    }

    /// Say that a default the file never carried is still not one this session's layers resolve against.
    ///
    /// The `/unsetg` refusal on a file the command left as it stood: the
    /// key was absent, so nothing was written, and the notice says only
    /// that the session keeps its values against the file's own defaults.
    fn defaults_unchanged_but_session_kept(&mut self, key: &str, why: &dch_config::DchConfigError) {
        self.post_notice(format!(
            "{key} has no default in your file to drop; the file is unchanged, and this session \
             keeps its values — the layers no longer resolve ({why})"
        ));
    }

    /// Drop the session override on `key`, back to the default.
    ///
    /// The key leaves the session's overlay, and the effective config is
    /// recomputed from the layers that remain — so the value returns to
    /// exactly what the defaults (or a launch flag) spell, applied to the
    /// running session exactly as the `/set` was. Nothing touches the
    /// config file. A key with no standing override says so rather than
    /// rewriting anything, and a drop the merged document would refuse —
    /// the defaults' other side of a relation, say — is refused with the
    /// loader's reason and changes nothing.
    fn unset_config_command(&mut self, key: &str) {
        let Some(path) = config_fields::path(key) else {
            self.refuse_unknown_setting(key);
            return;
        };
        if !self.config_state.overlay.contains(path) {
            self.post_notice(format!("{key} has no session override to undo"));
            return;
        }
        let mut candidate = self.config_state.overlay.clone();
        candidate.remove(path);
        if let Err(why) = self.send_reconfigure(key, candidate, None, None, false) {
            self.post_notice(format!(
                "could not unset {key}: {why} — the override stands"
            ));
            return;
        }
        let shown = Self::shown_value(key, &self.config);
        let scope = if self.config_state.flags.contains(path) {
            "the launch flag's value"
        } else {
            "your default"
        };
        self.post_notice(format!("{key} restored to {shown} — {scope}"));
    }

    /// Make a configuration value the default, in the defaults file.
    ///
    /// The value parses exactly as `/set` parses it — the theme folded
    /// through the panel's own registry — and the defaults file is edited
    /// one key in place, re-read at the moment of the write, validated
    /// whole before anything lands, and written atomically and
    /// owner-only. On success the session resolves against the new
    /// defaults: a key the overlay never stated picks the default up at
    /// once (display keys on the spot, construction keys through the
    /// rebuild), and a key the session did override keeps its own value,
    /// which the notice names. A key nothing running reads — logging and
    /// terminal setup the process owns — is stored for the next launch,
    /// and the notice says that rather than implying this session moved. A
    /// refusal — the file does not parse, the edited document fails
    /// validation — changes nothing anywhere and says so.
    fn set_global_config_command(&mut self, key: &str, value: &str) {
        let Some(path) = config_fields::path(key) else {
            self.refuse_unknown_setting(key);
            return;
        };
        let folded = match Self::prepare_value(key, value) {
            Ok(folded) => folded,
            Err(why) => {
                self.post_notice(format!("could not set the default {key}: {why}"));
                return;
            }
        };
        // The value is read against the defaults the file carries, not
        // the session's effective config: a relation the two differ on —
        // a `/set` that moved one side — is the file's to hold, and a
        // refusal naming the session's figure would blame a value the
        // write never touches. The pair of limits is left to the document
        // itself, which may have been edited by hand since the session
        // loaded its defaults: the whole file is validated under the lock
        // at write time, and that refusal names the field. The closed
        // model set is the file's own check at write time, so an entry
        // added to the file since the launch is one the default may name.
        let parsed = match config_fields::parse_value_deferring_relations(
            &self.config_state.defaults,
            key,
            &folded,
        ) {
            Ok(parsed) => parsed,
            Err(why) => {
                self.post_notice(format!("could not set the default {key}: {why}"));
                return;
            }
        };
        let Some(target) = self.config_state.defaults_target.clone() else {
            self.post_notice(
                "no defaults file is wired for this session — a default is written to \
                 the file dch loaded at startup"
                    .to_string(),
            );
            return;
        };
        match dch_config::set_default(target.source.as_deref(), &target.dir, path, &parsed) {
            Ok(written) => {
                let shown = Self::shown_value(key, &self.config);
                let echoed = if config_fields::is_secret(key) {
                    "••••".to_string()
                } else {
                    value.to_string()
                };
                let kept = self.config_state.overlay.contains(path);
                let flagged = self.config_state.flags.contains(path);
                let outcome = match self.send_reconfigure(
                    key,
                    self.config_state.overlay.clone(),
                    Some(written.config),
                    Some(written.defaults_hash),
                    true,
                ) {
                    Ok(outcome) => outcome,
                    Err(why) => {
                        self.defaults_written_but_session_kept(&why);
                        return;
                    }
                };
                if flagged {
                    self.post_notice(format!(
                        "{key} = {echoed} — now your default; this session keeps the launch \
                         flag's value"
                    ));
                } else if kept {
                    self.post_notice(format!(
                        "{key} = {echoed} — now your default; this session keeps its own {shown}"
                    ));
                } else if config_fields::live(key) == Some(config_fields::Live::NextLaunch) {
                    self.post_notice(format!(
                        "{key} = {echoed} — now your default; dch reads it at the next launch"
                    ));
                } else {
                    // A key the loop must rebuild on is not followed until the
                    // build stands: the driver's own notice says what a failed
                    // rebuild left the session on.
                    let follows = match outcome {
                        ReconfigureOutcome::Sent { rebuild: true } => {
                            "the loop rebuilds on it first — a rebuild that fails keeps this \
                             session's values"
                        }
                        ReconfigureOutcome::Sent { rebuild: false }
                        | ReconfigureOutcome::NotSent => "this session follows it",
                    };
                    self.post_notice(format!("{key} = {echoed} — now your default; {follows}"));
                }
            }
            Err(why) => {
                self.post_notice(format!(
                    "could not set the default {key}: {why} — the file is untouched"
                ));
            }
        }
    }

    /// Drop a default from the defaults file, back to the value that
    /// stands without it.
    ///
    /// The key is removed from the file the session loaded, in place and
    /// atomically; a key the file never carried changes nothing and says
    /// so, rather than rewriting the file for a no-op. On a real drop the
    /// session resolves against the file as it now stands: a key the
    /// overlay or a launch flag states keeps that value, and any other
    /// falls to what the file selects without the key — the built-in
    /// default, or for the model the entry the file now runs. A key
    /// nothing running reads is the next launch's, and the notice names
    /// the default dch reads then rather than calling it the one in
    /// effect now — on the reconciliation path too, where the file never
    /// carried the key and the session alone adopts the file's defaults.
    fn unset_global_config_command(&mut self, key: &str) {
        let Some(path) = config_fields::path(key) else {
            self.refuse_unknown_setting(key);
            return;
        };
        let Some(target) = self.config_state.defaults_target.clone() else {
            self.post_notice(
                "no defaults file is wired for this session — a default is dropped from \
                 the file dch loaded at startup"
                    .to_string(),
            );
            return;
        };
        match dch_config::remove_default(target.source.as_deref(), &target.dir, path) {
            Ok((written, removed)) => {
                let differs = toml::Value::try_from(&self.config_state.defaults)
                    .ok()
                    .zip(toml::Value::try_from(&written.config).ok())
                    .is_some_and(|(live, file)| live != file);
                if !removed && !differs {
                    self.post_notice(format!("{key} has no default in your file to drop"));
                    return;
                }
                let before = (!removed).then(|| Self::shown_value(key, &self.config));
                let outcome = match self.send_reconfigure(
                    key,
                    self.config_state.overlay.clone(),
                    Some(written.config),
                    Some(written.defaults_hash),
                    removed,
                ) {
                    Ok(outcome) => outcome,
                    Err(why) => {
                        if removed {
                            self.defaults_written_but_session_kept(&why);
                        } else {
                            self.defaults_unchanged_but_session_kept(key, &why);
                        }
                        return;
                    }
                };
                if !removed {
                    let prefix = format!(
                        "{key} has no default in your file to drop — nothing was written; the \
                         file was reloaded as it stands"
                    );
                    let shown = Self::shown_value(key, &self.config);
                    let moved = match before.as_deref() {
                        Some(before) if before != shown => {
                            format!("; reloading it moved {key} from {before} to {shown}")
                        }
                        _ => String::new(),
                    };
                    if self.config_state.flags.contains(path) {
                        self.post_notice(format!(
                            "{prefix}{moved}; this session keeps the launch flag's value"
                        ));
                    } else if self.config_state.overlay.contains(path) {
                        self.post_notice(format!(
                            "{prefix}{moved}; this session keeps its own {shown}"
                        ));
                    } else if config_fields::live(key) == Some(config_fields::Live::NextLaunch) {
                        let moved_default = match before.as_deref() {
                            Some(before) if before != shown => {
                                format!("; the default moved from {before} to {shown}")
                            }
                            _ => String::new(),
                        };
                        self.post_notice(format!(
                            "{prefix}{moved_default}; the next launch reads the file as it stands"
                        ));
                    } else {
                        let follows = match outcome {
                            ReconfigureOutcome::Sent { rebuild: true } => {
                                "this session follows the file once the loop rebuilds on it — \
                                 a rebuild that fails keeps this session's values"
                            }
                            ReconfigureOutcome::Sent { rebuild: false }
                            | ReconfigureOutcome::NotSent => {
                                "this session follows the file as it stands"
                            }
                        };
                        self.post_notice(format!("{prefix}{moved}; {follows}"));
                    }
                    return;
                }
                let shown = Self::shown_value(key, &self.config);
                if self.config_state.flags.contains(path) {
                    self.post_notice(format!(
                        "{key} dropped — this session keeps the launch flag's value (put \
                         it back with /setg {key} <value>)"
                    ));
                } else if self.config_state.overlay.contains(path) {
                    self.post_notice(format!(
                        "{key} dropped — this session keeps its own {shown} (put it back \
                         with /setg {key} <value>)"
                    ));
                } else if config_fields::live(key) == Some(config_fields::Live::NextLaunch) {
                    self.post_notice(format!(
                        "{key} dropped — {shown} is the default dch reads at the next launch \
                         (put it back with /setg {key} <value>)"
                    ));
                } else {
                    let in_effect = match outcome {
                        ReconfigureOutcome::Sent { rebuild: true } => format!(
                            "{shown} is the default in effect once the loop rebuilds on it — \
                             a rebuild that fails keeps this session's values"
                        ),
                        ReconfigureOutcome::Sent { rebuild: false }
                        | ReconfigureOutcome::NotSent => {
                            format!("{shown} is the default in effect now")
                        }
                    };
                    self.post_notice(format!(
                        "{key} dropped — {in_effect} (put it back with /setg {key} <value>)"
                    ));
                }
            }
            Err(why) => {
                self.post_notice(format!(
                    "could not drop the default {key}: {why} — the file is untouched"
                ));
            }
        }
    }

    /// Push a just-changed value into whatever panel state reads it live.
    ///
    /// Only display-classed values have panel state to refresh: the
    /// theme, the verbosity, and the diff layout have handlers that
    /// re-bake the caches exactly as the interactive controls would;
    /// the strip's position and style copy into the display state and
    /// the copy command rewires the selection copier on the spot; caret
    /// display and path style are read from the config every frame, so
    /// they need no arm and take effect at once; every other key falls
    /// through untouched, its effect waiting on the next start.
    pub(crate) fn apply_live_config(&mut self, key: &str) {
        match key {
            "theme" => {
                if let Some(theme) = Theme::by_name(&self.config.display.theme) {
                    self.land_theme_change(theme);
                }
            }
            "verbosity" => {
                let verbosity = self.config.display.verbosity;
                self.set_verbosity(verbosity);
            }
            "diff_layout" | "diff_palette" => {
                self.invalidate_conversation_renders(BakeCause::Diff);
            }
            "strip_position" => {
                self.display.strip_position = self.config.display.strip_position;
            }
            "strip_style" => {
                self.display.strip_style = self.config.display.strip_style;
            }
            "copy_command" => {
                let copy_command = self.config.display.copy_command.clone();
                let wake = Arc::clone(&self.state.render_notify);
                let copier = CopyState::copier(
                    &self.copy.transports,
                    copy_command,
                    &self.copy.copy_outcomes,
                    &self.copy.copy_attempts,
                    wake,
                );
                self.set_selection_copier(copier);
            }
            _ => {}
        }
    }

    /// Build every copy's transports through `factory`.
    ///
    /// The pin's entrance to the copier's chain: the factory replaces the
    /// environment's, and the current copier is rebuilt over it at once, so
    /// the very next copy — and every one a later `/set copy_command` or
    /// verdict rebuilds — goes through the factory's chain.
    #[cfg(test)]
    pub(in crate::app) fn set_transport_factory(&mut self, factory: TransportFactory) {
        self.copy.transports = factory;
        self.apply_live_config("copy_command");
    }

    /// Push every display-classed value into the panel state that reads
    /// it live, for a change that moved several keys or none by name.
    ///
    /// The refresh a live resume and a driver rollback need: the
    /// resolved config is the truth, and each key's own handler runs. The
    /// theme, the verbosity, and the strip are re-applied only when the
    /// resolved value differs from what the panel shows, because those
    /// handlers invalidate caches and the theme's handler may ask about
    /// the terminal. The diff layout and the copier are re-armed whatever
    /// the change; caret display and path style need nothing, being read
    /// from the config every frame.
    pub(crate) fn apply_display_state(&mut self) {
        let theme_moved = Theme::by_name(&self.config.display.theme)
            .is_some_and(|theme| theme.name != self.theme.name);
        if theme_moved {
            self.apply_live_config("theme");
        }
        if self.display.verbosity != self.config.display.verbosity {
            self.apply_live_config("verbosity");
        }
        if self.display.strip_position != self.config.display.strip_position {
            self.apply_live_config("strip_position");
        }
        if self.display.strip_style != self.config.display.strip_style {
            self.apply_live_config("strip_style");
        }
        self.apply_live_config("diff_layout");
        self.apply_live_config("copy_command");
    }

    /// Count a change the driver made to the overlay on its own, now
    /// that the panel has applied it.
    ///
    /// Called for each model or provider verdict the panel takes in — the
    /// changes whose verdict carries no figure of the driver's own, where a
    /// `SessionId`'s and a `Resumed`'s carry it and are applied as they
    /// stand. The driver counts every one of them in
    /// [`overlay_generation`](crate::observer::TuiObserverState::overlay_generation);
    /// the next `Reconfigure` carries the panel's count, which the driver
    /// compares against its own to tell a snapshot built before one of
    /// these changes from one built after it.
    pub(crate) fn count_driver_overlay_change(&mut self) {
        self.config_state.overlay_generation =
            self.config_state.overlay_generation.saturating_add(1);
    }

    /// Send the driver a live resume: swap the conversation to a saved
    /// session.
    ///
    /// The display's part is the shape check and the send: a target that
    /// is not a session id is refused here — the driver's load keys on
    /// the id alone — and a well-formed one travels to the driver, which
    /// loads the session, rebuilds the loop on its history, and moves
    /// the save target onto its file. What the screen shows comes back
    /// over the session channel, seeded from the loaded transcript.
    /// The send is refused while a run holds the agent, like every
    /// conversation-moving command, and while another session change is
    /// pending: two transitions keyed before either verdict would replace
    /// the recall lists twice over and lose the prompt keyed behind the
    /// first. Only a send the driver took moves the panel: the waiting
    /// prompts then drop — they belong to the conversation being left, and
    /// a claim the driver already took must not race the resumed
    /// session's first turn — and the prompts keyed behind the command
    /// are kept aside for the resumed session's recall until the verdict
    /// lands. A refused send leaves the queue, the pending state and the
    /// refusal it posted exactly as they stand.
    fn resume_command(&mut self, target: Option<String>) {
        let Some(id) = target else {
            self.post_notice("which session? /resume <id> — the id is printed on exit".to_string());
            return;
        };
        if uuid::Uuid::parse_str(&id).is_err() {
            self.post_notice(format!(
                "{id} is not a session id — /resume takes the id dch --resume prints"
            ));
            return;
        }
        if self.state.agent_running.load(Ordering::SeqCst) {
            self.post_notice(
                "commands run between turns — wait for the current run to finish".to_string(),
            );
            return;
        }
        if self.pending_clear || self.pending_resume {
            self.post_notice("a session change is pending — wait for it to land".to_string());
            return;
        }
        if !self.send_command(SessionCommand::Resume { id }) {
            return;
        }
        self.queue.handed = None;
        self.state
            .queued
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clear();
        self.pending_resume = true;
        self.pending_fresh_recall.clear();
        self.post_notice("resuming the session…".to_string());
    }

    /// Send the driver a manual compaction pass, between turns.
    ///
    /// The engine's own context manager folds the committed history the
    /// same way its automatic passes do; the next turn continues from
    /// the folded context, and the driver's notice carries the token
    /// figures the pass measured. The folded history is also published
    /// to the machine snapshot, so a session that ends before its next
    /// run resumes from the compacted context. Nothing is sent to the
    /// model — an unknown slash line is never a prompt.
    fn compact_command(&mut self) {
        if self.state.agent_running.load(Ordering::SeqCst) {
            self.post_notice(
                "commands run between turns — wait for the current run to finish".to_string(),
            );
            return;
        }
        let compactions = u32::try_from(
            self.conversation
                .iter()
                .filter(|message| matches!(message, TuiMessage::Compacted { .. }))
                .count(),
        )
        .unwrap_or(u32::MAX);
        self.send_command(SessionCommand::Compact { compactions });
    }

    /// Quit the session and leave the terminal, cleanly.
    ///
    /// The explicit-intent path through the exit contract: the same sequence
    /// the confirmed `Ctrl+C` press runs — raise the shared shutdown flag so
    /// the driver refuses anything still queued, cancel a run in flight if one
    /// is going, then ask the frame loop to stop. There is no second press to
    /// wait for: typing the command is itself the confirmation. The notice
    /// says which exit it is, truthfully in every state: a conversation that
    /// holds a prompt opened a session and is saved on the way out; one that
    /// holds none opened nothing here, while the store's own sessions — a
    /// cleared conversation, an earlier one — stand as they were saved.
    fn exit_command(&mut self) {
        self.exit
            .shutdown_flag
            .store(true, std::sync::atomic::Ordering::SeqCst);
        self.drain_shared_state();
        self.snapshot_exit_state_before_cancel();
        self.cancel_run_in_flight();
        self.quit.requested = true;
        if self
            .conversation
            .iter()
            .any(|message| matches!(message, TuiMessage::User { .. }))
        {
            self.post_notice("exiting — the session is saved".to_string());
        } else {
            self.post_notice(
                "exiting — no prompt was sent; sessions already in the store stand as saved"
                    .to_string(),
            );
        }
    }

    /// Stop the run in flight without leaving the session.
    ///
    /// Cancels the current run through the same canceller `Ctrl+C` uses, so the
    /// turn ends as an ordinary cancellation (its hook persists what landed) —
    /// but unlike `/exit` the shutdown flag stays down, so the session and its
    /// queue keep going. A plain notice when no run is in flight.
    fn stop_command(&mut self) {
        if self.cancel_run_in_flight() {
            self.post_notice("stopped the current run — the session continues".to_string());
        } else {
            self.post_notice("nothing is running to stop".to_string());
        }
    }

    /// Open the saved-session picker on a catalog the driver listed.
    ///
    /// The `/sessions` answer's display half: an empty catalog says so
    /// on the notice row — the user asked and deserves a reply, not a
    /// silently blank screen — while anything else seats the cursor on
    /// the newest conversation.
    pub(crate) fn open_session_picker(&mut self, rows: Vec<SessionPick>) {
        if rows.is_empty() {
            self.post_notice(
                "no saved sessions yet — one is saved when its first prompt is sent".to_string(),
            );
            return;
        }
        self.pickers.session_picker = Some(SessionPicker { rows, cursor: 0 });
    }

    /// Ask the driver for the saved-session catalog.
    ///
    /// The display's `/sessions` half is the ask: the sessions root
    /// lives on the driver's side of the crate boundary, so the list
    /// travels as a command and the catalog comes back as an update
    /// that opens the picker. The ask itself posts nothing — the
    /// picker's arrival is the answer. Refused while a run holds the
    /// agent, like every conversation-moving command.
    fn sessions_command(&mut self) {
        if self.state.agent_running.load(Ordering::SeqCst) {
            self.post_notice(
                "commands run between turns — wait for the current run to finish".to_string(),
            );
            return;
        }
        self.send_command(SessionCommand::ListSessions);
    }

    /// List every compiled-in theme, marking the live one.
    ///
    /// Reads the same constructor table `/theme` steps and `/theme <name>` sets
    /// through, so the list is exactly the set that resolves. The running
    /// palette is starred; the closing line says how to move.
    fn list_themes_command(&mut self) {
        let now = chrono::Utc::now();
        let current = self.theme.name;
        let keys = Theme::command_names();
        self.push_message(TuiMessage::System {
            text: format!("Themes (* marks the live one, {current}):"),
            timestamp: now,
        });
        for key in keys {
            let live = Theme::by_name(key).is_some_and(|theme| theme.name == current);
            let mark = if live { "*" } else { " " };
            self.push_message(TuiMessage::System {
                text: format!("  {mark} {key}"),
                timestamp: now,
            });
        }
        self.push_message(TuiMessage::System {
            text: "Step through them live with /theme; set one with /theme <name>.".to_string(),
            timestamp: now,
        });
        self.scroll.scroll_to_bottom();
    }

    /// Set or report the display verbosity.
    ///
    /// With a level, routes through the same value-setting path as
    /// `/set verbosity` — validating, storing the session's own choice
    /// on the overlay, and applying to the display at once. Without one, it just
    /// reports the current level so the user knows the word to pass.
    fn verbosity_command(&mut self, level: Option<String>) {
        match level {
            None => self.post_notice(format!(
                "verbosity is {:?} — /verbosity quiet|normal|verbose",
                self.display.verbosity
            )),
            Some(level) => self.set_config_command("verbosity", &level),
        }
    }

    /// Report the context fill and this session's token totals.
    ///
    /// Reads the same snapshot the context bar draws from (how full the model's
    /// window is) plus the token tallies the loop keeps, so the number on the
    /// bar and the number here agree. Read-only; nothing is sent.
    pub(crate) fn cost_command(&mut self) {
        let now = chrono::Utc::now();
        let (used, window) = self.context_snapshot();
        let percent = if window == 0 {
            0
        } else {
            used.saturating_mul(100)
                .saturating_add(window.saturating_div(2))
                .checked_div(window)
                .unwrap_or(0)
        };
        let (input, output, total_in, total_out) = {
            let counts = self
                .state
                .tokens
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            (
                counts.input,
                counts.output,
                counts.cumulative_input,
                counts.cumulative_output,
            )
        };
        self.push_message(TuiMessage::System {
            text: format!("Context: {used} of {window} tokens used ({percent}% full)."),
            timestamp: now,
        });
        self.push_message(TuiMessage::System {
            text: format!(
                "  last turn: {input} in / {output} out · session total: {total_in} in / {total_out} out"
            ),
            timestamp: now,
        });
        self.scroll.scroll_to_bottom();
    }

    /// Print the running build's version.
    ///
    /// The compiled-in `CARGO_PKG_VERSION` beside the binary's name —
    /// the figure a bug report names, with nothing else riding along.
    fn version_command(&mut self) {
        let now = chrono::Utc::now();
        self.push_message(TuiMessage::System {
            text: format!("dch {}", env!("CARGO_PKG_VERSION")),
            timestamp: now,
        });
        self.scroll.scroll_to_bottom();
    }

    /// Swap the palette for a live preview, parking its terminal
    /// writes for the flush.
    ///
    /// The browsing half of a theme switch: the palette field swaps and
    /// the render caches invalidate — the next frame paints in the new
    /// colors — and the canvas and cursor tint the preview owes are
    /// parked on [`ThemeBrowse::pending_theme_osc`] for the render
    /// flush, which writes them, on a terminal that took the canvas,
    /// inside the same synchronized-output burst that carries the
    /// re-styled cells. No terminal query runs and nothing persists
    /// until the user commits (Enter submits the command, or the bare
    /// `/theme` settles), at which point
    /// [`land_theme_change`](Self::land_theme_change) performs the
    /// full landing. A browse that ends without a commit — Esc, or the
    /// composer drifting off the candidates — parks the restored
    /// palette's pair the same way, so the terminal follows the preview
    /// and comes back with it. Browsing stays instant this way:
    /// stepping through ten themes costs ten cache invalidations, not
    /// ten terminal round-trips.
    ///
    /// A session whose terminal has not proven it takes the canvas
    /// previews the palette in its deferred form — the same adaptation
    /// the startup applied — because that is the only form the next
    /// frame can honestly paint: the palette's near-canvas
    /// foregrounds were chosen against the theme's own canvas and can
    /// be invisible on a terminal keeping its own scheme, so the
    /// unadapted preview would misrepresent what a commit can land.
    pub(crate) fn preview_theme(&mut self, theme: Theme) {
        let theme = if crate::terminal::write_only_warranted(theme.ui.background) {
            theme
        } else {
            theme.deferred_to_terminal()
        };
        let displaced = self.swap_theme(theme);
        self.browse.theme_before_browse.get_or_insert(displaced);
        self.browse.pending_theme_osc = Some((self.theme.ui.background, self.theme.ui.primary));
    }

    /// Land `theme` on every surface the session already painted.
    ///
    /// The startup sequence, replayed on every switch. The background
    /// override lands in two tiers: a terminal the session has already
    /// captured takes a plain write — no query, no reader to park —
    /// and a terminal the session has never asked is asked exactly
    /// once, with the event reader parked through the quiesce
    /// handshake so the reply cannot be stolen into the composer as
    /// keystrokes. A terminal that was asked and stayed silent is
    /// never asked again; its palettes defer to the terminal's own
    /// scheme for the session's life, exactly as they did at startup.
    /// The cursor rides the canvas: tinted to the theme's accent where
    /// the override lands, returned to the terminal's own where the
    /// palette goes paintless. Both writes are deferred to the render
    /// flush — the same burst that carries the re-styled cells — so a
    /// committed switch lands in one visible step, never a canvas that
    /// flips a beat ahead of the text under it; the ask tier captures
    /// its answer mid-press, and the write that answer warrants rides
    /// that same flush rather than leaving at the question's moment.
    /// The invalidation
    /// regenerates every styled line — the settled bake, the merged
    /// cache the frames serve, and the live lane's streaming rows —
    /// under the new palette rather than serving the old colors from
    /// cache.
    fn land_theme_change(&mut self, theme: Theme) {
        let landed = if crate::terminal::write_only_warranted(theme.ui.background) {
            true
        } else {
            self.ask_background_once(theme.ui.background, false)
        };
        let theme = if landed {
            theme
        } else {
            theme.deferred_to_terminal()
        };
        self.swap_theme(theme);
        self.browse.pending_theme_osc = Some((self.theme.ui.background, self.theme.ui.primary));
    }

    /// Change the live theme by name, keeping the current one on a miss.
    ///
    /// Resolves through [`Theme::by_name`], so the display spelling and the
    /// lowercase key reach the same palette however they are typed; rendering
    /// reads the theme field every frame, so a swap shows on the next draw.
    fn set_theme_command(&mut self, name: &str) {
        self.browse.theme_before_browse = None;
        match config_fields::fold_theme(name) {
            Ok(key) => {
                if Theme::by_name(&key).is_none() {
                    self.post_notice(format!("unknown theme '{name}'"));
                    return;
                }
                let mut candidate = self.config_state.overlay.clone();
                candidate.set("display.theme", toml::Value::String(key.clone()));
                let flagged = self.config_state.flags.contains("display.theme");
                if let Err(why) = self.send_reconfigure("theme", candidate, None, None, false) {
                    self.post_notice(format!("could not set the theme: {why}"));
                    return;
                }
                if flagged {
                    self.post_notice(format!(
                        "theme {key} — stored with this session; a launch flag states the \
                         theme and outranks it this run (make it the default: /setg theme {key})"
                    ));
                } else {
                    self.post_notice(format!(
                        "theme {key} — applied now, for this session (make it the default: \
                         /setg theme {key})"
                    ));
                }
            }
            Err(why) => self.post_notice(why),
        }
    }

    /// Step to the next theme as a live preview.
    ///
    /// A bare `/theme` advances the panel to the next palette in registry
    /// order; the change shows on the next draw because rendering reads the
    /// theme field each frame. Repeating the command walks the whole set and
    /// wraps, so `/theme` acts as its own cycle — whichever theme is showing
    /// when you stop is the one this session keeps; the next launch opens
    /// the file's theme again, so a palette meant to stay is set with
    /// `/theme <name>` or `/set theme`. This is deliberately stateless:
    /// there is no half-applied preview to cancel with an unrelated
    /// keystroke, and no committed palette to fall back to.
    fn begin_theme_preview(&mut self) {
        self.browse.theme_before_browse = None;
        let names = Theme::names();
        let Some(current) = names.iter().position(|name| *name == self.theme.name) else {
            self.post_notice(format!(
                "theme '{}' is not in the built-in set to step through; /theme <name> to set one",
                self.theme.name
            ));
            return;
        };
        let next = current
            .checked_add(1)
            .filter(|next| *next < names.len())
            .unwrap_or(0);
        if let Some(name) = names
            .get(next)
            .and_then(|candidate| Theme::by_name(candidate))
        {
            self.land_theme_change(name);
        }
    }

    /// Switch the live loop's model, resolved against the configured models.
    ///
    /// The lookup mirrors `dch --model`: a case-insensitive match among the
    /// `[[models]]` entries, sent as that entry's own spelling. A
    /// same-provider entry renames the live client; an entry on another
    /// endpoint or protocol travels as a provider rebuild carrying the
    /// conversation. With no entries configured any name is a plain
    /// rename, again matching `--model`. The panel's configuration and
    /// the file change only on the loop's verdict, published back over
    /// the session channel — a refused switch leaves both exactly as
    /// they were. A run in flight refuses the command, and so does a
    /// launch `--model`: the flag stands for the whole run, and the
    /// resolution keeps it over anything the session states.
    fn switch_model_command(&mut self, name: &str) {
        if self.state.agent_running.load(Ordering::SeqCst) {
            self.post_notice(
                "commands run between turns — wait for the current run to finish".to_string(),
            );
            return;
        }
        if let Some(flag_model) = self
            .config_state
            .flags
            .get("api.model")
            .and_then(toml::Value::as_str)
        {
            self.post_notice(format!(
                "this run launched with --model {flag_model}, which outranks /model for the \
                 whole process — restart with another --model to move"
            ));
            return;
        }
        let profile = self
            .config
            .models
            .iter()
            .find(|profile| profile.model.eq_ignore_ascii_case(name));
        if let Some(profile) = profile
            && self.model_is_cross_provider(profile)
        {
            let (model, api_type) = (
                profile.model.clone(),
                profile
                    .api_type
                    .and_then(|kind| {
                        serde_json::to_value(kind)
                            .ok()
                            .and_then(|value| value.as_str().map(str::to_string))
                    })
                    .unwrap_or_default(),
            );
            self.retire_live_context_window();
            self.send_command(SessionCommand::SwitchProvider { model, api_type });
            return;
        }
        let model = match profile {
            Some(profile) => profile.model.clone(),
            None if self.config.models.is_empty() => name.to_string(),
            None => {
                let options: Vec<&str> = self
                    .config
                    .models
                    .iter()
                    .map(|profile| profile.model.as_str())
                    .take(6)
                    .collect();
                self.post_notice(format!(
                    "no model named '{name}'; /model accepts: {}",
                    options.join(", ")
                ));
                return;
            }
        };
        self.retire_live_context_window();
        self.send_command(SessionCommand::Model { name: model });
    }

    /// Whether `profile` would move the conversation to another client.
    ///
    /// A same-provider entry leaves both `base_url` and `api_type` unset,
    /// inheriting the running config; a cross-provider entry replaces one or
    /// both, which names a different client rather than a model on this loop.
    fn model_is_cross_provider(&self, profile: &dch_config::ModelProfile) -> bool {
        profile
            .base_url
            .as_deref()
            .is_some_and(|url| url != self.config.api.base_url)
            || profile
                .api_type
                .as_ref()
                .is_some_and(|kind| *kind != self.config.api.api_type)
    }

    /// Empty the session at rest: the display here, the loop in the driver.
    ///
    /// The transcript, the waiting queue, the selection, and the summary
    /// debts the compacted rows still owe are the app's half and clear on
    /// the spot; the loop rewind and the fresh save target are the
    /// driver's, asked for by the command sent beside it. Refused while a
    /// run is in flight, and while another session change is pending: a
    /// clear keyed behind a resume would land its verdict on a panel still
    /// waiting for another, and drop the prompts that resume kept aside.
    pub(crate) fn clear_command(&mut self) {
        if self.state.agent_running.load(Ordering::SeqCst) {
            self.post_notice(
                "commands run between turns — wait for the current run to finish".to_string(),
            );
            return;
        }
        if self.pending_clear {
            // One rotation at a time: a second clear keyed before the
            // first verdict would reset the boundary the verdict is matched
            // to, and the prompts keyed behind the first would be lost.
            self.post_notice("a rotation is pending — wait for the fresh session".to_string());
            return;
        }
        if self.pending_resume {
            self.post_notice("a resume is pending — wait for it to land".to_string());
            return;
        }
        self.permission
            .permission_memory
            .adopt(Vec::new(), Vec::new(), false);
        self.compaction_summary_owed.clear();
        self.plan.latest_todos.clear();
        self.cleared_view = Some(std::mem::take(&mut self.conversation));
        self.replace_conversation_with(Vec::new(), BakeCause::Clear);
        self.queue.handed = None;
        self.state
            .queued
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clear();
        self.scroll.scroll_to_bottom();
        if self.send_command(SessionCommand::Clear) {
            self.pending_clear = true;
            self.pending_fresh_recall.clear();
        } else {
            self.land_clear_on_the_panel();
        }
        self.post_notice("session cleared — starting a fresh one".to_string());
    }

    /// The panel half of a landed `/clear`: empty the transcript again, drop the
    /// ended session's overlay and recall, keeping the preset selection (lane
    /// state the rotation does not withdraw). The shared preset and rules
    /// cells are left as the rotation wrote them: the driver's clear re-seeds
    /// both for the fresh session before it publishes the fresh id, and the
    /// panel's config still stands on the ended session when this lands.
    /// The rows the keystroke emptied, kept for a refused rotation, go with
    /// the rotation.
    ///
    /// Driven by the driver's confirmation — the fresh id published
    /// after the rotation — so a refused rewind leaves the session
    /// standing with its recall list and its layers intact. The transcript
    /// is emptied a second time because the view was emptied when the
    /// command was keyed and the verdict was out for a while: a reply the
    /// ended conversation completed in that window drains under the count
    /// the panel still held and lands in the emptied view, and nothing but
    /// the verdict's own replacement takes it back out. Prompts claimed for
    /// the fresh session wait for this verdict in the hold and land after
    /// it, so the replacement touches none of them. The rotation
    /// is a driver-side change to the overlay, so it is counted as one:
    /// a value command keyed before the confirmation carries an older
    /// count and is not adopted over the fresh session's layers. The
    /// prompts keyed behind the clear are replayed into the editor's
    /// recall alone: the shared cell takes each from the driver's claim,
    /// so a prompt dropped while it waited is never saved as one the
    /// fresh session sent. The guidance accepted while the clear was
    /// pending replays beside them, for the editor alone too — the words
    /// were the ended session's run's to read, and their saved record is
    /// the steered row's, as any steer's is.
    pub(crate) fn land_clear_on_the_panel(&mut self) {
        self.cleared_view = None;
        self.replace_conversation_with(Vec::new(), BakeCause::Clear);
        self.count_driver_overlay_change();
        let live_preset = self.config_state.overlay.get("permissions.preset").cloned();
        self.config_state.overlay = dch_config::SessionOverlay::new();
        if let Some(selection) = live_preset {
            self.config_state
                .overlay
                .set("permissions.preset", selection);
        }
        if let Ok(effective) = dch_config::resolve(
            &self.config_state.defaults,
            &self.config_state.overlay,
            &self.config_state.flags,
        ) {
            self.config = effective;
        }
        self.apply_display_state();
        self.composer.input.clear_history();
        if let Some(history) = &self.composer_history {
            history.clear();
        }
        for entry in std::mem::take(&mut self.pending_fresh_recall) {
            self.composer.input.record(entry.text());
        }
    }

    /// Hand a session command to the driver over the submit channel.
    ///
    /// The driver is the loop's only holder; the display names the command
    /// rather than reaching for it. A channel nobody listens to, and one that
    /// was never installed, each report themselves on the notice row.
    pub(crate) fn send_command(&mut self, command: SessionCommand) -> bool {
        let sent = match self.host.submit_tx.as_ref() {
            Some(tx) => tx.send(Submission::Command { command }).is_ok(),
            None => false,
        };
        if sent {
            return true;
        }
        if self.host.submit_tx.is_some() {
            self.post_notice("the driver has gone — nothing more can be sent".to_string());
        } else {
            self.post_notice("this session has no agent loop to command".to_string());
        }
        false
    }

    /// The keys the saved-session picker takes, when it stands.
    ///
    /// The picker owns the keyboard while it stands: the arrows walk
    /// the rows (wrapping at the ends), Enter resumes the highlighted
    /// session through the very lane `/resume` takes — so every guard
    /// there applies — and Esc closes. The sheet-surviving chords pass
    /// through untouched; everything else is swallowed, because a
    /// keystroke behind a picker's back would build a draft the picker
    /// then hides.
    pub(crate) fn sessions_key(&mut self, key: KeyEvent) -> Option<bool> {
        if self.pickers.session_picker.is_none() || key_survives_the_sheet(key) {
            return None;
        }
        let handled = match (key.code, key.modifiers) {
            (KeyCode::Up, KeyModifiers::NONE) => {
                self.pickers.step_session_picker(true);
                true
            }
            (KeyCode::Down, KeyModifiers::NONE) => {
                self.pickers.step_session_picker(false);
                true
            }
            (KeyCode::Enter, KeyModifiers::NONE) => {
                let chosen = self
                    .pickers
                    .session_picker
                    .as_ref()
                    .and_then(|picker| picker.rows.get(picker.cursor).cloned());
                match chosen {
                    Some(pick) => {
                        self.pickers.session_picker = None;
                        self.resume_command(Some(pick.id));
                        true
                    }
                    None => true,
                }
            }
            (KeyCode::Esc, KeyModifiers::NONE) => {
                self.pickers.session_picker = None;
                true
            }
            _ => true,
        };
        Some(handled)
    }

    /// The keys the configured-models picker takes, when it stands.
    ///
    /// The same contract as the session picker: the arrows walk the
    /// rows (wrapping), Enter switches to the highlighted model
    /// through the very `/model` lane, Esc closes. Everything else
    /// is swallowed.
    pub(crate) fn models_key(&mut self, key: KeyEvent) -> Option<bool> {
        if self.pickers.model_picker.is_none() || key_survives_the_sheet(key) {
            return None;
        }
        let handled = match (key.code, key.modifiers) {
            (KeyCode::Up, KeyModifiers::NONE) => {
                self.pickers.step_model_picker(true);
                true
            }
            (KeyCode::Down, KeyModifiers::NONE) => {
                self.pickers.step_model_picker(false);
                true
            }
            (KeyCode::Enter, KeyModifiers::NONE) => {
                let chosen = self
                    .pickers
                    .model_picker
                    .as_ref()
                    .and_then(|picker| picker.rows.get(picker.cursor).cloned());
                match chosen {
                    Some(model) => {
                        self.pickers.model_picker = None;
                        self.switch_model_command(&model);
                        true
                    }
                    None => true,
                }
            }
            (KeyCode::Esc, KeyModifiers::NONE) => {
                self.pickers.model_picker = None;
                true
            }
            _ => true,
        };
        Some(handled)
    }

    /// Invalidate every cached rendering of the conversation: the
    /// baked prefix, the merged cache the frames serve, and the live
    /// lane's styled rows.
    ///
    /// The shapes that make this necessary differ — a verbosity switch
    /// re-shapes every tool body, a theme switch re-tints every styled
    /// line — but the cache discipline is one: the rebake empties the
    /// bake and advances the generation, which pierces the render
    /// guard (or the merged cache would keep serving the old rendering
    /// until an unrelated event rebaked), and the freeze resets whole
    /// — the frozen prefix and the live segment both — or the cached
    /// half would keep serving the old rendering until the stream's
    /// next delta or its graduation. `cause` is why the bake was
    /// invalidated, kept in the bake for the pass that bakes next to
    /// report with the duration only that pass can know.
    pub(crate) fn invalidate_conversation_renders(&mut self, cause: BakeCause) {
        self.bake.rebake_whole(cause);
        let _ = self.freeze.reset();
    }
}

/// The floating pickers: the saved-session catalog and the
/// configured-model list, whichever stands.
///
/// At most one picker owns the keyboard at a time; both take the
/// same arrow/Enter/Esc contract and close on the act they commit.
/// `None` in each slot means no picker of that kind stands.
#[derive(Default)]
pub(crate) struct Pickers {
    /// The saved-session picker `/sessions` opened, when it stands.
    ///
    /// Holds the catalog the driver listed — newest first — and the
    /// row the cursor is on. `None` when no picker stands; the picker
    /// owns the keyboard while it does, and Enter hands its row to
    /// the resume lane exactly as `/resume <id>` would.
    pub(crate) session_picker: Option<SessionPicker>,

    /// The configured-models picker `/models` opened, when it stands.
    ///
    /// Same shape as the session picker: the model names with the
    /// cursor, Enter switching through the `/model` lane. `None` when
    /// no picker stands.
    pub(crate) model_picker: Option<ModelPicker>,
}

impl Pickers {
    /// Step the model picker's cursor one row, wrapping at the ends.
    ///
    /// The picker's arrow semantics: Up and Down move a single row and
    /// wrap past either end onto the opposite row, so both directions
    /// reach every entry without a second key. An empty sheet (no
    /// declared models) never reaches here — the picker does not open —
    /// and the guard keeps the step a no-op rather than a panic if one
    /// ever stands.
    fn step_model_picker(&mut self, up: bool) {
        let Some(picker) = self.model_picker.as_mut() else {
            return;
        };
        if picker.rows.is_empty() {
            return;
        }
        let last = picker.rows.len().saturating_sub(1);
        picker.cursor = if up {
            if picker.cursor == 0 {
                last
            } else {
                picker.cursor.saturating_sub(1)
            }
        } else if picker.cursor >= last {
            0
        } else {
            picker.cursor.saturating_add(1)
        };
    }

    /// Step the picker's cursor one row, wrapping at the ends.
    ///
    /// The same walk the completion popup's arrows take: a list short
    /// enough to show whole never moves, and the ends wrap so both
    /// directions always have somewhere to go. An empty sheet never
    /// reaches here — the picker does not open — and the guard keeps
    /// the step a no-op rather than a panic if one ever stands.
    fn step_session_picker(&mut self, up: bool) {
        let Some(picker) = self.session_picker.as_mut() else {
            return;
        };
        if picker.rows.is_empty() {
            return;
        }
        let last = picker.rows.len().saturating_sub(1);
        picker.cursor = if up {
            if picker.cursor == 0 {
                last
            } else {
                picker.cursor.saturating_sub(1)
            }
        } else if picker.cursor >= last {
            0
        } else {
            picker.cursor.saturating_add(1)
        };
    }
}

/// The theme browse's state: the palette the session stood on and
/// the terminal escapes the next flush owes.
///
/// A browse exists only while the completion popup walks `/theme`
/// candidates, and the pair keeps it honest in both directions: the
/// remembered palette is what a browse that ends without a commit
/// restores, and the parked escapes are how a preview reaches the
/// terminal — the flush writes the previewed canvas and tint beside
/// the re-styled cells, and the browse's dismissal parks the restored
/// palette's pair the same way, so the terminal's own colors follow
/// the preview and return with it.
#[derive(Default)]
pub(crate) struct ThemeBrowse {
    /// The theme the session was on before the completion popup
    /// started previewing.
    ///
    /// Browsing `/theme` candidates previews each highlighted palette;
    /// this holds what was showing before the browsing began, so
    /// dismissing the popup without committing restores it — a
    /// preview the user walked away from is not a switch. Cleared by
    /// every committed path (`/theme <name>`, `/theme` bare,
    /// `/set theme`); `None` when no browse stands.
    pub(crate) theme_before_browse: Option<Theme>,

    /// OSC escapes a pending theme preview owes the terminal.
    ///
    /// A preview swaps the palette and invalidates the caches at key
    /// time, but the terminal escapes (background, cursor tint) are
    /// deferred to the render: writing them at key time means the
    /// background changes one frame before the text catches up —
    /// the two-step flash. Holding them here lets the render loop
    /// write the escapes and draw the re-styled content in one
    /// back-to-back flush, so the palette lands whole.
    pub(crate) pending_theme_osc: Option<(ratatui::style::Color, ratatui::style::Color)>,
}

/// The configuration's three layers and where a default write lands.
///
/// What the panel resolves from and resolves against: the defaults the
/// session follows, the session's own overlay above them, the launch
/// flags' layer above those, and the file a `/setg`/`/unsetg` edits. The
/// effective config is never stored — it is recomputed from these at every
/// change, so a second change always layers onto the same base a restart
/// would run from.
#[derive(Default)]
pub(crate) struct ConfigState {
    /// The defaults the session follows, as the file stated them.
    ///
    /// The bottom layer: every key the overlay does not state reads from
    /// here, `/config`'s default column renders from it, and `/unset`
    /// returns a key to it. Replaced wholesale by a `/setg` or
    /// `/unsetg` that lands.
    pub(crate) defaults: DchConfig,

    /// The launch flags' layer, above the defaults.
    ///
    /// The per-run statements the flags made, as the sparse document that
    /// outranks the overlay in the resolution. This run's words — nothing
    /// session-scoped writes them, and a `/clear`'d session still runs
    /// under them.
    pub(crate) flags: dch_config::SessionOverlay,

    /// The session's own choices, above the defaults, under the flags.
    ///
    /// Every `/set` and `/preset` lands here, a `/unset` takes from here,
    /// and a resume seeds it from the adopted session's envelope. This is
    /// the ledger and the storage in one: the driver's rebuilds resolve
    /// from the same document, and the saver writes it beside the
    /// transcript.
    pub(crate) overlay: dch_config::SessionOverlay,

    /// How many driver-side overlay changes the panel has applied.
    ///
    /// The panel's mirror of the driver's
    /// [`overlay_generation`](crate::observer::TuiObserverState::overlay_generation):
    /// advanced for each verdict, live resume, and `/clear` rotation it
    /// takes in, and stamped on every `Reconfigure` it sends. A count
    /// below the driver's names a snapshot built before a change the
    /// panel has not applied yet, which the driver then declines to
    /// adopt over its own.
    pub(crate) overlay_generation: u64,

    /// The defaults file a `/setg` or `/unsetg` edits, when one is wired.
    ///
    /// The file the session loaded — its exact path, beside the directory
    /// a no-source load scanned. `None` (a bare test app) refuses the
    /// default-changing commands with a notice rather than writing
    /// anywhere.
    pub(crate) defaults_target: Option<DefaultsTarget>,
}

/// What became of a value command once its layers resolved.
///
/// The resolution's refusal is the error beside it; this is the answer on
/// success, and it says two things a caller's notice must not guess: whether
/// a loop was there to take the command, and whether the one that took it
/// was asked to rebuild. A value stored with no loop running is still the
/// session's — the next loop reads it — and the notice says so rather than
/// claiming a send.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ReconfigureOutcome {
    /// The command crossed to the driver.
    ///
    /// `rebuild` says whether it asked for the loop to be rebuilt, so the
    /// caller's notice names what the loop will do with the value.
    Sent {
        /// Whether the command asked for the loop to be rebuilt.
        ///
        /// True for a construction key — the loop is rebuilt on the value
        /// — and for a mode move, which is a rebuild of its own; false for
        /// a display key, which the panel applied itself.
        rebuild: bool,
    },

    /// Nothing crosses to any loop: the session stores the value, and a
    /// loop that is started later reads it.
    NotSent,
}

/// The defaults file the default-changing commands write.
///
/// `source` is the file the session loaded — `--config PATH` means PATH,
/// a `config.local.toml` that replaced means itself — and `dir` is the
/// directory a no-source load scanned, so a first default lands in the
/// canonical `config.toml` and a standing local file is honored at write
/// time.
#[derive(Debug, Clone)]
pub struct DefaultsTarget {
    /// The file the defaults were loaded from, when one stood.
    ///
    /// `--config PATH` means PATH, and a `config.local.toml` that
    /// replaced means itself — the exact bytes a `/setg` edits in place.
    pub source: Option<std::path::PathBuf>,

    /// The directory the default lookup scanned.
    ///
    /// Where a first default lands when no file stood: the canonical
    /// `config.toml`, or the local file if one stands by write time.
    pub dir: std::path::PathBuf,
}

/// The saved-session picker `/sessions` stands on.
///
/// The catalog the driver listed with the cursor's row. Rows arrive
/// newest-first and never change while the picker stands — resuming
/// closes it — so the cursor indexes a frozen list, exactly the
/// completion cycle's discipline.
pub(crate) struct SessionPicker {
    /// The catalog, newest first.
    ///
    /// What the driver's listing read; the picker never edits it.
    pub(crate) rows: Vec<SessionPick>,

    /// The row the cursor stands on.
    ///
    /// Wraps at both ends when the arrows walk; Enter resumes this
    /// row's session.
    pub(crate) cursor: usize,
}

/// The configured-models picker `/models` stands on.
///
/// The same floating shape the session picker takes: the model names
/// with the cursor's row. Enter switches to the highlighted model
/// through the same `/model` lane; Esc closes. The running model is
/// marked beside its name.
pub(crate) struct ModelPicker {
    /// The configured model names, in `[[models]]` order.
    ///
    /// Read from the display's own config — no driver round-trip —
    /// and never edited while the picker stands.
    pub(crate) rows: Vec<String>,

    /// The row the cursor stands on.
    ///
    /// Wraps at both ends; Enter switches to this model.
    pub(crate) cursor: usize,
}

/// Fit a session's name to the picker's title column.
///
/// The name is the reason a row is readable, so it stands right of
/// the short id and before the model — but never at the cost of the
/// row it shares: an over-long title keeps its head with an
/// ellipsis, and a session without one (saved before titles existed,
/// or a naming call that never answered) takes a dash so the column
/// stays aligned across rows. A title is prose in any script, so
/// both the pad and the cap measure display cells — the same
/// measure the pane spends — never characters, and the title
/// carries the display policy first, so a joiner cluster spends
/// what it paints.
pub(crate) fn fit_picker_title(title: Option<&str>) -> String {
    const WIDTH: usize = 24;
    let text = for_display(title.unwrap_or("—"));
    let cells = str_width(&text);
    if cells <= WIDTH {
        let pad = " ".repeat(WIDTH.saturating_sub(cells));
        return format!("{text}{pad}");
    }
    let truncated = format!("{}…", prefix_within(&text, WIDTH.saturating_sub(1)));
    let used = str_width(&truncated);
    format!("{truncated}{}", " ".repeat(WIDTH.saturating_sub(used)))
}

#[cfg(test)]
mod tests {
    use super::DefaultsTarget;
    use crate::app::TuiApp;
    use crate::app::test_support::*;
    use crate::theme::Theme;

    use crate::app::PendingRecall;
    use crate::commands::{self, Command};
    use crate::message::TuiMessage;
    use crate::observer::{CompactionEvent, TurnPublication};
    use crate::queue::{SessionCommand, SessionPick, SessionUpdate};
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    use loopctl::observer::LoopObserver as _;
    use std::sync::Arc;

    #[test]
    fn a_live_resume_releases_the_replaced_conversation_s_debts() {
        // The interleaving the debt list cannot survive: a resume
        // replaces the conversation wholesale, so an owed index names a
        // row that no longer exists — and a turn publishing the same
        // pass count over the resumed history would pin its summary
        // onto whatever now sits at that index. The replacement
        // releases the debt, and the resumed rows keep their own words.
        let mut app = app();
        app.state
            .compactions
            .lock()
            .expect("the compaction lock")
            .push(CompactionEvent {
                boundary: 0,
                seq: 0,
                pass: 1,
                record: compacted_row("threshold exceeded"),
            });
        app.drain_shared_state();
        assert_eq!(
            app.compaction_summary_owed,
            vec![(1, 0)],
            "the debt stands before the resume"
        );
        app.apply_session_update(crate::queue::SessionUpdate::Resumed {
            id: "resumed-id".to_string(),
            transcript: vec![TuiMessage::Compacted {
                tokens_before: 20,
                tokens_after: 8,
                reason: "the resumed session's own pass".to_string(),
                evicted: 2,
                duration_ms: 90,
                compactor: Some("structured".to_string()),
                compression_ratio: Some(2.5),
                summary: Some("the resumed session's own summary".to_string()),
                timestamp: chrono::Utc::now(),
            }],
            tokens: crate::queue::ResumedTokens {
                cumulative_input: 11,
                cumulative_output: 7,
                last_input: 5,
                context_tokens: 3,
            },
            permission_mode: dch_config::PermissionMode::Auto,
            overlay: dch_config::SessionOverlay::new(),
            history: Vec::new(),
            generation: 0,
        });
        assert!(
            app.compaction_summary_owed.is_empty(),
            "the replacement releases the replaced conversation's debts"
        );
        let history = std::sync::Arc::new(vec![loopctl::message::Message::user(
            "## Conversation summary (compacted)\n- a later turn's publication",
        )]);
        app.state
            .turn_histories
            .lock()
            .expect("the turn-history lock")
            .push(TurnPublication {
                passes: 1,
                history,
                boundary: 0,
            });
        app.drain_shared_state();
        match app.conversation().first() {
            Some(TuiMessage::Compacted { summary, .. }) => assert!(
                summary
                    .as_deref()
                    .is_some_and(|text| text.contains("the resumed session's own summary")),
                "the released debt never backfills the resumed row: {summary:?}"
            ),
            other => panic!("the resumed compacted row stands: {other:?}"),
        }
    }

    #[test]
    fn a_cleared_session_owes_nothing_from_the_one_before_it() {
        // `/clear` is the other replacement: the fresh conversation owes
        // no summary from the one it displaces, and a publication
        // arriving afterwards finds no debtor to serve.
        let mut app = app();
        app.state
            .compactions
            .lock()
            .expect("the compaction lock")
            .push(CompactionEvent {
                boundary: 0,
                seq: 0,
                pass: 1,
                record: compacted_row("threshold exceeded"),
            });
        app.drain_shared_state();
        assert_eq!(
            app.compaction_summary_owed,
            vec![(1, 0)],
            "the debt stands before the clear"
        );
        app.clear_command();
        assert!(
            app.compaction_summary_owed.is_empty(),
            "the clear releases the debt with the conversation it named"
        );
        assert!(
            app.conversation().is_empty(),
            "the clear emptied the display"
        );
        let history = std::sync::Arc::new(vec![loopctl::message::Message::user(
            "## Conversation summary (compacted)\n- a late publication",
        )]);
        app.state
            .turn_histories
            .lock()
            .expect("the turn-history lock")
            .push(TurnPublication {
                passes: 1,
                history,
                boundary: 0,
            });
        app.drain_shared_state();
        assert!(
            app.conversation().is_empty(),
            "a publication after the clear attaches nothing — no row \
             exists to take it"
        );
    }

    #[test]
    fn version_command_prints_the_running_version() {
        let mut app = TuiApp::new(dch_config::DchConfig::default());
        let out = command_output(&mut app, "/version");
        assert!(out.contains("dch "), "got {out:?}");
        assert!(out.contains(env!("CARGO_PKG_VERSION")), "got {out:?}");
    }

    #[test]
    fn themes_command_lists_the_settable_command_names() {
        let mut app = TuiApp::new(dch_config::DchConfig::default());
        let out = command_output(&mut app, "/themes");
        // The live palette (the fallback theme) is starred by its command key —
        // the very word you would pass to `/theme`, not its pretty label.
        assert!(out.contains("* dch"), "got {out:?}");
        for key in crate::theme::Theme::command_names() {
            assert!(out.contains(key), "missing command name {key} in {out:?}");
        }
        // The display spelling (`"Gruvbox Dark"`) is deliberately not listed.
        assert!(
            !out.contains("Gruvbox Dark"),
            "lists keys, not display labels"
        );
    }

    #[test]
    fn verbosity_command_reports_then_sets() {
        let mut app = TuiApp::new(dch_config::DchConfig::default());
        // No argument: report the current level, change nothing.
        let report = command_output(&mut app, "/verbosity");
        assert!(report.contains("verbosity is"), "got {report:?}");
        // A level: apply it to the live display through the shared setter.
        command_output(&mut app, "/verbosity verbose");
        assert!(matches!(
            app.display.verbosity,
            dch_config::Verbosity::Verbose
        ));
    }

    #[test]
    fn clear_empties_the_transcript_and_offers_a_fresh_session() {
        let mut app = TuiApp::new(dch_config::DchConfig::default());
        let now = chrono::Utc::now();
        app.push_message(TuiMessage::User {
            text: "keep?".to_string(),
            timestamp: now,
            steered: false,
            unsent: false,
        });
        app.push_message(TuiMessage::System {
            text: "a note".to_string(),
            timestamp: now,
        });
        let out = command_output(&mut app, "/clear");
        assert!(app.conversation.is_empty(), "the transcript is emptied");
        assert!(out.contains("session cleared"), "got {out:?}");
    }

    #[test]
    fn mode_names_sets_and_refuses() {
        // The short door over `/set permission_mode`: bare names the
        // mode in effect, a spelling lands through the setter's own
        // machinery — its notice, its ledger, its persist — and an
        // unknown spelling is refused with the mode kept.
        let mut app = TuiApp::new(dch_config::DchConfig::default());
        // A driver channel from the start, so every landed move also
        // crosses to the loop and the notices stay the setter's own.
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        app.host.submit_tx = Some(tx);
        let out = command_output(&mut app, "/mode");
        assert!(
            out.contains("mode is auto"),
            "the bare form names the mode in effect: {out}"
        );
        let out = command_output(&mut app, "/mode plan");
        assert!(
            out.contains("permission_mode = read_only"),
            "the notice names the canonical spelling in force — a retired \
             alias lands as its replacement: {out}"
        );
        assert_eq!(
            app.config.runner.permission_mode,
            dch_config::PermissionMode::ReadOnly,
            "the session config carries the mode"
        );
        let sent = rx.try_recv().expect("/mode hands the move to the driver");
        let crate::queue::Submission::Command { command } = sent else {
            panic!("the mode travels as a command, got {sent:?}")
        };
        let SessionCommand::Mode { mode, .. } = command else {
            panic!("the command is a mode move, got {command:?}")
        };
        assert_eq!(
            mode,
            dch_config::PermissionMode::ReadOnly,
            "the loop is asked for the mode just saved"
        );
        // No trailing Reconfigure for the mode key: the Mode command is
        // the whole driver story — its rebuild commits the overlay on
        // success and restores it on failure — so a failed move cannot
        // be re-committed by a second command behind it.
        assert!(
            rx.try_recv().is_err(),
            "the mode move is the only command the move sends"
        );
        let out = command_output(&mut app, "/mode bogus");
        assert!(
            out.contains("could not set permission_mode"),
            "an unknown spelling is refused: {out}"
        );
        assert!(
            rx.try_recv().is_err(),
            "a refused spelling never reaches the loop"
        );
        let (_, candidates, _) = app.fresh_completion("/mode ");
        assert!(
            candidates.contains(&"auto".to_string())
                && candidates.contains(&"read_only".to_string()),
            "completion offers the mode's spellings: {candidates:?}"
        );

        // A second spelling lands and crosses the same way — and mid-run
        // the mode moves live: the shared cell the gate re-reads flips
        // on the spot, so the very next tool call runs under it.
        let cell: dch_config::SharedPermissionMode =
            std::sync::Arc::new(std::sync::Mutex::new(dch_config::PermissionMode::Auto));
        app.set_permission_mode_cell(Some(std::sync::Arc::clone(&cell)));
        app.state
            .agent_running
            .store(true, std::sync::atomic::Ordering::SeqCst);
        let out = command_output(&mut app, "/mode plan");
        assert!(
            out.contains("permission_mode = read_only"),
            "a run in flight still moves the mode live — and the notice \
             names the canonical spelling, not the alias: {out}"
        );
        assert_eq!(
            *cell
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
            dch_config::PermissionMode::ReadOnly,
            "the gate's cell flips on the spot — the next dispatch reads it"
        );
        assert_eq!(
            app.config.runner.permission_mode,
            dch_config::PermissionMode::ReadOnly,
            "the session config carries the live move"
        );
    }

    #[test]
    fn bare_preset_lists_the_configured_presets() {
        // Bare `/preset` reaches the
        // listing branch now that the parser admits it (the arg shape
        // matches `/mode`) — naming the configured presets and the
        // live selection; with none configured it says so instead.
        let mut app = TuiApp::new(
            dch_config::DchConfig::from_toml_str(concat!(
                "[permissions]\n",
                "preset = \"rust-dev\"\n",
                "\n",
                "[permissions.presets.rust-dev]\n",
                "rules = [{ outcome = \"allow\", shell_prefix = \"cargo test\" }]\n",
            ))
            .expect("the config parses"),
        );
        app.preset_command(None);
        let (text, _) = app
            .transient_notice
            .as_ref()
            .expect("the listing posts a notice")
            .clone();
        assert!(
            text.contains("presets: rust-dev") && text.contains("selected: rust-dev"),
            "the listing names the presets and the live selection: {text}"
        );

        let mut empty = TuiApp::new(dch_config::DchConfig::default());
        empty.preset_command(None);
        let (text, _) = empty
            .transient_notice
            .as_ref()
            .expect("the empty listing posts a notice")
            .clone();
        assert!(
            text.contains("no [permissions.presets] configured"),
            "an empty preset table is named, not listed silently: {text}"
        );
    }

    #[test]
    fn a_preset_verdict_touches_neither_cell_and_the_repair_seeds_at_the_selection() {
        // The cells have one writer, the driver's commit: a verdict the panel
        // drains moves neither cell, healthy or damaged, while its config may
        // lag the driver; the repair re-seeds the rules at the selection the
        // session chose.
        let mut config = dch_config::DchConfig::default();
        config.permissions.preset = Some("p1".to_string());
        config.permissions.presets.insert(
            "p1".to_string(),
            dch_permissions::Preset {
                rules: vec![dch_config::PermissionRuleConfig {
                    id: None,
                    outcome: dch_config::PermissionRuleOutcome::Allow,
                    tool: Some("Bash".to_string()),
                    shell_prefix: None,
                    path_glob: None,
                }],
            },
        );
        config.permissions.presets.insert(
            "p2".to_string(),
            dch_permissions::Preset {
                rules: vec![dch_config::PermissionRuleConfig {
                    id: Some("no-push".to_string()),
                    outcome: dch_config::PermissionRuleOutcome::Deny,
                    tool: None,
                    shell_prefix: Some("git push".to_string()),
                    path_glob: None,
                }],
            },
        );
        let mut app = TuiApp::new(config.clone());
        let rules_cell =
            std::sync::Arc::new(std::sync::Mutex::new(config.permissions.engine_rules()));
        let preset_cell =
            std::sync::Arc::new(std::sync::Mutex::new(config.permissions.preset.clone()));
        app.set_permission_config_rules_cell(Some(std::sync::Arc::clone(&rules_cell)));
        app.set_permission_preset_cell(Some(std::sync::Arc::clone(&preset_cell)));
        // The swap runs under the driver's adoption guard in production;
        // hand the app the same lane so the paths below exercise it —
        // and prove at the end that every swap gave it back.
        let adoption_guard = std::sync::Arc::new(std::sync::Mutex::new(()));
        app.set_permission_adoption_guard(Some(std::sync::Arc::clone(&adoption_guard)));
        // A loop is there to take each swap: the panel's layers keep the
        // keyed selection only once the command has crossed.
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        app.set_submit_tx(tx);

        app.preset_command(Some("p2"));
        app.apply_session_update(SessionUpdate::OverlayCommitted {
            generation: app.config_state.overlay_generation,
        });

        let boot_join = config.permissions.engine_rules();
        assert_eq!(
            *rules_cell
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
            boot_join,
            "a healthy swap's verdict joins nothing here: the driver's commit is the writer"
        );
        assert_eq!(
            *preset_cell
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
            Some("p1".to_string()),
            "and records nothing: the cells keep what the driver last wrote"
        );
        assert_eq!(
            app.config.permissions.preset.as_deref(),
            Some("p2"),
            "the panel's own layers name the selection the driver takes"
        );
        app.permission
            .permission_memory
            .adopt(Vec::new(), Vec::new(), true);

        app.preset_command(Some("p1"));
        app.apply_session_update(SessionUpdate::OverlayCommitted {
            generation: app.config_state.overlay_generation,
        });

        assert_eq!(
            *rules_cell
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
            boot_join,
            "the held swap's verdict leaves the rules cell exactly as it stood"
        );
        assert_eq!(
            *preset_cell
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
            Some("p1".to_string()),
            "and records nothing while the rules wait: the driver's commit records the \
             selection and re-seeds tightened"
        );
        let (notice, _) = app
            .transient_notice
            .as_ref()
            .expect("the held swap answers with a notice");
        assert!(
            notice.contains("wait for /permissions repair"),
            "the notice names the door the rules wait at: {notice}"
        );
        assert_eq!(
            app.config_state.overlay.get("permissions.preset"),
            Some(&toml::Value::String("p1".to_string())),
            "the selection rides the session's own layer even while its rules wait — the \
             saver records it, so a save and a resume keep the choice without another \
             value command"
        );
        assert_eq!(
            app.config.permissions.preset.as_deref(),
            Some("p1"),
            "and the resolved config names it"
        );

        // The user walks the door the notices name: the listing reviews
        // the standing damage under the held selection, and the repair
        // acts on that review.
        app.permissions_command(None);
        app.permissions_command(Some("repair"));

        assert_eq!(
            *rules_cell
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
            config.permissions.engine_rules_at(Some("p1")),
            "the repair re-seeds at the selection in effect — the swap the \
             damage held takes effect with it"
        );

        assert!(
            adoption_guard.try_lock().is_ok(),
            "a finished swap always releases the adoption guard — a leak \
             would deadlock the next adoption"
        );
    }

    #[test]
    fn a_preset_no_loop_took_is_undone_and_the_refusal_stands() {
        // No loop took the swap — the driver is gone, or none was installed —
        // so nothing can follow it: the layers keep the selection in force,
        // the cells stay untouched, and the send's refusal stands, never a
        // "selected" notice.
        let mut config = dch_config::DchConfig::default();
        config.permissions.preset = Some("p1".to_string());
        config.permissions.presets.insert(
            "p1".to_string(),
            dch_permissions::Preset {
                rules: vec![dch_config::PermissionRuleConfig {
                    id: None,
                    outcome: dch_config::PermissionRuleOutcome::Deny,
                    tool: Some("Bash".to_string()),
                    shell_prefix: None,
                    path_glob: None,
                }],
            },
        );
        config.permissions.presets.insert(
            "p2".to_string(),
            dch_permissions::Preset {
                rules: vec![dch_config::PermissionRuleConfig {
                    id: None,
                    outcome: dch_config::PermissionRuleOutcome::Allow,
                    tool: Some("Bash".to_string()),
                    shell_prefix: None,
                    path_glob: None,
                }],
            },
        );
        for driver_gone in [false, true] {
            let mut app = TuiApp::new(config.clone());
            let rules_cell =
                std::sync::Arc::new(std::sync::Mutex::new(config.permissions.engine_rules()));
            let preset_cell =
                std::sync::Arc::new(std::sync::Mutex::new(config.permissions.preset.clone()));
            app.set_permission_config_rules_cell(Some(std::sync::Arc::clone(&rules_cell)));
            app.set_permission_preset_cell(Some(std::sync::Arc::clone(&preset_cell)));
            if driver_gone {
                let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
                app.set_submit_tx(tx);
                drop(rx);
            }
            app.preset_command(Some("p2"));
            assert_eq!(
                app.config_state.overlay.get("permissions.preset"),
                None,
                "driver gone: {driver_gone} — the keyed selection is not left in the session's \
                 layer"
            );
            assert_eq!(
                app.config.permissions.preset.as_deref(),
                Some("p1"),
                "the layers resolve to the selection in force"
            );
            assert_eq!(
                *rules_cell
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner),
                config.permissions.engine_rules(),
                "the rules cell is untouched"
            );
            assert_eq!(
                *preset_cell
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner),
                Some("p1".to_string()),
                "and the selection cell keeps the selection in force"
            );
            let (notice, _) = app
                .transient_notice
                .as_ref()
                .expect("the refused swap answers with a notice");
            let refusal = if driver_gone {
                "the driver has gone — nothing more can be sent"
            } else {
                "this session has no agent loop to command"
            };
            assert!(
                notice.contains(refusal),
                "the send's refusal stands as the answer: {notice}"
            );
            assert!(
                !notice.contains("selected"),
                "no selection notice for a command that never crossed: {notice}"
            );
        }
    }

    #[test]
    fn a_commit_verdict_drained_after_the_driver_adopted_another_session_leaves_the_cells_alone() {
        // A swap committed for A queues OverlayCommitted; before the panel
        // drains it the driver adopts B and writes B's cells. The panel's
        // config still stands on A, so the older verdict must write nothing
        // over B's.
        let mut config = dch_config::DchConfig::default();
        config.permissions.preset = Some("p1".to_string());
        config.permissions.presets.insert(
            "p1".to_string(),
            dch_permissions::Preset {
                rules: vec![dch_config::PermissionRuleConfig {
                    id: None,
                    outcome: dch_config::PermissionRuleOutcome::Deny,
                    tool: Some("Bash".to_string()),
                    shell_prefix: None,
                    path_glob: None,
                }],
            },
        );
        config.permissions.presets.insert(
            "p2".to_string(),
            dch_permissions::Preset {
                rules: vec![dch_config::PermissionRuleConfig {
                    id: None,
                    outcome: dch_config::PermissionRuleOutcome::Allow,
                    tool: Some("Bash".to_string()),
                    shell_prefix: None,
                    path_glob: None,
                }],
            },
        );
        let mut app = TuiApp::new(config.clone());
        let rules_cell =
            std::sync::Arc::new(std::sync::Mutex::new(config.permissions.engine_rules()));
        let preset_cell =
            std::sync::Arc::new(std::sync::Mutex::new(config.permissions.preset.clone()));
        app.set_permission_config_rules_cell(Some(std::sync::Arc::clone(&rules_cell)));
        app.set_permission_preset_cell(Some(std::sync::Arc::clone(&preset_cell)));
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        app.set_submit_tx(tx);
        app.preset_command(Some("p2"));
        // The driver adopted B meanwhile: its selection p1 and its rules
        // are what the cells hold when the panel gets to the older verdict.
        let adopted = config.permissions.engine_rules_at(Some("p1"));
        assert_ne!(
            adopted,
            app.config.permissions.engine_rules(),
            "the fixture: the panel's config still stands on the committed swap"
        );
        rules_cell
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone_from(&adopted);
        app.apply_session_update(SessionUpdate::OverlayCommitted {
            generation: app.config_state.overlay_generation,
        });
        assert_eq!(
            *rules_cell
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
            adopted,
            "the gate keeps reading the adopted session's rules"
        );
        assert_eq!(
            *preset_cell
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
            Some("p1".to_string()),
            "and its selection, never the one committed for the session it left"
        );
    }

    #[test]
    fn a_cache_no_session_claims_stands_for_a_panel_naming_none() {
        // A standalone panel names no session, and a cache stored under none
        // is its own: the one match a `None` on either side makes.
        let mut app = TuiApp::new(dch_config::DchConfig::default());
        let seen = Arc::new(std::sync::Mutex::new(Vec::<
            Option<Arc<Vec<loopctl::message::Message>>>,
        >::new()));
        let sink = Arc::clone(&seen);
        app.set_turn_end_hook(Box::new(move |_, machine| {
            sink.lock().expect("the record").push(machine.cloned());
        }));
        app.state
            .graduations
            .lock()
            .expect("the graduation lock")
            .push(crate::observer::Graduation::RunEnded {
                duration_ms: 1_000,
                success: true,
                boundary: 0,
            });
        app.state
            .turn_histories
            .lock()
            .expect("the history lock")
            .push(crate::observer::TurnPublication {
                passes: 0,
                boundary: 0,
                history: Arc::new(vec![loopctl::message::Message::user(
                    "the turn as it ended",
                )]),
            });
        *app.state.machine_history.lock().expect("the cache") =
            Some(crate::observer::MachineHistory {
                session: None,
                messages: Arc::new(vec![loopctl::message::Message::user("the fold")]),
            });
        app.drain_shared_state();
        let seen = seen.lock().expect("the record").clone();
        assert_eq!(seen.len(), 1, "one save for the turn");
        assert_eq!(
            seen[0].as_ref().expect("the hook reads a history")[0].text_content(),
            "the fold",
            "the cache no session claims stands for a panel naming none"
        );
    }

    #[test]
    fn a_restored_configuration_verdict_leaves_the_cells_the_driver_wrote_alone() {
        // A refused rebuild restores the layers the loop kept; the panel's
        // config may by then stand on a session the driver has already left,
        // and the restore writes nothing over the cells the driver's
        // adoption wrote.
        let mut config = dch_config::DchConfig::default();
        config.permissions.preset = Some("p1".to_string());
        config.permissions.presets.insert(
            "p1".to_string(),
            dch_permissions::Preset {
                rules: vec![dch_config::PermissionRuleConfig {
                    id: None,
                    outcome: dch_config::PermissionRuleOutcome::Deny,
                    tool: Some("Bash".to_string()),
                    shell_prefix: None,
                    path_glob: None,
                }],
            },
        );
        config.permissions.presets.insert(
            "p2".to_string(),
            dch_permissions::Preset {
                rules: vec![dch_config::PermissionRuleConfig {
                    id: None,
                    outcome: dch_config::PermissionRuleOutcome::Allow,
                    tool: Some("Bash".to_string()),
                    shell_prefix: None,
                    path_glob: None,
                }],
            },
        );
        let mut app = TuiApp::new(config.clone());
        let rules_cell =
            std::sync::Arc::new(std::sync::Mutex::new(config.permissions.engine_rules()));
        let preset_cell =
            std::sync::Arc::new(std::sync::Mutex::new(config.permissions.preset.clone()));
        app.set_permission_config_rules_cell(Some(std::sync::Arc::clone(&rules_cell)));
        app.set_permission_preset_cell(Some(std::sync::Arc::clone(&preset_cell)));
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        app.set_submit_tx(tx);
        app.preset_command(Some("p2"));
        let adopted = config.permissions.engine_rules_at(Some("p1"));
        rules_cell
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone_from(&adopted);
        app.apply_session_update(SessionUpdate::ConfigRestored {
            overlay: app.config_state.overlay.clone(),
            defaults: None,
            generation: 1,
        });
        assert_eq!(
            *rules_cell
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
            adopted,
            "the restore writes nothing over the adopted session's rules"
        );
        assert_eq!(
            *preset_cell
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
            Some("p1".to_string()),
            "and the selection cell keeps the adopted selection"
        );
    }

    #[test]
    fn a_landed_clear_leaves_the_cells_the_rotation_wrote_alone() {
        // The driver's clear re-seeds both cells before it publishes the fresh
        // id; the panel's config still stands on the ended session when the
        // landing drains, which must write nothing over them.
        let mut config = dch_config::DchConfig::default();
        config.permissions.preset = Some("p1".to_string());
        config.permissions.presets.insert(
            "p1".to_string(),
            dch_permissions::Preset {
                rules: vec![dch_config::PermissionRuleConfig {
                    id: None,
                    outcome: dch_config::PermissionRuleOutcome::Deny,
                    tool: Some("Bash".to_string()),
                    shell_prefix: None,
                    path_glob: None,
                }],
            },
        );
        config.permissions.presets.insert(
            "p2".to_string(),
            dch_permissions::Preset {
                rules: vec![dch_config::PermissionRuleConfig {
                    id: None,
                    outcome: dch_config::PermissionRuleOutcome::Allow,
                    tool: Some("Bash".to_string()),
                    shell_prefix: None,
                    path_glob: None,
                }],
            },
        );
        let mut app = TuiApp::new(config.clone());
        let rules_cell = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let preset_cell = std::sync::Arc::new(std::sync::Mutex::new(None));
        app.set_permission_config_rules_cell(Some(std::sync::Arc::clone(&rules_cell)));
        app.set_permission_preset_cell(Some(std::sync::Arc::clone(&preset_cell)));
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        app.set_submit_tx(tx);
        app.preset_command(Some("p2"));
        // The rotation wrote the fresh session's cells: a fresh layer that
        // refused p2 leaves the boot selection in force.
        let fresh = config.permissions.engine_rules_at(Some("p1"));
        assert_ne!(
            fresh,
            app.config.permissions.engine_rules(),
            "the fixture: the panel's config still stands on the ended session"
        );
        rules_cell
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone_from(&fresh);
        *preset_cell
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some("p1".to_string());
        app.land_clear_on_the_panel();
        assert_eq!(
            *rules_cell
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
            fresh,
            "the rules cell keeps the rotation's write"
        );
        assert_eq!(
            *preset_cell
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
            Some("p1".to_string()),
            "and the selection cell too"
        );
    }

    #[test]
    fn a_preset_the_driver_refuses_as_stale_leaves_the_cells_on_the_selection_it_kept() {
        let mut config = dch_config::DchConfig::default();
        config.permissions.preset = Some("p1".to_string());
        config.permissions.presets.insert(
            "p1".to_string(),
            dch_permissions::Preset {
                rules: vec![dch_config::PermissionRuleConfig {
                    id: None,
                    outcome: dch_config::PermissionRuleOutcome::Allow,
                    tool: Some("Bash".to_string()),
                    shell_prefix: None,
                    path_glob: None,
                }],
            },
        );
        config.permissions.presets.insert(
            "p2".to_string(),
            dch_permissions::Preset {
                rules: vec![dch_config::PermissionRuleConfig {
                    id: Some("no-push".to_string()),
                    outcome: dch_config::PermissionRuleOutcome::Deny,
                    tool: None,
                    shell_prefix: Some("git push".to_string()),
                    path_glob: None,
                }],
            },
        );
        let mut app = TuiApp::new(config.clone());
        let rules_cell =
            std::sync::Arc::new(std::sync::Mutex::new(config.permissions.engine_rules()));
        let preset_cell =
            std::sync::Arc::new(std::sync::Mutex::new(config.permissions.preset.clone()));
        app.set_permission_config_rules_cell(Some(std::sync::Arc::clone(&rules_cell)));
        app.set_permission_preset_cell(Some(std::sync::Arc::clone(&preset_cell)));
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        app.set_submit_tx(tx);
        app.preset_command(Some("p2"));
        assert!(
            matches!(rx.try_recv(), Ok(crate::queue::Submission::Command { .. })),
            "the selection crosses to the driver"
        );
        assert_eq!(
            *preset_cell
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
            Some("p1".to_string()),
            "and the cells wait for the verdict: the keystroke alone moves nothing"
        );
        let kept = dch_config::SessionOverlay::new();
        app.apply_session_update(SessionUpdate::ConfigRestored {
            overlay: kept,
            defaults: None,
            generation: 1,
        });
        assert_eq!(
            *preset_cell
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
            Some("p1".to_string()),
            "the refusal writes nothing: the cell keeps the selection the driver kept"
        );
        assert_eq!(
            *rules_cell
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
            config.permissions.engine_rules_at(Some("p1")),
            "and the gate reads that selection's rules, never p2's deny"
        );
    }

    #[test]
    fn a_preset_keyed_before_a_resume_marks_the_session_damaged_joins_no_rules() {
        // The damage is read under the adoption guard: a `/preset` waiting
        // for the guard while a live resume marks the session damaged reads
        // the damage and names the door in its notice. The holder thread is
        // that resume.
        let mut config = dch_config::DchConfig::default();
        config.permissions.preset = Some("p1".to_string());
        config.permissions.presets.insert(
            "p1".to_string(),
            dch_permissions::Preset {
                rules: vec![dch_config::PermissionRuleConfig {
                    id: None,
                    outcome: dch_config::PermissionRuleOutcome::Deny,
                    tool: Some("Bash".to_string()),
                    shell_prefix: None,
                    path_glob: None,
                }],
            },
        );
        config.permissions.presets.insert(
            "p2".to_string(),
            dch_permissions::Preset {
                rules: vec![dch_config::PermissionRuleConfig {
                    id: None,
                    outcome: dch_config::PermissionRuleOutcome::Allow,
                    tool: Some("Bash".to_string()),
                    shell_prefix: None,
                    path_glob: None,
                }],
            },
        );
        let mut app = TuiApp::new(config.clone());
        let rules_cell =
            std::sync::Arc::new(std::sync::Mutex::new(config.permissions.engine_rules()));
        let preset_cell = std::sync::Arc::new(std::sync::Mutex::new(None));
        app.set_permission_config_rules_cell(Some(std::sync::Arc::clone(&rules_cell)));
        app.set_permission_preset_cell(Some(std::sync::Arc::clone(&preset_cell)));
        let adoption_guard = std::sync::Arc::new(std::sync::Mutex::new(()));
        app.set_permission_adoption_guard(Some(std::sync::Arc::clone(&adoption_guard)));
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        app.set_submit_tx(tx);
        let memory = app.permission.permission_memory.clone();
        let (held_tx, held_rx) = std::sync::mpsc::channel::<()>();
        let guard = std::sync::Arc::clone(&adoption_guard);
        let holder = std::thread::spawn(move || {
            let _held = guard
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            held_tx.send(()).expect("the main thread listens");
            // Long enough for the command to reach the guard and wait;
            // the verdict lands while the guard is held, as a resume's
            // would.
            std::thread::sleep(std::time::Duration::from_millis(250));
            memory.adopt(Vec::new(), Vec::new(), true);
        });
        held_rx.recv().expect("the holder has the guard");
        app.preset_command(Some("p2"));
        holder.join().expect("the holder finishes");
        app.apply_session_update(SessionUpdate::OverlayCommitted {
            generation: app.config_state.overlay_generation,
        });
        assert_eq!(
            *rules_cell
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
            config.permissions.engine_rules(),
            "the rules cell still holds the boot preset's rules — the selection's allow was \
             not joined over the verdict"
        );
        assert_eq!(
            *preset_cell
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
            None,
            "the verdict records nothing: the driver's commit records the selection and \
             re-seeds tightened, as the loop takes it"
        );
        assert_eq!(
            app.config_state.overlay.get("permissions.preset"),
            Some(&toml::Value::String("p2".to_string())),
            "the selection rides the session's layer for the repair to seed from"
        );

        let notice = app
            .transient_notice
            .as_ref()
            .expect("the held swap answers with a notice");
        assert!(
            notice.0.contains("wait for /permissions repair"),
            "the notice names the door the rules wait at: {}",
            notice.0
        );
        assert!(
            adoption_guard.try_lock().is_ok(),
            "a finished swap always releases the adoption guard"
        );
    }

    #[test]
    fn a_preset_keyed_while_a_resume_s_verdict_is_still_out_touches_neither_cell() {
        // The driver landed a resume the display has not heard of: the
        // shared count stands ahead of the display's own. A /preset keyed
        // then resolves against the ended session's layers, and the driver
        // would refuse its snapshot — but the cells are written by the
        // display, and a refused snapshot restores the layers alone. So the
        // ownership is checked first: both cells keep the resumed
        // session's selection and rules, and the notice says to run it
        // again.
        let mut config = dch_config::DchConfig::default();
        config.permissions.preset = Some("p1".to_string());
        config.permissions.presets.insert(
            "p1".to_string(),
            dch_permissions::Preset {
                rules: vec![dch_config::PermissionRuleConfig {
                    id: None,
                    outcome: dch_config::PermissionRuleOutcome::Deny,
                    tool: Some("Bash".to_string()),
                    shell_prefix: None,
                    path_glob: None,
                }],
            },
        );
        config.permissions.presets.insert(
            "p2".to_string(),
            dch_permissions::Preset {
                rules: vec![dch_config::PermissionRuleConfig {
                    id: None,
                    outcome: dch_config::PermissionRuleOutcome::Allow,
                    tool: Some("Bash".to_string()),
                    shell_prefix: None,
                    path_glob: None,
                }],
            },
        );
        let mut app = TuiApp::new(config.clone());
        let rules_cell =
            std::sync::Arc::new(std::sync::Mutex::new(config.permissions.engine_rules()));
        let preset_cell = std::sync::Arc::new(std::sync::Mutex::new(None));
        app.set_permission_config_rules_cell(Some(std::sync::Arc::clone(&rules_cell)));
        app.set_permission_preset_cell(Some(std::sync::Arc::clone(&preset_cell)));
        // The driver's count moves as a landed resume's does; no verdict
        // follows, so the display's tally stays behind.
        app.state
            .overlay_generation
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        assert_ne!(
            app.state
                .overlay_generation
                .load(std::sync::atomic::Ordering::SeqCst),
            app.config_state.overlay_generation,
            "the fixture: the shared count stands ahead of the display's"
        );
        app.preset_command(Some("p2"));
        assert_eq!(
            *rules_cell
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
            config.permissions.engine_rules(),
            "the rules cell keeps the resumed session's rules"
        );
        assert_eq!(
            *preset_cell
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
            None,
            "and the selection cell is not written"
        );
        let notice = app
            .transient_notice
            .as_ref()
            .expect("the refused selection answers with a notice");
        assert!(
            notice
                .0
                .contains("the session is changing under that command — run it again"),
            "the notice says to run it again: {}",
            notice.0
        );
    }

    #[test]
    fn the_listing_names_the_selected_preset_rules_and_numbers_them() {
        // The gate evaluates the preset's rules beside the top-level
        // ones, so the listing shows both: the preset's rows marked
        // with their origin and numbered into the same sequence — and
        // `forget` on a preset row answers the configured wording, the
        // preset being config-side like the file's own rules.
        let mut config = dch_config::DchConfig::default();
        config.permissions.rules = vec![dch_config::PermissionRuleConfig {
            id: Some("no-env-writes".to_string()),
            outcome: dch_config::PermissionRuleOutcome::Deny,
            tool: None,
            shell_prefix: None,
            path_glob: Some("**/.env".to_string()),
        }];
        config.permissions.preset = Some("rust-dev".to_string());
        config.permissions.presets = std::collections::BTreeMap::from([(
            "rust-dev".to_string(),
            dch_permissions::Preset {
                rules: vec![dch_config::PermissionRuleConfig {
                    id: Some("deny-cargo-publish".to_string()),
                    outcome: dch_config::PermissionRuleOutcome::Deny,
                    tool: None,
                    shell_prefix: Some("cargo publish".to_string()),
                    path_glob: None,
                }],
            },
        )]);
        let mut app = TuiApp::new(config);

        app.permissions_command(None);
        let texts: Vec<String> = app
            .conversation()
            .iter()
            .filter_map(|message| match message {
                TuiMessage::System { text, .. } => Some(text.clone()),
                _ => None,
            })
            .collect();
        let joined = texts.join("\n");
        assert!(
            joined.contains("from preset rust-dev"),
            "the preset's rules are listed with their origin: {joined}"
        );
        assert!(
            joined.contains("2. deny shell_prefix cargo publish"),
            "the preset rule carries the number after the top-level rule: {joined}"
        );

        app.permissions_command(Some("forget 2"));
        let (notice, _) = app
            .transient_notice
            .as_ref()
            .expect("the preset-row ask answers with a notice");
        assert!(
            notice.contains("rule 2 is configured"),
            "a preset rule is config-side — forget answers the configured wording: {notice}"
        );
    }

    #[test]
    fn help_lists_the_palette_and_its_footer() {
        let mut app = TuiApp::new(dch_config::DchConfig::default());
        let out = command_output(&mut app, "/help");
        assert!(out.contains("In-session commands"), "got {out:?}");
        assert!(out.contains("/clear"), "the listing shows a known command");
        assert!(out.contains("/mode"), "the short mode door is listed");
        assert!(
            out.contains("/help <command>"),
            "the footer points at per-command help, got {out:?}"
        );
    }

    #[test]
    fn help_explains_one_command_and_flags_a_missing_topic() {
        let mut app = TuiApp::new(dch_config::DchConfig::default());
        let detail = command_output(&mut app, "/help model");
        assert!(detail.contains("/model"), "got {detail:?}");
        // An unknown topic points back at the list rather than inventing one.
        let miss = command_output(&mut app, "/help zzz");
        assert!(miss.contains("no command /zzz"), "got {miss:?}");
    }

    #[test]
    fn set_theme_applies_a_name_and_keeps_the_current_on_a_miss() {
        let mut app = TuiApp::new(dch_config::DchConfig::default());
        // `/theme nord` resolves through by_name; the palette's own `name` is
        // its display spelling ("Nord"), which is what the notice and field show.
        let hit = command_output(&mut app, "/theme nord");
        assert!(
            !hit.contains("theme set to"),
            "the switch is silent: {hit:?}"
        );
        assert_eq!(app.theme.name, "Nord");
        assert_eq!(
            app.config.display.theme, "nord",
            "the config and the file carry the registry key — the one spelling \
             /themes lists and the config documents, never the display name"
        );
        let miss = command_output(&mut app, "/theme notarealtheme");
        assert!(
            miss.contains("no theme named") && miss.contains("notarealtheme"),
            "the fold's refusal names the word and the listing: {miss:?}"
        );
        assert_eq!(app.theme.name, "Nord", "a miss keeps the current palette");
        assert_eq!(
            app.config.display.theme, "nord",
            "and a miss keeps the stored key"
        );
    }

    #[test]
    fn theme_without_a_name_steps_the_palette() {
        let mut app = TuiApp::new(dch_config::DchConfig::default());
        let before = app.theme.name;
        let out = command_output(&mut app, "/theme");
        assert!(
            !out.contains("theme preview"),
            "the step is silent — the palette change is the feedback: {out:?}"
        );
        assert_ne!(
            app.theme.name, before,
            "the bare command steps to the next palette"
        );
    }

    #[test]
    fn tab_completes_a_theme_argument_to_its_command_name() {
        // `/theme dark` then Tab offers the command spelling `dark_plus` — the
        // word `/theme` accepts and the config file writes, not the display
        // label ("Dark Plus"). Completion and the command share one
        // vocabulary.
        let mut app = TuiApp::new(dch_config::DchConfig::default());
        app.composer.input.set_text("/theme dark".to_string());
        assert!(app.complete_command_line(false));
        assert_eq!(app.composer.input.text(), "/theme dark_plus");
    }

    #[test]
    fn a_browse_left_by_clearing_restores_the_theme() {
        let mut app = TuiApp::new(dch_config::DchConfig::default());
        app.composer.input.set_text("/theme ".to_string());
        let original = app.theme.name;
        assert!(app.handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE)));
        assert!(
            app.theme.name != original,
            "the arrow previewed a different theme"
        );
        // Ctrl+C clears the draft; the browse is gone, the theme returns.
        assert!(app.handle_key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL)));
        assert_eq!(
            app.theme.name, original,
            "the browse the clear ended restores the session's theme"
        );
    }

    #[test]
    fn esc_on_a_popup_closes_it_and_the_next_esc_clears_the_draft() {
        // The two duties take one press each: the first Esc dismisses
        // the suggestion popup alone — the half-typed line it stood
        // over is the user's and survives — and only the second, with
        // no popup standing, clears the draft. A press that closed the
        // menu and consumed the draft in one stroke made dismissal
        // cost the line for a key the user aimed at the menu.
        let mut app = TuiApp::new(dch_config::DchConfig::default());
        app.composer.input.set_text("/the".to_string());
        let esc = KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE);
        assert!(
            app.handle_key(esc),
            "the standing popup is Esc's first duty"
        );
        assert!(
            !app.completion_popup_live(),
            "the popup is gone after one press"
        );
        assert_eq!(
            app.composer.input.text(),
            "/the",
            "the draft survives the popup's dismissal"
        );
        assert!(
            app.handle_key(esc),
            "the second Esc claims the now-bare composer"
        );
        assert!(
            app.composer.input.is_empty(),
            "the press with no popup standing clears the draft"
        );
        assert!(
            !app.handle_key(esc),
            "an empty composer leaves Esc unclaimed"
        );
    }

    #[test]
    fn models_without_profiles_says_the_model_renames_directly() {
        let mut app = TuiApp::new(dch_config::DchConfig::default());
        let out = command_output(&mut app, "/models");
        assert!(out.contains("no [[models]] configured"), "got {out:?}");
    }

    #[test]
    fn a_default_carrying_api_key_is_not_marked_differing() {
        // The differs mark compares raw values, not masked displays: a
        // secret the defaults carry is exactly what the session runs,
        // and bullets-on-both-sides must not mark it as changed.
        let mut defaults = dch_config::DchConfig::default();
        defaults.api.api_key = Some("sk-default".to_string());
        let mut app = TuiApp::new(defaults.clone());
        app.set_config_defaults(defaults);
        let out = command_output(&mut app, "/config");
        let row = out
            .lines()
            .find(|line| line.contains("api_key"))
            .expect("the api_key row shows");
        assert!(
            !row.contains('*'),
            "the default secret is not marked as differing: {row}"
        );
        assert!(
            row.contains("••••"),
            "the display still masks the value: {row}"
        );
    }

    #[test]
    fn config_lists_the_values_in_effect() {
        let mut app = TuiApp::new(dch_config::DchConfig::default());
        let out = command_output(&mut app, "/config");
        assert!(out.contains("Configuration in effect"), "got {out:?}");
        assert!(out.contains("model ="), "the model row shows, got {out:?}");
        // The legend names the three marks, and every row carries a
        // default column: the survey answers "why does this value run"
        // for every key, not only what runs.
        assert!(
            out.contains("s = set for this session")
                && out.contains("f = from a flag")
                && out.contains("* = differs from your default"),
            "the legend names every mark: {out:?}"
        );
        assert!(
            out.contains("(default:"),
            "each row shows the default beside the value: {out:?}"
        );
        assert!(
            out.contains("only changes by /setg"),
            "the footer names the default-changing command: {out:?}"
        );
    }

    #[test]
    fn a_session_set_with_a_loop_sends_the_rebuild_and_says_so() {
        // With a driver behind the panel, a rebuild-class /set crosses as a
        // reconfigure that asks for the build, and the notice says the
        // value was sent — the two say the same thing.
        let mut app = TuiApp::new(dch_config::DchConfig::default());
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        app.host.submit_tx = Some(tx);
        let out = command_output(&mut app, "/set auto_compact false");
        let crate::queue::Submission::Command {
            command: SessionCommand::Reconfigure { rebuild, .. },
        } = rx.try_recv().expect("the set crosses to the driver")
        else {
            panic!("a value command travels as a reconfigure")
        };
        assert!(
            rebuild,
            "auto_compact is a construction key: the build is asked for"
        );
        assert!(
            out.contains("sent to the running loop, this session keeps it"),
            "the notice names the send: {out:?}"
        );
    }

    #[test]
    fn a_session_set_without_a_loop_stores_its_key_and_says_nothing_took_it() {
        let mut app = TuiApp::new(dch_config::DchConfig::default());
        let out = command_output(&mut app, "/set auto_compact false");
        assert!(
            out.contains("stored with this session; no running loop to take it"),
            "the notice says what is true when it posts — nothing was there to take the \
             value: {out:?}"
        );
        assert!(
            !out.contains("sent to the running loop"),
            "and never claims a send that did not happen: {out:?}"
        );
        assert!(
            out.contains("/setg auto_compact"),
            "the notice names the command that would make it the default: {out:?}"
        );
        assert!(
            !app.config.runner.compaction.auto_compact,
            "the value runs for this session"
        );
        assert!(
            app.config_state.overlay.contains("runner.auto_compact"),
            "the key rides the session's own layer"
        );
        // And /unset hands back what the defaults gave.
        let out = command_output(&mut app, "/unset auto_compact");
        assert!(out.contains("restored to true"), "got {out:?}");
        assert!(
            app.config.runner.compaction.auto_compact,
            "the default is back"
        );
        assert!(
            !app.config_state.overlay.contains("runner.auto_compact"),
            "the overlay no longer states the key"
        );
    }

    #[test]
    fn unset_restores_an_absent_value_to_absence() {
        let mut app = TuiApp::new(dch_config::DchConfig::default());
        assert!(app.config.api.reasoning_effort.is_none(), "absent at rest");
        command_output(&mut app, "/set reasoning_effort high");
        assert_eq!(
            app.config.api.reasoning_effort.as_deref(),
            Some("high"),
            "the override stands in"
        );
        let out = command_output(&mut app, "/unset reasoning_effort");
        assert!(
            out.contains("restored to unset") && out.contains("your default"),
            "the restore names the absence and the scope it returned to: {out:?}"
        );
        assert!(
            app.config.api.reasoning_effort.is_none(),
            "the restore reaches the same absence the defaults spelled by omission, not the literal word"
        );
    }

    #[test]
    fn an_api_key_is_refused_for_one_session_and_named_at_the_file() {
        // A session file is copied and shared more casually than the
        // config file, so a credential is refused in session scope — the
        // refusal points at the defaults file and the environment, and
        // nothing is stored anywhere.
        let mut app = TuiApp::new(dch_config::DchConfig::default());
        let out = command_output(&mut app, "/set api_key sk-live");
        assert!(
            out.contains("not a session setting") && out.contains("/setg api_key"),
            "the refusal names the scopes a credential belongs in: {out:?}"
        );
        assert!(app.config.api.api_key.is_none(), "nothing stood in");
        assert!(
            !app.config_state.overlay.contains("api.api_key"),
            "the overlay carries no credential"
        );
        // /setg is the door that accepts one, and the survey masks it.
        let dir = tempfile::tempdir().expect("tempdir");
        let file = dir.path().join("config.toml");
        std::fs::write(&file, "# mine\n[api]\nmodel = \"m\"\n").expect("the file stands");
        let mut global = app;
        global.set_defaults_target(Some(DefaultsTarget {
            source: Some(file.clone()),
            dir: dir.path().to_path_buf(),
        }));
        let out = command_output(&mut global, "/setg api_key sk-live");
        assert!(
            out.contains("now your default") && !out.contains("sk-live"),
            "the echo masks the credential it landed: {out:?}"
        );
        let written = std::fs::read_to_string(&file).expect("the file reads");
        assert!(
            written.contains("sk-live") && written.contains("# mine"),
            "the credential landed in the file, comments intact: {written}"
        );
    }

    #[test]
    fn sessions_parse_and_refuse_under_a_run() {
        let commands::Parsed::Command(command) = commands::parse("/sessions") else {
            panic!("the bare spelling is the whole command");
        };
        assert!(matches!(command, Command::Sessions));
        assert!(
            matches!(
                commands::parse("/sessions now"),
                commands::Parsed::Misused { .. }
            ),
            "the command takes no argument"
        );

        let mut app = TuiApp::new(dch_config::DchConfig::default());
        app.state
            .agent_running
            .store(true, std::sync::atomic::Ordering::SeqCst);
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        app.set_submit_tx(tx);
        let out = command_output(&mut app, "/sessions");
        assert!(
            out.contains("commands run between turns"),
            "the picker asks between turns, like every conversation mover: {out:?}"
        );
        assert!(rx.try_recv().is_err(), "no listing travels under a run");
    }

    #[test]
    fn a_clear_on_a_driverless_host_drops_the_expansions_with_the_conversation() {
        // The sibling wholesale replacement: `/clear` on a host with no
        // driver has no adoption reply to drop the position-keyed state
        // later, so the clear itself must — a thinking section expanded
        // at m1b0 in the cleared conversation must not greet the new
        // conversation's block at that position already open, and the
        // bake must restart from the empty transcript rather than
        // splice the cleared rows under whatever lands next.
        let mut app = TuiApp::new(dch_config::DchConfig::default());
        let now = chrono::Utc::now();
        app.push_message(TuiMessage::User {
            text: "the cleared conversation's prompt".to_string(),
            timestamp: now,
            steered: false,
            unsent: false,
        });
        app.push_message(TuiMessage::Assistant {
            blocks: vec![crate::message::ContentBlock::Thinking {
                text: "the cleared turn thought".to_string(),
                redacted: false,
                duration_ms: 0,
            }],
            timestamp: now,
            duration_ms: None,
        });
        app.expansion.expanded_thinking.insert("m1b0".to_string());
        app.expansion.expanded_compactions.insert("m0".to_string());
        assert!(
            app.host.submit_tx.is_none(),
            "fixture premise: no driver answers the clear"
        );
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(80, 24)).expect("terminal");
        terminal.draw(|frame| app.render(frame)).expect("draw");
        assert!(
            app.bake.conversation_baked_through >= 1,
            "fixture premise: the conversation about to be cleared rendered a warm bake"
        );
        let out = command_output(&mut app, "/clear");
        assert!(out.contains("session cleared"), "the clear ran: {out:?}");
        assert!(
            app.conversation.is_empty(),
            "the conversation cleared on the spot"
        );
        assert!(
            app.expansion.expanded_thinking.is_empty()
                && app.expansion.expanded_compactions.is_empty(),
            "the position-keyed expansions died with the rows they named"
        );
        assert_eq!(
            app.bake.conversation_baked_through, 0,
            "the bake restarted from the empty transcript"
        );
    }

    #[test]
    fn the_model_picker_walks_enter_switches_and_esc_closes() {
        // The model picker's contract, the session picker's own
        // shape: the arrows walk the configured entries, Enter
        // switches the session onto the walked-to model and closes
        // the sheet, and Esc closes it switching nothing.
        let config = dch_config::DchConfig {
            models: vec![
                dch_config::ModelProfile {
                    model: "first-model".to_string(),
                    ..dch_config::ModelProfile::default()
                },
                dch_config::ModelProfile {
                    model: "second-model".to_string(),
                    ..dch_config::ModelProfile::default()
                },
            ],
            ..dch_config::DchConfig::default()
        };
        let mut app = TuiApp::new(config);
        command_output(&mut app, "/models");
        assert!(
            app.pickers.model_picker.is_some(),
            "the configured entries open the picker"
        );
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        app.set_submit_tx(tx);
        let down = KeyEvent::new(KeyCode::Down, KeyModifiers::NONE);
        let enter = KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE);
        let esc = KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE);
        assert!(
            app.handle_key(down),
            "the arrows are the picker's while it stands"
        );
        assert!(app.handle_key(enter), "Enter takes the row");
        assert!(
            app.pickers.model_picker.is_none(),
            "switching closes the picker"
        );
        let sent = rx
            .try_recv()
            .expect("Enter handed the row to the switch lane");
        let crate::queue::Submission::Command { command } = sent else {
            panic!("the picker's Enter sends a command, got {sent:?}")
        };
        let SessionCommand::Model { name } = command else {
            panic!("the chosen row travels as a model switch, got {command:?}")
        };
        assert_eq!(
            name, "second-model",
            "the walked-to row is the one that switches"
        );
        command_output(&mut app, "/models");
        assert!(app.pickers.model_picker.is_some());
        assert!(app.handle_key(esc), "Esc is the picker's");
        assert!(
            app.pickers.model_picker.is_none(),
            "Esc closes the picker switching nothing"
        );
        assert!(
            rx.try_recv().is_err(),
            "the Esc closed the sheet without spending a switch"
        );
    }

    #[test]
    fn the_session_picker_walks_and_enter_resumes_the_chosen_row() {
        let mut app = TuiApp::new(dch_config::DchConfig::default());
        let rows = vec![
            SessionPick {
                id: "11111111-1111-1111-1111-111111111111".to_string(),
                model: "newest-model".to_string(),
                saved_at: chrono::Utc::now(),
                prompts: 3,
                title: None,
                workdir: None,
            },
            SessionPick {
                id: "22222222-2222-2222-2222-222222222222".to_string(),
                model: "older-model".to_string(),
                saved_at: chrono::Utc::now(),
                prompts: 7,
                title: None,
                workdir: None,
            },
        ];
        app.apply_session_update(SessionUpdate::SessionCatalog { rows });
        assert!(
            app.pickers.session_picker.is_some(),
            "a catalog with rows opens the picker"
        );
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        app.set_submit_tx(tx);

        let down = KeyEvent::new(KeyCode::Down, KeyModifiers::NONE);
        let enter = KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE);
        let esc = KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE);
        assert!(
            app.handle_key(down),
            "the arrows are the picker's while it stands"
        );
        assert!(app.handle_key(enter), "Enter takes the row");
        assert!(
            app.pickers.session_picker.is_none(),
            "resuming closes the picker"
        );
        let sent = rx
            .try_recv()
            .expect("Enter handed the row to the resume lane");
        let crate::queue::Submission::Command { command } = sent else {
            panic!("the picker's Enter sends a command, got {sent:?}")
        };
        let SessionCommand::Resume { id } = command else {
            panic!("the chosen row travels as a resume, got {command:?}")
        };
        assert_eq!(
            id, "22222222-2222-2222-2222-222222222222",
            "the walked-to row is the one that resumes"
        );

        // An empty catalog says so without opening a sheet, and Esc
        // closes a standing picker.
        app.apply_session_update(SessionUpdate::SessionCatalog { rows: Vec::new() });
        assert!(
            app.pickers.session_picker.is_none(),
            "an empty catalog never opens the sheet"
        );
        app.apply_session_update(SessionUpdate::SessionCatalog {
            rows: vec![SessionPick {
                id: "33333333-3333-3333-3333-333333333333".to_string(),
                model: "m".to_string(),
                saved_at: chrono::Utc::now(),
                prompts: 1,
                title: None,
                workdir: None,
            }],
        });
        assert!(app.pickers.session_picker.is_some());
        assert!(app.handle_key(esc), "Esc is the picker's");
        assert!(
            app.pickers.session_picker.is_none(),
            "Esc closes the picker"
        );
    }

    #[test]
    fn resume_refuses_while_a_run_is_in_flight() {
        let mut app = TuiApp::new(dch_config::DchConfig::default());
        app.state
            .agent_running
            .store(true, std::sync::atomic::Ordering::SeqCst);
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        app.set_submit_tx(tx);
        let id = uuid::Uuid::new_v4().to_string();
        let out = command_output(&mut app, &format!("/resume {id}"));
        assert!(
            out.contains("commands run between turns"),
            "the registry's refusal promise holds: {out:?}"
        );
        assert!(
            rx.try_recv().is_err(),
            "nothing travels to the driver under a run"
        );
    }

    #[test]
    fn a_set_of_an_operator_key_is_refused_and_names_the_operator_s_door() {
        // The operator's keys are not session settings: a layer carrying one
        // would be cut on restore, so /set never puts it there — the
        // credential's own wording aside, each is refused by name with /setg
        // pointed at, and nothing reaches the layer or the driver. The same
        // rule answers on restore, so the two surfaces cannot disagree.
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let mut app = TuiApp::new(dch_config::DchConfig::default());
        app.set_submit_tx(tx);
        for (key, value, path) in [
            ("base_url", "http://127.0.0.1:8080/v1", "api.base_url"),
            ("copy_command", "wl-copy", "display.copy_command"),
            ("redact_secrets", "false", "security.redact_secrets"),
            ("log_level", "debug", "telemetry.level"),
            ("json_logs", "true", "telemetry.json_logs"),
            ("telemetry_detail", "debug", "telemetry.detail"),
        ] {
            app.run_command(Command::Set {
                key: key.to_string(),
                value: value.to_string(),
            });
            let said = app.transient_notice.as_ref().map(|(text, _)| text.clone());
            assert!(
                said.as_deref()
                    .is_some_and(|text| text.contains(&format!("/setg {key} {value}"))),
                "{key}: the notice names the operator's door: {said:?}"
            );
            assert!(
                said.as_deref()
                    .is_some_and(|text| text.contains("not a session's")),
                "{key}: and says why: {said:?}"
            );
            assert!(
                !app.config_state.overlay.contains(path),
                "{key}: the layer never holds it"
            );
            assert!(
                rx.try_recv().is_err(),
                "{key}: nothing crosses to the driver"
            );
        }
    }

    #[test]
    fn a_set_value_is_overridable_and_unset_restores_the_original() {
        let mut app = TuiApp::new(dch_config::DchConfig::default());
        // Default verbosity is Normal; set it to Verbose, then undo exactly.
        command_output(&mut app, "/set verbosity verbose");
        assert!(
            matches!(app.display.verbosity, dch_config::Verbosity::Verbose),
            "the set applies to the live display"
        );
        let out = command_output(&mut app, "/unset verbosity");
        assert!(out.contains("restored"), "got {out:?}");
        assert!(
            !matches!(app.display.verbosity, dch_config::Verbosity::Verbose),
            "unset reverts to the value before the override"
        );
    }

    #[test]
    fn unset_of_a_never_overridden_key_says_so() {
        let mut app = TuiApp::new(dch_config::DchConfig::default());
        let out = command_output(&mut app, "/unset theme");
        assert!(out.contains("no session override"), "got {out:?}");
    }

    #[test]
    fn a_resume_target_that_is_not_a_session_id_is_refused_locally() {
        // The driver's load keys on the id alone, so a target that is not
        // one is refused before anything is sent: the notice names the
        // shape /resume takes, and the channel carries nothing.
        let mut app = TuiApp::new(dch_config::DchConfig::default());
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        app.set_submit_tx(tx);
        let out = command_output(&mut app, "/resume 7");
        assert!(out.contains("not a session id"), "got {out:?}");
        assert!(
            rx.try_recv().is_err(),
            "a malformed target sends the driver nothing"
        );
        let bare = command_output(&mut app, "/resume");
        assert!(bare.contains("which session?"), "got {bare:?}");
    }

    #[test]
    fn a_well_formed_resume_target_sends_the_driver_the_swap() {
        // The live swap's send half: an id that parses travels to the
        // driver untouched, and the transcript stays free of
        // slash-command rows.
        let mut app = TuiApp::new(dch_config::DchConfig::default());
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        app.set_submit_tx(tx);
        let id = uuid::Uuid::new_v4().to_string();
        let out = command_output(&mut app, &format!("/resume {id}"));
        assert!(out.contains("resuming"), "got {out:?}");
        let sent = rx
            .try_recv()
            .expect("the resume command reaches the driver");
        assert!(
            matches!(
                sent,
                crate::queue::Submission::Command {
                    command: crate::queue::SessionCommand::Resume { .. }
                }
            ),
            "the driver gets the live swap: {sent:?}"
        );
    }

    #[test]
    fn the_help_listing_renders_in_the_registrys_grouped_order() {
        // The palette's own order is the listing's order: /help renders
        // the registry grouped by category without sorting anything of
        // its own, so the two cannot drift apart.
        let mut app = TuiApp::new(dch_config::DchConfig::default());
        let out = command_output(&mut app, "/help");
        let help_at = out.find("Help:").expect("the Help heading leads");
        let sessions_at = out.find("Sessions:").expect("the Sessions heading follows");
        let appearance_at = out
            .find("Appearance:")
            .expect("the Appearance heading sits mid-list");
        let config_at = out
            .find("Configuration:")
            .expect("the Configuration heading trails");
        let context_at = out.find("Context:").expect("the Context heading closes");
        assert!(
            help_at < sessions_at
                && sessions_at < appearance_at
                && appearance_at < config_at
                && config_at < context_at,
            "the listing keeps the palette's deliberate order: {out:?}"
        );
    }

    #[test]
    fn a_mode_move_is_session_state_and_touches_no_directory() {
        // The mode is session state: `/set permission_mode` moves the
        // live config and rides the session's overlay — the user's
        // config directory never hears of it, so what one session chose
        // cannot govern the next. A later display `/set` writes nothing
        // either: no value command touches the file.
        let dir = tempfile::tempdir().expect("persist tempdir");
        let mut app = TuiApp::new(dch_config::DchConfig::default());
        app.set_defaults_target(Some(DefaultsTarget {
            source: None,
            dir: dir.path().to_path_buf(),
        }));
        app.set_config_command("permission_mode", "interactive");
        assert_eq!(
            app.config.runner.permission_mode,
            dch_config::PermissionMode::Interactive,
            "the mode moves for this session"
        );
        assert!(
            app.config_state.overlay.contains("runner.permission_mode"),
            "the mode rides the session's own layer"
        );
        assert!(
            std::fs::read_dir(dir.path())
                .expect("the target dir")
                .next()
                .is_none(),
            "a mode move writes nothing to the config directory"
        );

        command_output(&mut app, "/set verbosity quiet");
        assert!(
            std::fs::read_dir(dir.path())
                .expect("the target dir")
                .next()
                .is_none(),
            "no value command writes the file — /setg is the only writer"
        );
    }

    #[test]
    fn an_unset_writes_no_file_and_restores_the_default() {
        // The undo is session-scoped like the change it undoes: /unset
        // takes the key off the session's layer and nothing is written —
        // a restart cannot resurrect an override that never left the
        // session, because it never reached the file.
        let dir = tempfile::tempdir().expect("tempdir");
        let mut app = TuiApp::new(dch_config::DchConfig::default());
        app.set_defaults_target(Some(DefaultsTarget {
            source: None,
            dir: dir.path().to_path_buf(),
        }));
        command_output(&mut app, "/set max_turns 42");
        let out = command_output(&mut app, "/unset max_turns");
        assert!(out.contains("restored to 200"), "got {out:?}");
        assert_eq!(app.config.runner.max_turns, 200, "the default runs again");
        assert!(
            std::fs::read_dir(dir.path())
                .expect("the target dir")
                .next()
                .is_none(),
            "an unset writes nothing — the override never left the session"
        );
    }

    #[test]
    fn a_set_stores_the_key_alone_and_the_rest_stays_inherited() {
        // The overlay is the sparse ledger: one `/set` stores one key,
        // and the session follows the defaults for everything it never
        // stated — including a default changed after the set, which a
        // stored whole config would have frozen out.
        let mut app = TuiApp::new(dch_config::DchConfig::default());
        command_output(&mut app, "/set max_turns 42");
        let entries = app.config_state.overlay.entries();
        assert_eq!(
            entries,
            vec![("runner.max_turns".to_string(), toml::Value::Integer(42))],
            "one key set is one key stored: {entries:?}"
        );
        assert_eq!(app.config.runner.max_turns, 42);
        assert_eq!(
            app.config.display.theme,
            dch_config::DchConfig::default().display.theme,
            "the keys the session never stated read the defaults"
        );
    }

    #[test]
    fn a_preset_selection_is_session_state_and_never_reaches_the_file() {
        // Pinned at the panel: a swap a loop took rides the session's own
        // layer — a resume keeps it — and the defaults file never hears of
        // it, so a restart and every fresh session resolve under the
        // configuration's own selection, exactly what the command's doc
        // promises. A `preset` key in the file would mean the
        // session-scoped choice leaked into the defaults.
        let dir = tempfile::tempdir().expect("tempdir");
        let file = dir.path().join("config.toml");
        std::fs::write(&file, "# presets live here\n").expect("the file stands");
        let live = dch_config::DchConfig::from_toml_str(concat!(
            "[permissions.presets.rust-dev]\n",
            "rules = [{ outcome = \"allow\", shell_prefix = \"cargo test\" }]\n",
        ))
        .expect("a preset table parses");
        let mut app = TuiApp::new(live);
        app.set_defaults_target(Some(DefaultsTarget {
            source: Some(file.clone()),
            dir: dir.path().to_path_buf(),
        }));
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        app.set_submit_tx(tx);
        command_output(&mut app, "/preset rust-dev");
        assert_eq!(
            app.config.permissions.preset.as_deref(),
            Some("rust-dev"),
            "the selection takes in the session"
        );
        assert!(
            app.config_state.overlay.contains("permissions.preset"),
            "the selection rides the session's own layer"
        );
        assert_eq!(
            std::fs::read_to_string(&file).expect("the file reads"),
            "# presets live here\n",
            "the defaults file is untouched by a preset selection"
        );
    }

    #[test]
    fn a_setg_of_a_model_that_names_no_entry_is_refused_naming_them() {
        // The closed set on the defaults route: with `[[models]]` declared,
        // a default model must name one of them — the same rule `--model`
        // and `/model` enforce — or every later launch would silently run
        // the first entry while the file claims otherwise.
        let dir = tempfile::tempdir().expect("tempdir");
        let file = dir.path().join("config.toml");
        std::fs::write(&file, "[[models]]\nmodel = \"glm-5.3\"\n").expect("the file stands");
        let config = dch_config::DchConfig {
            models: vec![dch_config::ModelProfile {
                model: "glm-5.3".to_string(),
                ..dch_config::ModelProfile::default()
            }],
            ..dch_config::DchConfig::default()
        };
        let mut app = TuiApp::new(config.clone());
        app.set_config_defaults(config);
        app.set_defaults_target(Some(DefaultsTarget {
            source: Some(file.clone()),
            dir: dir.path().to_path_buf(),
        }));
        let out = command_output(&mut app, "/setg model cloude-haiku");
        assert!(
            out.contains("could not set the default model") && out.contains("glm-5.3"),
            "the refusal names the entries that exist: {out:?}"
        );
        let written = std::fs::read_to_string(&file).expect("the file reads");
        assert!(
            !written.contains("cloude-haiku"),
            "the typo never lands in the file: {written}"
        );
        // A name one entry declares lands.
        let out = command_output(&mut app, "/setg model GLM-5.3");
        assert!(
            out.contains("now your default"),
            "the closed set ignores case and lands: {out:?}"
        );
    }

    #[test]
    fn a_clear_whose_fresh_layers_do_not_resolve_keeps_the_config_the_loop_runs() {
        // The clear's one silent arm, pinned: the fresh session's layers are
        // the file's defaults under an empty overlay, and when those do not
        // resolve — defaults that fail their own validation — the panel keeps
        // the config it had, which is the one the loop keeps too (the loop's
        // own notice names that refusal). The ended session's layers drop all
        // the same: the fresh session is not left running the ended one's
        // choices because its config could not be rebuilt.
        let mut config = dch_config::DchConfig::default();
        config.runner.read_max_bytes = 60_000;
        config.runner.max_tool_output_chars = 50_000;
        let mut app = TuiApp::new(config.clone());
        app.set_config_defaults(config);
        app.config_state
            .overlay
            .set("display.theme", toml::Value::String("nord".to_string()));
        app.land_clear_on_the_panel();
        assert!(
            !app.config_state.overlay.contains("display.theme"),
            "the ended session's layer is dropped, resolve or not"
        );
        assert_eq!(
            app.config.runner.read_max_bytes, 60_000,
            "and the config is the one that stood — the loop's own fallback"
        );
    }

    /// A live resume's update: no transcript, the given layer and mode.
    fn resumed_update(
        overlay: dch_config::SessionOverlay,
        mode: dch_config::PermissionMode,
    ) -> SessionUpdate {
        SessionUpdate::Resumed {
            id: "11111111-1111-1111-1111-111111111111".to_string(),
            transcript: Vec::new(),
            tokens: crate::queue::ResumedTokens {
                cumulative_input: 0,
                cumulative_output: 0,
                last_input: 0,
                context_tokens: 0,
            },
            permission_mode: mode,
            overlay,
            history: Vec::new(),
            generation: 0,
        }
    }

    /// A defaults file written fresh, with its path and the target naming it.
    fn file_target(text: &str) -> (tempfile::TempDir, std::path::PathBuf, DefaultsTarget) {
        let dir = tempfile::tempdir().expect("tempdir");
        let file = dir.path().join("config.toml");
        std::fs::write(&file, text).expect("the file stands");
        let target = DefaultsTarget {
            source: Some(file.clone()),
            dir: dir.path().to_path_buf(),
        };
        (dir, file, target)
    }

    /// Take the next `Reconfigure` off the driver channel and return its stamp.
    fn reconfigure_stamp(
        rx: &mut tokio::sync::mpsc::UnboundedReceiver<crate::queue::Submission>,
    ) -> u64 {
        let crate::queue::Submission::Command {
            command: SessionCommand::Reconfigure { generation, .. },
        } = rx.try_recv().expect("the set crosses to the driver")
        else {
            panic!("a value command travels as a reconfigure")
        };
        generation
    }

    #[test]
    fn a_launch_model_flag_refuses_the_model_switch_before_it_leaves() {
        // `--model` stands for the whole run: `/model` beneath it is
        // refused on the spot — the resolution would keep the flag's model,
        // and a sent switch could only relabel the session.
        let mut app = TuiApp::new(dch_config::DchConfig::default());
        let mut flags = dch_config::SessionOverlay::new();
        flags.set("api.model", toml::Value::String("flag-model".to_string()));
        app.set_config_flags(flags);
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        app.host.submit_tx = Some(tx);
        let out = command_output(&mut app, "/model other-model");
        assert!(
            out.contains("--model flag-model") && out.contains("outranks /model"),
            "the refusal names the flag and its precedence: {out}"
        );
        assert!(rx.try_recv().is_err(), "nothing crosses to the driver");
        assert!(
            !app.session_overlay().contains("api.model"),
            "nothing lands on the session's layer"
        );
    }

    #[test]
    fn a_setg_under_a_launch_flag_says_the_session_keeps_the_flag_s_value() {
        // The notice names the value this session runs: a launch flag
        // outranks the new default, so the session does not follow it even
        // though the default itself lands.
        let (_dir, file, target) = file_target("[display]\ntheme = \"dch\"\n");
        let mut app = TuiApp::new(dch_config::DchConfig::default());
        app.set_defaults_target(Some(target));
        let mut flags = dch_config::SessionOverlay::new();
        flags.set("display.theme", toml::Value::String("nord".to_string()));
        app.set_config_flags(flags);
        let out = command_output(&mut app, "/setg theme gruvbox_dark");
        assert!(
            out.contains("now your default")
                && out.contains("keeps the launch flag's value")
                && !out.contains("follows it"),
            "the notice names the flag, not a session that follows: {out}"
        );
        assert_eq!(
            app.config.display.theme, "nord",
            "the flag's theme is what runs"
        );
        assert!(
            std::fs::read_to_string(&file)
                .expect("the file reads")
                .contains("gruvbox_dark"),
            "the default itself landed in the file"
        );
    }

    #[test]
    fn an_unsetg_drops_the_default_and_names_what_runs_now() {
        // `/unsetg` on a key the file carries: the key leaves the file in
        // place, the defaults follow, and the notice names the value in
        // effect — the built-in one here, since neither the overlay nor a
        // flag states the key.
        let built_in = dch_config::DchConfig::default().display.theme;
        let (_dir, file, target) = file_target("# mine\n[display]\ntheme = \"nord\"\n");
        let mut app = TuiApp::new(dch_config::DchConfig::default());
        app.set_defaults_target(Some(target));
        let out = command_output(&mut app, "/unsetg theme");
        assert!(
            out.contains("theme dropped")
                && out.contains(&format!("{built_in} is the default in effect now")),
            "the notice names the value in effect: {out}"
        );
        let written = std::fs::read_to_string(&file).expect("the file reads");
        assert!(
            written.contains("# mine") && !written.contains("theme"),
            "the key left the file and the comment stayed: {written}"
        );
        assert_eq!(
            app.config_state.defaults.display.theme, built_in,
            "the defaults follow the file as it now stands"
        );
        assert_eq!(
            app.config.display.theme, built_in,
            "and so does the session"
        );
    }

    #[test]
    fn an_unsetg_of_the_model_names_the_entry_the_file_now_selects() {
        // Dropping `[api] model` does not reach a built-in: with entries
        // declared the file selects its top entry, and the notice names
        // that entry rather than claiming a built-in default.
        let text =
            "[api]\nmodel = \"b\"\n\n[[models]]\nmodel = \"a\"\n\n[[models]]\nmodel = \"b\"\n";
        let (_dir, file, target) = file_target(text);
        let loaded = dch_config::DchConfig::from_toml_str(text).expect("the fixture parses");
        let mut app = TuiApp::new(loaded.clone());
        app.set_config_defaults(loaded);
        app.set_defaults_target(Some(target));
        let out = command_output(&mut app, "/unsetg model");
        assert!(
            out.contains("model dropped") && out.contains("a is the default in effect now"),
            "the notice names the entry the file now selects: {out}"
        );
        assert_eq!(
            app.config.api.model, "a",
            "the session resolves the file's top entry without the dropped key"
        );
        let written = std::fs::read_to_string(&file).expect("the file reads");
        assert!(
            dch_config::DchConfig::from_toml_str(&written)
                .expect("the file still parses")
                .api
                .model
                .is_empty(),
            "the file no longer names a model of its own: {written}"
        );
    }

    #[test]
    fn an_unsetg_keeps_the_session_s_own_and_the_launch_flag_s_values() {
        // A dropped default does not reach a value the session states or a
        // flag holds: the session keeps it, and the notice names which.
        let (_dir, _file, target) = file_target("[display]\ntheme = \"dch\"\n");
        let mut app = TuiApp::new(dch_config::DchConfig::default());
        app.set_defaults_target(Some(target));
        command_output(&mut app, "/set theme nord");
        let out = command_output(&mut app, "/unsetg theme");
        assert!(
            out.contains("this session keeps its own nord"),
            "an override outranks the dropped default: {out}"
        );
        assert_eq!(app.config.display.theme, "nord");

        let (_dir, _file, target) = file_target("[display]\ntheme = \"dch\"\n");
        let mut app = TuiApp::new(dch_config::DchConfig::default());
        app.set_defaults_target(Some(target));
        let mut flags = dch_config::SessionOverlay::new();
        flags.set(
            "display.theme",
            toml::Value::String("gruvbox_dark".to_string()),
        );
        app.set_config_flags(flags);
        let out = command_output(&mut app, "/unsetg theme");
        assert!(
            out.contains("keeps the launch flag's value"),
            "a launch flag outranks the dropped default too: {out}"
        );
        assert_eq!(app.config.display.theme, "gruvbox_dark");
    }

    #[test]
    fn an_unsetg_of_an_absent_default_writes_nothing() {
        // A key the file never carried is a no-op said aloud: the file is
        // not rewritten for it, byte for byte.
        let original = "# mine\n[display]\nverbosity = \"quiet\"\n";
        let (_dir, file, target) = file_target(original);
        let mut app = TuiApp::new(dch_config::DchConfig::default());
        app.set_defaults_target(Some(target));
        let out = command_output(&mut app, "/unsetg theme");
        assert!(
            out.contains("theme has no default in your file to drop"),
            "the no-op is said, not silently taken: {out}"
        );
        assert_eq!(
            std::fs::read_to_string(&file).expect("the file reads"),
            original,
            "a no-op rewrite is no rewrite"
        );
    }

    #[test]
    fn an_unsetg_without_a_wired_file_is_refused() {
        // No defaults file wired — a bare app — refuses rather than writing
        // anywhere.
        let mut app = TuiApp::new(dch_config::DchConfig::default());
        let out = command_output(&mut app, "/unsetg theme");
        assert!(
            out.contains("no defaults file is wired"),
            "the refusal names what is missing: {out}"
        );
    }

    #[test]
    fn a_live_resume_moves_the_rendered_display_with_the_resumed_session() {
        // The resumed session's own values are what the panel holds and
        // renders. A theme the previous session set gives way on the
        // palette itself, not only in the config, and a theme the resumed
        // session set takes the palette the same way.
        let built_in = dch_config::DchConfig::default().display.theme;
        let mut app = TuiApp::new(dch_config::DchConfig::default());
        command_output(&mut app, "/set theme nord");
        assert_eq!(
            app.theme().name,
            "Nord",
            "fixture premise: the previous session's palette is on screen"
        );
        app.apply_session_update(resumed_update(
            dch_config::SessionOverlay::new(),
            dch_config::PermissionMode::Auto,
        ));
        assert_eq!(
            app.config.display.theme, built_in,
            "the panel holds the resumed session's value"
        );
        assert_eq!(
            app.theme().name,
            crate::theme::Theme::by_name(&built_in)
                .expect("the default theme resolves")
                .name,
            "and renders it"
        );

        let mut overlay = dch_config::SessionOverlay::new();
        overlay.set(
            "display.theme",
            toml::Value::String("gruvbox_dark".to_string()),
        );
        app.apply_session_update(resumed_update(overlay, dch_config::PermissionMode::Auto));
        assert_eq!(
            app.theme().name,
            crate::theme::Theme::by_name("gruvbox_dark")
                .expect("the fixture theme resolves")
                .name,
            "a theme the resumed session set takes the palette"
        );
    }

    #[test]
    fn a_damaged_restore_is_shown_the_mode_the_gate_enforces() {
        // The update carries the mode the cell enforces after the damage
        // fallback; the resumed layer states the session's standing mode.
        // The panel reports the enforced one, as the driver's config does.
        let mut app = TuiApp::new(dch_config::DchConfig::default());
        let mut standing = dch_config::SessionOverlay::new();
        standing.set(
            "runner.permission_mode",
            toml::Value::String("auto".to_string()),
        );
        app.apply_session_update(resumed_update(
            standing,
            dch_config::PermissionMode::Interactive,
        ));
        assert_eq!(
            app.config.runner.permission_mode,
            dch_config::PermissionMode::Interactive,
            "the display names the mode the gate runs, not the saved layer's"
        );
    }

    #[test]
    fn a_clear_s_confirmation_dates_the_next_snapshot_behind_the_rotation() {
        // The rotation is a driver-side change the panel applies when the
        // fresh id lands: a value command keyed before that carries the
        // older count and is declined by the driver, and one keyed after
        // carries the new count and is adopted.
        let mut app = TuiApp::new(dch_config::DchConfig::default());
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        app.host.submit_tx = Some(tx);
        app.run_command(Command::Clear);
        let crate::queue::Submission::Command {
            command: SessionCommand::Clear,
        } = rx.try_recv().expect("the clear crosses to the driver")
        else {
            panic!("a clear travels as a command")
        };
        command_output(&mut app, "/set max_turns 7");
        assert_eq!(
            reconfigure_stamp(&mut rx),
            0,
            "keyed before the confirmation, the snapshot predates the rotation"
        );
        app.apply_session_update(SessionUpdate::SessionId {
            id: "22222222-2222-2222-2222-222222222222".to_string(),
            cleared: true,
            generation: 1,
        });
        command_output(&mut app, "/set max_turns 8");
        assert_eq!(
            reconfigure_stamp(&mut rx),
            1,
            "after the fresh id, the panel has applied the rotation"
        );
    }

    #[test]
    fn a_rotation_verdict_the_display_never_saw_still_dates_the_panel_from_the_driver_s_count() {
        // Two rotations can land while the display hears of one — a clear
        // and a resume, or a verdict the channel dropped: the second
        // verdict carries the driver's count even though no local flag is
        // left to consume, and a value command keyed after it is dated
        // with that count — a panel left one behind would have every later
        // /set declined as stale. A second /clear is refused while one is
        // pending, so the panel's own tally can no longer drift that way;
        // the count is taken from the verdict, not tallied locally.
        let mut app = TuiApp::new(dch_config::DchConfig::default());
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        app.host.submit_tx = Some(tx);
        app.run_command(Command::Clear);
        let crate::queue::Submission::Command {
            command: SessionCommand::Clear,
        } = rx.try_recv().expect("the clear crosses to the driver")
        else {
            panic!("a clear travels as a command")
        };
        command_output(&mut app, "/set max_turns 7");
        assert_eq!(
            reconfigure_stamp(&mut rx),
            0,
            "keyed before the verdict, the snapshot predates the rotation"
        );
        app.apply_session_update(SessionUpdate::SessionId {
            id: "22222222-2222-2222-2222-222222222222".to_string(),
            cleared: true,
            generation: 3,
        });
        command_output(&mut app, "/set max_turns 8");
        assert_eq!(
            reconfigure_stamp(&mut rx),
            3,
            "the verdict's figure is the one the next snapshot carries, not the panel's own tally"
        );
    }

    #[test]
    fn a_prompt_keyed_behind_a_clear_in_the_same_burst_stays_in_the_fresh_session_s_recall() {
        // /clear and a prompt in one input burst: the prompt is recorded
        // before the rotation's verdict lands, and it is the fresh
        // session's. The verdict drops the ended conversation's recall —
        // the head that stood when the clear was submitted — and keeps the
        // tail, on the editor alone; the shared cell takes the prompt when
        // the driver's claim lands its row. The editor's next Up recalls
        // the fresh session's prompt. A refused rotation lands no verdict,
        // so the old history stands whole in that case.
        let mut app = TuiApp::new(dch_config::DchConfig::default());
        let ended = uuid::Uuid::new_v4();
        app.set_session_id(ended.to_string());
        app.set_composer_history(crate::input::ComposerHistory::new());
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        app.set_submit_tx(tx);
        app.submit_text("the ended conversation's prompt".to_string());
        assert!(
            matches!(rx.try_recv(), Ok(crate::queue::Submission::Run { .. })),
            "the first prompt crosses"
        );
        app.state
            .push_sent(ended, "the ended conversation's prompt".to_string());
        app.drain_shared_state();
        app.run_command(Command::Clear);
        let crate::queue::Submission::Command {
            command: SessionCommand::Clear,
        } = rx.try_recv().expect("the clear crosses to the driver")
        else {
            panic!("a clear travels as a command")
        };
        app.submit_text("the fresh session's prompt".to_string());
        assert!(
            matches!(rx.try_recv(), Ok(crate::queue::Submission::Run { .. })),
            "the prompt crosses behind the clear"
        );
        let fresh = uuid::Uuid::parse_str("22222222-2222-2222-2222-222222222222")
            .expect("the verdict names a session");
        app.apply_session_update(SessionUpdate::SessionId {
            id: fresh.to_string(),
            cleared: true,
            generation: 1,
        });
        assert_eq!(
            app.session_history(),
            Some(vec![]),
            "the verdict writes nothing to the shared cell: the claim is the one writer"
        );
        app.composer
            .input
            .handle_key(KeyEvent::new(KeyCode::Up, KeyModifiers::NONE), 80);
        assert_eq!(
            app.composer.input.text(),
            "the fresh session's prompt",
            "and the editor's own recall starts on it"
        );
        app.composer.input.set_text(String::new());
        assert_eq!(
            app.state
                .overlay_generation
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
                .saturating_add(1),
            1,
            "the fixture: the driver counted the adoption before claiming the prompt"
        );
        app.state
            .push_sent(fresh, "the fresh session's prompt".to_string());
        app.drain_shared_state();
        assert_eq!(
            app.session_history(),
            Some(vec!["the fresh session's prompt".to_string()]),
            "the shared cell takes the fresh session's prompt from its claim"
        );
    }

    #[test]
    fn a_second_clear_while_a_rotation_is_pending_is_refused() {
        // One rotation at a time: a second /clear keyed before the first
        // verdict is refused and sends nothing — two pending rotations
        // would match one verdict to the other's boundary — and the
        // prompt keyed behind the first still reaches the fresh session.
        let mut app = TuiApp::new(dch_config::DchConfig::default());
        app.set_composer_history(crate::input::ComposerHistory::new());
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        app.set_submit_tx(tx);
        app.run_command(Command::Clear);
        assert!(
            matches!(
                rx.try_recv(),
                Ok(crate::queue::Submission::Command {
                    command: SessionCommand::Clear
                })
            ),
            "the first clear crosses"
        );
        app.run_command(Command::Clear);
        let out = app
            .transient_notice
            .as_ref()
            .expect("the refusal answers")
            .0
            .clone();
        assert!(
            out.contains("a rotation is pending"),
            "the second is refused: {out:?}"
        );
        assert!(
            rx.try_recv().is_err(),
            "and sends nothing: one rotation at a time"
        );
        app.submit_text("the fresh session's prompt".to_string());
        assert!(
            matches!(rx.try_recv(), Ok(crate::queue::Submission::Run { .. })),
            "the prompt crosses behind the first clear"
        );
        let fresh = uuid::Uuid::parse_str("22222222-2222-2222-2222-222222222222")
            .expect("the verdict names a session");
        app.apply_session_update(SessionUpdate::SessionId {
            id: fresh.to_string(),
            cleared: true,
            generation: 1,
        });
        assert_eq!(
            app.state
                .overlay_generation
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
                .saturating_add(1),
            1,
            "the fixture: the driver counted the adoption before claiming the prompt"
        );
        app.state
            .push_sent(fresh, "the fresh session's prompt".to_string());
        app.drain_shared_state();
        assert_eq!(
            app.session_history(),
            Some(vec!["the fresh session's prompt".to_string()]),
            "the first verdict keeps the prompt keyed behind the first clear"
        );
        assert!(!app.pending_clear, "and the pending flag is consumed");
    }

    #[test]
    fn a_prompt_keyed_behind_a_clear_survives_a_full_recall_list() {
        // The recall lists evict their oldest at the cap, so a list filled
        // to it keeps its length while the prompt keyed behind the clear
        // pushes an old one out — a boundary taken by length would cut the
        // wrong entry. Kept aside, the prompt is replayed into the editor
        // whatever the list did meanwhile, and the claim records it on the
        // fresh session's cell.
        let mut app = TuiApp::new(dch_config::DchConfig::default());
        let cap = crate::input::InputHistory::max_entries();
        let ended = uuid::Uuid::new_v4();
        app.set_session_id(ended.to_string());
        app.set_composer_history(crate::input::ComposerHistory::new());
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        app.set_submit_tx(tx);
        for n in 0..cap {
            app.submit_text(format!("old prompt {n}"));
            app.state.push_sent(ended, format!("old prompt {n}"));
        }
        app.drain_shared_state();
        assert_eq!(
            app.session_history().map(|list| list.len()),
            Some(cap),
            "the fixture: the shared list is full"
        );
        app.run_command(Command::Clear);
        app.submit_text("the fresh session's prompt".to_string());
        let fresh = uuid::Uuid::parse_str("22222222-2222-2222-2222-222222222222")
            .expect("the verdict names a session");
        app.apply_session_update(SessionUpdate::SessionId {
            id: fresh.to_string(),
            cleared: true,
            generation: 1,
        });
        app.composer
            .input
            .handle_key(KeyEvent::new(KeyCode::Up, KeyModifiers::NONE), 80);
        assert_eq!(
            app.composer.input.text(),
            "the fresh session's prompt",
            "the editor recalls the prompt whatever its list evicted"
        );
        app.composer.input.set_text(String::new());
        assert_eq!(
            app.state
                .overlay_generation
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
                .saturating_add(1),
            1,
            "the fixture: the driver counted the adoption before claiming the prompt"
        );
        app.state
            .push_sent(fresh, "the fresh session's prompt".to_string());
        app.drain_shared_state();
        assert_eq!(
            app.session_history(),
            Some(vec!["the fresh session's prompt".to_string()]),
            "the fresh session's recall is the prompt alone, whatever the lists evicted"
        );
    }

    #[test]
    fn a_prompt_repeating_the_ended_session_s_last_survives_the_clear() {
        // The lists drop a consecutive duplicate, so a prompt that repeats
        // the ended conversation's last one is never recorded on the fresh
        // side — kept aside, it is replayed into the editor at the verdict
        // all the same, and the claim records it on the fresh cell.
        let mut app = TuiApp::new(dch_config::DchConfig::default());
        let ended = uuid::Uuid::new_v4();
        app.set_session_id(ended.to_string());
        app.set_composer_history(crate::input::ComposerHistory::new());
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        app.set_submit_tx(tx);
        app.submit_text("again".to_string());
        app.state.push_sent(ended, "again".to_string());
        app.drain_shared_state();
        app.run_command(Command::Clear);
        app.submit_text("again".to_string());
        let fresh = uuid::Uuid::parse_str("22222222-2222-2222-2222-222222222222")
            .expect("the verdict names a session");
        app.apply_session_update(SessionUpdate::SessionId {
            id: fresh.to_string(),
            cleared: true,
            generation: 1,
        });
        app.composer
            .input
            .handle_key(KeyEvent::new(KeyCode::Up, KeyModifiers::NONE), 80);
        assert_eq!(
            app.composer.input.text(),
            "again",
            "the editor recalls the prompt the de-duplication never recorded"
        );
        app.composer.input.set_text(String::new());
        assert_eq!(
            app.state
                .overlay_generation
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
                .saturating_add(1),
            1,
            "the fixture: the driver counted the adoption before claiming the prompt"
        );
        app.state.push_sent(fresh, "again".to_string());
        app.drain_shared_state();
        assert_eq!(
            app.session_history(),
            Some(vec!["again".to_string()]),
            "the fresh session's recall carries the prompt from its claim"
        );
    }

    #[test]
    fn a_refused_clear_keeps_the_recall_whole_and_lets_the_side_list_go() {
        // The driver refused the rewind: nothing rotates, the lists keep
        // every prompt — the ones keyed behind the clear included, recorded
        // on them all along — and the side list held for a fresh session
        // that never came is dropped with the pending flag.
        let mut app = TuiApp::new(dch_config::DchConfig::default());
        let held = uuid::Uuid::new_v4();
        app.set_session_id(held.to_string());
        app.set_composer_history(crate::input::ComposerHistory::new());
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        app.set_submit_tx(tx);
        app.submit_text("the ended session's prompt".to_string());
        app.state
            .push_sent(held, "the ended session's prompt".to_string());
        app.run_command(Command::Clear);
        app.submit_text("keyed behind the clear".to_string());
        app.state
            .push_sent(held, "keyed behind the clear".to_string());
        app.drain_shared_state();
        assert!(app.pending_clear, "the fixture: the rotation is pending");
        app.apply_session_update(SessionUpdate::ClearRefused);
        assert!(!app.pending_clear, "the pending flag drops");
        assert!(
            app.pending_fresh_recall.is_empty(),
            "and the side list is let go"
        );
        assert_eq!(
            app.session_history(),
            Some(vec![
                "the ended session's prompt".to_string(),
                "keyed behind the clear".to_string()
            ]),
            "the recall keeps both prompts, the refused rotation having lost nothing"
        );
    }

    #[test]
    fn a_refused_clear_puts_the_emptied_view_back_behind_what_landed_meanwhile() {
        // The clear empties the view at its keystroke and keeps the rows; a
        // refused rotation puts them back with whatever landed meanwhile
        // behind them, and the verdict that lands the rotation drops them.
        let mut app = TuiApp::new(dch_config::DchConfig::default());
        let held = uuid::Uuid::new_v4();
        app.set_session_id(held.to_string());
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        app.set_submit_tx(tx);
        app.seed_messages(vec![
            TuiMessage::User {
                text: "the ended session's prompt".to_string(),
                timestamp: chrono::Utc::now(),
                steered: false,
                unsent: false,
            },
            TuiMessage::Assistant {
                blocks: vec![crate::message::ContentBlock::Text {
                    text: "its answer".to_string(),
                }],
                timestamp: chrono::Utc::now(),
                duration_ms: None,
            },
        ]);
        app.run_command(Command::Clear);
        assert!(app.conversation().is_empty(), "the view empties as keyed");
        app.state
            .graduations
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(crate::Graduation::Reply {
                text: "a reply completed while the clear was pending".to_string(),
                thinking: None,
                boundary: 0,
            });
        app.drain_shared_state();
        app.apply_session_update(SessionUpdate::ClearRefused);
        let texts: Vec<String> = app
            .conversation()
            .iter()
            .map(|row| format!("{row:?}"))
            .collect();
        assert_eq!(
            texts.len(),
            3,
            "the kept rows come back with the reply that landed behind them: {texts:?}"
        );
        assert!(
            texts[0].contains("the ended session's prompt") && texts[1].contains("its answer"),
            "in their order: {texts:?}"
        );
        assert!(
            texts[2].contains("a reply completed while the clear was pending"),
            "the late reply follows them: {texts:?}"
        );
        assert!(
            app.cleared_view.is_none(),
            "and nothing is kept once put back"
        );

        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        app.set_submit_tx(tx);
        app.run_command(Command::Clear);
        assert!(
            app.cleared_view.is_some(),
            "the rows are kept while pending"
        );
        app.apply_session_update(SessionUpdate::SessionId {
            id: uuid::Uuid::new_v4().to_string(),
            cleared: true,
            generation: 1,
        });
        assert!(
            app.cleared_view.is_none(),
            "the verdict that lands the rotation drops them"
        );
        assert!(app.conversation().is_empty(), "and the view stays empty");
    }

    #[test]
    fn a_running_config_verdict_keeps_a_display_edit_accepted_after_the_rollback() {
        // The restore landed, then the user's /set theme nord was accepted
        // and applied, and the older running snapshot arrives last: its
        // construction fields stand — the engine runs them — while the
        // display keys follow the panel's own layers, so the accepted theme
        // stays on screen instead of the snapshot's older one.
        let mut app = TuiApp::new(dch_config::DchConfig::default());
        let rolled_back_to = app.theme.name;
        command_output(&mut app, "/set theme nord");
        let nord = Theme::by_name("nord").expect("nord is a palette").name;
        assert_eq!(app.theme.name, nord, "the fixture: the edit is applied");
        let mut running = dch_config::DchConfig::default();
        running.api.fallback_model = None;
        let document = toml::Value::try_from(&running).expect("the running config serializes");
        app.apply_session_update(SessionUpdate::RunningConfig { config: document });
        assert_eq!(
            app.theme.name, nord,
            "an accepted display edit outlives the older snapshot (it would have rolled back to \
             {rolled_back_to})"
        );
        assert_eq!(
            app.config.api.fallback_model, None,
            "and the engine's configuration stands for everything a runner is built from"
        );
    }

    #[test]
    fn the_setg_and_unsetg_notices_name_the_launch_flag_before_the_session_override() {
        // Launched with --theme dch, the session stored nord: the flag keeps
        // dch in effect. A /setg and an /unsetg of the theme both name the
        // launch flag as the value in effect — the stored override is not
        // what runs — and leave the stored choice where it is.
        let (_dir, _file, target) = file_target("[display]\ntheme = \"dch\"\n");
        let mut app = TuiApp::new(dch_config::DchConfig::default());
        app.set_defaults_target(Some(target));
        app.config_state
            .flags
            .set("display.theme", toml::Value::String("dch".to_string()));
        command_output(&mut app, "/set theme nord");
        assert!(
            app.config_state.overlay.contains("display.theme"),
            "the fixture: the session stored its own choice"
        );
        let out = command_output(&mut app, "/setg theme gruvbox_dark");
        assert!(
            out.contains("keeps the launch flag's value") && !out.contains("keeps its own"),
            "the /setg notice names the flag as what runs: {out:?}"
        );
        let out = command_output(&mut app, "/unsetg theme");
        assert!(
            out.contains("keeps the launch flag's value") && !out.contains("keeps its own"),
            "and so does the /unsetg notice: {out:?}"
        );
        assert!(
            app.config_state.overlay.contains("display.theme"),
            "the stored session choice stands"
        );

        app.config_state
            .flags
            .set("display.mouse_capture", toml::Value::Boolean(false));
        let out = command_output(&mut app, "/setg mouse_capture true");
        assert!(
            out.contains("keeps the launch flag's value") && !out.contains("next launch"),
            "the /setg notice names the flag before the next launch: {out:?}"
        );
        let out = command_output(&mut app, "/unsetg mouse_capture");
        assert!(
            out.contains("keeps the launch flag's value") && !out.contains("next launch"),
            "and so does the /unsetg notice: {out:?}"
        );
    }

    #[test]
    fn the_setg_and_unsetg_notices_name_the_next_launch_for_a_next_launch_key() {
        let (_dir, _file, target) = file_target("[display]\ntheme = \"dch\"\n");
        let mut app = TuiApp::new(dch_config::DchConfig::default());
        app.set_defaults_target(Some(target));
        let out = command_output(&mut app, "/setg mouse_capture false");
        assert!(
            out.contains(
                "mouse_capture = false — now your default; dch reads it at the next launch"
            ) && !out.contains("this session follows it"),
            "the /setg notice names the launch that reads the key: {out:?}"
        );
        let out = command_output(&mut app, "/unsetg mouse_capture");
        assert!(
            out.contains("mouse_capture dropped — ")
                && out.contains("is the default dch reads at the next launch")
                && !out.contains("in effect now"),
            "and so does the /unsetg notice: {out:?}"
        );
        let out = command_output(&mut app, "/setg verbosity quiet");
        assert!(
            out.contains("this session follows it") && !out.contains("next launch"),
            "a display key's /setg still says the session follows it: {out:?}"
        );

        let (_dir, _file, bare) = file_target("[display]\ntheme = \"dch\"\n");
        let mut app = TuiApp::new(dch_config::DchConfig::default());
        app.set_defaults_target(Some(bare));
        app.config_state.defaults.display.mouse_capture = false;
        let out = command_output(&mut app, "/unsetg mouse_capture");
        assert!(
            out.contains("has no default in your file to drop")
                && out.contains("the next launch reads the file as it stands")
                && !out.contains("this session follows"),
            "the reconciliation of a next-launch key names the launch that reads the file, not a \
             session following it: {out:?}"
        );
        assert!(
            app.config_state.defaults.display.mouse_capture,
            "and the session still adopts the file's defaults"
        );
    }

    #[test]
    fn a_rebuild_key_s_default_is_promised_only_once_the_loop_rebuilds_on_it() {
        // A default the running loop must rebuild on: the file is written and
        // the reconfigure sent, but the session does not follow it yet — a
        // failed rebuild keeps this session's values, and the driver's own
        // notice says what happened. A display key needs no build and is
        // followed at once.
        let (_dir, _file, target) = file_target("[display]\nverbosity = \"normal\"\n");
        let mut app = TuiApp::new(dch_config::DchConfig::default());
        app.set_defaults_target(Some(target));
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        app.host.submit_tx = Some(tx);
        let out = command_output(&mut app, "/setg max_turns 50");
        assert!(
            out.contains("now your default")
                && out.contains("the loop rebuilds on it first")
                && !out.contains("this session follows it"),
            "the notice does not promise a session the loop has not rebuilt on: {out:?}"
        );
        let crate::queue::Submission::Command {
            command: SessionCommand::Reconfigure { rebuild, .. },
        } = rx.try_recv().expect("the setg crosses to the driver")
        else {
            panic!("a value command travels as a reconfigure")
        };
        assert!(rebuild, "max_turns is a construction field");
        let out = command_output(&mut app, "/setg verbosity quiet");
        assert!(
            out.contains("now your default") && out.contains("this session follows it"),
            "a display key is followed at once: {out:?}"
        );
    }

    #[test]
    fn a_reload_only_command_carries_no_written_defaults_flag() {
        // A `/unsetg` of a key the file never carried only reloads the file
        // (the hand edit since the launch is what moved it): the command says
        // nothing was written, so a failed rebuild's notice cannot claim a
        // default was written. A `/setg` write and a successful removal say
        // they wrote.
        let (_dir, file, target) = file_target("[display]\nverbosity = \"normal\"\n");
        let mut app = TuiApp::new(dch_config::DchConfig::default());
        app.set_defaults_target(Some(target));
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        app.host.submit_tx = Some(tx);
        std::fs::write(&file, "[display]\nverbosity = \"quiet\"\n")
            .expect("a hand edit since the launch");
        let _ = command_output(&mut app, "/unsetg max_turns");
        let crate::queue::Submission::Command {
            command:
                SessionCommand::Reconfigure {
                    defaults_written, ..
                },
        } = rx.try_recv().expect("the reload crosses to the driver")
        else {
            panic!("a value command travels as a reconfigure")
        };
        assert!(
            !defaults_written,
            "a command that wrote nothing does not say it wrote"
        );
        let _ = command_output(&mut app, "/setg max_turns 50");
        let crate::queue::Submission::Command {
            command:
                SessionCommand::Reconfigure {
                    defaults_written, ..
                },
        } = rx.try_recv().expect("the setg crosses to the driver")
        else {
            panic!("a value command travels as a reconfigure")
        };
        assert!(defaults_written, "a /setg wrote the file");
    }

    #[test]
    fn an_unsetg_of_an_absent_key_names_what_the_session_keeps_before_saying_it_follows_the_file() {
        let reload = || {
            let (dir, _file, target) = file_target("[display]\ntheme = \"nord\"\n");
            let mut app = TuiApp::new(dch_config::DchConfig::default());
            app.set_defaults_target(Some(target));
            let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
            app.set_submit_tx(tx);
            (dir, app)
        };
        let (_kept, mut app) = reload();
        app.config_state.flags.set(
            "display.verbosity",
            toml::Value::String("quiet".to_string()),
        );
        let out = command_output(&mut app, "/unsetg verbosity");
        assert!(
            out.contains("verbosity has no default in your file to drop")
                && out.contains("nothing was written")
                && out.contains("this session keeps the launch flag's value")
                && !out.contains("follows the file"),
            "a flag holding the key outranks the reloaded file: {out:?}"
        );
        let (_kept, mut app) = reload();
        app.config_state.overlay.set(
            "display.verbosity",
            toml::Value::String("quiet".to_string()),
        );
        let out = command_output(&mut app, "/unsetg verbosity");
        assert!(
            out.contains("this session keeps its own quiet") && !out.contains("follows the file"),
            "and so does the session's own value: {out:?}"
        );
        let (_kept, mut app) = reload();
        let out = command_output(&mut app, "/unsetg verbosity");
        assert!(
            out.contains("this session follows the file as it stands") && !out.contains("moved"),
            "an unshadowed live key does follow the file, and nothing moved: {out:?}"
        );
    }

    #[test]
    fn an_unsetg_that_wrote_nothing_names_the_value_the_reload_moved() {
        let (_dir, _file, target) = file_target("[display]\nverbosity = \"quiet\"\n");
        let mut inherited = dch_config::DchConfig::default();
        inherited.display.theme = "nord".to_string();
        let mut app = TuiApp::new(inherited);
        app.set_defaults_target(Some(target));
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        app.set_submit_tx(tx);
        assert_eq!(
            TuiApp::shown_value("theme", &app.config),
            "nord",
            "the fixture: the session inherited nord, the file no longer says it"
        );
        let out = command_output(&mut app, "/unsetg theme");
        assert!(
            out.contains("theme has no default in your file to drop")
                && out.contains("nothing was written")
                && out.contains("reloading it moved theme from nord to dch")
                && out.contains("this session follows the file as it stands"),
            "the notice names the write it did not do and the move the reload made: {out:?}"
        );
        assert!(
            !out.contains("did not change"),
            "and never claims the value stood: {out:?}"
        );
    }

    #[test]
    fn an_unsetg_that_moved_a_next_launch_key_names_the_default_s_move_and_the_next_launch_alone() {
        // Capture on at launch; `/setg mouse_capture false` writes the file
        // and moves the panel's config, the terminal untouched; the key is
        // then removed by hand. The reload moves the default back to the
        // built-in `true`, and the notice names that move and the launch
        // that reads it — never a terminal value, which the panel does not
        // track for these keys: the open terminal still has capture on,
        // whatever the config said a moment ago.
        let (_dir, file, target) = file_target("[display]\nverbosity = \"quiet\"\n");
        let mut app = TuiApp::new(dch_config::DchConfig::default());
        app.set_defaults_target(Some(target));
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        app.set_submit_tx(tx);
        command_output(&mut app, "/setg mouse_capture false");
        assert_eq!(
            TuiApp::shown_value("mouse_capture", &app.config),
            "false",
            "the fixture: the panel's config followed the written default"
        );
        let text = std::fs::read_to_string(&file).expect("the file reads");
        let kept: Vec<&str> = text
            .lines()
            .filter(|line| !line.trim_start().starts_with("mouse_capture"))
            .collect();
        std::fs::write(&file, format!("{}\n", kept.join("\n")))
            .expect("the key is removed by hand");
        let out = command_output(&mut app, "/unsetg mouse_capture");
        assert!(
            out.contains("mouse_capture has no default in your file to drop")
                && out.contains("nothing was written")
                && out.contains("the default moved from false to true")
                && out.contains("the next launch reads the file as it stands"),
            "the notice names the default's move and the launch that reads it: {out:?}"
        );
        assert!(
            !out.contains("terminal"),
            "and claims nothing about the open terminal, which the panel does not track: {out:?}"
        );
        assert!(
            !out.contains("reloading it moved"),
            "and never spells a next-launch key's move as a live one: {out:?}"
        );
    }

    #[test]
    fn an_unsetg_of_an_absent_key_reconciles_the_session_with_the_file() {
        // The file never carried the key, but the session's defaults are
        // not the file's — a live adoption the loop refused, a hand edit.
        // The retry lands the file's defaults on the session instead of
        // stopping at the no-op; with the session already on the file's
        // defaults, the no-op writes nothing and sends nothing.
        let (_dir, _file, target) = file_target("[display]\ntheme = \"nord\"\n");
        let mut app = TuiApp::new(dch_config::DchConfig::default());
        app.set_defaults_target(Some(target));
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        app.host.submit_tx = Some(tx);
        assert_eq!(
            app.config_state.defaults.display.theme, "dch",
            "the fixture: the session's defaults differ from the file's"
        );
        let out = command_output(&mut app, "/unsetg verbosity");
        assert!(
            out.contains("no default in your file to drop")
                && out.contains("this session follows the file as it stands"),
            "the no-op on the file is a reconciliation of the session: {out:?}"
        );
        assert!(
            matches!(
                rx.try_recv(),
                Ok(crate::queue::Submission::Command {
                    command: SessionCommand::Reconfigure { .. }
                })
            ),
            "the file's defaults cross to the loop"
        );
        assert_eq!(
            app.config_state.defaults.display.theme, "nord",
            "and the session adopted them"
        );

        let (_dir, _file, same) = file_target("[display]\ntheme = \"dch\"\n");
        let mut app = TuiApp::new(dch_config::DchConfig::default());
        app.set_defaults_target(Some(same));
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        app.host.submit_tx = Some(tx);
        let out = command_output(&mut app, "/unsetg verbosity");
        assert!(
            out.contains("has no default in your file to drop")
                && !out.contains("follows the file"),
            "with the session on the file's defaults, the no-op says only that: {out:?}"
        );
        assert!(rx.try_recv().is_err(), "and sends nothing");
    }

    #[test]
    fn an_unsetg_of_an_absent_key_the_session_cannot_adopt_never_says_the_file_was_written() {
        // The file never carried the output cap, so the drop writes
        // nothing; the session's own defaults raised it, and a read bound
        // stated against that raise cannot resolve against the file's own
        // cap. The refusal names the session's kept values and the file
        // standing as it was — never a write.
        let (_dir, file, target) = file_target("[display]\ntheme = \"nord\"\n");
        let mut app = TuiApp::new(dch_config::DchConfig::default());
        app.set_defaults_target(Some(target));
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        app.host.submit_tx = Some(tx);
        app.config_state.defaults.runner.max_tool_output_chars = 200_000;
        app.config_state
            .overlay
            .set("runner.read_max_bytes", toml::Value::Integer(100_000));
        let before = std::fs::read_to_string(&file).expect("the file reads");
        let out = command_output(&mut app, "/unsetg max_tool_output_chars");
        assert!(
            out.contains("the file is unchanged") && out.contains("this session keeps its values"),
            "the refusal names the unchanged file beside the kept session: {out:?}"
        );
        assert!(
            !out.contains("written to the defaults file"),
            "a file the command never wrote is not said to be written: {out:?}"
        );
        assert_eq!(
            std::fs::read_to_string(&file).expect("the file reads again"),
            before,
            "and the file stands as it was"
        );
        assert_eq!(
            app.config_state.defaults.runner.max_tool_output_chars, 200_000,
            "the session keeps the defaults it ran on"
        );
    }

    #[test]
    fn a_setg_of_a_next_launch_key_asks_for_no_rebuild() {
        // A setting that applies at the next launch is no runner input: a
        // /setg that reloads the file with the mouse setting changed beside
        // the keyed display write commits without a build, which could not
        // move it anyway.
        let (_dir, file, target) = file_target("[display]\nverbosity = \"normal\"\n");
        let mut app = TuiApp::new(dch_config::DchConfig::default());
        app.set_defaults_target(Some(target));
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        app.host.submit_tx = Some(tx);
        std::fs::write(
            &file,
            "[display]\nverbosity = \"normal\"\nmouse_capture = false\n",
        )
        .expect("the hand edit since the launch");
        assert!(
            app.config.display.mouse_capture,
            "the fixture: the launch had the mouse on"
        );
        command_output(&mut app, "/setg verbosity quiet");
        let crate::queue::Submission::Command {
            command: SessionCommand::Reconfigure { rebuild, .. },
        } = rx.try_recv().expect("the setg crosses to the driver")
        else {
            panic!("a value command travels as a reconfigure")
        };
        assert!(!rebuild, "a next-launch setting asks for no rebuild");
        assert!(
            !app.config.display.mouse_capture,
            "though the reload adopted it"
        );
    }

    #[test]
    fn a_prompt_keyed_behind_a_resume_joins_the_resumed_session_s_recall() {
        // /resume for B, then a prompt before the verdict: the driver takes
        // it under B once the resume lands, and the verdict's re-seed of the
        // recall would drop it. Kept aside, it is replayed into the editor
        // on the verdict, and the claim records it on B's cell — as a prompt
        // keyed after the verdict would have been.
        let mut app = TuiApp::new(dch_config::DchConfig::default());
        let held = uuid::Uuid::new_v4();
        app.set_session_id(held.to_string());
        app.set_composer_history(crate::input::ComposerHistory::new());
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        app.set_submit_tx(tx);
        app.submit_text("the current session's prompt".to_string());
        let crate::queue::Submission::Run { .. } = rx.try_recv().expect("the prompt crosses")
        else {
            panic!("a prompt")
        };
        app.state
            .push_sent(held, "the current session's prompt".to_string());
        app.drain_shared_state();
        app.run_command(Command::Resume {
            target: Some("11111111-1111-1111-1111-111111111111".to_string()),
        });
        let crate::queue::Submission::Command {
            command: SessionCommand::Resume { .. },
        } = rx.try_recv().expect("the resume crosses")
        else {
            panic!("a resume travels as a command")
        };
        assert!(app.pending_resume, "the fixture: the resume is pending");
        app.submit_text("keyed behind the resume".to_string());
        assert!(
            matches!(rx.try_recv(), Ok(crate::queue::Submission::Run { .. })),
            "the prompt crosses behind the resume"
        );
        let resumed = uuid::Uuid::parse_str("11111111-1111-1111-1111-111111111111")
            .expect("the verdict names a session");
        app.apply_session_update(SessionUpdate::Resumed {
            id: resumed.to_string(),
            transcript: Vec::new(),
            tokens: crate::queue::ResumedTokens {
                cumulative_input: 0,
                cumulative_output: 0,
                last_input: 0,
                context_tokens: 0,
            },
            permission_mode: dch_config::PermissionMode::default(),
            overlay: dch_config::SessionOverlay::new(),
            history: vec!["B's earlier prompt".to_string()],
            generation: 0,
        });
        assert_eq!(
            app.session_history(),
            Some(vec!["B's earlier prompt".to_string()]),
            "the verdict re-seeds the cell with B's own history and writes nothing of the \
             side list: the claim is the one writer"
        );
        app.composer
            .input
            .handle_key(KeyEvent::new(KeyCode::Up, KeyModifiers::NONE), 80);
        assert_eq!(
            app.composer.input.text(),
            "keyed behind the resume",
            "the editor recalls the prompt behind B's own history"
        );
        app.composer.input.set_text(String::new());
        app.state
            .push_sent(resumed, "keyed behind the resume".to_string());
        app.drain_shared_state();
        assert_eq!(
            app.session_history(),
            Some(vec![
                "B's earlier prompt".to_string(),
                "keyed behind the resume".to_string()
            ]),
            "the resumed session's recall carries the prompt it took, once"
        );
        assert!(!app.pending_resume, "and the pending flag is consumed");
    }

    #[test]
    fn a_claim_that_precedes_the_resume_verdict_waits_for_it_and_carries_the_edit() {
        // /resume for B is pending and a prompt is keyed behind it, then
        // edited while it waits. The driver adopts B, sends the verdict, and
        // claims the prompt — in its edited wording — before the panel takes
        // the verdict. The claim names B, which the panel does not hold yet:
        // it waits rather than joining the outgoing session's cell, and lands
        // on B's list when the verdict does, once and edited. The side list
        // carried the edit in the entry's place, so the editor's recall is
        // the wording the run received — never the original beside it.
        let mut app = TuiApp::new(dch_config::DchConfig::default());
        let held = uuid::Uuid::new_v4();
        app.set_session_id(held.to_string());
        app.set_composer_history(crate::input::ComposerHistory::new());
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        app.set_submit_tx(tx);
        app.submit_text("the current session's prompt".to_string());
        let _ = rx.try_recv();
        app.state
            .push_sent(held, "the current session's prompt".to_string());
        app.run_command(Command::Resume {
            target: Some("11111111-1111-1111-1111-111111111111".to_string()),
        });
        let _ = rx.try_recv();
        assert!(app.pending_resume, "the fixture: the resume is pending");
        app.state
            .agent_running
            .store(true, std::sync::atomic::Ordering::SeqCst);
        app.submit_text("keyed behind the resume".to_string());
        let crate::queue::Submission::Run { id } = rx.try_recv().expect("the prompt crosses")
        else {
            panic!("a prompt travels as a run")
        };
        let key = |code: KeyCode, modifiers: KeyModifiers| {
            crossterm::event::Event::Key(KeyEvent::new(code, modifiers))
        };
        assert!(
            app.handle_event(&key(KeyCode::Char('w'), KeyModifiers::CONTROL)),
            "the waiting section takes the keys"
        );
        assert!(
            app.handle_event(&key(KeyCode::Char('e'), KeyModifiers::NONE)),
            "and the prompt lifts into the composer"
        );
        assert_eq!(
            app.composer.input.text(),
            "keyed behind the resume",
            "the fixture: the edit stands open on the prompt"
        );
        app.composer
            .input
            .set_text("the edited wording".to_string());
        assert!(
            app.handle_event(&key(KeyCode::Enter, KeyModifiers::NONE)),
            "and the edit saves into its slot"
        );
        assert_eq!(
            app.pending_fresh_recall,
            vec![PendingRecall::Prompt {
                id,
                text: "the edited wording".to_string()
            }],
            "the edit rewrites the side list's entry in place"
        );
        let resumed = uuid::Uuid::parse_str("11111111-1111-1111-1111-111111111111")
            .expect("the verdict names a session");
        assert_eq!(
            app.state
                .overlay_generation
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
                .saturating_add(1),
            1,
            "the fixture: the driver counted the adoption before claiming the prompt"
        );
        app.state
            .push_sent(resumed, "the edited wording".to_string());
        app.drain_shared_state();
        assert_eq!(
            app.session_history(),
            Some(vec!["the current session's prompt".to_string()]),
            "the claim waits: the outgoing cell takes nothing for a session the panel \
             does not hold"
        );
        assert!(
            !user_rows(&app)
                .iter()
                .any(|text| text == "the edited wording"),
            "and its row waits with it: the outgoing transcript gains no prompt the run \
             sent under B — the verdict would replace the row and never give it back: {:?}",
            user_rows(&app)
        );
        app.apply_session_update(SessionUpdate::Resumed {
            id: resumed.to_string(),
            transcript: Vec::new(),
            tokens: crate::queue::ResumedTokens {
                cumulative_input: 0,
                cumulative_output: 0,
                last_input: 0,
                context_tokens: 0,
            },
            permission_mode: dch_config::PermissionMode::default(),
            overlay: dch_config::SessionOverlay::new(),
            history: vec!["B's earlier prompt".to_string()],
            generation: 1,
        });
        assert_eq!(
            app.session_history(),
            Some(vec![
                "B's earlier prompt".to_string(),
                "the edited wording".to_string()
            ]),
            "the waiting claim lands on B's list at the verdict, once and edited"
        );
        assert_eq!(
            user_rows(&app),
            vec!["the edited wording".to_string()],
            "and its row lands on B's transcript with it, once — the prompt the runner \
             received is in the conversation the verdict left standing"
        );
        app.composer
            .input
            .handle_key(KeyEvent::new(KeyCode::Up, KeyModifiers::NONE), 80);
        assert_eq!(
            app.composer.input.text(),
            "the edited wording",
            "the editor recalls the wording the run received"
        );
        app.composer
            .input
            .handle_key(KeyEvent::new(KeyCode::Up, KeyModifiers::NONE), 80);
        assert_eq!(
            app.composer.input.text(),
            "B's earlier prompt",
            "and not the original beside it: the side list carried the edit in its place"
        );
        app.composer.input.set_text(String::new());
    }

    #[test]
    fn a_claim_that_precedes_the_clear_verdict_waits_for_it() {
        // /clear is pending and a prompt is keyed behind it; the driver
        // rotates, publishes the fresh id, and claims the prompt before the
        // panel takes the verdict. The claim names the fresh session, which
        // the panel does not hold while the ended one's cell stands — a
        // claim written there would be emptied with it. It waits, and lands
        // on the fresh list after the verdict's emptying.
        let mut app = TuiApp::new(dch_config::DchConfig::default());
        let ended = uuid::Uuid::new_v4();
        app.set_session_id(ended.to_string());
        app.set_composer_history(crate::input::ComposerHistory::new());
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        app.set_submit_tx(tx);
        app.submit_text("the ended conversation's prompt".to_string());
        assert!(
            matches!(rx.try_recv(), Ok(crate::queue::Submission::Run { .. })),
            "the ended conversation's prompt crosses"
        );
        app.state
            .push_sent(ended, "the ended conversation's prompt".to_string());
        app.drain_shared_state();
        app.run_command(Command::Clear);
        assert!(
            matches!(
                rx.try_recv(),
                Ok(crate::queue::Submission::Command {
                    command: SessionCommand::Clear
                })
            ),
            "the clear crosses behind the run"
        );
        app.submit_text("keyed behind the clear".to_string());
        assert!(
            matches!(rx.try_recv(), Ok(crate::queue::Submission::Run { .. })),
            "the prompt crosses behind the clear"
        );
        let fresh = uuid::Uuid::parse_str("22222222-2222-2222-2222-222222222222")
            .expect("the verdict names a session");
        assert_eq!(
            app.state
                .overlay_generation
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
                .saturating_add(1),
            1,
            "the fixture: the driver counted the rotation before claiming the prompt"
        );
        app.state
            .push_sent(fresh, "keyed behind the clear".to_string());
        app.drain_shared_state();
        assert_eq!(
            app.session_history(),
            Some(vec!["the ended conversation's prompt".to_string()]),
            "the ended cell takes no claim for the fresh session"
        );
        app.apply_session_update(SessionUpdate::SessionId {
            id: fresh.to_string(),
            cleared: true,
            generation: 1,
        });
        assert_eq!(
            app.session_history(),
            Some(vec!["keyed behind the clear".to_string()]),
            "the waiting claim lands on the fresh list once the verdict emptied it"
        );
        assert_eq!(
            user_rows(&app),
            vec!["keyed behind the clear".to_string()],
            "and its row lands on the fresh conversation with it, once — not on the ended \
             one the verdict emptied"
        );
    }

    fn user_rows(app: &TuiApp) -> Vec<String> {
        app.conversation()
            .iter()
            .filter_map(|message| match message {
                TuiMessage::User { text, .. } => Some(text.clone()),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn a_resume_of_the_session_on_screen_holds_a_claim_made_after_the_adoption() {
        let mut app = TuiApp::new(dch_config::DchConfig::default());
        let held = uuid::Uuid::parse_str("11111111-1111-1111-1111-111111111111").expect("a uuid");
        app.set_session_id(held.to_string());
        app.set_composer_history(crate::input::ComposerHistory::new());
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        app.set_submit_tx(tx);
        app.state.push_sent(held, "the earlier prompt".to_string());
        app.drain_shared_state();
        app.run_command(Command::Resume {
            target: Some(held.to_string()),
        });
        assert!(
            matches!(
                rx.try_recv(),
                Ok(crate::queue::Submission::Command {
                    command: SessionCommand::Resume { .. }
                })
            ),
            "the resume of the session on screen is keyed"
        );
        assert!(app.pending_resume, "the fixture: the resume is pending");
        app.submit_text("keyed behind the same-session resume".to_string());
        assert!(
            matches!(rx.try_recv(), Ok(crate::queue::Submission::Run { .. })),
            "the prompt crosses behind the resume"
        );
        assert_eq!(
            app.state
                .overlay_generation
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
                .saturating_add(1),
            1,
            "the fixture: the driver counted the adoption before claiming the prompt"
        );
        app.state
            .push_sent(held, "keyed behind the same-session resume".to_string());
        app.drain_shared_state();
        assert_eq!(
            app.session_history(),
            Some(vec!["the earlier prompt".to_string()]),
            "the claim is held though it names the session the panel holds: its figure is \
             past the one applied, and the verdict's re-seed would drop the entry"
        );
        assert!(
            user_rows(&app)
                .iter()
                .all(|text| text != "keyed behind the same-session resume"),
            "and its row with it, for the same reason: {:?}",
            user_rows(&app)
        );
        app.apply_session_update(SessionUpdate::Resumed {
            id: held.to_string(),
            transcript: Vec::new(),
            tokens: crate::queue::ResumedTokens {
                cumulative_input: 0,
                cumulative_output: 0,
                last_input: 0,
                context_tokens: 0,
            },
            permission_mode: dch_config::PermissionMode::default(),
            overlay: dch_config::SessionOverlay::new(),
            history: vec!["the earlier prompt".to_string()],
            generation: 1,
        });
        assert_eq!(
            app.session_history(),
            Some(vec![
                "the earlier prompt".to_string(),
                "keyed behind the same-session resume".to_string()
            ]),
            "once the verdict applies the figure, the claim lands on the re-seeded cell once"
        );
        assert_eq!(
            user_rows(&app),
            vec!["keyed behind the same-session resume".to_string()],
            "and its row lands on the transcript the verdict installed, once"
        );
    }

    #[test]
    fn a_claim_made_right_after_a_model_switch_lands_with_the_switch_s_verdict() {
        let mut app = TuiApp::new(dch_config::DchConfig::default());
        let held = uuid::Uuid::new_v4();
        app.set_session_id(held.to_string());
        app.set_composer_history(crate::input::ComposerHistory::new());
        assert_eq!(
            app.state
                .overlay_generation
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
                .saturating_add(1),
            1,
            "the fixture: the driver counted the switch before claiming the next prompt"
        );
        app.state
            .push_sent(held, "claimed behind the switch".to_string());
        app.drain_shared_state();
        assert!(
            user_rows(&app)
                .iter()
                .all(|text| text != "claimed behind the switch"),
            "the claim waits for the panel to apply the switch's figure: {:?}",
            user_rows(&app)
        );
        assert_eq!(
            app.session_history(),
            Some(vec![]),
            "and so does its recall"
        );
        let mut overlay = dch_config::SessionOverlay::new();
        overlay.set("api.model", toml::Value::String("other-model".to_string()));
        app.apply_session_update(SessionUpdate::ModelName {
            name: "other-model".to_string(),
            overlay,
        });
        assert_eq!(
            user_rows(&app),
            vec!["claimed behind the switch".to_string()],
            "the verdict that moves the figure lands the row, though the session never moved"
        );
        assert_eq!(
            app.session_history(),
            Some(vec!["claimed behind the switch".to_string()]),
            "and the recall with it"
        );
    }

    #[test]
    fn a_resume_verdict_applies_the_driver_s_figure_however_far_the_panel_s_own_count_stood() {
        let mut app = TuiApp::new(dch_config::DchConfig::default());
        let held = uuid::Uuid::new_v4();
        let resumed =
            uuid::Uuid::parse_str("22222222-2222-2222-2222-222222222222").expect("a uuid");
        app.set_session_id(held.to_string());
        app.set_composer_history(crate::input::ComposerHistory::new());
        for _ in 0..3 {
            app.count_driver_overlay_change();
        }
        assert_eq!(
            app.state
                .overlay_generation
                .fetch_add(5, std::sync::atomic::Ordering::SeqCst)
                .saturating_add(5),
            5,
            "the fixture: the driver's count stands two past the panel's own tally"
        );
        app.state
            .push_sent(resumed, "claimed under the fifth count".to_string());
        app.drain_shared_state();
        app.apply_session_update(SessionUpdate::Resumed {
            id: resumed.to_string(),
            transcript: Vec::new(),
            tokens: crate::queue::ResumedTokens {
                cumulative_input: 0,
                cumulative_output: 0,
                last_input: 0,
                context_tokens: 0,
            },
            permission_mode: dch_config::PermissionMode::default(),
            overlay: dch_config::SessionOverlay::new(),
            history: Vec::new(),
            generation: 5,
        });
        assert_eq!(
            app.config_state.overlay_generation, 5,
            "the verdict's figure is applied as it stands, not counted up to from the panel's own"
        );
        assert_eq!(
            user_rows(&app),
            vec!["claimed under the fifth count".to_string()],
            "so a claim made under that figure lands with the verdict"
        );
    }

    fn assistant_rows(app: &TuiApp) -> Vec<String> {
        app.conversation()
            .iter()
            .filter_map(|message| match message {
                TuiMessage::Assistant { blocks, .. } => {
                    blocks.iter().find_map(|block| match block {
                        crate::message::ContentBlock::Text { text } => Some(text.clone()),
                        _ => None,
                    })
                }
                _ => None,
            })
            .collect()
    }

    /// A hook's record: one entry per call, the conversation's length and
    /// whether a machine history rode it.
    ///
    /// The length says which rows the save was offered — a held turn's whole
    /// turn, a first prompt alone — and the flag says whether the engine's
    /// history reached the hook or the call answered `None`, as a failed
    /// turn's or a left figure's publication must.
    type HookCalls = Arc<std::sync::Mutex<Vec<(usize, bool)>>>;
    type MachineHistory = Arc<Vec<loopctl::message::Message>>;
    type RecordingHook = Box<dyn Fn(&[TuiMessage], Option<&MachineHistory>) + Send + Sync>;

    fn recording_hook() -> (HookCalls, RecordingHook) {
        let calls: HookCalls = Arc::new(std::sync::Mutex::new(Vec::new()));
        let sink = Arc::clone(&calls);
        let hook: RecordingHook = Box::new(move |conversation: &[TuiMessage], machine| {
            sink.lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push((conversation.len(), machine.is_some()));
        });
        (calls, hook)
    }

    #[test]
    fn a_turn_claimed_before_the_verdict_holds_its_reply_and_its_save_with_it() {
        let held = uuid::Uuid::parse_str("11111111-1111-1111-1111-111111111111").expect("a uuid");
        let resumed =
            uuid::Uuid::parse_str("22222222-2222-2222-2222-222222222222").expect("a uuid");
        let mut app = TuiApp::new(dch_config::DchConfig::default());
        app.set_session_id(held.to_string());
        app.set_composer_history(crate::input::ComposerHistory::new());
        app.seed_messages(vec![TuiMessage::User {
            text: "A's earlier turn".to_string(),
            timestamp: chrono::Utc::now(),
            steered: false,
            unsent: false,
        }]);
        let (calls, hook) = recording_hook();
        app.set_turn_end_hook(hook);
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        app.set_submit_tx(tx);
        app.run_command(Command::Resume {
            target: Some(resumed.to_string()),
        });
        assert!(
            matches!(rx.try_recv(), Ok(crate::queue::Submission::Command { .. })),
            "the resume crosses"
        );
        assert_eq!(
            app.state
                .overlay_generation
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
                .saturating_add(1),
            1,
            "the fixture: the driver counted the adoption before claiming"
        );
        app.state.push_sent(resumed, "B's prompt".to_string());
        app.state
            .graduations
            .lock()
            .expect("the graduation lock")
            .extend([
                crate::observer::Graduation::Reply {
                    boundary: 1,
                    text: "B's reply".to_string(),
                    thinking: None,
                },
                crate::observer::Graduation::RunEnded {
                    boundary: 1,
                    duration_ms: 1_000,
                    success: true,
                },
            ]);
        app.state
            .turn_histories
            .lock()
            .expect("the history lock")
            .push(crate::observer::TurnPublication {
                passes: 0,
                boundary: 1,
                history: std::sync::Arc::new(vec![loopctl::message::Message::user(
                    "B's engine history",
                )]),
            });

        app.drain_shared_state();
        assert_eq!(
            user_rows(&app),
            vec!["A's earlier turn".to_string()],
            "nothing of B's turn reaches A's transcript before the verdict"
        );
        assert!(
            assistant_rows(&app).iter().all(|text| text != "B's reply"),
            "and neither does its reply: {:?}",
            assistant_rows(&app)
        );
        assert!(
            calls.lock().expect("the hook's record").is_empty(),
            "no save publishes a turn whose prompt the file never got"
        );

        app.apply_session_update(SessionUpdate::Resumed {
            id: resumed.to_string(),
            transcript: vec![TuiMessage::User {
                text: "B's saved turn".to_string(),
                timestamp: chrono::Utc::now(),
                steered: false,
                unsent: false,
            }],
            tokens: crate::queue::ResumedTokens {
                cumulative_input: 0,
                cumulative_output: 0,
                last_input: 0,
                context_tokens: 0,
            },
            permission_mode: dch_config::PermissionMode::default(),
            overlay: dch_config::SessionOverlay::new(),
            history: vec!["B's earlier prompt".to_string()],
            generation: 1,
        });
        assert_eq!(
            user_rows(&app),
            vec!["B's saved turn".to_string(), "B's prompt".to_string()],
            "the verdict installs B's transcript and the held prompt lands on it"
        );
        assert_eq!(
            assistant_rows(&app),
            vec!["B's reply".to_string()],
            "with the held reply under the prompt"
        );
        assert_eq!(
            *calls.lock().expect("the hook's record"),
            vec![(3, true)],
            "and the held turn's save fires once, after the verdict, with the engine history"
        );
        assert_eq!(
            app.session_history(),
            Some(vec![
                "B's earlier prompt".to_string(),
                "B's prompt".to_string()
            ]),
            "the recall lands with the row, on the re-seeded cell"
        );
    }

    #[test]
    fn a_batch_split_at_the_claim_leaves_the_outgoing_run_s_history_and_failures_out_of_the_hold() {
        // A's run ends and fails in the frame B is claimed: the batch splits
        // at B's claim. A's failure row lands on A's conversation, where it
        // belongs; the engine history and the failures taken with the batch
        // were published before the claim, so they stay with the outgoing
        // rows — carried into the hold, the history would have been written
        // under B's saver at the replay and the failure spliced into B's
        // transcript. B's turn replays with no machine history of A's riding
        // it: the driver publishes each run's machine history itself.
        let held = uuid::Uuid::parse_str("11111111-1111-1111-1111-111111111111").expect("a uuid");
        let resumed =
            uuid::Uuid::parse_str("22222222-2222-2222-2222-222222222222").expect("a uuid");
        let mut app = TuiApp::new(dch_config::DchConfig::default());
        app.set_session_id(held.to_string());
        app.seed_messages(vec![
            TuiMessage::User {
                text: "A's earlier turn".to_string(),
                timestamp: chrono::Utc::now(),
                steered: false,
                unsent: false,
            },
            TuiMessage::Assistant {
                blocks: vec![crate::message::ContentBlock::Text {
                    text: "A's reply in flight".to_string(),
                }],
                timestamp: chrono::Utc::now(),
                duration_ms: None,
            },
        ]);
        let (calls, hook) = recording_hook();
        app.set_turn_end_hook(hook);
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        app.set_submit_tx(tx);
        app.run_command(Command::Resume {
            target: Some(resumed.to_string()),
        });
        assert!(
            matches!(rx.try_recv(), Ok(crate::queue::Submission::Command { .. })),
            "the resume crosses"
        );
        assert_eq!(
            app.state
                .overlay_generation
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
                .saturating_add(1),
            1,
            "the fixture: the driver counted the adoption before claiming"
        );
        app.state
            .graduations
            .lock()
            .expect("the graduation lock")
            .extend([
                crate::observer::Graduation::RunEnded {
                    duration_ms: 2_000,
                    success: false,
                    boundary: 0,
                },
                crate::observer::Graduation::Sent {
                    text: "B's prompt".to_string(),
                    steered: false,
                    session: Some(resumed),
                    boundary: 1,
                    seq: 0,
                },
                crate::observer::Graduation::RunEnded {
                    duration_ms: 1_000,
                    success: true,
                    boundary: 1,
                },
            ]);
        app.state
            .errors
            .lock()
            .expect("the error lock")
            .push(crate::observer::RunFailure {
                boundary: 0,
                text: "A's late failure".to_string(),
            });
        app.state
            .turn_histories
            .lock()
            .expect("the history lock")
            .push(crate::observer::TurnPublication {
                passes: 0,
                boundary: 0,
                history: std::sync::Arc::new(vec![loopctl::message::Message::user(
                    "A's engine history",
                )]),
            });

        app.drain_shared_state();
        let texts: Vec<String> = app
            .conversation()
            .iter()
            .filter_map(|message| match message {
                TuiMessage::Error { text, .. } => Some(text.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(
            texts,
            vec!["A's late failure".to_string()],
            "A's failure row lands on A's conversation, where it was recorded"
        );
        assert_eq!(
            user_rows(&app),
            vec!["A's earlier turn".to_string()],
            "and nothing of B's turn lands before the verdict"
        );
        assert!(
            calls.lock().expect("the hook's record").is_empty(),
            "no save fires for the outgoing rows: the saver has already moved"
        );

        app.apply_session_update(SessionUpdate::Resumed {
            id: resumed.to_string(),
            transcript: vec![TuiMessage::User {
                text: "B's saved turn".to_string(),
                timestamp: chrono::Utc::now(),
                steered: false,
                unsent: false,
            }],
            tokens: crate::queue::ResumedTokens {
                cumulative_input: 0,
                cumulative_output: 0,
                last_input: 0,
                context_tokens: 0,
            },
            permission_mode: dch_config::PermissionMode::default(),
            overlay: dch_config::SessionOverlay::new(),
            history: Vec::new(),
            generation: 1,
        });
        assert_eq!(
            user_rows(&app),
            vec!["B's saved turn".to_string(), "B's prompt".to_string()],
            "B's prompt lands on B's transcript at the verdict"
        );
        assert!(
            app.conversation()
                .iter()
                .all(|message| !matches!(message, TuiMessage::Error { text, .. } if text == "A's late failure")),
            "and A's failure is not spliced into B's transcript"
        );
        assert_eq!(
            *calls.lock().expect("the hook's record"),
            vec![(2, false)],
            "B's turn saves once, with no engine history of A's riding it"
        );
    }

    #[test]
    fn a_reply_drained_in_a_later_batch_than_its_held_claim_waits_with_it() {
        // The claim is held in one drain; its reply and run end reach the
        // panel in a later one, still before the verdict. By stamp they are
        // ahead like their claim, so they wait with it rather than land in
        // a conversation whose prompt has not — and the verdict replays the
        // whole turn, oldest batch first, into the conversation it names.
        let held = uuid::Uuid::parse_str("11111111-1111-1111-1111-111111111111").expect("a uuid");
        let resumed =
            uuid::Uuid::parse_str("22222222-2222-2222-2222-222222222222").expect("a uuid");
        let mut app = TuiApp::new(dch_config::DchConfig::default());
        app.set_session_id(held.to_string());
        app.seed_messages(vec![TuiMessage::User {
            text: "A's earlier turn".to_string(),
            timestamp: chrono::Utc::now(),
            steered: false,
            unsent: false,
        }]);
        let (calls, hook) = recording_hook();
        app.set_turn_end_hook(hook);
        assert_eq!(
            app.state
                .overlay_generation
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
                .saturating_add(1),
            1,
            "the fixture: the driver counted the adoption before claiming"
        );
        app.state.push_sent(resumed, "B's prompt".to_string());
        app.drain_shared_state();
        assert_eq!(
            user_rows(&app),
            vec!["A's earlier turn".to_string()],
            "the claim waits in the first drain"
        );
        app.state
            .graduations
            .lock()
            .expect("the graduation lock")
            .extend([
                crate::observer::Graduation::Reply {
                    text: "B's reply".to_string(),
                    thinking: None,
                    boundary: 1,
                },
                crate::observer::Graduation::RunEnded {
                    duration_ms: 1_000,
                    success: true,
                    boundary: 1,
                },
            ]);
        app.drain_shared_state();
        assert!(
            assistant_rows(&app).is_empty(),
            "the reply waits in the second: {:?}",
            assistant_rows(&app)
        );
        assert!(
            calls.lock().expect("the hook's record").is_empty(),
            "and no save fires before the verdict"
        );

        app.apply_session_update(SessionUpdate::Resumed {
            id: resumed.to_string(),
            transcript: Vec::new(),
            tokens: crate::queue::ResumedTokens {
                cumulative_input: 0,
                cumulative_output: 0,
                last_input: 0,
                context_tokens: 0,
            },
            permission_mode: dch_config::PermissionMode::default(),
            overlay: dch_config::SessionOverlay::new(),
            history: Vec::new(),
            generation: 1,
        });
        assert_eq!(
            user_rows(&app),
            vec!["B's prompt".to_string()],
            "the verdict replays the claim into the conversation it names"
        );
        assert_eq!(
            assistant_rows(&app),
            vec!["B's reply".to_string()],
            "and the reply from the later batch under it"
        );
        assert_eq!(
            *calls.lock().expect("the hook's record"),
            vec![(1, false), (2, false)],
            "the first prompt saves at its landing and the turn's end after it, both into the \
             resumed session"
        );
    }

    #[test]
    fn a_history_published_before_the_claim_settles_no_summary_in_the_conversation_that_followed() {
        // A's run folds and ends, and its publication is queued before B is
        // claimed; B's run folds too, under its claim, and fails before it
        // publishes anything. The batch splits at B's claim: A's pass row
        // lands in A's conversation, and A's publication stays behind with
        // those rows. At the replay B's pass row owes its summary, and the
        // only publication that could answer it is A's — carried into the
        // hold, it would splice A's fold into B's transcript. The hold takes
        // the histories published under its claim and none other, so the row
        // keeps its debt.
        let held = uuid::Uuid::parse_str("11111111-1111-1111-1111-111111111111").expect("a uuid");
        let resumed =
            uuid::Uuid::parse_str("22222222-2222-2222-2222-222222222222").expect("a uuid");
        let mut app = TuiApp::new(dch_config::DchConfig::default());
        app.set_session_id(held.to_string());
        let pass_row = |tokens: u64| TuiMessage::Compacted {
            tokens_before: tokens,
            tokens_after: 5,
            reason: "threshold exceeded".to_string(),
            evicted: 3,
            duration_ms: 100,
            compactor: Some("structured".to_string()),
            compression_ratio: Some(2.0),
            summary: None,
            timestamp: chrono::Utc::now(),
        };
        let seq_a = app
            .state
            .event_seq
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        app.state
            .compactions
            .lock()
            .expect("the compaction lock")
            .push(crate::observer::CompactionEvent {
                boundary: 0,
                seq: seq_a,
                pass: 1,
                record: pass_row(10),
            });
        app.state
            .turn_histories
            .lock()
            .expect("the history lock")
            .push(crate::observer::TurnPublication {
                passes: 1,
                boundary: 0,
                history: std::sync::Arc::new(vec![loopctl::message::Message::user(
                    "## Conversation summary (compacted)\n- A's fold",
                )]),
            });
        app.state
            .graduations
            .lock()
            .expect("the graduation lock")
            .push(crate::observer::Graduation::RunEnded {
                duration_ms: 2_000,
                success: true,
                boundary: 0,
            });
        assert_eq!(
            app.state
                .overlay_generation
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
                .saturating_add(1),
            1,
            "the fixture: the driver counted the adoption before claiming"
        );
        app.state.push_sent(resumed, "B's prompt".to_string());
        let seq_b = app
            .state
            .event_seq
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        assert!(seq_b > seq_a, "B's pass queues after A's, under B's claim");
        app.state
            .compactions
            .lock()
            .expect("the compaction lock")
            .push(crate::observer::CompactionEvent {
                boundary: 1,
                seq: seq_b,
                pass: 1,
                record: pass_row(20),
            });
        app.state
            .graduations
            .lock()
            .expect("the graduation lock")
            .push(crate::observer::Graduation::RunEnded {
                duration_ms: 1_000,
                success: false,
                boundary: 1,
            });
        app.drain_shared_state();
        let passes_before: Vec<u64> = app
            .conversation()
            .iter()
            .filter_map(|message| match message {
                TuiMessage::Compacted {
                    tokens_before,
                    summary,
                    ..
                } => Some((*tokens_before, summary.clone())),
                _ => None,
            })
            .map(|(tokens, _)| tokens)
            .collect();
        assert_eq!(
            passes_before,
            vec![10],
            "A's pass row lands in A's conversation before the claim"
        );

        app.apply_session_update(SessionUpdate::Resumed {
            id: resumed.to_string(),
            transcript: Vec::new(),
            tokens: crate::queue::ResumedTokens {
                cumulative_input: 0,
                cumulative_output: 0,
                last_input: 0,
                context_tokens: 0,
            },
            permission_mode: dch_config::PermissionMode::default(),
            overlay: dch_config::SessionOverlay::new(),
            history: Vec::new(),
            generation: 1,
        });
        let passes_after: Vec<(u64, Option<String>)> = app
            .conversation()
            .iter()
            .filter_map(|message| match message {
                TuiMessage::Compacted {
                    tokens_before,
                    summary,
                    ..
                } => Some((*tokens_before, summary.clone())),
                _ => None,
            })
            .collect();
        assert_eq!(
            user_rows(&app),
            vec!["B's prompt".to_string()],
            "the replay lands B's claim"
        );
        assert_eq!(
            passes_after,
            vec![(20, None)],
            "and B's own pass row, its summary still owed: A's publication, \
             published before the claim, settles nothing in the conversation \
             that followed"
        );
    }

    #[test]
    fn a_live_claim_after_a_dropped_one_in_the_same_batch_opens_its_own_turn() {
        // The ended conversation's claim and its turn's rows, then the fresh
        // conversation's claim and its turn's rows, all in one batch drained
        // after the verdict: the first claim is dropped with its turn, the
        // second lands and its reply lands under it — the dropped turn does
        // not swallow the rows of the turn that follows it in the batch.
        let ended = uuid::Uuid::parse_str("11111111-1111-1111-1111-111111111111").expect("a uuid");
        let fresh = uuid::Uuid::parse_str("22222222-2222-2222-2222-222222222222").expect("a uuid");
        let mut app = TuiApp::new(dch_config::DchConfig::default());
        app.set_session_id(ended.to_string());
        let (calls, hook) = recording_hook();
        app.set_turn_end_hook(hook);
        app.state
            .push_sent(ended, "the ended run's prompt".to_string());
        app.state
            .graduations
            .lock()
            .expect("the graduation lock")
            .extend([
                crate::observer::Graduation::Reply {
                    text: "the ended run's reply".to_string(),
                    thinking: None,
                    boundary: 0,
                },
                crate::observer::Graduation::RunEnded {
                    duration_ms: 2_000,
                    success: true,
                    boundary: 0,
                },
            ]);
        assert_eq!(
            app.state
                .overlay_generation
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
                .saturating_add(1),
            1,
            "the fixture: the driver counted the clear before claiming"
        );
        app.state
            .push_sent(fresh, "the fresh session's prompt".to_string());
        app.state
            .graduations
            .lock()
            .expect("the graduation lock")
            .extend([
                crate::observer::Graduation::Reply {
                    text: "the fresh session's reply".to_string(),
                    thinking: None,
                    boundary: 1,
                },
                crate::observer::Graduation::RunEnded {
                    duration_ms: 1_000,
                    success: true,
                    boundary: 1,
                },
            ]);
        app.apply_session_update(SessionUpdate::SessionId {
            id: fresh.to_string(),
            cleared: true,
            generation: 1,
        });
        app.drain_shared_state();
        assert_eq!(
            user_rows(&app),
            vec!["the fresh session's prompt".to_string()],
            "the dropped claim leaves no row; the live one lands"
        );
        assert_eq!(
            assistant_rows(&app),
            vec!["the fresh session's reply".to_string()],
            "and the live turn's reply lands under it, not swallowed by the dropped turn"
        );
        assert_eq!(
            *calls.lock().expect("the hook's record"),
            vec![(2, false)],
            "the live turn saves once: its prompt and its reply, and nothing of the dropped turn"
        );
    }

    #[test]
    fn a_model_switch_verdict_landing_before_the_drain_keeps_the_retained_conversation_s_rows() {
        // A model switch keeps the conversation and moves the driver's count.
        // Its verdict lands before the drain, so the turn's rows arrive
        // stamped under the count before it. Judged against the transcript
        // epoch — unmoved by the switch — they land in the conversation they
        // were made in, and the turn's save carries its engine history.
        let held = uuid::Uuid::parse_str("11111111-1111-1111-1111-111111111111").expect("a uuid");
        let mut app = TuiApp::new(dch_config::DchConfig::default());
        app.set_session_id(held.to_string());
        let (calls, hook) = recording_hook();
        app.set_turn_end_hook(hook);
        app.state
            .push_sent(held, "the prompt before the switch".to_string());
        app.state
            .graduations
            .lock()
            .expect("the graduation lock")
            .extend([
                crate::observer::Graduation::Reply {
                    text: "the reply before the switch".to_string(),
                    thinking: None,
                    boundary: 0,
                },
                crate::observer::Graduation::RunEnded {
                    duration_ms: 1_000,
                    success: true,
                    boundary: 0,
                },
            ]);
        app.state
            .turn_histories
            .lock()
            .expect("the history lock")
            .push(crate::observer::TurnPublication {
                passes: 0,
                boundary: 0,
                history: std::sync::Arc::new(vec![loopctl::message::Message::user(
                    "the turn's engine history",
                )]),
            });
        app.apply_session_update(SessionUpdate::ModelName {
            name: "the switched model".to_string(),
            overlay: dch_config::SessionOverlay::new(),
        });
        assert_eq!(
            app.config_state.overlay_generation, 1,
            "the fixture: the switch's verdict moved the figure"
        );
        app.drain_shared_state();
        assert_eq!(
            user_rows(&app),
            vec!["the prompt before the switch".to_string()],
            "the prompt lands in the conversation the switch kept"
        );
        assert_eq!(
            assistant_rows(&app),
            vec!["the reply before the switch".to_string()],
            "and so does its reply"
        );
        assert_eq!(
            *calls.lock().expect("the hook's record"),
            vec![(2, true)],
            "the turn saves once, with the engine history the retained conversation published"
        );
    }

    #[test]
    fn a_resume_of_the_same_session_drops_the_left_conversation_s_rows() {
        // The session check cannot see this replacement: the resumed
        // session is the one the panel already holds. The transcript epoch
        // can — the resume's verdict moved it — so the rows from before the
        // reload are dropped like any left conversation's, and the reloaded
        // transcript stands alone until the session's own turn lands.
        let held = uuid::Uuid::parse_str("11111111-1111-1111-1111-111111111111").expect("a uuid");
        let mut app = TuiApp::new(dch_config::DchConfig::default());
        app.set_session_id(held.to_string());
        let (calls, hook) = recording_hook();
        app.set_turn_end_hook(hook);
        app.state
            .push_sent(held, "the prompt before the reload".to_string());
        app.state
            .graduations
            .lock()
            .expect("the graduation lock")
            .extend([
                crate::observer::Graduation::Reply {
                    text: "the reply before the reload".to_string(),
                    thinking: None,
                    boundary: 0,
                },
                crate::observer::Graduation::RunEnded {
                    duration_ms: 1_000,
                    success: true,
                    boundary: 0,
                },
            ]);
        app.apply_session_update(SessionUpdate::Resumed {
            id: held.to_string(),
            transcript: vec![TuiMessage::User {
                text: "the saved turn".to_string(),
                timestamp: chrono::Utc::now(),
                steered: false,
                unsent: false,
            }],
            tokens: crate::queue::ResumedTokens {
                cumulative_input: 0,
                cumulative_output: 0,
                last_input: 0,
                context_tokens: 0,
            },
            permission_mode: dch_config::PermissionMode::default(),
            overlay: dch_config::SessionOverlay::new(),
            history: Vec::new(),
            generation: 1,
        });
        app.drain_shared_state();
        assert_eq!(
            user_rows(&app),
            vec!["the saved turn".to_string()],
            "nothing of the conversation before the reload lands in the one reloaded"
        );
        assert!(
            assistant_rows(&app).is_empty(),
            "and neither does its reply: {:?}",
            assistant_rows(&app)
        );
        assert!(
            calls.lock().expect("the hook's record").is_empty(),
            "no save fires for a turn of the conversation the reload replaced"
        );
    }

    #[test]
    fn an_ahead_history_is_stashed_until_the_verdict_and_rides_the_turn_it_belongs_to() {
        // The narrow order the two buffer reads allow: a turn publishes its
        // history after a transition the panel has not seen, and the batch
        // reaching the drain holds that publication and no claim. Offered to
        // the hook it would be saved against the driver's current target —
        // the session that followed — so it is stashed, and it rejoins the
        // batch that lands once the verdict has caught up, under the turn it
        // belongs to.
        let held = uuid::Uuid::parse_str("11111111-1111-1111-1111-111111111111").expect("a uuid");
        let resumed =
            uuid::Uuid::parse_str("22222222-2222-2222-2222-222222222222").expect("a uuid");
        let mut app = TuiApp::new(dch_config::DchConfig::default());
        app.set_session_id(held.to_string());
        let (calls, hook) = recording_hook();
        app.set_turn_end_hook(hook);
        app.state
            .turn_histories
            .lock()
            .expect("the history lock")
            .push(crate::observer::TurnPublication {
                passes: 0,
                boundary: 1,
                history: std::sync::Arc::new(vec![loopctl::message::Message::user(
                    "the ahead turn's engine history",
                )]),
            });
        app.drain_shared_state();
        assert!(
            calls.lock().expect("the hook's record").is_empty(),
            "an ahead publication reaches no hook: {:?}",
            calls.lock().expect("the hook's record")
        );

        app.apply_session_update(SessionUpdate::Resumed {
            id: resumed.to_string(),
            transcript: Vec::new(),
            tokens: crate::queue::ResumedTokens {
                cumulative_input: 0,
                cumulative_output: 0,
                last_input: 0,
                context_tokens: 0,
            },
            permission_mode: dch_config::PermissionMode::default(),
            overlay: dch_config::SessionOverlay::new(),
            history: Vec::new(),
            generation: 1,
        });
        assert_eq!(
            app.state
                .overlay_generation
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
                .saturating_add(1),
            1,
            "the fixture: the driver counted the adoption the publication was stamped under"
        );
        app.state
            .push_sent(resumed, "the resumed session's prompt".to_string());
        app.state
            .graduations
            .lock()
            .expect("the graduation lock")
            .extend([
                crate::observer::Graduation::Reply {
                    text: "the resumed session's reply".to_string(),
                    thinking: None,
                    boundary: 1,
                },
                crate::observer::Graduation::RunEnded {
                    duration_ms: 500,
                    success: true,
                    boundary: 1,
                },
            ]);
        app.drain_shared_state();
        assert_eq!(
            user_rows(&app),
            vec!["the resumed session's prompt".to_string()],
            "the turn lands on the resumed transcript"
        );
        assert_eq!(
            *calls.lock().expect("the hook's record"),
            vec![(2, true)],
            "and its save carries the history that waited for it"
        );
        assert!(
            app.ahead.publications.is_empty()
                && app.ahead.compactions.is_empty()
                && app.ahead.failures.is_empty(),
            "the stash is spent: {} / {} / {}",
            app.ahead.publications.len(),
            app.ahead.compactions.len(),
            app.ahead.failures.len()
        );
    }

    #[test]
    fn an_outgoing_compaction_notice_never_lands_in_the_reloaded_transcript() {
        // A pass settled in the conversation the resume replaced, and its
        // row is still queued when the verdict lands ahead of the drain —
        // no claim ahead to hold the batch, so nothing else stands between
        // the row and the reloaded transcript. The event names the
        // conversation it belonged to by the count it fired under, and is
        // dropped there; a pass of the reloaded session's own turn lands,
        // and one that fired before a model switch lands too, since that
        // switch kept the conversation.
        let held = uuid::Uuid::parse_str("11111111-1111-1111-1111-111111111111").expect("a uuid");
        let mut app = TuiApp::new(dch_config::DchConfig::default());
        app.set_session_id(held.to_string());
        let pass_row = |tokens: u64, boundary: u64| crate::observer::CompactionEvent {
            seq: tokens,
            pass: 1,
            boundary,
            record: TuiMessage::Compacted {
                tokens_before: tokens,
                tokens_after: 5,
                reason: "threshold exceeded".to_string(),
                evicted: 3,
                duration_ms: 100,
                compactor: Some("structured".to_string()),
                compression_ratio: Some(2.0),
                summary: None,
                timestamp: chrono::Utc::now(),
            },
        };
        app.state
            .compactions
            .lock()
            .expect("the compaction lock")
            .push(pass_row(10, 0));
        app.apply_session_update(SessionUpdate::Resumed {
            id: held.to_string(),
            transcript: Vec::new(),
            tokens: crate::queue::ResumedTokens {
                cumulative_input: 0,
                cumulative_output: 0,
                last_input: 0,
                context_tokens: 0,
            },
            permission_mode: dch_config::PermissionMode::default(),
            overlay: dch_config::SessionOverlay::new(),
            history: Vec::new(),
            generation: 1,
        });
        app.drain_shared_state();
        assert!(
            app.conversation().is_empty(),
            "the outgoing conversation's pass row never reaches the reloaded transcript: {:?}",
            app.conversation().len()
        );

        app.state
            .compactions
            .lock()
            .expect("the compaction lock")
            .push(pass_row(20, 1));
        app.apply_session_update(SessionUpdate::ModelName {
            name: "the switched model".to_string(),
            overlay: dch_config::SessionOverlay::new(),
        });
        app.drain_shared_state();
        let passes: Vec<u64> = app
            .conversation()
            .iter()
            .filter_map(|message| match message {
                TuiMessage::Compacted { tokens_before, .. } => Some(*tokens_before),
                _ => None,
            })
            .collect();
        assert_eq!(
            passes,
            vec![20],
            "the reloaded session's own pass lands, across a model switch that kept the \
             conversation"
        );
    }

    #[test]
    fn a_reply_drained_into_the_emptied_view_leaves_with_the_clear_verdict() {
        let held = uuid::Uuid::parse_str("11111111-1111-1111-1111-111111111111").expect("a uuid");
        let fresh = uuid::Uuid::parse_str("22222222-2222-2222-2222-222222222222").expect("a uuid");
        let mut app = TuiApp::new(dch_config::DchConfig::default());
        app.set_session_id(held.to_string());
        app.seed_messages(vec![TuiMessage::User {
            text: "A's prompt".to_string(),
            timestamp: chrono::Utc::now(),
            steered: false,
            unsent: false,
        }]);
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        app.set_submit_tx(tx);
        app.run_command(Command::Clear);
        assert!(
            matches!(rx.try_recv(), Ok(crate::queue::Submission::Command { .. })),
            "the clear crosses"
        );
        assert!(
            app.conversation().is_empty(),
            "the view empties as the command is keyed"
        );
        app.state
            .graduations
            .lock()
            .expect("the graduation lock")
            .push(crate::observer::Graduation::Reply {
                text: "A's reply, completed while the verdict was out".to_string(),
                thinking: None,
                boundary: 0,
            });
        app.drain_shared_state();
        assert_eq!(
            assistant_rows(&app),
            vec!["A's reply, completed while the verdict was out".to_string()],
            "the fixture: the reply drained into the emptied view under the old count"
        );

        app.state
            .overlay_generation
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        app.state
            .push_sent(fresh, "the fresh session's prompt".to_string());
        app.apply_session_update(SessionUpdate::SessionId {
            id: fresh.to_string(),
            cleared: true,
            generation: 1,
        });
        app.drain_shared_state();
        assert_eq!(
            user_rows(&app),
            vec!["the fresh session's prompt".to_string()],
            "the verdict empties the transcript and replays the held prompt into it"
        );
        assert!(
            assistant_rows(&app).is_empty(),
            "and the ended conversation's reply is gone with it: {:?}",
            assistant_rows(&app)
        );
    }

    #[test]
    fn an_ahead_compaction_outcome_waits_for_its_verdict() {
        let held = uuid::Uuid::parse_str("11111111-1111-1111-1111-111111111111").expect("a uuid");
        let resumed =
            uuid::Uuid::parse_str("22222222-2222-2222-2222-222222222222").expect("a uuid");
        let mut app = TuiApp::new(dch_config::DchConfig::default());
        app.set_session_id(held.to_string());
        let (calls, hook) = recording_hook();
        app.set_turn_end_hook(hook);
        app.seed_messages(vec![TuiMessage::User {
            text: "A's earlier turn".to_string(),
            timestamp: chrono::Utc::now(),
            steered: false,
            unsent: false,
        }]);
        app.state
            .compactions
            .lock()
            .expect("the compaction lock")
            .push(crate::observer::CompactionEvent {
                seq: 0,
                pass: 1,
                boundary: 1,
                record: TuiMessage::Compacted {
                    tokens_before: 10,
                    tokens_after: 5,
                    reason: "threshold exceeded".to_string(),
                    evicted: 3,
                    duration_ms: 100,
                    compactor: Some("structured".to_string()),
                    compression_ratio: Some(2.0),
                    summary: None,
                    timestamp: chrono::Utc::now(),
                },
            });
        app.state
            .errors
            .lock()
            .expect("the error lock")
            .push(crate::observer::RunFailure {
                boundary: 1,
                text: "the resumed session's pass failed".to_string(),
            });
        app.drain_shared_state();
        assert_eq!(
            user_rows(&app),
            vec!["A's earlier turn".to_string()],
            "nothing of the ahead outcome lands in the outgoing transcript"
        );
        assert!(
            app.conversation()
                .iter()
                .all(|message| !matches!(message, TuiMessage::Compacted { .. })),
            "no compaction row: {:?}",
            app.conversation().len()
        );
        assert!(
            calls.lock().expect("the hook's record").is_empty(),
            "and no save fires for a failure of a turn not yet landed"
        );

        app.apply_session_update(SessionUpdate::Resumed {
            id: resumed.to_string(),
            transcript: Vec::new(),
            tokens: crate::queue::ResumedTokens {
                cumulative_input: 0,
                cumulative_output: 0,
                last_input: 0,
                context_tokens: 0,
            },
            permission_mode: dch_config::PermissionMode::default(),
            overlay: dch_config::SessionOverlay::new(),
            history: Vec::new(),
            generation: 1,
        });
        app.drain_shared_state();
        assert!(
            app.conversation()
                .iter()
                .any(|message| matches!(message, TuiMessage::Compacted { .. })),
            "the deferred pass row lands in the transcript the verdict installed"
        );
        assert!(
            app.conversation().iter().any(|message| matches!(
                message,
                TuiMessage::Error { text, .. } if text == "the resumed session's pass failed"
            )),
            "and its failure beside it"
        );
        assert_eq!(
            calls.lock().expect("the hook's record").len(),
            1,
            "one save for the resumed transcript's own outcome"
        );
    }

    #[test]
    fn a_current_failure_is_not_suppressed_by_a_stale_claim_in_the_same_batch() {
        let held = uuid::Uuid::parse_str("11111111-1111-1111-1111-111111111111").expect("a uuid");
        let left = uuid::Uuid::parse_str("22222222-2222-2222-2222-222222222222").expect("a uuid");
        let mut app = TuiApp::new(dch_config::DchConfig::default());
        app.set_session_id(held.to_string());
        let (calls, hook) = recording_hook();
        app.set_turn_end_hook(hook);
        app.apply_session_update(SessionUpdate::Resumed {
            id: held.to_string(),
            transcript: vec![TuiMessage::User {
                text: "the held session's saved turn".to_string(),
                timestamp: chrono::Utc::now(),
                steered: false,
                unsent: false,
            }],
            tokens: crate::queue::ResumedTokens {
                cumulative_input: 0,
                cumulative_output: 0,
                last_input: 0,
                context_tokens: 0,
            },
            permission_mode: dch_config::PermissionMode::default(),
            overlay: dch_config::SessionOverlay::new(),
            history: Vec::new(),
            generation: 1,
        });
        app.state
            .push_sent(left, "the left session's claim".to_string());
        app.state
            .graduations
            .lock()
            .expect("the graduation lock")
            .push(crate::observer::Graduation::RunEnded {
                duration_ms: 1_000,
                success: false,
                boundary: 1,
            });
        app.state
            .errors
            .lock()
            .expect("the error lock")
            .push(crate::observer::RunFailure {
                boundary: 1,
                text: "the current run failed".to_string(),
            });
        app.drain_shared_state();
        assert_eq!(
            user_rows(&app),
            vec!["the held session's saved turn".to_string()],
            "the left session's claim lands nowhere"
        );
        assert!(
            app.conversation().iter().any(|message| matches!(
                message,
                TuiMessage::Error { text, .. } if text == "the current run failed"
            )),
            "and the current run's failure lands in the current transcript"
        );
        assert_eq!(
            calls.lock().expect("the hook's record").len(),
            1,
            "the turn's save fires for its own end, whatever else the batch held"
        );
    }

    #[test]
    fn the_saved_machine_history_is_the_newest_committed_one_not_the_drained_publication() {
        let held = uuid::Uuid::parse_str("11111111-1111-1111-1111-111111111111").expect("a uuid");
        let mut app = TuiApp::new(dch_config::DchConfig::default());
        app.set_session_id(held.to_string());
        let seen = Arc::new(std::sync::Mutex::new(Vec::<
            Option<Arc<Vec<loopctl::message::Message>>>,
        >::new()));
        let sink = Arc::clone(&seen);
        app.set_turn_end_hook(Box::new(move |_, machine| {
            sink.lock().expect("the record").push(machine.cloned());
        }));
        app.state
            .push_sent(held, "the prompt before the fold".to_string());
        app.state
            .graduations
            .lock()
            .expect("the graduation lock")
            .push(crate::observer::Graduation::RunEnded {
                duration_ms: 1_000,
                success: true,
                boundary: 0,
            });
        app.state
            .turn_histories
            .lock()
            .expect("the history lock")
            .push(crate::observer::TurnPublication {
                passes: 0,
                boundary: 0,
                history: Arc::new(vec![loopctl::message::Message::user(
                    "the turn as it ended, before the fold",
                )]),
            });
        // The cache stands for the session the panel's transcript belongs
        // to, as the driver's stores do.
        *app.state.machine_history.lock().expect("the cache") =
            Some(crate::observer::MachineHistory {
                session: Some(held),
                messages: Arc::new(vec![loopctl::message::Message::user(
                    "## Conversation summary (compacted) — the fold",
                )]),
            });
        app.drain_shared_state();
        let seen = seen.lock().expect("the record").clone();
        assert_eq!(seen.len(), 1, "one save for the turn");
        let history = seen[0].clone().expect("the hook reads a history");
        assert_eq!(
            history[0].text_content(),
            "## Conversation summary (compacted) — the fold",
            "the newest committed history, the cache's"
        );
    }

    #[test]
    fn a_publication_drained_before_the_resume_verdict_keeps_its_own_history() {
        // The driver stored the resumed session's history before the panel
        // applied the verdict; A's publication drained in that window keeps
        // its own history.
        let held = uuid::Uuid::parse_str("11111111-1111-1111-1111-111111111111").expect("a uuid");
        let resumed =
            uuid::Uuid::parse_str("22222222-2222-2222-2222-222222222222").expect("a uuid");
        let mut app = TuiApp::new(dch_config::DchConfig::default());
        app.set_session_id(held.to_string());
        let seen = Arc::new(std::sync::Mutex::new(Vec::<
            Option<Arc<Vec<loopctl::message::Message>>>,
        >::new()));
        let sink = Arc::clone(&seen);
        app.set_turn_end_hook(Box::new(move |_, machine| {
            sink.lock().expect("the record").push(machine.cloned());
        }));
        app.state
            .push_sent(held, "A's prompt, before the resume was keyed".to_string());
        app.state
            .graduations
            .lock()
            .expect("the graduation lock")
            .push(crate::observer::Graduation::RunEnded {
                duration_ms: 1_000,
                success: true,
                boundary: 0,
            });
        app.state
            .turn_histories
            .lock()
            .expect("the history lock")
            .push(crate::observer::TurnPublication {
                passes: 0,
                boundary: 0,
                history: Arc::new(vec![loopctl::message::Message::user(
                    "A's turn as it ended",
                )]),
            });
        // The driver adopted the resumed session and stored its history;
        // the panel has not heard of the adoption yet.
        *app.state.machine_history.lock().expect("the cache") =
            Some(crate::observer::MachineHistory {
                session: Some(resumed),
                messages: Arc::new(vec![loopctl::message::Message::user("B's resumed history")]),
            });
        app.drain_shared_state();
        let seen = seen.lock().expect("the record").clone();
        assert_eq!(seen.len(), 1, "one save for the turn");
        let history = seen[0].as_ref().expect("the hook reads a history");
        assert_eq!(
            history[0].text_content(),
            "A's turn as it ended",
            "A's publication keeps its own history, never the cache stored for the resumed \
             session"
        );
    }

    #[test]
    fn a_claim_dropped_by_its_session_takes_its_turn_s_rows_with_it() {
        // The one drop the stamp cannot see: a claim made for a session
        // the verdict that catches up does not name. Its reply and run end
        // carry the same figure the verdict applied, so by stamp alone they
        // would land — in a conversation whose prompt was just dropped. The
        // dropped claim takes its turn's rows with it, and no save fires for
        // a turn whose prompt never landed; the session's own turn, claimed
        // under it, lands and saves as any turn does.
        let held = uuid::Uuid::parse_str("11111111-1111-1111-1111-111111111111").expect("a uuid");
        let claimed =
            uuid::Uuid::parse_str("22222222-2222-2222-2222-222222222222").expect("a uuid");
        let resumed =
            uuid::Uuid::parse_str("33333333-3333-3333-3333-333333333333").expect("a uuid");
        let mut app = TuiApp::new(dch_config::DchConfig::default());
        app.set_session_id(held.to_string());
        let (calls, hook) = recording_hook();
        app.set_turn_end_hook(hook);
        assert_eq!(
            app.state
                .overlay_generation
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
                .saturating_add(1),
            1,
            "the fixture: the driver counted the adoption before claiming"
        );
        app.state.push_sent(
            claimed,
            "the claim for a session the verdict will not name".to_string(),
        );
        app.state
            .graduations
            .lock()
            .expect("the graduation lock")
            .extend([
                crate::observer::Graduation::Reply {
                    text: "the dropped claim's reply".to_string(),
                    thinking: None,
                    boundary: 1,
                },
                crate::observer::Graduation::RunEnded {
                    duration_ms: 1_000,
                    success: true,
                    boundary: 1,
                },
            ]);
        app.state
            .turn_histories
            .lock()
            .expect("the history lock")
            .push(crate::observer::TurnPublication {
                passes: 0,
                boundary: 1,
                history: std::sync::Arc::new(vec![loopctl::message::Message::user(
                    "the dropped claim's engine history",
                )]),
            });
        app.apply_session_update(SessionUpdate::Resumed {
            id: resumed.to_string(),
            transcript: Vec::new(),
            tokens: crate::queue::ResumedTokens {
                cumulative_input: 0,
                cumulative_output: 0,
                last_input: 0,
                context_tokens: 0,
            },
            permission_mode: dch_config::PermissionMode::default(),
            overlay: dch_config::SessionOverlay::new(),
            history: Vec::new(),
            generation: 1,
        });
        app.drain_shared_state();
        assert!(
            user_rows(&app).is_empty() && assistant_rows(&app).is_empty(),
            "the dropped claim's turn lands nowhere: {:?} / {:?}",
            user_rows(&app),
            assistant_rows(&app)
        );
        assert!(
            calls.lock().expect("the hook's record").is_empty(),
            "and no save fires for a turn whose prompt never landed"
        );

        app.state
            .push_sent(resumed, "the resumed session's prompt".to_string());
        app.state
            .graduations
            .lock()
            .expect("the graduation lock")
            .extend([
                crate::observer::Graduation::Reply {
                    text: "the resumed session's reply".to_string(),
                    thinking: None,
                    boundary: 1,
                },
                crate::observer::Graduation::RunEnded {
                    duration_ms: 500,
                    success: true,
                    boundary: 1,
                },
            ]);
        app.drain_shared_state();
        assert_eq!(
            user_rows(&app),
            vec!["the resumed session's prompt".to_string()],
            "the resumed session's own claim lands"
        );
        assert_eq!(
            assistant_rows(&app),
            vec!["the resumed session's reply".to_string()],
            "and its turn with it"
        );
        assert_eq!(
            calls.lock().expect("the hook's record").len(),
            1,
            "saved once, as any turn"
        );
    }

    #[test]
    fn a_failure_of_the_held_turn_rides_the_hold_with_its_prompt() {
        // B's prompt is claimed and its run fails before the panel drains,
        // with the verdict still to come. The failure was recorded under the
        // claim's count, so it is B's: it waits with the held prompt instead
        // of landing on the outgoing transcript, and lands on the resumed one
        // beside the prompt when the verdict replays the turn.
        let held = uuid::Uuid::parse_str("11111111-1111-1111-1111-111111111111").expect("a uuid");
        let resumed =
            uuid::Uuid::parse_str("22222222-2222-2222-2222-222222222222").expect("a uuid");
        let mut app = TuiApp::new(dch_config::DchConfig::default());
        app.set_session_id(held.to_string());
        app.seed_messages(vec![TuiMessage::User {
            text: "A's earlier turn".to_string(),
            timestamp: chrono::Utc::now(),
            steered: false,
            unsent: false,
        }]);
        assert_eq!(
            app.state
                .overlay_generation
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
                .saturating_add(1),
            1,
            "the fixture: the driver counted the adoption before claiming"
        );
        app.state.push_sent(resumed, "B's prompt".to_string());
        app.state
            .graduations
            .lock()
            .expect("the graduation lock")
            .push(crate::observer::Graduation::RunEnded {
                duration_ms: 1_000,
                success: false,
                boundary: 1,
            });
        app.state
            .errors
            .lock()
            .expect("the error lock")
            .push(crate::observer::RunFailure {
                boundary: 1,
                text: "B's run failed".to_string(),
            });
        app.drain_shared_state();
        let error_rows = |app: &TuiApp| -> Vec<String> {
            app.conversation()
                .iter()
                .filter_map(|message| match message {
                    TuiMessage::Error { text, .. } => Some(text.clone()),
                    _ => None,
                })
                .collect()
        };
        assert!(
            error_rows(&app).is_empty() && user_rows(&app).len() == 1,
            "nothing of B's turn, its failure included, reaches the outgoing transcript: {:?}",
            error_rows(&app)
        );

        app.apply_session_update(SessionUpdate::Resumed {
            id: resumed.to_string(),
            transcript: Vec::new(),
            tokens: crate::queue::ResumedTokens {
                cumulative_input: 0,
                cumulative_output: 0,
                last_input: 0,
                context_tokens: 0,
            },
            permission_mode: dch_config::PermissionMode::default(),
            overlay: dch_config::SessionOverlay::new(),
            history: Vec::new(),
            generation: 1,
        });
        assert_eq!(
            user_rows(&app),
            vec!["B's prompt".to_string()],
            "the prompt lands on the resumed transcript"
        );
        assert_eq!(
            error_rows(&app),
            vec!["B's run failed".to_string()],
            "and its failure beside it, in the transcript of the run that failed"
        );
    }

    #[test]
    fn a_verdict_landing_before_the_drain_drops_the_left_conversation_s_last_rows() {
        // The other order the run loop allows: the resume's verdict is
        // applied before the panel drains, so A's final reply and run end
        // arrive with no claim ahead of them to hold — straight into a
        // conversation that is already B's. Stamped under the count the
        // panel has passed, they are dropped: never spliced into B's
        // transcript, never saved under B at its next turn end, and no save
        // fires for them either. What the new session produces afterwards
        // carries the new count and lands.
        let held = uuid::Uuid::parse_str("11111111-1111-1111-1111-111111111111").expect("a uuid");
        let resumed =
            uuid::Uuid::parse_str("22222222-2222-2222-2222-222222222222").expect("a uuid");
        let mut app = TuiApp::new(dch_config::DchConfig::default());
        app.set_session_id(held.to_string());
        app.seed_messages(vec![TuiMessage::User {
            text: "A's earlier turn".to_string(),
            timestamp: chrono::Utc::now(),
            steered: false,
            unsent: false,
        }]);
        let (calls, hook) = recording_hook();
        app.set_turn_end_hook(hook);
        assert_eq!(
            app.state
                .overlay_generation
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
                .saturating_add(1),
            1,
            "the fixture: the driver counted the adoption"
        );
        app.state
            .graduations
            .lock()
            .expect("the graduation lock")
            .extend([
                crate::observer::Graduation::Reply {
                    text: "A's final reply".to_string(),
                    thinking: None,
                    boundary: 0,
                },
                crate::observer::Graduation::RunEnded {
                    duration_ms: 2_000,
                    success: true,
                    boundary: 0,
                },
            ]);
        app.state
            .turn_histories
            .lock()
            .expect("the history lock")
            .push(crate::observer::TurnPublication {
                passes: 0,
                boundary: 0,
                history: std::sync::Arc::new(vec![loopctl::message::Message::user(
                    "A's engine history",
                )]),
            });
        app.apply_session_update(SessionUpdate::Resumed {
            id: resumed.to_string(),
            transcript: vec![TuiMessage::User {
                text: "B's saved turn".to_string(),
                timestamp: chrono::Utc::now(),
                steered: false,
                unsent: false,
            }],
            tokens: crate::queue::ResumedTokens {
                cumulative_input: 0,
                cumulative_output: 0,
                last_input: 0,
                context_tokens: 0,
            },
            permission_mode: dch_config::PermissionMode::default(),
            overlay: dch_config::SessionOverlay::new(),
            history: Vec::new(),
            generation: 1,
        });
        assert_eq!(
            user_rows(&app),
            vec!["B's saved turn".to_string()],
            "the verdict installs B's transcript alone"
        );
        app.drain_shared_state();
        assert!(
            assistant_rows(&app)
                .iter()
                .all(|text| text != "A's final reply"),
            "A's final reply, stamped under the count the panel has passed, lands nowhere: {:?}",
            assistant_rows(&app)
        );
        assert!(
            calls.lock().expect("the hook's record").is_empty(),
            "and no save fires for a turn whose conversation the verdict replaced"
        );
        app.state
            .turn_histories
            .lock()
            .expect("the history lock")
            .push(crate::observer::TurnPublication {
                passes: 0,
                boundary: 0,
                history: std::sync::Arc::new(vec![loopctl::message::Message::user(
                    "A's history, drained on its own after the verdict",
                )]),
            });
        app.drain_shared_state();
        assert!(
            calls.lock().expect("the hook's record").is_empty(),
            "nor for a history the left conversation published, drained alone"
        );

        app.state
            .graduations
            .lock()
            .expect("the graduation lock")
            .extend([
                crate::observer::Graduation::Reply {
                    text: "B's reply".to_string(),
                    thinking: None,
                    boundary: 1,
                },
                crate::observer::Graduation::RunEnded {
                    duration_ms: 500,
                    success: true,
                    boundary: 1,
                },
            ]);
        app.drain_shared_state();
        assert_eq!(
            assistant_rows(&app),
            vec!["B's reply".to_string()],
            "the new session's own rows carry the new count and land"
        );
        assert_eq!(
            calls.lock().expect("the hook's record").len(),
            1,
            "and their save fires"
        );
    }

    #[test]
    fn a_held_first_prompt_saves_the_session_when_it_lands() {
        let ended = uuid::Uuid::new_v4();
        let fresh = uuid::Uuid::parse_str("22222222-2222-2222-2222-222222222222").expect("a uuid");
        let mut app = TuiApp::new(dch_config::DchConfig::default());
        app.set_session_id(ended.to_string());
        let (calls, hook) = recording_hook();
        app.set_turn_end_hook(hook);
        app.seed_messages(vec![TuiMessage::User {
            text: "the ended conversation's turn".to_string(),
            timestamp: chrono::Utc::now(),
            steered: false,
            unsent: false,
        }]);
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        app.set_submit_tx(tx);
        app.run_command(Command::Clear);
        assert!(
            matches!(
                rx.try_recv(),
                Ok(crate::queue::Submission::Command {
                    command: SessionCommand::Clear
                })
            ),
            "the clear crosses"
        );
        assert_eq!(
            app.state
                .overlay_generation
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
                .saturating_add(1),
            1,
            "the fixture: the driver counted the rotation before claiming"
        );
        app.state
            .push_sent(fresh, "the fresh session's first prompt".to_string());
        app.drain_shared_state();
        assert!(
            calls.lock().expect("the hook's record").is_empty(),
            "the held first prompt fires no save before the verdict"
        );

        app.apply_session_update(SessionUpdate::SessionId {
            id: fresh.to_string(),
            cleared: true,
            generation: 1,
        });
        assert_eq!(
            user_rows(&app),
            vec!["the fresh session's first prompt".to_string()],
            "the emptied conversation takes the held prompt as its first row"
        );
        assert_eq!(
            *calls.lock().expect("the hook's record"),
            vec![(1, false)],
            "and the save it owes fires at its landing, against the fresh conversation"
        );
    }

    #[test]
    fn a_turn_of_a_conversation_the_panel_left_is_dropped_with_it() {
        let ended = uuid::Uuid::new_v4();
        let fresh = uuid::Uuid::parse_str("22222222-2222-2222-2222-222222222222").expect("a uuid");
        let mut app = TuiApp::new(dch_config::DchConfig::default());
        app.set_session_id(ended.to_string());
        let (calls, hook) = recording_hook();
        app.set_turn_end_hook(hook);
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        app.set_submit_tx(tx);
        app.state
            .push_sent(ended, "the ended run's prompt".to_string());
        app.state
            .graduations
            .lock()
            .expect("the graduation lock")
            .extend([
                crate::observer::Graduation::Reply {
                    boundary: 0,
                    text: "the ended run's reply".to_string(),
                    thinking: None,
                },
                crate::observer::Graduation::RunEnded {
                    boundary: 0,
                    duration_ms: 1_000,
                    success: true,
                },
            ]);
        app.state
            .turn_histories
            .lock()
            .expect("the history lock")
            .push(crate::observer::TurnPublication {
                passes: 0,
                boundary: 0,
                history: std::sync::Arc::new(vec![loopctl::message::Message::user(
                    "the ended run's engine history",
                )]),
            });
        app.run_command(Command::Clear);
        assert!(
            matches!(
                rx.try_recv(),
                Ok(crate::queue::Submission::Command {
                    command: SessionCommand::Clear
                })
            ),
            "the clear crosses behind the run's rows, before the panel drains them"
        );
        app.apply_session_update(SessionUpdate::SessionId {
            id: fresh.to_string(),
            cleared: true,
            generation: 1,
        });
        assert_eq!(
            app.state
                .overlay_generation
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
                .saturating_add(1),
            1,
            "the fixture: the fresh session's claim carries the rotated count"
        );
        app.state
            .push_sent(fresh, "the fresh session's prompt".to_string());
        app.drain_shared_state();
        assert_eq!(
            user_rows(&app),
            vec!["the fresh session's prompt".to_string()],
            "the ended run's rows never reach the fresh conversation"
        );
        assert!(
            assistant_rows(&app)
                .iter()
                .all(|text| text != "the ended run's reply"),
            "and neither does its reply: {:?}",
            assistant_rows(&app)
        );
        assert_eq!(
            *calls.lock().expect("the hook's record"),
            vec![(1, false)],
            "the one save is the fresh prompt's own, at its landing — the ended turn's engine \
             history never rides it, and no second save fires for that turn"
        );

        app.state
            .graduations
            .lock()
            .expect("the graduation lock")
            .extend([
                crate::observer::Graduation::Reply {
                    boundary: 1,
                    text: "the fresh reply".to_string(),
                    thinking: None,
                },
                crate::observer::Graduation::RunEnded {
                    boundary: 1,
                    duration_ms: 500,
                    success: true,
                },
            ]);
        app.drain_shared_state();
        assert_eq!(
            assistant_rows(&app),
            vec!["the fresh reply".to_string()],
            "the fresh session's own turn lands after it: the panel never stopped landing"
        );
        assert_eq!(
            *calls.lock().expect("the hook's record"),
            vec![(1, false), (2, false)],
            "and its turn's save fires after it"
        );
    }

    #[test]
    fn guidance_read_under_a_session_the_panel_has_not_adopted_waits_for_its_verdict() {
        let (observer, state) = crate::observer::TuiObserverState::new().into_observer();
        let mut app = TuiApp::from_observer_state(dch_config::DchConfig::default(), state.clone());
        let held = uuid::Uuid::parse_str("11111111-1111-1111-1111-111111111111").expect("a uuid");
        app.set_session_id(held.to_string());
        app.set_composer_history(crate::input::ComposerHistory::new());
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        app.set_submit_tx(tx);
        app.state
            .push_sent(held, "the current session's prompt".to_string());
        app.drain_shared_state();
        let adopted =
            uuid::Uuid::parse_str("22222222-2222-2222-2222-222222222222").expect("a uuid");
        app.run_command(Command::Resume {
            target: Some(adopted.to_string()),
        });
        assert!(app.pending_resume, "the fixture: the resume is pending");
        state.push_steered("read under B".to_string());
        state.note_adoption(adopted);
        assert_eq!(
            state
                .overlay_generation
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
                .saturating_add(1),
            1,
            "the fixture: the driver counted the adoption before the boundary read the steer"
        );
        observer.on_turn_start(&loopctl::observer::TurnStartContext {
            turn: 1,
            query: String::new(),
        });
        app.drain_shared_state();
        assert_eq!(
            app.session_history(),
            Some(vec!["the current session's prompt".to_string()]),
            "the steer read under B waits: the current session's cell takes nothing for a run \
             the panel has not adopted"
        );
        assert!(
            user_rows(&app).iter().all(|text| text != "read under B"),
            "and its row with it: {:?}",
            user_rows(&app)
        );
        app.apply_session_update(SessionUpdate::Resumed {
            id: adopted.to_string(),
            transcript: Vec::new(),
            tokens: crate::queue::ResumedTokens {
                cumulative_input: 0,
                cumulative_output: 0,
                last_input: 0,
                context_tokens: 0,
            },
            permission_mode: dch_config::PermissionMode::default(),
            overlay: dch_config::SessionOverlay::new(),
            history: vec!["B's earlier prompt".to_string()],
            generation: 1,
        });
        assert_eq!(
            app.session_history(),
            Some(vec![
                "B's earlier prompt".to_string(),
                "read under B".to_string()
            ]),
            "once the verdict adopts B, the steer lands on B's recall once"
        );
        assert_eq!(
            user_rows(&app),
            vec!["read under B".to_string()],
            "and its row on B's transcript, once"
        );
    }

    #[test]
    fn a_verdict_replays_the_side_list_into_the_editor_alone_and_the_claims_fill_the_cell() {
        // Two prompts keyed behind a /clear and a third dropped while it
        // waited. The verdict re-seeds the editor from the side list — the
        // dropped one too, offered as it would be with no change pending —
        // and writes nothing to the shared cell; the claims that follow
        // record the two once each, where the verdict's own replay would have
        // stood them beside themselves. The dropped prompt is never claimed
        // and never saved.
        let mut app = TuiApp::new(dch_config::DchConfig::default());
        let held = uuid::Uuid::new_v4();
        app.set_session_id(held.to_string());
        app.set_composer_history(crate::input::ComposerHistory::new());
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        app.set_submit_tx(tx);
        app.run_command(Command::Clear);
        let _ = rx.try_recv();
        let mut dropped = None;
        for text in [
            "first behind the clear",
            "second behind the clear",
            "dropped behind the clear",
        ] {
            app.submit_text(text.to_string());
            let crate::queue::Submission::Run { id } = rx.try_recv().expect("the prompt crosses")
            else {
                panic!("a prompt travels as a run")
            };
            if text.starts_with("dropped") {
                dropped = Some(id);
            }
        }
        assert!(
            app.remove_queued(dropped.expect("the dropped prompt's id"))
                .is_some(),
            "the fixture: the dropped prompt leaves the queue"
        );
        let fresh = uuid::Uuid::parse_str("22222222-2222-2222-2222-222222222222")
            .expect("the verdict names a session");
        app.apply_session_update(SessionUpdate::SessionId {
            id: fresh.to_string(),
            cleared: true,
            generation: 1,
        });
        assert_eq!(
            app.session_history(),
            Some(vec![]),
            "the verdict writes nothing to the shared cell"
        );
        let mut recalled = Vec::new();
        for _ in 0..3 {
            app.composer
                .input
                .handle_key(KeyEvent::new(KeyCode::Up, KeyModifiers::NONE), 80);
            recalled.push(app.composer.input.text().to_string());
        }
        assert_eq!(
            recalled,
            vec![
                "dropped behind the clear",
                "second behind the clear",
                "first behind the clear"
            ],
            "the editor recalls the side list newest first, the dropped prompt among them"
        );
        app.composer.input.set_text(String::new());
        assert_eq!(
            app.state
                .overlay_generation
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
                .saturating_add(1),
            1,
            "the fixture: the driver counted the adoption before claiming the prompt"
        );
        for text in ["first behind the clear", "second behind the clear"] {
            app.state.push_sent(fresh, text.to_string());
        }
        app.drain_shared_state();
        assert_eq!(
            app.session_history(),
            Some(vec![
                "first behind the clear".to_string(),
                "second behind the clear".to_string()
            ]),
            "each claim records once, and the dropped prompt never"
        );
    }

    #[test]
    fn a_resume_verdict_replays_the_side_list_into_the_editor_alone_and_the_claims_fill_the_cell() {
        // The same contract on a resume: two prompts keyed behind /resume
        // and one dropped while it waited. The verdict re-seeds the editor
        // with the target's history and the side list, and the shared cell
        // takes the target's history alone until the claims land.
        let mut app = TuiApp::new(dch_config::DchConfig::default());
        let held = uuid::Uuid::new_v4();
        app.set_session_id(held.to_string());
        app.set_composer_history(crate::input::ComposerHistory::new());
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        app.set_submit_tx(tx);
        app.run_command(Command::Resume {
            target: Some("11111111-1111-1111-1111-111111111111".to_string()),
        });
        let _ = rx.try_recv();
        let mut dropped = None;
        for text in [
            "first behind the resume",
            "second behind the resume",
            "dropped behind the resume",
        ] {
            app.submit_text(text.to_string());
            let crate::queue::Submission::Run { id } = rx.try_recv().expect("the prompt crosses")
            else {
                panic!("a prompt travels as a run")
            };
            if text.starts_with("dropped") {
                dropped = Some(id);
            }
        }
        assert!(
            app.remove_queued(dropped.expect("the dropped prompt's id"))
                .is_some(),
            "the fixture: the dropped prompt leaves the queue"
        );
        let resumed = uuid::Uuid::parse_str("11111111-1111-1111-1111-111111111111")
            .expect("the verdict names a session");
        app.apply_session_update(SessionUpdate::Resumed {
            id: resumed.to_string(),
            transcript: Vec::new(),
            tokens: crate::queue::ResumedTokens {
                cumulative_input: 0,
                cumulative_output: 0,
                last_input: 0,
                context_tokens: 0,
            },
            permission_mode: dch_config::PermissionMode::default(),
            overlay: dch_config::SessionOverlay::new(),
            history: vec!["B's earlier prompt".to_string()],
            generation: 0,
        });
        assert_eq!(
            app.session_history(),
            Some(vec!["B's earlier prompt".to_string()]),
            "the verdict writes the target's history and nothing of the side list"
        );
        let mut recalled = Vec::new();
        for _ in 0..3 {
            app.composer
                .input
                .handle_key(KeyEvent::new(KeyCode::Up, KeyModifiers::NONE), 80);
            recalled.push(app.composer.input.text().to_string());
        }
        assert_eq!(
            recalled,
            vec![
                "dropped behind the resume",
                "second behind the resume",
                "first behind the resume"
            ],
            "the editor recalls the side list newest first over B's own history"
        );
        app.composer.input.set_text(String::new());
        for text in ["first behind the resume", "second behind the resume"] {
            app.state.push_sent(resumed, text.to_string());
        }
        app.drain_shared_state();
        assert_eq!(
            app.session_history(),
            Some(vec![
                "B's earlier prompt".to_string(),
                "first behind the resume".to_string(),
                "second behind the resume".to_string()
            ]),
            "each claim records once on B's history, and the dropped prompt never"
        );
    }

    #[test]
    fn a_refused_resume_leaves_the_recall_whole_and_drops_the_side_list() {
        // The driver could not adopt the target: the current session stands,
        // its recall — the prompt keyed behind the resume included, recorded
        // on it all along — untouched, and the side list held for the resumed
        // session is let go with the pending flag.
        let mut app = TuiApp::new(dch_config::DchConfig::default());
        let held = uuid::Uuid::new_v4();
        app.set_session_id(held.to_string());
        app.set_composer_history(crate::input::ComposerHistory::new());
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        app.set_submit_tx(tx);
        app.run_command(Command::Resume {
            target: Some("11111111-1111-1111-1111-111111111111".to_string()),
        });
        let _ = rx.try_recv();
        app.submit_text("keyed behind the refused resume".to_string());
        app.state
            .push_sent(held, "keyed behind the refused resume".to_string());
        app.drain_shared_state();
        assert!(app.pending_resume, "the fixture: the resume is pending");
        app.apply_session_update(SessionUpdate::ResumeRefused);
        assert!(!app.pending_resume, "the pending flag drops");
        assert!(
            app.pending_fresh_recall.is_empty(),
            "and the side list is let go"
        );
        assert_eq!(
            app.session_history(),
            Some(vec!["keyed behind the refused resume".to_string()]),
            "the current session's recall keeps the prompt"
        );
    }

    #[test]
    fn a_resume_no_loop_can_take_arms_no_pending_state() {
        // A standalone panel has no channel to send on: the refusal stands
        // as the only notice, nothing waits for a verdict that cannot
        // come, and the next prompt records on the current session's
        // recall rather than on a side list no verdict would replay.
        let mut app = TuiApp::new(dch_config::DchConfig::default());
        app.set_composer_history(crate::input::ComposerHistory::new());
        app.run_command(Command::Resume {
            target: Some("11111111-1111-1111-1111-111111111111".to_string()),
        });
        let out = app
            .transient_notice
            .as_ref()
            .expect("the refusal answers")
            .0
            .clone();
        assert!(
            out.contains("no agent loop to command"),
            "the send's refusal stands, not a progress notice over it: {out:?}"
        );
        assert!(!app.pending_resume, "no verdict is waited for");
        assert!(
            app.pending_fresh_recall.is_empty(),
            "and the side list is never armed"
        );
        app.submit_text("keyed after the refused resume".to_string());
        assert_eq!(
            app.session_history(),
            Some(vec!["keyed after the refused resume".to_string()]),
            "the prompt records on the current session's recall"
        );
        assert!(app.pending_fresh_recall.is_empty(), "and on no side list");
    }

    #[test]
    fn a_resume_a_gone_driver_refuses_keeps_the_waiting_prompts() {
        // The driver left between a prompt and the command: the send is
        // refused, and the waiting prompt is not dropped for a resume that
        // never leaves.
        let mut app = TuiApp::new(dch_config::DchConfig::default());
        app.set_composer_history(crate::input::ComposerHistory::new());
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        app.set_submit_tx(tx);
        app.submit_text("waiting on the driver".to_string());
        assert_eq!(app.queued_len(), 1, "the fixture: a prompt waits");
        drop(rx);
        app.run_command(Command::Resume {
            target: Some("11111111-1111-1111-1111-111111111111".to_string()),
        });
        let out = app
            .transient_notice
            .as_ref()
            .expect("the refusal answers")
            .0
            .clone();
        assert!(
            out.contains("the driver has gone"),
            "the send's refusal stands: {out:?}"
        );
        assert_eq!(
            app.queued_len(),
            1,
            "the waiting prompt stays in the queue for the session that keeps it"
        );
        assert!(!app.pending_resume, "and no verdict is waited for");
    }

    #[test]
    fn a_second_session_change_while_one_is_pending_is_refused() {
        // One transition at a time, across the two commands: a second
        // /resume, a /clear behind a /resume and a /resume behind a
        // /clear are each refused and send nothing. Two resumes keyed
        // before either verdict would replace both recall lists again
        // under the second, and the prompt keyed behind the first would
        // run in the resumed session with no row of recall to show for it.
        let first = "11111111-1111-1111-1111-111111111111".to_string();
        let second = "22222222-2222-2222-2222-222222222222".to_string();
        let mut app = TuiApp::new(dch_config::DchConfig::default());
        app.set_composer_history(crate::input::ComposerHistory::new());
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        app.set_submit_tx(tx);
        app.run_command(Command::Resume {
            target: Some(first.clone()),
        });
        assert!(
            matches!(
                rx.try_recv(),
                Ok(crate::queue::Submission::Command {
                    command: SessionCommand::Resume { .. }
                })
            ),
            "the first resume crosses"
        );
        app.submit_text("keyed behind the resume".to_string());
        let _ = rx.try_recv();
        app.run_command(Command::Resume {
            target: Some(second.clone()),
        });
        let out = app
            .transient_notice
            .as_ref()
            .expect("the refusal answers")
            .0
            .clone();
        assert!(
            out.contains("a session change is pending"),
            "the second resume is refused: {out:?}"
        );
        app.run_command(Command::Clear);
        let out = app
            .transient_notice
            .as_ref()
            .expect("the refusal answers")
            .0
            .clone();
        assert!(
            out.contains("a resume is pending"),
            "and a clear behind the resume: {out:?}"
        );
        assert!(rx.try_recv().is_err(), "neither refusal sends anything");
        let resumed = uuid::Uuid::parse_str(&first).expect("the verdict names a session");
        app.apply_session_update(SessionUpdate::Resumed {
            id: first,
            transcript: Vec::new(),
            tokens: crate::queue::ResumedTokens {
                cumulative_input: 0,
                cumulative_output: 0,
                last_input: 0,
                context_tokens: 0,
            },
            permission_mode: dch_config::PermissionMode::default(),
            overlay: dch_config::SessionOverlay::new(),
            history: vec!["the resumed session's earlier prompt".to_string()],
            generation: 0,
        });
        app.composer
            .input
            .handle_key(KeyEvent::new(KeyCode::Up, KeyModifiers::NONE), 80);
        assert_eq!(
            app.composer.input.text(),
            "keyed behind the resume",
            "the one verdict replays the prompt keyed behind the one resume into the editor"
        );
        app.composer.input.set_text(String::new());
        app.state
            .push_sent(resumed, "keyed behind the resume".to_string());
        app.drain_shared_state();
        assert_eq!(
            app.session_history(),
            Some(vec![
                "the resumed session's earlier prompt".to_string(),
                "keyed behind the resume".to_string()
            ]),
            "and the claim records it on the resumed cell once"
        );
        assert!(!app.pending_resume, "and the pending flag is consumed");

        app.run_command(Command::Clear);
        assert!(
            matches!(
                rx.try_recv(),
                Ok(crate::queue::Submission::Command {
                    command: SessionCommand::Clear
                })
            ),
            "a clear keyed after the verdict crosses"
        );
        app.run_command(Command::Resume {
            target: Some(second),
        });
        let out = app
            .transient_notice
            .as_ref()
            .expect("the refusal answers")
            .0
            .clone();
        assert!(
            out.contains("a session change is pending"),
            "and a resume behind the clear: {out:?}"
        );
        assert!(
            rx.try_recv().is_err(),
            "the refusal behind the clear sends nothing"
        );
    }

    #[test]
    fn a_stale_refusal_keeps_the_retained_running_configuration_visible() {
        // The loop kept a configuration the panel's layers do not resolve
        // to, and a command keyed before that is refused as stale: the
        // restore hands the layers back, and the running configuration the
        // refusal publishes behind them keeps the retained one on display —
        // /config does not show the blank fallback of layers no runner could
        // be built from.
        let mut app = TuiApp::new(dch_config::DchConfig::default());
        let mut running = dch_config::DchConfig::default();
        running.api.fallback_model = Some("the retained runner's fallback".to_string());
        let document = toml::Value::try_from(&running).expect("the running config serializes");
        app.apply_session_update(SessionUpdate::RunningConfig {
            config: document.clone(),
        });
        app.apply_session_update(SessionUpdate::ConfigRestored {
            overlay: dch_config::SessionOverlay::new(),
            defaults: None,
            generation: 1,
        });
        app.apply_session_update(SessionUpdate::RunningConfig { config: document });
        assert_eq!(
            app.config.api.fallback_model,
            Some("the retained runner's fallback".to_string()),
            "the refusal's running configuration stands over the restored layers' resolution"
        );
    }

    #[test]
    fn a_running_config_verdict_holds_what_the_loop_runs() {
        // The engine kept a configuration the panel's layers do not resolve
        // to — one that names no fallback model and a shorter turn budget
        // than the layers the panel holds state: the verdict's document is
        // re-read through the loader and held as the effective config, while
        // the display keys follow the panel's own layers, which still apply.
        let mut config = dch_config::DchConfig::default();
        config.display.theme = "dch".to_string();
        config.api.fallback_model = Some("the layers' own fallback".to_string());
        let mut app = TuiApp::new(config);
        let layered = app.theme.name;
        let mut running = dch_config::DchConfig::default();
        running.display.theme = "nord".to_string();
        running.api.fallback_model = None;
        running.runner.max_turns = 77;
        let document = toml::Value::try_from(&running).expect("the running config serializes");
        app.apply_session_update(SessionUpdate::RunningConfig { config: document });
        assert_eq!(
            app.config.api.fallback_model, None,
            "the effective config is the engine's — the retained absence of a fallback, not the \
             layers' own"
        );
        assert_eq!(
            app.config.runner.max_turns, 77,
            "and every construction field with it"
        );
        assert_eq!(
            app.theme.name, layered,
            "the display keys follow the panel's own layers, not the snapshot's"
        );
        command_output(&mut app, "/set theme nord");
        assert_eq!(
            app.theme.name,
            Theme::by_name("nord").expect("nord is a palette").name,
            "and the panel's layers still apply on top"
        );
    }

    #[test]
    fn an_overlay_commit_verdict_publishes_no_live_history() {
        // A value command that landed changed the saver's envelope, and the
        // driver queued its save with the commit. The display's part in the
        // verdict is to re-date its snapshots from the driver's count and
        // nothing else: the turn-end hook — the path that reads the live
        // conversation, the counters and the machine history — does not
        // fire for it, whichever session the display holds, so no verdict
        // taken after a resume moved the saver can carry the resumed
        // session's history or totals under the session that committed.
        let mut app = TuiApp::new(dch_config::DchConfig::default());
        let published = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let seen = std::sync::Arc::clone(&published);
        app.set_turn_end_hook(Box::new(move |_conversation, _machine| {
            seen.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }));
        app.apply_session_update(SessionUpdate::OverlayCommitted { generation: 2 });
        app.host.session_id = Some(uuid::Uuid::new_v4().to_string());
        app.apply_session_update(SessionUpdate::OverlayCommitted { generation: 3 });
        assert_eq!(
            app.config_state.overlay_generation, 3,
            "the verdict re-dates the panel's snapshots from the driver's count"
        );
        assert_eq!(
            published.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "and publishes nothing: the committed envelope is the driver's to save"
        );
        app.apply_session_update(SessionUpdate::Provider {
            model: "other-model".to_string(),
            overlay: dch_config::SessionOverlay::new(),
            base_url: "https://base.example".to_string(),
            api_type: "openai".to_string(),
        });
        assert_eq!(
            published.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "and a provider verdict publishes no live history either"
        );
    }
    #[test]
    fn a_reconfigure_is_dated_with_the_driver_changes_the_panel_took_in() {
        // The stamp is the panel's own count of the verdicts, resumes, and
        // rotations it has applied: zero before any, one after a model
        // verdict — so a snapshot built before a verdict is dated behind
        // the driver's count and the driver can decline it.
        let mut app = TuiApp::new(dch_config::DchConfig::default());
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        app.host.submit_tx = Some(tx);
        command_output(&mut app, "/set max_turns 42");
        assert_eq!(
            reconfigure_stamp(&mut rx),
            0,
            "no driver-side change has landed yet"
        );
        let mut committed = dch_config::SessionOverlay::new();
        committed.set("api.model", toml::Value::String("m2".to_string()));
        app.apply_session_update(SessionUpdate::ModelName {
            name: "m2".to_string(),
            overlay: committed,
        });
        command_output(&mut app, "/set max_turns 43");
        assert_eq!(
            reconfigure_stamp(&mut rx),
            1,
            "the verdict the panel took in is counted"
        );
    }

    #[test]
    fn a_seeded_recall_is_what_up_recalls() {
        // The launch resume's seed: before anything is typed, the
        // editor's recall list is the session's own prompts, newest last.
        let mut app = TuiApp::new(dch_config::DchConfig::default());
        app.seed_composer_history(vec!["first".to_string(), "second".to_string()]);
        assert!(
            app.handle_key(crossterm::event::KeyEvent::new(
                crossterm::event::KeyCode::Up,
                crossterm::event::KeyModifiers::NONE,
            )),
            "Up is taken as a recall"
        );
        assert_eq!(
            app.composer.input.text(),
            "second",
            "Up recalls the resumed session's newest prompt"
        );
    }

    #[test]
    fn a_setg_writes_the_loaded_file_in_place_keeping_comments() {
        // The editor rule pinned at the panel: /setg re-reads the file
        // at the moment of the write, changes one key in place, keeps
        // every comment, validates before staging, and lands the result
        // atomically. The session follows the new default at once for a
        // key it never overrode, and a key it did override keeps its own
        // value — the notice names which.
        let dir = tempfile::tempdir().expect("tempdir");
        let file = dir.path().join("config.toml");
        std::fs::write(&file, "# my turns budget\n[runner]\nmax_turns = 200\n")
            .expect("the file stands");
        let mut app = TuiApp::new(dch_config::DchConfig::default());
        app.set_defaults_target(Some(DefaultsTarget {
            source: Some(file.clone()),
            dir: dir.path().to_path_buf(),
        }));
        let out = command_output(&mut app, "/setg max_turns 50");
        assert!(
            out.contains("now your default") && out.contains("this session follows it"),
            "the session picks the new default up: {out:?}"
        );
        assert_eq!(app.config_state.defaults.runner.max_turns, 50);
        assert_eq!(
            app.config.runner.max_turns, 50,
            "the default applies at once"
        );
        let written = std::fs::read_to_string(&file).expect("the file reads");
        assert!(
            written.contains("# my turns budget") && written.contains("max_turns = 50"),
            "the comment survives beside the changed key: {written}"
        );
        // An overriding session keeps its own value.
        command_output(&mut app, "/set max_turns 42");
        let out = command_output(&mut app, "/setg max_turns 60");
        assert!(
            out.contains("this session keeps its own 42"),
            "the override is the pin: {out:?}"
        );
        assert_eq!(app.config.runner.max_turns, 42);
        assert_eq!(app.config_state.defaults.runner.max_turns, 60);
    }

    #[test]
    fn a_setg_that_the_loader_would_refuse_leaves_the_file_byte_identical() {
        // The validation gate, pinned at the panel: an edited document
        // the loader refuses never lands, and the file the user keeps is
        // not rewritten on the way to the refusal — the refusal names
        // the field, and the session's own values are untouched.
        let dir = tempfile::tempdir().expect("tempdir");
        let file = dir.path().join("config.toml");
        let original = "# keep\n[runner]\nmax_turns = 200\n";
        std::fs::write(&file, original).expect("the file stands");
        let mut app = TuiApp::new(dch_config::DchConfig::default());
        app.set_defaults_target(Some(DefaultsTarget {
            source: Some(file.clone()),
            dir: dir.path().to_path_buf(),
        }));
        let out = command_output(&mut app, "/setg turn_timeout_secs 60");
        assert!(
            out.contains("could not set the default turn_timeout_secs")
                && out.contains("must be at least 120"),
            "the fields gate refuses before the writer is reached: {out:?}"
        );
        assert_eq!(
            std::fs::read_to_string(&file).expect("the file reads"),
            original,
            "byte for byte"
        );
        assert_eq!(
            app.config.runner.turn_timeout_secs, 300,
            "the session's own value never moved"
        );
    }

    #[test]
    fn set_of_an_unknown_theme_is_refused_whole() {
        // The whole /set theme nonsense story at the command level: the
        // notice refuses naming the word, the config keeps its theme,
        // and nothing is stored — no "applied now", no silent fallback
        // at the next launch.
        let mut app = TuiApp::new(dch_config::DchConfig::default());
        let out = command_output(&mut app, "/set theme not-a-theme");
        assert!(
            out.contains("no theme named") && out.contains("not-a-theme"),
            "the refusal names the word and the listing: {out:?}"
        );
        assert!(
            !out.contains("applied now"),
            "a refused set never claims it applied: {out:?}"
        );
        assert_eq!(
            app.config.display.theme, "dch",
            "the config keeps its theme"
        );
        assert!(
            !app.config_state.overlay.contains("display.theme"),
            "a refused set stores nothing"
        );
    }

    #[test]
    fn set_of_an_off_ladder_effort_is_refused_whole() {
        // The command-level half: `/set reasoning_effort hihg` is
        // refused with the ladder named, the config keeps its value,
        // and nothing is stored — the next start stays constructible.
        let mut app = TuiApp::new(dch_config::DchConfig::default());
        let out = command_output(&mut app, "/set reasoning_effort hihg");
        assert!(
            out.contains("could not set reasoning_effort") && out.contains("hihg"),
            "the refusal names the field and the word: {out:?}"
        );
        assert!(
            app.config.api.reasoning_effort.is_none(),
            "the config keeps its value"
        );
        assert!(
            !app.config_state.overlay.contains("api.reasoning_effort"),
            "a refused set stores nothing"
        );
    }

    #[test]
    fn set_of_a_bricking_value_is_refused_whole() {
        // The command-level gate on values the loader would refuse:
        // `/set turn_timeout_secs 60` is refused at the field gate with
        // the loader's floor named, the config keeps its value, and
        // nothing is stored — the next start stays possible.
        let mut app = TuiApp::new(dch_config::DchConfig::default());
        let out = command_output(&mut app, "/set turn_timeout_secs 60");
        assert!(
            out.contains("could not set turn_timeout_secs") && out.contains("120"),
            "the refusal names the field and the floor: {out:?}"
        );
        assert_eq!(
            app.config.runner.turn_timeout_secs, 300,
            "the config keeps its value"
        );
        assert!(
            !app.config_state
                .overlay
                .contains("runner.turn_timeout_secs"),
            "a refused set stores nothing"
        );
    }

    #[test]
    fn the_exit_notice_reads_a_prompt_whose_sent_event_is_still_pending() {
        // A prompt submitted in the same instant as `/exit` can leave
        // its Sent graduation undrained when the command runs: without
        // the drain the notice would claim nothing was sent while the
        // exit's own save writes the prompt. The drain lands the row
        // first, and the notice says the session is saved.
        let mut subject = TuiApp::new(dch_config::DchConfig::default());
        subject
            .state
            .graduations
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(crate::observer::Graduation::Sent {
                seq: 0,
                text: "the instant prompt".to_string(),
                steered: false,
                session: None,
                boundary: 0,
            });
        subject.exit_command();
        assert_eq!(
            subject.notice_text().as_deref(),
            Some("exiting — the session is saved"),
            "the drained prompt counts as sent: {:?}",
            subject.notice_text()
        );
    }

    #[test]
    fn the_exit_notice_is_truthful_about_what_stood_before_it() {
        // The no-prompt wording must not claim "no session was saved":
        // false after a `/clear`, whose conversation stands saved under
        // its own id, and false for a resumed empty session, whose file
        // stands. It names the store; the prompt wording is unchanged.
        let mut app = TuiApp::new(dch_config::DchConfig::default());
        app.exit_command();
        let said = app.transient_notice.as_ref().map(|(text, _)| text.clone());
        assert!(
            said.as_deref()
                .is_some_and(|text| text.contains("sessions already in the store stand as saved")),
            "the cleared-shaped exit names the store: {said:?}"
        );

        app.push_message(TuiMessage::User {
            text: "a sent prompt".to_string(),
            timestamp: chrono::Utc::now(),
            steered: false,
            unsent: false,
        });
        app.exit_command();
        let said = app.transient_notice.as_ref().map(|(text, _)| text.clone());
        assert!(
            said.as_deref()
                .is_some_and(|text| text.contains("the session is saved")),
            "the prompt-shaped exit names the save: {said:?}"
        );
    }
    #[test]
    fn a_clear_re_applies_the_display_layers_the_rotation_dropped() {
        // `/set theme nord`, then a landed `/clear`: the overlay empties
        // and the layers resolve to the file's own spelling, and the
        // screen follows — the palette leaves the display with the
        // rotation, not only the /config row.
        let mut app = TuiApp::new(dch_config::DchConfig::default());
        app.set_config_command("theme", "nord");
        let nord = Theme::by_name("nord").expect("nord is in the registry");
        assert_eq!(
            app.theme.name, nord.name,
            "fixture premise: the session's theme renders"
        );
        app.land_clear_on_the_panel();
        let default = Theme::by_name(&dch_config::DchConfig::default().display.theme)
            .expect("the default theme is in the registry");
        assert_eq!(
            app.theme.name, default.name,
            "the fresh session renders its own layers"
        );
    }

    #[test]
    fn a_preset_named_under_the_launch_flag_is_refused_with_the_flag_named() {
        // `--permissions-preset` rides the flags layer, which outranks
        // the overlay: a `/preset p2` under it would be reported as
        // selected while the gate kept enforcing the flag's — the same
        // refusal `/model` gets under `--model`, naming the flag.
        let mut app = TuiApp::new(dch_config::DchConfig::default());
        app.config_state
            .flags
            .set("permissions.preset", toml::Value::String("p1".to_string()));
        app.run_command(Command::Preset {
            name: Some("p2".to_string()),
        });
        let said = app.transient_notice.as_ref().map(|(text, _)| text.clone());
        assert!(
            said.as_deref()
                .is_some_and(|text| text.contains("--permissions-preset p1")),
            "the refusal names the flag's selection: {said:?}"
        );
        assert!(
            said.as_deref()
                .is_some_and(|text| text.contains("outranks")),
            "the refusal says the flag outranks the command: {said:?}"
        );
        assert_eq!(
            app.config.permissions.preset, None,
            "no selection lands while the flag governs"
        );
    }

    #[test]
    fn a_default_write_whose_layers_refuse_keeps_the_panel_honest() {
        // Two sessions on one defaults file: the other session's write
        // landed a relation this session's overlay breaks. The file
        // write itself stands, but the panel must not adopt the file as
        // its defaults nor claim success — the refusal notice is the
        // whole answer, and the panel keeps the defaults it ran.
        let dir = tempfile::tempdir().expect("tempdir");
        let file = dir.path().join("config.toml");
        std::fs::write(
            &file,
            "runner.read_max_bytes = 1000\nrunner.max_tool_output_chars = 5000\n",
        )
        .expect("the defaults file stands");
        let mut app = TuiApp::new(
            dch_config::DchConfig::from_toml_str(
                "runner.read_max_bytes = 1000\nrunner.max_tool_output_chars = 5000\n",
            )
            .expect("the fixture parses"),
        );
        app.config_state
            .overlay
            .set("runner.read_max_bytes", toml::Value::Integer(6_000));
        app.set_defaults_target(Some(DefaultsTarget {
            source: Some(file.clone()),
            dir: dir.path().to_path_buf(),
        }));
        app.run_command(Command::SetGlobal {
            key: "theme".to_string(),
            value: "nord".to_string(),
        });
        let said = app.transient_notice.as_ref().map(|(text, _)| text.clone());
        assert!(
            said.as_deref()
                .is_some_and(|text| text.contains("no longer resolve")),
            "the refusal names the broken relation: {said:?}"
        );
        assert!(
            said.as_deref()
                .is_some_and(|text| text.contains("written to the defaults file")),
            "and the written file, since the write stands: {said:?}"
        );
        assert!(
            !said
                .as_deref()
                .is_some_and(|text| text.contains("now your default")),
            "no success rides a refused adoption: {said:?}"
        );
        assert_ne!(
            app.config_state.defaults.display.theme, "nord",
            "the panel keeps the defaults it ran"
        );
        let landed = std::fs::read_to_string(&file).expect("the written file stands");
        assert!(
            landed.contains("theme = \"nord\""),
            "the file write itself landed, as /setg's contract says: {landed}"
        );
    }

    #[test]
    fn a_setg_of_permission_mode_rides_the_mode_move_with_its_defaults() {
        // The mode key's default is the one a single command could not
        // carry: the loop rebuilds under the mode through the mode command,
        // and the written defaults and their hash ride that command — one
        // command, no adoption ahead of the build — so the loop adopts them
        // only once its build stands, and a build that cannot leaves the
        // session on the defaults it ran. The move carries the session's
        // layer as a delta, which a `/setg` leaves without the key.
        let dir = tempfile::tempdir().expect("tempdir");
        let mut app = TuiApp::new(dch_config::DchConfig::default());
        app.set_defaults_target(Some(DefaultsTarget {
            source: None,
            dir: dir.path().to_path_buf(),
        }));
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        app.host.submit_tx = Some(tx);
        app.run_command(Command::SetGlobal {
            key: "permission_mode".to_string(),
            value: "read_only".to_string(),
        });
        let crate::queue::Submission::Command { command } =
            rx.try_recv().expect("the move crosses to the driver")
        else {
            panic!("a command, not a prompt");
        };
        let SessionCommand::Mode {
            mode,
            stated,
            defaults: Some(defaults),
            defaults_hash: Some(hash),
            ..
        } = command
        else {
            panic!("the move is a mode command carrying the written defaults: {command:?}");
        };
        assert_eq!(
            mode,
            dch_config::PermissionMode::ReadOnly,
            "the loop is asked for the mode the file now defaults to"
        );
        assert!(
            !stated,
            "and the delta states no mode on the session's layer"
        );
        assert_eq!(
            defaults.runner.permission_mode,
            dch_config::PermissionMode::ReadOnly,
            "the written file's defaults ride with the move"
        );
        assert!(
            hash != 0,
            "and the file's hash rides beside them, so the next resume never calls this \
             session's own write a move: {hash}"
        );
        assert!(
            rx.try_recv().is_err(),
            "the move is the whole command — no adoption rides ahead of the build"
        );
    }

    #[test]
    fn a_reload_never_moves_the_live_mode_and_the_operator_s_move_still_does() {
        // The gate's cell moves in one step with the mode command only when
        // the operator named the mode — `/mode`, `/unset permission_mode`. A
        // defaults reload never writes it: a reload that leaves the mode
        // where it stands sends no command at all, and one whose reloaded
        // value differs from the panel's previous config — a `/setg` of the
        // key, or an unrelated edit classifying a damaged restore's settled
        // mode as moved — sends the mode command and leaves the cell for the
        // driver's committed verdict, so no dispatch between the two reads a
        // mode the operator did not select.
        let dir = tempfile::tempdir().expect("tempdir");
        let mut app = TuiApp::new(dch_config::DchConfig::default());
        app.set_defaults_target(Some(DefaultsTarget {
            source: None,
            dir: dir.path().to_path_buf(),
        }));
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        app.host.submit_tx = Some(tx);
        let running = app.config.runner.permission_mode;
        let cell: dch_config::SharedPermissionMode =
            std::sync::Arc::new(std::sync::Mutex::new(running));
        app.set_permission_mode_cell(Some(std::sync::Arc::clone(&cell)));
        let requests = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));
        app.set_permission_mode_requests(Some(std::sync::Arc::clone(&requests)));

        app.run_command(Command::SetGlobal {
            key: "theme".to_string(),
            value: "nord".to_string(),
        });
        let crate::queue::Submission::Command {
            command: SessionCommand::Reconfigure { .. },
        } = rx.try_recv().expect("the reload crosses to the driver")
        else {
            panic!("a reload of an unmoved mode is a reconfigure, never a mode command")
        };
        assert_eq!(
            *cell
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
            running,
            "a reload that leaves the mode where it stands writes no cell"
        );
        assert!(
            rx.try_recv().is_err(),
            "and sends no mode command beside it"
        );

        app.run_command(Command::SetGlobal {
            key: "permission_mode".to_string(),
            value: "read_only".to_string(),
        });
        let crate::queue::Submission::Command {
            command: SessionCommand::Mode { mode, deferred, .. },
        } = rx.try_recv().expect("the moved mode crosses to the driver")
        else {
            panic!("a moved mode is a mode command")
        };
        assert_eq!(
            mode,
            dch_config::PermissionMode::ReadOnly,
            "the driver is asked for the mode the file now defaults to"
        );
        assert_eq!(
            deferred,
            Some(crate::queue::DeferredMode {
                replaced: running,
                requests: 0,
            }),
            "and told the mode the cell held and the request count it read, to commit under once \
             the rebuild stands"
        );
        assert_eq!(
            *cell
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
            running,
            "and the cell waits for the driver's verdict: a reload never moves the live mode itself"
        );
        app.run_command(Command::Mode {
            name: Some("interactive".to_string()),
        });
        let crate::queue::Submission::Command {
            command: SessionCommand::Mode { mode, deferred, .. },
        } = rx
            .try_recv()
            .expect("the operator's mode crosses to the driver")
        else {
            panic!("a /mode is a mode command")
        };
        assert_eq!(mode, dch_config::PermissionMode::Interactive);
        assert_eq!(
            deferred, None,
            "the operator's move flipped the cell itself: nothing is left for the driver to commit"
        );
        assert_eq!(
            requests.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "and raised the request count under the cell's lock, so a reload keyed before it \
             commits over no flip of the operator's"
        );
        assert_eq!(
            *cell
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
            dch_config::PermissionMode::Interactive,
            "while the operator's own move flips the cell in the same step, as before"
        );
    }

    #[test]
    fn a_resume_claims_the_composer_history_for_the_adopted_session() {
        // The panel's half of the resume, beside the driver's retarget: the
        // adopted session's prompts replace the cell's list and are claimed
        // for its id, so the save lane — which reads the cell only for the
        // target's own session — files that list under the resumed session
        // and nothing under another's until a `/clear` empties it.
        let mut app = TuiApp::new(dch_config::DchConfig::default());
        let cell = crate::input::ComposerHistory::new();
        cell.push("the ended session's prompt".to_string());
        app.set_composer_history(cell.clone());
        let resumed = uuid::Uuid::parse_str("11111111-1111-1111-1111-111111111111")
            .expect("the fixture's id — the update below carries the same");
        app.apply_session_update(SessionUpdate::Resumed {
            id: "11111111-1111-1111-1111-111111111111".to_string(),
            transcript: Vec::new(),
            tokens: crate::queue::ResumedTokens {
                cumulative_input: 0,
                cumulative_output: 0,
                last_input: 0,
                context_tokens: 0,
            },
            permission_mode: dch_config::PermissionMode::Auto,
            overlay: dch_config::SessionOverlay::new(),
            history: vec!["the resumed session's prompt".to_string()],
            generation: 0,
        });
        assert_eq!(
            cell.snapshot_for(resumed),
            Some(vec!["the resumed session's prompt".to_string()]),
            "the resumed session's prompts are its own on the cell"
        );
        assert_eq!(
            cell.snapshot_for(uuid::Uuid::new_v4()),
            None,
            "and no other session's file carries them"
        );
        app.land_clear_on_the_panel();
        assert!(
            cell.snapshot_for(uuid::Uuid::new_v4())
                .is_some_and(|list| list.is_empty()),
            "the /clear empties the list and releases the claim"
        );
    }

    #[test]
    fn a_setg_of_a_model_the_file_declares_since_the_launch_lands() {
        // The closed set is read where it stands — the file, at the write —
        // and not off the panel's copy from the launch: an entry hand-added
        // to `[[models]]` since is one the default may name, and a name no
        // entry declares is still refused by the file's own check.
        let dir = tempfile::tempdir().expect("tempdir");
        let file = dir.path().join("config.toml");
        let declared = "[[models]]\nmodel = \"glm-5.3\"\n";
        std::fs::write(&file, declared).expect("the file stands");
        let config = dch_config::DchConfig {
            models: vec![dch_config::ModelProfile {
                model: "glm-5.3".to_string(),
                ..dch_config::ModelProfile::default()
            }],
            ..dch_config::DchConfig::default()
        };
        let mut app = TuiApp::new(config.clone());
        app.set_config_defaults(config);
        app.set_defaults_target(Some(DefaultsTarget {
            source: Some(file.clone()),
            dir: dir.path().to_path_buf(),
        }));
        std::fs::write(
            &file,
            "[[models]]\nmodel = \"glm-5.3\"\n\n[[models]]\nmodel = \"glm-5.4\"\n",
        )
        .expect("the file gains an entry after the launch");
        let out = command_output(&mut app, "/setg model glm-5.4");
        assert!(
            out.contains("model = glm-5.4 — now your default"),
            "the entry the file now declares lands: {out:?}"
        );
        let written = std::fs::read_to_string(&file).expect("the file reads");
        assert!(
            written.contains("model = \"glm-5.4\"") && written.contains("model = \"glm-5.3\""),
            "the file keeps its entries and names the default: {written}"
        );
        let out = command_output(&mut app, "/setg model cloude-haiku");
        assert!(
            out.contains("could not set the default model")
                && out.contains("glm-5.3, glm-5.4")
                && out.contains("the file is untouched"),
            "a name no entry declares is refused by the file's check, naming its entries: {out:?}"
        );
        assert_eq!(
            std::fs::read_to_string(&file).expect("the file reads"),
            written,
            "the refusal writes nothing"
        );
    }

    #[test]
    fn a_setg_reads_its_relations_off_the_file_not_the_session() {
        // The pair the two readings disagree on: a `/set` moved the
        // session's `read_max_bytes` to 60000, and the file still carries
        // 49,152 — a `max_tool_output_chars` of 50,000 holds against the
        // file and is the file's to accept, whatever the session's figure
        // would say. The write lands, and whether the session can run the
        // pair under its own override is then the loop's verdict — the
        // notice names the written file and the session's figure as the
        // loop's, where the write's own refusal used to blame 60000.
        let (_dir, file, target) = file_target("[runner]\nread_max_bytes = 49152\n");
        let mut app = TuiApp::new(dch_config::DchConfig::default());
        app.set_defaults_target(Some(target));
        assert_eq!(
            app.config.runner.read_max_bytes, 49_152,
            "the fixture reads back"
        );
        command_output(&mut app, "/set read_max_bytes 60000");
        assert_eq!(
            app.config.runner.read_max_bytes, 60_000,
            "the session overrides the figure"
        );
        let out = command_output(&mut app, "/setg max_tool_output_chars 50000");
        assert!(
            out.contains("written to the defaults file")
                && out.contains("the session keeps its values")
                && out.contains("read_max_bytes = 60000"),
            "the write stands, and the loop's own verdict names the session's figure: {out:?}"
        );
        assert!(
            !out.contains("the file is untouched"),
            "nothing says the write was refused: {out:?}"
        );
        let written = std::fs::read_to_string(&file).expect("the file reads");
        assert!(
            written.contains("max_tool_output_chars = 50000")
                && written.contains("read_max_bytes = 49152"),
            "the file takes the value against its own figure: {written}"
        );
    }

    #[test]
    fn a_defaults_reload_applies_every_field_it_moved_and_rebuilds_for_any_that_needs_it() {
        // The file is read back whole on a /setg: a theme and a runner
        // field edited by hand since the launch land with the keyed write,
        // and each is applied by its own class — the palette follows the
        // theme the reload brought in, and the runner field asks for the
        // rebuild the keyed display write alone would not.
        let (_dir, file, target) = file_target("[display]\nverbosity = \"normal\"\n");
        let mut app = TuiApp::new(dch_config::DchConfig::default());
        app.set_defaults_target(Some(target));
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        app.host.submit_tx = Some(tx);
        let opened_on = app.theme.name;
        let nord = Theme::by_name("nord").expect("nord is a palette").name;
        assert_ne!(opened_on, nord, "the panel opens on another palette");
        std::fs::write(
            &file,
            "[display]\nverbosity = \"normal\"\ntheme = \"nord\"\n[runner]\nmax_turns = 9\n",
        )
        .expect("the hand edit since the launch");
        command_output(&mut app, "/setg verbosity quiet");
        assert_eq!(
            app.theme.name, nord,
            "the palette follows the theme the reload brought in"
        );
        assert_eq!(
            app.config.runner.max_turns, 9,
            "and the runner field the reload brought in is adopted"
        );
        let crate::queue::Submission::Command {
            command: SessionCommand::Reconfigure { rebuild, .. },
        } = rx.try_recv().expect("the setg crosses to the driver")
        else {
            panic!("a value command travels as a reconfigure")
        };
        assert!(
            rebuild,
            "a construction field moved beside the keyed write asks for the rebuild"
        );
    }

    #[test]
    fn a_setg_validates_the_limit_pair_against_the_file_it_edits() {
        // The session's cached defaults carry a 60 000 read ceiling; the
        // file was hand-edited down to 49 152 since. A `/setg` of the cap
        // is checked against the file, not the cache: 50 000 lands, where
        // the cached figure would have refused it; 40 000 is refused by the
        // document's own validation under the lock, naming the read
        // ceiling the file carries, and the file is untouched.
        let (_dir, file, target) = file_target("[runner]\nread_max_bytes = 49152\n");
        let mut cached = dch_config::DchConfig::default();
        cached.runner.read_max_bytes = 60_000;
        cached.runner.max_tool_output_chars = 60_000;
        let mut app = TuiApp::new(cached);
        app.set_defaults_target(Some(target));
        let out = command_output(&mut app, "/setg max_tool_output_chars 50000");
        assert!(
            out.contains("now your default"),
            "the cap lands against the file's own read ceiling: {out:?}"
        );
        let written = std::fs::read_to_string(&file).expect("the file reads");
        assert!(
            written.contains("max_tool_output_chars = 50000"),
            "the file carries it: {written}"
        );
        let out = command_output(&mut app, "/setg max_tool_output_chars 40000");
        assert!(
            out.contains("the file is untouched") && out.contains("read_max_bytes = 49152"),
            "the document's own validation refuses a cap under the file's read ceiling, \
             naming it: {out:?}"
        );
        let written = std::fs::read_to_string(&file).expect("the file reads");
        assert!(
            written.contains("max_tool_output_chars = 50000"),
            "and the file still carries the earlier write: {written}"
        );
    }

    #[test]
    fn a_defaults_reload_rebuilds_for_a_change_outside_the_command_vocabulary() {
        // The command vocabulary covers the scalar keys only; an MCP
        // server edited into the file by hand moves nothing in it yet
        // changes what a runner must be built with, so a `/setg` that
        // reloads the file beside it asks for the rebuild. A hand edit
        // that touches the display keys alone stays on the no-rebuild
        // path. (A `[[models]]` entry would not do for the fixture: it
        // re-selects `api.model`, a command key that already asks for the
        // build.)
        let (_dir, file, target) = file_target("[display]\nverbosity = \"normal\"\n");
        let mut app = TuiApp::new(dch_config::DchConfig::default());
        app.set_defaults_target(Some(target));
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        app.host.submit_tx = Some(tx);
        std::fs::write(
            &file,
            "[display]\nverbosity = \"normal\"\ntheme = \"nord\"\n\
             [[mcp.servers]]\nname = \"extra\"\ncommand = \"npx\"\n",
        )
        .expect("the hand edit since the launch");
        command_output(&mut app, "/setg verbosity quiet");
        let crate::queue::Submission::Command {
            command: SessionCommand::Reconfigure { rebuild, .. },
        } = rx.try_recv().expect("the setg crosses to the driver")
        else {
            panic!("a value command travels as a reconfigure")
        };
        assert!(
            rebuild,
            "an MCP server the reload brought in asks for the rebuild though no command key moved"
        );
        // The server stays: only the display keys move this time.
        std::fs::write(
            &file,
            "[display]\nverbosity = \"quiet\"\ntheme = \"gruvbox\"\n\
             [[mcp.servers]]\nname = \"extra\"\ncommand = \"npx\"\n",
        )
        .expect("a display-only hand edit");
        command_output(&mut app, "/setg theme nord");
        let crate::queue::Submission::Command {
            command: SessionCommand::Reconfigure { rebuild, .. },
        } = rx.try_recv().expect("the second setg crosses")
        else {
            panic!("a value command travels as a reconfigure")
        };
        assert!(
            !rebuild,
            "a reload that moved display keys alone asks for no rebuild"
        );
    }

    #[test]
    fn a_refused_rebuild_takes_the_panel_back_to_the_defaults_the_loop_runs() {
        // A `/setg` whose rebuild the loop refuses: the panel had adopted
        // the written file, and the loop put it back — the rollback carries
        // the restored defaults as the document the loader reads, and the
        // panel re-reads them, so `/config` shows the default the loop
        // runs and its next resolve reads the same document.
        let mut app = TuiApp::new(dch_config::DchConfig::default());
        let written = dch_config::DchConfig::from_toml_str("display.theme = \"nord\"\n")
            .expect("the fixture parses");
        app.set_config_defaults(written);
        assert_eq!(
            app.config_state.defaults.display.theme, "nord",
            "the panel adopted the written file"
        );
        let restored = toml::Value::try_from(dch_config::DchConfig::default())
            .expect("the running defaults serialize");
        app.apply_session_update(crate::queue::SessionUpdate::ConfigRestored {
            overlay: dch_config::SessionOverlay::new(),
            defaults: Some(restored),
            generation: 0,
        });
        assert_eq!(
            app.config_state.defaults.display.theme,
            dch_config::DchConfig::default().display.theme,
            "the panel holds the defaults the loop runs again"
        );
        assert_eq!(
            app.config.display.theme,
            dch_config::DchConfig::default().display.theme,
            "and resolves from them"
        );
    }

    #[test]
    fn a_flag_held_key_says_so_when_the_session_sets_it() {
        // Under `--theme dch`, `/set theme nord` stores the session's
        // choice while the flag keeps rendering — the notice names both
        // facts instead of claiming an application the flag shadows.
        let mut app = TuiApp::new(dch_config::DchConfig::default());
        app.config_state
            .flags
            .set("display.theme", toml::Value::String("dch".to_string()));
        app.run_command(Command::Set {
            key: "theme".to_string(),
            value: "nord".to_string(),
        });
        let said = app.transient_notice.as_ref().map(|(text, _)| text.clone());
        assert!(
            said.as_deref()
                .is_some_and(|text| text.contains("a launch flag states this key")),
            "the notice names the flag: {said:?}"
        );
        assert_eq!(
            app.config.display.theme, "dch",
            "the flag's value is what the session runs"
        );
        assert_eq!(
            app.config_state
                .overlay
                .get("display.theme")
                .and_then(toml::Value::as_str),
            Some("nord"),
            "the session's own value is stored for the run without the flag"
        );
    }

    #[test]
    fn a_theme_under_the_launch_flag_resolves_before_the_overlay_write() {
        // `/theme nord` under `--theme dch`: the overlay write resolves
        // first, and the notice says the flag keeps the palette — not
        // that a swap landed that the next frame unwinds.
        let mut app = TuiApp::new(dch_config::DchConfig::default());
        app.config_state
            .flags
            .set("display.theme", toml::Value::String("dch".to_string()));
        app.run_command(Command::Theme {
            name: Some("nord".to_string()),
        });
        let said = app.transient_notice.as_ref().map(|(text, _)| text.clone());
        assert!(
            said.as_deref()
                .is_some_and(|text| text.contains("a launch flag states the theme")),
            "the theme notice names the flag: {said:?}"
        );
    }
}
