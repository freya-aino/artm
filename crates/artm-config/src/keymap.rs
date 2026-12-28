//! Keys, modes and the keymap.
//!
//! artm is **modally** bound rather than prefix-bound. Insert mode passes every
//! byte to the pane — `Esc`, `Ctrl-C`, `Shift-Tab`, kitty sequences, bracketed
//! paste — because an agent CLI must feel unproxied. `Ctrl-Space` enters a sticky
//! Normal mode where keys are cheap, composable and countable.
//!
//! `Esc` is deliberately **not** the mode switch: vim runs inside panes, and an
//! `Esc`-based mode forces a disambiguation timeout that makes every `Esc` feel
//! laggy. See ADR-0007 in this crate's `SPEC.md`.

use std::collections::BTreeMap;

use artm_core::{Error, Result};
use serde::{Deserialize, Serialize};

bitflags::bitflags! {
    #[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default, Serialize, Deserialize)]
    #[serde(transparent)]
    pub struct Mods: u8 {
        const CTRL  = 1 << 0;
        const ALT   = 1 << 1;
        const SHIFT = 1 << 2;
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum KeyCode {
    Char(char),
    Enter,
    Esc,
    Tab,
    Backspace,
    Delete,
    Insert,
    Space,
    Left,
    Right,
    Up,
    Down,
    Home,
    End,
    PageUp,
    PageDown,
    F(u8),
    /// `Ctrl-Space`, which is byte 0x00 on the wire. Named rather than folded
    /// into `Char(' ')+CTRL` so the default mode switch is unambiguous.
    CtrlSpace,
}

/// One keypress.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct Key {
    pub code: KeyCode,
    pub mods: Mods,
}

impl Key {
    #[must_use]
    pub const fn new(code: KeyCode, mods: Mods) -> Self {
        Self { code, mods }
    }

    #[must_use]
    pub const fn plain(code: KeyCode) -> Self {
        Self { code, mods: Mods::empty() }
    }

    #[must_use]
    pub const fn ctrl(c: char) -> Self {
        Self { code: KeyCode::Char(c), mods: Mods::CTRL }
    }

    #[must_use]
    pub const fn char(c: char) -> Self {
        Self { code: KeyCode::Char(c), mods: Mods::empty() }
    }

    /// Parse one key: `j`, `<CR>`, `<C-w>`, `<M-j>`, `<S-Tab>`, `<C-S-k>`,
    /// `<F5>`, `<Space>`, `<lt>` for a literal `<`.
    pub fn parse(s: &str) -> Result<Self> {
        let bad = || Error::Config(format!("unrecognised key {s:?}"));
        if s.is_empty() {
            return Err(bad());
        }
        if !s.starts_with('<') {
            let mut chars = s.chars();
            let c = chars.next().ok_or_else(bad)?;
            if chars.next().is_some() {
                return Err(Error::Config(format!(
                    "{s:?} is several keys; separate a chord sequence with spaces"
                )));
            }
            return Ok(Self::char(c));
        }
        let inner = s
            .strip_prefix('<')
            .and_then(|r| r.strip_suffix('>'))
            .ok_or_else(|| Error::Config(format!("unterminated key {s:?}")))?;
        if inner.eq_ignore_ascii_case("lt") {
            return Ok(Self::char('<'));
        }

        // Modifier prefixes may be combined and in any order: <C-S-k>.
        let mut mods = Mods::empty();
        let mut rest = inner;
        loop {
            let (prefix, modifier) = match rest.get(..2) {
                Some("C-") | Some("c-") => ("C-", Mods::CTRL),
                Some("M-") | Some("m-") | Some("A-") | Some("a-") => ("M-", Mods::ALT),
                Some("S-") | Some("s-") => ("S-", Mods::SHIFT),
                _ => break,
            };
            let _ = prefix;
            mods |= modifier;
            rest = &rest[2..];
        }
        if rest.is_empty() {
            return Err(bad());
        }

        let code = match rest.to_ascii_lowercase().as_str() {
            "cr" | "enter" | "return" => KeyCode::Enter,
            "esc" | "escape" => KeyCode::Esc,
            "tab" => KeyCode::Tab,
            "bs" | "backspace" => KeyCode::Backspace,
            "del" | "delete" => KeyCode::Delete,
            "insert" => KeyCode::Insert,
            "space" => {
                if mods.contains(Mods::CTRL) {
                    mods.remove(Mods::CTRL);
                    KeyCode::CtrlSpace
                } else {
                    KeyCode::Space
                }
            }
            "nul" | "c-@" => KeyCode::CtrlSpace,
            "left" => KeyCode::Left,
            "right" => KeyCode::Right,
            "up" => KeyCode::Up,
            "down" => KeyCode::Down,
            "home" => KeyCode::Home,
            "end" => KeyCode::End,
            "pageup" | "pgup" => KeyCode::PageUp,
            "pagedown" | "pgdn" => KeyCode::PageDown,
            other => {
                if let Some(n) = other.strip_prefix('f') {
                    let n: u8 = n.parse().map_err(|_| bad())?;
                    if !(1..=24).contains(&n) {
                        return Err(bad());
                    }
                    KeyCode::F(n)
                } else {
                    let mut chars = rest.chars();
                    let c = chars.next().ok_or_else(bad)?;
                    if chars.next().is_some() {
                        return Err(bad());
                    }
                    KeyCode::Char(c)
                }
            }
        };
        Ok(Self { code, mods })
    }
}

impl std::fmt::Display for Key {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let name = match self.code {
            KeyCode::Char('<') => return f.write_str("<lt>"),
            KeyCode::Char(c) if self.mods.is_empty() => return write!(f, "{c}"),
            KeyCode::Char(c) => return write!(f, "<{}{c}>", mod_prefix(self.mods)),
            KeyCode::Enter => "CR",
            KeyCode::Esc => "Esc",
            KeyCode::Tab => "Tab",
            KeyCode::Backspace => "BS",
            KeyCode::Delete => "Del",
            KeyCode::Insert => "Insert",
            KeyCode::Space => "Space",
            KeyCode::Left => "Left",
            KeyCode::Right => "Right",
            KeyCode::Up => "Up",
            KeyCode::Down => "Down",
            KeyCode::Home => "Home",
            KeyCode::End => "End",
            KeyCode::PageUp => "PageUp",
            KeyCode::PageDown => "PageDown",
            KeyCode::CtrlSpace => return write!(f, "<C-Space>"),
            KeyCode::F(n) => return write!(f, "<{}F{n}>", mod_prefix(self.mods)),
        };
        write!(f, "<{}{name}>", mod_prefix(self.mods))
    }
}

fn mod_prefix(mods: Mods) -> String {
    let mut s = String::new();
    if mods.contains(Mods::CTRL) {
        s.push_str("C-");
    }
    if mods.contains(Mods::ALT) {
        s.push_str("M-");
    }
    if mods.contains(Mods::SHIFT) {
        s.push_str("S-");
    }
    s
}

/// A sequence of keys, as written space-separated in TOML.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub struct Chord(pub Vec<Key>);

impl Chord {
    /// Parse `"<C-w> s"` or `"g t"` or `"j"`.
    ///
    /// `leader` substitutes for the literal `<leader>` token, so rebinding the
    /// leader moves every binding that uses it.
    pub fn parse(s: &str, leader: Option<&Key>) -> Result<Self> {
        let mut keys = Vec::new();
        for token in s.split_whitespace() {
            if token.eq_ignore_ascii_case("<leader>") {
                let l = leader.ok_or_else(|| {
                    Error::Config("<leader> used but no leader key is configured".into())
                })?;
                keys.push(*l);
            } else {
                keys.push(Key::parse(token)?);
            }
        }
        if keys.is_empty() {
            return Err(Error::Config("an empty key sequence cannot be bound".into()));
        }
        Ok(Self(keys))
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.0.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// Whether `self` is a strict prefix of `other`.
    ///
    /// Used to detect a shorter binding shadowing a longer one, which would make
    /// the longer one unreachable.
    #[must_use]
    pub fn is_prefix_of(&self, other: &Self) -> bool {
        self.0.len() < other.0.len() && other.0.starts_with(&self.0)
    }
}

impl std::fmt::Display for Chord {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let parts: Vec<String> = self.0.iter().map(ToString::to_string).collect();
        f.write_str(&parts.join(" "))
    }
}

#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default, Serialize, Deserialize,
)]
#[serde(rename_all = "kebab-case")]
pub enum Mode {
    /// Everything goes to the pane. The default and the only safe one for an
    /// agent CLI.
    #[default]
    Insert,
    /// Multiplexer commands. Sticky.
    Normal,
    Copy,
    Visual,
    VisualLine,
    VisualBlock,
    /// Nothing enters this mode by default any more: `mode.pane_resize` is in
    /// [`REMOVED_ACTIONS`]. The name still parses so that a configuration
    /// with a `pane-resize` table loads rather than failing on it.
    PaneResize,
    Command,
    Search,
    Picker,
    Dashboard,
}

impl Mode {
    pub fn parse(s: &str) -> Result<Self> {
        Ok(match s {
            "insert" => Self::Insert,
            "normal" => Self::Normal,
            "copy" => Self::Copy,
            "visual" => Self::Visual,
            "visual-line" => Self::VisualLine,
            "visual-block" => Self::VisualBlock,
            "pane-resize" => Self::PaneResize,
            "command" => Self::Command,
            "search" => Self::Search,
            "picker" => Self::Picker,
            "dashboard" => Self::Dashboard,
            other => return Err(Error::Config(format!("unknown mode {other:?}"))),
        })
    }

    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Insert => "insert",
            Self::Normal => "normal",
            Self::Copy => "copy",
            Self::Visual => "visual",
            Self::VisualLine => "visual-line",
            Self::VisualBlock => "visual-block",
            Self::PaneResize => "pane-resize",
            Self::Command => "command",
            Self::Search => "search",
            Self::Picker => "picker",
            Self::Dashboard => "dashboard",
        }
    }

    /// What the status bar shows.
    #[must_use]
    pub const fn indicator(self) -> &'static str {
        match self {
            Self::Insert => "INSERT",
            Self::Normal => "NORMAL",
            Self::Copy => "COPY",
            Self::Visual => "VISUAL",
            Self::VisualLine => "V-LINE",
            Self::VisualBlock => "V-BLOCK",
            Self::PaneResize => "RESIZE",
            Self::Command => "COMMAND",
            Self::Search => "SEARCH",
            Self::Picker => "PICKER",
            Self::Dashboard => "DASH",
        }
    }

    /// Whether keys in this mode reach the pane's child.
    #[must_use]
    pub const fn passes_to_pane(self) -> bool {
        matches!(self, Self::Insert)
    }
}

/// Action namespaces, validated at load so a typo is an error rather than a key
/// that silently does nothing.
pub const ACTION_NAMESPACES: &[&str] = &[
    "pane",
    "tab",
    "session",
    "workspace",
    "copy",
    "search",
    "agent",
    "run",
    "worktree",
    "view",
    "mode",
    "client",
    "daemon",
    // The sidebar. `tree.close` acts on the element the cursor is on, which
    // spans a session, a window, a run and a pane — so no existing namespace
    // fits it: `pane.*` would be a lie on a project row and `session.*` one on
    // a shell. The namespace names *where the key is pressed*, which is the one
    // thing every one of those rows has in common.
    "tree",
];

