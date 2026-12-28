//! The typed configuration.
//!
//! Every field has a default, so a layer may be partial and an empty config file
//! is valid. `#[serde(deny_unknown_fields)]` is deliberate: a typo'd key should be
//! an error with a line number, not a setting that silently does nothing.
//!
//! The shape follows what artm now *is*. artm calls a model provider, receives a
//! structured turn decision, and runs the resulting command in a bash shell it
//! framed inside a sandbox. So the sections are [`ProviderConfig`],
//! [`SandboxConfig`], [`ShellConfig`] and [`RunConfig`]: the four things a run is
//! made of. Nothing here describes how to launch somebody else's agent CLI or how
//! to guess what it is doing, because artm no longer does either.

use std::collections::BTreeMap;
use std::path::PathBuf;

use artm_core::TaskState;
use serde::{Deserialize, Serialize};

/// The schema version this build understands.
///
/// Bumped to 2 by the post-pivot rework: the harness, classifier, MCP and cache
/// sections were removed and `[run]`, `[provider]`, `[sandbox]` and `[shell]`
/// took their place, so a version-1 file means something this build cannot
/// honour. See `SPEC.md`, ADR-0020.
pub const SCHEMA_VERSION: u32 = 2;

/// A duration written as `"30m"`, `"1500ms"`, `"2h"`.
///
/// Stored in milliseconds. A plain integer is read as milliseconds too, so
/// `turn_deadline_ms = 2500` and `turn_deadline = "2.5s"` both work.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Default)]
pub struct Millis(pub u64);

impl Millis {
    /// The sentinel for `"never"`.
    ///
    /// `i64::MAX` rather than `u64::MAX` because TOML integers are signed, so
    /// `u64::MAX` could not be written back out by `artm config dump`. At roughly
    /// 292 million years it is indistinguishable from never.
    pub const NEVER: Self = Self(i64::MAX as u64);

    #[must_use]
    pub const fn as_millis(self) -> u64 {
        self.0
    }

    #[must_use]
    pub const fn is_never(self) -> bool {
        self.0 >= Self::NEVER.0
    }

    #[must_use]
    pub const fn to_duration(self) -> std::time::Duration {
        std::time::Duration::from_millis(self.0)
    }

    /// Parse `"250ms"`, `"3s"`, `"5m"`, `"2h"`, `"7d"`, or a bare number of ms.
    pub fn parse(s: &str) -> Result<Self, String> {
        let s = s.trim();
        if s == "never" {
            return Ok(Self::NEVER);
        }
        let (num, mult) = if let Some(n) = s.strip_suffix("ms") {
            (n, 1u64)
        } else if let Some(n) = s.strip_suffix('s') {
            (n, 1_000)
        } else if let Some(n) = s.strip_suffix('m') {
            (n, 60_000)
        } else if let Some(n) = s.strip_suffix('h') {
            (n, 3_600_000)
        } else if let Some(n) = s.strip_suffix('d') {
            (n, 86_400_000)
        } else {
            (s, 1)
        };
        let value: f64 = num.trim().parse().map_err(|_| format!("bad duration {s:?}"))?;
        if !value.is_finite() || value < 0.0 {
            return Err(format!("bad duration {s:?}"));
        }
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        Ok(Self((value * mult as f64) as u64))
    }
}

impl Serialize for Millis {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        // Clamped so the value always survives a TOML round trip.
        s.serialize_i64(i64::try_from(self.0).unwrap_or(i64::MAX))
    }
}

impl<'de> Deserialize<'de> for Millis {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Raw {
            Int(u64),
            Text(String),
        }
        match Raw::deserialize(d)? {
            Raw::Int(n) => Ok(Self(n)),
            Raw::Text(t) => Self::parse(&t).map_err(serde::de::Error::custom),
        }
    }
}

/// A byte size written as `"64MiB"`, `"1GiB"`, or a plain integer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Bytes(pub u64);

impl Bytes {
    pub fn parse(s: &str) -> Result<Self, String> {
        let s = s.trim();
        let (num, mult) = [
            ("KiB", 1024u64),
            ("MiB", 1024 * 1024),
            ("GiB", 1024 * 1024 * 1024),
            ("TiB", 1024u64.pow(4)),
            ("kB", 1000),
            ("MB", 1_000_000),
            ("GB", 1_000_000_000),
            ("B", 1),
        ]
        .into_iter()
        .find_map(|(suffix, m)| s.strip_suffix(suffix).map(|n| (n, m)))
        .unwrap_or((s, 1));
        let value: f64 = num.trim().parse().map_err(|_| format!("bad size {s:?}"))?;
        if !value.is_finite() || value < 0.0 {
            return Err(format!("bad size {s:?}"));
        }
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        Ok(Self((value * mult as f64) as u64))
    }

    /// As a `usize`, saturating. The byte caps are compared against in-memory
    /// buffer lengths, and a 32-bit build should clamp rather than wrap.
    #[must_use]
    pub fn as_usize(self) -> usize {
        usize::try_from(self.0).unwrap_or(usize::MAX)
    }
}

impl Serialize for Bytes {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_i64(i64::try_from(self.0).unwrap_or(i64::MAX))
    }
}

impl<'de> Deserialize<'de> for Bytes {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Raw {
            Int(u64),
            Text(String),
        }
        match Raw::deserialize(d)? {
            Raw::Int(n) => Ok(Self(n)),
            Raw::Text(t) => Self::parse(&t).map_err(serde::de::Error::custom),
        }
    }
}

// ---------------------------------------------------------------- top level

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    pub schema_version: u32,
    pub daemon: DaemonConfig,
    pub ui: UiConfig,
    pub defaults: Defaults,
    pub provider: ProviderConfig,
    pub sandbox: SandboxConfig,
    pub shell: ShellConfig,
    pub run: RunConfig,
    pub worktree: WorktreeConfig,
    pub notify: NotifyConfig,
    pub keymap: KeymapConfig,
    pub hook: Vec<HookSpec>,
    pub harness: Vec<HarnessSpec>,
    /// Named choices of option values for a harness: see [`PresetSpec`].
    pub preset: Vec<PresetSpec>,
}

impl Config {
    /// The harness a project's agent pane opens with, resolved.
    ///
    /// `defaults.harness` by name, or [`DEFAULT_HARNESS_NAME`] when nothing
    /// names one. `None` means no agent pane: either the name dangles, or there
    /// are no harnesses configured at all. Both are honest answers and the
    /// loader warns about the first — see `Loader::load`, which explains why a
    /// dangling name must not be fatal.
    #[must_use]
    pub fn default_harness(&self) -> Option<&HarnessSpec> {
        let wanted = self.defaults.harness.as_deref().unwrap_or(DEFAULT_HARNESS_NAME);
        self.harness.iter().find(|h| h.name == wanted)
    }

    /// Every program name a shell pane's foreground is matched against:
    /// `defaults.detect_agents`, then each `[[harness]]`'s program, by
    /// basename, without duplicates.
    #[must_use]
    pub fn agent_programs(&self) -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        let harnesses = self.harness.iter().filter_map(|h| h.command.first()).map(|c| {
            std::path::Path::new(c)
                .file_name()
                .map_or_else(|| c.clone(), |n| n.to_string_lossy().into_owned())
        });
        for name in self.defaults.detect_agents.iter().cloned().chain(harnesses) {
            if !name.is_empty() && !out.contains(&name) {
                out.push(name);
            }
        }
        out
    }

    /// The name `defaults.harness` asked for and did not get, if any.
    ///
    /// Only reports an *explicit* name. An absent key falling back to a harness
    /// nobody configured is not a mistake the user made.
    #[must_use]
    pub fn dangling_default_harness(&self) -> Option<&str> {
        let named = self.defaults.harness.as_deref()?;
        self.harness.iter().all(|h| h.name != named).then_some(named)
    }

    /// The `[[harness]]` entry called `name`.
    #[must_use]
    pub fn harness_named(&self, name: &str) -> Option<&HarnessSpec> {
        self.harness.iter().find(|h| h.name == name)
    }

    /// The `[[preset]]` entry called `name`.
    #[must_use]
    pub fn preset_named(&self, name: &str) -> Option<&PresetSpec> {
        self.preset.iter().find(|p| p.name == name)
    }

    /// Check every `[[preset]]` against the harnesses it names.
    ///
    /// Fatal at load, each message naming the preset: a preset that names a
    /// harness nobody configured, an option its harness does not declare, or
    /// a value outside the option's `choices` could only ever be refused by
    /// the daemon, and finding that out on the spawn is finding it out late.
    /// A preset may not share a name with a harness either, because the two
    /// are picked from one list and named on one command line
    /// (`artm agent spawn <harness-or-preset>`).
    pub fn validate_presets(&self) -> Result<(), String> {
        for preset in &self.preset {
            let name = &preset.name;
            if name.is_empty() {
                return Err("a [[preset]] needs a name; it is what the spawn picker shows and \
                            `artm agent spawn` takes"
                    .to_owned());
            }
            if self.harness_named(name).is_some() {
                return Err(format!(
                    "preset {name:?} has the name of a harness; a preset and a harness are \
                     picked from one list, so rename one of them"
                ));
            }
            let Some(spec) = self.harness_named(&preset.harness) else {
                let known: Vec<&str> = self.harness.iter().map(|h| h.name.as_str()).collect();
                return Err(format!(
                    "preset {name:?} names harness {:?}, which no [[harness]] defines \
                     (configured: {})",
                    preset.harness,
                    if known.is_empty() { "none".to_owned() } else { known.join(", ") }
                ));
            };
            for (option, value) in &preset.options {
                spec.check_option(option, value).map_err(|e| format!("preset {name:?}: {e}"))?;
            }
        }
        Ok(())
    }

    /// What a spawn named `name` starts: a harness's name and the option
    /// values to give it, with `given` laid over a preset's own.
    ///
    /// `name` is a harness or a preset. The values come back **resolved** --
    /// defaults, then the preset's, then `given`, checked against the harness
    /// and sorted by option name -- which is what a client sends, so the
    /// daemon never has to know what a preset is.
    pub fn resolve_spawn(
        &self,
        name: &str,
        given: &[(String, String)],
    ) -> Result<(String, Vec<(String, String)>), String> {
        let (harness, mut wanted): (&str, Vec<(String, String)>) = match self.preset_named(name) {
            Some(p) => (
                p.harness.as_str(),
                p.options.iter().map(|(k, v)| (k.clone(), v.clone())).collect(),
            ),
            None => (name, Vec::new()),
        };
        wanted.extend(given.iter().cloned());
        let Some(spec) = self.harness_named(harness) else {
            return Err(format!("no harness or preset named {name:?}"));
        };
        let resolved = spec.resolve_options(&wanted)?;
        Ok((spec.name.clone(), resolved.into_iter().collect()))
    }
}

