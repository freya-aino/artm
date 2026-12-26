//! The modal input layer: artm-config's keymap, artm-term's decoder, actions.
//!
//! ADR-0007 decided artm is **modal**: a sticky normal mode where keys are
//! cheap, rather than a prefix taxing every operation. 959 lines of
//! `artm-config::keymap` have implemented that decision since the first commit
//! with nothing consuming them. This module is the consumer.
//!
//! It also serves a **one-shot prefix**, `keymap.prefix`, which the ADR's
//! amendment admits and which is `<C-Space>` by default. Pressing it opens a
//! chord against normal mode's bindings — a user's `<leader>` ones first, then
//! the bare keys every default is bound to — and the mode it was pressed in
//! resumes when the chord resolves: `<C-Space> h` at a shell prompt moves left
//! and goes back to typing, and `<C-Space> h` in normal mode does the same as
//! `h`. **Two keys is the most any default costs**, from any mode, rather than
//! the three that leaving insert mode and coming back would. The prefix, the
//! leader and the mode switch are **all `<C-Space>`**, and they do not fight:
//! one tap opens a chord, two is the sticky switch between insert and normal. Nothing is decided
//! by a timeout, because a mode that depends on how fast you type is a mode you
//! cannot trust. Setting `prefix = ""` takes it away and leaves artm purely
//! modal.
//!
//! The rule that governs everything here is the one in artm-term's own module
//! doc: **in insert mode, bytes go to the pane untouched.** artm does not
//! decode and re-encode what you typed. An agent CLI has to feel unproxied,
//! and the moment artm normalises a keystroke it has introduced a class of bug
//! — "this works in my terminal but not under artm" — that is nearly
//! impossible to diagnose from the other end.
//!
//! Honouring that literally has a consequence worth stating plainly, because it
//! is the one soft edge in this module. The decoder reports *events*, not byte
//! spans: it will tell you a buffer contained `Key(Up)` but not that the arrow
//! key was bytes 3 through 5. So [`InputRouter::feed`] has a fast path and a
//! slow path:
//!
//! - **Fast path.** If nothing in the buffer was consumed by artm — the common
//!   case, and the only case while you are typing at a prompt — the *original
//!   byte slice* is forwarded verbatim. Nothing is re-encoded, nothing is
//!   normalised, and a sequence artm's decoder has never heard of reaches the
//!   pane exactly as the terminal sent it.
//! - **Slow path.** If the buffer contained a binding, the pass-through keys
//!   around it are re-encoded with [`artm_term::encode`]. This is lossy in
//!   principle: a key whose exact bytes artm would spell differently is
//!   spelled artm's way. In practice it needs a buffer that contains both a
//!   binding *and* ordinary typing, which means a paste or a key repeat that
//!   straddles a chord — rare, and the alternative is dropping the typing
//!   entirely.
//!
//! Passthrough is the other half. [`PassthroughConfig`](artm_config::schema::PassthroughConfig)
//! lists keys the program in the pane owns — `<C-c>`, `<C-d>`, `<C-z>`,
//! `<C-r>`, `<Esc>` — and they are checked **before** the keymap, not after.
//! artm lacking a binding is a minor annoyance; artm eating the `<C-c>` that
//! would have stopped a runaway command is a bug you cannot work around from
//! inside the pane. The pane's own reserve list works the same way and is
//! supplied at run time by [`InputRouter::reserve`], because the run's pane is
//! a bash shell and what is running inside it — vim, a pager, a REPL — is
//! anybody's guess.

use std::collections::BTreeMap;

use artm_config::{Chord, Focus, Key, KeyCode, Keymap, Mode};
use artm_term::{Appearance, AppearanceProbe, InputDecoder, InputEvent, MouseEvent};

/// What the client should do about some input.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Dispatch {
    /// Send these bytes to the focused pane's child.
    ToPane(Vec<u8>),
    /// Run this action. The name is validated by artm-config at load, so an
    /// unknown namespace never reaches here.
    Action {
        action: String,
        /// How many times, from a count prefix like `3j`. Always at least 1.
        count: u32,
    },
    /// The mode changed. Reported so the status bar can redraw without the
    /// caller inspecting the router.
    ModeChanged(Mode),
    /// A chord prefix: more keys may follow, and nothing should happen yet.
    Pending(String),
    /// A half-typed chord the user abandoned with `<Esc>`.
    ///
    /// Distinct from [`Self::Unbound`] because the two are different facts and
    /// the status row should not say the same thing about them: one is "that
    /// key combination means nothing here", the other is "you changed your
    /// mind". A chord is **never** abandoned by a clock — `InputRouter::key`
    /// is where that is decided, named rather than linked because it is
    /// private and `cargo doc` refuses a public item linking into one.
    Cancelled(String),
    /// Bound to nothing in this mode, and deliberately swallowed. Reported
    /// rather than silently dropped so `view.which_key` has something to say.
    Unbound(String),
    /// A key for an overlay that has the keyboard: see
    /// [`InputRouter::set_capture`].
    ///
    /// Decoded rather than raw, because what is on the other end is a line
    /// editor or a list and both of them think in keys. It is the one
    /// `Dispatch` that is *not* a decision about the keymap.
    Typed(Key),
    /// A mouse report, for the caller to route by position.
    Mouse(MouseEvent),
    /// A bracketed paste's contents.
    Paste(Vec<u8>),
    /// The terminal gained or lost focus.
    Focus(bool),
    /// `<Esc>` closed a read-only panel and did nothing else.
    ///
    /// Only while [`InputRouter::set_dismissable`] says such a panel is up.
    /// Without it that `<Esc>` went on to do what it does underneath — leave
    /// normal mode, or reach the pane — so the *next* key, meant as a command,
    /// was typed into whatever the view showed: an agent's `[y/N]` included.
    Dismissed,
}

/// Decodes input and routes it to a pane or an action.
#[derive(Debug)]
pub struct InputRouter {
    decoder: InputDecoder,
    keymap: Keymap,
    mode: Mode,
    /// Keys of a chord in progress.
    pending: Vec<Key>,
    /// The binding `pending` would fire **if nothing continued it**.
    ///
    /// Set when a chord is both a complete binding and the prefix of a longer
    /// one — `[` is `mode.copy` and also the front of `[ a` and `[ w`, which is
    /// the only such collision in the default keymap. Firing the short one at
    /// once makes the long ones unreachable, which is what artm did and what
    /// `artm keys check` reported as `Ambiguous`; waiting for ever would make
    /// `[` dead. So it waits with its answer in hand and spends it on the first
    /// key that cannot continue the chord.
    fallback: Option<(String, u32)>,
    /// Dispatches a key produced *before* its own, in order.
    ///
    /// Exactly one thing fills this: a resolved [`Self::fallback`], which fires
    /// and is then followed by the key that ended the chord, re-read from
    /// scratch in whatever mode the fallback left behind. `key` returns one
    /// outcome, so the earlier of the two is handed over here rather than by
    /// changing that signature for one case.
    deferred: Vec<Dispatch>,
    /// A count prefix being typed, as in `3j`.
    count: Option<u32>,
    /// A count has gone over [`MAX_COUNT`] and the digits still arriving are
    /// the tail of it. See where it is set.
    count_overflowed: bool,
    /// Armed by `literal_next`: the next key goes to the pane whatever it is.
    literal_armed: bool,
    /// Inside a one-shot prefix chord, started from insert or normal mode. The
    /// keys so far are in `pending`, and they resolve against the **normal**
    /// mode's bindings, leader ones first; when the chord resolves, the mode it
    /// was started in resumes. See the module doc.
    oneshot: bool,
    /// Keys the program in the focused pane has declared it needs, by source.
    reserved: BTreeMap<String, Vec<Key>>,
    respect_reserve: bool,
    count_enabled: bool,
    /// Whether the pane's child has cursor keys in application mode, which
    /// changes how a re-encoded arrow key must be spelled.
    app_cursor_keys: bool,
    /// An overlay has the keyboard: every key is handed back as
    /// [`Dispatch::Typed`]. See [`InputRouter::set_capture`].
    capture: bool,
    /// A panel that only *reads* is up: the next `<Esc>` closes it and is
    /// spent. See [`InputRouter::set_dismissable`].
    dismissable: bool,
    /// Where the focus is, which is what a binding's `when` clause is
    /// evaluated against. See [`InputRouter::set_focus`].
    focus: Focus,
    /// What the terminal has said about being light or dark.
    ///
    /// The replies arrive interleaved with the user's typing, so they arrive
    /// here; and they are **consumed**, never forwarded, because artm asked the
    /// question and the pane's child did not. A child's own query reaches the
    /// daemon's emulator rather than this decoder.
    appearance: AppearanceProbe,
}

/// A count prefix above this is refused rather than honoured.
///
/// `9999j` is a typo, not an intention, and a client that honours it spends a
/// visible fraction of a second doing something the user has to undo.
const MAX_COUNT: u32 = 1000;

impl InputRouter {
    #[must_use]
    pub fn new(keymap: Keymap, respect_reserve: bool, count_enabled: bool) -> Self {
        Self {
            decoder: InputDecoder::new(),
            keymap,
            mode: Mode::default(),
            pending: Vec::new(),
            fallback: None,
            deferred: Vec::new(),
            count: None,
            count_overflowed: false,
            literal_armed: false,
            oneshot: false,
            reserved: BTreeMap::new(),
            respect_reserve,
            count_enabled,
            app_cursor_keys: false,
            capture: false,
            dismissable: false,
            // The workbench opens with the view focused, so that is what a
            // fresh router believes. A client that told it otherwise would be
            // one whose first keystroke resolved against the wrong pane.
            focus: Focus::View,
            appearance: AppearanceProbe::new(),
        }
    }

    /// Build from a loaded configuration.
    ///
    /// `ui.mouse` decides whether a mouse report becomes an event here or stays
    /// bytes bound for the pane: only
    /// [`MouseMode::Artm`](artm_config::schema::MouseMode::Artm) means artm
    /// itself is going to act on the mouse. See
    /// [`InputDecoder::set_decode_mouse`](artm_term::InputDecoder::set_decode_mouse).
    #[must_use]
    pub fn from_config(loaded: &artm_config::Loaded) -> Self {
        let pt = &loaded.config.keymap.passthrough;
        let mut router = Self::new(
            loaded.keymap.clone(),
            pt.respect_pane_reserve,
            loaded.config.keymap.count_enabled,
        );
        router
            .decoder
            .set_decode_mouse(loaded.config.ui.mouse == artm_config::schema::MouseMode::Artm);
        router
    }

    /// Decode mouse reports into events, or pass their bytes to the pane.
    ///
    /// Settable after construction because under
    /// [`MouseMode::Auto`](artm_config::schema::MouseMode::Auto) the answer
    /// changes with the focused pane: artm decodes while the pane's child has
    /// asked for nothing, and stops the moment one asks, so that the bytes
    /// reach the program that wants them **unchanged**.
    ///
    /// Doing this at construction and leaving it was the bug: a decoder that
    /// decoded always would swallow every report once a child took the mouse,
    /// because an event artm declines to act on is an event nobody forwards.
    pub fn set_decode_mouse(&mut self, decode: bool) {
        self.decoder.set_decode_mouse(decode);
    }