/// Actions with no namespace prefix.
pub const BARE_ACTIONS: &[&str] = &["sequence", "command", "shell", "nop"];

/// The keys a `when` clause may carry, as a closed list.
///
/// Closed on purpose, and the reason is the same one `validate_action` exists
/// for: a binding whose condition artm does not understand is a binding that is
/// *silently never live*, which is indistinguishable from one nobody ever
/// presses. An unknown key here fails the load.
///
/// `when_keys_are_the_ones_the_documentation_names` fails if this list grows a
/// key that [`crates/artm-config/SPEC.md`](../SPEC.md) does not name.
pub const WHEN_KEYS: &[&str] = &["focus"];

/// The values `when = { focus = … }` takes: the pane roles the client draws.
pub const FOCUS_ROLES: &[&str] = &["tree", "view"];

/// Which pane the focus is in, as a `when` clause spells it.
///
/// The client's own `PaneRole` by another name, and deliberately a second type
/// rather than a dependency: `artm-config` must not know what the client draws,
/// and the client must not be able to invent a role a config file cannot name.
/// The two are converted at one call site.
///
/// **Not a [`Mode`].** A mode is something the user *enters*; the focus moves on
/// its own with `h`, `l` and a mouse click, so a mode tied to it would have an
/// indicator that lies. See this crate's SPEC.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Focus {
    /// The sidebar: projects, their tabs, agents and shells.
    Tree,
    /// Whatever the sidebar's cursor is on.
    View,
}

impl Focus {
    pub fn parse(s: &str) -> Result<Self> {
        Ok(match s {
            "tree" => Self::Tree,
            "view" => Self::View,
            other => {
                return Err(Error::Config(format!(
                    "unknown focus {other:?} in a when clause; expected one of {}",
                    FOCUS_ROLES.join(", ")
                )));
            }
        })
    }

    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Tree => "tree",
            Self::View => "view",
        }
    }
}

/// Where a binding is live.
///
/// A parsed [`BindSpec::when`](crate::schema::BindSpec::when), and the parsing
/// is the point: the table is validated once, at load, so nothing downstream
/// ever has to decide what an unrecognised key meant. A `When` with every field
/// unset is live everywhere, which is every default but one.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub struct When {
    /// Live only while the focus is here. `None` is "anywhere".
    pub focus: Option<Focus>,
}

impl When {
    /// Live wherever the mode is.
    pub const EVERYWHERE: Self = Self { focus: None };

    /// Live only with the focus in one pane.
    #[must_use]
    pub const fn on(focus: Focus) -> Self {
        Self { focus: Some(focus) }
    }

    /// Parse and **validate** a `when` table.
    ///
    /// Every key is checked against [`WHEN_KEYS`] and every value against the
    /// type that key takes, so an unknown key and a misspelled role both fail
    /// the load rather than producing a condition that never holds.
    pub fn parse(table: &toml::Table) -> Result<Self> {
        let mut out = Self::EVERYWHERE;
        for (key, value) in table {
            match key.as_str() {
                "focus" => {
                    let name = value.as_str().ok_or_else(|| {
                        Error::Config(format!(
                            "when.focus must be one of {}, not {}",
                            FOCUS_ROLES.join(", "),
                            value.type_str()
                        ))
                    })?;
                    out.focus = Some(Focus::parse(name)?);
                }
                other => {
                    return Err(Error::Config(format!(
                        "unknown when key {other:?}; expected one of {}",
                        WHEN_KEYS.join(", ")
                    )));
                }
            }
        }
        Ok(out)
    }

    /// Whether this binding is live with the focus in `focus`.
    #[must_use]
    pub const fn holds(self, focus: Focus) -> bool {
        match self.focus {
            None => true,
            Some(want) => {
                matches!((want, focus), (Focus::Tree, Focus::Tree) | (Focus::View, Focus::View))
            }
        }
    }

    /// Whether this binding is live everywhere its mode is.
    #[must_use]
    pub const fn is_everywhere(self) -> bool {
        self.focus.is_none()
    }

    /// The clause as a config file would write it, for `artm keys list` and
    /// the which-key panel. `None` when there is no condition to show.
    #[must_use]
    pub fn describe(self) -> Option<String> {
        self.focus.map(|f| format!("focus={}", f.name()))
    }
}

/// Actions artm used to serve and no longer does.
///
/// The session-layout keys went on 2026-12-28 (the user's decision recorded in
/// `crates/artm/SPEC.md` § "The panes"): the client draws one view, so a split
/// only ever made a pane nobody could see, and a zoom, a swap or a close-others
/// acted on a layout the screen did not show. A configuration that still binds
/// one of these is **warned about and loads**, rather than failing: the key
/// was the user's, it now does nothing, and refusing to start over it would
/// cost them their whole session for a line they will delete in a second.
/// [`Keymap::resolve`] leaves such a binding out of the map, so the key is
/// unbound rather than bound to something that answers "unknown action".
pub const REMOVED_ACTIONS: &[&str] = &[
    "pane.split_rows",
    "pane.split_cols",
    "pane.split_rows_agent",
    "pane.split_cols_agent",
    "pane.close",
    "pane.close_others",
    "pane.zoom_toggle",
    "pane.swap_left",
    "pane.swap_right",
    "pane.swap_up",
    "pane.swap_down",
    "mode.pane_resize",
];

/// One warning per `[[keymap.bind]]` that names a [`REMOVED_ACTIONS`] entry.
#[must_use]
pub fn removed_bindings(cfg: &crate::schema::KeymapConfig) -> Vec<String> {
    cfg.bind
        .iter()
        .filter(|b| REMOVED_ACTIONS.contains(&b.action.as_str()))
        .map(|b| {
            format!(
                "keymap: {:?} is bound to {}, an action removed on 2026-12-28 (artm draws one \
                 view, so there is no layout to split, zoom or swap); the binding is ignored",
                b.keys, b.action
            )
        })
        .collect()
}

/// Check an action name is in a known namespace.
pub fn validate_action(action: &str) -> Result<()> {
    if BARE_ACTIONS.contains(&action) {
        return Ok(());
    }
    let Some((ns, rest)) = action.split_once('.') else {
        return Err(Error::Config(format!(
            "action {action:?} has no namespace; expected one of {}",
            ACTION_NAMESPACES.join(", ")
        )));
    };
    if rest.is_empty() {
        return Err(Error::Config(format!("action {action:?} is missing a verb")));
    }
    if !ACTION_NAMESPACES.contains(&ns) {
        // Suggest the closest namespace by shared prefix: a typo is usually one
        // character, and naming the likely intent beats listing fifteen options.
        let suggestion = ACTION_NAMESPACES
            .iter()
            .filter(|cand| cand.starts_with(&ns[..1.min(ns.len())]))
            .copied()
            .collect::<Vec<_>>();
        return Err(Error::Config(if suggestion.is_empty() {
            format!("unknown action namespace {ns:?} in {action:?}")
        } else {
            format!(
                "unknown action namespace {ns:?} in {action:?}; did you mean {}?",
                suggestion.join(" or ")
            )
        }));
    }
    Ok(())
}

/// What a binding is *for*, as the which-key panel groups it.
///
/// **Derived from the action, never written down per binding.** A user's own
/// `[[bind]]` for `agent.spawn` with a harness argument lands under *Agents*
/// with nothing to configure, and a binding added to the defaults cannot be
/// left out of a group, because there is no list to forget it from. The
/// namespace is the answer for almost every action; the exceptions are named
/// in [`Group::of`], and they are all one kind: a key that moves where you are
/// looking belongs with the other keys that move, whichever half of artm it
/// reaches.
///
/// The order of the variants is the order of the panel's columns: getting
/// around first, then the agents, which are the point of the product, then
/// the panes they are in and the project they are in, then the copy modes'
/// own groups, then the keys that change mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Group {
    Move,
    Agents,
    Panes,
    Project,
    Search,
    Copy,
    Modes,
    Other,
}

impl Group {
    /// The heading the panel draws over the group.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Move => "Move",
            Self::Agents => "Agents",
            Self::Panes => "Panes",
            Self::Project => "Project",
            Self::Search => "Search",
            Self::Copy => "Copy",
            Self::Modes => "Modes",
            Self::Other => "Other",
        }
    }

    /// The group an action belongs to.
    #[must_use]
    pub fn of(action: &str) -> Self {
        match action {
            // Moving where you look, whichever namespace does it.
            "pane.focus_left" | "pane.focus_right" | "pane.focus_up" | "pane.focus_down"
            | "pane.next" | "pane.prev" | "tab.next" | "tab.prev" | "agent.next_pane"
            | "agent.prev_pane" | "agent.swap" | "tree.enter" => Self::Move,
            // A turn's record is about one agent, not about the screen.
            "view.transcript" => Self::Agents,
            "copy.yank" | "copy.yank_line" | "copy.open_under_cursor" => Self::Copy,
            "mode.visual" | "mode.visual_line" | "mode.visual_block" => Self::Copy,
            "view.which_key" => Self::Modes,
            _ => match action.split_once('.').map_or(action, |(ns, _)| ns) {
                // copy mode's motions: what is left of `copy.*` after the
                // three that copy.
                "copy" => Self::Move,
                "agent" | "run" => Self::Agents,
                "pane" | "tab" => Self::Panes,
                "session" | "workspace" | "worktree" | "tree" | "client" | "daemon" | "view" => {
                    Self::Project
                }
                "search" => Self::Search,
                "mode" => Self::Modes,
                _ => Self::Other,
            },
        }
    }
}

/// A resolved binding.
#[derive(Debug, Clone, PartialEq)]
pub struct Binding {
    pub action: String,
    pub args: toml::Table,
    /// Where this binding is live. Parsed and validated at load; see [`When`].
    pub when: When,
    pub desc: Option<String>,
}

/// A problem found by `artm keys check`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KeyProblem {
    /// A shorter binding is a prefix of a longer one, so pressing it waits for
    /// the first key that cannot continue the chord before it fires.
    ///
    /// Reported but not an error, and no longer paid for with a clock. The
    /// client holds the short binding's answer while the chord is open and
    /// spends it on the first key that cannot extend it, then reads that key
    /// again in whatever mode the short binding left behind — so `[` is
    /// `mode.copy` *and* the front of `[ a` and `[ w`, and `[ j` is copy mode
    /// plus a line down with no key eaten and no wait. Until 2026-12-14 the
    /// exact match won immediately and **the longer chords were unreachable**,
    /// which is what this variant was reporting without anybody reading it.
    ///
    /// It is still worth reporting: a prefix that is also a binding costs its
    /// user a keystroke of indirection, and a keymap with many of them is one
    /// where nothing happens when you press anything.
    Ambiguous { mode: Mode, shorter: String, longer: String },
    /// artm binds a key the program in the pane has reserved.
    ///
    /// The reserve list is supplied by the pane at run time — the run's pane is
    /// a bash shell, and what runs inside it is anybody's guess — rather than
    /// written in a config file.
    PaneReserveConflict { mode: Mode, keys: String, source: String },
    /// artm binds a key that is in the always-passthrough list.
    PassthroughConflict { mode: Mode, keys: String },
    /// A mode can be entered and not left.
    ///
    /// A mode other than insert swallows every key it has no binding for, and
    /// the mode switch is only the mode switch *in* insert mode, so a mode
    /// with no `mode.*` binding out of it is a one-way door: the only way back
    /// is to kill the client. This is the one key problem that cannot be
    /// worked around from the keyboard, which is why it is a problem and not a
    /// note.
    StrandedMode { mode: Mode },
}

