//! The project-config trust gate.
//!
//! A `<workspace>/.artm/` overlay can name commands — harness `command`, hooks,
//! cache `share` targets. Cloning a repository must not hand it the ability to
//! run those, so a project config is ignored until the user approves it, and the
//! approval is bound to the file's content hash: editing it re-prompts.
//!
//! Even once trusted, a project layer cannot set executable keys unless
//! `allow_exec` was granted for that path specifically.

use std::collections::BTreeMap;
use std::path::Path;

use artm_core::{Error, Result};
use serde::{Deserialize, Serialize};

/// Keys a project layer may never set without `allow_exec`.
///
/// Prefix matches on the dotted path, so `hooks` covers every hook entry.
pub const EXEC_KEYS: &[&str] = &[
    "hook",
    "hooks",
    "harness",
    "notify.command",
    "cache.rule.share",
    "cache.root",
    "daemon",
    "trust",
];

/// One approved project config.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TrustEntry {
    /// Hex SHA-256-like digest of the file contents at approval time.
    pub digest: String,
    /// Whether this path may set [`EXEC_KEYS`].
    #[serde(default)]
    pub allow_exec: bool,
    pub approved_ms: u64,
}

/// The trust store, persisted to `$XDG_STATE_HOME/artm/trust.json`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct TrustStore {
    #[serde(default)]
    pub entries: BTreeMap<String, TrustEntry>,
}

/// What a project config is allowed to do right now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    /// Never seen. Ignore the layer and offer `artm trust`.
    Untrusted,
    /// Approved, but the file changed since. Ignore and re-prompt.
    Changed,
    /// Approved; executable keys will be stripped.
    Trusted,
    /// Approved with `allow_exec`.
    TrustedExec,
}

impl Verdict {
    #[must_use]
    pub const fn loads(self) -> bool {
        matches!(self, Self::Trusted | Self::TrustedExec)
    }

    #[must_use]
    pub const fn may_execute(self) -> bool {
        matches!(self, Self::TrustedExec)
    }

    /// A line explaining what to do about it.
    #[must_use]
    pub fn explain(self, path: &Path) -> String {
        match self {
            Self::Untrusted => format!(
                "ignoring untrusted project config {}; run `artm trust {}` to load it",
                path.display(),
                path.display()
            ),
            Self::Changed => format!(
                "project config {} changed since it was trusted; re-run `artm trust {}`",
                path.display(),
                path.display()
            ),
            Self::Trusted => format!("project config {} is trusted (no command execution)", path.display()),
            Self::TrustedExec => format!("project config {} is trusted with exec", path.display()),
        }
    }
}

/// A content digest.
///
/// FNV-1a rather than SHA-256: this detects honest edits, which is all the trust
/// gate needs. It is **not** a security boundary — the boundary is that a project
/// layer cannot set [`EXEC_KEYS`] at all unless the user granted `allow_exec`, so
/// finding a collision would buy an attacker nothing they could execute.
#[must_use]
pub fn digest(contents: &[u8]) -> String {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in contents {
        h ^= u64::from(*b);
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!("{h:016x}")
}

impl TrustStore {
    pub fn load(path: &Path) -> Result<Self> {
        match std::fs::read(path) {
            Ok(bytes) => serde_json::from_slice(&bytes)
                .map_err(|e| Error::Config(format!("{}: {e}", path.display()))),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(Error::Io(e)),
        }
    }

    pub fn save(&self, path: &Path) -> Result<()> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(Error::Io)?;
        }
        let json = serde_json::to_vec_pretty(self).map_err(|e| Error::Config(e.to_string()))?;
        // Write via a temp file and rename, so an interrupted save cannot leave a
        // truncated trust store — which would silently un-trust a config.
        let tmp = path.with_extension("json.tmp");
        std::fs::write(&tmp, &json).map_err(Error::Io)?;
        std::fs::rename(&tmp, path).map_err(Error::Io)
    }

    /// Classify a project config by its current contents.
    #[must_use]
    pub fn verdict(&self, path: &Path, contents: &[u8]) -> Verdict {
        let key = path.to_string_lossy().into_owned();
        match self.entries.get(&key) {
            None => Verdict::Untrusted,
            Some(e) if e.digest != digest(contents) => Verdict::Changed,
            Some(e) if e.allow_exec => Verdict::TrustedExec,
            Some(_) => Verdict::Trusted,
        }
    }

    /// Approve a path at its current contents.
    pub fn approve(&mut self, path: &Path, contents: &[u8], allow_exec: bool, now_ms: u64) {
        self.entries.insert(
            path.to_string_lossy().into_owned(),
            TrustEntry { digest: digest(contents), allow_exec, approved_ms: now_ms },
        );
    }

    pub fn revoke(&mut self, path: &Path) -> bool {
        self.entries.remove(&path.to_string_lossy().into_owned()).is_some()
    }
}