impl Default for Config {
    fn default() -> Self {
        Self {
            schema_version: SCHEMA_VERSION,
            daemon: DaemonConfig::default(),
            ui: UiConfig::default(),
            defaults: Defaults::default(),
            provider: ProviderConfig::default(),
            sandbox: SandboxConfig::default(),
            shell: ShellConfig::default(),
            run: RunConfig::default(),
            worktree: WorktreeConfig::default(),
            notify: NotifyConfig::default(),
            keymap: KeymapConfig::default(),
            hook: Vec::new(),
            harness: Vec::new(),
            preset: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct DaemonConfig {
    pub socket: Option<PathBuf>,
    /// Start the daemon automatically from the client.
    pub autostart: bool,
    /// Exit after this long with no sessions. `"never"` by default, because the
    /// whole point is that runs outlive clients.
    pub idle_shutdown: Millis,
    pub log_level: String,
    pub log_file: Option<PathBuf>,
    pub watch_config: bool,
    /// What happens to running shells when the daemon exits.
    pub on_exit: DaemonExitPolicy,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum DaemonExitPolicy {
    /// Leave children running; they are reparented. The default, because losing
    /// an hour of agent work to a daemon restart would be worse than an orphan.
    #[default]
    Keep,
    /// Send SIGHUP to every pane's process group.
    Hup,
}

impl Default for DaemonConfig {
    fn default() -> Self {
        Self {
            socket: None,
            autostart: true,
            idle_shutdown: Millis::NEVER,
            log_level: "info".into(),
            log_file: None,
            watch_config: true,
            on_exit: DaemonExitPolicy::Keep,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MouseMode {
    Off,
    /// artm interprets the mouse: click to focus a pane, drag to select in it,
    /// release to copy. The pane's child never sees a report.
    Artm,
    /// The pane's child gets the mouse, and when nothing has asked for it the
    /// host terminal keeps its own selection.
    Passthrough,
    /// **The default.** artm takes the mouse while the focused pane's child has
    /// not asked for it, and hands it over the moment one does.
    ///
    /// The two fixed modes each give something up. `passthrough` leaves every
    /// drag to the host terminal, whose selection is a rectangle of the
    /// *terminal's* screen — so with two panes side by side it splices the
    /// sidebar into every line, and no renderer artm could write changes that.
    /// `artm` fixes the drag and takes the mouse away from `vim`.
    ///
    /// `auto` is the observation that the conflict is not simultaneous. A
    /// shell at a prompt has asked for nothing, and that is when a user
    /// selects text; a full-screen program has asked, and that is when they do
    /// not. The pane's own mode flags already say which it is — the client has
    /// mirrored them since `follow_modes` was written — so the question can be
    /// answered per frame instead of per configuration.
    ///
    /// What it costs is that the gesture changes meaning with the pane, which
    /// is a real cost and the reason the other two modes stay.
    #[default]
    Auto,
}

/// How a copy reaches the clipboard.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ClipboardMode {
    /// **The default.** Write the `OSC 52`, and *also* hand the text to a local
    /// clipboard command when this machine has one and the session is not
    /// remote.
    ///
    /// Both, because they fail in opposite situations and neither can be
    /// detected from here. An `OSC 52` crosses ssh and another multiplexer and
    /// needs nothing installed, and is switched off by default in several
    /// terminals — for the good reason that the same mechanism can be used to
    /// *read* a clipboard. A helper (`wl-copy`, `xclip`, `pbcopy`) always works
    /// and only ever on the machine it runs on, which is the wrong machine the
    /// moment artm is a client at the far end of an ssh connection.
    #[default]
    Auto,
    /// The sequence and nothing else. No process is ever spawned.
    Osc52,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct UiConfig {
    pub mouse: MouseMode,
    /// Whether a copy may also be handed to a local clipboard command.
    pub clipboard: ClipboardMode,
    /// The clipboard command to use, instead of the one artm would detect.
    ///
    /// The text is written to the command's **standard input**, which is the
    /// one interface every clipboard tool on every platform agrees on: no
    /// placeholder to substitute, no quoting to get wrong, and no way for a
    /// selection containing a quote to become part of a command line.
    ///
    /// Empty means "detect": `wl-copy` under Wayland, `xclip` or `xsel` under
    /// X11, `pbcopy` on macOS, and nothing at all in a remote session. Set it
    /// when the detection is wrong or when you want something else entirely —
    /// a password manager, a tmux buffer, a file.
    pub clipboard_command: Vec<String>,
    /// The most scrollback rows a pane retains. A backstop against a pathological
    /// row *count*, not a memory bound — see `scrollback_bytes_max`.
    pub scrollback_lines: usize,
    /// The most scrollback bytes a pane retains, per pane. **This is the bound
    /// that bounds memory.**
    ///
    /// A row cap cannot: with a grapheme-interning arena behind each cell, eighty
    /// ASCII characters and eighty interned ZWJ sequences differ in cost by more
    /// than an order of magnitude, so `scrollback_lines` says nothing about how
    /// much a pane will hold. Both are enforced and the oldest rows are evicted
    /// when either is exceeded; one row always survives, however large.
    ///
    /// Ten mebibytes per pane by default. Accepts a plain integer or a suffixed
    /// string (`"10MiB"`, `"512kB"`). See `artm-grid`'s `SPEC.md` for what a row
    /// is charged.
    pub scrollback_bytes_max: Bytes,
    pub pane_border: String,
    pub pane_title: String,
    pub status_position: String,
    pub status_left: String,
    pub status_center: String,
    pub status_right: String,
    pub status_interval: Millis,
    pub true_color: bool,
    /// Which glyph vocabulary the client draws with.
    ///
    /// `"detect"` reads `$TERM` and the locale, which is all the evidence there
    /// is -- nothing replies to a query about a font. Overridable in both
    /// directions because detection can only ever be a guess: a user on a
    /// terminal artm reads as a Linux VT may have a font that draws everything,
    /// and a user whose `$TERM` says `xterm-256color` may be looking at a
    /// console that draws none of it.
    pub glyphs: GlyphSet,
    /// Milliseconds between frames. Floored at 8 ms by the daemon.
    pub frame_interval: Millis,
    /// Whether the view goes back to your shell once you have sent an agent a
    /// message.
    ///
    /// ADR-0026's loop: you start an agent, tell it what to do, and it gets on
    /// with it in its own row while you get your shell back. "Sent" is the
    /// agent saying it started working, for one that reports its state (artm's
    /// own, or `claude` with the hooks in `docs/integrations`), and an Enter
    /// typed into it for one that reports nothing. `agent.swap` goes back.
    pub agent_steps_aside: bool,
}

impl Default for UiConfig {
    fn default() -> Self {
        Self {
            mouse: MouseMode::Auto,
            clipboard: ClipboardMode::Auto,
            clipboard_command: Vec::new(),
            scrollback_lines: 50_000,
            scrollback_bytes_max: Bytes(10 * 1024 * 1024),
            pane_border: "single".into(),
            pane_title: "{index}:{title}{state}".into(),
            status_position: "bottom".into(),
            status_left: "{mode} {workspace}/{session}".into(),
            status_center: "{tabs}".into(),
            status_right: "{runs} {worktree}{dirty} {time:%H:%M}".into(),
            status_interval: Millis(1000),
            true_color: true,
            glyphs: GlyphSet::Detect,
            frame_interval: Millis(16),
            agent_steps_aside: true,
        }
    }
}

impl UiConfig {
    /// Check the scrollback limits can be honoured as written.
    ///
    /// Zero is refused for both, and refused rather than clamped, because the
    /// grid cannot honour it: eviction keeps one row whatever the budget says,
    /// since a pane that retains nothing and reports a gap for everything is
    /// worse than one row over budget. A configuration asking for zero would
    /// therefore be silently disobeyed, and naming the key is better than that.
    /// Someone who wants no history has `ui.scrollback_lines = 1`.
    pub fn validate(&self) -> Result<(), String> {
        if self.clipboard_command.iter().any(|word| word.trim().is_empty()) {
            return Err(
                "ui.clipboard_command has an empty word in it: the first word is the program \
                 and the rest are its arguments, and an empty one would be an argument the \
                 program cannot read"
                    .into(),
            );
        }
        if self.scrollback_lines == 0 {
            return Err(
                "ui.scrollback_lines = 0 cannot be honoured: a pane always retains its last \
                 scrolled-out row. Use 1."
                    .into(),
            );
        }
        if self.scrollback_bytes_max.0 == 0 {
            return Err(
                "ui.scrollback_bytes_max = 0 cannot be honoured: a pane always retains its last \
                 scrolled-out row, whatever it cost. Set ui.scrollback_lines = 1 instead."
                    .into(),
            );
        }
        Ok(())
    }

    /// Settings artm will honour but the user may not have meant.
    #[must_use]
    pub fn warnings(&self) -> Vec<String> {
        let mut out = Vec::new();
        // A command written down and then switched off is the one that costs a
        // debugging session: the key is right, the value is right, and nothing
        // runs it.
        if self.clipboard == ClipboardMode::Osc52 && !self.clipboard_command.is_empty() {
            out.push(format!(
                "ui.clipboard_command = {:?} is set and ui.clipboard = \"osc52\" means no \
                 command is ever run: set ui.clipboard = \"auto\" to use it",
                self.clipboard_command
            ));
        }
        // One row of a wide pane is a couple of kilobytes once its interned
        // clusters are counted, so this is "a handful of lines", not "a page".
        if self.scrollback_bytes_max.0 < 64 * 1024 && self.scrollback_lines > 1 {
            out.push(format!(
                "ui.scrollback_bytes_max is {} bytes, so ui.scrollback_lines = {} will never be \
                 reached: a pane will retain a handful of lines",
                self.scrollback_bytes_max.0, self.scrollback_lines
            ));
        }
        out
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Defaults {
    /// The shell for a plain (non-run) pane. The *run's* shell is bash by
    /// construction — see `artm-shell` — and is not configurable here.
    ///
    /// In [`crate::trust::EXEC_KEYS`], because it is a program name: a project
    /// layer that could set it could choose what runs when you open a pane in
    /// that project, which is running code by being cloned.
    pub shell: Option<String>,
    /// The `[[harness]]` a project's agent pane opens with, by name.
    ///
    /// `None` falls back to [`DEFAULT_HARNESS_NAME`] if a harness by that name
    /// exists, and to no agent pane if none does. That is what makes this key
    /// additive: a configuration written before it existed keeps working and
    /// gets artm's own harness, which is the answer anybody would have wanted.
    ///
    /// It sits beside `shell` on purpose. `shell` is what a plain pane opens
    /// with and this is what an agent pane opens with, which is the same
    /// question asked of the two kinds of pane
    /// [ADR-0026](../artm/SPEC.md#adr-0026--two-keys-and-a-verb) gives a
    /// project.
    ///
    /// Also in [`crate::trust::EXEC_KEYS`], and for a sharper reason than
    /// `shell`: a project layer cannot *add* a harness, because `[[harness]]`
    /// is gated, but an ungated name here would let it **select** among the
    /// harnesses you already approved — and with an agent spawned eagerly on
    /// project open, cloning a repository would be enough to make the one you
    /// keep for dangerous work start by itself.
    pub harness: Option<String>,
    /// Programs that are agents when a plain shell runs them in the foreground.
    ///
    /// The daemon watches each shell pane's foreground process group, and when
    /// it is one of these the agent moves out into a pane of its own — a
    /// sidebar row — and a fresh shell takes its place, so that running
    /// `claude` never costs you the shell you ran it from. When the agent
    /// exits, its row goes. Matched against the basename of the first three
    /// words of the process's argv, with `.js`/`.mjs`/`.cjs` dropped, which is
    /// what finds an npm-installed CLI whose argv starts with `node`.
    ///
    /// Every `[[harness]]`'s program is added to this list; see
    /// [`Config::agent_programs`]. An empty list turns detection off, unless a
    /// harness is configured.
    ///
    /// Not in [`crate::trust::EXEC_KEYS`]: a name here runs nothing. It decides
    /// which pane a program you started yourself is drawn in.
    pub detect_agents: Vec<String>,
    pub layout: Option<String>,
    pub session_name_template: String,
}

/// The programs [`Defaults::detect_agents`] names when nothing configures it.
pub const DEFAULT_DETECT_AGENTS: &[&str] =
    &["artm-agent", "claude", "codex", "lumo", "gemini", "aider", "opencode"];

/// The harness a project's agent pane opens with when nothing names one.
///
/// artm's own, so that the common configuration is the empty one.
pub const DEFAULT_HARNESS_NAME: &str = "artm-agent";

impl Default for Defaults {
    fn default() -> Self {
        Self {
            shell: None,
            harness: None,
            detect_agents: DEFAULT_DETECT_AGENTS.iter().map(|s| (*s).to_owned()).collect(),
            layout: None,
            session_name_template: "${branch}".into(),
        }
    }
}

// ---------------------------------------------------------------- provider

/// Which model API artm talks to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ProviderKind {
    #[default]
    Anthropic,
    /// Anything speaking the OpenAI chat-completions shape, including local
    /// servers. `base_url` is required for this kind.
    ///
    /// Spelled `openai-compatible`, as every document and message spells it
    /// and as [`Self::name`] writes it into `provider.toml`. `kebab-case` alone
    /// made it `open-ai-compatible`, so artm refused the file it had just
    /// written; the old spelling is still read.
    #[serde(rename = "openai-compatible", alias = "open-ai-compatible")]
    OpenAiCompatible,
    /// A scripted provider for tests and dry runs. Never makes a request.
    Mock,
}

impl ProviderKind {
    /// Whether this build has a backend behind this kind.
    ///
    /// `Anthropic` and `OpenAiCompatible` both do now. The second one is the
    /// reason this function was written: a kind the schema accepted and the
    /// launcher ignored was the worst of the three possible behaviours, so the
    /// check lives here and fires at load, and the comment here said that the
    /// day a second backend existed this is where it would be admitted. It
    /// exists — `artm_provider::openai` — so it is.
    ///
    /// `Mock` is still refused, and for a sharper reason than being unbuilt:
    /// a configuration reading as a dry run while making live calls is the one
    /// failure mode here that costs money.
    #[must_use]
    pub const fn is_implemented(self) -> bool {
        matches!(self, Self::Anthropic | Self::OpenAiCompatible)
    }

    /// Why a kind this build cannot serve was refused, and what to do instead.
    #[must_use]
    pub const fn why_unimplemented(self) -> &'static str {
        match self {
            Self::Anthropic => "",
            Self::OpenAiCompatible => "",
            Self::Mock => {
                "provider.kind = \"mock\" is not reachable from a configuration: the \
                 scripted provider exists for this workspace's own tests, and a daemon \
                 reading this file would have made real calls anyway. Use \
                 `artmd --no-runs` for a daemon that starts no runs."
            }
        }
    }

    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Anthropic => "anthropic",
            Self::OpenAiCompatible => "openai-compatible",
            Self::Mock => "mock",
        }
    }
}

/// Where a provider credential is *read from*.
///
/// There is deliberately no variant holding the secret itself. A config file is
/// a thing people commit, paste into issues and share between machines, and a
/// repository-supplied layer is outright untrusted — so "the key is in this
/// file" must not be expressible at all, rather than discouraged in a comment.
/// Every variant is a *reference* that artm resolves at run time, in the
/// daemon's own environment, after the trust gate has had its say.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum CredentialSource {
    /// Read from an environment variable of the daemon's process.
    Env { var: String },
    /// Read the first line of a file, which the user owns and `chmod 600`s.
    /// artm never writes it.
    File { path: PathBuf },
    /// Run a command and read its first line of stdout — `pass`, `gopass`, a
    /// keychain helper. An exec key: a project layer can never set it.
    Command { run: Vec<String> },
}

impl Default for CredentialSource {
    fn default() -> Self {
        Self::Env { var: "ANTHROPIC_API_KEY".into() }
    }
}

impl CredentialSource {
    /// A phrase for a warning or a `config dump`, naming the source and never
    /// the secret.
    #[must_use]
    pub fn describe(&self) -> String {
        match self {
            Self::Env { var } => format!("environment variable ${var}"),
            Self::File { path } => format!("file {}", path.display()),
            Self::Command { run } => {
                format!("command {:?}", run.first().map_or("", String::as_str))
            }
        }
    }

    fn validate(&self) -> Result<(), String> {
        match self {
            Self::Env { var } if var.trim().is_empty() => {
                Err("provider.credential: env source needs a variable name".into())
            }
            Self::File { path } if path.as_os_str().is_empty() => {
                Err("provider.credential: file source needs a path".into())
            }
            Self::Command { run } if run.is_empty() => {
                Err("provider.credential: command source needs an argv".into())
            }
            _ => Ok(()),
        }
    }
}

/// Where the system prompt comes from.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum PromptSource {
    /// artm's own prompt, which teaches the bash-only tool surface and the turn
    /// decision shape. The default, because those are artm's contract rather
    /// than the user's preference.
    #[default]
    Builtin,
    /// A file, read at run start. Relative paths resolve against the config
    /// directory that set the key.
    File { path: PathBuf },
    /// Literal text. Convenient for a one-line nudge.
    Inline { text: String },
    /// The built-in prompt with text appended. What people actually want when
    /// they say "same but also know about our monorepo".
    Append { text: String },
}

/// Retry and timeout policy for provider calls.
///
/// A provider call is the one thing in a turn that fails for reasons having
/// nothing to do with the user's code, so it retries; everything else in a turn
/// fails loudly and once.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct RetryConfig {
    /// Total attempts, including the first. 1 disables retrying.
    pub max_attempts: u32,
    pub initial_backoff: Millis,
    pub max_backoff: Millis,
    /// Deadline for one request, including streaming. A turn deadline bounds the
    /// command; this bounds the thinking.
    pub request_timeout: Millis,
    /// Honour a `retry-after` header beyond `max_backoff`. On by default: a
    /// provider telling you how long to wait is better information than a
    /// locally chosen number.
    pub respect_retry_after: bool,
}

impl Default for RetryConfig {
    fn default() -> Self {
        Self {
            max_attempts: 4,
            initial_backoff: Millis(500),
            max_backoff: Millis(30_000),
            request_timeout: Millis(120_000),
            respect_retry_after: true,
        }
    }
}

/// Model ids this build knows about.
///
/// Used only to *warn*: a provider will outlive this list, and refusing a model
/// artm has not heard of would make every new release a blocker. A typo is the
/// common case and deserves a message.
pub const KNOWN_MODELS: &[&str] =
    &["claude-opus-5-5", "claude-sonnet-5-5", "claude-haiku-5-5", "claude-fable-5-2"];

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ProviderConfig {
    pub kind: ProviderKind,
    /// A named vendor from `artm-provider`'s catalogue, which supplies the
    /// endpoint, the wire and the credential variable in one word.
    ///
    /// The key exists because the alternative is three. "Use Groq" otherwise
    /// means setting `kind`, `base_url` and `credential` consistently, and the
    /// failure mode of getting one of them wrong is a 404 or a 401 that names
    /// none of the three. With this key `vendor = "groq"` is the whole
    /// configuration, and every field it implies can still be overridden
    /// individually — an explicit `base_url` beats the vendor's, which is what
    /// makes a self-hosted gateway or an Azure deployment expressible.
    ///
    /// `None` means the vendor is whatever `kind` already says, which keeps
    /// every configuration written before this key existed meaning exactly
    /// what it meant.
    pub vendor: Option<String>,
    pub model: String,
    /// Cap on one response. The turn decision is small; a large value here only
    /// buys longer rationales.
    pub max_tokens: u32,
    /// How hard the model is told to think. The only quality-for-spend knob this
    /// model generation has; see [`EffortLevel`].
    pub effort: EffortLevel,
    /// Override the API endpoint. Required for [`ProviderKind::OpenAiCompatible`].
    pub base_url: Option<String>,
    pub credential: CredentialSource,
    pub system_prompt: PromptSource,
    pub retry: RetryConfig,
    /// Endpoints of the user's own, added to the catalogue `vendor` names.
    ///
    /// The catalogue in `artm-provider` is a convenience and not a boundary:
    /// each entry is a word that stands for an endpoint, a wire and the name of
    /// a variable, and the set of endpoints worth naming is not artm's to
    /// decide. An entry here is the same kind of thing as one of artm's own —
    /// listed by the same code, chosen with the same `/vendor`, resolved by the
    /// same rules — and an entry whose `id` matches a built-in replaces it,
    /// which is how a gateway standing in front of a known vendor is expressed
    /// without inventing a second name for it.
    ///
    /// Empty by default, which is what every configuration written before this
    /// key existed means.
    pub vendors: Vec<VendorEntry>,
}

/// One endpoint the user has named.
///
/// Three fields carry the configuration — `id`, `base_url` and the name of the
/// variable the key is read from — and the rest exist to make the interface's
/// list as informative for a user's entry as for artm's own.
///
/// **There is no `models` key, and that is deliberate.** A list of model ids
/// written in a configuration file is stale the same way a list compiled into
/// the binary is stale, and `artm-provider`'s `models` module asks the endpoint
/// instead. `example_model` is one id for the interface to show *as an
/// example*, which is a different claim.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct VendorEntry {
    /// The word `provider.vendor` and `/vendor` take. Lower case, one word.
    pub id: String,
    /// What a human reads. The id when left out.
    pub label: Option<String>,
    /// The API root, without a trailing slash. The wire appends its own path.
    pub base_url: String,
    /// Which request shape this endpoint speaks: `"openai"` (the default, and
    /// what almost every gateway speaks) or `"anthropic"`.
    pub wire: String,
    /// What ends a stream on the openai wire: `"done"` (the default; only
    /// `data: [DONE]`) or `"finish"` (a clean close after a chunk with a
    /// `finish_reason` also does). For a server that never sends `[DONE]`.
    /// The anthropic wire ignores it.
    pub stream_end: Option<String>,
    /// The environment variable this endpoint's key is read from.
    ///
    /// **This is "name the API key".** Naming one is also what says the
    /// endpoint needs a key at all, so a local server simply leaves it out. A
    /// second spelling may be given as `api_key_env_fallback` for an ecosystem
    /// that cannot agree with itself, the way Google's libraries read two.
    pub api_key_env: Option<String>,
    /// A second variable to try, after `api_key_env`.
    pub api_key_env_fallback: Option<String>,
    /// Whether this endpoint wants a key when no variable is named.
    ///
    /// Left out, it follows `api_key_env`: naming a variable means a key is
    /// needed and naming none means it is not. Setting it to `true` with no
    /// variable is the way to say "a key, typed at `/key save`, and no variable
    /// holds it" — the saved credential lives under this entry's own id.
    pub needs_key: Option<bool>,
    /// One model id that exists at this endpoint, shown as an example and never
    /// used on its own. See the type's note about there being no `models` key.
    pub example_model: Option<String>,
    /// One line for the interface, saying what is distinctive about it.
    pub note: Option<String>,
}

impl Default for VendorEntry {
    fn default() -> Self {
        Self {
            id: String::new(),
            label: None,
            base_url: String::new(),
            // The shape every gateway speaks. A user adding an endpoint is
            // overwhelmingly adding an OpenAI-compatible one, and an entry that
            // defaulted to the Anthropic wire would fail with a 404 on a path
            // the user never wrote.
            wire: "openai".to_owned(),
            stream_end: None,
            api_key_env: None,
            api_key_env_fallback: None,
            needs_key: None,
            example_model: None,
            note: None,
        }
    }
}

impl VendorEntry {
    /// Whether this entry's endpoint wants a key.
    ///
    /// The rule the field's doc states, in one place so the loader and the
    /// catalogue cannot disagree about it.
    #[must_use]
    pub fn wants_key(&self) -> bool {
        self.needs_key.unwrap_or_else(|| self.env_vars().next().is_some())
    }