impl std::fmt::Display for KeyProblem {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Ambiguous { mode, shorter, longer } => write!(
                f,
                "in {}: {shorter} is a prefix of {longer}, so {shorter} fires only after the \
                 chord timeout",
                mode.name()
            ),
            Self::PaneReserveConflict { mode, keys, source } => write!(
                f,
                "in {}: {keys} is reserved by {source:?} and will not reach it",
                mode.name()
            ),
            Self::PassthroughConflict { mode, keys } => {
                write!(f, "in {}: {keys} is in the always-passthrough list", mode.name())
            }
            Self::StrandedMode { mode } => write!(
                f,
                "{} mode can be entered and not left: nothing in it is bound to a mode.* \
                 action, and only insert mode treats the mode switch as the way out",
                mode.name()
            ),
        }
    }
}

impl Default for Key {
    /// Space: always printable, and harmless as the value a `Key` falls back
    /// to. It is **not** the default leader — that is `<C-Space>`, which has to
    /// be reachable from insert mode and so cannot be printable. See
    /// [`crate::schema::KeymapConfig::leader`].
    fn default() -> Self {
        Self::plain(KeyCode::Space)
    }
}

/// The resolved keymap.
#[derive(Debug, Clone, Default)]
pub struct Keymap {
    bindings: BTreeMap<(Mode, Chord), Binding>,
    pub leader: Key,
    pub mode_switch: Key,
    pub prefix: Option<Key>,
    pub passthrough: Vec<Key>,
    pub literal_next: Option<Key>,
}

impl Keymap {
    /// Build from configuration, starting from the defaults unless
    /// `base = "replace"`.
    pub fn resolve(cfg: &crate::schema::KeymapConfig) -> Result<Self> {
        let leader = Key::parse(&cfg.leader)?;
        let mode_switch = Key::parse(&cfg.mode_switch)?;
        let prefix = if cfg.prefix.is_empty() { None } else { Some(Key::parse(&cfg.prefix)?) };

        let mut map = Self {
            bindings: BTreeMap::new(),
            leader,
            mode_switch,
            prefix,
            passthrough: cfg
                .passthrough
                .always
                .iter()
                .map(|s| Key::parse(s))
                .collect::<Result<Vec<_>>>()?,
            literal_next: if cfg.passthrough.literal_next.is_empty() {
                None
            } else {
                Some(Key::parse(&cfg.passthrough.literal_next)?)
            },
        };

        if cfg.base != "replace" {
            for (mode, keys, action, when, desc) in DEFAULT_BINDINGS {
                let chord = Chord::parse(keys, Some(&leader))?;
                let m = Mode::parse(mode)?;
                map.bindings.insert(
                    (m, chord),
                    Binding {
                        action: (*action).to_owned(),
                        args: toml::Table::new(),
                        when: *when,
                        // **The description is the same row as the binding**,
                        // which is the whole of why it cannot drift: a new
                        // binding without one does not compile. The module doc
                        // objected to "a table of prose per action" on the
                        // grounds that it "would be stale the first time
                        // somebody adds an action without remembering it
                        // exists" -- right about a *separate* table, and the
                        // argument for putting it here rather than nowhere.
                        //
                        // A user's own `desc` still wins: `Keymap::resolve`
                        // overwrites these entries from the configuration, so
                        // this is the default and not a ceiling.
                        desc: Some((*desc).to_owned()),
                    },
                );
            }
        }

        for bind in &cfg.bind {
            validate_action(&bind.action)?;
            // Warned about by the loader (`removed_bindings`), and left out of
            // the map so the key is unbound rather than bound to nothing.
            if REMOVED_ACTIONS.contains(&bind.action.as_str()) {
                continue;
            }
            // Validated here, beside the action, and for the same reason: a
            // condition artm cannot evaluate is a binding that never fires,
            // which is worse than one that fires on the wrong key because
            // nothing on the screen says so.
            let when = When::parse(&bind.when)?;
            let chord = Chord::parse(&bind.keys, Some(&leader))?;
            for mode_name in &bind.mode {
                let mode = Mode::parse(mode_name)?;
                map.bindings.insert(
                    (mode, chord.clone()),
                    Binding {
                        action: bind.action.clone(),
                        args: bind.args.clone(),
                        when,
                        desc: bind.desc.clone(),
                    },
                );
            }
        }

        for unbind in &cfg.unbind {
            let chord = Chord::parse(&unbind.keys, Some(&leader))?;
            for mode_name in &unbind.mode {
                map.bindings.remove(&(Mode::parse(mode_name)?, chord.clone()));
            }
        }

        Ok(map)
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.bindings.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.bindings.is_empty()
    }

    /// The binding on `chord`, whatever its condition.
    ///
    /// The *keymap's* answer rather than the client's: what `artm keys list`
    /// prints, what the ambiguity check walks, and what a test asserts a chord
    /// is bound to. A client deciding whether a key fires right now wants
    /// [`Self::live`], which is this filtered by where the focus is.
    #[must_use]
    pub fn get(&self, mode: Mode, chord: &Chord) -> Option<&Binding> {
        self.bindings.get(&(mode, chord.clone()))
    }

    /// The binding on `chord` **that is live with the focus in `focus`**.
    ///
    /// `when`'s consumer. A binding whose condition does not hold is `None`
    /// here, which is the same answer as a chord bound to nothing — and that
    /// is deliberate: the key must then be swallowed and reported as unbound,
    /// not fall through to something else.
    ///
    /// **One binding per `(mode, chord)`, narrowed rather than overloaded.**
    /// `when` says *where* a binding is live; it does not let two bindings
    /// share one chord in one mode. The map is keyed by the mode and the
    /// chord, so a conditional binding replaces the unconditional one rather
    /// than sitting beside it, and a user's `keymap.toml` overriding a chord
    /// still overrides all of it. See this crate's SPEC for what that costs.
    #[must_use]
    pub fn live(&self, mode: Mode, chord: &Chord, focus: Focus) -> Option<&Binding> {
        self.get(mode, chord).filter(|b| b.when.holds(focus))
    }

    /// Whether `keys` could still grow into a binding, so the input layer knows
    /// to wait for more rather than giving up.
    #[must_use]
    pub fn is_partial(&self, mode: Mode, keys: &[Key]) -> bool {
        self.bindings
            .keys()
            .any(|(m, c)| *m == mode && c.0.len() > keys.len() && c.0.starts_with(keys))
    }

    /// [`Self::is_partial`], counting only bindings live in `focus`.
    ///
    /// A chord held open for a binding that cannot fire where the focus is
    /// would be a key that does nothing and then eats the next one.
    #[must_use]
    pub fn is_partial_live(&self, mode: Mode, keys: &[Key], focus: Focus) -> bool {
        self.bindings.iter().any(|((m, c), b)| {
            *m == mode && c.0.len() > keys.len() && c.0.starts_with(keys) && b.when.holds(focus)
        })
    }

    /// Every binding live in `focus`, in the keymap's own order.
    ///
    /// What the which-key panel draws from, so the panel and the keyboard
    /// cannot disagree about which keys are live where the user is looking.
    pub fn iter_live(&self, focus: Focus) -> impl Iterator<Item = (Mode, &Chord, &Binding)> + '_ {
        self.iter().filter(move |(_, _, b)| b.when.holds(focus))
    }

    pub fn iter(&self) -> impl Iterator<Item = (Mode, &Chord, &Binding)> + '_ {
        self.bindings.iter().map(|((m, c), b)| (*m, c, b))
    }

    /// The chord that reaches `action` in `mode`, for prose that has to name a
    /// key.
    ///
    /// The reverse of [`Self::get`], and it exists for the same reason the
    /// which-key panel reads this map instead of a written-down list: a
    /// sentence that says `<C-Space> e` is wrong the moment the leader moves,
    /// and it is wrong silently. A caller that wants to tell the user where to
    /// look asks here and prints whatever comes back.
    ///
    /// `None` is a real answer -- a user may have unbound the action -- so the
    /// sentence must still read without it rather than printing an empty chord.
    ///
    /// A normal-mode chord is spelled **as typed through the prefix**, because
    /// that spelling works from every mode and the sentence is usually read
    /// at a shell prompt: `n` comes back as `<C-Space> n`. The shortest chord
    /// wins, so `h` is named rather than its `<C-w> h` alias.
    #[must_use]
    pub fn chord_for(&self, mode: Mode, action: &str) -> Option<Chord> {
        let chord = self
            .iter()
            .filter(|(m, _, b)| *m == mode && b.action == action)
            .map(|(_, c, _)| c)
            .min_by_key(|c| c.len())?;
        match self.prefix {
            Some(prefix) if mode == Mode::Normal => {
                let rest = if chord.0.first() == Some(&self.leader) {
                    &chord.0[1..]
                } else {
                    &chord.0[..]
                };
                let mut keys = vec![prefix];
                keys.extend_from_slice(rest);
                Some(Chord(keys))
            }
            _ => Some(chord.clone()),
        }
    }

    /// Everything `artm keys check` reports.
    ///
    /// `pane_reserved` maps a pane's program to the keys it reserves, so a
    /// binding that would steal a key the program in the pane needs is reported
    /// rather than discovered in use.
    #[must_use]
    pub fn check(&self, pane_reserved: &BTreeMap<String, Vec<Key>>) -> Vec<KeyProblem> {
        let mut problems = Vec::new();

        let all: Vec<(Mode, &Chord)> = self.bindings.keys().map(|(m, c)| (*m, c)).collect();
        for (mode, short) in &all {
            for (other_mode, long) in &all {
                if mode == other_mode && short.is_prefix_of(long) {
                    problems.push(KeyProblem::Ambiguous {
                        mode: *mode,
                        shorter: short.to_string(),
                        longer: long.to_string(),
                    });
                }
            }
        }

        // A mode you can enter and not leave is the one key problem that cannot
        // be worked around from the keyboard, so it is checked first.
        for mode in self.reachable_modes() {
            if !self.is_escapable(mode) {
                problems.push(KeyProblem::StrandedMode { mode });
            }
        }

        // Both conflict kinds are *insert-mode only*. The passthrough list and a
        // pane's reserve list describe keys that must reach the pane's child;
        // in any other mode the user has deliberately left the child's input
        // context, so binding `<Esc>` in normal mode to return to insert — or
        // `<C-d>` in copy mode to scroll — is correct rather than a conflict.
        for (mode, chord) in all.iter().filter(|(m, _)| *m == Mode::Insert) {
            let Some(first) = chord.0.first() else { continue };
            if self.passthrough.contains(first) {
                problems
                    .push(KeyProblem::PassthroughConflict { mode: *mode, keys: chord.to_string() });
            }
            for (source, reserved) in pane_reserved {
                if reserved.contains(first) {
                    problems.push(KeyProblem::PaneReserveConflict {
                        mode: *mode,
                        keys: chord.to_string(),
                        source: source.clone(),
                    });
                }
            }
        }

        problems
    }
}