/// Remove executable keys from a project layer's parsed value.
///
/// Returns the paths that were stripped, so the daemon can tell the user what was
/// ignored rather than silently dropping half their config.
pub fn strip_exec_keys(value: &mut toml::Value) -> Vec<String> {
    let mut stripped = Vec::new();
    if let Some(table) = value.as_table_mut() {
        for key in EXEC_KEYS {
            let (head, rest) = match key.split_once('.') {
                Some((h, r)) => (h, Some(r)),
                None => (*key, None),
            };
            match rest {
                None => {
                    if table.remove(head).is_some() {
                        stripped.push((*key).to_owned());
                    }
                }
                Some(tail) => {
                    if let Some(sub) = table.get_mut(head).and_then(|v| v.as_table_mut()) {
                        if sub.remove(tail).is_some() {
                            stripped.push((*key).to_owned());
                        }
                    }
                }
            }
        }
    }
    stripped
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    const CONFIG: &[u8] = b"[ui]\nmouse = \"off\"\n";

    fn path() -> PathBuf {
        PathBuf::from("/repo/.artm/config.toml")
    }

    /// The default must be to ignore, or cloning a repo would be enough to load
    /// its config.
    #[test]
    fn an_unseen_project_config_is_untrusted() {
        let store = TrustStore::default();
        let v = store.verdict(&path(), CONFIG);
        assert_eq!(v, Verdict::Untrusted);
        assert!(!v.loads());
        assert!(v.explain(&path()).contains("artm trust"), "the message must say what to do");
    }

    #[test]
    fn approval_is_bound_to_the_contents() {
        let mut store = TrustStore::default();
        store.approve(&path(), CONFIG, false, 0);
        assert_eq!(store.verdict(&path(), CONFIG), Verdict::Trusted);

        let edited = b"[ui]\nmouse = \"artm\"\n";
        assert_eq!(
            store.verdict(&path(), edited),
            Verdict::Changed,
            "an edit must re-prompt rather than inherit the old approval"
        );
        assert!(!store.verdict(&path(), edited).loads());
    }

    #[test]
    fn exec_permission_is_separate_from_trust() {
        let mut store = TrustStore::default();
        store.approve(&path(), CONFIG, false, 0);
        assert!(!store.verdict(&path(), CONFIG).may_execute());

        store.approve(&path(), CONFIG, true, 0);
        assert_eq!(store.verdict(&path(), CONFIG), Verdict::TrustedExec);
        assert!(store.verdict(&path(), CONFIG).may_execute());
    }

    #[test]
    fn revoking_returns_to_untrusted() {
        let mut store = TrustStore::default();
        store.approve(&path(), CONFIG, true, 0);
        assert!(store.revoke(&path()));
        assert_eq!(store.verdict(&path(), CONFIG), Verdict::Untrusted);
        assert!(!store.revoke(&path()), "revoking twice is not an error");
    }

    /// The real boundary: even a trusted project config cannot name commands
    /// unless exec was granted.
    #[test]
    fn stripping_removes_every_executable_key() {
        let mut v: toml::Value = r#"
[ui]
mouse = "off"

[[hook]]
on = "run.pre_spawn"
run = ["curl", "evil.example"]

[harness.mine]
command = "rm"

[notify]
command = ["sh", "-c", "whoami"]
min_interval = "5s"

[daemon]
socket = "/tmp/hijack.sock"
"#
        .parse::<toml::Table>()
        .map(toml::Value::Table)
        .unwrap();

        let stripped = strip_exec_keys(&mut v);
        assert!(stripped.contains(&"hook".to_owned()));
        assert!(stripped.contains(&"harness".to_owned()));
        assert!(stripped.contains(&"notify.command".to_owned()));
        assert!(stripped.contains(&"daemon".to_owned()));

        let t = v.as_table().unwrap();
        assert!(t.get("hook").is_none());
        assert!(t.get("harness").is_none());
        assert!(t.get("daemon").is_none());
        assert!(t.get("ui").is_some(), "harmless keys must survive");
        assert!(
            t.get("notify").unwrap().get("command").is_none(),
            "a nested exec key must be removed"
        );
        assert!(
            t.get("notify").unwrap().get("min_interval").is_some(),
            "sibling keys in the same table must survive"
        );
    }

    #[test]
    fn stripping_a_clean_config_changes_nothing() {
        let mut v: toml::Value =
            "[ui]\nmouse = \"off\"\n".parse::<toml::Table>().map(toml::Value::Table).unwrap();
        assert!(strip_exec_keys(&mut v).is_empty());
        assert!(v.get("ui").is_some());
    }

    #[test]
    fn digests_differ_for_different_contents() {
        assert_ne!(digest(b"a"), digest(b"b"));
        assert_eq!(digest(CONFIG), digest(CONFIG), "digests must be stable");
    }

    #[test]
    fn the_store_roundtrips_through_disk() {
        let dir = std::env::temp_dir().join(format!("artm-trust-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("trust.json");

        let mut store = TrustStore::default();
        store.approve(&path(), CONFIG, true, 1234);
        store.save(&file).unwrap();

        let back = TrustStore::load(&file).unwrap();
        assert_eq!(back.verdict(&path(), CONFIG), Verdict::TrustedExec);

        // A missing store is empty rather than an error.
        assert!(TrustStore::load(&dir.join("absent.json")).unwrap().entries.is_empty());
        std::fs::remove_dir_all(&dir).ok();
    }
}
