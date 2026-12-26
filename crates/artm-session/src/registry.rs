//! The set of live sessions.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use artm_core::{
    ClientId, Error, PaneId, Result, SessionId, Size, SlotMap, TaskState, WindowId, WorkspaceId,
    WorktreeId,
};

use crate::pane::{Pane, PaneSet};
use crate::session::{Session, Window};

/// Everything the daemon knows about sessions.
#[derive(Debug, Default)]
pub struct Registry {
    /// Keyed by an id minted from a never-reused counter, not by a slot map: a
    /// slot map hands a freed slot back, so the first session after a restart
    /// -- or after the only session closed -- would be `sess:0` again, and a
    /// persisted run record naming `sess:0` would come to denote it.
    sessions: BTreeMap<SessionId, Session>,
    /// Allocates window ids, which are not slot-mapped because windows live in a
    /// `Vec` ordered by tab position.
    next_window: SlotMap<WindowId, ()>,
    /// The next pane slot to hand out. See [`Registry::new_pane_id`].
    next_pane_slot: u32,
    /// The next session slot to hand out. See [`Registry::create`].
    next_session_slot: u32,
}

/// The first slot no id can be packed from.
///
/// `Key::from_parts` stores `slot + 1`, so `u32::MAX` is not a slot: it would
/// carry into the generation field, and `from_parts` panics on it. A counter
/// that has reached this value is exhausted, and a state file claiming it is
/// refused rather than adopted.
pub const SLOT_LIMIT: u32 = u32::MAX;

/// Take the next slot from a never-reused counter, or say it is exhausted.
///
/// Fallible rather than saturating: a saturated counter would hand one id to
/// every pane or session after it, which is precisely the reuse these counters
/// exist to prevent.
fn mint_slot(next: &mut u32, what: &str) -> Result<u32> {
    let slot = *next;
    if slot == SLOT_LIMIT {
        return Err(Error::Capacity(format!("the {what} id space is exhausted")));
    }
    *next = slot + 1;
    Ok(slot)
}

/// Adopt a persisted counter: never backwards, and never at [`SLOT_LIMIT`].
fn restore_slot(next: &mut u32, slot: u32, what: &str) -> Result<()> {
    if slot == SLOT_LIMIT {
        return Err(Error::Config(format!(
            "a persisted next {what} slot of {slot} cannot be honoured: no id can be packed from it"
        )));
    }
    *next = (*next).max(slot);
    Ok(())
}

/// Everything that describes a session at the moment it is created.
///
/// This exists because [`Registry::create`] needs seven facts and a constructor
/// closure, and eight positional parameters of which three are `Option`-shaped
/// or stringly typed is a signature where `None, "/tmp".into(), size, 0` can be
/// mis-ordered and still compile. Naming the fields makes the call site read as
/// a description of the session rather than as an argument list, and it gives
/// the daemon one place to add the next fact without re-threading every caller.
#[derive(Debug, Clone)]
pub struct NewSession {
    /// The user's chosen name, or `None` to allocate a typeable number.
    pub name: Option<String>,
    /// The project root the session belongs to.
    pub workspace: WorkspaceId,
    /// The worktree the session is pinned to, if any. A session without one
    /// works directly in the workspace checkout.
    pub worktree: Option<WorktreeId>,
    /// The working directory the first pane starts in.
    pub cwd: PathBuf,
    /// The client's terminal size at creation. The layout is sized from this
    /// when the first client attaches, not here.
    pub size: Size,
    /// Creation time, which also seeds `last_activity_ms` so a brand-new session
    /// sorts as the most recent one.
    pub now_ms: u64,
}

/// What to call a session when the user did not say.
///
/// Numbered rather than random, so `artm attach 3` is typeable.
fn default_name(taken: &dyn Fn(&str) -> bool) -> String {
    (0..10_000)
        .map(|n| n.to_string())
        .find(|candidate| !taken(candidate))
        .unwrap_or_else(|| "session".to_owned())
}