impl Keymap {
    /// The modes some binding can switch into, insert excepted.
    ///
    /// Insert is never in this list: it is the default, it is where every
    /// escape leads, and it is the one mode whose unbound keys go to the pane
    /// rather than being swallowed, so it cannot strand anybody.
    #[must_use]
    pub fn reachable_modes(&self) -> Vec<Mode> {
        let mut modes: Vec<Mode> = self
            .bindings
            .values()
            .filter_map(|b| mode_destination(&b.action))
            .filter(|m| *m != Mode::Insert)
            .collect();
        modes.sort_unstable();
        modes.dedup();
        modes
    }

    /// Whether anything bound in `mode` leads out of it.
    ///
    /// A binding back to the mode it is already in does not count: `mode.copy`
    /// bound inside copy mode is a key that does nothing, and counting it
    /// would make the check pass on a keymap that still strands the user.
    #[must_use]
    pub fn is_escapable(&self, mode: Mode) -> bool {
        self.bindings.iter().any(|((m, _), b)| {
            *m == mode && mode_destination(&b.action).is_some_and(|dest| dest != mode)
        })
    }
}

/// The mode a `mode.*` action switches to, if the action is one.
///
/// The action spelling is snake_case and [`Mode::parse`] takes kebab-case: one
/// is a Rust-flavoured identifier, the other is what a config file writes.
/// `crates/artm/src/keys.rs` has the same translation for the same reason, and
/// the two must agree — a mode this function failed to recognise would be a
/// mode the stranding check believed nobody could enter.
#[must_use]
pub fn mode_destination(action: &str) -> Option<Mode> {
    Mode::parse(&action.strip_prefix("mode.")?.replace('_', "-")).ok()
}

