//! The set of live sessions.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use artm_core::{
    ClientId, Error, PaneId, Result, SessionId, Size, SlotMap, TaskState, WindowId, WorkspaceId,
    WorktreeId,
};

use crate::pane::Pane;
use crate::session::{Session, Window};

/// Everything the daemon knows about sessions.
#[derive(Debug, Default)]
pub struct Registry {
    sessions: SlotMap<SessionId, Session>,
    /// Allocates window ids, which are not slot-mapped because windows live in a
    /// `Vec` ordered by tab position.
    next_window: SlotMap<WindowId, ()>,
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
        name: Option<String>,
        workspace: WorkspaceId,
        worktree: Option<WorktreeId>,
        cwd: PathBuf,
        size: Size,
        now_ms: u64,
        build_pane: impl FnOnce(PaneId, WindowId) -> Pane,
    ) -> Result<SessionId> {
        let name = match name {
            Some(n) => {
                if self.find_by_name(&n).is_some() {
                    return Err(Error::Config(format!("a session named {n:?} already exists")));
                }
                n
            }
            None => default_name(&|candidate| self.find_by_name(candidate).is_some()),
        };

        let window = self.next_window.insert(());
        let mut panes = SlotMap::new();
        let first = panes.insert_with(|id| build_pane(id, window));
        let _ = size;

        Ok(self.sessions.insert_with(|id| Session {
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
        }))
    }

    #[must_use]
    pub fn get(&self, id: SessionId) -> Option<&Session> {
        self.sessions.get(id)
    }

    pub fn get_mut(&mut self, id: SessionId) -> Option<&mut Session> {
        self.sessions.get_mut(id)
    }

    /// Resolve a name, or a `sess:N` form, or a bare slot number.
    #[must_use]
    pub fn find_by_name(&self, name: &str) -> Option<SessionId> {
        if let Some(id) = self.sessions.iter().find(|(_, s)| s.name == name).map(|(id, _)| id) {
            return Some(id);
        }
        let bare = name.strip_prefix("sess:").unwrap_or(name);
        let slot: u32 = bare.parse().ok()?;
        self.sessions.keys().find(|k| artm_core::Key::slot(*k) == slot)
    }

    /// The session a new client should attach to: the most recently active one.
    #[must_use]
    pub fn most_recent(&self) -> Option<SessionId> {
        self.sessions
            .iter()
            .max_by_key(|(_, s)| s.last_activity_ms)
            .map(|(id, _)| id)
    }

    pub fn remove(&mut self, id: SessionId) -> Option<Session> {
        self.sessions.remove(id)
    }

    pub fn iter(&self) -> impl Iterator<Item = (SessionId, &Session)> + '_ {
        self.sessions.iter()
    }

    pub fn iter_mut(&mut self) -> impl Iterator<Item = (SessionId, &mut Session)> + '_ {
        self.sessions.iter_mut()
    }

    /// Locate a pane anywhere in the registry.
    #[must_use]
    pub fn find_pane(&self, pane: PaneId) -> Option<(SessionId, &Pane)> {
        self.sessions.iter().find_map(|(id, s)| s.pane(pane).map(|p| (id, p)))
    }

    pub fn find_pane_mut(&mut self, pane: PaneId) -> Option<(SessionId, &mut Pane)> {
        self.sessions.iter_mut().find_map(|(id, s)| s.pane_mut(pane).map(|p| (id, p)))
    }

    /// Detach a client from whatever it was attached to.
    pub fn detach_client(&mut self, client: ClientId) {
        for (_, s) in self.sessions.iter_mut() {
            s.attached.retain(|c| *c != client);
        }
    }

    /// Sessions whose worktree is `worktree`.
    ///
    /// Used before pruning: more than one live session referencing a worktree
    /// blocks automatic removal.
    pub fn sessions_using(&self, worktree: WorktreeId) -> impl Iterator<Item = SessionId> + '_ {
        self.sessions
            .iter()
            .filter(move |(_, s)| s.worktree == Some(worktree))
            .map(|(id, _)| id)
    }

    /// Whether any session has a pane whose cwd lies inside `path`.
    ///
    /// One of the checks that blocks removing a worktree out from under live work.
    #[must_use]
    pub fn any_pane_under(&self, path: &Path) -> bool {
        self.sessions
            .values()
            .flat_map(|s| s.panes.values())
            .any(|p| p.cwd.starts_with(path))
    }

    /// Per-state run counts across every session, for the status bar.
    #[must_use]
    pub fn run_state_counts(&self, states: &dyn Fn(PaneId) -> Option<TaskState>) -> Vec<(TaskState, u32)> {
        let mut counts: BTreeMap<&'static str, (TaskState, u32)> = BTreeMap::new();
        for (_, s) in self.sessions.iter() {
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
    use artm_core::Key;

    fn shell(id: PaneId, window: WindowId) -> Pane {
        Pane::new(id, window, PaneKind::Shell, Size::new(80, 24), "/tmp".into(), artm_grid::Limits::default())
    }

    fn make(reg: &mut Registry, name: Option<&str>) -> SessionId {
        reg.create(
            name.map(ToOwned::to_owned),
            WorkspaceId::from_parts(0, 1),
            None,
            "/tmp".into(),
            Size::new(80, 24),
            0,
            shell,
        )
        .expect("create should succeed")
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
        let err = reg
            .create(Some("dup".into()), WorkspaceId::from_parts(0, 1), None, "/tmp".into(), Size::new(80, 24), 0, shell)
            .unwrap_err();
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
        assert!(
            reg.create(Some("0".into()), WorkspaceId::from_parts(0, 1), None, "/tmp".into(), Size::new(80, 24), 0, shell)
                .is_err()
        );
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
            .create(Some("w".into()), WorkspaceId::from_parts(0, 1), Some(wt), "/tmp/wt".into(), Size::new(80, 24), 0, shell)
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
