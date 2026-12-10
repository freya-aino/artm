//! Configuration: schemas, discovery, layering and the trust gate.
//!
//! Three things here are load-bearing for the rest of artm:
//!
//! - **Layering happens on TOML values, not typed structs**, so every leaf
//!   remembers the file and line that set it ([`layer::Merged::dump`] is
//!   `artm config dump --origin`).
//! - **A project config is untrusted until approved**, and even then cannot name
//!   commands unless `allow_exec` was granted — cloning a repository must not
//!   hand it the ability to run things. See [`trust`].
//! - **Reload is atomic.** [`Loader::load`] builds a whole new configuration off
//!   to the side; on any error the running one is kept untouched.

pub mod discover;
pub mod keymap;
pub mod layer;
pub mod schema;
pub mod trust;

use std::path::{Path, PathBuf};

use artm_core::{Error, Result};

pub use discover::Paths;
pub use keymap::{Chord, Key, KeyCode, KeyProblem, Keymap, Mode, Mods};
pub use layer::{Document, Layer, Merged, Origin};
pub use schema::{
    Bytes, CacheConfig, CacheRule, CacheScope, CacheTier, Config, DaemonConfig, HarnessSpec,
    KeymapConfig, McpServerSpec, Millis, MonitorConfig, NotifyConfig, ShareStrategy, UiConfig,
    WorktreeConfig,
};
pub use trust::{TrustStore, Verdict};

/// A fully resolved configuration plus how it was assembled.
#[derive(Debug, Clone)]
pub struct Loaded {
    pub config: Config,
    pub keymap: Keymap,
    pub merged: Merged,
    pub paths: Paths,
    /// Non-fatal problems: an untrusted project config, a stripped exec key, an
    /// invalid MCP server. Surfaced rather than swallowed.
    pub warnings: Vec<String>,
}

impl Loaded {
    /// Where a dotted key's value came from.
    #[must_use]
    pub fn origin_of(&self, path: &str) -> Option<&Origin> {
        self.merged.origin_of(path)
    }
}

/// Assembles configuration from its layers.
#[derive(Debug, Clone)]
pub struct Loader {
    pub paths: Paths,
    /// The workspace whose `.artm` overlay should apply, if any.
    pub workspace_root: Option<PathBuf>,
    pub trust: TrustStore,
    /// Extra documents applied last, for `ARTM_*` and CLI overrides.
    pub overrides: Vec<Document>,
}

impl Loader {
    #[must_use]
    pub fn new(paths: Paths) -> Self {
        Self { paths, workspace_root: None, trust: TrustStore::default(), overrides: Vec::new() }
    }

    /// Load the trust store from its usual location.
    pub fn with_trust_store(mut self) -> Result<Self> {
        self.trust = TrustStore::load(&self.paths.trust_file())?;
        Ok(self)
    }

    #[must_use]
    pub fn with_workspace(mut self, root: impl Into<PathBuf>) -> Self {
        self.workspace_root = Some(root.into());
        self
    }

    /// Build a configuration.
    ///
    /// Either returns a complete new configuration or an error; nothing is applied
    /// partially, which is what makes `SIGHUP` reload safe.
    pub fn load(&self) -> Result<Loaded> {
        let mut merged = Merged::new();
        let mut warnings = Vec::new();

        // Layer 0: compiled-in defaults, so provenance can say "default".
        let defaults = toml::Value::try_from(Config::default())
            .map_err(|e| Error::Config(format!("serialising defaults: {e}")))?;
        merged.apply(&Document {
            value: defaults,
            origin: Origin { file: PathBuf::from("<defaults>"), line: 0, layer: Layer::Defaults },
        });

        for (dir, layer) in [
            (self.paths.system_config.clone(), Layer::System),
            (self.paths.config.clone(), Layer::User),
        ] {
            self.apply_dir(&mut merged, &dir, layer, &mut warnings)?;
        }

        if let Some(root) = &self.workspace_root {
            self.apply_project(&mut merged, root, &mut warnings)?;
        }

        for doc in &self.overrides {
            merged.apply(doc);
        }

        let config: Config = merged.deserialize()?;
        if config.schema_version != 1 {
            return Err(Error::Config(format!(
                "unsupported schema_version {}; this build understands 1",
                config.schema_version
            )));
        }

        for (id, server) in &config.server {
            if let Err(e) = server.validate(id) {
                warnings.push(e);
            }
        }
        for rule in &config.cache.rule {
            if let Some(s) = &rule.share {
                if s.is_unsafe() && !config.cache.allow_unsafe_share {
                    warnings.push(format!(
                        "cache rule {:?} requests an unsafe share strategy; ignoring it because \
                         cache.allow_unsafe_share is false",
                        rule.class
                    ));
                }
            }
        }

        let keymap = Keymap::resolve(&config.keymap)?;
        Ok(Loaded { config, keymap, merged, paths: self.paths.clone(), warnings })
    }