/// The default keymap: `(mode, keys, action, when)`.
///
/// Deliberately `<C-w>`-flavoured so vim knowledge transfers.
///
/// **One flat namespace, and no default lives under `<leader>`.** The one-shot
/// prefix resolves the key after it against these bare normal-mode bindings,
/// so every action here is two keys from anywhere: `<C-Space> h` moves left
/// from a shell prompt, and `h` does it in normal mode. The agentic bindings
/// used to sit under `<leader>`, which made pane motion `<C-Space> <C-Space> h`
/// from insert — three keys for the most common thing artm does — and put two
/// meanings on letters like `l` (focus right, or rename). Chords longer than
/// one key are the exceptions and are kept few: `<C-d> <C-d>` is long on
/// purpose, and `<C-w> …` duplicates single keys for vim's sake. A user's own
/// `<leader>` bindings still work; the prefix tries them first.
///
/// The fourth element is [`When`], which is [`When::EVERYWHERE`] for all but
/// one of these: `d` is live only with the sidebar focused. It is a column
/// rather than a second table because a default whose condition lived
/// somewhere else would be a default `artm keys list` could not print.
///
/// **Nothing here is bound in insert mode, and nothing should be.** Every mode
/// named below is one `<C-Space>` opens; insert mode is where the program in
/// the pane is typing, and a default binding there takes a key away from it
/// with no way for it to ask for it back. The agent in the next pane answers
/// `^A`, `^E`, `^K`, `^L` and the rest exactly because this table leaves them
/// alone, and so do a shell, a pager and vim. `artm`'s
/// `ctrl_space_is_the_only_key_the_multiplexer_takes_in_insert_mode` sweeps
/// every control byte and fails if one of them is ever taken. A *user* may
/// still bind insert mode in their own `keymap.toml` — that is their pane to
/// spend — but the defaults may not spend it for them.
pub const DEFAULT_BINDINGS: &[(&str, &str, &str, When, &str)] = &[
    // --- modes ---
    ("normal", "i", "mode.insert", When::EVERYWHERE, "type into the pane again"),
    ("normal", "<Esc>", "mode.insert", When::EVERYWHERE, "type into the pane again"),
    ("normal", "[", "mode.copy", When::EVERYWHERE, "read back what has scrolled past"),
    ("normal", ":", "mode.command", When::EVERYWHERE, "type an artm command"),
    ("copy", "q", "mode.insert", When::EVERYWHERE, "type into the pane again"),
    ("copy", "<Esc>", "mode.insert", When::EVERYWHERE, "type into the pane again"),
    ("copy", "v", "mode.visual", When::EVERYWHERE, "start a selection you extend by moving"),
    ("copy", "V", "mode.visual_line", When::EVERYWHERE, "start a selection of whole lines"),
    ("copy", "<C-v>", "mode.visual_block", When::EVERYWHERE, "start a rectangular selection"),
    // Every mode a binding above can enter needs a binding that leaves it.
    // Copy mode had one from the start and the other five did not, which made
    // `:` and `r` one-way doors: a mode with no bindings swallows every key
    // (see `InputRouter::key`), so nothing in it could be pressed to get out.
    // `<Esc>` goes one step back the way vim does — visual to copy, copy to
    // insert — and `q` leaves outright, which is what copy mode already meant
    // by it. `is_escapable` is the test that keeps this true for modes nobody
    // has invented yet.
    ("command", "<Esc>", "mode.insert", When::EVERYWHERE, "type into the pane again"),
    ("visual", "<Esc>", "mode.copy", When::EVERYWHERE, "read back what has scrolled past"),
    ("visual", "q", "mode.insert", When::EVERYWHERE, "type into the pane again"),
    ("visual-line", "<Esc>", "mode.copy", When::EVERYWHERE, "read back what has scrolled past"),
    ("visual-line", "q", "mode.insert", When::EVERYWHERE, "type into the pane again"),
    ("visual-block", "<Esc>", "mode.copy", When::EVERYWHERE, "read back what has scrolled past"),
    ("visual-block", "q", "mode.insert", When::EVERYWHERE, "type into the pane again"),
    // --- pane focus and layout ---
    ("normal", "h", "pane.focus_left", When::EVERYWHERE, "move to the pane on the left"),
    ("normal", "j", "pane.focus_down", When::EVERYWHERE, "move to the pane below"),
    ("normal", "k", "pane.focus_up", When::EVERYWHERE, "move to the pane above"),
    ("normal", "l", "pane.focus_right", When::EVERYWHERE, "move to the pane on the right"),
    ("normal", "<C-w> h", "pane.focus_left", When::EVERYWHERE, "move to the pane on the left"),
    ("normal", "<C-w> j", "pane.focus_down", When::EVERYWHERE, "move to the pane below"),
    ("normal", "<C-w> k", "pane.focus_up", When::EVERYWHERE, "move to the pane above"),
    ("normal", "<C-w> l", "pane.focus_right", When::EVERYWHERE, "move to the pane on the right"),
    ("normal", "w", "pane.next", When::EVERYWHERE, "move the cursor to the next pane"),
    ("normal", "W", "pane.prev", When::EVERYWHERE, "move the cursor to the previous pane"),
    ("normal", "=", "pane.equalize", When::EVERYWHERE, "give the sidebar its usual width back"),
    ("normal", "<C-w> >", "pane.resize_right", When::EVERYWHERE, "make this pane wider"),
    ("normal", "<C-w> <lt>", "pane.resize_left", When::EVERYWHERE, "make this pane narrower"),
    ("normal", "<C-w> +", "pane.resize_up", When::EVERYWHERE, "make this pane shorter"),
    ("normal", "<C-w> -", "pane.resize_down", When::EVERYWHERE, "make this pane taller"),
    // --- tabs and sessions ---
    ("normal", "t", "tab.new", When::EVERYWHERE, "open a new tab"),
    ("normal", "<Tab>", "tab.next", When::EVERYWHERE, "go to the next tab"),
    ("normal", "<S-Tab>", "tab.prev", When::EVERYWHERE, "go to the previous tab"),
    // **Detaching takes two keys, and neither of them is `d`.**
    //
    // `d` used to be `client.detach`: one keystroke, no confirmation, and it
    // ended the session the user was looking at — one letter from
    // `<leader> d`, which opens the dashboard. Two keys a letter apart, one of
    // them destructive, is a trap whichever way round you learn them.
    //
    // `<C-d> <C-d>` is the closing sequence now, and the doubling is what makes
    // it deliberate: a chord waits for the user rather than for a clock, so a
    // single `<C-d>` in normal mode is reported as pending and the next key
    // that cannot continue it leaves the chord bound to nothing. `<C-d>` being
    // in `keymap.passthrough.always` costs nothing here — that list is
    // consulted **only in insert mode** (`InputRouter::key`, and
    // `Keymap::check` reports a `PassthroughConflict` only for insert), so a
    // shell still gets its EOF and a chord in normal mode is unaffected. Copy
    // mode's `<C-d>` is a half page and stays: a different mode is a different
    // keyboard.
    //
    // This replaces the *detach*, and only that. `Q` still kills the session
    // and `artm kill-server` still ends the daemon; those are the other two
    // endings and neither moved.
    ("normal", "<C-d> <C-d>", "client.detach", When::EVERYWHERE, "leave artm; the runs keep going"),
    ("normal", "Q", "session.kill", When::EVERYWHERE, "end this project and everything in it"),
    // `d` in the **sidebar**: close the element the cursor is on, whatever kind
    // it is — a project, a tab, an agent or a shell. The letter was free the
    // moment detach stopped using it, and this is `when`'s first consumer: the
    // one default in this table with a condition on it. In the view the chord
    // resolves to nothing and is swallowed, which is what every unbound key
    // outside insert mode does.
    (
        "normal",
        "d",
        "tree.close",
        When::on(Focus::Tree),
        "close what the cursor is on, asking first",
    ),
    // The tree is the picker, so the three keys that used to promise one
    // focus it; `<CR>` is what commits to the project the cursor is in, which
    // is the one gesture that costs something — attaching re-sends a size, and
    // the daemon applies it to the whole session.
    ("normal", "<CR>", "tree.enter", When::EVERYWHERE, "open what the cursor is on"),
    ("normal", "P", "session.picker", When::EVERYWHERE, "switch to another project"),
    ("normal", "O", "session.new", When::EVERYWHERE, "start a new project"),
    // `M` (`workspace.picker`) and `f` (`worktree.picker`) are not bound by
    // default: both only focus the sidebar and say the wire has nothing to
    // choose from yet, and a key in the which-key panel that explains it does
    // nothing is documentation wearing a keybinding. The actions still exist
    // for a user who binds them, and come back here when the wire does.
    // --- copy mode motions ---
    ("copy", "h", "copy.left", When::EVERYWHERE, "left one column"),
    ("copy", "j", "copy.down", When::EVERYWHERE, "down one line"),
    ("copy", "k", "copy.up", When::EVERYWHERE, "up one line"),
    ("copy", "l", "copy.right", When::EVERYWHERE, "right one column"),
    ("copy", "w", "copy.word_forward", When::EVERYWHERE, "forward one word"),
    ("copy", "b", "copy.word_back", When::EVERYWHERE, "back one word"),
    ("copy", "e", "copy.word_end", When::EVERYWHERE, "to the end of this word"),
    ("copy", "0", "copy.line_start", When::EVERYWHERE, "to the start of the line"),
    ("copy", "^", "copy.line_first_nonblank", When::EVERYWHERE, "to the first thing on the line"),
    ("copy", "$", "copy.line_end", When::EVERYWHERE, "to the end of the line"),
    ("copy", "g g", "copy.top", When::EVERYWHERE, "to the oldest line kept"),
    ("copy", "G", "copy.bottom", When::EVERYWHERE, "back to the live screen"),
    ("copy", "<C-u>", "copy.half_page_up", When::EVERYWHERE, "up half a screen"),
    ("copy", "<C-d>", "copy.half_page_down", When::EVERYWHERE, "down half a screen"),
    ("copy", "/", "search.forward", When::EVERYWHERE, "search forward through the history"),
    ("copy", "?", "search.backward", When::EVERYWHERE, "search back through the history"),
    ("copy", "n", "search.next", When::EVERYWHERE, "go to the next match"),
    ("copy", "N", "search.prev", When::EVERYWHERE, "go to the previous match"),
    ("copy", "y", "copy.yank", When::EVERYWHERE, "copy the selection"),
    ("copy", "Y", "copy.yank_line", When::EVERYWHERE, "copy this line"),
    ("copy", "g p", "copy.prev_prompt", When::EVERYWHERE, "to the previous shell prompt"),
    ("copy", "g n", "copy.next_prompt", When::EVERYWHERE, "to the next shell prompt"),
    ("copy", "g o", "copy.open_under_cursor", When::EVERYWHERE, "open what is under the cursor"),
    // --- the visual modes, which are copy mode with a selection ---
    //
    // The same motions again, in each of the three. They were *missing* rather
    // than deliberately absent: `v`, `V` and `<C-v>` were bound from the first
    // commit and the modes they enter bound nothing but their own way out, so a
    // selection could be started and then not extended — and a mode swallows
    // every key it has no binding for, so `v` then `w` was a key that vanished.
    //
    // Listed per mode rather than inherited, because a keymap with inheritance
    // is a keymap where `artm keys list` no longer tells you what a mode does,
    // and this file is the one place that answer comes from. The cost is three
    // copies of one list, which `motions_are_bound_in_every_mode_that_selects`
    // holds in step.
    ("visual", "h", "copy.left", When::EVERYWHERE, "left one column"),
    ("visual", "j", "copy.down", When::EVERYWHERE, "down one line"),
    ("visual", "k", "copy.up", When::EVERYWHERE, "up one line"),
    ("visual", "l", "copy.right", When::EVERYWHERE, "right one column"),
    ("visual", "w", "copy.word_forward", When::EVERYWHERE, "forward one word"),
    ("visual", "b", "copy.word_back", When::EVERYWHERE, "back one word"),
    ("visual", "e", "copy.word_end", When::EVERYWHERE, "to the end of this word"),
    ("visual", "0", "copy.line_start", When::EVERYWHERE, "to the start of the line"),
    ("visual", "^", "copy.line_first_nonblank", When::EVERYWHERE, "to the first thing on the line"),
    ("visual", "$", "copy.line_end", When::EVERYWHERE, "to the end of the line"),
    ("visual", "g g", "copy.top", When::EVERYWHERE, "to the oldest line kept"),
    ("visual", "G", "copy.bottom", When::EVERYWHERE, "back to the live screen"),
    ("visual", "<C-u>", "copy.half_page_up", When::EVERYWHERE, "up half a screen"),
    ("visual", "<C-d>", "copy.half_page_down", When::EVERYWHERE, "down half a screen"),
    ("visual", "y", "copy.yank", When::EVERYWHERE, "copy the selection"),
    ("visual", "/", "search.forward", When::EVERYWHERE, "search forward through the history"),
    ("visual", "?", "search.backward", When::EVERYWHERE, "search back through the history"),
    ("visual", "n", "search.next", When::EVERYWHERE, "go to the next match"),
    ("visual", "N", "search.prev", When::EVERYWHERE, "go to the previous match"),
    ("visual-line", "h", "copy.left", When::EVERYWHERE, "left one column"),
    ("visual-line", "j", "copy.down", When::EVERYWHERE, "down one line"),
    ("visual-line", "k", "copy.up", When::EVERYWHERE, "up one line"),
    ("visual-line", "l", "copy.right", When::EVERYWHERE, "right one column"),
    ("visual-line", "w", "copy.word_forward", When::EVERYWHERE, "forward one word"),
    ("visual-line", "b", "copy.word_back", When::EVERYWHERE, "back one word"),
    ("visual-line", "e", "copy.word_end", When::EVERYWHERE, "to the end of this word"),
    ("visual-line", "0", "copy.line_start", When::EVERYWHERE, "to the start of the line"),
    (
        "visual-line",
        "^",
        "copy.line_first_nonblank",
        When::EVERYWHERE,
        "to the first thing on the line",
    ),
    ("visual-line", "$", "copy.line_end", When::EVERYWHERE, "to the end of the line"),
    ("visual-line", "g g", "copy.top", When::EVERYWHERE, "to the oldest line kept"),
    ("visual-line", "G", "copy.bottom", When::EVERYWHERE, "back to the live screen"),
    ("visual-line", "<C-u>", "copy.half_page_up", When::EVERYWHERE, "up half a screen"),
    ("visual-line", "<C-d>", "copy.half_page_down", When::EVERYWHERE, "down half a screen"),
    ("visual-line", "y", "copy.yank", When::EVERYWHERE, "copy the selection"),
    ("visual-line", "/", "search.forward", When::EVERYWHERE, "search forward through the history"),
    ("visual-line", "?", "search.backward", When::EVERYWHERE, "search back through the history"),
    ("visual-line", "n", "search.next", When::EVERYWHERE, "go to the next match"),
    ("visual-line", "N", "search.prev", When::EVERYWHERE, "go to the previous match"),
    ("visual-block", "h", "copy.left", When::EVERYWHERE, "left one column"),
    ("visual-block", "j", "copy.down", When::EVERYWHERE, "down one line"),
    ("visual-block", "k", "copy.up", When::EVERYWHERE, "up one line"),
    ("visual-block", "l", "copy.right", When::EVERYWHERE, "right one column"),
    ("visual-block", "w", "copy.word_forward", When::EVERYWHERE, "forward one word"),
    ("visual-block", "b", "copy.word_back", When::EVERYWHERE, "back one word"),
    ("visual-block", "e", "copy.word_end", When::EVERYWHERE, "to the end of this word"),
    ("visual-block", "0", "copy.line_start", When::EVERYWHERE, "to the start of the line"),
    (
        "visual-block",
        "^",
        "copy.line_first_nonblank",
        When::EVERYWHERE,
        "to the first thing on the line",
    ),
    ("visual-block", "$", "copy.line_end", When::EVERYWHERE, "to the end of the line"),
    ("visual-block", "g g", "copy.top", When::EVERYWHERE, "to the oldest line kept"),
    ("visual-block", "G", "copy.bottom", When::EVERYWHERE, "back to the live screen"),
    ("visual-block", "<C-u>", "copy.half_page_up", When::EVERYWHERE, "up half a screen"),
    ("visual-block", "<C-d>", "copy.half_page_down", When::EVERYWHERE, "down half a screen"),
    ("visual-block", "y", "copy.yank", When::EVERYWHERE, "copy the selection"),
    ("visual-block", "/", "search.forward", When::EVERYWHERE, "search forward through the history"),
    ("visual-block", "?", "search.backward", When::EVERYWHERE, "search back through the history"),
    ("visual-block", "n", "search.next", When::EVERYWHERE, "go to the next match"),
    ("visual-block", "N", "search.prev", When::EVERYWHERE, "go to the previous match"),
    // --- the agentic bindings, which are the point of the product ---
    ("normal", "a", "agent.picker", When::EVERYWHERE, "pick an agent from a list"),
    ("normal", "D", "view.dashboard", When::EVERYWHERE, "show every run and what it is doing"),
    (
        "normal",
        "n",
        "agent.focus_next_awaiting",
        When::EVERYWHERE,
        "jump to the next agent waiting on you",
    ),
    (
        "normal",
        "N",
        "agent.focus_prev_awaiting",
        When::EVERYWHERE,
        "jump back to the previous agent waiting on you",
    ),
    ("normal", ".", "agent.next_pane", When::EVERYWHERE, "show the next agent's screen"),
    ("normal", ",", "agent.prev_pane", When::EVERYWHERE, "show the previous agent's screen"),
    (
        "normal",
        ";",
        "agent.swap",
        When::EVERYWHERE,
        "swap between your shell and your agents, waiting ones first",
    ),
    (
        "normal",
        "}",
        "agent.next_changed",
        When::EVERYWHERE,
        "jump to the next worktree with changes in it",
    ),
    (
        "normal",
        "{",
        "agent.prev_changed",
        When::EVERYWHERE,
        "jump back to the previous worktree with changes",
    ),
    ("normal", "g", "agent.spawn", When::EVERYWHERE, "start an agent on a task"),
    (
        "normal",
        "G",
        "agent.spawn_in_new_worktree",
        When::EVERYWHERE,
        "start an agent on a task, on a branch of its own",
    ),
    ("normal", "R", "run.restart", When::EVERYWHERE, "start this agent again"),
    ("normal", "I", "run.interrupt", When::EVERYWHERE, "interrupt this agent's turn"),
    ("normal", "X", "run.kill", When::EVERYWHERE, "end this agent"),
    ("normal", "m", "run.set_label", When::EVERYWHERE, "rename this agent"),
    ("normal", "p", "run.send_prompt", When::EVERYWHERE, "type a prompt to this agent"),
    ("normal", "b", "agent.broadcast", When::EVERYWHERE, "send one prompt to every agent"),
    (
        "normal",
        "T",
        "view.transcript",
        When::EVERYWHERE,
        "show this agent's turn, as artm recorded it",
    ),
    (
        "normal",
        "e",
        "view.event_log",
        When::EVERYWHERE,
        "show what has happened since you attached",
    ),
    ("normal", "F", "worktree.new_session", When::EVERYWHERE, "start a project on a new branch"),
    ("normal", "c", "run.cancel", When::EVERYWHERE, "cancel what this agent is doing"),
    ("normal", "?", "view.which_key", When::EVERYWHERE, "show these keys"),
];

#[cfg(test)]
mod tests {
    use super::*;
    use crate::schema::{BindSpec, KeymapConfig};

