//! The typed configuration.
//!
//! Every field has a default, so a layer may be partial and an empty config file
//! is valid. `#[serde(deny_unknown_fields)]` is deliberate: a typo'd key should be
//! an error with a line number, not a setting that silently does nothing.

use std::collections::BTreeMap;
use std::path::PathBuf;

use artm_core::TaskState;
use serde::{Deserialize, Serialize};

/// A duration written as `"30m"`, `"1500ms"`, `"2h"`.
///
/// Stored in milliseconds. A plain integer is read as milliseconds too, so
/// `idle_after_ms = 2500` and `idle_after = "2.5s"` both work.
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
    pub include: Vec<String>,
    pub daemon: DaemonConfig,
    pub ui: UiConfig,
    pub defaults: Defaults,
    pub worktree: WorktreeConfig,
    pub cache: CacheConfig,
    pub monitor: MonitorConfig,
    pub notify: NotifyConfig,
    pub mcp: McpConfig,
    pub keymap: KeymapConfig,
    /// Harnesses, by id. Normally supplied by `harnesses/*.toml`.
    pub harness: BTreeMap<String, HarnessSpec>,
    /// MCP servers, by id.
    pub server: BTreeMap<String, McpServerSpec>,
    pub hook: Vec<HookSpec>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            schema_version: 1,
            include: Vec::new(),
            daemon: DaemonConfig::default(),
            ui: UiConfig::default(),
            defaults: Defaults::default(),
            worktree: WorktreeConfig::default(),
            cache: CacheConfig::default(),
            monitor: MonitorConfig::default(),
            notify: NotifyConfig::default(),
            mcp: McpConfig::default(),
            keymap: KeymapConfig::default(),
            harness: BTreeMap::new(),
            server: BTreeMap::new(),
            hook: Vec::new(),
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
    /// whole point is that agents outlive clients.
    pub idle_shutdown: Millis,
    pub log_level: String,
    pub log_file: Option<PathBuf>,
    pub watch_config: bool,
    /// What happens to running agents when the daemon exits.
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
    /// artm interprets the mouse (select pane, resize borders).
    Artm,
    /// The pane's child gets the mouse. The default: a TUI inside a pane needs it
    /// more than artm does.
    #[default]
    Passthrough,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct UiConfig {
    pub mouse: MouseMode,
    pub scrollback_lines: usize,
    pub scrollback_bytes_max: Bytes,
    pub pane_border: String,
    pub pane_title: String,
    pub status_position: String,
    pub status_left: String,
    pub status_center: String,
    pub status_right: String,
    pub status_interval: Millis,
    pub true_color: bool,
    /// Milliseconds between frames. Floored at 8 ms by the daemon.
    pub frame_interval: Millis,
}