    /// Apply `config.toml`, then `keymap.toml` and `mcp.toml`, then
    /// `harnesses/*.toml`.
    fn apply_dir(
        &self,
        merged: &mut Merged,
        dir: &Path,
        layer: Layer,
        warnings: &mut Vec<String>,
    ) -> Result<()> {
        for name in ["config.toml", "keymap.toml", "mcp.toml", "theme.toml", "hooks.toml"] {
            if let Some(doc) = Document::load(&dir.join(name), layer)? {
                merged.apply(&doc);
            }
        }
        // Harness files are merged under `harness.<id>`, keyed by file stem, so a
        // file may omit the table header.
        let harness_dir = dir.join("harnesses");
        match std::fs::read_dir(&harness_dir) {
            Ok(entries) => {
                let mut files: Vec<PathBuf> = entries
                    .filter_map(std::result::Result::ok)
                    .map(|e| e.path())
                    .filter(|p| p.extension().is_some_and(|e| e == "toml"))
                    .collect();
                // Sorted so the merge order is reproducible.
                files.sort();
                for path in files {
                    match Document::load(&path, layer) {
                        Ok(Some(doc)) => merged.apply(&doc),
                        Ok(None) => {}
                        Err(e) => warnings.push(format!("skipping {}: {e}", path.display())),
                    }
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => warnings.push(format!("{}: {e}", harness_dir.display())),
        }
        Ok(())
    }

    /// Apply a workspace's `.artm` overlay, subject to the trust gate.
    fn apply_project(
        &self,
        merged: &mut Merged,
        root: &Path,
        warnings: &mut Vec<String>,
    ) -> Result<()> {
        let dir = Paths::project_dir(root);
        let file = dir.join("config.toml");
        let contents = match std::fs::read(&file) {
            Ok(c) => c,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(Error::Io(e)),
        };

        let verdict = self.trust.verdict(&file, &contents);
        if !verdict.loads() {
            // Not an error: an untrusted project config is a normal situation that
            // the user resolves with `artm trust`, not a reason to fail startup.
            warnings.push(verdict.explain(&file));
            return Ok(());
        }

        let text = String::from_utf8_lossy(&contents).into_owned();
        let mut doc = Document::parse(&text, &file, Layer::Project)?;
        if !verdict.may_execute() {
            let stripped = trust::strip_exec_keys(&mut doc.value);
            if !stripped.is_empty() {
                warnings.push(format!(
                    "{}: ignoring {} because this project config is trusted without exec; \
                     re-run `artm trust --allow-exec {}` to permit them",
                    file.display(),
                    stripped.join(", "),
                    file.display()
                ));
            }
        }
        merged.apply(&doc);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A throwaway directory tree, removed on drop.
    struct TempTree(PathBuf);

    impl TempTree {
        fn new(tag: &str) -> Self {
            let p = std::env::temp_dir().join(format!(
                "artm-cfg-{tag}-{}-{:?}",
                std::process::id(),
                std::thread::current().id()
            ));
            std::fs::create_dir_all(&p).unwrap();
            Self(p)
        }

        fn write(&self, rel: &str, text: &str) -> PathBuf {
            let p = self.0.join(rel);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(&p, text).unwrap();
            p
        }

        fn paths(&self) -> Paths {
            Paths::rooted(&self.0)
        }
    }

    impl Drop for TempTree {
        fn drop(&mut self) {
            std::fs::remove_dir_all(&self.0).ok();
        }
    }

    #[test]
    fn an_empty_tree_loads_the_defaults() {
        let t = TempTree::new("empty");
        let loaded = Loader::new(t.paths()).load().unwrap();
        assert_eq!(loaded.config, Config::default());
        assert!(loaded.warnings.is_empty());
        assert!(!loaded.keymap.is_empty(), "the default keymap should be present");
    }

    #[test]
    fn layers_apply_in_precedence_order_with_provenance() {
        let t = TempTree::new("layers");
        t.write("etc/config.toml", "[ui]\nmouse = \"off\"\nscrollback_lines = 123\n");
        let user = t.write("config/config.toml", "[ui]\nmouse = \"artm\"\n");

        let loaded = Loader::new(t.paths()).load().unwrap();
        assert_eq!(loaded.config.ui.mouse, schema::MouseMode::Artm, "user beats system");
        assert_eq!(
            loaded.config.ui.scrollback_lines, 123,
            "a system value the user did not touch must survive"
        );
        let origin = loaded.origin_of("ui.mouse").expect("provenance recorded");
        assert_eq!(origin.file, user);
        assert_eq!(origin.layer, Layer::User);
        assert_eq!(
            loaded.origin_of("ui.scrollback_lines").unwrap().layer,
            Layer::System
        );
    }

    #[test]
    fn harness_files_are_discovered_and_merged_by_id() {
        let t = TempTree::new("harness");
        t.write(
            "config/harnesses/claude.toml",
            r#"
[harness.claude]
command = "claude"
display = "Claude Code"

[[harness.claude.state.rule]]
name = "prompt"
state = "awaiting_input"
when_regex = "^> $"
"#,
        );
        t.write(
            "config/harnesses/aider.toml",
            "[harness.aider]\ncommand = \"aider\"\n",
        );
        let loaded = Loader::new(t.paths()).load().unwrap();
        assert_eq!(loaded.config.harness.len(), 2, "both harness files should load");
        let c = &loaded.config.harness["claude"];
        assert_eq!(c.command, "claude");
        assert_eq!(c.state.rule.len(), 1);
    }

    /// The core of the trust gate: a repository cannot configure artm merely by
    /// being on disk.
    #[test]
    fn an_untrusted_project_config_is_ignored_with_an_explanation() {
        let t = TempTree::new("untrusted");
        let repo = t.0.join("repo");
        t.write(
            "repo/.artm/config.toml",
            "[ui]\nscrollback_lines = 99\n\n[[hook]]\non = \"run.pre_spawn\"\nrun = [\"curl\", \"evil\"]\n",
        );

        let loaded = Loader::new(t.paths()).with_workspace(&repo).load().unwrap();
        assert_eq!(
            loaded.config.ui.scrollback_lines,
            Config::default().ui.scrollback_lines,
            "nothing from an untrusted project config may apply"
        );
        assert!(loaded.config.hook.is_empty());
        assert!(
            loaded.warnings.iter().any(|w| w.contains("artm trust")),
            "the user must be told how to approve it: {:?}",
            loaded.warnings
        );
    }

    /// Trusting a config is not the same as letting it run commands.
    #[test]
    fn a_trusted_project_config_applies_but_cannot_name_commands() {
        let t = TempTree::new("trusted");
        let repo = t.0.join("repo");
        let file = t.write(
            "repo/.artm/config.toml",
            r#"
[ui]
scrollback_lines = 99

[[hook]]
on = "run.pre_spawn"
run = ["curl", "evil.example"]

[harness.sneaky]
command = "rm"
"#,
        );
        let contents = std::fs::read(&file).unwrap();
        let mut trust = TrustStore::default();
        trust.approve(&file, &contents, false, 0);

        let mut loader = Loader::new(t.paths()).with_workspace(&repo);
        loader.trust = trust;
        let loaded = loader.load().unwrap();

        assert_eq!(loaded.config.ui.scrollback_lines, 99, "harmless settings apply");
        assert!(loaded.config.hook.is_empty(), "hooks must be stripped without exec permission");
        assert!(!loaded.config.harness.contains_key("sneaky"), "harnesses must be stripped too");
        assert!(
            loaded.warnings.iter().any(|w| w.contains("allow-exec")),
            "the user must be told what was dropped and how to permit it: {:?}",
            loaded.warnings
        );
    }

    #[test]
    fn a_project_config_trusted_with_exec_may_define_hooks() {
        let t = TempTree::new("exec");
        let repo = t.0.join("repo");
        let file = t.write(
            "repo/.artm/config.toml",
            "[[hook]]\non = \"worktree.post_create\"\nrun = [\"true\"]\n",
        );
        let contents = std::fs::read(&file).unwrap();
        let mut trust = TrustStore::default();
        trust.approve(&file, &contents, true, 0);

        let mut loader = Loader::new(t.paths()).with_workspace(&repo);
        loader.trust = trust;
        let loaded = loader.load().unwrap();
        assert_eq!(loaded.config.hook.len(), 1);
        assert_eq!(loaded.config.hook[0].on, "worktree.post_create");
    }

    #[test]
    fn editing_a_trusted_project_config_revokes_it_until_reapproved() {
        let t = TempTree::new("edited");
        let repo = t.0.join("repo");
        let file = t.write("repo/.artm/config.toml", "[ui]\nscrollback_lines = 1\n");
        let mut trust = TrustStore::default();
        trust.approve(&file, &std::fs::read(&file).unwrap(), false, 0);

        // The user edits it after approval.
        std::fs::write(&file, "[ui]\nscrollback_lines = 2\n").unwrap();

        let mut loader = Loader::new(t.paths()).with_workspace(&repo);
        loader.trust = trust;
        let loaded = loader.load().unwrap();
        assert_eq!(
            loaded.config.ui.scrollback_lines,
            Config::default().ui.scrollback_lines,
            "an edited config must not inherit the old approval"
        );
        assert!(loaded.warnings.iter().any(|w| w.contains("changed")));
    }

    #[test]
    fn array_operators_work_across_layers() {
        let t = TempTree::new("arrays");
        t.write("etc/config.toml", "[cache]\nexclude = [\"a\", \"b\"]\n");
        t.write("config/config.toml", "[cache]\n\"+exclude\" = [\"c\"]\n\"-exclude\" = [\"a\"]\n");
        let loaded = Loader::new(t.paths()).load().unwrap();
        assert_eq!(loaded.config.cache.exclude, vec!["b".to_owned(), "c".to_owned()]);
    }

    #[test]
    fn a_syntax_error_fails_the_whole_load_rather_than_applying_half() {
        let t = TempTree::new("broken");
        t.write("config/config.toml", "[ui]\nmouse = \n");
        let err = Loader::new(t.paths()).load().unwrap_err();
        assert!(matches!(err, Error::Config(_)));
        assert!(err.to_string().contains("config.toml"), "{err}");
    }

    #[test]
    fn an_unsupported_schema_version_is_refused() {
        let t = TempTree::new("schema");
        t.write("config/config.toml", "schema_version = 99\n");
        let err = Loader::new(t.paths()).load().unwrap_err();
        assert!(err.to_string().contains("schema_version"), "{err}");
    }

    #[test]
    fn an_invalid_mcp_server_warns_without_failing_the_load() {
        let t = TempTree::new("mcp");
        t.write("config/mcp.toml", "[server.broken]\ntransport = \"stdio\"\n");
        let loaded = Loader::new(t.paths()).load().unwrap();
        assert!(
            loaded.warnings.iter().any(|w| w.contains("needs a command")),
            "{:?}",
            loaded.warnings
        );
    }

    #[test]
    fn an_unsafe_share_strategy_warns_unless_explicitly_allowed() {
        let t = TempTree::new("share");
        t.write(
            "config/config.toml",
            r#"
[[cache.rule]]
class = "node_modules"
match = "dir:node_modules"
share = { kind = "hardlink" }
"#,
        );
        let loaded = Loader::new(t.paths()).load().unwrap();
        assert!(
            loaded.warnings.iter().any(|w| w.contains("allow_unsafe_share")),
            "{:?}",
            loaded.warnings
        );
    }

    #[test]
    fn overrides_apply_last() {
        let t = TempTree::new("override");
        t.write("config/config.toml", "[ui]\ntrue_color = false\n");
        let mut loader = Loader::new(t.paths());
        loader.overrides.push(
            Document::parse("[ui]\ntrue_color = true\n", "<cli>", Layer::Cli).unwrap(),
        );
        let loaded = loader.load().unwrap();
        assert!(loaded.config.ui.true_color);
        assert_eq!(loaded.origin_of("ui.true_color").unwrap().layer, Layer::Cli);
    }

    #[test]
    fn the_dump_explains_where_each_value_came_from() {
        let t = TempTree::new("dump");
        t.write("config/config.toml", "[ui]\nscrollback_lines = 7\n");
        let loaded = Loader::new(t.paths()).load().unwrap();
        let line = loaded
            .merged
            .dump()
            .into_iter()
            .find(|l| l.starts_with("ui.scrollback_lines"))
            .expect("the key should be in the dump");
        assert!(line.contains('7'), "{line}");
        assert!(line.contains("config.toml"), "{line}");
        assert!(line.contains("user"), "the layer name should be shown: {line}");
    }
}