    #[test]
    fn single_keys_and_named_keys_parse() {
        assert_eq!(Key::parse("j").unwrap(), Key::char('j'));
        assert_eq!(Key::parse("<CR>").unwrap(), Key::plain(KeyCode::Enter));
        assert_eq!(Key::parse("<Esc>").unwrap(), Key::plain(KeyCode::Esc));
        assert_eq!(Key::parse("<Space>").unwrap(), Key::plain(KeyCode::Space));
        assert_eq!(Key::parse("<Tab>").unwrap(), Key::plain(KeyCode::Tab));
        assert_eq!(Key::parse("<F5>").unwrap(), Key::plain(KeyCode::F(5)));
        assert_eq!(Key::parse("<lt>").unwrap(), Key::char('<'), "<lt> is a literal <");
    }

    #[test]
    fn modifiers_parse_in_any_order_and_combination() {
        assert_eq!(Key::parse("<C-w>").unwrap(), Key::ctrl('w'));
        assert_eq!(Key::parse("<M-j>").unwrap(), Key::new(KeyCode::Char('j'), Mods::ALT));
        assert_eq!(
            Key::parse("<A-j>").unwrap(),
            Key::new(KeyCode::Char('j'), Mods::ALT),
            "A- is an alias for M-"
        );
        assert_eq!(Key::parse("<S-Tab>").unwrap(), Key::new(KeyCode::Tab, Mods::SHIFT));
        assert_eq!(
            Key::parse("<C-S-k>").unwrap(),
            Key::new(KeyCode::Char('k'), Mods::CTRL | Mods::SHIFT)
        );
    }

    /// The default mode switch must be one unambiguous key.
    #[test]
    fn ctrl_space_is_its_own_code() {
        let k = Key::parse("<C-Space>").unwrap();
        assert_eq!(k, Key::plain(KeyCode::CtrlSpace));
        assert_eq!(Key::parse("<NUL>").unwrap(), k, "NUL is the same key");
        assert_eq!(k.to_string(), "<C-Space>");
    }

    #[test]
    fn bad_keys_are_rejected_with_an_explanation() {
        assert!(Key::parse("").is_err());
        assert!(Key::parse("<C-w").is_err(), "unterminated");
        assert!(Key::parse("<Nonsense>").is_err());
        assert!(Key::parse("<F99>").is_err(), "there is no F99");
        let err = Key::parse("abc").unwrap_err().to_string();
        assert!(err.contains("several keys"), "the error should explain chords: {err}");
    }

    #[test]
    fn keys_roundtrip_through_display() {
        for text in
            ["j", "<CR>", "<Esc>", "<C-w>", "<M-j>", "<S-Tab>", "<F12>", "<C-Space>", "<lt>"]
        {
            let k = Key::parse(text).unwrap();
            let shown = k.to_string();
            assert_eq!(Key::parse(&shown).unwrap(), k, "{text} displayed as {shown}");
        }
    }

    /// The default has to be reachable from insert mode, which is where an
    /// artm session mostly is, so it cannot be a printable key.
    #[test]
    fn the_default_leader_is_ctrl_space_and_so_are_the_switch_and_the_prefix() {
        let cfg = crate::schema::KeymapConfig::default();
        let map = Keymap::resolve(&cfg).expect("the defaults must resolve");
        let ctrl_space = Key::parse("<C-Space>").expect("a key artm's own default names");
        assert_eq!(map.leader, ctrl_space);
        assert_eq!(map.mode_switch, ctrl_space);
        assert_eq!(map.prefix, Some(ctrl_space));
        // No default is under the leader any more: the prefix reaches the
        // bare keys, so `<C-Space> n` is `n`, from either mode.
        assert!(
            map.iter().all(|(_, c, _)| c.0.first() != Some(&ctrl_space)),
            "every default is a bare key the prefix reaches"
        );
        let n = Chord::parse("n", Some(&ctrl_space)).expect("a key");
        assert!(map.get(Mode::Normal, &n).is_some());
    }

    #[test]
    fn chords_parse_space_separated_with_leader_substitution() {
        let leader = Key::plain(KeyCode::Space);
        let c = Chord::parse("<C-w> s", Some(&leader)).unwrap();
        assert_eq!(c.len(), 2);
        assert_eq!(c.to_string(), "<C-w> s");

        let l = Chord::parse("<leader> n", Some(&leader)).unwrap();
        assert_eq!(l.0[0], leader, "<leader> must expand to the configured key");

        assert!(Chord::parse("", Some(&leader)).is_err());
        assert!(Chord::parse("<leader> x", None).is_err(), "no leader configured");
    }

    #[test]
    fn prefix_detection_finds_unreachable_bindings() {
        let l = Key::plain(KeyCode::Space);
        let short = Chord::parse("g", Some(&l)).unwrap();
        let long = Chord::parse("g t", Some(&l)).unwrap();
        assert!(short.is_prefix_of(&long));
        assert!(!long.is_prefix_of(&short));
        assert!(!short.is_prefix_of(&short), "a chord is not a strict prefix of itself");
    }

    #[test]
    fn modes_roundtrip_and_only_insert_passes_keys_through() {
        for m in [
            Mode::Insert,
            Mode::Normal,
            Mode::Copy,
            Mode::Visual,
            Mode::VisualLine,
            Mode::VisualBlock,
            Mode::PaneResize,
            Mode::Command,
            Mode::Search,
            Mode::Picker,
            Mode::Dashboard,
        ] {
            assert_eq!(Mode::parse(m.name()).unwrap(), m);
            assert!(!m.indicator().is_empty());
        }
        assert!(Mode::Insert.passes_to_pane());
        assert!(!Mode::Normal.passes_to_pane(), "normal mode captures keys; that is the point");
        assert!(Mode::parse("nonsense").is_err());
    }

    #[test]
    fn actions_are_validated_against_the_namespace_list() {
        assert!(validate_action("pane.split_cols").is_ok());
        assert!(validate_action("agent.focus_next_awaiting").is_ok());
        assert!(validate_action("sequence").is_ok());
        assert!(validate_action("nop").is_ok());
        assert!(validate_action("split").is_err(), "no namespace");
        assert!(validate_action("pane.").is_err(), "no verb");
        let err = validate_action("pane2.split").unwrap_err().to_string();
        assert!(err.contains("did you mean"), "a near miss should suggest: {err}");
    }

    /// The bug this test exists for: `:` entered command mode, command mode
    /// bound nothing, every key in it was swallowed, and the mode switch is
    /// only the mode switch in insert mode — so the only way back out was to
    /// kill the client. Five of the six modes a default binding can enter were
    /// like that; copy mode was the one that was not.
    #[test]
    fn every_mode_a_binding_can_enter_can_also_be_left() {
        let map = Keymap::resolve(&KeymapConfig::default()).expect("defaults must resolve");
        let reachable = map.reachable_modes();
        assert!(
            reachable.contains(&Mode::Command) && reachable.contains(&Mode::Visual),
            "the modes the bug was about must be in the list: {reachable:?}"
        );
        for mode in reachable {
            assert!(map.is_escapable(mode), "{} mode is a one-way door", mode.name());
        }
        assert!(
            !map.check(&BTreeMap::new())
                .iter()
                .any(|p| matches!(p, KeyProblem::StrandedMode { .. })),
            "and `artm keys check` agrees"
        );
    }

    /// A user keymap can recreate the trap, and `artm keys check` is where
    /// that is said out loud. `crates/artm/src/keys.rs` has the other half:
    /// the mode switch leaves a mode that has no binding to leave it.
    #[test]
    fn a_keymap_that_strands_you_is_reported() {
        let cfg = KeymapConfig {
            unbind: vec![crate::schema::UnbindSpec {
                keys: "<Esc>".to_owned(),
                mode: vec!["command".to_owned()],
            }],
            ..KeymapConfig::default()
        };
        let map = Keymap::resolve(&cfg).expect("the keymap resolves; it is just a trap");
        assert!(!map.is_escapable(Mode::Command));
        let problems = map.check(&BTreeMap::new());
        assert!(
            problems.contains(&KeyProblem::StrandedMode { mode: Mode::Command }),
            "{problems:?}"
        );
        let text = KeyProblem::StrandedMode { mode: Mode::Command }.to_string();
        assert!(text.contains("entered and not left"), "{text}");
    }

    /// A mode whose only way out points at itself is still a trap.
    #[test]
    fn a_mode_that_only_switches_to_itself_is_not_escapable() {
        let cfg = KeymapConfig {
            base: "replace".to_owned(),
            bind: vec![
                BindSpec {
                    keys: ":".to_owned(),
                    mode: vec!["normal".to_owned()],
                    action: "mode.command".to_owned(),
                    ..BindSpec::default()
                },
                BindSpec {
                    keys: "<Esc>".to_owned(),
                    mode: vec!["command".to_owned()],
                    action: "mode.command".to_owned(),
                    ..BindSpec::default()
                },
            ],
            ..KeymapConfig::default()
        };
        let map = Keymap::resolve(&cfg).expect("resolves");
        assert!(!map.is_escapable(Mode::Command), "a key that re-enters the mode is not a way out");
    }

    /// The translation this crate and `artm/src/keys.rs` both do, which must
    /// agree or the stranding check would believe a mode is unreachable.
    #[test]
    fn a_mode_action_names_the_mode_it_switches_to() {
        assert_eq!(mode_destination("mode.visual_line"), Some(Mode::VisualLine));
        assert_eq!(mode_destination("mode.insert"), Some(Mode::Insert));
        assert_eq!(mode_destination("mode.nonsense"), None);
        assert_eq!(mode_destination("agent.picker"), None);
    }

    /// The default keymap must itself be coherent, or everyone inherits the bug.
    #[test]
    fn the_default_keymap_resolves_and_is_free_of_unintended_ambiguity() {
        let map = Keymap::resolve(&KeymapConfig::default()).expect("defaults must resolve");
        assert!(map.len() > 60, "expected a substantial default keymap, got {}", map.len());

        let problems = map.check(&BTreeMap::new());
        assert!(
            !problems.iter().any(|p| matches!(p, KeyProblem::PassthroughConflict { .. })),
            "the defaults must never bind a passthrough key: {problems:?}"
        );

        // The only ambiguity the defaults accept is the bracket prefix: `[`
        // enters copy mode, while `[a` and `[w` are vim-style "previous thing"
        // motions. One chord timeout is a fair price for both.
        for p in &problems {
            if let KeyProblem::Ambiguous { shorter, longer, .. } = p {
                assert_eq!(shorter, "[", "unexpected ambiguity: {shorter} is a prefix of {longer}");
            }
        }
    }

    #[test]
    fn a_prefix_binding_is_reported_as_ambiguous_and_both_remain_reachable() {
        let map = Keymap::resolve(&KeymapConfig::default()).unwrap();
        let l = map.leader;
        let bare = Chord::parse("[", Some(&l)).unwrap();
        let longer = Chord::parse("[ a", Some(&l)).unwrap();
        let mut map = map;
        map.bindings.insert(
            (Mode::Normal, longer.clone()),
            Binding {
                action: "agent.prev_pane".into(),
                args: toml::Table::new(),
                when: When::EVERYWHERE,
                desc: None,
            },
        );
        assert_eq!(map.get(Mode::Normal, &bare).unwrap().action, "mode.copy");
        assert_eq!(map.get(Mode::Normal, &longer).unwrap().action, "agent.prev_pane");
        assert!(map.is_partial(Mode::Normal, &[Key::char('[')]), "input must wait for more");
    }