    /// The variables to try, most canonical first.
    pub fn env_vars(&self) -> impl Iterator<Item = &str> {
        [self.api_key_env.as_deref(), self.api_key_env_fallback.as_deref()]
            .into_iter()
            .flatten()
            .map(str::trim)
            .filter(|v| !v.is_empty())
    }

    /// What this entry says it is, for a warning or a `config dump`. Never a
    /// secret: the variable's **name** and nothing read out of it.
    #[must_use]
    pub fn describe(&self) -> String {
        format!(
            "{} at {} ({}{})",
            self.id,
            self.base_url,
            self.wire,
            match self.api_key_env.as_deref() {
                Some(var) => format!(", ${var}"),
                None if self.wants_key() => ", a saved key".to_owned(),
                None => ", no key".to_owned(),
            }
        )
    }

    /// Problems that make this entry unusable.
    ///
    /// Only the ones this crate can see: the spelling of the wire, and that the
    /// two fields nothing can be guessed from are there. Whether the endpoint
    /// is one artm's backend can reach is `artm_provider::Vendor::validate`'s
    /// question, asked when the catalogue is built — `artm-config` does not
    /// depend on `artm-provider`, and duplicating those rules here is how the
    /// two come to disagree about which URL is acceptable.
    fn validate(&self) -> Result<(), String> {
        if self.id.trim().is_empty() {
            return Err(
                "a [[provider.vendors]] entry needs an id: it is the word provider.vendor takes"
                    .to_owned(),
            );
        }
        if self.base_url.trim().is_empty() {
            return Err(format!(
                "provider.vendors {:?} has no base_url, so nothing can be sent to it",
                self.id
            ));
        }
        if !matches!(
            self.wire.trim().to_ascii_lowercase().as_str(),
            "anthropic" | "openai" | "openai-compatible" | "openai_compatible"
        ) {
            return Err(format!(
                "provider.vendors {:?}: wire = {:?} is not a shape artm speaks. It speaks \
                 anthropic and openai (also spelled openai-compatible).",
                self.id, self.wire
            ));
        }
        if let Some(end) = &self.stream_end
            && !matches!(
                end.trim().to_ascii_lowercase().as_str(),
                "done" | "[done]" | "finish" | "finish_reason" | "finish-reason"
            )
        {
            return Err(format!(
                "provider.vendors {:?}: stream_end = {end:?} is not one artm knows. It takes \
                 done (wait for [DONE]) and finish (a clean close after a finish_reason).",
                self.id
            ));
        }
        if self.needs_key == Some(true) && self.api_key_env.is_none() {
            // Not an error. `/key save <id>` writes a credential under this
            // entry's id and the resolver reaches for it, so this is an
            // ordinary way to configure an endpoint whose key is not in a
            // variable. It only means the entry cannot be listed as "ready in
            // this shell" until that key exists.
            return Ok(());
        }
        Ok(())
    }
}

impl Default for ProviderConfig {
    fn default() -> Self {
        Self {
            kind: ProviderKind::Anthropic,
            vendor: None,
            // Opus, and deliberately. The earlier default here was Sonnet, on the
            // argument that a turn loop makes a provider call per command and the
            // default should not be the expensive one. That argument has been
            // overtaken on both halves: Claude Opus 5.5 is cheaper per token than
            // the Opus it replaced, and what is being defaulted is a coding
            // harness's judgement about what command to run next. Capability
            // there is not a luxury -- it is what stops a run walking into a
            // wall and spending a hundred turns there. Sonnet stays one line
            // away for anyone who wants it.
            model: "claude-opus-5-5".into(),
            max_tokens: 8192,
            effort: EffortLevel::default(),
            base_url: None,
            credential: CredentialSource::default(),
            system_prompt: PromptSource::Builtin,
            retry: RetryConfig::default(),
            vendors: Vec::new(),
        }
    }
}

/// Keys this build has retired, paired with what to say instead of serde's
/// "unknown field".
///
/// `deny_unknown_fields` already refuses these, which is correct and not
/// sufficient: it says the key is wrong and nothing about why or what replaced
/// it. Someone copying a line out of a tutorial written six months ago is the
/// person most likely to hit one, and is exactly the person who needs the
/// replacement named. The pivot retired a great many keys and they currently all
/// speak with serde's voice; this table is where they stop doing that.
pub const RETIRED_KEYS: &[(&str, &str)] = &[
    (
        "provider.temperature",
        "was removed: on this API version `temperature` returns a 400 on every \
         model, and the Claude 5 generation has no sampling knobs at all. Use \
         `provider.effort` instead (low, medium, high, xhigh, max).",
    ),
    (
        "provider.top_p",
        "was removed: on this API version `top_p` returns a 400 on every model, \
         and the Claude 5 generation has no sampling knobs at all. Use \
         `provider.effort` instead (low, medium, high, xhigh, max).",
    ),
    (
        "provider.top_k",
        "was removed: on this API version `top_k` returns a 400 on every model, \
         and the Claude 5 generation has no sampling knobs at all. Use \
         `provider.effort` instead (low, medium, high, xhigh, max).",
    ),
];

/// Keys this build accepts, documents, and does not yet honour, each paired
/// with why it is inert.
///
/// The counterpart to [`RETIRED_KEYS`] and the sibling of
/// [`crate::UNREACHED_HOOK_POINTS`], and the quietest of the three failures.
/// `deny_unknown_fields` catches a key that is spelled wrong. Nothing catches a
/// key that is spelled *right* and does nothing: it survives the schema, it
/// round-trips through `artm config dump`, `--origin` names the user's own file
/// for it, and the behaviour never changes. A user cannot tell that case from a
/// setting that is working, and the natural conclusion is that artm is broken
/// rather than that the key is unimplemented.
///
/// A warning rather than a refusal, for the reason the trust gate's is: a
/// configuration written for a later artm must still load. The promise here is
/// only that artm will not pretend.
///
/// **Each entry is a debt, and the test that guards this list is the one that
/// pays it down**: the day a key is honoured, its row comes out, and
/// `every_inert_key_exists_in_the_schema` makes sure no row outlives the key it
/// names.
pub const INERT_KEYS: &[(&str, &str)] = &[
    // The status row is assembled in `Attachment::status_line`, which composes
    // its segments in code and consults none of these.
    ("ui.status_left", STATUS_HARDCODED),
    ("ui.status_center", STATUS_HARDCODED),
    ("ui.status_right", STATUS_HARDCODED),
    ("ui.status_position", STATUS_HARDCODED),
    ("ui.status_interval", STATUS_HARDCODED),
    // `paint.rs` draws one frame style and one title layout.
    ("ui.pane_border", FRAME_HARDCODED),
    ("ui.pane_title", FRAME_HARDCODED),
    // `TermCaps::from_env` decides colour depth from `$COLORTERM`, and a
    // terminal's own answer is better evidence than a config file's.
    ("ui.true_color", "colour depth is detected from $COLORTERM instead"),
    // `[notify]` came off this list entirely. The client rings the bell and
    // sends the notification sequence (`artm_term::notify`, `artm::attach`) and
    // the daemon runs `command`, honouring `min_interval` and `coalesce`
    // (`artmd::notify`). Kept as a comment rather than deleted silently,
    // because the point of this list is that each row is a debt and this is
    // what paying one looks like.
];

/// Shared reasons, so [`INERT_KEYS`] groups into one warning per cause rather
/// than fifteen lines that each say the same thing.
const STATUS_HARDCODED: &str = "the status row's segments are composed in code";
const FRAME_HARDCODED: &str = "the pane frame and title are drawn in code";

/// How hard the model is told to think, and the only quality-for-spend knob this
/// model generation has.
///
/// Sampling is gone. On this API version `temperature`, `top_p` and `top_k`
/// return a 400 on every model, and the Claude 5 generation removed them
/// outright, so a config that offers them is offering to break every request.
/// Effort replaces them, and it is a coarser, better-behaved control: it moves
/// thinking depth and total spend together rather than perturbing a
/// distribution.
///
/// Mirrors `artm_provider::Effort` rather than importing it, for the reason
/// [`BudgetConfig`] gives: this crate depends on no artm crate but artm-core, so
/// a field can be renamed on one side without a wire break on the other.
/// `artm-run` converts. No `FromStr` -- serde already refuses an unknown variant
/// with a message naming all five, which is what this crate wants everywhere.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EffortLevel {
    /// For a subagent or a task too simple to repay thinking.
    Low,
    /// The API's own default on some models in this generation.
    Medium,
    /// artm's default, and deliberately one level above what Claude Opus 5.5
    /// defaults to on its own.
    ///
    /// artm's provider call is a *turn decision*: read one command's output and
    /// choose the next command. A wrong decision there does not cost one bad
    /// paragraph, it costs a wasted command, that command's whole output budget,
    /// and the turn that notices the mistake. That is dearer than one extra
    /// level of thinking. `high` is also what Claude Sonnet 5.5 defaults to, so
    /// switching models does not silently change how hard artm thinks.
    #[default]
    High,
    /// Above `high`. Published guidance calls this the best setting for most
    /// coding work and it is Claude Code's default -- but Claude Code spends it
    /// once per *task*, where artm would spend it once per *command*, hundreds
    /// of times in a single run. Available, not default.
    #[serde(rename = "xhigh")]
    XHigh,
    /// Correctness matters more than cost.
    Max,
}

impl ProviderConfig {
    /// Problems that make the configuration unusable.
    pub fn validate(&self) -> Result<(), String> {
        if self.model.trim().is_empty() {
            return Err("provider.model is empty".into());
        }
        if self.max_tokens == 0 {
            return Err("provider.max_tokens = 0 would make every turn empty".into());
        }
        if !self.kind.is_implemented() {
            return Err(self.kind.why_unimplemented().to_owned());
        }
        // An OpenAI-compatible provider has to be pointed somewhere. There is
        // no default endpoint and inventing one would send a conversation to a
        // host nobody chose, so the requirement is checked at load rather than
        // discovered as a connection refused mid-run. `vendor` satisfies it,
        // because the catalogue carries the endpoint.
        if self.kind == ProviderKind::OpenAiCompatible
            && self.base_url.as_ref().is_none_or(|u| u.trim().is_empty())
            && self.vendor.is_none()
        {
            return Err("provider.kind = \"openai-compatible\" needs provider.base_url or \
                 provider.vendor: there is no default endpoint, and guessing one would send \
                 this conversation somewhere nobody chose."
                .to_owned());
        }
        if self.retry.max_attempts == 0 {
            return Err("provider.retry.max_attempts = 0 would never call the provider".into());
        }
        // Every entry is checked, and a duplicate id is refused here rather
        // than resolved: two entries with one id is a configuration with two
        // answers to one word, and whichever came second would silently win.
        let mut seen: Vec<&str> = Vec::new();
        for entry in &self.vendors {
            entry.validate()?;
            let id = entry.id.trim();
            if seen.contains(&id) {
                return Err(format!(
                    "provider.vendors declares {id:?} twice: one id is one endpoint"
                ));
            }
            seen.push(id);
        }
        self.credential.validate()
    }

    /// Problems worth saying out loud that do not stop a load.
    #[must_use]
    pub fn warnings(&self) -> Vec<String> {
        let mut out = Vec::new();
        if self.kind == ProviderKind::Anthropic && !KNOWN_MODELS.contains(&self.model.as_str()) {
            out.push(format!(
                "provider.model {:?} is not one this build knows about; it understands {}",
                self.model,
                KNOWN_MODELS.join(", ")
            ));
        }
        // A vendor named and not declared is the mistake worth catching early:
        // the resolver refuses it with the alternatives, but it refuses at the
        // moment a turn is being built, and this is read when the file is.
        if let Some(named) = self.vendor.as_deref()
            && self.vendors.iter().any(|v| v.id.eq_ignore_ascii_case(named))
            && self.base_url.is_some()
        {
            out.push(format!(
                "provider.vendor = {named:?} names one of your own [[provider.vendors]] \
                 entries and provider.base_url is also set, so the entry's endpoint is not \
                 the one turns go to"
            ));
        }
        out
    }
}

// ---------------------------------------------------------------- sandbox

/// Which isolation mechanism wraps the run's shell.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SandboxProfile {
    /// No isolation: the shell runs as the user, with the user's whole machine.
    /// Legitimate for a trusted repository on a throwaway box, and never the
    /// default.
    None,
    /// `bwrap`, with the run's worktree writable and the rest of the filesystem
    /// read-only or absent.
    #[default]
    Bubblewrap,
}

/// Paths a bind may never expose, whatever layer asked.
///
/// This is not the trust gate — the gate stops an *untrusted* layer from
/// touching `[sandbox]` at all. This is the floor underneath it: the sandbox
/// exists to keep a model that was told to `rm -rf` away from the user's keys,
/// and a config that undoes that is a mistake even when the user wrote it
/// themselves. A refusal names the rule, like every other destructive-operation
/// refusal in artm.
pub const SECRET_COMPONENTS: &[&str] = &[
    ".ssh",
    ".gnupg",
    ".aws",
    ".kube",
    ".docker",
    ".netrc",
    ".npmrc",
    ".git-credentials",
    ".pypirc",
];

/// Config directories holding artm's own credentials and trust store. Binding
/// one writable would let a run approve its own project config.
pub const SECRET_SUFFIXES: &[&str] =
    &[".config/gh", ".config/artm", ".local/state/artm", ".config/op", ".password-store"];

