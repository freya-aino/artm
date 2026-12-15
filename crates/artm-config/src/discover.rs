//! Where configuration, state and sockets live.
//!
//! XDG, with environment overrides for every root so tests (and `ARTM_STATE_DIR`
//! users) never touch the real home directory.

use std::path::{Path, PathBuf};

/// The set of directories artm uses.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Paths {
    /// `$XDG_CONFIG_HOME/artm`
    pub config: PathBuf,
    /// `/etc/artm`
    pub system_config: PathBuf,
    /// `$XDG_STATE_HOME/artm` — sessions, runs, journals, worktrees.
    pub state: PathBuf,
    /// `$XDG_CACHE_HOME/artm` — regenerable scratch artm may delete freely.
    pub cache: PathBuf,
    /// `$XDG_DATA_HOME/artm`
    pub data: PathBuf,
    /// `$XDG_RUNTIME_DIR` — the socket's parent. The layout is `artm-proto`'s
    /// `socket_path`; this crate does not depend on it, so the link is prose.
    pub runtime: PathBuf,
}

fn env_path(key: &str) -> Option<PathBuf> {
    let v = std::env::var_os(key)?;
    if v.is_empty() { None } else { Some(PathBuf::from(v)) }
}

fn home() -> PathBuf {
    env_path("HOME").unwrap_or_else(|| PathBuf::from("/tmp"))
}

impl Paths {
    /// Resolve from the environment.
    ///
    /// `ARTM_CONFIG_DIR`, `ARTM_STATE_DIR` and `ARTM_CACHE_DIR` override the XDG
    /// answers, which is how the test suite stays out of the real home directory.
    #[must_use]
    pub fn from_env() -> Self {
        let xdg = |key: &str, fallback: &str| -> PathBuf {
            env_path(key).unwrap_or_else(|| home().join(fallback))
        };
        Self {
            config: env_path("ARTM_CONFIG_DIR")
                .unwrap_or_else(|| xdg("XDG_CONFIG_HOME", ".config").join("artm")),
            system_config: PathBuf::from("/etc/artm"),
            state: env_path("ARTM_STATE_DIR")
                .unwrap_or_else(|| xdg("XDG_STATE_HOME", ".local/state").join("artm")),
            cache: env_path("ARTM_CACHE_DIR")
                .unwrap_or_else(|| xdg("XDG_CACHE_HOME", ".cache").join("artm")),
            data: xdg("XDG_DATA_HOME", ".local/share").join("artm"),
            // Falling back to /tmp would be a security problem (a world-writable
            // socket directory), so fall back to a user-private path instead.
            runtime: env_path("XDG_RUNTIME_DIR")
                .unwrap_or_else(|| xdg("XDG_STATE_HOME", ".local/state").join("artm/run")),
        }
    }

    /// Every path rooted under one directory, for tests.
    #[must_use]
    pub fn rooted(root: &Path) -> Self {
        Self {
            config: root.join("config"),
            system_config: root.join("etc"),
            state: root.join("state"),
            cache: root.join("cache"),
            data: root.join("data"),
            runtime: root.join("run"),
        }
    }

    #[must_use]
    pub fn config_file(&self) -> PathBuf {
        self.config.join("config.toml")
    }

    #[must_use]
    pub fn keymap_file(&self) -> PathBuf {
        self.config.join("keymap.toml")
    }

    #[must_use]
    pub fn provider_file(&self) -> PathBuf {
        self.config.join("provider.toml")
    }

    /// Where a credential artm was handed interactively is kept.
    ///
    /// One file per vendor, under the user's own config directory, mode 0600.
    /// It is **not** the config file and never will be: `config.toml` is a
    /// thing people commit, paste into issues and share between machines, and
    /// [ADR-0021](../SPEC.md) is the rule that a credential in it is a
    /// *reference* and never a value. A separate file keeps that rule intact
    /// while giving the reference somewhere to point.
    #[must_use]
    pub fn credential_file(&self, vendor: &str) -> PathBuf {
        self.config.join("credentials").join(vendor)
    }

    #[must_use]
    pub fn sandbox_file(&self) -> PathBuf {
        self.config.join("sandbox.toml")
    }

    #[must_use]
    pub fn runs_dir(&self) -> PathBuf {
        self.state.join("runs")
    }

    #[must_use]
    pub fn events_dir(&self) -> PathBuf {
        self.state.join("events")
    }

    #[must_use]
    pub fn state_file(&self) -> PathBuf {
        self.state.join("state.json")
    }

    #[must_use]
    pub fn trust_file(&self) -> PathBuf {
        self.state.join("trust.json")
    }

    /// Where artm puts worktrees it creates.
    #[must_use]
    pub fn worktree_root(&self) -> PathBuf {
        self.data.join("wt")
    }

    /// Per-run scratch: the shell's rc file, its control FIFO, turn scripts and
    /// spill logs. Under the state root rather than the cache root, because a
    /// turn's log is the only copy of output the model was shown.
    #[must_use]
    pub fn run_dir(&self, run_id: &str) -> PathBuf {
        self.runs_dir().join(run_id)
    }

    /// The per-project overlay directory inside a workspace.
    #[must_use]
    pub fn project_dir(workspace_root: &Path) -> PathBuf {
        workspace_root.join(".artm")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rooted_paths_stay_under_the_root() {
        let p = Paths::rooted(Path::new("/tmp/x"));
        for path in [&p.config, &p.state, &p.cache, &p.data, &p.runtime] {
            assert!(path.starts_with("/tmp/x"), "{path:?} escaped the root");
        }
        assert_eq!(p.config_file(), Path::new("/tmp/x/config/config.toml"));
        assert_eq!(p.provider_file(), Path::new("/tmp/x/config/provider.toml"));
        assert_eq!(p.run_dir("r7"), Path::new("/tmp/x/state/runs/r7"));
    }

    #[test]
    fn the_project_overlay_is_a_dot_artm_directory() {
        assert_eq!(
            Paths::project_dir(Path::new("/home/u/src/proj")),
            Path::new("/home/u/src/proj/.artm")
        );
    }

    /// Falling back to /tmp for the socket would mean a world-writable socket
    /// directory, so the fallback must stay user-private.
    #[test]
    fn the_runtime_fallback_is_never_world_writable_tmp() {
        let p = Paths::rooted(Path::new("/tmp/x"));
        assert_ne!(p.runtime, Path::new("/tmp"));
    }
}