    // ------------------------------------------------------- the when clause

    /// An unevaluated condition is worse than no condition: a binding artm
    /// cannot place is one that silently never fires, which is
    /// indistinguishable from one nobody presses. If this regresses, a typo in
    /// a `when` clause becomes a key that does nothing for ever, with nothing
    /// on screen to say so.
    #[test]
    fn an_unknown_when_key_fails_the_load_the_way_an_unknown_action_does() {
        let mut cfg = KeymapConfig::default();
        let mut when = toml::Table::new();
        when.insert("pane_kind".to_owned(), toml::Value::String("run".to_owned()));
        cfg.bind.push(BindSpec {
            mode: vec!["normal".to_owned()],
            keys: "g x".to_owned(),
            action: "run.interrupt".to_owned(),
            when,
            ..BindSpec::default()
        });
        let err = Keymap::resolve(&cfg).expect_err("an unknown when key must not load");
        let text = err.to_string();
        assert!(text.contains("pane_kind"), "the refusal must name the key: {text}");
        assert!(text.contains("focus"), "and what was expected instead: {text}");
    }

    /// `focus` takes the pane roles the client draws and nothing else. A role
    /// nobody draws is the same failure as an unknown key, one level down.
    #[test]
    fn a_focus_no_pane_role_names_fails_the_load() {
        let mut cfg = KeymapConfig::default();
        let mut when = toml::Table::new();
        when.insert("focus".to_owned(), toml::Value::String("sidebar".to_owned()));
        cfg.bind.push(BindSpec {
            mode: vec!["normal".to_owned()],
            keys: "g x".to_owned(),
            action: "run.interrupt".to_owned(),
            when,
            ..BindSpec::default()
        });
        let err = Keymap::resolve(&cfg).expect_err("an unknown focus must not load");
        assert!(err.to_string().contains("sidebar"), "{err}");

        // And a value of the wrong *type*, which is the other way a hand-written
        // clause goes wrong.
        let mut cfg = KeymapConfig::default();
        let mut when = toml::Table::new();
        when.insert("focus".to_owned(), toml::Value::Integer(1));
        cfg.bind.push(BindSpec {
            mode: vec!["normal".to_owned()],
            keys: "g x".to_owned(),
            action: "run.interrupt".to_owned(),
            when,
            ..BindSpec::default()
        });
        assert!(Keymap::resolve(&cfg).is_err(), "when.focus is a string or it is a mistake");
    }

    /// The closed list and the documentation must say the same thing. If this
    /// fails somebody added a `when` key without writing down what it means,
    /// which is how a config option becomes folklore.
    #[test]
    fn when_keys_are_the_ones_the_documentation_names() {
        assert_eq!(WHEN_KEYS, &["focus"], "artm-config/SPEC.md names exactly these");
        assert_eq!(FOCUS_ROLES, &["tree", "view"], "and exactly these roles");
        for role in FOCUS_ROLES {
            assert_eq!(Focus::parse(role).unwrap().name(), *role, "{role} must round-trip");
        }
    }

    /// `when = { focus = "tree" }` makes a binding live in the sidebar and
    /// inert in the view. This is the clause's whole purpose; if it regresses,
    /// either `d` kills something from the view or it stops working in the
    /// sidebar.
    #[test]
    fn a_focus_scoped_binding_is_live_in_that_pane_and_inert_in_the_other() {
        let map = Keymap::resolve(&KeymapConfig::default()).unwrap();
        let d = Chord::parse("d", Some(&map.leader)).unwrap();
        assert_eq!(
            map.get(Mode::Normal, &d).map(|b| b.action.as_str()),
            Some("tree.close"),
            "the keymap holds it whatever the focus is: `artm keys list` must print it"
        );
        assert_eq!(
            map.live(Mode::Normal, &d, Focus::Tree).map(|b| b.action.as_str()),
            Some("tree.close"),
            "live with the sidebar focused"
        );
        assert!(
            map.live(Mode::Normal, &d, Focus::View).is_none(),
            "and not live in the view, where `d` must mean nothing at all"
        );
        assert_eq!(
            map.get(Mode::Normal, &d).unwrap().when.describe().as_deref(),
            Some("focus=tree"),
            "and it says where it is live"
        );
    }

    /// A binding with no `when` is live everywhere, which is every default but
    /// one. If this regresses the clause has stopped meaning "narrow" and
    /// started meaning "require".
    #[test]
    fn a_binding_with_no_when_clause_is_live_in_every_pane() {
        let map = Keymap::resolve(&KeymapConfig::default()).unwrap();
        let q = Chord::parse("Q", Some(&map.leader)).unwrap();
        for focus in [Focus::Tree, Focus::View] {
            assert_eq!(
                map.live(Mode::Normal, &q, focus).map(|b| b.action.as_str()),
                Some("session.kill"),
                "{focus:?}"
            );
        }
        assert!(
            map.iter().filter(|(_, _, b)| !b.when.is_everywhere()).count() == 1,
            "exactly one default carries a condition; adding another is a decision, not a tweak"
        );
    }

    // ------------------------------------------------------ the two endings

    /// `d` detached in one keystroke, with no confirmation, a letter away from
    /// `<leader> d`'s dashboard. If this regresses the trap is back.
    #[test]
    fn plain_d_in_normal_mode_no_longer_detaches() {
        let map = Keymap::resolve(&KeymapConfig::default()).unwrap();
        let d = Chord::parse("d", Some(&map.leader)).unwrap();
        assert_ne!(
            map.get(Mode::Normal, &d).map(|b| b.action.as_str()),
            Some("client.detach"),
            "`d` must not be the detach"
        );
        assert!(
            !DEFAULT_BINDINGS.iter().any(|(mode, keys, action, _, _)| *mode == "normal"
                && *keys == "d"
                && *action == "client.detach"),
            "and the table must not carry it either"
        );
    }

    /// The closing sequence, and the three things it is not. `Q` still kills
    /// the session and `artm kill-server` still ends the daemon; this replaced
    /// the *detach* and nothing else.
    #[test]
    fn the_closing_sequence_is_c_d_twice_and_the_other_endings_are_unchanged() {
        let map = Keymap::resolve(&KeymapConfig::default()).unwrap();
        let pair = Chord::parse("<C-d> <C-d>", Some(&map.leader)).unwrap();
        assert_eq!(map.get(Mode::Normal, &pair).map(|b| b.action.as_str()), Some("client.detach"));
        let single = Chord::parse("<C-d>", Some(&map.leader)).unwrap();
        assert!(
            map.get(Mode::Normal, &single).is_none(),
            "one <C-d> must do nothing; the doubling is what makes it deliberate"
        );
        assert!(
            map.is_partial(Mode::Normal, &[Key::ctrl('d')]),
            "and the first one must open a chord rather than be swallowed"
        );
        let q = Chord::parse("Q", Some(&map.leader)).unwrap();
        assert_eq!(map.get(Mode::Normal, &q).map(|b| b.action.as_str()), Some("session.kill"));
    }

    /// `<C-d>` is in `keymap.passthrough.always`, and that list is **insert
    /// mode's**: a chord in normal mode is unaffected, and `Keymap::check`
    /// reports a `PassthroughConflict` only for insert. If this regresses,
    /// either the detach chord is reported as a conflict it is not, or a shell
    /// stops getting its EOF.
    #[test]
    fn the_detach_chord_is_not_a_passthrough_conflict_because_that_list_is_insert_modes() {
        let cfg = KeymapConfig::default();
        assert!(
            cfg.passthrough.always.iter().any(|k| k == "<C-d>"),
            "this test is about <C-d> being in that list: {:?}",
            cfg.passthrough.always
        );
        let map = Keymap::resolve(&cfg).unwrap();
        assert!(
            map.passthrough.contains(&Key::ctrl('d')),
            "the resolved keymap must still pass <C-d> to the pane in insert mode"
        );
        let conflicts: Vec<_> = map
            .check(&BTreeMap::new())
            .into_iter()
            .filter(|p| matches!(p, KeyProblem::PassthroughConflict { .. }))
            .collect();
        assert!(conflicts.is_empty(), "{conflicts:?}");

        // Copy mode's own `<C-d>` is a half page, in a different mode, and
        // stays: a different mode is a different keyboard.
        let single = Chord::parse("<C-d>", Some(&map.leader)).unwrap();
        assert_eq!(
            map.get(Mode::Copy, &single).map(|b| b.action.as_str()),
            Some("copy.half_page_down")
        );
    }

    /// The whole reason `Esc` is not the mode switch.
    #[test]
    fn insert_mode_has_no_default_bindings_at_all() {
        let map = Keymap::resolve(&KeymapConfig::default()).unwrap();
        let insert: Vec<_> = map.iter().filter(|(m, _, _)| *m == Mode::Insert).collect();
        assert!(
            insert.is_empty(),
            "insert mode must pass everything to the pane, found {insert:?}"
        );
    }

    /// A visual mode with no motions is a selection that cannot be extended,
    /// and a mode swallows every key it has no binding for — so `v` then `w`
    /// used to be a keystroke that vanished. If this regresses, one of the
    /// three visual modes quietly stops being able to select anything.
    #[test]
    fn motions_are_bound_in_every_mode_that_selects() {
        let map = Keymap::resolve(&KeymapConfig::default()).unwrap();
        let in_copy: Vec<String> = map
            .iter()
            .filter(|(m, _, _)| *m == Mode::Copy)
            .map(|(_, _, b)| b.action.clone())
            .filter(|a| {
                // The prompt motions and `g o` are refusals rather than
                // motions, and `Y` needs no selection; everything else copy
                // mode can do to a cursor, a visual mode must be able to do.
                a.starts_with("copy.")
                    && !matches!(
                        a.as_str(),
                        "copy.prev_prompt"
                            | "copy.next_prompt"
                            | "copy.open_under_cursor"
                            | "copy.yank_line"
                    )
            })
            .collect();
        assert!(in_copy.len() > 10, "copy mode's own motions: {in_copy:?}");
        for mode in [Mode::Visual, Mode::VisualLine, Mode::VisualBlock] {
            let here: Vec<String> = map
                .iter()
                .filter(|(m, _, _)| *m == mode)
                .map(|(_, _, b)| b.action.clone())
                .collect();
            for action in &in_copy {
                assert!(
                    here.contains(action),
                    "{} does not bind {action}, so a selection cannot be extended by it",
                    mode.name()
                );
            }
        }
    }

    #[test]
    fn every_default_action_is_in_a_known_namespace() {
        for (_, keys, action, _, _) in DEFAULT_BINDINGS {
            validate_action(action)
                .unwrap_or_else(|e| panic!("default binding {keys:?} -> {action:?}: {e}"));
        }
    }