/// Why a bind path is refused, or `None` if it is fine.
///
/// A pure function of the written string: it never consults `$HOME`, so the
/// answer is the same in a test as on a user's machine. `~`, `$HOME` and a
/// bare `/home/<user>` are all spellings of the same mistake.
#[must_use]
pub fn forbidden_bind(path: &str) -> Option<&'static str> {
    let p = path.trim();
    // `/` trims to the empty string, which is still the root of the filesystem.
    let bare = if p == "/" { "/" } else { p.trim_end_matches('/') };
    if matches!(bare, "" | "~" | "$HOME" | "${HOME}" | "/" | "/home" | "/root") {
        return Some("sandbox.bind.home_or_root");
    }
    // `/home/u`, `~/`, `$HOME/` with nothing further: the whole home directory.
    let rest = bare
        .strip_prefix("$HOME")
        .or_else(|| bare.strip_prefix("${HOME}"))
        .or_else(|| bare.strip_prefix('~'));
    if rest.is_some_and(str::is_empty) {
        return Some("sandbox.bind.home_or_root");
    }
    let components: Vec<&str> = bare.split('/').filter(|c| !c.is_empty()).collect();
    if components.len() == 2 && components[0] == "home" {
        return Some("sandbox.bind.home_or_root");
    }
    if components.iter().any(|c| SECRET_COMPONENTS.contains(c)) {
        return Some("sandbox.bind.credential_path");
    }
    let normalised = components.join("/");
    if SECRET_SUFFIXES.iter().any(|s| normalised.ends_with(s)) {
        return Some("sandbox.bind.credential_path");
    }
    None
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct SandboxConfig {
    pub profile: SandboxProfile,
    /// Extra read-only binds, on top of whatever the profile establishes.
    pub bind_ro: Vec<String>,
    /// Extra writable binds. The run's own worktree is always writable and does
    /// not need listing.
    pub bind_rw: Vec<String>,
    /// Paths replaced by an empty directory or file inside the sandbox, so a
    /// tool that looks for them finds nothing rather than failing oddly.
    pub mask: Vec<String>,
    /// Whether the run can reach the network. Off by default: a model with a
    /// shell and a network is a different risk from a model with a shell.
    pub network: bool,
    /// The only environment variables that cross into the sandbox. An
    /// allow-list, not a deny-list, because the interesting secrets are always
    /// in the variable nobody thought of.
    pub env_allow: Vec<String>,
    /// Variables set explicitly inside the sandbox, applied after `env_allow`.
    pub env_set: BTreeMap<String, String>,
    /// Put the shell in its own session, so a signal to artm's terminal cannot
    /// reach it. On by default.
    pub new_session: bool,
}

impl Default for SandboxConfig {
    fn default() -> Self {
        Self {
            profile: SandboxProfile::Bubblewrap,
            bind_ro: Vec::new(),
            bind_rw: Vec::new(),
            mask: Vec::new(),
            network: false,
            env_allow: ["PATH", "HOME", "USER", "LANG", "LC_ALL", "TERM", "TZ", "SHELL"]
                .iter()
                .map(|s| (*s).to_owned())
                .collect(),
            env_set: BTreeMap::new(),
            new_session: true,
        }
    }
}

impl SandboxConfig {
    /// Refuse a sandbox that would hand the run the user's credentials.
    ///
    /// Fatal rather than a warning, and reporting **every** offending bind at
    /// once: a half-applied sandbox is worse than none, because the user would
    /// believe in it.
    pub fn validate(&self) -> Result<(), String> {
        let mut problems = Vec::new();
        for (key, list) in [("bind_ro", &self.bind_ro), ("bind_rw", &self.bind_rw)] {
            for path in list {
                if let Some(rule) = forbidden_bind(path) {
                    problems.push(format!("sandbox.{key} {path:?} is refused by {rule}"));
                }
            }
        }
        for var in &self.env_allow {
            if var.trim().is_empty() {
                problems.push("sandbox.env_allow contains an empty name".into());
            }
        }
        if problems.is_empty() { Ok(()) } else { Err(problems.join("; ")) }
    }

    /// Things the user should know about their own choices.
    #[must_use]
    pub fn warnings(&self) -> Vec<String> {
        let mut out = Vec::new();
        if self.profile == SandboxProfile::None {
            out.push(
                "sandbox.profile is \"none\": the run's shell has your whole machine, and a \
                 command the model chose is a command you ran"
                    .into(),
            );
        }
        if self.network && self.profile != SandboxProfile::None {
            out.push(
                "sandbox.network is on: the run can reach the network from inside the sandbox"
                    .into(),
            );
        }
        out
    }
}

// ---------------------------------------------------------------- shell / turn

/// How much of a command's output the model is allowed to see.
///
/// Mirrors `artm_shell::Budget` rather than importing it, so the schema does not
/// depend on the harness and a field can be renamed on one side without a wire
/// break on the other. `artm-run` converts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct BudgetConfig {
    pub head_bytes: Bytes,
    pub tail_bytes: Bytes,
    /// Lines kept in total. Split head:tail in the same 1:3 proportion as the
    /// bytes, so a line cap below 4 cannot be divided.
    pub max_lines: usize,
    /// Ceiling on the on-disk log the elision marker points at.
    pub spill_bytes: Bytes,
}

impl Default for BudgetConfig {
    fn default() -> Self {
        Self {
            // Tail-weighted 3:1: the head carries the invocation and the first
            // compiler error, the tail carries the failure and the summary.
            head_bytes: Bytes(16 * 1024),
            tail_bytes: Bytes(48 * 1024),
            max_lines: 2_000,
            spill_bytes: Bytes(16 * 1024 * 1024),
        }
    }
}

impl BudgetConfig {
    pub fn validate(&self) -> Result<(), String> {
        if self.head_bytes.0 == 0 && self.tail_bytes.0 == 0 {
            return Err("shell.budget keeps no output at all".into());
        }
        if self.max_lines < 4 {
            return Err(format!(
                "shell.budget.max_lines = {} is too small to split head from tail",
                self.max_lines
            ));
        }
        Ok(())
    }
}

/// Ceilings on detached work. Mirrors `artm_shell::JobPolicy`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct JobsConfig {
    /// How many backgrounded commands may be live at once. Beyond this a detach
    /// is refused and the command is interrupted instead: a shell with a dozen
    /// background writers produces turns nobody can read.
    pub max_detached: usize,
    /// How long a job may live before artm terminates it, naming the rule.
    pub max_lifetime: Millis,
}

impl Default for JobsConfig {
    fn default() -> Self {
        Self { max_detached: 4, max_lifetime: Millis(30 * 60_000) }
    }
}

impl JobsConfig {
    pub fn validate(&self) -> Result<(), String> {
        if self.max_lifetime.0 == 0 {
            return Err("shell.jobs.max_lifetime = 0 would kill every job instantly".into());
        }
        Ok(())
    }
}

/// How far the interrupt ladder is allowed to climb.
///
/// The ladder itself is `artm_shell::InterruptLevel`; this is the rung it stops
/// at. Stopping below `kill` means a command that traps everything can wedge a
/// run, which some people prefer to a `SIGKILL` that loses the shell's state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InterruptMax {
    /// `^C` only.
    Int,
    /// `^C`, then `^\`.
    Quit,
    /// Up to `SIGTERM` to the foreground group.
    Term,
    /// Up to `SIGKILL`. Nothing survives, including a clean prompt.
    #[default]
    Kill,
}

/// How the shell is shared with the human looking at it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct LeaseConfig {
    /// Whether a human may take the shell at all. Off turns the middle pane
    /// read-only, which is what a demo or a shared screen wants.
    pub human_may_take: bool,
    /// Release a human's lease after this long with no keystroke, so a forgotten
    /// attach does not stall a run forever.
    pub idle_release: Millis,
    /// Tell the model what the human did while it was not driving. On by
    /// default: a cwd that moved under a run silently breaks its next five
    /// turns, and nothing recovers from that after the fact.
    pub report_interlude: bool,
    /// Cap on the interlude block handed to the model.
    pub interlude_max: Bytes,
}

impl Default for LeaseConfig {
    fn default() -> Self {
        Self {
            human_may_take: true,
            idle_release: Millis(5 * 60_000),
            report_interlude: true,
            interlude_max: Bytes(16 * 1024),
        }
    }
}

/// The run's bash shell and what one turn in it may do.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ShellConfig {
    /// A user rc file the run's rc sources before handing over. An exec key: a
    /// sourced file is arbitrary code, so a project layer can never set it.
    pub user_rc: Option<PathBuf>,
    /// How long one command may run before artm interrupts it.
    pub turn_deadline: Millis,
    /// How long a command may sit with no output and a foreign foreground
    /// process group before artm concludes it is blocked on terminal input —
    /// which is `AwaitingInput`, the state the product exists to surface.
    pub stdin_grace: Millis,
    /// How long each rung of the interrupt ladder is given before escalating.
    pub interrupt_step: Millis,
    pub interrupt_max: InterruptMax,
    /// Consecutive prompts with no framing mark before artm declares framing
    /// degraded. Three, not one: a prompt can legitimately miss a mark while a
    /// tool like direnv is mid-rewrite of `PROMPT_COMMAND`.
    pub degrade_after_prompts: u32,
    pub budget: BudgetConfig,
    pub jobs: JobsConfig,
    pub lease: LeaseConfig,
}

impl Default for ShellConfig {
    fn default() -> Self {
        Self {
            user_rc: None,
            turn_deadline: Millis(10 * 60_000),
            stdin_grace: Millis(10_000),
            interrupt_step: Millis(2000),
            interrupt_max: InterruptMax::Kill,
            degrade_after_prompts: 3,
            budget: BudgetConfig::default(),
            jobs: JobsConfig::default(),
            lease: LeaseConfig::default(),
        }
    }
}

impl ShellConfig {
    pub fn validate(&self) -> Result<(), String> {
        self.budget.validate()?;
        self.jobs.validate()?;
        if self.turn_deadline.0 == 0 {
            return Err("shell.turn_deadline = 0 would interrupt every command at once".into());
        }
        if self.degrade_after_prompts == 0 {
            return Err(
                "shell.degrade_after_prompts = 0 would declare framing degraded immediately".into(),
            );
        }
        Ok(())
    }
}

// ---------------------------------------------------------------- run

/// Where the run's shell starts.
///
/// Survives the pivot from the old harness schema because it was never about
/// harnesses: something still has to say which directory a command runs in, and
/// a worktree is the answer often enough to be the default.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CwdPolicy {
    /// The run's worktree. The default, since that is the point of worktrees.
    #[default]
    Worktree,
    /// The workspace root, for a run that is meant to see every worktree.
    Workspace,
    /// `run.cwd_fixed`.
    Fixed,
}

/// What a failed turn does to the run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FailurePolicy {
    /// Hand the failure back to the model and let it decide. The default: a
    /// non-zero exit is ordinary information to an agent, not an incident.
    #[default]
    Continue,
    /// Stop the run and mark it `Failed`.
    Stop,
    /// Stop and ask the human, which shows up as `AwaitingInput`.
    Ask,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct RunConfig {
    pub cwd: CwdPolicy,
    /// Required when `cwd = "fixed"`. An exec key: choosing the directory a
    /// model's commands run in is close enough to choosing the commands.
    pub cwd_fixed: Option<PathBuf>,
    /// How many runs may be executing turns at once. Each one is a provider
    /// call, a pty and a sandbox, so this is a real resource.
    pub max_concurrent: usize,
    /// Turns one run may take before artm stops it. A loop that cannot finish
    /// is the characteristic failure of an agent with a shell.
    pub max_turns: u32,
    /// Wall-clock ceiling on one run.
    pub max_wall: Millis,
    /// Token ceiling across one run's provider calls. `"never"` is not
    /// available here on purpose — an unbounded run is an unbounded bill.
    pub max_tokens: u64,
    /// A turn still running after this is `Stalled`. Longer than
    /// `shell.turn_deadline`, because the deadline should bite first; this
    /// catches a run stuck somewhere other than a command.
    pub stalled_after: Millis,
    pub on_failure: FailurePolicy,
    /// How many times a provider-level failure may restart a turn before
    /// `on_failure` applies. Distinct from `provider.retry`, which retries one
    /// HTTP request.
    pub retry_turns: u32,
    /// Environment handed to the run, on top of the sandbox allow-list. An exec
    /// key: `PATH` is a command name.
    pub env: BTreeMap<String, String>,
    /// How long a finished run's transcript and journal are kept.
    pub retain: Millis,
    /// And how many, whichever bites first.
    pub retain_count: u32,
    /// Ceiling on one run's stored transcript.
    pub transcript_max: Bytes,

    // ---- the run's cgroup leaf, written by artmd (ADR-0039 rule 2) ----
    //
    // Four keys, all `Option`, and the `None`s are not a missing default: they
    // are the difference between "artm chose nothing" and "the user chose a
    // number". A bound the user asked for and the host cannot apply is a
    // refusal naming the key; artm's own floor degrades to a warning. The
    // daemon cannot tell those apart unless absence is representable, which is
    // why there is no `0 means unlimited` sentinel here.
    //
    // None of these is an exec key. A project layer can lower or raise its own
    // run's bound exactly as it can raise `max_tokens`, and for the same
    // reason: it buys no code execution. The ceiling that matters is the
    // user's, and `artm config dump` names the layer each value came from.
    /// `memory.max` for the run's leaf. Unset writes `max`, because artm does
    /// not know how much memory this machine has or what a build on it needs,
    /// and a bound guessed wrong kills a build that would have finished.
    pub memory_max: Option<Bytes>,
    /// `memory.swap.max`. Unset writes `0` **when `memory_max` is set** and
    /// nothing otherwise: swap under a memory bound is how an OOM becomes an
    /// hour of thrashing instead of an event, which is this project's own
    /// recorded incident (`AGENT.md`) and why `scripts/test.sh` runs its caps
    /// with `MemorySwapMax=0`. With no memory bound there is nothing to
    /// thrash against, and forbidding swap would only push the pressure onto
    /// the rest of the machine.
    pub memory_swap_max: Option<Bytes>,
    /// `pids.max`. Unset writes artm's own floor
    /// ([`DEFAULT_PIDS_MAX`]), because a fork bomb is a
    /// model-written command's cheapest accident and no bound at all is the
    /// one case with no good failure mode.
    pub pids_max: Option<u32>,
    /// `cpu.max`, as a percentage of one core: `100` is one core, `400` is
    /// four. Unset writes `max`. A runaway build should not take the machine,
    /// but it should also not be throttled to a crawl by a default nobody
    /// chose.
    pub cpu_percent: Option<u32>,
}

/// What `run.pids_max` is when nobody chose a number.
///
/// Generous for a build — `make -j` on a large machine does not come close —
/// and far below what a fork bomb needs to matter. The number is artm's, not
/// the user's, which is why a host that cannot apply it is a warning rather
/// than a refusal.
pub const DEFAULT_PIDS_MAX: u32 = 2048;

impl Default for RunConfig {
    fn default() -> Self {
        Self {
            cwd: CwdPolicy::Worktree,
            cwd_fixed: None,
            max_concurrent: 4,
            max_turns: 200,
            max_wall: Millis(4 * 3_600_000),
            max_tokens: 2_000_000,
            stalled_after: Millis(15 * 60_000),
            on_failure: FailurePolicy::Continue,
            retry_turns: 1,
            env: BTreeMap::new(),
            retain: Millis(14 * 86_400_000),
            retain_count: 200,
            transcript_max: Bytes(16 * 1024 * 1024),
            memory_max: None,
            memory_swap_max: None,
            pids_max: None,
            cpu_percent: None,
        }
    }
}

impl RunConfig {
    pub fn validate(&self) -> Result<(), String> {
        if self.max_concurrent == 0 {
            return Err("run.max_concurrent = 0 would never start a run".into());
        }
        if self.max_turns == 0 {
            return Err("run.max_turns = 0 would end every run before its first turn".into());
        }
        if self.max_tokens == 0 {
            return Err("run.max_tokens = 0 would end every run before its first turn".into());
        }
        if self.cwd == CwdPolicy::Fixed && self.cwd_fixed.is_none() {
            return Err("run.cwd = \"fixed\" needs run.cwd_fixed".into());
        }
        if self.pids_max == Some(0) {
            return Err("run.pids_max = 0 would refuse the run its own shell".into());
        }
        if self.cpu_percent == Some(0) {
            return Err("run.cpu_percent = 0 would stop every command in the run".into());
        }
        if self.memory_max == Some(Bytes(0)) {
            return Err(
                "run.memory_max = 0 would kill the run's first allocation; leave it unset for no \
                 bound"
                    .into(),
            );
        }
        Ok(())
    }