    #[must_use]
    pub const fn mode(&self) -> Mode {
        self.mode
    }

    #[must_use]
    pub const fn keymap(&self) -> &Keymap {
        &self.keymap
    }

    /// Whether a chord is in progress, so the caller knows to arm the timeout.
    #[must_use]
    pub fn is_pending(&self) -> bool {
        !self.pending.is_empty() || self.oneshot || self.decoder.is_mid_sequence()
    }

    /// Whether the decoder is holding the front of a sequence — a lone `Esc`
    /// or half an escape sequence — which only a clock can release. Unlike
    /// [`Self::is_pending`], a half-typed chord does not count: it waits for
    /// a key, not for a deadline.
    #[must_use]
    pub fn holds_bytes(&self) -> bool {
        self.decoder.is_mid_sequence()
    }

    /// The chord so far, for a which-key popup.
    ///
    /// A one-shot chord is spelled as it was *typed* — the prefix, then the
    /// keys — rather than as it is looked up, which is the leader then the
    /// keys. With both defaulting to `<C-Space>` those are the same string;
    /// they come apart the moment someone configures a leader of their own,
    /// and the status row has to agree with their fingers rather than with the
    /// lookup.
    #[must_use]
    pub fn pending_chord(&self) -> String {
        if self.oneshot {
            let prefix = self.keymap.prefix.map_or_else(String::new, |k| k.to_string());
            if self.pending.is_empty() {
                return prefix;
            }
            return format!("{prefix} {}", Chord(self.pending.clone()));
        }
        Chord(self.pending.clone()).to_string()
    }

    /// The chord so far as *keys*, which is what a menu of what may follow it
    /// is looked up by.
    ///
    /// The lookup spelling rather than the typed one — a one-shot chord is the
    /// leader and then the keys — because this is the prefix
    /// [`crate::help::menu`] filters on, and the keymap has the leader's
    /// bindings under the leader whichever mode the chord was started from.
    /// Empty when nothing is half-typed, which is how a caller tells a chord in
    /// progress from a decoder holding the front of an escape sequence — and
    /// also right after the prefix, where the chord is open but has no keys
    /// yet, so a caller asks [`Self::in_oneshot`] as well.
    #[must_use]
    pub fn pending_keys(&self) -> Vec<Key> {
        if self.oneshot {
            let mut keys = vec![self.keymap.leader];
            keys.extend(self.pending.iter().copied());
            if self.keymap.is_partial_live(Mode::Normal, &keys, self.focus) {
                return keys;
            }
            // No `<leader>` binding continues it, so the chord is the bare
            // normal-mode one — which, with the defaults, it always is. Empty
            // right after the prefix: everything in normal mode follows.
            return self.pending.clone();
        }
        self.pending.clone()
    }

    /// Whether a one-shot prefix chord is open.
    #[must_use]
    pub const fn in_oneshot(&self) -> bool {
        self.oneshot
    }

    /// Whether the terminal is light, dark, or has not said.
    ///
    /// `Unknown` until a reply arrives, and `Unknown` forever on a terminal
    /// that implements neither query — which is the honest answer and not a
    /// placeholder for `Dark`. artm has no palette to spend this on yet, so
    /// this accessor is where the capability stops; see
    /// [artm-term's SPEC](../../artm-term/SPEC.md) for what the first caller
    /// will need from it.
    #[must_use]
    pub fn appearance(&self) -> Appearance {
        self.appearance.appearance()
    }

    /// The probe behind [`Self::appearance`], for a caller that also wants the
    /// background colour or wants to know whether the answer was reported or
    /// inferred.
    #[must_use]
    pub const fn appearance_probe(&self) -> &AppearanceProbe {
        &self.appearance
    }

    /// Hand every key to the caller until this is turned off.
    ///
    /// The strongest claim on the keyboard in this client, and the one an
    /// overlay with a cursor in it needs. While it is on, every decoded key
    /// comes back as [`Dispatch::Typed`]: the keymap is not consulted, the
    /// mode is not consulted, and — the part that matters — **the passthrough
    /// list is not consulted either**. That list exists so artm never eats the
    /// `<C-c>` that would have stopped a runaway command, and it is checked
    /// before the keymap for exactly that reason; a line editor has to
    /// override it, because a `<C-c>` the user pressed to abandon a prompt must
    /// not arrive in the agent's shell, and an `<Esc>` that reached vim would
    /// leave the prompt on the screen with no way out.
    ///
    /// The mode is deliberately *not* changed. Capture is a claim on the
    /// keyboard rather than a mode: the overlay that turned it on turns it off
    /// again, and the mode the user was in is the mode they come back to.
    /// Whatever was half-typed is abandoned — the chord that opened the overlay
    /// has resolved, and a count or a pending prefix surviving behind a box
    /// would fire on the first key after it closed.
    ///
    /// Nothing in this module can get out of capture on its own; see
    /// [`crate::prompt`] for why that cannot strand the user.
    pub fn set_capture(&mut self, on: bool) {
        self.capture = on;
        self.pending.clear();
        self.count = None;
        self.count_overflowed = false;
        self.literal_armed = false;
        self.oneshot = false;
    }

    /// Say whether a panel that only reads — the key menu, the event log —
    /// is on the screen.
    ///
    /// Those panels do not take the keyboard: the key that dismisses them
    /// still does its job, which is what keeps `<C-Space> ?` free to close.
    /// `<Esc>` is the exception. It is the key everyone presses to close a
    /// box, and passing it on meant normal mode's `<Esc>` *also* left normal
    /// mode, so the next letter went to the pane. While this is set a plain
    /// `<Esc>`, with no chord or count half-typed, becomes
    /// [`Dispatch::Dismissed`] and nothing more.
    ///
    /// Cleared by the first key that resolves to anything, because that key
    /// closed the panel: a later `<Esc>` in the same read is the user's own.
    pub fn set_dismissable(&mut self, on: bool) {
        self.dismissable = on;
    }

    /// Whether an overlay currently has the keyboard.
    #[must_use]
    pub const fn is_capturing(&self) -> bool {
        self.capture
    }

    /// Say which pane has the focus, so `when` clauses can be evaluated.
    ///
    /// **This is `keymap.bind`'s `when` clause getting its consumer.**
    /// `BindSpec::when` has been parsed, merged and validated since the schema
    /// was written and read by nothing; this is the fact it is read against.
    ///
    /// A *fact*, not a mode. The focus moves on its own — `h`, `l`, a mouse
    /// click, and `<leader> n` landing on an agent — so a `Mode::Sidebar` tied
    /// to it would have an indicator that lies, which is why
    /// [artm-config's SPEC](../../artm-config/SPEC.md) rejected one. Nothing
    /// about the mode, the chord in progress or the count changes when the
    /// focus does: a binding that was live a moment ago is simply not found
    /// now, and a key that is not found outside insert mode is swallowed and
    /// reported as unbound. A half-typed chord is deliberately *not* cleared,
    /// because nothing in this client moves the focus mid-chord.
    pub fn set_focus(&mut self, focus: Focus) {
        self.focus = focus;
    }

    /// Where this router believes the focus is.
    #[must_use]
    pub const fn focus(&self) -> Focus {
        self.focus
    }

    /// Resolve the keys typed after the prefix, which are the leader's chords.
    fn oneshot_key(&mut self, key: Key) -> KeyOutcome {
        // `<Esc>` abandons it, the same as any other chord, and leaves insert
        // mode as it found it. This lives here as well as in `key` because a
        // one-shot chord is resolved in its own function and never reaches the
        // other check — the way the old timeout had to be handled twice too.
        if key == Key::plain(KeyCode::Esc) {
            let chord = self.pending_chord();
            self.oneshot = false;
            self.pending.clear();
            self.count = None;
            return KeyOutcome::Consumed(Some(Dispatch::Cancelled(chord)));
        }
        // The prefix again (which is the mode switch by default) is the sticky
        // switch: one tap is a chord, two toggles between insert and normal.
        // No timeout decides it, because a mode that depends on how fast you
        // type is a mode you cannot trust.
        if self.pending.is_empty()
            && (Some(key) == self.keymap.prefix || key == self.keymap.mode_switch)
        {
            self.oneshot = false;
            let next = if self.mode == Mode::Insert { Mode::Normal } else { Mode::Insert };
            self.set_mode(next);
            return KeyOutcome::Consumed(Some(Dispatch::ModeChanged(next)));
        }
        self.pending.push(key);
        // A user's own `<leader> …` binding first, then the bare normal-mode
        // binding, which is where every default lives: `<C-Space> h` is `h`.
        // A leader chord still being typed holds the chord open rather than
        // letting a bare binding of its first key fire underneath it.
        let mut led = vec![self.keymap.leader];
        led.extend(self.pending.iter().copied());
        let led = Chord(led);
        let bare = Chord(self.pending.clone());
        let found = self.keymap.live(Mode::Normal, &led, self.focus).or_else(|| {
            if self.keymap.is_partial_live(Mode::Normal, &led.0, self.focus) {
                None
            } else {
                self.keymap.live(Mode::Normal, &bare, self.focus)
            }
        });

        if let Some(binding) = found {
            let action = binding.action.clone();
            self.oneshot = false;
            self.pending.clear();
            // A `mode.*` action from a one-shot chord still changes the mode:
            // the user asked for a mode, and returning to insert instead would
            // swallow the request.
            if let Some(next) = mode_action(&action) {
                self.set_mode(next);
                return KeyOutcome::Consumed(Some(Dispatch::ModeChanged(next)));
            }
            return KeyOutcome::Consumed(Some(Dispatch::Action { action, count: 1 }));
        }
        if self.keymap.is_partial_live(Mode::Normal, &led.0, self.focus)
            || self.keymap.is_partial_live(Mode::Normal, &bare.0, self.focus)
        {
            return KeyOutcome::Consumed(Some(Dispatch::Pending(self.pending_chord())));
        }
        let text = self.pending_chord();
        self.oneshot = false;
        self.pending.clear();
        KeyOutcome::Consumed(Some(Dispatch::Unbound(text)))
    }

    pub fn set_mode(&mut self, mode: Mode) {
        self.mode = mode;
        self.pending.clear();
        // A fallback belongs to a chord in a mode; leaving one behind would
        // spend the old mode's binding on the new mode's first key.
        self.fallback = None;
        self.count = None;
        self.count_overflowed = false;
        self.oneshot = false;
    }

    pub fn set_app_cursor_keys(&mut self, on: bool) {
        self.app_cursor_keys = on;
    }

    /// Declare the keys the program in the focused pane reserves.
    ///
    /// Supplied at run time rather than read from config, which is the change
    /// artm-config made this run: the reserve list belongs to whatever is
    /// running in the pane right now, and that changes every time the agent
    /// opens an editor.
    pub fn reserve(&mut self, source: impl Into<String>, keys: Vec<Key>) {
        self.reserved.insert(source.into(), keys);
    }

    pub fn clear_reserve(&mut self) {
        self.reserved.clear();
    }

    /// Every problem `artm keys check` would report for the current pane.
    #[must_use]
    pub fn problems(&self) -> Vec<artm_config::KeyProblem> {
        self.keymap.check(&self.reserved)
    }