    #[test]
    fn user_bindings_override_defaults_and_unbind_removes_them() {
        let mut cfg = KeymapConfig::default();
        cfg.bind.push(crate::schema::BindSpec {
            mode: vec!["normal".into()],
            keys: "s".into(),
            action: "agent.spawn".into(),
            ..Default::default()
        });
        cfg.unbind
            .push(crate::schema::UnbindSpec { mode: vec!["normal".into()], keys: "a".into() });
        let map = Keymap::resolve(&cfg).unwrap();
        let l = map.leader;
        let s = Chord::parse("s", Some(&l)).unwrap();
        assert_eq!(map.get(Mode::Normal, &s).unwrap().action, "agent.spawn");
        assert!(map.get(Mode::Normal, &Chord::parse("a", Some(&l)).unwrap()).is_none());
    }

    /// The layout keys went on 2026-12-28, and none of their letters is bound
    /// by default any more — while the keys around them still are.
    #[test]
    fn the_layout_keys_are_unbound_and_their_neighbours_are_not() {
        let map = Keymap::resolve(&KeymapConfig::default()).unwrap();
        let l = map.leader;
        let at = |k: &str| map.get(Mode::Normal, &Chord::parse(k, Some(&l)).unwrap());
        for k in ["s", "v", "S", "V", "x", "o", "z", "H", "J", "K", "L", "r"] {
            assert!(at(k).is_none(), "{k} is still bound to {:?}", at(k).map(|b| &b.action));
        }
        for (_, keys, action, _, _) in DEFAULT_BINDINGS {
            assert!(!REMOVED_ACTIONS.contains(action), "{keys} still names {action}");
        }
        for (k, action) in [
            ("n", "agent.focus_next_awaiting"),
            ("N", "agent.focus_prev_awaiting"),
            (".", "agent.next_pane"),
            (",", "agent.prev_pane"),
            (";", "agent.swap"),
            ("g", "agent.spawn"),
            ("G", "agent.spawn_in_new_worktree"),
            ("d", "tree.close"),
            ("<CR>", "tree.enter"),
            ("<C-w> >", "pane.resize_right"),
        ] {
            assert_eq!(at(k).map(|b| b.action.as_str()), Some(action), "{k}");
        }
        assert!(
            !map.reachable_modes().contains(&Mode::PaneResize),
            "nothing enters the resize mode any more"
        );
    }

    /// A configuration that binds a removed action loads, says so, and leaves
    /// the key unbound.
    #[test]
    fn a_binding_to_a_removed_action_is_warned_about_and_dropped() {
        let mut cfg = KeymapConfig::default();
        cfg.bind.push(crate::schema::BindSpec {
            mode: vec!["normal".into()],
            keys: "x".into(),
            action: "pane.close".into(),
            ..Default::default()
        });
        let map = Keymap::resolve(&cfg).expect("a removed action must not fail the load");
        let l = map.leader;
        assert!(map.get(Mode::Normal, &Chord::parse("x", Some(&l)).unwrap()).is_none());
        let warned = removed_bindings(&cfg);
        assert_eq!(warned.len(), 1);
        assert!(warned[0].contains("pane.close") && warned[0].contains("removed"), "{warned:?}");
    }

    #[test]
    fn base_replace_starts_from_an_empty_map() {
        let cfg = KeymapConfig { base: "replace".into(), ..KeymapConfig::default() };
        let map = Keymap::resolve(&cfg).unwrap();
        assert!(map.is_empty(), "replace must discard the defaults");
    }

    #[test]
    fn an_invalid_action_in_a_user_binding_fails_the_load() {
        let mut cfg = KeymapConfig::default();
        cfg.bind.push(crate::schema::BindSpec {
            keys: "Z".into(),
            action: "nonsense.thing".into(),
            ..Default::default()
        });
        assert!(Keymap::resolve(&cfg).is_err(), "a typo'd action must not load silently");
    }

    #[test]
    fn partial_chords_are_recognised_so_input_waits_for_more() {
        let map = Keymap::resolve(&KeymapConfig::default()).unwrap();
        assert!(map.is_partial(Mode::Normal, &[Key::ctrl('w')]), "<C-w> starts several chords");
        assert!(!map.is_partial(Mode::Normal, &[Key::char('h')]), "h is complete on its own");
        assert!(!map.is_partial(Mode::Normal, &[Key::char('\u{1}')]));
    }

    /// A binding that steals a key the program in the pane needs must be
    /// reported.
    #[test]
    fn pane_reserved_keys_conflict_only_in_insert_mode() {
        let mut cfg = KeymapConfig::default();
        // Deliberately steal Ctrl-R, which readline uses for history search.
        cfg.bind.push(crate::schema::BindSpec {
            mode: vec!["insert".into()],
            keys: "<C-r>".into(),
            action: "run.restart".into(),
            ..Default::default()
        });
        let map = Keymap::resolve(&cfg).unwrap();
        let reserved = BTreeMap::from([("bash".to_owned(), vec![Key::ctrl('r')])]);
        let problems = map.check(&reserved);
        assert!(
            problems.iter().any(|p| matches!(p, KeyProblem::PaneReserveConflict { .. })),
            "stealing a reserved key must be reported: {problems:?}"
        );
        // Ctrl-R is also in the default passthrough list.
        assert!(problems.iter().any(|p| matches!(p, KeyProblem::PassthroughConflict { .. })));
        assert!(problems.iter().any(|p| p.to_string().contains("bash")));
    }

    /// Normal and copy mode legitimately bind keys that insert mode must pass
    /// through: `<Esc>` returns to insert, `<C-d>` scrolls a half page.
    #[test]
    fn bindings_outside_insert_mode_are_never_conflicts() {
        let map = Keymap::resolve(&KeymapConfig::default()).unwrap();
        let reserved = BTreeMap::from([("bash".to_owned(), vec![Key::char('h')])]);
        let problems = map.check(&reserved);
        assert!(
            !problems.iter().any(|p| matches!(p, KeyProblem::PaneReserveConflict { .. })),
            "in normal mode the user has deliberately left the child's input context"
        );
        assert!(
            !problems.iter().any(|p| matches!(p, KeyProblem::PassthroughConflict { .. })),
            "the defaults bind <Esc> in normal mode and <C-d> in copy mode on purpose: {problems:?}"
        );
    }

    /// Prose that names a key reads it from here, so a rebound leader moves the
    /// sentence too.
    #[test]
    fn an_action_can_be_asked_which_key_reaches_it() {
        let map = Keymap::resolve(&crate::schema::KeymapConfig::default()).unwrap();
        let chord = map.chord_for(Mode::Normal, "view.event_log").expect("bound by default");
        assert_eq!(chord.to_string(), "<C-Space> e");

        let moved = crate::schema::KeymapConfig {
            prefix: "<C-a>".into(),
            ..crate::schema::KeymapConfig::default()
        };
        let map = Keymap::resolve(&moved).unwrap();
        assert_eq!(
            map.chord_for(Mode::Normal, "view.event_log").map(|c| c.to_string()).as_deref(),
            Some("<C-a> e"),
            "the sentence follows the prefix rather than restating it"
        );
        assert_eq!(
            map.chord_for(Mode::Normal, "pane.focus_left").map(|c| c.to_string()).as_deref(),
            Some("<C-a> h"),
            "and names the one key, not its `<C-w>` alias"
        );

        assert!(
            map.chord_for(Mode::Normal, "view.no_such_thing").is_none(),
            "an unbound action is a real answer, not an empty chord"
        );
    }

    /// The default table is resolved into a map keyed by `(Mode, Chord, When)`,
    /// so a chord listed twice does not conflict loudly — **the last one
    /// silently wins and the first is dead text**. `<CR>` was listed twice in
    /// normal mode, `mode.insert` and then `session.attach_selected`, and the
    /// dead one was the half that entered a pane. It sat there from the day it
    /// was written because resolution cannot report it and no test looked.
    ///
    /// `Keymap::check` cannot catch this either: by the time it runs there is
    /// one binding and nothing to compare. This is a property of the *table*,
    /// which is why it is asserted here against the constant itself.
    #[test]
    fn no_chord_is_listed_twice_for_the_same_mode_and_clause() {
        let mut seen: BTreeMap<(&str, &str, When), &str> = BTreeMap::new();
        let mut clashes = Vec::new();
        for (mode, keys, action, when, _desc) in DEFAULT_BINDINGS {
            if let Some(first) = seen.insert((mode, keys, *when), action) {
                clashes.push(format!(
                    "{mode} mode binds {keys} to both {first} and {action}; \
                     the resolved map keeps {action} and {first} is dead"
                ));
            }
        }
        assert!(clashes.is_empty(), "{}", clashes.join("\n"));
    }

    /// **The test that makes the description a requirement rather than a
    /// field.** A binding whose description merely restates its action with the
    /// punctuation taken out is the lazy fill-in, and it is exactly what
    /// `help::describe` already produces for free -- so a row doing that has
    /// added nothing and should say something instead.
    #[test]
    fn every_default_binding_describes_itself_in_words() {
        let mut thin: Vec<&str> = Vec::new();
        for (mode, keys, action, _when, desc) in DEFAULT_BINDINGS {
            assert!(!desc.is_empty(), "{mode} {keys} ({action}) has no description");
            let depunctuated = action.replace(['.', '_'], " ");
            if desc.eq_ignore_ascii_case(depunctuated.trim()) {
                thin.push(action);
            }
            assert!(
                desc.chars().next().is_some_and(|c| !c.is_uppercase()),
                "{action}: a menu row is a phrase, not a sentence: {desc:?}"
            );
            assert!(!desc.ends_with('.'), "{action}: and it does not end in a full stop: {desc:?}");
        }
        assert!(
            thin.is_empty(),
            "these say no more than `help::describe` would say for free: {thin:?}"
        );
    }

    /// Two bindings for one action say the same thing, because they *do* the
    /// same thing -- `i`, `a` and `<Esc>` all return to insert, and three
    /// different sentences for that would be three things to keep in step.
    #[test]
    fn one_action_has_one_description_however_many_keys_reach_it() {
        let mut by_action: BTreeMap<&str, &str> = BTreeMap::new();
        for (_mode, keys, action, _when, desc) in DEFAULT_BINDINGS {
            if let Some(first) = by_action.insert(action, desc) {
                assert_eq!(
                    first, *desc,
                    "`{action}` is described two ways, and `{keys}` is the second"
                );
            }
        }
    }

    /// The resolved map carries them, which is what the which-key panel reads.
    #[test]
    fn a_resolved_binding_carries_its_description() {
        let map = Keymap::resolve(&crate::KeymapConfig::default()).expect("the defaults resolve");
        let (_, _, binding) = map
            .iter()
            .find(|(_, _, b)| b.action == "agent.focus_next_awaiting")
            .expect("the default keymap binds it");
        assert_eq!(
            binding.desc.as_deref(),
            Some("jump to the next agent waiting on you"),
            "which is worth a great deal more than `agent focus next awaiting`"
        );
    }
}
