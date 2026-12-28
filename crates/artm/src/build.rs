//! Whether the daemon this client talks to is the build it came with.
//!
//! The handshake refuses a daemon whose protocol *major* differs, and nothing
//! else. Two builds of one release speak the same major, report the same
//! package version, and can still differ in everything that changed between
//! them -- so a client could drive a twelve-day-old daemon for a whole
//! session, getting results that made no sense, with nothing on screen saying
//! why. Both binaries now carry a build identity (`crates/artm/build.rs`) in
//! their version, `0.1.3+<id>`, and this module holds the two side by side.
//!
//! **No false alarms.** An id of `unknown` on either side -- a build with no
//! git and no `ARTM_BUILD_ID` -- is silence, never a warning: a note that cries
//! wolf on every Nix-less tarball build is a note people learn to ignore. A
//! daemon whose version has no `+` at all is a different matter: every daemon
//! built since build ids exist appends one, so a bare `0.1.3` is from before
//! them, and that is a known difference rather than an unknown one.

use std::time::{Duration, SystemTime};

/// What one side's version string says.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Build<'a> {
    /// The package version, `0.1.3`.
    pub package: &'a str,
    /// What follows the `+`. `None` for a version with no `+`, which is a build
    /// from before build ids were carried.
    pub id: Option<&'a str>,
}

impl<'a> Build<'a> {
    /// Split `0.1.3+abc1234` into its package version and its id.
    #[must_use]
    pub fn parse(version: &'a str) -> Self {
        let version = version.trim();
        match version.split_once('+') {
            Some((package, id)) => Self { package, id: Some(id) },
            None => Self { package: version, id: None },
        }
    }

    /// Whether the id says nothing about which build this is.
    fn id_unknown(self) -> bool {
        self.id.is_some_and(|id| id.is_empty() || id == "unknown")
    }
}

/// What holding two builds side by side found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    /// The same build, as far as either side can say.
    Same,
    /// Certainly different builds.
    Different,
    /// One side cannot say which build it is, so nothing is claimed.
    Unknown,
}

/// Compare this client's version with the daemon's.
///
/// In order: a different package version is a different build whatever the
/// ids say; an `unknown` id on either side is [`Verdict::Unknown`]; a daemon
/// with no id at all predates build ids and is [`Verdict::Different`] from a
/// client that has one; otherwise the ids decide.
#[must_use]
pub fn compare(client: &str, daemon: &str) -> Verdict {
    let (c, d) = (Build::parse(client), Build::parse(daemon));
    if c.package != d.package {
        return Verdict::Different;
    }
    if c.id_unknown() || d.id_unknown() {
        return Verdict::Unknown;
    }
    match (c.id, d.id) {
        (Some(a), Some(b)) if a == b => Verdict::Same,
        (Some(_), _) => Verdict::Different,
        // A client with no id cannot be this build; say nothing rather than
        // guess.
        (None, _) => Verdict::Unknown,
    }
}

/// The sentence a mismatch earns, or `None` when there is nothing to say.
///
/// `started` is how long ago the daemon started, when that is known. The
/// daemon's version is filtered to printable characters, because it is the
/// peer's text and it is about to be drawn on the user's terminal.
#[must_use]
pub fn mismatch_note(client: &str, daemon: &str, started: Option<Duration>) -> Option<String> {
    if compare(client, daemon) != Verdict::Different {
        return None;
    }
    let shown: String = daemon.trim().chars().filter(|c| !c.is_control()).collect();
    let age = started_ago(started);
    Some(format!(
        "artmd is a different build ({shown}{age}) than this artm ({client}); `artm kill-server` \
         then reopen to update — that ends its sessions"
    ))
}

/// What the status row keeps saying for as long as the mismatch lasts: the
/// whole sentence is a toast and a notice in the event log, and this is the
/// part that fits beside the mode.
pub const STATUS_SEGMENT: &str = "artmd is another build";

/// How long ago the daemon behind `socket` started, read from the socket
/// file's modification time.
///
/// The daemon binds the socket once, at start, and traffic on a unix socket
/// does not touch its inode, so the time it was last modified is the time it
/// was created. `None` when the file cannot be read or the clock disagrees,
/// in which case the note leaves the age out rather than inventing one.
#[must_use]
pub fn socket_age(socket: &std::path::Path, now: SystemTime) -> Option<Duration> {
    let modified = std::fs::metadata(socket).ok()?.modified().ok()?;
    now.duration_since(modified).ok()
}