    /// Whether the configuration asked for a resource bound of its own.
    ///
    /// The daemon needs this to tell artm's floor from a user's decision: a
    /// bound somebody wrote down and a host that cannot apply it is a refusal
    /// naming the key, while artm's own `pids.max` degrades to a warning. See
    /// [`crate::schema::DEFAULT_PIDS_MAX`].
    #[must_use]
    pub const fn has_explicit_bounds(&self) -> bool {
        self.memory_max.is_some()
            || self.memory_swap_max.is_some()
            || self.pids_max.is_some()
            || self.cpu_percent.is_some()
    }

    #[must_use]
    pub fn warnings(&self) -> Vec<String> {
        let mut out = Vec::new();
        if self.max_wall.is_never() {
            out.push(
                "run.max_wall is \"never\": nothing will stop a run that cannot finish".into(),
            );
        }
        if self.memory_swap_max.is_some() && self.memory_max.is_none() {
            out.push(
                "run.memory_swap_max is set and run.memory_max is not: a swap bound with no \
                 memory bound pushes the pressure onto the rest of the machine rather than \
                 bounding the run"
                    .into(),
            );
        }
        out
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct WorktreeConfig {
    pub root: Option<PathBuf>,
    pub path_template: String,
    pub default_from: String,
    pub auto_fetch_before_create: bool,
    pub status_interval: Millis,
    pub prune_older_than: Millis,
    /// Destructive worktree operations confirm by default. See the removal rails
    /// in `artm-worktree`'s `SPEC.md`.
    pub prune_requires_confirm: bool,
    pub include_adopted_in_prune: bool,
    pub delete_branch_on_remove: bool,
}

impl Default for WorktreeConfig {
    fn default() -> Self {
        Self {
            root: None,
            path_template: "${worktree_root}/${workspace_name}/${branch_slug}".into(),
            default_from: "origin/HEAD".into(),
            auto_fetch_before_create: true,
            status_interval: Millis(15_000),
            prune_older_than: Millis(7 * 86_400_000),
            prune_requires_confirm: true,
            include_adopted_in_prune: false,
            delete_branch_on_remove: false,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct NotifyConfig {
    pub on: Vec<TaskState>,
    /// Which escape sequence the *client* notifies with, or `"none"`.
    ///
    /// Separate from [`Self::command`] because the two reach different
    /// machines, and that is the whole point: artm is routinely a client at the
    /// far end of an ssh connection, so a sequence the terminal interprets
    /// lands in front of the user while a command run by the daemon lands on
    /// the host the agents are on. Both are wanted; neither replaces the other.
    ///
    /// Detected from `$TERM` and `$TERM_PROGRAM` when unset, which is the only
    /// evidence there is -- nothing replies to a notification sequence, so
    /// there is nothing to probe with. See `artm_term::notify`.
    pub protocol: NotifyProtocol,
    /// Argv template. A command rather than a D-Bus dependency, so artm stays
    /// nimble and works under any notification daemon or none. An exec key.
    pub command: Vec<String>,
    pub min_interval: Millis,
    pub coalesce: bool,
    pub bell: Option<TaskState>,
    pub title: String,
    pub body: String,
}

impl Default for NotifyConfig {
    fn default() -> Self {
        Self {
            on: vec![TaskState::AwaitingInput, TaskState::Failed, TaskState::Stalled],
            protocol: NotifyProtocol::Detect,
            command: vec![
                "notify-send".into(),
                "-a".into(),
                "artm".into(),
                "${title}".into(),
                "${body}".into(),
            ],
            min_interval: Millis(10_000),
            coalesce: true,
            bell: Some(TaskState::AwaitingInput),
            title: "artm: ${session}/${pane} ${state}".into(),
            body: "${label} (${duration})".into(),
        }
    }
}

/// Which glyph vocabulary the client's own chrome is drawn with.
///
/// See `artm_core::TaskState::ascii_glyph`, which holds the ASCII table, and
/// `artm_term::TermCaps::unicode`, which is what `Detect` resolves to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GlyphSet {
    /// Read `$TERM`, `$LC_ALL`, `$LC_CTYPE` and `$LANG`.
    #[default]
    Detect,
    /// `◐ ◆ ● ○ ✓ ✗ ⊘ ◌ ◍` and the box drawing block.
    Unicode,
    /// `! * > . ~ v x k ? +`, and `- | +` for frames.
    Ascii,
}

/// Which notification sequence the client emits.
///
/// Mirrors `artm_term::notify::Protocol` rather than importing it, the way
/// [`EffortLevel`] mirrors `artm_provider::Effort`: this crate is below artm-term
/// and a configuration schema that depended on a rendering crate would invert
/// the dependency. The `Detect` variant is the one that does not exist there,
/// because detection is a client-startup question and not a wire value.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NotifyProtocol {
    /// Read `$TERM` and `$TERM_PROGRAM` at startup.
    #[default]
    Detect,
    /// OSC 99, kitty's own.
    Kitty,
    /// OSC 777, the broadest answer elsewhere.
    Osc777,
    /// Send no sequence. The bell and `notify.command` are unaffected.
    None,
}

// ---------------------------------------------------------------- hooks

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HookFailure {
    #[default]
    Warn,
    Fail,
}

/// The lifecycle points a hook may attach to.
///
/// A closed list, validated at load, for the same reason keymap actions are:
/// a hook on a point that does not exist is a hook that silently never fires,
/// and silence is the one failure mode a hook must not have. Every point here
/// is one `artm-run` reaches — see `SPEC.md`, which names it as the owner of the
/// executor.
pub const HOOK_POINTS: &[&str] = &[
    "run.pre_start",
    "run.post_finish",
    "worktree.post_create",
    "worktree.pre_remove",
    "session.post_create",
    "daemon.post_start",
];

/// An argv to run at a lifecycle point. Argv, never a shell string, so there is
/// no quoting to get wrong and nothing to inject into.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct HookSpec {
    pub on: String,
    pub run: Vec<String>,
    pub timeout: Millis,
    pub on_failure: HookFailure,
}

impl Default for HookSpec {
    fn default() -> Self {
        Self {
            on: String::new(),
            run: Vec::new(),
            timeout: Millis(30_000),
            on_failure: HookFailure::Warn,
        }
    }
}

impl HookSpec {
    /// Check the hook could ever fire.
    pub fn validate(&self) -> Result<(), String> {
        if !HOOK_POINTS.contains(&self.on.as_str()) {
            return Err(format!(
                "hook on {:?} is not a point artm reaches; it knows {}",
                self.on,
                HOOK_POINTS.join(", ")
            ));
        }
        if self.run.is_empty() {
            return Err(format!("hook on {:?} has no command to run", self.on));
        }
        Ok(())
    }
}

// ---------------------------------------------------------------- harnesses

/// A harness artm can start: an agent program, and how it says what it is doing.
///
/// This is the table [ADR-0036](../artm-proto/SPEC.md#adr-0036--a-harness-reports-its-own-state-artm-never-infers-one)
/// argues for, and it reuses a name [ADR-0020](SPEC.md#adr-0020--the-schema-describes-the-harness-artm-is)
/// deleted on purpose. What the deleted one had and this one does not: state
/// rules, a priority order, a debounce window, an exit classifier, render and
/// deliver templates, an MCP block. Those were a machine for *guessing* what an
/// agent was doing. What is left is a name, an argv, where to run it, and
/// whether it can be trusted to say what it is doing — and a harness that
/// cannot say is drawn as unknown rather than guessed at.
///
/// `[[harness]]` is in [`crate::trust::EXEC_KEYS`]: a harness entry is an argv,
/// so a repository that could add one could run code by being cloned.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct HarnessSpec {
    /// What `artm agent spawn <name>` and `[[harness]]` merging key on.
    pub name: String,
    /// Argv, never a shell string: there is no quoting to get wrong and nothing
    /// to inject into. `command[0]` is resolved on the daemon's `PATH`.
    pub command: Vec<String>,
    /// Added to the pane's environment on top of what artm exports.
    pub env: BTreeMap<String, String>,
    /// Whether a spawn makes a worktree of its own, or works in the session's
    /// own directory.
    ///
    /// The default is `true`, because an agent that edits the directory you are
    /// working in is the failure mode this product exists to avoid, and
    /// `artm agent spawn` is meant to be a thing you do without thinking.
    ///
    /// One field rather than two: a `cwd` naming the worktree *and* a flag
    /// asking for one would be two ways to say one thing, and the second one
    /// a reader would have to guess the precedence of.
    pub worktree: bool,
    pub report: HarnessReport,
    /// What a reporter speaking for this harness is **allowed to assert**.
    ///
    /// A different question from [`Self::report`], which says how a state is
    /// *known*: `native` is the harness's own word and `shim` is an inference,
    /// and both arrive labelled with a `Confidence`. This says whether the
    /// reporter may name a state at all. A wrapper that knows which pane it is
    /// in and nothing about the agent inside it is a real thing — herdr ships a
    /// whole tier of them — and `--derived` cannot express it: a `Medium`
    /// state is still a state, and a sidebar still draws it.
    ///
    /// Defaults to [`HarnessAsserts::State`], which is what every harness
    /// could assert before this key existed, so a configuration written
    /// without it keeps working and keeps meaning the same thing.
    pub asserts: HarnessAsserts,
    /// How this harness is handed a task on its command line: an argv
    /// template appended to [`Self::command`] when a spawn carries one, with
    /// [`TASK_PLACEHOLDER`] replaced by the task.
    ///
    /// `["{task}"]` for a CLI that takes its prompt as a positional argument
    /// (`claude`, `codex`), `["--task", "{task}"]` for artm's own. The
    /// placeholder is replaced **inside** an element, never split on, so the
    /// task is always exactly one argument whatever it contains -- there is no
    /// shell between this and `execve`, and a task cannot add a flag.
    ///
    /// `None` means this harness cannot take a task, and the daemon refuses a
    /// spawn that brings one rather than typing it into the pane. See
    /// [`Self::task_template`] for the one harness that has a default.
    pub task_args: Option<Vec<String>>,
    /// Parameters a spawn may set for one run: a model, an effort, a
    /// permission mode. Keyed by the option's name, which is a shared
    /// vocabulary across harnesses (`model`, `effort`, `permissions`,
    /// `sandbox`, ...) so the spawn form shows the same fields whatever the
    /// program, while each harness says how *its* program spells the flag.
    ///
    /// A `BTreeMap` so that options reach the argv in the order of their
    /// names, whatever order the file wrote them in: an argv that changed with
    /// the formatting of a config file would be a different command for no
    /// reason anyone could see.
    pub options: BTreeMap<String, HarnessOption>,
}

/// One parameter of a harness: how its program is told the value, which
/// values it takes, and which one it gets when a spawn says nothing.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct HarnessOption {
    /// An argv template appended to the harness's `command`, with
    /// [`OPTION_PLACEHOLDER`] replaced by the value **inside** the element and
    /// never split on, so the value is always exactly one argument:
    /// `["--model", "{value}"]`, or `["-c", "model_reasoning_effort={value}"]`.
    /// Must mention the placeholder, or the value would be dropped.
    pub args: Vec<String>,
    /// The values this option takes. Empty means any value, typed.
    pub choices: Vec<String>,
    /// The value a spawn that says nothing gets. `None` leaves the option off
    /// the command line, so the program's own default applies.
    pub default: Option<String>,
}

/// A named choice of option values for one harness: `claude-deep` is
/// `claude` with `model = "opus"` and `effort = "high"`.
///
/// It selects values and nothing else: the argv each value lands in is the
/// harness's own [`HarnessOption::args`], so a preset cannot say anything the
/// harness did not already declare. Still in [`crate::trust::EXEC_KEYS`]; see
/// this crate's `SPEC.md` for why.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct PresetSpec {
    /// Shown in the spawn picker and taken by `artm agent spawn`. Never the
    /// name of a harness.
    pub name: String,
    /// The `[[harness]]` it starts.
    pub harness: String,
    /// Option values, by option name. Each must be an option the harness
    /// declares, and within its `choices` when it has any.
    pub options: BTreeMap<String, String>,
}

/// What [`HarnessOption::args`] replaces with the option's value.
pub const OPTION_PLACEHOLDER: &str = "{value}";

/// What [`HarnessSpec::task_args`] replaces with the task.
pub const TASK_PLACEHOLDER: &str = "{task}";

/// The longest a label made from a task is, in characters.
pub const TASK_LABEL_MAX: usize = 32;

/// A run's label, from the first few words of its task.
///
/// Whole words up to [`TASK_LABEL_MAX`] characters, whitespace collapsed, so a
/// sidebar row reads as the start of a sentence rather than as a sentence cut
/// mid-word. A first word longer than the limit is cut, since a label of
/// nothing would be worse. `None` for a task with no words in it.
#[must_use]
pub fn label_from_task(task: &str) -> Option<String> {
    let mut label = String::new();
    for word in task.split_whitespace() {
        let have = label.chars().count();
        let sep = usize::from(have > 0);
        if have + sep + word.chars().count() > TASK_LABEL_MAX {
            if have == 0 {
                label = word.chars().take(TASK_LABEL_MAX).collect();
            }
            break;
        }
        if sep == 1 {
            label.push(' ');
        }
        label.push_str(word);
    }
    (!label.is_empty()).then_some(label)
}

impl Default for HarnessSpec {
    fn default() -> Self {
        Self {
            name: String::new(),
            command: Vec::new(),
            env: BTreeMap::new(),
            worktree: true,
            report: HarnessReport::None,
            asserts: HarnessAsserts::State,
            task_args: None,
            options: BTreeMap::new(),
        }
    }
}

impl HarnessSpec {
    /// Check the harness could ever start.
    pub fn validate(&self) -> Result<(), String> {
        if self.name.is_empty() {
            return Err("a harness needs a name; it is what `artm agent spawn` takes".to_owned());
        }
        if self.command.is_empty() {
            return Err(format!("harness {:?} has no command to run", self.name));
        }
        if self.command.iter().any(String::is_empty) {
            return Err(format!("harness {:?} has an empty argument", self.name));
        }
        if let Some(args) = &self.task_args
            && !args.iter().any(|a| a.contains(TASK_PLACEHOLDER))
        {
            return Err(format!(
                "harness {:?} has task_args with no {TASK_PLACEHOLDER} in them, so a task \
                 would be dropped; write e.g. task_args = [\"{TASK_PLACEHOLDER}\"], or remove \
                 task_args if this harness cannot take a task",
                self.name
            ));
        }
        for (option, spec) in &self.options {
            if option.is_empty() {
                return Err(format!("harness {:?} has an option with no name", self.name));
            }
            if !spec.args.iter().any(|a| a.contains(OPTION_PLACEHOLDER)) {
                return Err(format!(
                    "harness {:?} option {option:?} has args with no {OPTION_PLACEHOLDER} in \
                     them, so its value would be dropped; write e.g. args = [\"--{option}\", \
                     \"{OPTION_PLACEHOLDER}\"]",
                    self.name
                ));
            }
            if spec.choices.iter().any(String::is_empty) {
                return Err(format!(
                    "harness {:?} option {option:?} has an empty choice",
                    self.name
                ));
            }
            if let Some(default) = &spec.default {
                self.check_option(option, default)
                    .map_err(|e| format!("{e} (it is the option's default)"))?;
            }
        }
        Ok(())
    }

    /// Whether `value` is a value this harness's option `option` takes.
    ///
    /// `Err` is a sentence naming the harness, the option, and what it does
    /// take: the daemon sends it back as a refusal, and the loader fails the
    /// load with it.
    pub fn check_option(&self, option: &str, value: &str) -> Result<(), String> {
        let Some(spec) = self.options.get(option) else {
            let known: Vec<&str> = self.options.keys().map(String::as_str).collect();
            return Err(format!(
                "harness {:?} has no option {option:?}; it has {}",
                self.name,
                if known.is_empty() { "none".to_owned() } else { known.join(", ") }
            ));
        };
        if value.is_empty() {
            return Err(format!("harness {:?} option {option:?} was given no value", self.name));
        }
        if !spec.choices.is_empty() && !spec.choices.iter().any(|c| c == value) {
            return Err(format!(
                "harness {:?} option {option:?} takes {}, not {value:?}",
                self.name,
                spec.choices.join(", ")
            ));
        }
        Ok(())
    }