    /// Whether a key must reach the pane whatever the keymap says.
    fn is_passthrough(&self, key: Key) -> bool {
        if self.keymap.passthrough.contains(&key) {
            return true;
        }
        self.respect_reserve && self.reserved.values().any(|keys| keys.contains(&key))
    }

    /// Feed raw bytes from the terminal.
    ///
    /// The fast path returns the slice verbatim; see the module doc for why
    /// that matters and what the slow path costs.
    pub fn feed(&mut self, bytes: &[u8]) -> Vec<Dispatch> {
        // The fast path forwards `bytes` itself, which is only the whole story
        // when the decoder was not already holding the front of a sequence from
        // an earlier feed. A terminal is free to deliver `\x1b[` and `A` in two
        // reads, and forwarding the second read verbatim sends the pane a bare
        // `A` where an arrow key was pressed.
        let straddles_a_feed = self.decoder.is_mid_sequence();
        let mut events = Vec::new();
        self.decoder.feed(bytes, &mut events);
        if events.is_empty() {
            return Vec::new();
        }
        // The same hazard at the other end: a read that *ends* mid-sequence
        // leaves the decoder holding its tail, and forwarding `bytes` verbatim
        // would send that tail now and the whole key again when the rest
        // arrives -- `x\x1b` became `x\x1b\x1b`, a split UTF-8 character
        // became mojibake. Only a feed the decoder consumed completely, from a
        // clean start, may take the fast path.
        let holds_a_tail = self.decoder.is_mid_sequence();

        let mut out = Vec::new();
        let mut pass: Vec<u8> = Vec::new();
        let mut consumed_anything = false;

        for event in &events {
            match event {
                InputEvent::Key(key) => {
                    let outcome = self.key(*key);
                    // A chord that resolved its shorter self on this key emitted
                    // that first; it goes out before whatever the key then did.
                    if !self.deferred.is_empty() {
                        consumed_anything = true;
                        if !pass.is_empty() {
                            out.push(Dispatch::ToPane(std::mem::take(&mut pass)));
                        }
                        out.append(&mut self.deferred);
                    }
                    match outcome {
                        KeyOutcome::Pass => {
                            pass.extend_from_slice(&artm_term::encode(*key, self.app_cursor_keys))
                        }
                        KeyOutcome::Consumed(d) => {
                            consumed_anything = true;
                            if !pass.is_empty() {
                                out.push(Dispatch::ToPane(std::mem::take(&mut pass)));
                            }
                            if let Some(d) = d {
                                out.push(d);
                            }
                        }
                    }
                }
                InputEvent::Raw(raw) => {
                    if self.capture {
                        // An overlay has the keyboard, so a sequence artm's
                        // decoder cannot name is swallowed rather than
                        // forwarded. While a prompt is up the pane behind it
                        // receives nothing at all, and "nothing at all" cannot
                        // have an exception for the bytes artm failed to
                        // understand.
                        consumed_anything = true;
                        continue;
                    }
                    pass.extend_from_slice(raw);
                }
                InputEvent::Paste(content) => {
                    consumed_anything = true;
                    if !pass.is_empty() {
                        out.push(Dispatch::ToPane(std::mem::take(&mut pass)));
                    }
                    out.push(Dispatch::Paste(content.clone()));
                }
                InputEvent::Mouse(m) => {
                    consumed_anything = true;
                    if !pass.is_empty() {
                        out.push(Dispatch::ToPane(std::mem::take(&mut pass)));
                    }
                    out.push(Dispatch::Mouse(*m));
                }
                InputEvent::Focus(f) => {
                    consumed_anything = true;
                    if !pass.is_empty() {
                        out.push(Dispatch::ToPane(std::mem::take(&mut pass)));
                    }
                    out.push(Dispatch::Focus(*f));
                }
                // artm's own question, so artm's own answer: recorded here and
                // not forwarded. No `Dispatch` for it, because nothing in this
                // tree can act on it yet -- artm has no palette, only index
                // constants at their call sites -- and a dispatch nobody
                // handles is worse than an accessor nobody calls.
                InputEvent::Appearance(_) | InputEvent::Background(_) => {
                    consumed_anything = true;
                    self.appearance.observe(event);
                }
            }
        }

        if !pass.is_empty() {
            // The fast path: artm took nothing out of this buffer, so the
            // buffer goes to the pane exactly as the terminal wrote it. No
            // re-encoding, and an unfamiliar sequence survives intact.
            if consumed_anything || straddles_a_feed || holds_a_tail {
                out.push(Dispatch::ToPane(pass));
            } else {
                out.push(Dispatch::ToPane(bytes.to_vec()));
            }
        }
        out
    }

    /// Flush a lone `Esc` once the chord timeout expires.
    pub fn flush_timeout(&mut self) -> Vec<Dispatch> {
        let mut events = Vec::new();
        self.decoder.flush_timeout(&mut events);
        let mut out = Vec::new();
        for event in events {
            if let InputEvent::Key(key) = event {
                let outcome = self.key(key);
                out.append(&mut self.deferred);
                match outcome {
                    KeyOutcome::Pass => {
                        out.push(Dispatch::ToPane(artm_term::encode(key, self.app_cursor_keys)));
                    }
                    KeyOutcome::Consumed(Some(d)) => out.push(d),
                    KeyOutcome::Consumed(None) => {}
                }
            }
        }
        // **A chord is not resolved here, and that is the point of this
        // method's name.** What it flushes is the *decoder*: a lone `<Esc>`
        // byte that has to be told apart from the front of an escape sequence,
        // which is a fact about bytes and needs a clock. A half-typed *chord*
        // is a fact about intent and does not: it waits for a key that
        // completes it, a key that cannot continue it, or the `<Esc>` that
        // abandons it. This used to clear `pending` after `keymap.timeout`,
        // which threw a leader away under a user who was reading the which-key
        // panel that leader had raised.
        out
    }

    fn key(&mut self, key: Key) -> KeyOutcome {
        if self.dismissable
            && !self.capture
            && !self.literal_armed
            && !self.oneshot
            && self.pending.is_empty()
            && key == Key::plain(KeyCode::Esc)
        {
            self.dismissable = false;
            self.count = None;
            self.count_overflowed = false;
            return KeyOutcome::Consumed(Some(Dispatch::Dismissed));
        }
        let outcome = self.resolve(key);
        // A chord still being typed is somebody reading the panel, which
        // stays up; anything else closed it.
        if !matches!(outcome, KeyOutcome::Consumed(Some(Dispatch::Pending(_)))) {
            self.dismissable = false;
        }
        outcome
    }

    fn resolve(&mut self, key: Key) -> KeyOutcome {
        // First, ahead of the passthrough list and of every mode: an overlay
        // with the keyboard has it completely. See [`Self::set_capture`].
        if self.capture {
            return KeyOutcome::Consumed(Some(Dispatch::Typed(key)));
        }
        if self.literal_armed {
            self.literal_armed = false;
            return KeyOutcome::Pass;
        }

        if self.mode == Mode::Insert {
            if self.oneshot {
                return self.oneshot_key(key);
            }
            // Before the mode switch, and by default they are the same key: one
            // tap opens a chord, two enters normal mode. A prefix that lost
            // this race would make the mode switch unreachable.
            if Some(key) == self.keymap.prefix {
                self.oneshot = true;
                return KeyOutcome::Consumed(Some(Dispatch::Pending(self.pending_chord())));
            }
            // The mode switch is the one key artm takes out of insert mode
            // unconditionally, which is why it is `<C-Space>` and not `Esc`:
            // vim runs inside panes and an Esc-based switch makes every Esc
            // wait for the chord timeout.
            if key == self.keymap.mode_switch {
                self.set_mode(Mode::Normal);
                return KeyOutcome::Consumed(Some(Dispatch::ModeChanged(Mode::Normal)));
            }
            // Before the keymap, on purpose. See the module doc.
            if self.is_passthrough(key) {
                return KeyOutcome::Pass;
            }
        } else if self.mode == Mode::Normal && self.oneshot {
            return self.oneshot_key(key);
        } else if self.mode == Mode::Normal
            && self.pending.is_empty()
            && Some(key) == self.keymap.prefix
            && self.keymap.live(Mode::Normal, &Chord(vec![key]), self.focus).is_none()
        {
            // The same two keys in normal mode as from a shell prompt:
            // `<C-Space> h` moves left wherever you are, and a second tap goes
            // back to insert. A user who bound the prefix itself in normal
            // mode keeps that binding.
            self.oneshot = true;
            self.count = None;
            return KeyOutcome::Consumed(Some(Dispatch::Pending(self.pending_chord())));
        } else if let Some(literal) = self.keymap.literal_next
            && key == literal
        {
            self.literal_armed = true;
            return KeyOutcome::Consumed(None);
        } else if key == self.keymap.mode_switch
            && self.pending.is_empty()
            && self.keymap.live(self.mode, &Chord(vec![key]), self.focus).is_none()
            && !self.keymap.is_partial_live(self.mode, &[key], self.focus)
        {
            // The way out of a mode that has nothing bound to get out of it.
            //
            // Outside insert mode every unbound key is swallowed, so a mode
            // with no `mode.*` binding is a one-way door and the only way back
            // is to kill the client. The default keymap no longer has one —
            // artm-config binds `<Esc>` and `q` out of every mode it can enter,
            // and `Keymap::check` reports a keymap that strands you — but a
            // user's own `keymap.toml` can still unbind those, so the mode
            // switch is the floor rather than a convenience.
            //
            // The three conditions are what keep it from stealing a key that
            // means something: in normal mode `<C-Space>` is the leader and
            // opens a chord, which is a binding or a partial one, so this arm
            // is never reached there. Mid-chord it is not reached either; that
            // key resolves as unbound, clears the chord, and a second press
            // lands here.
            self.set_mode(Mode::Insert);
            return KeyOutcome::Consumed(Some(Dispatch::ModeChanged(Mode::Insert)));
        }

        // A count prefix, in modes that have one.
        if self.mode != Mode::Insert
            && self.count_enabled
            && self.pending.is_empty()
            && let KeyCode::Char(c) = key.code
            && key.mods.is_empty()
            && c.is_ascii_digit()
            && (self.count_overflowed || !(c == '0' && self.count.is_none()))
        {
            if self.count_overflowed {
                // The rest of the digits the user was already typing when the
                // count went over the cap. Swallowed, and silently: one
                // refusal per run of digits rather than one per keystroke.
                // Without this the run restarts a fresh count from the digits
                // after the cap was hit, so `99999j` moved nine panes -- the
                // partial application the refusal exists to prevent.
                return KeyOutcome::Consumed(None);
            }
            let digit = u32::from(c as u8 - b'0');
            let next = self.count.unwrap_or(0).saturating_mul(10).saturating_add(digit);
            if next <= MAX_COUNT {
                self.count = Some(next);
                return KeyOutcome::Consumed(None);
            }
            // Over the cap: forget the whole count rather than silently
            // honouring a prefix of what was typed.
            self.count = None;
            self.count_overflowed = true;
            return KeyOutcome::Consumed(Some(Dispatch::Unbound(format!("{next}"))));
        }
        // Any other key ends the run of digits, refused or not.
        self.count_overflowed = false;

        // `<Esc>` abandons a chord in progress, and it is the only thing that
        // does. A half-typed chord used to be discarded by `keymap.timeout`
        // after 600 ms — so a leader pressed while reading the which-key panel
        // it raised was thrown away underneath the reader. It now waits
        // indefinitely: a chord ends when a key completes it, when a key
        // cannot continue it, or when the user says so here.
        //
        // Checked before the key joins the chord, because `<Esc>` is otherwise
        // an ordinary chord key: pushed, found to be bound to nothing, and
        // reported as unbound, which says the wrong thing about a deliberate
        // cancellation.
        if (!self.pending.is_empty() || self.oneshot) && key == Key::plain(KeyCode::Esc) {
            let chord = self.pending_chord();
            self.pending.clear();
            self.fallback = None;
            self.oneshot = false;
            self.count = None;
            self.count_overflowed = false;
            return KeyOutcome::Consumed(Some(Dispatch::Cancelled(chord)));
        }

        self.pending.push(key);
        let chord = Chord(self.pending.clone());

        if let Some(binding) = self.keymap.live(self.mode, &chord, self.focus) {
            // Complete, but also the front of something longer: hold the answer
            // rather than spending it, or the longer chord can never be typed.
            // `self.count` is read and **not taken**, because the chord is not
            // over and a count belongs to whichever binding finally fires.
            if self.keymap.is_partial_live(self.mode, &self.pending, self.focus) {
                self.fallback = Some((binding.action.clone(), self.count.unwrap_or(1)));
                return KeyOutcome::Consumed(Some(Dispatch::Pending(chord.to_string())));
            }
            let action = binding.action.clone();
            let count = self.count.take().unwrap_or(1);
            self.pending.clear();
            self.fallback = None;
            // A `mode.*` action is handled here rather than handed back, so
            // the router's own mode and the caller's view of it cannot drift.
            if let Some(next) = mode_action(&action) {
                self.set_mode(next);
                return KeyOutcome::Consumed(Some(Dispatch::ModeChanged(next)));
            }
            return KeyOutcome::Consumed(Some(Dispatch::Action { action, count }));
        }

        if self.keymap.is_partial_live(self.mode, &self.pending, self.focus) {
            return KeyOutcome::Consumed(Some(Dispatch::Pending(chord.to_string())));
        }

        // Nothing continues this chord. If a shorter prefix of it was itself a
        // binding, that is what the user asked for: fire it, then read this key
        // again from scratch — in the mode the fallback may just have entered,
        // so `[` then `j` is copy mode *and* a line down, with no key eaten and
        // nothing waiting on a clock.
        if let Some((action, count)) = self.fallback.take() {
            self.pending.clear();
            if let Some(next) = mode_action(&action) {
                self.set_mode(next);
                self.deferred.push(Dispatch::ModeChanged(next));
            } else {
                self.count = None;
                self.deferred.push(Dispatch::Action { action, count });
            }
            return self.key(key);
        }

        let text = chord.to_string();
        self.pending.clear();
        self.count = None;
        if self.mode == Mode::Insert {
            // Nothing bound: insert mode forwards it.
            KeyOutcome::Pass
        } else {
            // Any other mode swallows it. The user left the pane's input
            // context deliberately, and letting a stray `q` reach a shell
            // from copy mode would be worse than doing nothing.
            KeyOutcome::Consumed(Some(Dispatch::Unbound(text)))
        }
    }
}