/// `, started 12d ago`, or nothing when the age is unknown. The age is spelled
/// the sidebar's way: `41s`, `2m`, `3h`, `12d`.
#[must_use]
pub fn started_ago(started: Option<Duration>) -> String {
    started.map_or_else(String::new, |d| {
        format!(
            ", started {} ago",
            crate::tree::age(u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_version_splits_at_the_plus() {
        assert_eq!(Build::parse("0.1.3+abc1234"), Build { package: "0.1.3", id: Some("abc1234") });
        assert_eq!(Build::parse("0.1.3"), Build { package: "0.1.3", id: None });
        assert_eq!(
            Build::parse("0.1.3+abc1234-dirty"),
            Build { package: "0.1.3", id: Some("abc1234-dirty") }
        );
    }

    #[test]
    fn one_build_is_the_same_build() {
        assert_eq!(compare("0.1.3+abc1234", "0.1.3+abc1234"), Verdict::Same);
        assert_eq!(compare("0.1.3+abc1234-dirty", "0.1.3+abc1234-dirty"), Verdict::Same);
    }

    #[test]
    fn two_commits_are_two_builds() {
        assert_eq!(compare("0.1.3+def4567", "0.1.3+abc1234"), Verdict::Different);
        // A dirty build of a commit is not that commit.
        assert_eq!(compare("0.1.3+abc1234-dirty", "0.1.3+abc1234"), Verdict::Different);
    }

    /// The case that motivated all of this: a daemon from before build ids
    /// reports a bare package version, which no daemon built since does.
    #[test]
    fn a_daemon_from_before_build_ids_is_a_different_build() {
        assert_eq!(compare("0.1.3+def4567", "0.1.3"), Verdict::Different);
    }

    #[test]
    fn an_unknown_id_on_either_side_says_nothing() {
        assert_eq!(compare("0.1.3+unknown", "0.1.3+abc1234"), Verdict::Unknown);
        assert_eq!(compare("0.1.3+abc1234", "0.1.3+unknown"), Verdict::Unknown);
        assert_eq!(compare("0.1.3+unknown", "0.1.3+unknown"), Verdict::Unknown);
        assert_eq!(compare("0.1.3+unknown", "0.1.3"), Verdict::Unknown);
        assert_eq!(compare("0.1.3+abc1234", "0.1.3+"), Verdict::Unknown);
        assert_eq!(compare("0.1.3", "0.1.3+abc1234"), Verdict::Unknown);
        assert_eq!(mismatch_note("0.1.3+unknown", "0.1.3+abc1234", None), None);
    }

    /// The package version is a fact even where the ids are not.
    #[test]
    fn a_different_release_is_a_different_build_whatever_the_ids() {
        assert_eq!(compare("0.1.4+unknown", "0.1.3+unknown"), Verdict::Different);
        assert_eq!(compare("0.1.4+abc1234", "0.1.3+abc1234"), Verdict::Different);
    }

    #[test]
    fn the_note_names_both_builds_the_age_and_the_cost() {
        let day = Duration::from_secs(86_400);
        let note =
            mismatch_note("0.1.3+def4567", "0.1.3+abc1234", Some(day * 12)).expect("a mismatch");
        assert_eq!(
            note,
            "artmd is a different build (0.1.3+abc1234, started 12d ago) than this artm \
             (0.1.3+def4567); `artm kill-server` then reopen to update — that ends its sessions"
        );
        let undated = mismatch_note("0.1.3+def4567", "0.1.3", None).expect("a mismatch");
        assert!(undated.starts_with("artmd is a different build (0.1.3) than"), "{undated}");
        assert_eq!(mismatch_note("0.1.3+abc1234", "0.1.3+abc1234", Some(day)), None);
    }

    #[test]
    fn the_daemons_text_cannot_draw_on_the_terminal() {
        let note = mismatch_note("0.1.3+def4567", "0.1.3+abc\x1b[2J", None).expect("a mismatch");
        assert!(!note.contains('\x1b'), "{note:?}");
    }

    #[test]
    fn this_builds_own_version_carries_an_id() {
        assert!(Build::parse(crate::CLIENT_VERSION).id.is_some(), "{}", crate::CLIENT_VERSION);
        assert_ne!(compare(crate::CLIENT_VERSION, crate::CLIENT_VERSION), Verdict::Different);
    }

    #[test]
    fn a_socket_is_as_old_as_its_file() {
        let dir = std::env::temp_dir().join(format!("artm-build-age-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("a dir");
        let file = dir.join("default.sock");
        std::fs::write(&file, b"").expect("a file");
        let later = SystemTime::now() + Duration::from_secs(3600);
        let age = socket_age(&file, later).expect("an age");
        assert!(age >= Duration::from_secs(3599), "{age:?}");
        assert_eq!(socket_age(&dir.join("missing.sock"), later), None);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