    /// The option values a spawn that says nothing gets: every `default`.
    #[must_use]
    pub fn default_options(&self) -> BTreeMap<String, String> {
        self.options.iter().filter_map(|(k, o)| o.default.clone().map(|d| (k.clone(), d))).collect()
    }

    /// The option values a spawn runs with: the defaults, with `given` laid
    /// over them, each checked by [`Self::check_option`].
    ///
    /// A name given twice takes the later value, which is what lets a caller
    /// lay a person's choice over a preset's by appending it.
    pub fn resolve_options(
        &self,
        given: &[(String, String)],
    ) -> Result<BTreeMap<String, String>, String> {
        let mut out = self.default_options();
        for (option, value) in given {
            self.check_option(option, value)?;
            out.insert(option.clone(), value.clone());
        }
        Ok(out)
    }

    /// How this harness takes a task, if it can: [`Self::task_args`], or for
    /// artm's own agent, `["--task", "{task}"]`.
    ///
    /// The one default, and only for a program whose flags this repository
    /// defines: a `[[harness]]` written before `task_args` existed that runs
    /// `artm-agent` can take a task without being edited. Any other program's
    /// command line is its own business, and guessing at it would type a
    /// sentence into somebody else's argv.
    #[must_use]
    pub fn task_template(&self) -> Option<Vec<String>> {
        if let Some(args) = &self.task_args {
            return Some(args.clone());
        }
        let program = self.command.first()?;
        let base = std::path::Path::new(program).file_name()?.to_str()?;
        (base == DEFAULT_HARNESS_NAME)
            .then(|| vec!["--task".to_owned(), TASK_PLACEHOLDER.to_owned()])
    }

    /// Whether a spawn may hand this harness a task.
    #[must_use]
    pub fn takes_task(&self) -> bool {
        self.task_template().is_some()
    }

    /// The argv to start this harness with, given the task a spawn brought.
    ///
    /// No task is [`Self::command`] as written. A task is substituted into
    /// [`Self::task_template`] and appended, each element staying one
    /// argument. `Err` names the harness when it cannot take a task.
    pub fn argv_with_task(&self, task: Option<&str>) -> Result<Vec<String>, String> {
        self.argv_with(task, &[])
    }

    /// The argv to start this harness with: [`Self::command`], then each
    /// option's `args` in the order of the options' names, then the task's.
    ///
    /// The options are [`Self::resolve_options`] of `given`, so a spawn that
    /// names none still gets every `default`. Each value is substituted inside
    /// its element as one argument, exactly as the task is. `Err` is a
    /// sentence naming the harness, for an option it does not declare, a
    /// value outside its `choices`, or a task it cannot take.
    pub fn argv_with(
        &self,
        task: Option<&str>,
        given: &[(String, String)],
    ) -> Result<Vec<String>, String> {
        let options = self.resolve_options(given)?;
        let mut argv = self.command.clone();
        for (name, value) in &options {
            if let Some(spec) = self.options.get(name) {
                argv.extend(spec.args.iter().map(|a| a.replace(OPTION_PLACEHOLDER, value)));
            }
        }
        let Some(task) = task else { return Ok(argv) };
        let Some(template) = self.task_template() else {
            return Err(format!(
                "harness {:?} cannot be given a task: it has no `task_args`, and artm will \
                 not type a task into an agent's pane. Add e.g. task_args = [\"{TASK_PLACEHOLDER}\"] \
                 to its [[harness]] entry, or start it with no task.",
                self.name
            ));
        };
        argv.extend(template.iter().map(|a| a.replace(TASK_PLACEHOLDER, task)));
        Ok(argv)
    }

    /// Whether this harness is expected to report its own state at all.
    #[must_use]
    pub const fn reports(&self) -> bool {
        !matches!(self.report, HarnessReport::None)
    }

    /// Whether a reporter speaking for this harness may name a state.
    ///
    /// The daemon refuses a state from one that may not, and still honours the
    /// run it named: refusing the whole message would lose the one thing the
    /// reporter *is* entitled to say.
    #[must_use]
    pub const fn may_assert_state(&self) -> bool {
        matches!(self.asserts, HarnessAsserts::State)
    }
}

/// What a reporter speaking for a harness is allowed to assert.
///
/// **Two tiers, and the argument for the set is in this crate's `SPEC.md`**
/// rather than here, because the interesting part is which tiers were
/// *declined* and a reader comparing artm with herdr needs the whole case in
/// one place.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HarnessAsserts {
    /// Everything: a state, a note, a label. The status quo and the default.
    #[default]
    State,
    /// The run and nothing about it: a label and a note, never a state. A
    /// report naming a state is refused and the label it carried is kept.
    Identity,
}

/// How a harness tells artm what it is doing.
///
/// Three values and no fourth: artm either hears it from the harness, hears it
/// from a shim the user wrote, or does not hear it. There is deliberately no
/// `screen` or `pattern` value here, and adding one would be re-deciding
/// ADR-0036 rather than configuring it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HarnessReport {
    /// The harness speaks artm's agent vocabulary itself.
    Native,
    /// Something the user wired up calls `artm agent report`, which may have
    /// inferred the state — so it says so, and the state arrives at
    /// `Confidence::Medium`.
    Shim,
    /// Nothing reports. The agent is listed, its pane is watchable, and its
    /// state stays `Unknown`: artm does not guess.
    #[default]
    None,
}

// ---------------------------------------------------------------- keymap

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct PassthroughConfig {
    /// Never consumed in insert mode, whatever the keymap says. The list exists
    /// because the program in the pane owns these keys and artm stealing one is
    /// worse than artm lacking a binding.
    pub always: Vec<String>,
    /// Honour the keys a pane's program declares it needs. The run's pane is a
    /// shell, and what runs in a shell is anybody's guess — vim, a pager, a
    /// REPL — so the reserve list is supplied by the pane at run time rather
    /// than written here.
    pub respect_pane_reserve: bool,
    /// In normal mode, send the next key raw.
    pub literal_next: String,
}