impl Registry {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.sessions.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.sessions.is_empty()
    }

    /// Create a session with one window and one pane.
    pub fn create(
        &mut self,
        spec: NewSession,
        build_pane: impl FnOnce(PaneId, WindowId) -> Pane,
    ) -> Result<SessionId> {
        let NewSession { name, workspace, worktree, cwd, size, now_ms } = spec;
        let name = match name {
            Some(n) => {
                if self.find_by_name(&n).is_some() {
                    return Err(Error::Config(format!("a session named {n:?} already exists")));
                }
                n
            }
            None => default_name(&|candidate| self.find_by_name(candidate).is_some()),
        };

        // Both ids before anything is built, so an exhausted counter refuses
        // the create without leaving half a session behind.
        let session_slot = mint_slot(&mut self.next_session_slot, "session")?;
        let pane_id = self.new_pane_id()?;
        let id = <SessionId as artm_core::Key>::from_parts(session_slot, 1);
        let window = self.next_window.insert(());
        let mut panes = PaneSet::new();
        let first = panes.insert(build_pane(pane_id, window));
        let _ = size;

        self.sessions.insert(
            id,
            Session {
                id,
                name: name.clone(),
                workspace,
                worktree,
                cwd: cwd.clone(),
                windows: vec![Window::new(window, "main".to_owned(), first)],
                panes,
                active_window: 0,
                env: BTreeMap::new(),
                attached: Vec::new(),
                zoomed: None,
                created_ms: now_ms,
                last_activity_ms: now_ms,
            },
        );
        Ok(id)
    }

    /// Allocate a window id for a session that is adding a tab.
    ///
    /// The allocator is the registry's rather than the session's because window
    /// ids are unique across the daemon: a `WindowId` travels on the wire in
    /// `SessionSnapshot::active_window` and on every `PaneSummary`, and an id
    /// that meant tab 2 in one session and tab 1 in another is an id a client
    /// cannot use to tell two tabs apart. Nothing is ever removed from it, so
    /// ids increase with creation order and therefore with tab position — the
    /// invariant [`Session::new_window`] depends on.
    pub fn new_window_id(&mut self) -> WindowId {
        self.next_window.insert(())
    }

    /// Mint a pane id.
    ///
    /// Generation 1 and an ever-climbing slot, which is the whole of the
    /// guarantee: **a pane id is unique across this daemon and is never handed
    /// out twice**, within a run and — with [`Self::restore_pane_slot`] —
    /// across one. Closing a pane drops the mapping and returns nothing to the
    /// allocator, so an id a client, a shim or a script is holding either names
    /// the pane it always named or names nothing at all. It can never come to
    /// name a different pane.
    ///
    /// The allocator is the registry's for the reason
    /// [`Self::new_window_id`]'s is, one step further: panes used to be held in
    /// a slot map *per session*, so slot 0 was the first pane of every session
    /// and `pane:0` denoted as many panes as there were sessions. Nothing on
    /// the wire changed to fix that — a `PaneId` is the same packed `u64` it
    /// always was — only where the number comes from.
    ///
    /// # Errors
    /// [`Error::Capacity`] once the slot space is exhausted. Unreachable by
    /// counting, but reachable through a state file that names a counter near
    /// the top -- which is why it is an error the caller reports rather than a
    /// panic that takes the daemon and every session in it down. It never
    /// saturates: a saturated counter would hand out one id for every pane
    /// after it, which is precisely the bug this allocator exists to prevent.
    pub fn new_pane_id(&mut self) -> Result<PaneId> {
        let slot = mint_slot(&mut self.next_pane_slot, "pane")?;
        Ok(<PaneId as artm_core::Key>::from_parts(slot, 1))
    }

    /// The next pane slot this registry would hand out, for persistence.
    #[must_use]
    pub const fn next_pane_slot(&self) -> u32 {
        self.next_pane_slot
    }

    /// Resume pane numbering where a previous daemon left off.
    ///
    /// Never backwards, like `artmd`'s `RunTable::restore_slot` — named rather
    /// than linked, because this crate does not depend on `artmd` and a link it
    /// cannot resolve fails the docs gate. A state file claiming less than this registry has already handed out is a stale
    /// write, and honouring it would mint a `PaneId` that already denotes
    /// something. Sessions themselves do not survive a restart — a pty is a
    /// file descriptor — but a persisted *run* record names the pane it ran in,
    /// so a restart that restarted the pane numbering would have that record
    /// pointing at a pane created afterwards.
    ///
    /// # Errors
    /// A slot at [`SLOT_LIMIT`] is refused and the counter left where it was:
    /// no id can be packed from it, and adopting it used to turn the next
    /// split into a panic.
    pub fn restore_pane_slot(&mut self, slot: u32) -> Result<()> {
        restore_slot(&mut self.next_pane_slot, slot, "pane")
    }

    /// The next session slot this registry would hand out, for persistence.
    #[must_use]
    pub const fn next_session_slot(&self) -> u32 {
        self.next_session_slot
    }

    /// Resume session numbering where a previous daemon left off.
    ///
    /// For the pane counter's reason: sessions do not survive a restart, but
    /// a persisted run record names the session it ran in, and a daemon that
    /// numbered sessions from 0 again would have that record claim a session
    /// created afterwards.
    ///
    /// # Errors
    /// As [`Self::restore_pane_slot`].
    pub fn restore_session_slot(&mut self, slot: u32) -> Result<()> {
        restore_slot(&mut self.next_session_slot, slot, "session")
    }

    #[must_use]
    pub fn get(&self, id: SessionId) -> Option<&Session> {
        self.sessions.get(&id)
    }

    pub fn get_mut(&mut self, id: SessionId) -> Option<&mut Session> {
        self.sessions.get_mut(&id)
    }

    /// Resolve a name, or a `sess:N` form, or a bare slot number.
    #[must_use]
    pub fn find_by_name(&self, name: &str) -> Option<SessionId> {
        if let Some(id) = self.sessions.iter().find(|(_, s)| s.name == name).map(|(id, _)| *id) {
            return Some(id);
        }
        let bare = name.strip_prefix("sess:").unwrap_or(name);
        let slot: u32 = bare.parse().ok()?;
        self.sessions.keys().copied().find(|k| artm_core::Key::slot(*k) == slot)
    }

    /// The session a new client should attach to: the most recently active one.
    #[must_use]
    pub fn most_recent(&self) -> Option<SessionId> {
        self.sessions.iter().max_by_key(|(_, s)| s.last_activity_ms).map(|(id, _)| *id)
    }

    pub fn remove(&mut self, id: SessionId) -> Option<Session> {
        self.sessions.remove(&id)
    }

    pub fn iter(&self) -> impl Iterator<Item = (SessionId, &Session)> + '_ {
        self.sessions.iter().map(|(id, s)| (*id, s))
    }

    pub fn iter_mut(&mut self) -> impl Iterator<Item = (SessionId, &mut Session)> + '_ {
        self.sessions.iter_mut().map(|(id, s)| (*id, s))
    }

    /// Locate a pane anywhere in the registry.
    ///
    /// Exactly one session can answer, because [`Self::new_pane_id`] mints
    /// every pane id this daemon has from one counter: this is a search of an
    /// unambiguous key space, and `None` means the pane is **gone**, not that
    /// it was looked for in the wrong place.
    ///
    /// It is a lookup, not an authorization. `artmd` resolves a pane through
    /// the session the asking client is attached to, and that attachment *is*
    /// the access check; making ids globally unique deliberately did not make
    /// every pane nameable by every client.
    #[must_use]
    pub fn find_pane(&self, pane: PaneId) -> Option<(SessionId, &Pane)> {
        self.sessions.iter().find_map(|(id, s)| s.pane(pane).map(|p| (*id, p)))
    }

    pub fn find_pane_mut(&mut self, pane: PaneId) -> Option<(SessionId, &mut Pane)> {
        self.sessions.iter_mut().find_map(|(id, s)| s.pane_mut(pane).map(|p| (*id, p)))
    }

    /// Detach a client from whatever it was attached to.
    pub fn detach_client(&mut self, client: ClientId) {
        for s in self.sessions.values_mut() {
            s.attached.retain(|c| *c != client);
        }
    }

    /// Sessions whose worktree is `worktree`.
    ///
    /// Used before pruning: more than one live session referencing a worktree
    /// blocks automatic removal.
    pub fn sessions_using(&self, worktree: WorktreeId) -> impl Iterator<Item = SessionId> + '_ {
        self.sessions.iter().filter(move |(_, s)| s.worktree == Some(worktree)).map(|(id, _)| *id)
    }

    /// Whether any session has a pane whose cwd lies inside `path`.
    ///
    /// One of the checks that blocks removing a worktree out from under live work.
    #[must_use]
    pub fn any_pane_under(&self, path: &Path) -> bool {
        self.sessions.values().flat_map(|s| s.panes.values()).any(|p| p.cwd.starts_with(path))
    }

    /// Per-state run counts across every session, for the status bar.
    #[must_use]
    pub fn run_state_counts(
        &self,
        states: &dyn Fn(PaneId) -> Option<TaskState>,
    ) -> Vec<(TaskState, u32)> {
        let mut counts: BTreeMap<&'static str, (TaskState, u32)> = BTreeMap::new();
        for s in self.sessions.values() {
            for (id, _) in s.panes.iter() {
                if let Some(st) = states(id) {
                    counts.entry(st.as_str()).or_insert((st, 0)).1 += 1;
                }
            }
        }
        counts.into_values().collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pane::PaneKind;
    use artm_core::{Key, Rect};

    fn shell(id: PaneId, window: WindowId) -> Pane {
        Pane::new(
            id,
            window,
            PaneKind::Shell,
            Size::new(80, 24),
            "/tmp".into(),
            artm_grid::Limits::default(),
        )
    }

    /// A `NewSession` with everything but the name at a sensible default, so a
    /// test only states the fact it is actually about.
    fn spec(name: Option<&str>) -> NewSession {
        NewSession {
            name: name.map(ToOwned::to_owned),
            workspace: WorkspaceId::from_parts(0, 1),
            worktree: None,
            cwd: "/tmp".into(),
            size: Size::new(80, 24),
            now_ms: 0,
        }
    }

    fn make(reg: &mut Registry, name: Option<&str>) -> SessionId {
        reg.create(spec(name), shell).expect("create should succeed")
    }

    #[test]
    fn a_new_session_has_one_window_and_one_pane() {
        let mut reg = Registry::new();
        let id = make(&mut reg, Some("work"));
        let s = reg.get(id).unwrap();
        assert_eq!(s.windows.len(), 1);
        assert_eq!(s.panes.len(), 1);
        assert_eq!(s.name, "work");
        assert!(s.focus().is_some());
    }

    #[test]
    fn duplicate_names_are_refused() {
        let mut reg = Registry::new();
        make(&mut reg, Some("dup"));
        let err = reg.create(spec(Some("dup")), shell).unwrap_err();
        assert!(matches!(err, Error::Config(_)));
        assert_eq!(reg.len(), 1);
    }

    #[test]
    fn unnamed_sessions_get_typeable_numbers() {
        let mut reg = Registry::new();
        let a = make(&mut reg, None);
        let b = make(&mut reg, None);
        assert_eq!(reg.get(a).unwrap().name, "0");
        assert_eq!(reg.get(b).unwrap().name, "1", "numbers should not collide");
    }

    #[test]
    fn lookup_accepts_a_name_an_id_form_or_a_bare_number() {
        let mut reg = Registry::new();
        let id = make(&mut reg, Some("alpha"));
        assert_eq!(reg.find_by_name("alpha"), Some(id));
        assert_eq!(reg.find_by_name(&id.to_string()), Some(id));
        assert_eq!(reg.find_by_name(&Key::slot(id).to_string()), Some(id));
        assert_eq!(reg.find_by_name("nope"), None);
    }

    /// A name that looks like a number must win over the slot interpretation, or
    /// naming a session "7" would make it unreachable by that name.
    #[test]
    fn an_explicit_numeric_name_wins_over_slot_lookup() {
        let mut reg = Registry::new();
        // Slot 0 holds this one, and it is *not* called "7".
        let in_slot_zero = make(&mut reg, Some("first"));
        let named_seven = make(&mut reg, Some("7"));
        assert_ne!(in_slot_zero, named_seven);
        assert_eq!(reg.find_by_name("7"), Some(named_seven), "the name must win");
        // The slot fallback still works for a number no session is named.
        assert_eq!(reg.find_by_name("0"), Some(in_slot_zero));
    }

    /// An explicit name that an auto-named session already took is refused,
    /// rather than producing two sessions answering to the same name.
    #[test]
    fn an_explicit_name_colliding_with_an_auto_name_is_refused() {
        let mut reg = Registry::new();
        let auto = make(&mut reg, None);
        assert_eq!(reg.get(auto).unwrap().name, "0");
        assert!(reg.create(spec(Some("0")), shell).is_err());
    }

    #[test]
    fn most_recent_tracks_activity_not_creation() {
        let mut reg = Registry::new();
        let a = make(&mut reg, Some("a"));
        let b = make(&mut reg, Some("b"));
        reg.get_mut(a).unwrap().last_activity_ms = 500;
        reg.get_mut(b).unwrap().last_activity_ms = 100;
        assert_eq!(reg.most_recent(), Some(a), "attach should land on the active session");
    }

    #[test]
    fn panes_are_findable_across_sessions() {
        let mut reg = Registry::new();
        let a = make(&mut reg, Some("a"));
        make(&mut reg, Some("b"));
        let pane = reg.get(a).unwrap().focus().unwrap();
        assert_eq!(reg.find_pane(pane).map(|(s, _)| s), Some(a));
        assert!(reg.find_pane(PaneId::from_parts(99, 1)).is_none());
    }

    /// Split the focused pane of `session`, the way the daemon does: mint from
    /// the registry's allocator, then hand the id to the session.
    fn split(reg: &mut Registry, session: SessionId) -> Option<PaneId> {
        let id = reg.new_pane_id().ok()?;
        let s = reg.get_mut(session)?;
        let target = s.focus()?;
        s.split(id, target, crate::Axis::Cols, shell)
    }

    /// The ambiguity gap 4 named: two sessions, and the first pane of each.
    ///
    /// This is the whole fix in one assertion. Both of these used to be
    /// `pane:0@1`.
    #[test]
    fn the_first_pane_of_two_sessions_is_two_different_ids() {
        let mut reg = Registry::new();
        let a = make(&mut reg, Some("a"));
        let b = make(&mut reg, Some("b"));
        let first = reg.get(a).unwrap().focus().unwrap();
        let second = reg.get(b).unwrap().focus().unwrap();
        assert_ne!(first, second, "a pane id must name one pane across the daemon");
        assert_eq!(reg.find_pane(first).map(|(s, _)| s), Some(a));
        assert_eq!(reg.find_pane(second).map(|(s, _)| s), Some(b));
        assert!(reg.get(a).unwrap().pane(second).is_none(), "and not the other session's");
        assert!(reg.get(b).unwrap().pane(first).is_none());
    }

    /// Closing the last pane of a session and creating another: the boundary
    /// where a per-session allocator would reset.
    #[test]
    fn the_last_pane_of_a_session_does_not_hand_its_id_back() {
        let mut reg = Registry::new();
        let a = make(&mut reg, Some("a"));
        let only = reg.get(a).unwrap().focus().unwrap();
        // The session's last pane cannot be closed — that rule is the layout's
        // — so the way its panes reach zero is the session going away.
        assert!(reg.remove(a).is_some());
        let b = make(&mut reg, Some("b"));
        let next = reg.get(b).unwrap().focus().unwrap();
        assert_ne!(next, only, "the id of a pane that is gone is not reissued");
        assert!(reg.find_pane(only).is_none(), "and it still resolves to gone");
    }

    /// A stale id resolves to gone, not to the pane that took its place.
    ///
    /// This is the property an agent holding `pane:7` is relying on: the
    /// request fails rather than landing somewhere else.
    #[test]
    fn a_closed_panes_id_never_names_the_next_pane() {
        let mut reg = Registry::new();
        let a = make(&mut reg, Some("a"));
        let second = split(&mut reg, a).expect("a split");
        let area = Rect::new(0, 0, 80, 24);
        assert!(reg.get_mut(a).unwrap().close_pane(second, area));
        assert!(reg.find_pane(second).is_none(), "closed means gone");
        let third = split(&mut reg, a).expect("a second split");
        assert_ne!(third, second, "the next pane is not the dead one by another name");
        assert!(reg.find_pane(second).is_none(), "and the dead id is still dead");
        assert_eq!(reg.find_pane(third).map(|(s, _)| s), Some(a));
    }

    /// Restoring never moves the counter backwards, because a `state.json`
    /// claiming less than has been handed out is a stale write.
    #[test]
    fn restoring_the_pane_counter_never_reissues_an_id() {
        let mut reg = Registry::new();
        let a = reg.new_pane_id().unwrap();
        let b = reg.new_pane_id().unwrap();
        assert_eq!(reg.next_pane_slot(), 2);
        reg.restore_pane_slot(1).unwrap();
        assert_eq!(reg.next_pane_slot(), 2, "a stale number is ignored");
        reg.restore_pane_slot(900).unwrap();
        let c = reg.new_pane_id().unwrap();
        assert!([a, b].iter().all(|id| *id != c));
        assert_eq!(Key::slot(c), 900, "numbering resumes where the file says");
    }

    /// The arithmetic invariant, over random pane and session sequences: **no
    /// pane id is ever issued twice**, and no two live panes share one. A
    /// failure here is an agent's keystroke landing in somebody else's pane,
    /// which is why it is checked and not argued.
    #[test]
    fn random_pane_sequences_never_issue_an_id_twice() {
        for seed in 0..40u32 {
            let mut state = seed.wrapping_mul(2_654_435_761).wrapping_add(1);
            let mut next = move || {
                state ^= state << 13;
                state ^= state >> 17;
                state ^= state << 5;
                state
            };
            let mut reg = Registry::new();
            let mut names = 0u32;
            let mut ever: Vec<PaneId> = Vec::new();
            let area = Rect::new(0, 0, 80, 24);

            for step in 0..60 {
                let sessions: Vec<SessionId> = reg.iter().map(|(id, _)| id).collect();
                // With no session there is only one thing to do, which is also
                // how the first step always goes.
                let op = if sessions.is_empty() { 0 } else { next() % 10 };
                match op {
                    0..=1 => {
                        names += 1;
                        let id = make(&mut reg, Some(&names.to_string()));
                        ever.extend(reg.get(id).unwrap().panes.keys());
                    }
                    2..=5 => {
                        let target = sessions[(next() as usize) % sessions.len()];
                        if let Some(id) = split(&mut reg, target) {
                            ever.push(id);
                        }
                    }
                    6..=7 => {
                        let target = sessions[(next() as usize) % sessions.len()];
                        let window = reg.get(target).unwrap().window().map(|w| w.id);
                        if let Some(w) = window {
                            let id = reg.new_pane_id().unwrap();
                            ever.push(id);
                            reg.get_mut(target).unwrap().new_window(w, "w".into(), id, shell);
                        }
                    }
                    8 => {
                        let target = sessions[(next() as usize) % sessions.len()];
                        let victim = reg
                            .get(target)
                            .and_then(|s| s.panes.keys().nth((next() as usize) % s.panes.len()));
                        if let Some(v) = victim {
                            reg.get_mut(target).unwrap().close_pane(v, area);
                        }
                    }
                    _ => {
                        let target = sessions[(next() as usize) % sessions.len()];
                        reg.remove(target);
                    }
                }

                let where_ = format!("seed {seed} step {step}");
                let mut sorted = ever.clone();
                sorted.sort_unstable();
                let before = sorted.len();
                sorted.dedup();
                assert_eq!(sorted.len(), before, "{where_}: an id was issued twice");

                let mut live: Vec<PaneId> =
                    reg.iter().flat_map(|(_, s)| s.panes.keys().collect::<Vec<_>>()).collect();
                let live_count = live.len();
                live.sort_unstable();
                live.dedup();
                assert_eq!(live.len(), live_count, "{where_}: two live panes share an id");
                for id in live {
                    assert!(ever.contains(&id), "{where_}: a live pane nothing minted");
                    assert!(reg.find_pane(id).is_some(), "{where_}: a live pane not findable");
                }
                for id in &ever {
                    if reg.find_pane(*id).is_none() {
                        continue;
                    }
                    let holders = reg.iter().filter(|(_, s)| s.pane(*id).is_some()).count();
                    assert_eq!(holders, 1, "{where_}: {id:?} is in more than one session");
                }
            }
        }
    }

    /// A state file naming the top of the slot space used to be adopted, and
    /// the next split then panicked inside `Key::from_parts` -- taking every
    /// session in the daemon with it.
    #[test]
    fn an_unpackable_persisted_slot_is_refused_and_minting_never_panics() {
        let mut reg = Registry::new();
        assert!(reg.restore_pane_slot(u32::MAX).is_err(), "no id can be packed from it");
        assert!(reg.restore_session_slot(u32::MAX).is_err());
        assert_eq!(reg.next_pane_slot(), 0, "a refused value leaves the counter alone");
        reg.new_pane_id().expect("minting still works");

        // The last packable slot is honoured, and the one after it is an
        // error rather than a panic or a repeat.
        reg.restore_pane_slot(u32::MAX - 1).unwrap();
        let last = reg.new_pane_id().expect("the last slot is usable");
        assert_eq!(Key::slot(last), u32::MAX - 1);
        assert!(matches!(reg.new_pane_id(), Err(Error::Capacity(_))));
        assert!(matches!(reg.new_pane_id(), Err(Error::Capacity(_))), "and stays exhausted");
        assert!(reg.create(spec(Some("x")), shell).is_err(), "a create is refused, not a panic");
        assert!(reg.is_empty(), "and leaves nothing half-built");
    }

    /// Session ids are never reused -- not after the only session closes, and
    /// not across a restart that restored the counter -- because a persisted
    /// run record names the session it ran in.
    #[test]
    fn session_ids_are_never_reissued_and_survive_a_restart() {
        let mut reg = Registry::new();
        let a = make(&mut reg, Some("a"));
        assert!(reg.remove(a).is_some());
        let b = make(&mut reg, Some("b"));
        assert_ne!(a, b, "a freed session slot is not handed back");
        assert_eq!(reg.next_session_slot(), 2);

        let mut after = Registry::new();
        after.restore_session_slot(reg.next_session_slot()).unwrap();
        let c = make(&mut after, Some("c"));
        assert!(c != a && c != b, "a restarted daemon does not reissue {a:?} or {b:?}");
        after.restore_session_slot(0).unwrap();
        assert_eq!(after.next_session_slot(), 3, "never backwards");
    }

    #[test]
    fn detaching_a_client_removes_it_everywhere() {
        let mut reg = Registry::new();
        let a = make(&mut reg, Some("a"));
        let c = ClientId::from_parts(1, 1);
        reg.get_mut(a).unwrap().attached.push(c);
        reg.detach_client(c);
        assert!(reg.get(a).unwrap().attached.is_empty());
    }

    /// One of the safety checks that stops a worktree being removed while it is
    /// in use.
    #[test]
    fn sessions_using_a_worktree_are_reported() {
        let mut reg = Registry::new();
        let wt = WorktreeId::from_parts(4, 1);
        let id = reg
            .create(
                NewSession { worktree: Some(wt), cwd: "/tmp/wt".into(), ..spec(Some("w")) },
                shell,
            )
            .unwrap();
        assert_eq!(reg.sessions_using(wt).collect::<Vec<_>>(), vec![id]);
        assert_eq!(reg.sessions_using(WorktreeId::from_parts(5, 1)).count(), 0);
    }

    #[test]
    fn panes_inside_a_path_are_detected() {
        let mut reg = Registry::new();
        make(&mut reg, Some("a"));
        assert!(reg.any_pane_under(Path::new("/tmp")), "a pane cwd inside the path must be seen");
        assert!(!reg.any_pane_under(Path::new("/nonexistent")));
    }

    #[test]
    fn removing_a_session_drops_it() {
        let mut reg = Registry::new();
        let id = make(&mut reg, Some("gone"));
        assert!(reg.remove(id).is_some());
        assert!(reg.is_empty());
        assert!(reg.get(id).is_none());
        assert!(reg.remove(id).is_none());
    }

    #[test]
    fn run_state_counts_group_by_state() {
        let mut reg = Registry::new();
        let a = make(&mut reg, Some("a"));
        let pane = reg.get(a).unwrap().focus().unwrap();
        let counts = reg.run_state_counts(&|p| {
            if p == pane { Some(TaskState::Working) } else { None }
        });
        assert_eq!(counts, vec![(TaskState::Working, 1)]);
    }
}