/// What a key did.
enum KeyOutcome {
    /// Not artm's: the pane gets it.
    Pass,
    /// artm took it, with or without something to report.
    Consumed(Option<Dispatch>),
}

/// The mode a `mode.*` action switches to.
fn mode_action(action: &str) -> Option<Mode> {
    let name = action.strip_prefix("mode.")?;
    // The action spelling is snake_case and `Mode::parse` takes kebab-case,
    // because one is a Rust-flavoured identifier and the other is what a
    // config file writes. Translating here rather than in artm-config keeps
    // the config spelling stable.
    Mode::parse(&name.replace('_', "-")).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn keymap() -> Keymap {
        Keymap::resolve(&artm_config::KeymapConfig::default()).expect("the defaults must resolve")
    }

    fn router() -> InputRouter {
        InputRouter::new(keymap(), true, true)
    }

    /// A router with `keymap.prefix` unset: ADR-0007 as originally written,
    /// where the first tap of the mode switch is the mode switch.
    ///
    /// The three tests below predate the one-shot prefix and are about the
    /// *mode switch*, which is a different key's job even though the default
    /// configuration gives both jobs to `<C-Space>`. Retargeted rather than
    /// deleted: a user who sets `prefix = ""` gets exactly this, and it is
    /// still the behaviour the ADR promises.
    fn modal() -> InputRouter {
        let mut map = keymap();
        map.prefix = None;
        InputRouter::new(map, true, true)
    }

    fn normal() -> InputRouter {
        let mut r = router();
        r.set_mode(Mode::Normal);
        r
    }

    /// Normal mode under a keymap with multi-key chords in it, for the tests
    /// about how chords wait and resolve.
    ///
    /// The defaults have almost none left — every action is one key after the
    /// prefix — but a user's `keymap.toml` can add them, and `[` being both a
    /// binding and the front of `[ a` is the case the fallback exists for.
    fn chorded() -> InputRouter {
        let bind = |keys: &str, action: &str| artm_config::schema::BindSpec {
            keys: keys.to_owned(),
            action: action.to_owned(),
            ..artm_config::schema::BindSpec::default()
        };
        let cfg = artm_config::KeymapConfig {
            bind: vec![
                bind("g t", "tab.next"),
                bind("g T", "tab.prev"),
                bind("[ a", "agent.prev_pane"),
                bind("] a", "agent.next_pane"),
                bind("<leader> x", "run.kill"),
            ],
            ..artm_config::KeymapConfig::default()
        };
        let mut r = InputRouter::new(Keymap::resolve(&cfg).expect("resolves"), true, true);
        r.set_mode(Mode::Normal);
        r
    }

    fn only_pane(d: &[Dispatch]) -> Vec<u8> {
        match d {
            [Dispatch::ToPane(b)] => b.clone(),
            other => panic!("expected exactly one ToPane, got {other:?}"),
        }
    }

    // ------------------------------------------------------- the when clause

    /// `when = { focus = "tree" }`, through the router: the same keystroke is
    /// an action in the sidebar and nothing at all in the view. If this
    /// regresses, either `d` closes something from the view or it stops
    /// working where the cursor is.
    #[test]
    fn a_focus_scoped_binding_fires_in_its_pane_and_is_swallowed_in_the_other() {
        let mut r = normal();
        r.set_focus(Focus::Tree);
        assert_eq!(
            r.feed(b"d"),
            vec![Dispatch::Action { action: "tree.close".to_owned(), count: 1 }],
            "live with the sidebar focused"
        );

        r.set_focus(Focus::View);
        assert_eq!(
            r.feed(b"d"),
            vec![Dispatch::Unbound("d".to_owned())],
            "and in the view it is swallowed and reported, not forwarded to the pane"
        );
    }

    /// The closing sequence, and the one key that must not change with it.
    /// `<C-d>` at a shell prompt is how a user ends their shell, and the
    /// passthrough list is checked before the keymap *in insert mode only* —
    /// which is what lets a `<C-d>` chord exist in normal mode at all.
    #[test]
    fn c_d_twice_detaches_in_normal_mode_and_a_single_c_d_in_insert_is_still_an_eof() {
        let mut r = normal();
        assert_eq!(
            r.feed(b"\x04"),
            vec![Dispatch::Pending("<C-d>".to_owned())],
            "one <C-d> opens a chord rather than detaching"
        );
        assert_eq!(
            r.feed(b"\x04"),
            vec![Dispatch::Action { action: "client.detach".to_owned(), count: 1 }]
        );

        // A single one that is not continued resolves to nothing, because the
        // chord is not a binding of its own.
        let mut r = normal();
        let _ = r.feed(b"\x04");
        assert_eq!(r.feed(b"z"), vec![Dispatch::Unbound("<C-d> z".to_owned())]);

        // And insert mode, which is the half that must not move.
        let mut r = router();
        assert_eq!(r.mode(), Mode::Insert);
        assert_eq!(only_pane(&r.feed(b"\x04")), b"\x04", "the EOF reaches the pane untouched");
        assert_eq!(only_pane(&r.feed(b"\x04\x04")), b"\x04\x04", "twice over, too");
    }

    // ------------------------------------------------- the terminal's replies

    /// artm asked the question, so artm keeps the answer. If a reply were
    /// forwarded, the pane's child would be handed `\x1b[?997;1n` as if the
    /// user had typed it — which at a shell prompt is a line of garbage on the
    /// command line, arriving every time the user changes their terminal theme.
    #[test]
    fn an_appearance_reply_is_recorded_and_never_reaches_the_pane() {
        let mut r = router();
        assert_eq!(r.appearance(), Appearance::Unknown, "nothing has been asked yet");

        let out = r.feed(b"\x1b[?997;2n");
        assert!(out.is_empty(), "the reply is artm's, not the pane's: {out:?}");
        assert_eq!(r.appearance(), Appearance::Light);
        assert!(r.appearance_probe().is_authoritative());

        // And the typing either side of it still gets through, in order.
        let out = r.feed(b"a\x1b]11;rgb:00/00/00\x07b");
        assert_eq!(only_pane(&out), b"ab");
        assert_eq!(
            r.appearance(),
            Appearance::Light,
            "a later inference must not overrule the terminal's own answer"
        );
        assert_eq!(r.appearance_probe().background(), Some(artm_term::Rgb::new(0, 0, 0)));
    }

    // ------------------------------------------------- the one-shot prefix

    /// The point of it: a normal-mode action, from the shell, in two keys.
    #[test]
    fn the_prefix_runs_a_normal_mode_action_from_insert_mode_and_stays_in_insert() {
        let mut r = router();
        assert_eq!(r.mode(), Mode::Insert, "a client starts where the typing goes");
        let opened = r.feed(b"\x00");
        assert!(
            matches!(opened.as_slice(), [Dispatch::Pending(c)] if c == "<C-Space>"),
            "the prefix must open a chord and show it: {opened:?}"
        );
        assert!(r.is_pending() && r.in_oneshot());

        let done = r.feed(b"n");
        match done.as_slice() {
            [Dispatch::Action { action, count }] => {
                assert_eq!(action, "agent.focus_next_awaiting");
                assert_eq!(*count, 1);
            }
            other => panic!("expected the action, got {other:?}"),
        }
        assert_eq!(r.mode(), Mode::Insert, "and typing resumes without asking");
        assert!(!r.is_pending());
    }

    /// What the flat keymap is for: pane motion is two keys from a shell
    /// prompt, not three. `<C-Space> h`, and typing resumes.
    #[test]
    fn the_prefix_then_hjkl_moves_between_panes_from_insert_mode() {
        for (byte, action) in [
            (b'h', "pane.focus_left"),
            (b'j', "pane.focus_down"),
            (b'k', "pane.focus_up"),
            (b'l', "pane.focus_right"),
        ] {
            let mut r = router();
            let _ = r.feed(b"\x00");
            assert_eq!(
                r.feed(&[byte]),
                vec![Dispatch::Action { action: action.to_owned(), count: 1 }],
                "<C-Space> {}",
                byte as char
            );
            assert_eq!(r.mode(), Mode::Insert);
            assert!(!r.in_oneshot());
        }
    }

    /// Every default is at most two keys from insert mode: the prefix and one
    /// key. The exceptions are named here rather than discovered: the detach,
    /// which is long on purpose, and `<C-w> …`, which only repeats single keys
    /// for vim's sake.
    #[test]
    fn every_default_in_normal_mode_is_one_key_after_the_prefix() {
        let km = keymap();
        for (mode, chord, binding) in km.iter() {
            if mode != Mode::Normal || chord.0.len() == 1 {
                continue;
            }
            let first = chord.0[0].to_string();
            assert!(
                first == "<C-w>" || binding.action == "client.detach",
                "{chord} ({}) is more than one key after <C-Space>",
                binding.action
            );
        }
    }

    /// The prefix means the same thing in normal mode: `<C-Space> h` is `h`,
    /// and the mode stays normal.
    #[test]
    fn the_prefix_then_a_key_in_normal_mode_is_that_key() {
        let mut r = normal();
        assert!(matches!(r.feed(b"\x00").as_slice(), [Dispatch::Pending(_)]));
        assert_eq!(
            r.feed(b"l"),
            vec![Dispatch::Action { action: "pane.focus_right".into(), count: 1 }]
        );
        assert_eq!(r.mode(), Mode::Normal);
        assert!(!r.in_oneshot());
    }

    /// And two taps in normal mode go back to insert, so the sticky switch is
    /// a toggle rather than a door.
    #[test]
    fn pressing_the_prefix_twice_in_normal_mode_returns_to_insert() {
        let mut r = normal();
        let _ = r.feed(b"\x00");
        assert_eq!(r.feed(b"\x00"), vec![Dispatch::ModeChanged(Mode::Insert)]);
        assert_eq!(r.mode(), Mode::Insert);
    }

    /// A user's own `<leader>` binding wins over the bare key it shadows.
    #[test]
    fn a_users_leader_binding_is_tried_before_the_bare_key() {
        let mut r = chorded();
        r.set_mode(Mode::Insert);
        let _ = r.feed(b"\x00");
        assert_eq!(r.feed(b"x"), vec![Dispatch::Action { action: "run.kill".into(), count: 1 }]);
        // And a key with no leader binding still reaches the bare one.
        let _ = r.feed(b"\x00");
        assert_eq!(
            r.feed(b"z"),
            vec![Dispatch::Action { action: "pane.zoom_toggle".into(), count: 1 }]
        );
    }

    /// Two taps is the sticky switch, and no timeout decides it.
    #[test]
    fn pressing_the_prefix_twice_enters_normal_mode() {
        let mut r = router();
        let _ = r.feed(b"\x00");
        let out = r.feed(b"\x00");
        assert_eq!(out, vec![Dispatch::ModeChanged(Mode::Normal)]);
        assert_eq!(r.mode(), Mode::Normal);
        assert!(!r.in_oneshot());
        // And normal mode is itself: the leader chord is the same two keys
        // there as it was from insert, because the leader *is* the prefix.
        let _ = r.feed(b"\x00");
        let out = r.feed(b"n");
        assert!(
            matches!(out.as_slice(), [Dispatch::Action { action, .. }] if action == "agent.focus_next_awaiting"),
            "{out:?}"
        );
    }

    /// A key with nothing on the leader is refused by name, and nothing of it
    /// reaches the shell.
    #[test]
    fn an_unbound_key_after_the_prefix_is_named_and_not_typed() {
        let mut r = router();
        let _ = r.feed(b"\x00");
        let out = r.feed(b"q");
        assert!(
            matches!(out.as_slice(), [Dispatch::Unbound(c)] if c == "<C-Space> q"),
            "spelled as it was typed, not as it was looked up: {out:?}"
        );
        assert!(
            !out.iter().any(|d| matches!(d, Dispatch::ToPane(_))),
            "a chord that resolved to nothing must not leak its keys to the pane"
        );
        assert_eq!(r.mode(), Mode::Insert);
    }

    /// A prefix pressed by accident must not strand the user in another mode —
    /// and it no longer un-presses itself after two seconds, so the way out is
    /// `<Esc>`. This test was `a_prefix_nobody_completed_expires_back_into_insert_mode`
    /// and asserted the clock; it now asserts the key, which is the thing a
    /// user can actually reach for.
    #[test]
    fn a_prefix_pressed_by_accident_is_escaped_rather_than_waited_out() {
        let mut r = router();
        let _ = r.feed(b"\x00");
        assert!(r.in_oneshot());
        assert_eq!(r.flush_timeout(), vec![], "no clock takes it back");
        assert!(r.in_oneshot(), "it is still open, however long nothing is typed");

        let _ = r.feed(b"\x1b");
        let out = r.flush_timeout();
        assert!(matches!(out.as_slice(), [Dispatch::Cancelled(c)] if c == "<C-Space>"), "{out:?}");
        assert_eq!(r.mode(), Mode::Insert);
        assert!(!r.in_oneshot());
        // And the next keystroke is ordinary typing again.
        assert_eq!(r.feed(b"ls"), vec![Dispatch::ToPane(b"ls".to_vec())]);
    }

    /// `prefix = ""` leaves artm purely modal, which is ADR-0007 as written.
    #[test]
    fn an_empty_prefix_restores_the_mode_switch_on_the_first_tap() {
        let mut map = keymap();
        map.prefix = None;
        let mut r = InputRouter::new(map, true, true);
        let out = r.feed(b"\x00");
        assert_eq!(out, vec![Dispatch::ModeChanged(Mode::Normal)]);
        assert_eq!(r.mode(), Mode::Normal);
    }

    /// The same buffer under the default configuration: the typing is
    /// delivered and the prefix opens a chord rather than switching mode.
    #[test]
    fn a_buffer_mixing_typing_and_the_prefix_delivers_the_typing_and_opens_a_chord() {
        let mut r = router();
        let d = r.feed(b"abc\x00h");
        assert_eq!(d[0], Dispatch::ToPane(b"abc".to_vec()));
        assert!(matches!(&d[1], Dispatch::Pending(c) if c == "<C-Space>"), "{d:?}");
        // `<C-Space> h` is normal mode's `h`, and the `h` is not typed.
        assert_eq!(d[2], Dispatch::Action { action: "pane.focus_left".into(), count: 1 }, "{d:?}");
        assert_eq!(r.mode(), Mode::Insert);
    }

    /// The prefix is not a key the shell can be given by accident.
    #[test]
    fn the_prefix_never_reaches_the_pane() {
        let mut r = router();
        let out = r.feed(b"echo hi\x00");
        assert!(
            matches!(out.as_slice(), [Dispatch::ToPane(b), Dispatch::Pending(_)] if b == b"echo hi"),
            "the typing goes, the prefix does not: {out:?}"
        );
    }

    // ---- insert mode forwards bytes untouched ----

    /// The central promise of the input layer. If this fails, artm feels like
    /// a proxy, which is the one thing an agent CLI cannot tolerate.
    #[test]
    fn ordinary_typing_in_insert_mode_reaches_the_pane_byte_for_byte() {
        let mut r = router();
        let typed = b"cargo test -p artm\r";
        assert_eq!(only_pane(&r.feed(typed)), typed.to_vec());
        assert_eq!(r.mode(), Mode::Insert);
    }

    #[test]
    fn a_sequence_the_decoder_does_not_know_is_forwarded_rather_than_swallowed() {
        let mut r = router();
        // A made-up CSI sequence from some terminal artm has never heard of.
        let odd = b"\x1b[>4;2m";
        assert_eq!(
            only_pane(&r.feed(odd)),
            odd.to_vec(),
            "an unrecognised sequence must reach the agent intact"
        );
    }

    #[test]
    fn utf8_typed_in_insert_mode_survives_byte_for_byte() {
        let mut r = router();
        let typed = "échec — 日本語\r".as_bytes();
        assert_eq!(only_pane(&r.feed(typed)), typed.to_vec());
    }

    #[test]
    fn an_arrow_key_in_insert_mode_is_forwarded_as_the_terminal_sent_it() {
        let mut r = router();
        assert_eq!(only_pane(&r.feed(b"\x1b[A")), b"\x1b[A".to_vec());
    }

    /// **`<C-Space>` is the only key the multiplexer takes in insert mode.**
    ///
    /// Swept rather than asserted one key at a time, because this is a property
    /// of the whole default keymap and not of a list somebody remembered to
    /// extend. Every C0 control byte is fed to a fresh router, and exactly one
    /// of them -- NUL, which is `<C-Space>` -- is allowed to be anything other
    /// than bytes on their way to the pane.
    ///
    /// What it protects is the program in the pane. An agent, a shell, a pager
    /// and vim all expect `^A`, `^E`, `^K`, `^L`, `^R` to mean what they mean
    /// everywhere else, and a default binding in insert mode would take one of
    /// them away with no way for the program to ask for it back. Normal mode is
    /// where artm's own keys live, and `<C-Space>` is the door to it.
    #[test]
    fn ctrl_space_is_the_only_key_the_multiplexer_takes_in_insert_mode() {
        for byte in 0x00..=0x1fu8 {
            // `ESC` is the front of every escape sequence, so a lone one is
            // held by the decoder rather than dispatched; it has its own test
            // (`escape_does_not_switch_modes_because_vim_runs_inside_panes`).
            if byte == 0x1b {
                continue;
            }
            let mut r = router();
            let d = r.feed(&[byte]);
            if byte == 0x00 {
                assert_eq!(
                    d,
                    vec![Dispatch::Pending("<C-Space>".to_owned())],
                    "<C-Space> is artm's one key and must still open a chord"
                );
                continue;
            }
            assert_eq!(
                only_pane(&d),
                vec![byte],
                "the multiplexer took control byte {byte:#04x} in insert mode; \
                 only <C-Space> may be taken"
            );
            assert_eq!(r.mode(), Mode::Insert, "and nothing may change the mode");
        }
    }

    /// The same promise, for the keys this costs most: the ones an agent's own
    /// line editor answers.
    #[test]
    fn the_agents_editing_keys_reach_it_untouched() {
        let mut r = router();
        for (bytes, name) in [
            (&b"\x01"[..], "^A"),
            (&b"\x05"[..], "^E"),
            (&b"\x0b"[..], "^K"),
            (&b"\x0c"[..], "^L"),
            (&b"\x15"[..], "^U"),
            (&b"\x17"[..], "^W"),
            (&b"\x1bb"[..], "Alt+B"),
            (&b"\x1bf"[..], "Alt+F"),
            (&b"\x1b[3~"[..], "Delete"),
            (&b"\x1b[1;5D"[..], "Ctrl+Left"),
        ] {
            let d = r.feed(bytes);
            assert_eq!(only_pane(&d), bytes.to_vec(), "{name} must reach the agent");
        }
    }

    // ---- passthrough ----

    /// The reason passthrough is checked before the keymap: artm eating a
    /// `<C-c>` is worse than artm lacking a binding.
    #[test]
    fn the_always_passthrough_keys_reach_the_pane_in_insert_mode() {
        let mut r = router();
        for (bytes, name) in [
            (&b"\x03"[..], "<C-c>"),
            (&b"\x04"[..], "<C-d>"),
            (&b"\x1a"[..], "<C-z>"),
            (&b"\x12"[..], "<C-r>"),
        ] {
            let d = r.feed(bytes);
            assert_eq!(only_pane(&d), bytes.to_vec(), "{name} must reach the pane");
        }
    }

    /// A pane running vim needs `<C-w>`, and artm's default keymap binds it in
    /// normal mode. The reserve list is what keeps insert mode out of the way.
    #[test]
    fn a_key_the_pane_program_reserves_reaches_it_in_insert_mode() {
        let mut r = router();
        r.reserve("vim", vec![Key::ctrl('w')]);
        assert_eq!(only_pane(&r.feed(b"\x17")), b"\x17".to_vec());
    }

    #[test]
    fn turning_off_respect_pane_reserve_lets_artm_take_the_key_back() {
        let mut r = InputRouter::new(keymap(), false, true);
        r.reserve("vim", vec![Key::ctrl('w')]);
        // Still forwarded, because nothing is bound to <C-w> alone in insert
        // mode — but no longer because of the reserve list.
        assert_eq!(only_pane(&r.feed(b"\x17")), b"\x17".to_vec());
        // Not `problems().is_empty()`: the default keymap is deliberately
        // ambiguous -- `[` is a prefix of `[a` and `[w` -- and `KeyProblem`
        // says so in as many words. A reserve conflict is the only kind this
        // test is about.
        assert!(
            !r.problems()
                .iter()
                .any(|p| matches!(p, artm_config::KeyProblem::PaneReserveConflict { .. })),
            "insert mode binds nothing the reserve list claims: {:?}",
            r.problems()
        );
    }

    /// `artm keys check`'s whole output, now reachable.
    #[test]
    fn a_binding_that_steals_a_reserved_key_is_reported_as_a_problem() {
        let mut cfg = artm_config::KeymapConfig::default();
        cfg.bind.push(artm_config::schema::BindSpec {
            mode: vec!["insert".into()],
            keys: "<C-w>".into(),
            action: "pane.next".into(),
            ..Default::default()
        });
        let mut r = InputRouter::new(Keymap::resolve(&cfg).unwrap(), true, true);
        r.reserve("vim", vec![Key::ctrl('w')]);
        let problems = r.problems();
        assert!(
            problems.iter().any(|p| matches!(
                p,
                artm_config::KeyProblem::PaneReserveConflict { source, .. } if source == "vim"
            )),
            "{problems:?}"
        );
        // And it is still forwarded, because passthrough beats the binding.
        assert_eq!(only_pane(&r.feed(b"\x17")), b"\x17".to_vec());
    }

    // ---- the mode switch ----

    #[test]
    fn the_mode_switch_is_the_one_key_insert_mode_gives_up() {
        let mut r = modal();
        // <C-Space> is NUL on the wire.
        let d = r.feed(b"\x00");
        assert_eq!(d, vec![Dispatch::ModeChanged(Mode::Normal)]);
        assert_eq!(r.mode(), Mode::Normal);
    }

    /// Not Esc, and the reason is in artm-config's own comment: vim runs
    /// inside panes.
    #[test]
    fn escape_does_not_switch_modes_because_vim_runs_inside_panes() {
        let mut r = router();
        r.feed(b"\x1b");
        let d = r.flush_timeout();
        assert_eq!(only_pane(&d), b"\x1b".to_vec(), "Esc belongs to the pane");
        assert_eq!(r.mode(), Mode::Insert);
    }

    #[test]
    fn normal_mode_returns_to_insert_on_i_and_on_escape() {
        for bytes in [&b"i"[..], &b"\x1b\x1b"[..]] {
            let mut r = normal();
            let d = r.feed(bytes);
            assert!(
                d.contains(&Dispatch::ModeChanged(Mode::Insert)),
                "{bytes:?} should return to insert: {d:?}"
            );
            assert_eq!(r.mode(), Mode::Insert);
        }
    }

    #[test]
    fn mode_actions_are_applied_by_the_router_so_its_mode_cannot_drift() {
        let mut r = chorded();
        // `[` is `mode.copy` and the front of `[ a`, so it waits; the
        // next key that cannot continue it fires the mode change and is then
        // read again in copy mode, where `x` is bound to nothing.
        assert_eq!(r.feed(b"["), vec![Dispatch::Pending("[".into())]);
        let out = r.feed(b"x");
        assert!(out.contains(&Dispatch::ModeChanged(Mode::Copy)), "{out:?}");
        assert_eq!(r.mode(), Mode::Copy);
        assert_eq!(r.feed(b"v"), vec![Dispatch::ModeChanged(Mode::Visual)]);
        assert_eq!(r.mode(), Mode::Visual);
    }

    #[test]
    fn every_mode_action_in_the_default_keymap_names_a_real_mode() {
        let km = keymap();
        for (_, _, binding) in km.iter() {
            if let Some(name) = binding.action.strip_prefix("mode.") {
                assert!(
                    mode_action(&binding.action).is_some(),
                    "mode.{name} does not name a mode artm has"
                );
            }
        }
    }

    // ---- actions ----

    #[test]
    fn a_bound_key_in_normal_mode_fires_its_action() {
        let mut r = normal();
        assert_eq!(
            r.feed(b"h"),
            vec![Dispatch::Action { action: "pane.focus_left".into(), count: 1 }]
        );
    }

    /// The binding the product is for: jump to whatever is waiting.
    ///
    /// `n` in normal mode, and `<C-Space> n` too — the same two bytes that
    /// serve it from insert mode through the one-shot prefix.
    #[test]
    fn the_prefix_chord_for_the_next_awaiting_run_resolves_in_normal_mode() {
        let mut r = normal();
        let pending = r.feed(b"\x00");
        assert!(matches!(pending.as_slice(), [Dispatch::Pending(_)]), "{pending:?}");
        assert!(r.is_pending());
        assert_eq!(
            r.feed(b"n"),
            vec![Dispatch::Action { action: "agent.focus_next_awaiting".into(), count: 1 }]
        );
        assert!(!r.is_pending());
    }

    #[test]
    fn a_two_key_chord_reports_its_prefix_before_it_completes() {
        let mut r = chorded();
        let d = r.feed(b"g");
        assert_eq!(d, vec![Dispatch::Pending("g".into())]);
        assert_eq!(r.pending_chord(), "g");
        assert_eq!(r.feed(b"t"), vec![Dispatch::Action { action: "tab.next".into(), count: 1 }]);
    }

    /// This used to be `a_chord_that_times_out_fires_nothing`, and it asserted
    /// that a flush turned a half-typed `g` into nothing. There is no longer a
    /// clock to time out: a chord's **prefix must still never fire** — `g`
    /// alone is not `tab.next` — but the way that is guaranteed is that `g`
    /// keeps waiting rather than that it is discarded.
    #[test]
    fn a_chord_prefix_never_fires_on_its_own_and_is_not_discarded() {
        let mut r = chorded();
        r.feed(b"g");
        let d = r.flush_timeout();
        assert_eq!(d, vec![], "a flush resolves no chord, so it fires no prefix");
        assert_eq!(r.pending_chord(), "g", "and the chord is still waiting");
        assert_eq!(r.feed(b"t"), vec![Dispatch::Action { action: "tab.next".into(), count: 1 }]);
    }

    #[test]
    fn a_count_prefix_is_passed_to_the_action() {
        let mut r = normal();
        assert!(r.feed(b"3").is_empty(), "a digit alone does nothing visible");
        assert_eq!(
            r.feed(b"j"),
            vec![Dispatch::Action { action: "pane.focus_down".into(), count: 3 }]
        );
        assert_eq!(
            r.feed(b"j"),
            vec![Dispatch::Action { action: "pane.focus_down".into(), count: 1 }],
            "the count must not persist"
        );
    }

    #[test]
    fn a_multi_digit_count_accumulates() {
        let mut r = normal();
        r.feed(b"12");
        assert_eq!(
            r.feed(b"j"),
            vec![Dispatch::Action { action: "pane.focus_down".into(), count: 12 }]
        );
    }

    /// `0` is a copy-mode motion, not the start of a count.
    #[test]
    fn a_leading_zero_is_a_motion_rather_than_a_count() {
        let mut r = router();
        r.set_mode(Mode::Copy);
        assert_eq!(
            r.feed(b"0"),
            vec![Dispatch::Action { action: "copy.line_start".into(), count: 1 }]
        );
    }

    #[test]
    fn an_absurd_count_is_refused_rather_than_honoured() {
        let mut r = normal();
        let d = r.feed(b"99999");
        assert!(
            d.iter().any(|x| matches!(x, Dispatch::Unbound(_))),
            "a four-figure count is a typo: {d:?}"
        );
        assert_eq!(
            r.feed(b"j"),
            vec![Dispatch::Action { action: "pane.focus_down".into(), count: 1 }],
            "the refused count must not partially apply"
        );
    }

    #[test]
    fn counts_can_be_turned_off_in_configuration() {
        let mut r = InputRouter::new(keymap(), true, false);
        r.set_mode(Mode::Copy);
        // With counts off, `3` is just an unbound key in copy mode.
        assert_eq!(r.feed(b"3"), vec![Dispatch::Unbound("3".into())]);
    }

    /// A key bound to nothing outside insert mode must not reach the pane: the
    /// user left the child's input context on purpose.
    #[test]
    fn an_unbound_key_in_a_non_insert_mode_is_swallowed() {
        let mut r = normal();
        let d = r.feed(b"\x7f");
        assert!(
            matches!(d.as_slice(), [Dispatch::Unbound(_)]),
            "normal mode must not leak keys into the pane: {d:?}"
        );
        assert!(!d.iter().any(|x| matches!(x, Dispatch::ToPane(_))));
    }

    // ---- literal next ----

    #[test]
    fn literal_next_sends_the_following_key_to_the_pane_raw() {
        let mut r = normal();
        // <C-v> in normal mode is the literal-next key by default.
        assert!(r.feed(b"\x16").is_empty(), "arming literal-next reports nothing");
        let d = r.feed(b"h");
        assert_eq!(only_pane(&d), b"h".to_vec(), "h must reach the pane, not focus a pane");
        // And the arming is one-shot.
        assert_eq!(
            r.feed(b"h"),
            vec![Dispatch::Action { action: "pane.focus_left".into(), count: 1 }]
        );
    }

    // ---- the slow path ----

    /// The documented soft edge: a buffer that mixes typing with a binding.
    /// The typing must still arrive, even though it is re-encoded.
    #[test]
    fn a_buffer_mixing_typing_and_a_mode_switch_delivers_both_halves() {
        let mut r = modal();
        let d = r.feed(b"abc\x00");
        assert_eq!(d.len(), 2, "{d:?}");
        assert_eq!(d[0], Dispatch::ToPane(b"abc".to_vec()));
        assert_eq!(d[1], Dispatch::ModeChanged(Mode::Normal));
        assert_eq!(r.mode(), Mode::Normal);
    }

    #[test]
    fn typing_after_a_mode_switch_in_the_same_buffer_is_not_sent_to_the_pane() {
        let mut r = modal();
        let d = r.feed(b"\x00hh");
        assert_eq!(
            d,
            vec![
                Dispatch::ModeChanged(Mode::Normal),
                Dispatch::Action { action: "pane.focus_left".into(), count: 1 },
                Dispatch::Action { action: "pane.focus_left".into(), count: 1 },
            ],
            "{d:?}"
        );
    }

    // ---- the rest of the decoder's vocabulary ----

    #[test]
    fn a_bracketed_paste_is_reported_as_a_paste_and_not_as_keys() {
        let mut r = router();
        let d = r.feed(b"\x1b[200~git commit -m 'x'\x1b[201~");
        assert_eq!(d, vec![Dispatch::Paste(b"git commit -m 'x'".to_vec())]);
    }

    #[test]
    fn a_mouse_report_is_handed_back_for_the_caller_to_place() {
        let mut r = router();
        let d = r.feed(b"\x1b[<0;10;5M");
        match d.as_slice() {
            [Dispatch::Mouse(m)] => {
                assert!(m.pressed);
                assert_eq!((m.col, m.row), (9, 4), "SGR mouse coordinates are 1-based");
            }
            other => panic!("expected a mouse event, got {other:?}"),
        }
    }

    #[test]
    fn an_incomplete_sequence_is_held_until_the_rest_arrives() {
        let mut r = router();
        assert!(r.feed(b"\x1b[").is_empty(), "half an arrow key must not become anything");
        assert!(r.is_pending());
        assert_eq!(only_pane(&r.feed(b"A")), b"\x1b[A".to_vec());
    }

    /// H10: a read that *ends* mid-sequence must not forward the held tail on
    /// the fast path, or the pane receives it twice.
    #[test]
    fn a_read_ending_mid_sequence_forwards_only_what_was_decoded() {
        // A lone Esc at the end of a read, resolved by the timeout.
        let mut r = router();
        assert_eq!(only_pane(&r.feed(b"x\x1b")), b"x".to_vec());
        assert_eq!(only_pane(&r.flush_timeout()), b"\x1b".to_vec());

        // Half an arrow key at the end of a read.
        let mut r = router();
        assert_eq!(only_pane(&r.feed(b"ab\x1b[")), b"ab".to_vec());
        assert_eq!(only_pane(&r.feed(b"A")), b"\x1b[A".to_vec());

        // A UTF-8 character split across reads.
        let mut r = router();
        assert_eq!(only_pane(&r.feed(b"a\xe2")), b"a".to_vec());
        assert_eq!(only_pane(&r.feed(b"\x82\xac")), "\u{20ac}".as_bytes().to_vec());

        // A bracketed paste whose end has not arrived yet.
        let mut r = router();
        assert_eq!(only_pane(&r.feed(b"a\x1b[200~hel")), b"a".to_vec());
        assert_eq!(r.feed(b"lo\x1b[201~"), vec![Dispatch::Paste(b"hello".to_vec())]);
    }

    #[test]
    fn switching_mode_explicitly_abandons_a_chord_in_progress() {
        let mut r = chorded();
        r.feed(b"g");
        assert!(r.is_pending());
        r.set_mode(Mode::Insert);
        assert!(!r.is_pending());
        assert_eq!(only_pane(&r.feed(b"t")), b"t".to_vec());
    }

    #[test]
    fn a_router_built_from_configuration_honours_its_passthrough_settings() {
        let loaded = artm_config::Loader::new(artm_config::Paths::rooted(std::path::Path::new(
            "/nonexistent-artm-config-root",
        )))
        .load()
        .expect("the compiled-in defaults must load with no files present");
        let mut r = InputRouter::from_config(&loaded);
        assert_eq!(r.mode(), Mode::Insert, "a client starts in insert mode");
        assert_eq!(only_pane(&r.feed(b"\x03")), b"\x03".to_vec());
    }

    // ------------------------------------------- no mode is a one-way door

    /// The bug: `:` entered command mode, nothing in command mode was bound,
    /// and every key there was swallowed — including `<Esc>`. The default
    /// keymap's fix is in artm-config; this is the floor under it.
    #[test]
    fn escape_leaves_a_mode_with_the_default_keymap() {
        let mut r = normal();
        let d = r.feed(b":");
        assert_eq!(d, vec![Dispatch::ModeChanged(Mode::Command)]);
        // A lone `<Esc>` is held by the decoder until it can rule out an
        // escape *sequence*, and the attach loop's chord timeout is what
        // releases it — the same wait normal mode's `<Esc>` has always had.
        assert_eq!(r.feed(b"\x1b"), vec![], "held while the decoder waits");
        assert_eq!(
            r.flush_timeout(),
            vec![Dispatch::ModeChanged(Mode::Insert)],
            "`<Esc>` is the way out"
        );
        assert_eq!(r.mode(), Mode::Insert);
    }

    /// `<Esc>` over a panel that only reads closes it and stops there.
    ///
    /// It used to go on and leave normal mode, so the key after it was typed
    /// into the pane behind the panel.
    #[test]
    fn escape_over_a_reading_panel_closes_it_and_leaves_the_mode_alone() {
        let mut r = normal();
        r.set_dismissable(true);
        assert_eq!(r.feed(b"\x1b"), vec![], "held while the decoder waits");
        assert_eq!(r.flush_timeout(), vec![Dispatch::Dismissed]);
        assert_eq!(r.mode(), Mode::Normal, "the panel was closed, not the mode");
        // Spent: the next `<Esc>` is the user's own again.
        r.feed(b"\x1b");
        assert_eq!(r.flush_timeout(), vec![Dispatch::ModeChanged(Mode::Insert)]);
    }

    /// In insert mode the same `<Esc>` would have reached the pane.
    #[test]
    fn escape_over_a_reading_panel_does_not_reach_the_pane() {
        let mut r = router();
        r.set_dismissable(true);
        r.feed(b"\x1b");
        assert_eq!(r.flush_timeout(), vec![Dispatch::Dismissed]);
        r.feed(b"\x1b");
        assert_eq!(r.flush_timeout(), vec![Dispatch::ToPane(b"\x1b".to_vec())], "then it does");
    }

    /// Any other key closed the panel by resolving, so an `<Esc>` after it is
    /// not spent on a panel that is already gone.
    #[test]
    fn a_key_that_closed_the_panel_returns_escape_to_the_user() {
        let mut r = normal();
        r.set_dismissable(true);
        assert!(!r.feed(b"j").contains(&Dispatch::Dismissed));
        r.feed(b"\x1b");
        assert_eq!(r.flush_timeout(), vec![Dispatch::ModeChanged(Mode::Insert)]);
    }

    /// A half-typed chord is abandoned by `<Esc>` as it always was; the panel
    /// explaining it is not what that `<Esc>` was for.
    #[test]
    fn escape_still_abandons_a_chord_with_a_reading_panel_up() {
        let mut r = normal();
        r.set_dismissable(true);
        assert!(matches!(r.feed(b"\x00").as_slice(), [Dispatch::Pending(_)]));
        r.feed(b"\x1b");
        assert!(matches!(r.flush_timeout().as_slice(), [Dispatch::Cancelled(_)]));
        assert_eq!(r.mode(), Mode::Normal);
    }

    /// Visual mode goes back to copy mode, the way vim does, and `q` leaves
    /// outright — which is what copy mode already meant by `q`.
    #[test]
    fn escape_from_visual_goes_back_one_step_and_q_goes_all_the_way() {
        let mut r = normal();
        let _ = r.feed(b"[v");
        assert_eq!(r.mode(), Mode::Visual);
        let _ = r.feed(b"\x1b");
        let _ = r.flush_timeout();
        assert_eq!(r.mode(), Mode::Copy, "`<Esc>` leaves the selection, not copy mode");

        let mut r = normal();
        let _ = r.feed(b"[V");
        assert_eq!(r.mode(), Mode::VisualLine);
        let _ = r.feed(b"q");
        assert_eq!(r.mode(), Mode::Insert);
    }

    /// And the floor: a user who unbinds the way out still has one, because
    /// the mode switch leaves any mode that has nothing bound to it.
    #[test]
    fn the_mode_switch_leaves_a_mode_whose_own_escape_was_unbound() {
        let cfg = artm_config::KeymapConfig {
            unbind: vec![artm_config::schema::UnbindSpec {
                keys: "<Esc>".to_owned(),
                mode: vec!["command".to_owned()],
            }],
            ..artm_config::KeymapConfig::default()
        };
        let map = Keymap::resolve(&cfg).expect("resolves");
        assert!(!map.is_escapable(Mode::Command), "the fixture must be a trap");

        let mut r = InputRouter::new(map, true, true);
        r.set_mode(Mode::Command);
        let _ = r.feed(b"\x1b");
        let d = r.flush_timeout();
        assert!(
            matches!(d.as_slice(), [Dispatch::Unbound(_)]),
            "`<Esc>` really is bound to nothing there: {d:?}"
        );
        let d = r.feed(b"\x00");
        assert_eq!(d, vec![Dispatch::ModeChanged(Mode::Insert)], "the mode switch is the floor");
        assert_eq!(r.mode(), Mode::Insert);
    }

    /// The condition that keeps the floor from stealing a key: in normal mode
    /// the mode switch is the leader, so it opens a chord instead.
    #[test]
    fn the_floor_does_not_take_the_leader_away_from_normal_mode() {
        let mut r = normal();
        let d = r.feed(b"\x00");
        assert!(matches!(d.as_slice(), [Dispatch::Pending(_)]), "a chord, not an escape: {d:?}");
        assert_eq!(r.mode(), Mode::Normal);
        let d = r.feed(b"n");
        assert_eq!(
            d,
            vec![Dispatch::Action { action: "agent.focus_next_awaiting".to_owned(), count: 1 }]
        );
    }

    // ------------------------------------------- an overlay with the keyboard

    /// The claim a line editor needs: every key, ahead of the passthrough list.
    ///
    /// If this regresses, the `<C-c>` somebody pressed to abandon a prompt
    /// arrives in the agent's shell instead, and the `<Esc>` reaches vim.
    #[test]
    fn an_overlay_with_the_keyboard_gets_every_key_the_pane_would_have_had() {
        let mut r = router();
        r.set_capture(true);
        assert!(r.is_capturing());
        for (bytes, key) in [
            (&b"a"[..], Key::char('a')),
            (&b"\x03"[..], Key::ctrl('c')),
            (&b"\x04"[..], Key::ctrl('d')),
            (&b"\x00"[..], Key::plain(KeyCode::CtrlSpace)),
            (&b"\x1b[A"[..], Key::plain(KeyCode::Up)),
            (&b"\r"[..], Key::plain(KeyCode::Enter)),
        ] {
            let d = r.feed(bytes);
            assert_eq!(d, vec![Dispatch::Typed(key)], "{bytes:?} must not reach the pane");
        }
        // Including the one key that is the mode switch, the leader and the
        // prefix at once: an overlay is not a mode, and `<C-Space>` typed into
        // one is a keystroke for the overlay to ignore.
        assert_eq!(r.mode(), Mode::Insert, "capture changes no mode");
    }

    /// "Nothing reaches the pane" cannot have an exception for the bytes artm
    /// failed to understand.
    #[test]
    fn a_sequence_the_decoder_cannot_name_is_swallowed_while_an_overlay_has_the_keyboard() {
        let mut r = router();
        r.set_capture(true);
        let d = r.feed(b"\x1b[>4;2m");
        assert!(
            !d.iter().any(|x| matches!(x, Dispatch::ToPane(_))),
            "an unrecognised sequence must not leak past the box: {d:?}"
        );
    }

    /// The overlay gives the keyboard back, and the mode is where it was.
    #[test]
    fn turning_capture_off_leaves_the_mode_alone_and_abandons_what_was_half_typed() {
        let mut r = chorded();
        let _ = r.feed(b"3g");
        assert!(r.is_pending());
        r.set_capture(true);
        assert!(!r.is_pending(), "a chord behind a box would fire on the key after it closed");
        r.set_capture(false);
        assert_eq!(r.mode(), Mode::Normal, "capture is a claim on the keyboard, not a mode");
        assert_eq!(
            r.feed(b"j"),
            vec![Dispatch::Action { action: "pane.focus_down".into(), count: 1 }],
            "and the count went with the chord"
        );
    }

    /// What the which-key panel is drawn from while a chord is half-typed: the
    /// *lookup* spelling, which puts the leader in front of a one-shot chord.
    #[test]
    fn the_pending_keys_are_the_chord_as_the_keymap_resolves_it() {
        let mut r = chorded();
        assert!(r.pending_keys().is_empty(), "nothing half-typed");
        let _ = r.feed(b"g");
        assert_eq!(r.pending_keys(), vec![Key::char('g')]);

        // Right after the prefix nothing is typed yet, and every default is a
        // bare normal-mode key: the menu is all of normal mode.
        let mut r = router();
        let _ = r.feed(b"\x00");
        assert!(r.in_oneshot());
        assert!(r.pending_keys().is_empty(), "no leader binding to put in front");
        assert_eq!(r.pending_chord(), "<C-Space>", "while the status row shows what was typed");

        // A user's `<leader>` binding puts the leader back in front, because
        // that is the menu the prefix would resolve against first.
        let mut r = chorded();
        let _ = r.feed(b"\x00");
        assert_eq!(r.pending_keys(), vec![r.keymap().leader]);

        // An escape sequence the decoder is still holding is not a chord.
        let mut r = router();
        let _ = r.feed(b"\x1b");
        assert!(r.is_pending(), "the decoder is holding it");
        assert!(r.pending_keys().is_empty(), "but there is no chord to explain");
    }

    /// Copy mode binds the mode switch to nothing, so the floor applies there
    /// too — and a half-typed chord costs one extra press rather than being
    /// swallowed forever.
    #[test]
    fn a_half_typed_chord_takes_one_more_press_to_escape() {
        let mut r = normal();
        // `[` is copy mode, and `x` is unbound there, so this enters the mode
        // and moves nothing.
        let _ = r.feed(b"[x");
        assert_eq!(r.mode(), Mode::Copy);
        let d = r.feed(b"g");
        assert!(matches!(d.as_slice(), [Dispatch::Pending(_)]), "`g p` and `g n` exist: {d:?}");
        let d = r.feed(b"\x00");
        assert!(matches!(d.as_slice(), [Dispatch::Unbound(_)]), "mid-chord it resolves: {d:?}");
        let d = r.feed(b"\x00");
        assert_eq!(d, vec![Dispatch::ModeChanged(Mode::Insert)], "and then it escapes");
    }

    // --------------------------------------- a chord waits for the user

    /// The leader stays pressed. A chord used to be discarded after
    /// `keymap.timeout`, so pressing it and then thinking lost it — and worse,
    /// reading the which-key panel that the leader had just raised took longer
    /// than the deadline that threw the chord away.
    #[test]
    fn a_half_typed_chord_waits_indefinitely() {
        let mut r = normal();
        assert!(matches!(r.feed(b"\x00").as_slice(), [Dispatch::Pending(_)]));

        // Whatever the loop does while nothing is typed, the chord survives it.
        for _ in 0..50 {
            assert_eq!(r.flush_timeout(), vec![], "a flush must not resolve a chord");
            assert!(r.in_oneshot(), "the chord is still waiting");
        }

        // And it still completes, minutes later, as the same chord.
        assert_eq!(
            r.feed(b"n"),
            vec![Dispatch::Action { action: "agent.focus_next_awaiting".to_owned(), count: 1 }]
        );
    }

    /// `<Esc>` is the way out, and it is reported as a decision rather than as
    /// a key that meant nothing — the status row says different things about
    /// the two and a user who changed their mind did not make a mistake.
    #[test]
    fn escape_abandons_a_chord_and_says_it_was_abandoned() {
        let mut r = normal();
        let _ = r.feed(b"\x00");
        // A lone `<Esc>` is held by the decoder until it can be told from the
        // front of a sequence; the loop's own flush is what releases it, and
        // that flush is the only clock left in this path.
        assert_eq!(r.feed(b"\x1b"), vec![], "held while the decoder waits");
        let d = r.flush_timeout();
        assert!(
            d.iter().any(|x| matches!(x, Dispatch::Cancelled(_))),
            "`<Esc>` abandons the chord: {d:?}"
        );
        assert!(r.pending_keys().is_empty(), "and nothing is left pending");

        // The next key starts a fresh chord rather than continuing the old one.
        let d = r.feed(b"\x00");
        assert!(d.iter().any(|x| matches!(x, Dispatch::Pending(_))), "{d:?}");
    }

    /// The one-shot prefix is abandoned the same way, and leaves insert mode as
    /// it found it: a prefix pressed by accident must not strand the user.
    #[test]
    fn escape_abandons_a_one_shot_chord_without_changing_mode() {
        let mut r = router();
        let _ = r.feed(b"\x00");
        assert!(r.in_oneshot());
        assert_eq!(r.feed(b"\x1b"), vec![], "the decoder holds a lone `<Esc>`");
        let d = r.flush_timeout();
        assert!(d.iter().any(|x| matches!(x, Dispatch::Cancelled(_))), "{d:?}");
        assert!(!r.in_oneshot());
        assert_eq!(r.mode(), Mode::Insert, "insert mode is where it started");
        // Typing goes to the pane again, which is the proof the prefix is gone.
        assert_eq!(only_pane(&r.feed(b"x")), b"x".to_vec());
    }

    /// A key that cannot continue the chord still ends it, and that path is
    /// unchanged — removing the clock must not have made an unbound chord wait
    /// for ever as well.
    #[test]
    fn a_key_that_cannot_continue_a_chord_still_ends_it() {
        let mut r = normal();
        let _ = r.feed(b"\x00");
        let d = r.feed(b"\x7f");
        assert!(
            d.iter().any(|x| matches!(x, Dispatch::Unbound(_))),
            "a chord nothing extends is reported, not held: {d:?}"
        );
        assert!(r.pending_keys().is_empty());
    }

    /// `<Esc>` with nothing pending is not artm's: insert mode owes it to the
    /// pane, and copy mode has it bound.
    #[test]
    fn escape_with_no_chord_pending_is_left_alone() {
        let mut r = router();
        let _ = r.feed(b"\x1b");
        let d = r.flush_timeout();
        assert!(
            d.iter().any(|x| matches!(x, Dispatch::ToPane(_))),
            "insert mode owes a bare `<Esc>` to the pane: {d:?}"
        );
        assert_eq!(r.mode(), Mode::Insert);
        let mut r = normal();
        let _ = r.feed(b"[x");
        assert_eq!(r.mode(), Mode::Copy);
        let _ = r.feed(b"\x1b");
        let _ = r.flush_timeout();
        assert_eq!(r.mode(), Mode::Insert, "copy mode's own `<Esc>` still fires");
    }

    // ------------------------------- a prefix that is also a binding of its own

    /// The `[` ambiguity, which the default keymap had until every default
    /// became one key and a user's keymap can still make: `[` is `mode.copy`
    /// **and** the front of `[ a`. Firing the short one on sight made the long
    /// one unreachable.
    #[test]
    fn a_longer_chord_is_reachable_through_a_prefix_that_is_itself_bound() {
        let mut r = chorded();
        assert!(
            matches!(r.feed(b"[").as_slice(), [Dispatch::Pending(c)] if c == "["),
            "`[` waits, because something longer starts with it"
        );
        assert_eq!(r.mode(), Mode::Normal, "and copy mode has not been entered");
        assert_eq!(
            r.feed(b"a"),
            vec![Dispatch::Action { action: "agent.prev_pane".to_owned(), count: 1 }],
            "`[ a` was unreachable before this rule"
        );
        assert!(r.pending_keys().is_empty());
    }

    /// And the short one still happens — on the first key that cannot continue
    /// the chord, which is then read again in the mode it just entered. No key
    /// is eaten and nothing waits on a clock.
    #[test]
    fn a_key_that_cannot_continue_fires_the_prefix_and_is_then_read_again() {
        let mut r = chorded();
        let _ = r.feed(b"[");
        let out = r.feed(b"j");
        assert_eq!(
            out,
            vec![
                Dispatch::ModeChanged(Mode::Copy),
                Dispatch::Action { action: "copy.down".to_owned(), count: 1 },
            ],
            "copy mode, then a line down, in that order: {out:?}"
        );
        assert_eq!(r.mode(), Mode::Copy);
    }

    /// `<Esc>` abandons the chord *and* its fallback: a user who changed their
    /// mind about `[` does not get copy mode as a parting gift.
    #[test]
    fn escape_abandons_the_prefix_as_well_as_the_chord() {
        let mut r = chorded();
        let _ = r.feed(b"[");
        assert_eq!(r.feed(b"\x1b"), vec![], "the decoder holds a lone `<Esc>`");
        let d = r.flush_timeout();
        assert!(d.iter().any(|x| matches!(x, Dispatch::Cancelled(_))), "{d:?}");
        assert_eq!(r.mode(), Mode::Normal, "copy mode was not entered");
        assert!(r.pending_keys().is_empty());
    }

    /// A count belongs to whichever binding finally fires, so it survives the
    /// wait rather than being spent by the prefix that is still undecided.
    #[test]
    fn a_count_survives_a_prefix_that_is_waiting() {
        let mut r = chorded();
        let _ = r.feed(b"3");
        let _ = r.feed(b"[");
        assert_eq!(
            r.feed(b"a"),
            vec![Dispatch::Action { action: "agent.prev_pane".to_owned(), count: 3 }],
            "`3 [ a` moves three"
        );
    }

    /// Switching mode throws the fallback away with the chord. Keeping one
    /// would spend the old mode's binding on the new mode's first key.
    #[test]
    fn a_mode_switch_drops_a_waiting_prefix() {
        let mut r = chorded();
        let _ = r.feed(b"[");
        r.set_mode(Mode::Normal);
        let out = r.feed(b"j");
        assert_eq!(
            out,
            vec![Dispatch::Action { action: "pane.focus_down".to_owned(), count: 1 }],
            "`j` is normal mode's own, with no copy mode arriving first: {out:?}"
        );
    }
}