impl Default for PassthroughConfig {
    fn default() -> Self {
        Self {
            always: ["<C-c>", "<C-d>", "<C-z>", "<S-Tab>", "<C-r>", "<Esc>", "<C-o>", "<C-g>"]
                .iter()
                .map(|s| (*s).to_owned())
                .collect(),
            respect_pane_reserve: true,
            literal_next: "<C-v>".into(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct BindSpec {
    /// One mode name or several.
    pub mode: Vec<String>,
    /// Space-separated chord sequence, e.g. `"<C-w> s"`.
    pub keys: String,
    pub action: String,
    pub args: toml::Table,
    /// Where this binding is live, e.g. `{ focus = "tree" }`.
    ///
    /// Validated at load against a **closed list** of keys
    /// ([`WHEN_KEYS`](crate::keymap::WHEN_KEYS)) and parsed into
    /// [`When`](crate::keymap::When): an unknown key fails the load the way an
    /// unknown action does, because a condition artm cannot evaluate is a
    /// binding that is silently never live. Kept as a `toml::Table` here so the
    /// layer merge stays a table merge and the schema has one shape for every
    /// free-form clause.
    pub when: toml::Table,
    pub desc: Option<String>,
}

impl Default for BindSpec {
    fn default() -> Self {
        Self {
            mode: vec!["normal".into()],
            keys: String::new(),
            action: String::new(),
            args: toml::Table::new(),
            when: toml::Table::new(),
            desc: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct UnbindSpec {
    pub mode: Vec<String>,
    pub keys: String,
}

impl Default for UnbindSpec {
    fn default() -> Self {
        Self { mode: vec!["normal".into()], keys: String::new() }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct KeymapConfig {
    /// `"extend"` merges over the defaults, `"replace"` starts from nothing.
    pub base: String,
    /// What `<leader>` stands for in a binding.
    ///
    /// `<C-Space>`, the same key as [`Self::mode_switch`] and
    /// [`Self::prefix`], and that is the point rather than a collision. It
    /// used to be `<Space>`, which made the same action two keys from normal
    /// mode (`<Space> n`) and a different pair from insert mode
    /// (`<C-Space> n`, through the prefix) — the leader was a key you could
    /// only press in one of the two modes, so the sequence you learned
    /// depended on where you were. With the leader *being* the prefix there is
    /// one answer: `<C-Space>` then the key, from either mode.
    ///
    /// No default binding is under it any more: every default is a bare
    /// normal-mode key, which the prefix reaches directly, so the leader is
    /// for a user's own `<leader> …` bindings, which the prefix tries first.
    ///
    /// Space is still the better leader in an editor, where normal mode is
    /// where you live and a printable key costs nothing. artm is the other
    /// way round: a session is mostly insert mode with bursts of navigation,
    /// so the leader has to be reachable from insert, and a printable key
    /// cannot be.
    pub leader: String,
    /// Insert to normal. Not `Esc`: vim runs inside panes, and an `Esc`-based
    /// mode switch forces a timeout that makes every `Esc` feel laggy.
    pub mode_switch: String,
    /// A one-shot prefix, reached from insert mode.
    ///
    /// Pressing it starts a chord against the **normal** mode's bindings — a
    /// user's `<leader>` ones first, then the bare keys every default is bound
    /// to — and returns to the mode it was pressed in when the chord resolves,
    /// so `<C-Space> h` from a shell prompt costs two keystrokes rather than
    /// the three that leaving insert mode, pressing the key and coming back
    /// would. It works the same from normal mode, where `<C-Space> h` is `h`.
    ///
    /// `<C-Space>`, which is also [`Self::mode_switch`] and
    /// [`Self::leader`], and none of the three collide: pressing it twice is
    /// the sticky switch, and a leader chord is the same two keys in either
    /// mode. It was empty by default
    /// for a reason that was about `<C-b>` — readline owns it, and nested tmux
    /// owns it twice — rather than about prefixes, and `<C-Space>` is owned by
    /// nothing. Empty disables it and leaves artm purely modal.
    pub prefix: String,
    /// How long the input **decoder** may hold a byte that could still be the
    /// front of an escape sequence.
    ///
    /// Not a chord's deadline, and it used to be both. A half-typed chord was
    /// discarded after this long, so pressing the leader and then thinking —
    /// or reading the which-key panel the leader had just raised — threw the
    /// chord away underneath the reader. **A chord now waits indefinitely**: it
    /// ends when a key completes it, when a key cannot continue it, or when
    /// `<Esc>` abandons it. What still needs a clock is telling a lone `<Esc>`
    /// *byte* from the front of a sequence, which is what this is.
    ///
    /// **50 ms, and it was 600.** Anything that arrives inside the window is
    /// read as part of the `<Esc>`, so at 600 ms closing a panel with `<Esc>`
    /// and pressing `D` at an ordinary typing pace sent `<M-D>`. A terminal
    /// writes an escape sequence in one write, so the bytes after the `<Esc>`
    /// are already there when it is read; the wait only helps over a link slow
    /// enough to split one, and such a link can raise it.
    pub timeout: Millis,
    pub which_key_delay: Millis,
    pub count_enabled: bool,
    pub passthrough: PassthroughConfig,
    pub bind: Vec<BindSpec>,
    pub unbind: Vec<UnbindSpec>,
}

impl Default for KeymapConfig {
    fn default() -> Self {
        Self {
            base: "extend".into(),
            leader: "<C-Space>".into(),
            mode_switch: "<C-Space>".into(),
            prefix: "<C-Space>".into(),
            timeout: Millis(50),
            which_key_delay: Millis(400),
            count_enabled: true,
            passthrough: PassthroughConfig::default(),
            bind: Vec::new(),
            unbind: Vec::new(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn harness(name: &str) -> HarnessSpec {
        HarnessSpec {
            name: name.to_owned(),
            command: vec![name.to_owned()],
            ..HarnessSpec::default()
        }
    }

    fn entry(id: &str, base_url: &str) -> VendorEntry {
        VendorEntry { id: id.to_owned(), base_url: base_url.to_owned(), ..VendorEntry::default() }
    }

    /// The task is one argument wherever it lands in the template, whatever
    /// it contains: no splitting, no quoting, nothing a shell would read.
    #[test]
    fn a_task_is_substituted_as_one_argument_and_never_split() {
        let mut codex = harness("codex");
        codex.task_args = Some(vec!["--prompt={task}".to_owned()]);
        let task = "fix it; rm -rf / --dangerously \"$HOME\"";
        assert_eq!(
            codex.argv_with_task(Some(task)).expect("codex takes a task"),
            vec!["codex".to_owned(), format!("--prompt={task}")]
        );
        assert_eq!(codex.argv_with_task(None).expect("no task"), vec!["codex".to_owned()]);

        let mut claude = harness("claude");
        claude.task_args = Some(vec!["{task}".to_owned()]);
        assert_eq!(
            claude.argv_with_task(Some("-p mean it")).expect("claude takes a task"),
            vec!["claude".to_owned(), "-p mean it".to_owned()],
            "a task that looks like a flag is still one argument"
        );
    }

    fn option(args: &[&str], choices: &[&str], default: Option<&str>) -> HarnessOption {
        HarnessOption {
            args: args.iter().map(|a| (*a).to_owned()).collect(),
            choices: choices.iter().map(|c| (*c).to_owned()).collect(),
            default: default.map(ToOwned::to_owned),
        }
    }

    /// Options land between the command and the task, in the order of their
    /// names whatever order they were given in, each value one argument even
    /// inside a longer element.
    #[test]
    fn options_are_appended_by_name_before_the_task_each_value_one_argument() {
        let mut codex = harness("codex");
        codex.task_args = Some(vec!["{task}".to_owned()]);
        codex.options.insert(
            "sandbox".to_owned(),
            option(&["-s", "{value}"], &["read-only", "workspace-write"], Some("read-only")),
        );
        codex.options.insert(
            "effort".to_owned(),
            option(&["-c", "model_reasoning_effort={value}"], &[], None),
        );
        codex.options.insert("model".to_owned(), option(&["-m", "{value}"], &[], None));
        let given = [
            ("model".to_owned(), "gpt 5; rm -rf /".to_owned()),
            ("effort".to_owned(), "high".to_owned()),
        ];
        assert_eq!(
            codex.argv_with(Some("fix it"), &given).expect("valid"),
            [
                "codex",
                "-c",
                "model_reasoning_effort=high",
                "-m",
                "gpt 5; rm -rf /",
                "-s",
                "read-only",
                "fix it"
            ]
            .map(ToOwned::to_owned)
            .to_vec()
        );
        assert_eq!(
            codex.argv_with(None, &[]).expect("defaults only"),
            ["codex", "-s", "read-only"].map(ToOwned::to_owned).to_vec(),
            "a spawn that names nothing still gets the defaults; an option with none is left off"
        );
        assert_eq!(codex.argv_with_task(None), codex.argv_with(None, &[]));
    }

    /// An option the harness does not declare, or a value outside its
    /// choices, is refused in a sentence naming both.
    #[test]
    fn an_unknown_option_or_a_value_outside_the_choices_is_refused() {
        let mut claude = harness("claude");
        claude
            .options
            .insert("model".to_owned(), option(&["--model", "{value}"], &["opus", "haiku"], None));
        let e = claude.argv_with(None, &[("colour".to_owned(), "red".to_owned())]).unwrap_err();
        assert!(e.contains("claude") && e.contains("colour") && e.contains("model"), "{e}");
        let e = claude.argv_with(None, &[("model".to_owned(), "gpt".to_owned())]).unwrap_err();
        assert!(e.contains("gpt") && e.contains("opus, haiku"), "{e}");
        let e = claude.argv_with(None, &[("model".to_owned(), String::new())]).unwrap_err();
        assert!(e.contains("no value"), "{e}");
        assert!(claude.validate().is_ok());
        claude.options.insert("effort".to_owned(), option(&["--effort"], &[], None));
        assert!(claude.validate().unwrap_err().contains("{value}"));
    }

    /// No `task_args` and not artm's own: a task is refused, named, and the
    /// harness still starts with none.
    #[test]
    fn a_harness_without_task_args_refuses_a_task_but_starts_without_one() {
        let plain = harness("aider");
        assert!(!plain.takes_task());
        let err = plain.argv_with_task(Some("anything")).expect_err("no template");
        assert!(err.contains("aider") && err.contains("task_args"), "{err}");
        assert_eq!(plain.argv_with_task(None).expect("no task"), vec!["aider".to_owned()]);
    }

    /// artm's own agent takes `--task` without being told to, by whatever path
    /// it is run; anything else named `artm-agent` but running another program
    /// does not.
    #[test]
    fn artms_own_agent_takes_a_task_by_default() {
        let mut own = harness("artm-agent");
        own.command = vec!["/usr/local/bin/artm-agent".to_owned(), "--no-worktree".to_owned()];
        assert_eq!(
            own.argv_with_task(Some("tidy the docs")).expect("a default"),
            ["/usr/local/bin/artm-agent", "--no-worktree", "--task", "tidy the docs"]
                .map(ToOwned::to_owned)
                .to_vec()
        );
        let mut impostor = harness("artm-agent");
        impostor.command = vec!["claude".to_owned()];
        assert!(!impostor.takes_task(), "the default follows the program, not the name");
        own.task_args = Some(vec!["{task}".to_owned()]);
        assert_eq!(own.task_template(), Some(vec!["{task}".to_owned()]), "configured wins");
    }

    #[test]
    fn a_task_template_must_mention_the_task() {
        let mut h = harness("codex");
        h.task_args = Some(vec!["--prompt".to_owned()]);
        assert!(h.validate().unwrap_err().contains("{task}"));
        h.task_args = Some(vec!["--prompt".to_owned(), "{task}".to_owned()]);
        assert!(h.validate().is_ok());
    }

    /// Whole words up to the limit, whitespace collapsed; one long word is
    /// cut rather than dropped; a blank task makes no label.
    #[test]
    fn a_label_is_the_first_few_words_of_the_task() {
        assert_eq!(label_from_task("fix the build").as_deref(), Some("fix the build"));
        assert_eq!(
            label_from_task("  make the   parser accept trailing commas everywhere  ").as_deref(),
            Some("make the parser accept trailing")
        );
        let long = label_from_task("Refactor the configuration loader so it reports").unwrap();
        assert!(long.chars().count() <= TASK_LABEL_MAX, "{long}");
        assert_eq!(long, "Refactor the configuration");
        let word = "x".repeat(50);
        assert_eq!(label_from_task(&word).map(|l| l.chars().count()), Some(TASK_LABEL_MAX));
        assert_eq!(label_from_task(" \n\t "), None);
        assert_eq!(
            label_from_task("élan vital").as_deref(),
            Some("élan vital"),
            "chars, not bytes"
        );
    }

    /// The whole of "name the API key": one variable, and naming it is what
    /// says the endpoint wants one.
    #[test]
    fn naming_a_variable_is_what_makes_a_declared_endpoint_need_a_key() {
        let mut lumo = entry("lumo", "https://api.lumo.example/v1");
        lumo.api_key_env = Some("LUMO_API_KEY".to_owned());
        assert!(lumo.wants_key());
        assert_eq!(lumo.env_vars().collect::<Vec<_>>(), vec!["LUMO_API_KEY"]);
        assert!(lumo.describe().contains("$LUMO_API_KEY"), "{}", lumo.describe());

        // A local gateway names none, and is not waiting for one.
        let gw = entry("work-gw", "http://10.0.0.4:8080");
        assert!(!gw.wants_key());
        assert!(gw.env_vars().next().is_none());
        assert!(gw.describe().contains("no key"), "{}", gw.describe());

        // And a key that is not in any variable is declared by saying so: it is
        // typed once at `/key save` and read back from under this id.
        let mut typed = entry("private", "https://private.example/v1");
        typed.needs_key = Some(true);
        assert!(typed.wants_key());
        assert!(typed.describe().contains("a saved key"), "{}", typed.describe());
    }

    /// `stream_end` takes two words, and a third is an error naming the entry.
    #[test]
    fn a_stream_end_is_done_or_finish() {
        let mut provider = ProviderConfig {
            vendors: vec![entry("x", "https://x.example/v1")],
            ..ProviderConfig::default()
        };
        for ok in ["done", "finish", "Finish_Reason"] {
            provider.vendors[0].stream_end = Some(ok.to_owned());
            provider.validate().expect(ok);
        }
        provider.vendors[0].stream_end = Some("eventually".to_owned());
        let err = provider.validate().expect_err("not a stream end");
        assert!(err.to_string().contains("stream_end"), "{err}");
    }

    /// The default wire is the one every gateway speaks. An entry that defaulted
    /// to the Anthropic wire would fail with a 404 on a path its author never
    /// wrote.
    #[test]
    fn a_declared_endpoint_speaks_the_openai_shape_unless_it_says_otherwise() {
        assert_eq!(VendorEntry::default().wire, "openai");
        let mut provider = ProviderConfig {
            vendors: vec![entry("x", "https://x.example/v1")],
            ..ProviderConfig::default()
        };
        provider.validate().expect("the default wire is a wire artm speaks");

        provider.vendors[0].wire = "anthropic".to_owned();
        provider.validate().expect("and so is the other one");

        provider.vendors[0].wire = "ollama".to_owned();
        let e = provider.validate().expect_err("a shape artm does not speak");
        assert!(e.contains("openai"), "the error names what it does speak: {e}");
    }

    /// The two fields nothing can be guessed from are required, and a duplicate
    /// id is refused rather than resolved: two entries with one id is a
    /// configuration with two answers to one word.
    #[test]
    fn a_declared_endpoint_is_refused_when_it_cannot_be_reached_or_cannot_be_named() {
        let cases: [(Vec<VendorEntry>, &str); 3] = [
            (vec![entry("", "https://x.example")], "id"),
            (vec![entry("lumo", "  ")], "base_url"),
            (
                vec![entry("lumo", "https://a.example/v1"), entry("lumo", "https://b.example/v1")],
                "twice",
            ),
        ];
        for (vendors, wanted) in cases {
            let provider = ProviderConfig { vendors, ..ProviderConfig::default() };
            let e = provider.validate().expect_err("must be refused");
            assert!(e.contains(wanted), "{e:?} does not mention {wanted:?}");
        }
    }

    /// Every configuration written before this key existed means exactly what it
    /// meant: no declared endpoints, and nothing about the rest changed.
    #[test]
    fn declaring_no_endpoints_is_the_default_and_validates() {
        let provider = ProviderConfig::default();
        assert!(provider.vendors.is_empty());
        provider.validate().expect("the default configuration is usable");
    }

    /// The common configuration is the empty one: nothing names a harness and
    /// artm's own is found, which is what makes the key additive.
    #[test]
    fn an_unnamed_default_harness_resolves_to_artms_own() {
        let config = Config { harness: vec![harness(DEFAULT_HARNESS_NAME)], ..Config::default() };
        assert_eq!(config.default_harness().map(|h| h.name.as_str()), Some(DEFAULT_HARNESS_NAME));
        assert_eq!(config.dangling_default_harness(), None, "an absent key is not a mistake");
    }

    #[test]
    fn a_named_default_harness_wins_over_artms_own() {
        let config = Config {
            defaults: Defaults { harness: Some("mine".to_owned()), ..Defaults::default() },
            harness: vec![harness(DEFAULT_HARNESS_NAME), harness("mine")],
            ..Config::default()
        };
        assert_eq!(config.default_harness().map(|h| h.name.as_str()), Some("mine"));
        assert_eq!(config.dangling_default_harness(), None);
    }

    /// No agent pane is an honest answer. A configuration with no harnesses at
    /// all is the state every configuration starts in.
    #[test]
    fn no_harness_configured_is_no_agent_pane_rather_than_an_error() {
        let config = Config::default();
        assert!(config.default_harness().is_none());
        assert_eq!(
            config.dangling_default_harness(),
            None,
            "falling back to a harness nobody configured is not a name the user got wrong"
        );
    }

    /// Reported, so the loader can warn — and reported *only* when the user
    /// named something, which is the distinction that keeps the warning
    /// meaningful.
    #[test]
    fn a_default_harness_naming_nothing_is_reported_as_dangling() {
        let config = Config {
            defaults: Defaults { harness: Some("typo".to_owned()), ..Defaults::default() },
            harness: vec![harness(DEFAULT_HARNESS_NAME)],
            ..Config::default()
        };
        assert!(config.default_harness().is_none(), "a dangling name does not fall back");
        assert_eq!(config.dangling_default_harness(), Some("typo"));
    }

    // ---- the scrollback limits ----

    /// Two caps and the byte one is the bound. Ten mebibytes per pane is a
    /// figure a daemon can hold a dozen of; the row cap is left high because it
    /// is only a backstop against a pathological row count.
    #[test]
    fn scrollback_is_capped_in_bytes_as_well_as_rows_by_default() {
        let ui = UiConfig::default();
        assert_eq!(ui.scrollback_bytes_max, Bytes(10 * 1024 * 1024));
        assert_eq!(ui.scrollback_lines, 50_000);
        ui.validate().expect("the defaults are valid");
        assert!(ui.warnings().is_empty(), "and unremarkable");
    }

    #[test]
    fn a_byte_budget_parses_in_the_units_the_rest_of_the_schema_uses() {
        let c: Config =
            toml::from_str("[ui]\nscrollback_bytes_max = \"512kB\"\n").expect("the key must parse");
        assert_eq!(c.ui.scrollback_bytes_max, Bytes(512_000));
        c.ui.validate().expect("valid");
    }

    /// Zero is refused rather than clamped: the grid keeps one row whatever the
    /// budget says, so accepting zero would be accepting a lie.
    #[test]
    fn a_scrollback_limit_of_zero_is_refused_with_the_key_named() {
        for (toml_src, key) in [
            ("[ui]\nscrollback_lines = 0\n", "ui.scrollback_lines"),
            ("[ui]\nscrollback_bytes_max = 0\n", "ui.scrollback_bytes_max"),
        ] {
            let c: Config = toml::from_str(toml_src).expect("parses");
            let e = c.ui.validate().expect_err(key);
            assert!(e.starts_with(key), "{e:?} should name {key}");
        }
    }

    /// A budget this small makes the row cap unreachable, which is a thing the
    /// user may not have meant — but it is honoured, not refused.
    #[test]
    fn a_byte_budget_that_makes_the_row_cap_unreachable_is_warned_about() {
        let ui = UiConfig { scrollback_bytes_max: Bytes(8 * 1024), ..UiConfig::default() };
        ui.validate().expect("a small budget is still valid");
        let w = ui.warnings();
        assert_eq!(w.len(), 1, "{w:?}");
        assert!(w[0].contains("scrollback_bytes_max"), "{w:?}");
    }

    // ---- the run's resource bounds ----

    /// Absent is a value here, not a missing default: artmd tells a bound
    /// somebody asked for from the floor artm applies on its own, and it can
    /// only do that if "nobody asked" is representable.
    #[test]
    fn no_resource_bound_is_configured_by_default_and_that_is_detectable() {
        let c = RunConfig::default();
        assert_eq!(
            (c.memory_max, c.memory_swap_max, c.pids_max, c.cpu_percent),
            (None, None, None, None)
        );
        assert!(!c.has_explicit_bounds(), "nobody asked for anything");
    }

    #[test]
    fn a_configured_bound_parses_in_the_units_the_rest_of_the_schema_uses() {
        let c: Config =
            toml::from_str("[run]\nmemory_max = \"4GiB\"\npids_max = 512\ncpu_percent = 400\n")
                .expect("the keys must parse");
        assert_eq!(c.run.memory_max, Some(Bytes(4 * 1024 * 1024 * 1024)));
        assert_eq!(c.run.pids_max, Some(512));
        assert_eq!(c.run.cpu_percent, Some(400));
        assert!(c.run.has_explicit_bounds());
        c.run.validate().expect("a sane bound is valid");
    }

    /// Each of these would stop the run it was meant to bound, which is a
    /// configuration mistake rather than a policy.
    #[test]
    fn a_bound_that_would_stop_every_run_is_refused_with_the_key_named() {
        for (toml_src, key) in [
            ("[run]\npids_max = 0\n", "run.pids_max"),
            ("[run]\ncpu_percent = 0\n", "run.cpu_percent"),
            ("[run]\nmemory_max = 0\n", "run.memory_max"),
        ] {
            let c: Config = toml::from_str(toml_src).expect("it parses");
            let e = c.run.validate().expect_err(key);
            assert!(e.contains(key), "{e}");
        }
    }

    /// A swap bound with nothing to thrash against pushes the pressure onto the
    /// rest of the machine, which is a warning rather than a refusal: it is a
    /// strange thing to ask for and not a broken one.
    #[test]
    fn a_swap_bound_with_no_memory_bound_is_warned_about() {
        let c = RunConfig { memory_swap_max: Some(Bytes(0)), ..RunConfig::default() };
        let warnings = c.warnings();
        assert!(warnings.iter().any(|w| w.contains("run.memory_swap_max")), "{warnings:?}");
        let both = RunConfig { memory_max: Some(Bytes(1 << 30)), ..c };
        assert!(
            !both.warnings().iter().any(|w| w.contains("run.memory_swap_max")),
            "with a memory bound it is the ordinary case"
        );
    }

    #[test]
    fn durations_accept_units_and_bare_milliseconds() {
        assert_eq!(Millis::parse("250ms").unwrap().0, 250);
        assert_eq!(Millis::parse("3s").unwrap().0, 3_000);
        assert_eq!(Millis::parse("5m").unwrap().0, 300_000);
        assert_eq!(Millis::parse("2h").unwrap().0, 7_200_000);
        assert_eq!(Millis::parse("7d").unwrap().0, 604_800_000);
        assert_eq!(Millis::parse("1500").unwrap().0, 1500, "a bare number is milliseconds");
        assert_eq!(Millis::parse("2.5s").unwrap().0, 2500, "fractions are allowed");
        assert!(Millis::parse("never").unwrap().is_never());
        assert!(Millis::parse("soon").is_err());
        assert!(Millis::parse("-5s").is_err(), "a negative duration is meaningless");
    }

    #[test]
    fn sizes_accept_binary_and_decimal_units() {
        assert_eq!(Bytes::parse("64MiB").unwrap().0, 64 * 1024 * 1024);
        assert_eq!(Bytes::parse("1GiB").unwrap().0, 1024 * 1024 * 1024);
        assert_eq!(Bytes::parse("1MB").unwrap().0, 1_000_000);
        assert_eq!(Bytes::parse("512").unwrap().0, 512);
        assert!(Bytes::parse("huge").is_err());
    }

    #[test]
    fn an_empty_config_is_valid_and_fully_defaulted() {
        let c: Config = toml::from_str("").expect("an empty config must parse");
        assert_eq!(c, Config::default());
        assert_eq!(c.schema_version, SCHEMA_VERSION);
        assert_eq!(c.ui.mouse, MouseMode::Auto);
        assert_eq!(c.shell.stdin_grace.0, 10_000);
        assert_eq!(c.keymap.mode_switch, "<C-Space>");
        // The one-shot prefix is on, and it is the mode switch: one tap opens a
        // chord against the leader bindings, two is the sticky switch. It was
        // empty until ADR-0007's amendment, for a reason that was about `<C-b>`
        // rather than about prefixes.
        assert_eq!(c.keymap.prefix, c.keymap.mode_switch);
    }

    /// Defaults that encode a deliberate decision, pinned so they cannot drift.
    #[test]
    fn safety_defaults_are_conservative() {
        let c = Config::default();
        assert_eq!(c.sandbox.profile, SandboxProfile::Bubblewrap, "a run is sandboxed by default");
        assert!(!c.sandbox.network, "a model with a shell and a network is a different risk");
        assert!(c.worktree.prune_requires_confirm);
        assert!(!c.worktree.include_adopted_in_prune, "adopted worktrees are never auto-pruned");
        assert!(
            !c.worktree.delete_branch_on_remove,
            "removing a worktree must not delete a branch"
        );
        assert!(c.daemon.idle_shutdown.is_never(), "the daemon must outlive clients by default");
        assert_eq!(c.daemon.on_exit, DaemonExitPolicy::Keep);
        assert!(!c.run.max_wall.is_never(), "an unbounded run is an unbounded bill");
        assert!(c.run.max_tokens > 0);
    }

    #[test]
    fn an_unknown_key_is_an_error_rather_than_being_ignored() {
        let err = toml::from_str::<Config>("[ui]\nmuose = \"off\"\n").unwrap_err();
        assert!(err.to_string().contains("muose") || err.to_string().contains("unknown"));
    }

    /// The whole point of the rework: a config written for the old world must
    /// not quietly half-apply.
    #[test]
    fn a_pre_pivot_section_is_no_longer_a_key_this_build_accepts() {
        for text in [
            "[harness.claude]\ncommand = \"claude\"\n",
            "[[cache.rule]]\nclass = \"target\"\n",
            "[mcp]\nmax_restarts = 1\n",
            "[monitor]\nidle_after = \"2s\"\n",
        ] {
            assert!(
                toml::from_str::<Config>(text).is_err(),
                "{text:?} describes code that no longer exists and must be refused"
            );
        }
    }

    // ------------------------------------------------------------ provider

    #[test]
    fn a_full_provider_block_parses() {
        let p: ProviderConfig = toml::from_str(
            r#"
kind = "anthropic"
model = "claude-opus-5-5"
max_tokens = 4096
effort = "max"

[credential]
kind = "env"
var = "ANTHROPIC_API_KEY"

[system_prompt]
kind = "append"
text = "This repository is a cargo workspace."

[retry]
max_attempts = 6
initial_backoff = "250ms"
request_timeout = "90s"
"#,
        )
        .expect("the worked example must parse");
        assert_eq!(p.model, "claude-opus-5-5");
        assert_eq!(p.credential, CredentialSource::Env { var: "ANTHROPIC_API_KEY".into() });
        assert_eq!(p.retry.max_attempts, 6);
        assert_eq!(p.retry.request_timeout.0, 90_000);
        p.validate().expect("valid");
        assert!(p.warnings().is_empty(), "a current model should not warn");
    }

    /// The structural half of the credential rule: there is no variant that
    /// holds a secret, so no file — trusted or not — can contain one.
    #[test]
    fn a_provider_credential_cannot_be_written_as_a_literal_in_any_config_file() {
        for text in [
            r#"kind = "literal"
value = "sk-ant-secret""#,
            r#"kind = "env"
var = "A"
value = "sk-ant-secret""#,
            r#"api_key = "sk-ant-secret""#,
        ] {
            assert!(
                toml::from_str::<CredentialSource>(text).is_err(),
                "a literal secret must be unrepresentable, not merely discouraged: {text:?}"
            );
        }
        assert!(
            toml::from_str::<ProviderConfig>("api_key = \"sk-ant-secret\"\n").is_err(),
            "nor may it hide at the provider level"
        );
    }

    #[test]
    fn every_credential_source_names_where_it_reads_from_and_never_the_secret() {
        for (text, needle) in [
            (
                r#"kind = "env"
var = "ANTHROPIC_API_KEY""#,
                "ANTHROPIC_API_KEY",
            ),
            (
                r#"kind = "file"
path = "/home/u/.secrets/anthropic""#,
                ".secrets/anthropic",
            ),
            (
                r#"kind = "command"
run = ["pass", "show", "anthropic"]"#,
                "pass",
            ),
        ] {
            let c: CredentialSource = toml::from_str(text).expect("should parse");
            assert!(c.describe().contains(needle), "{}", c.describe());
            c.validate().expect("valid");
        }
    }

    #[test]
    fn an_empty_credential_reference_is_refused_rather_than_resolved_to_nothing() {
        assert!(CredentialSource::Env { var: String::new() }.validate().is_err());
        assert!(CredentialSource::Command { run: Vec::new() }.validate().is_err());
    }

    #[test]
    fn an_unknown_model_is_a_warning_because_the_provider_outlives_this_list() {
        let p = ProviderConfig { model: "claude-opus-9-9".into(), ..ProviderConfig::default() };
        p.validate().expect("an unrecognised model is not a load failure");
        let w = p.warnings();
        assert_eq!(w.len(), 1, "{w:?}");
        assert!(w[0].contains("claude-opus-5-5"), "the message must name what it does know: {w:?}");
    }

    #[test]
    fn a_nonsensical_provider_block_is_refused_naming_the_key() {
        let cases = [
            ProviderConfig { model: "  ".into(), ..ProviderConfig::default() },
            ProviderConfig { max_tokens: 0, ..ProviderConfig::default() },
            ProviderConfig { max_tokens: 0, ..ProviderConfig::default() },
        ];
        for c in cases {
            let e = c.validate().expect_err("should be refused");
            assert!(e.starts_with("provider."), "the message must name the key: {e}");
        }
    }

    /// A kind with no backend behind it must be refused at load, not ignored.
    ///
    /// This is the regression test for a configuration that was accepted and
    /// then quietly overridden: `launch.rs` built an `AnthropicProvider`
    /// whatever `kind` said, so `openai-compatible` sent Anthropic-shaped
    /// requests to the user's endpoint and `mock` made real calls. Both now
    /// fail before a daemon starts, and both messages say what to do instead.
    #[test]
    fn a_provider_kind_this_build_cannot_serve_is_refused_with_what_to_do_instead() {
        // `mock` is the only kind left with no backend, and it is refused for a
        // sharper reason than being unbuilt: a configuration that reads as a
        // dry run while making live calls is the one failure here that costs
        // money.
        let c = ProviderConfig {
            kind: ProviderKind::Mock,
            base_url: Some("https://example.invalid/v1".into()),
            ..ProviderConfig::default()
        };
        let e = c.validate().expect_err("mock must be refused");
        assert!(e.starts_with("provider.kind"), "the message must name the key: {e}");
        assert!(e.contains("--no-runs"), "the message must say what to do instead: {e}");
        assert!(!ProviderKind::Mock.is_implemented());

        assert!(ProviderKind::Anthropic.is_implemented());
        assert!(ProviderKind::OpenAiCompatible.is_implemented(), "there is a backend now");
        assert!(ProviderConfig::default().validate().is_ok(), "and the default must still load");
    }

    /// The one thing an OpenAI-compatible provider cannot be given a default
    /// for, checked at load rather than discovered as a connection refused.
    #[test]
    fn an_openai_provider_must_be_pointed_at_an_endpoint() {
        let bare = ProviderConfig {
            kind: ProviderKind::OpenAiCompatible,
            model: "gpt-5".into(),
            ..ProviderConfig::default()
        };
        let e = bare.validate().expect_err("there is no default endpoint");
        assert!(e.contains("base_url"), "{e}");
        assert!(e.contains("nobody chose"), "it must say why there is no default: {e}");

        // Either key satisfies it.
        let with_url =
            ProviderConfig { base_url: Some("http://localhost:8080/v1".into()), ..bare.clone() };
        assert!(with_url.validate().is_ok(), "an explicit endpoint is enough");
        let with_vendor = ProviderConfig { vendor: Some("groq".into()), ..bare };
        assert!(with_vendor.validate().is_ok(), "so is a vendor, which carries one");
    }

    // ------------------------------------------------------------ sandbox

    #[test]
    fn a_full_sandbox_block_parses() {
        let s: SandboxConfig = toml::from_str(
            r#"
profile = "bubblewrap"
network = false
bind_ro = ["/usr/share/zoneinfo"]
bind_rw = ["/var/tmp/shared-target"]
mask = ["/home/u/.cargo/credentials.toml"]
env_allow = ["PATH", "HOME", "TERM"]
env_set = { CARGO_TERM_COLOR = "never" }
"#,
        )
        .expect("the worked example must parse");
        assert_eq!(s.profile, SandboxProfile::Bubblewrap);
        assert_eq!(s.bind_rw, vec!["/var/tmp/shared-target".to_owned()]);
        assert_eq!(s.env_set["CARGO_TERM_COLOR"], "never");
        s.validate().expect("valid");
    }

    #[test]
    fn a_sandbox_bind_that_would_expose_the_home_directory_is_refused() {
        for path in ["~", "$HOME", "${HOME}", "/home/u", "/home/u/", "/", "/root"] {
            assert_eq!(
                forbidden_bind(path),
                Some("sandbox.bind.home_or_root"),
                "{path:?} is the whole home directory"
            );
        }
        let s = SandboxConfig { bind_rw: vec!["$HOME".into()], ..SandboxConfig::default() };
        let e = s.validate().expect_err("refused");
        assert!(e.contains("bind_rw"), "{e}");
        assert!(e.contains("sandbox.bind.home_or_root"), "a refusal names its rule: {e}");
    }

    #[test]
    fn a_sandbox_bind_that_would_expose_a_credential_path_is_refused() {
        for path in [
            "~/.ssh",
            "$HOME/.ssh/id_ed25519",
            "/home/u/.aws/credentials",
            "/home/u/.gnupg",
            "~/.config/gh",
            "~/.config/artm",
            "~/.local/state/artm",
            "/home/u/.netrc",
        ] {
            assert_eq!(
                forbidden_bind(path),
                Some("sandbox.bind.credential_path"),
                "{path:?} is a credential path"
            );
        }
    }

    #[test]
    fn an_ordinary_sandbox_bind_is_allowed() {
        for path in [
            "/usr/share/zoneinfo",
            "/var/tmp/shared-target",
            "${worktree}",
            "/home/u/src/project",
            "/nix/store",
        ] {
            assert_eq!(forbidden_bind(path), None, "{path:?} is harmless");
        }
    }

    #[test]
    fn every_offending_bind_is_reported_at_once_rather_than_one_per_load() {
        let s = SandboxConfig {
            bind_ro: vec!["~/.ssh".into()],
            bind_rw: vec!["$HOME".into(), "/home/u/.aws".into()],
            ..SandboxConfig::default()
        };
        let e = s.validate().expect_err("refused");
        assert_eq!(e.matches("refused by").count(), 3, "all three, not just the first: {e}");
    }

    #[test]
    fn turning_the_sandbox_off_warns_in_plain_language() {
        let s = SandboxConfig { profile: SandboxProfile::None, ..SandboxConfig::default() };
        let w = s.warnings();
        assert!(w.iter().any(|m| m.contains("whole machine")), "{w:?}");
        let s = SandboxConfig { network: true, ..SandboxConfig::default() };
        assert!(s.warnings().iter().any(|m| m.contains("network")));
    }

    // ------------------------------------------------------------ shell / run

    #[test]
    fn a_full_shell_block_parses() {
        let s: ShellConfig = toml::from_str(
            r#"
turn_deadline = "5m"
stdin_grace = "8s"
interrupt_max = "term"

[budget]
head_bytes = "8KiB"
tail_bytes = "32KiB"
max_lines = 800

[jobs]
max_detached = 2
max_lifetime = "10m"

[lease]
human_may_take = true
idle_release = "2m"
"#,
        )
        .expect("the worked example must parse");
        assert_eq!(s.turn_deadline.0, 300_000);
        assert_eq!(s.interrupt_max, InterruptMax::Term);
        assert_eq!(s.budget.tail_bytes.0, 32 * 1024);
        assert_eq!(s.jobs.max_detached, 2);
        assert_eq!(s.lease.idle_release.0, 120_000);
        s.validate().expect("valid");
    }

    #[test]
    fn the_default_budget_is_tail_weighted_because_the_failure_is_at_the_end() {
        let b = BudgetConfig::default();
        assert_eq!(b.tail_bytes.0, b.head_bytes.0 * 3);
        b.validate().expect("the default budget is valid");
    }

    #[test]
    fn a_budget_that_shows_the_model_nothing_is_refused() {
        let b = BudgetConfig { head_bytes: Bytes(0), tail_bytes: Bytes(0), ..Default::default() };
        assert!(b.validate().is_err());
        let b = BudgetConfig { max_lines: 2, ..Default::default() };
        assert!(b.validate().unwrap_err().contains("max_lines"));
    }

    #[test]
    fn the_interrupt_ladder_stops_at_kill_by_default_and_can_be_capped_lower() {
        assert_eq!(InterruptMax::default(), InterruptMax::Kill);
        assert!(InterruptMax::Int < InterruptMax::Quit);
        assert!(InterruptMax::Quit < InterruptMax::Term);
        assert!(InterruptMax::Term < InterruptMax::Kill);
    }

    #[test]
    fn a_fixed_working_directory_without_a_path_is_refused() {
        let r = RunConfig { cwd: CwdPolicy::Fixed, cwd_fixed: None, ..RunConfig::default() };
        assert!(r.validate().unwrap_err().contains("cwd_fixed"));
        let r = RunConfig {
            cwd: CwdPolicy::Fixed,
            cwd_fixed: Some("/srv/build".into()),
            ..RunConfig::default()
        };
        r.validate().expect("valid with a path");
    }

    #[test]
    fn a_run_with_no_ceiling_at_all_is_refused_rather_than_looping_forever() {
        for r in [
            RunConfig { max_concurrent: 0, ..RunConfig::default() },
            RunConfig { max_turns: 0, ..RunConfig::default() },
            RunConfig { max_tokens: 0, ..RunConfig::default() },
        ] {
            assert!(r.validate().unwrap_err().starts_with("run."));
        }
        let r = RunConfig { max_wall: Millis::NEVER, ..RunConfig::default() };
        assert!(r.warnings().iter().any(|w| w.contains("never")), "and \"never\" at least warns");
    }

    // ------------------------------------------------------------ hooks

    #[test]
    fn a_hook_on_a_point_artm_never_reaches_fails_at_load_time_naming_the_points() {
        let h = HookSpec {
            on: "run.pre_spawn".into(),
            run: vec!["true".into()],
            ..HookSpec::default()
        };
        let e = h.validate().expect_err("an inert hook is worse than a refused one");
        assert!(e.contains("run.pre_spawn"), "{e}");
        assert!(e.contains("worktree.post_create"), "the message must list what it knows: {e}");
    }

    #[test]
    fn a_hook_with_no_command_is_refused() {
        let h = HookSpec { on: "run.pre_start".into(), ..HookSpec::default() };
        assert!(h.validate().unwrap_err().contains("no command"));
    }

    #[test]
    fn every_hook_point_is_namespaced_so_the_owner_of_each_is_obvious() {
        for point in HOOK_POINTS {
            let (ns, rest) = point.split_once('.').expect("every point is <subject>.<moment>");
            assert!(["run", "worktree", "session", "daemon"].contains(&ns), "{point} has no owner");
            assert!(!rest.is_empty());
        }
    }

    #[test]
    fn passthrough_defaults_protect_the_keys_a_pane_program_owns() {
        let p = PassthroughConfig::default();
        for key in ["<Esc>", "<C-c>", "<S-Tab>", "<C-r>"] {
            assert!(
                p.always.contains(&key.to_owned()),
                "{key} must never be stolen in insert mode"
            );
        }
        assert!(p.respect_pane_reserve);
    }

    #[test]
    fn agent_programs_adds_every_harness_once_by_basename() {
        let mut c = Config::default();
        c.harness.push(HarnessSpec {
            name: "mine".into(),
            command: vec!["/opt/bin/my-agent".into(), "--flag".into()],
            ..HarnessSpec::default()
        });
        c.harness.push(HarnessSpec {
            name: "claude-here".into(),
            command: vec!["claude".into()],
            ..HarnessSpec::default()
        });
        let names = c.agent_programs();
        assert!(names.contains(&"claude".to_owned()));
        assert!(names.contains(&"lumo".to_owned()));
        assert!(names.contains(&"my-agent".to_owned()), "{names:?}");
        assert_eq!(names.iter().filter(|n| *n == "claude").count(), 1, "{names:?}");

        c.defaults.detect_agents.clear();
        assert_eq!(c.agent_programs(), vec!["my-agent".to_owned(), "claude".to_owned()]);
    }
}