impl Default for UiConfig {
    fn default() -> Self {
        Self {
            mouse: MouseMode::Passthrough,
            scrollback_lines: 50_000,
            scrollback_bytes_max: Bytes(64 * 1024 * 1024),
            pane_border: "single".into(),
            pane_title: "{index}:{title}{state}".into(),
            status_position: "bottom".into(),
            status_left: "{mode} {workspace}/{session}".into(),
            status_center: "{tabs}".into(),
            status_right: "{agents} {worktree}{dirty} {time:%H:%M}".into(),
            status_interval: Millis(1000),
            true_color: true,
            frame_interval: Millis(16),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Defaults {
    pub shell: Option<String>,
    /// The harness `<leader>g` spawns.
    pub harness: Option<String>,
    pub layout: Option<String>,
    pub session_name_template: String,
}

impl Default for Defaults {
    fn default() -> Self {
        Self {
            shell: None,
            harness: None,
            layout: None,
            session_name_template: "${branch}".into(),
        }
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
    /// Destructive worktree operations confirm by default. See the removal rules
    /// in `docs/spec/13-worktrees.md`.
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

/// How much authority artm has over a cache directory.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CacheTier {
    /// artm created it or the user registered it; GC may remove it under rails.
    Managed,
    /// Discovered inside a workspace; GC only with an explicit per-path yes.
    #[default]
    Observed,
    /// Outside any workspace, or agent memory. Reported, never deleted.
    Reported,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CacheScope {
    #[default]
    Worktree,
    Shared,
    Harness,
}

/// How a cache is shared between worktrees.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ShareStrategy {
    None,
    /// Point the tool at a shared store with an environment variable. The
    /// preferred strategy by a wide margin: the tool keeps its own locking,
    /// nothing on the filesystem is tricked, and unsetting the variable undoes it.
    EnvRedirect { var: String, store: String },
    /// Whole-directory symlink. Discouraged; breaks tools that rename across the
    /// link. Requires `allow_unsafe_share`.
    Symlink { target: PathBuf },
    /// Seed from a donor with `FICLONE`. Safe, filesystem permitting.
    Reflink,
    /// Seed from a donor with hardlinks. Corrupts the donor if the tool writes in
    /// place; requires `allow_unsafe_share`.
    Hardlink,
}

impl ShareStrategy {
    /// Whether this needs `cache.allow_unsafe_share`.
    #[must_use]
    pub const fn is_unsafe(&self) -> bool {
        matches!(self, Self::Symlink { .. } | Self::Hardlink)
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct CacheGcRule {
    pub min_age: Millis,
    pub min_size: Bytes,
    /// Keep this many of the most recently used instances of the class.
    pub keep_last: u32,
}

impl Default for CacheGcRule {
    fn default() -> Self {
        Self { min_age: Millis(14 * 86_400_000), min_size: Bytes(100 * 1024 * 1024), keep_last: 1 }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct CacheRule {
    pub class: String,
    /// `dir:<name>` or `env:<VAR>`.
    #[serde(rename = "match")]
    pub matcher: String,
    /// A sibling that must exist for a match to count, e.g. `file:../Cargo.toml`.
    /// Without it, any directory called `target` would be a candidate.
    pub marker: Option<String>,
    pub scope: CacheScope,
    pub tier: CacheTier,
    pub share: Option<ShareStrategy>,
    pub gc: CacheGcRule,
}

impl Default for CacheRule {
    fn default() -> Self {
        Self {
            class: String::new(),
            matcher: String::new(),
            marker: None,
            scope: CacheScope::Worktree,
            tier: CacheTier::Observed,
            share: None,
            gc: CacheGcRule::default(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct CacheConfig {
    pub root: Option<PathBuf>,
    pub scan_interval: Millis,
    pub scan_depth: u32,
    /// Run GC automatically. Off: artm proposes, the user decides.
    pub autogc: bool,
    pub max_total: Bytes,
    pub min_free_pct: u8,
    pub trash_ttl: Millis,
    /// Permit hardlink and symlink sharing, which can corrupt a donor tree.
    pub allow_unsafe_share: bool,
    pub exclude: Vec<String>,
    pub rule: Vec<CacheRule>,
}

impl Default for CacheConfig {
    fn default() -> Self {
        Self {
            root: None,
            scan_interval: Millis(30 * 60_000),
            scan_depth: 4,
            autogc: false,
            max_total: Bytes(80 * 1024 * 1024 * 1024),
            min_free_pct: 10,
            trash_ttl: Millis(48 * 3_600_000),
            allow_unsafe_share: false,
            exclude: vec!["**/.git/**".into(), "**/.direnv/**".into()],
            rule: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct MonitorConfig {
    pub tick: Millis,
    pub screen_coalesce: Millis,
    /// Quiet for this long means `Idle`, unless CPU says otherwise.
    pub idle_after: Millis,
    /// Was working and quiet for this long means `Stalled`.
    pub stalled_after: Millis,
    /// Quiet but above this CPU share stays `Working`. This is what stops a long
    /// tool call from looking dead.
    pub cpu_working_pct: f32,
    /// A transition must hold this long before committing, except for high-urgency
    /// and terminal transitions.
    pub debounce: Millis,
    pub flap_window: Millis,
    /// More than this many transitions in `flap_window` latches `Unknown`.
    pub flap_max_transitions: u32,
    /// `Idle` is suppressed for this long after launch.
    pub start_grace: Millis,
    pub sample_io: bool,
    pub transcript_max: Bytes,
    pub runs_retain: Millis,
    pub runs_retain_count: u32,
}

impl Default for MonitorConfig {
    fn default() -> Self {
        Self {
            tick: Millis(1000),
            screen_coalesce: Millis(50),
            idle_after: Millis(2500),
            stalled_after: Millis(900_000),
            cpu_working_pct: 15.0,
            debounce: Millis(400),
            flap_window: Millis(10_000),
            flap_max_transitions: 6,
            start_grace: Millis(3000),
            sample_io: false,
            transcript_max: Bytes(16 * 1024 * 1024),
            runs_retain: Millis(14 * 86_400_000),
            runs_retain_count: 200,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct NotifyConfig {
    pub on: Vec<TaskState>,
    /// Argv template. A command rather than a D-Bus dependency, so artm stays
    /// nimble and works under any notification daemon or none.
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
            body: "${harness} ${label} (${duration})".into(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct McpConfig {
    pub start_shared_on_demand: bool,
    pub health_interval: Millis,
    pub restart_backoff: Vec<Millis>,
    pub max_restarts: u32,
}

impl Default for McpConfig {
    fn default() -> Self {
        Self {
            start_shared_on_demand: true,
            health_interval: Millis(10_000),
            restart_backoff: vec![Millis(1000), Millis(5000), Millis(30_000)],
            max_restarts: 5,
        }
    }
}

// ---------------------------------------------------------------- harnesses

/// Where a harness's process should run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CwdPolicy {
    Session,
    Workspace,
    /// The session's worktree. The default, since that is the point of worktrees.
    #[default]
    Worktree,
    Fixed,
}

/// How rendered MCP config reaches the agent.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum DeliverKind {
    /// Write to a file, then announce where it is.
    File { path: String, mode: Option<String> },
    /// Put the rendered bytes in an environment variable.
    Env { name: String },
    /// Pass as one CLI flag value.
    Flag { flag: String },
    /// Repeat a flag once per selected server.
    FlagPerServer { flag: String },
    /// Write to the child's stdin before handing over the PTY.
    Stdin,
}

/// How the agent is told where its MCP config went.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Announce {
    /// A conventional path the agent already looks at.
    #[default]
    None,
    Flag { flag: String, value: String },
    FlagEq { flag: String, value: String },
    Env { name: String, value: String },
    Arg { value: String },
}

/// How selected MCP servers become bytes.
///
/// Splitting *render* from *deliver* is what lets artm support any agent CLI
/// without hardcoding vendors: every real one is some combination of the two.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct RenderSpec {
    pub name: String,
    /// Wraps `${servers}`.
    pub template: String,
    /// Per-server fragment for stdio transports.
    pub server_stdio: String,
    /// Per-server fragment for http transports.
    pub server_http: String,
    pub separator: String,
}

impl Default for RenderSpec {
    fn default() -> Self {
        Self {
            name: "default".into(),
            template: "${servers}".into(),
            server_stdio: String::new(),
            server_http: String::new(),
            separator: ",".into(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
// No `deny_unknown_fields`: serde cannot combine it with `flatten`, and the
// flattened `DeliverKind` is what carries `kind` and its per-kind fields.
#[serde(default)]
pub struct DeliverSpec {
    /// Which [`RenderSpec`] to use.
    pub render: String,
    #[serde(flatten)]
    pub kind: DeliverKind,
    pub announce: Announce,
}

impl Default for DeliverSpec {
    fn default() -> Self {
        Self {
            render: "default".into(),
            kind: DeliverKind::Env { name: "MCP_SERVERS".into() },
            announce: Announce::None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct HarnessMcp {
    /// Server ids, `tag:<t>`, `*`, or `!<id>` to subtract.
    pub wants: Vec<String>,
    /// Missing any of these refuses the launch rather than starting a crippled
    /// agent.
    pub required: Vec<String>,
    pub render: Vec<RenderSpec>,
    pub deliver: Vec<DeliverSpec>,
}

/// One state-detection rule. Explicitly heuristic.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct StateRule {
    pub name: String,
    pub priority: i32,
    pub state: TaskState,
    /// Matched against the rendered screen tail, not raw bytes.
    pub when_regex: Option<String>,
    /// Named groups `current`, `total`, `text`.
    pub progress_regex: Option<String>,
    pub urgency: artm_core::Urgency,
    /// Set false in a higher layer to disable an inherited rule without
    /// restating the set.
    pub enabled: bool,
}

impl Default for StateRule {
    fn default() -> Self {
        Self {
            name: String::new(),
            priority: 0,
            state: TaskState::Unknown,
            when_regex: None,
            progress_regex: None,
            urgency: artm_core::Urgency::Low,
            enabled: true,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct StateSpec {
    pub idle_after: Option<Millis>,
    pub stalled_after: Option<Millis>,
    /// How many lines of rendered tail the rules see.
    pub scan_tail_lines: usize,
    /// Start from no inherited rules.
    pub clear_rules: bool,
    pub rule: Vec<StateRule>,
}

impl Default for StateSpec {
    fn default() -> Self {
        Self {
            idle_after: None,
            stalled_after: None,
            scan_tail_lines: 40,
            clear_rules: false,
            rule: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ExitClassify {
    pub name: String,
    pub when_regex: String,
    pub outcome: artm_core::OutcomeClass,
}

impl Default for ExitClassify {
    fn default() -> Self {
        Self {
            name: String::new(),
            when_regex: String::new(),
            outcome: artm_core::OutcomeClass::Failure,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HoldPane {
    Always,
    #[default]
    Never,
    /// Keep the pane so the user can read why it failed.
    OnFailure,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ExitSpec {
    pub success_codes: Vec<i32>,
    /// Codes meaning the user interrupted it; 130 is `SIGINT` via Ctrl-C.
    pub abort_codes: Vec<i32>,
    pub classify: Vec<ExitClassify>,
    pub hold_pane: HoldPane,
    /// Soft finish for REPL harnesses that never exit. New output can revive
    /// them to `Working`.
    pub finished_regex: Option<String>,
}

impl Default for ExitSpec {
    fn default() -> Self {
        Self {
            success_codes: vec![0],
            abort_codes: vec![130],
            classify: Vec::new(),
            hold_pane: HoldPane::OnFailure,
            finished_regex: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct InputProfile {
    /// Keys artm must never consume while this pane is focused, even in a mode
    /// that would otherwise bind them.
    pub reserve: Vec<String>,
    pub paste: String,
    pub submit: String,
}

impl Default for InputProfile {
    fn default() -> Self {
        Self { reserve: Vec::new(), paste: "bracketed".into(), submit: "<CR>".into() }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum RestartPolicy {
    #[default]
    Never,
    OnCrash,
    Always,
}

/// How to launch and understand one agent CLI.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct HarnessSpec {
    pub display: String,
    pub command: String,
    /// Templated; see `docs/spec/10-harness.md` for the variable set.
    pub args: Vec<String>,
    pub env: BTreeMap<String, String>,
    pub cwd_policy: CwdPolicy,
    pub cwd_fixed: Option<PathBuf>,
    pub restart: RestartPolicy,
    /// Graceful stop. Usually `SIGINT`, because agent CLIs read it as "stop what
    /// you are doing" rather than "die".
    pub kill_signal: String,
    pub kill_grace: Millis,
    /// Transports this harness understands; servers using others are skipped with
    /// a warning rather than silently handed something unusable.
    pub supports_transports: Vec<String>,
    pub mcp: HarnessMcp,
    pub state: StateSpec,
    pub exit: ExitSpec,
    pub input: InputProfile,
}

impl Default for HarnessSpec {
    fn default() -> Self {
        Self {
            display: String::new(),
            command: String::new(),
            args: Vec::new(),
            env: BTreeMap::new(),
            cwd_policy: CwdPolicy::Worktree,
            cwd_fixed: None,
            restart: RestartPolicy::Never,
            kill_signal: "SIGINT".into(),
            kill_grace: Millis(3000),
            supports_transports: vec!["stdio".into()],
            mcp: HarnessMcp::default(),
            state: StateSpec::default(),
            exit: ExitSpec::default(),
            input: InputProfile::default(),
        }
    }
}

// ---------------------------------------------------------------- MCP servers

/// How artm shares one MCP server between agents.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum McpPool {
    /// One server process per agent. No shim, no risk. The default.
    #[default]
    PerAgent,
    PerWorkspace,
    /// One process for everyone, multiplexed through `artm mcp-shim`.
    Shared,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct McpServerSpec {
    pub transport: String,
    pub command: Option<String>,
    pub args: Vec<String>,
    pub env: BTreeMap<String, String>,
    pub url: Option<String>,
    pub headers: BTreeMap<String, String>,
    pub tags: Vec<String>,
    pub pool: McpPool,
}

impl Default for McpServerSpec {
    fn default() -> Self {
        Self {
            transport: "stdio".into(),
            command: None,
            args: Vec::new(),
            env: BTreeMap::new(),
            url: None,
            headers: BTreeMap::new(),
            tags: Vec::new(),
            pool: McpPool::PerAgent,
        }
    }
}

impl McpServerSpec {
    /// Check the spec is internally consistent.
    pub fn validate(&self, id: &str) -> Result<(), String> {
        match self.transport.as_str() {
            "stdio" => {
                if self.command.is_none() {
                    return Err(format!("mcp server {id:?}: stdio transport needs a command"));
                }
            }
            "http" | "sse" => {
                if self.url.is_none() {
                    return Err(format!("mcp server {id:?}: {} transport needs a url", self.transport));
                }
            }
            other => return Err(format!("mcp server {id:?}: unknown transport {other:?}")),
        }
        Ok(())
    }
}

// ---------------------------------------------------------------- hooks

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HookFailure {
    #[default]
    Warn,
    Fail,
}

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

// ---------------------------------------------------------------- keymap

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct PassthroughConfig {
    /// Never consumed in insert mode, whatever the keymap says. The list exists
    /// because agent CLIs own these keys and artm stealing one is worse than
    /// artm lacking a binding.
    pub always: Vec<String>,
    pub respect_harness_reserve: bool,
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
            respect_harness_reserve: true,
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
    /// Only active when these hold, e.g. `{ pane_kind = "agent" }`.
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
    pub leader: String,
    /// Insert to normal. Not `Esc`: vim runs inside panes, and an `Esc`-based
    /// mode switch forces a timeout that makes every `Esc` feel laggy.
    pub mode_switch: String,
    /// Optional tmux-style one-shot prefix. Empty by default, because `<C-b>`
    /// collides with readline and with nested tmux.
    pub prefix: String,
    pub timeout: Millis,
    pub timeout_leader: Millis,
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
            leader: "<Space>".into(),
            mode_switch: "<C-Space>".into(),
            prefix: String::new(),
            timeout: Millis(600),
            timeout_leader: Millis(2000),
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
        assert_eq!(c.ui.mouse, MouseMode::Passthrough);
        assert_eq!(c.monitor.idle_after.0, 2500);
        assert_eq!(c.keymap.mode_switch, "<C-Space>");
        assert!(c.keymap.prefix.is_empty(), "the prefix layer must be off by default");
    }

    /// Defaults that encode a deliberate decision, pinned so they cannot drift.
    #[test]
    fn safety_defaults_are_conservative() {
        let c = Config::default();
        assert!(!c.cache.autogc, "cache GC must be opt-in");
        assert!(!c.cache.allow_unsafe_share, "hardlink and symlink sharing must be opt-in");
        assert!(c.worktree.prune_requires_confirm);
        assert!(!c.worktree.include_adopted_in_prune, "adopted worktrees are never auto-pruned");
        assert!(!c.worktree.delete_branch_on_remove, "removing a worktree must not delete a branch");
        assert!(c.daemon.idle_shutdown.is_never(), "the daemon must outlive clients by default");
        assert_eq!(c.daemon.on_exit, DaemonExitPolicy::Keep);
    }

    #[test]
    fn an_unknown_key_is_an_error_rather_than_being_ignored() {
        let err = toml::from_str::<Config>("[ui]\nmuose = \"off\"\n").unwrap_err();
        assert!(err.to_string().contains("muose") || err.to_string().contains("unknown"));
    }

    #[test]
    fn a_full_harness_spec_parses() {
        let spec: HarnessSpec = toml::from_str(
            r#"
display = "Claude Code"
command = "claude"
args = ["${extra_args}"]
cwd_policy = "worktree"
kill_signal = "SIGINT"
kill_grace = "3s"

[mcp]
wants = ["tag:default"]
required = ["fs"]

[[mcp.render]]
name = "config_json"
template = '{ "mcpServers": { ${servers} } }'
server_stdio = '"${name}": {"command": ${command|json}}'
separator = ","

[[mcp.deliver]]
render = "config_json"
kind = "file"
path = "${run_dir}/mcp.json"
announce = { kind = "flag", flag = "--mcp-config", value = "${path}" }

[state]
idle_after = "2.5s"
scan_tail_lines = 40

[[state.rule]]
name = "approval"
priority = 200
state = "awaiting_input"
when_regex = "\\(y/n\\)"
urgency = "high"

[exit]
success_codes = [0]
abort_codes = [130]
hold_pane = "on_failure"

[input]
reserve = ["<S-Tab>", "<C-r>"]
"#,
        )
        .expect("the worked example must parse");

        assert_eq!(spec.command, "claude");
        assert_eq!(spec.state.idle_after, Some(Millis(2500)));
        assert_eq!(spec.state.rule.len(), 1);
        assert_eq!(spec.state.rule[0].state, TaskState::AwaitingInput);
        assert_eq!(spec.state.rule[0].urgency, artm_core::Urgency::High);
        assert!(spec.state.rule[0].enabled, "rules are enabled unless disabled");
        assert_eq!(spec.mcp.deliver.len(), 1);
        assert!(matches!(spec.mcp.deliver[0].kind, DeliverKind::File { .. }));
        assert!(matches!(spec.mcp.deliver[0].announce, Announce::Flag { .. }));
        assert_eq!(spec.exit.hold_pane, HoldPane::OnFailure);
        assert_eq!(spec.input.reserve.len(), 2);
    }

    #[test]
    fn every_deliver_kind_parses() {
        for (text, check) in [
            (r#"kind = "env"
name = "X""#, "env"),
            (r#"kind = "flag"
flag = "--mcp""#, "flag"),
            (r#"kind = "flag_per_server"
flag = "--mcp""#, "flag_per_server"),
            (r#"kind = "stdin""#, "stdin"),
            (r#"kind = "file"
path = "/tmp/x""#, "file"),
        ] {
            let d: DeliverSpec = toml::from_str(text)
                .unwrap_or_else(|e| panic!("{check} should parse: {e}"));
            let _ = d;
        }
    }

    #[test]
    fn mcp_server_specs_are_validated_against_their_transport() {
        let stdio: McpServerSpec =
            toml::from_str("transport = \"stdio\"\ncommand = \"npx\"\n").unwrap();
        assert!(stdio.validate("fs").is_ok());

        let bad: McpServerSpec = toml::from_str("transport = \"stdio\"\n").unwrap();
        assert!(bad.validate("fs").unwrap_err().contains("needs a command"));

        let http: McpServerSpec =
            toml::from_str("transport = \"http\"\nurl = \"http://localhost:1\"\n").unwrap();
        assert!(http.validate("db").is_ok());

        let bad_http: McpServerSpec = toml::from_str("transport = \"http\"\n").unwrap();
        assert!(bad_http.validate("db").unwrap_err().contains("needs a url"));

        let unknown: McpServerSpec = toml::from_str("transport = \"carrier-pigeon\"\n").unwrap();
        assert!(unknown.validate("x").unwrap_err().contains("unknown transport"));
    }

    #[test]
    fn unsafe_share_strategies_are_identified() {
        assert!(ShareStrategy::Hardlink.is_unsafe());
        assert!(ShareStrategy::Symlink { target: "/x".into() }.is_unsafe());
        assert!(!ShareStrategy::Reflink.is_unsafe());
        assert!(
            !ShareStrategy::EnvRedirect { var: "CARGO_TARGET_DIR".into(), store: "s".into() }
                .is_unsafe(),
            "env redirection is the safe default strategy"
        );
    }

    #[test]
    fn passthrough_defaults_protect_the_keys_agent_clis_own() {
        let p = PassthroughConfig::default();
        for key in ["<Esc>", "<C-c>", "<S-Tab>", "<C-r>"] {
            assert!(p.always.contains(&key.to_owned()), "{key} must never be stolen in insert mode");
        }
        assert!(p.respect_harness_reserve);
    }
}
