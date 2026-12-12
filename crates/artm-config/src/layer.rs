//! Layering with provenance.
//!
//! Merging happens at the TOML value level rather than on typed structs, for two
//! reasons: it lets every leaf remember which file and line it came from (so
//! `artm config dump --origin` can explain any value), and it lets a lower layer
//! be *partial* without every field needing an `Option`.
//!
//! Merge rules, which this crate's `SPEC.md` states normatively:
//! - tables merge deep
//! - scalars override
//! - arrays replace, with `+key` appending and `-key` removing
//! - arrays of tables merge by an identifying key (`id`, `name`, `class`, `keys`)
//! - **a tagged table whose tag changes is replaced, not merged** — see
//!   [`TAGGED_TABLES`]

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use artm_core::{Error, Result};

/// Where a value came from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Origin {
    pub file: PathBuf,
    /// 1-based, or 0 when the source is not a file (a default or an env var).
    pub line: u32,
    pub layer: Layer,
}

impl std::fmt::Display for Origin {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.line > 0 {
            write!(f, "{}:{}", self.file.display(), self.line)
        } else {
            write!(f, "{}", self.file.display())
        }
    }
}

/// Precedence, lowest to highest.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Layer {
    Defaults,
    System,
    User,
    /// A `<workspace>/.artm` overlay. Trust-gated; see [`crate::trust`].
    Project,
    Env,
    Cli,
    /// A runtime `:set`, never written back to disk.
    Runtime,
}

impl Layer {
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Defaults => "defaults",
            Self::System => "system",
            Self::User => "user",
            Self::Project => "project",
            Self::Env => "env",
            Self::Cli => "cli",
            Self::Runtime => "runtime",
        }
    }

    /// Whether a layer may specify things that cause command execution.
    ///
    /// A repository must not be able to make artm run arbitrary commands merely by
    /// being cloned, so the project layer is excluded until explicitly trusted.
    #[must_use]
    pub const fn may_execute(self) -> bool {
        !matches!(self, Self::Project)
    }
}

/// Keys that, in an array of tables, identify an entry for merging.
///
/// This is what lets a user file redefine one entry of an identified array by
/// name without restating the whole list.
const IDENTITY_KEYS: &[&str] = &["id", "name", "class", "keys", "server"];

/// Tables that are an internally tagged enum, by dotted path.
///
/// These are the schema's `#[serde(tag = "kind")]` enums, and deep merge is
/// *wrong* for them. A tagged table's other keys belong to the variant its tag
/// names, so merging a new variant's keys onto an old variant's leaves the
/// union of two variants' fields — and every one of these enums also carries
/// `deny_unknown_fields`, so the result does not merely look odd, it fails to
/// load.
///
/// The bug this fixes was reachable from the project's own documentation.
/// `[provider.credential]` defaults to `{ kind = "env", var = "..." }`, so a
/// user file saying
///
/// ```toml
/// [provider.credential]
/// kind = "file"
/// path = "/home/you/.secrets/anthropic"
/// ```
///
/// — which `docs/examples/provider.toml` suggests in so many words — merged to
/// `{ kind = "file", var = "...", path = "..." }` and the daemon refused to
/// start with `unknown field 'var', expected 'path'`. Switching a credential
/// from an environment variable to a file or a password manager was therefore
/// impossible, and the error named the key the user had not written.
///
/// **Paths rather than a bare `kind` test**, deliberately: `[provider]` has an
/// ordinary field *called* `kind`, and a rule keyed on the name alone would
/// replace the whole `[provider]` table when a layer set it — silently
/// resetting the model and the effort a lower layer had chosen. The tag of a
/// union and a field that happens to share its name are different things, and
/// only the schema knows which is which.
///
/// `every_tagged_table_in_the_schema_is_listed_here` fails the day a third one
/// is added, which is the only thing that keeps this list honest.
pub const TAGGED_TABLES: &[&str] = &["provider.credential", "provider.system_prompt"];

/// The key that carries the variant, for every enum in [`TAGGED_TABLES`].
const TAG_KEY: &str = "kind";

/// Whether these two tables are the same tagged table naming different
/// variants.
///
/// Both halves matter. A base with no tag is a partial table from a layer that
/// said nothing about the variant, and merging is right there; two tables
/// naming the *same* variant are two partial descriptions of one thing, and
/// merging is right there too — which is what lets a user file change only the
/// `var` of an env credential.
fn tag_changed(base: &toml::Table, over: &toml::Table) -> bool {
    match (base.get(TAG_KEY), over.get(TAG_KEY)) {
        (Some(b), Some(o)) => b != o,
        _ => false,
    }
}

/// Drop the provenance of everything under a path that is being replaced.
///
/// Without this, `artm config dump --origin` would keep attributing the
/// replaced variant's keys to the file that set them, for keys that are no
/// longer in the configuration at all.
fn forget_origins(path: &str, origins: &mut BTreeMap<String, Origin>) {
    let prefix = format!("{path}.");
    origins.retain(|key, _| key != path && !key.starts_with(&prefix));
}

/// A parsed configuration layer.
#[derive(Debug, Clone)]
pub struct Document {
    pub value: toml::Value,
    pub origin: Origin,
}

impl Document {
    /// Parse `text` as one layer.
    pub fn parse(text: &str, file: impl Into<PathBuf>, layer: Layer) -> Result<Self> {
        let file = file.into();
        let value: toml::Value =
            text.parse::<toml::Table>().map(toml::Value::Table).map_err(|e| {
                // TOML errors carry a span; turn it into a line number so the message
                // points at the place a human has to edit.
                let line =
                    e.span().map(|s| text[..s.start.min(text.len())].lines().count()).unwrap_or(0);
                Error::Config(format!("{}:{}: {}", file.display(), line.max(1), e.message()))
            })?;
        Ok(Self { value, origin: Origin { file, line: 0, layer } })
    }

    /// Read a file as one layer. A missing file is not an error: layers are
    /// optional by design.
    pub fn load(path: &Path, layer: Layer) -> Result<Option<Self>> {
        match std::fs::read_to_string(path) {
            Ok(text) => Ok(Some(Self::parse(&text, path, layer)?)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(Error::Io(e)),
        }
    }
}

/// The merged result, with per-leaf provenance.
#[derive(Debug, Clone)]
pub struct Merged {
    pub value: toml::Value,
    /// Dotted path to the origin that last set it.
    pub origins: BTreeMap<String, Origin>,
}

impl Default for Merged {
    fn default() -> Self {
        Self::new()
    }
}

impl Merged {
    #[must_use]
    pub fn new() -> Self {
        Self { value: toml::Value::Table(toml::Table::new()), origins: BTreeMap::new() }
    }

    /// Merge `doc` on top.
    pub fn apply(&mut self, doc: &Document) {
        let mut origins = std::mem::take(&mut self.origins);
        merge_value(&mut self.value, &doc.value, "", &doc.origin, &mut origins);
        self.origins = origins;
    }

    /// Deserialize into a typed configuration.
    pub fn deserialize<T: serde::de::DeserializeOwned>(&self) -> Result<T> {
        self.value.clone().try_into().map_err(|e| Error::Config(e.to_string()))
    }

    /// Where a dotted path's value came from.
    #[must_use]
    pub fn origin_of(&self, path: &str) -> Option<&Origin> {
        self.origins.get(path)
    }

    /// Look up a dotted path.
    #[must_use]
    pub fn get(&self, path: &str) -> Option<&toml::Value> {
        let mut cur = &self.value;
        for part in path.split('.') {
            cur = cur.get(part)?;
        }
        Some(cur)
    }

    /// Every leaf as `path = value  # origin`, sorted — the body of
    /// `artm config dump --origin`.
    #[must_use]
    pub fn dump(&self) -> Vec<String> {
        let mut leaves = Vec::new();
        collect_leaves(&self.value, "", &mut leaves);
        leaves.sort();
        leaves
            .into_iter()
            .map(|(path, rendered)| match self.origins.get(&path) {
                Some(o) => format!("{path} = {rendered}  # from {o} ({})", o.layer.name()),
                None => format!("{path} = {rendered}"),
            })
            .collect()
    }
}

fn collect_leaves(v: &toml::Value, prefix: &str, out: &mut Vec<(String, String)>) {
    match v {
        toml::Value::Table(t) => {
            for (k, val) in t {
                let path = if prefix.is_empty() { k.clone() } else { format!("{prefix}.{k}") };
                collect_leaves(val, &path, out);
            }
        }
        other => out.push((prefix.to_owned(), other.to_string())),
    }
}

/// The identifying value of a table in an array of tables, if it has one.
fn identity(v: &toml::Value) -> Option<(&'static str, String)> {
    let t = v.as_table()?;
    IDENTITY_KEYS.iter().find_map(|k| {
        let found = t.get(*k)?;
        Some((*k, found.as_str().map(ToOwned::to_owned).unwrap_or_else(|| found.to_string())))
    })
}

fn merge_value(
    base: &mut toml::Value,
    over: &toml::Value,
    path: &str,
    origin: &Origin,
    origins: &mut BTreeMap<String, Origin>,
) {
    match (base, over) {
        (toml::Value::Table(b), toml::Value::Table(o)) => {
            // A tagged table whose tag changed is a different variant, not an
            // extension of the one below it. See `TAGGED_TABLES`.
            if TAGGED_TABLES.contains(&path) && tag_changed(b, o) {
                forget_origins(path, origins);
                *b = o.clone();
                record_origins(over, path, origin, origins);
                return;
            }
            for (key, oval) in o {
                // `+key` appends to an array, `-key` removes from it.
                if let Some(bare) = key.strip_prefix('+') {
                    append_array(b, bare, oval, path, origin, origins);
                    continue;
                }
                if let Some(bare) = key.strip_prefix('-') {
                    remove_from_array(b, bare, oval);
                    continue;
                }
                let child_path =
                    if path.is_empty() { key.clone() } else { format!("{path}.{key}") };
                match b.get_mut(key) {
                    Some(bval) => merge_value(bval, oval, &child_path, origin, origins),
                    None => {
                        b.insert(key.clone(), oval.clone());
                        record_origins(oval, &child_path, origin, origins);
                    }
                }
            }
        }
        (toml::Value::Array(b), toml::Value::Array(o)) => {
            // An array of tables with identities merges by identity, so a user
            // file can redefine one entry. Anything else replaces wholesale.
            if o.iter().all(|v| identity(v).is_some()) && b.iter().all(|v| identity(v).is_some()) {
                for oval in o {
                    let oid = identity(oval);
                    match b.iter_mut().find(|bval| identity(bval) == oid) {
                        Some(bval) => {
                            let id = oid.map(|(_, v)| v).unwrap_or_default();
                            merge_value(bval, oval, &format!("{path}[{id}]"), origin, origins);
                        }
                        None => b.push(oval.clone()),
                    }
                }
            } else {
                *b = o.clone();
                record_origins(over, path, origin, origins);
            }
        }
        (b, o) => {
            *b = o.clone();
            record_origins(o, path, origin, origins);
        }
    }
}

fn append_array(
    base: &mut toml::Table,
    key: &str,
    value: &toml::Value,
    path: &str,
    origin: &Origin,
    origins: &mut BTreeMap<String, Origin>,
) {
    let Some(items) = value.as_array() else { return };
    let entry = base.entry(key.to_owned()).or_insert_with(|| toml::Value::Array(Vec::new()));
    if let Some(arr) = entry.as_array_mut() {
        for item in items {
            if !arr.contains(item) {
                arr.push(item.clone());
            }
        }
        let child = if path.is_empty() { key.to_owned() } else { format!("{path}.{key}") };
        origins.insert(child, origin.clone());
    }
}

fn remove_from_array(base: &mut toml::Table, key: &str, value: &toml::Value) {
    let Some(items) = value.as_array() else { return };
    if let Some(arr) = base.get_mut(key).and_then(|v| v.as_array_mut()) {
        arr.retain(|existing| !items.contains(existing));
    }
}

fn record_origins(
    v: &toml::Value,
    path: &str,
    origin: &Origin,
    origins: &mut BTreeMap<String, Origin>,
) {
    match v {
        toml::Value::Table(t) => {
            for (k, val) in t {
                let child = if path.is_empty() { k.clone() } else { format!("{path}.{k}") };
                record_origins(val, &child, origin, origins);
            }
        }
        _ => {
            origins.insert(path.to_owned(), origin.clone());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn doc(text: &str, name: &str, layer: Layer) -> Document {
        Document::parse(text, name, layer).expect("parse")
    }

    #[test]
    fn tables_merge_deep_and_scalars_override() {
        let mut m = Merged::new();
        m.apply(&doc("[ui]\nmouse = \"off\"\nscrollback_lines = 100\n", "a.toml", Layer::System));
        m.apply(&doc("[ui]\nmouse = \"passthrough\"\n", "b.toml", Layer::User));
        assert_eq!(m.get("ui.mouse").unwrap().as_str(), Some("passthrough"));
        assert_eq!(
            m.get("ui.scrollback_lines").unwrap().as_integer(),
            Some(100),
            "an untouched key from a lower layer must survive"
        );
    }

    /// The bug: a credential could not be switched from an environment
    /// variable to a file, because the default's `var` survived the merge and
    /// `deny_unknown_fields` then refused the result.
    #[test]
    fn a_tagged_table_whose_kind_changes_replaces_the_variant_below_it() {
        let mut m = Merged::new();
        m.apply(&doc(
            "[provider.credential]\nkind = \"env\"\nvar = \"ANTHROPIC_API_KEY\"\n",
            "defaults",
            Layer::Defaults,
        ));
        m.apply(&doc(
            "[provider.credential]\nkind = \"file\"\npath = \"/home/u/.secrets/key\"\n",
            "/home/u/provider.toml",
            Layer::User,
        ));
        let t = m.get("provider.credential").expect("the table survives").clone();
        let t = t.as_table().expect("a table").clone();
        assert_eq!(t.get("kind").and_then(|v| v.as_str()), Some("file"));
        assert_eq!(t.get("path").and_then(|v| v.as_str()), Some("/home/u/.secrets/key"));
        assert!(
            !t.contains_key("var"),
            "the old variant's keys must not survive, or deny_unknown_fields refuses the \
             load with the name of a key the user never wrote: {t:?}"
        );
        assert!(
            m.origin_of("provider.credential.var").is_none(),
            "and the provenance of a key that is gone must go with it"
        );
        assert_eq!(m.origin_of("provider.credential.path").map(|o| o.layer), Some(Layer::User));
    }

    /// The other half: two layers describing the *same* variant still merge, so
    /// a user file can change one field of a credential without restating it.
    #[test]
    fn a_tagged_table_whose_kind_is_unchanged_still_merges_field_by_field() {
        let mut m = Merged::new();
        m.apply(&doc(
            "[provider.credential]\nkind = \"env\"\nvar = \"ANTHROPIC_API_KEY\"\n",
            "defaults",
            Layer::Defaults,
        ));
        m.apply(&doc("[provider.credential]\nvar = \"WORK_KEY\"\n", "u.toml", Layer::User));
        assert_eq!(
            m.get("provider.credential.kind").and_then(|v| v.as_str()),
            Some("env"),
            "a layer that said nothing about the variant must not lose it"
        );
        assert_eq!(m.get("provider.credential.var").and_then(|v| v.as_str()), Some("WORK_KEY"));
    }

    /// A field that merely shares the tag's name is not a tag.
    ///
    /// `[provider]` has an ordinary `kind`, and a rule keyed on the name alone
    /// would replace the whole table when a layer set it — resetting the model
    /// and the effort a lower layer had chosen, silently.
    #[test]
    fn a_table_with_an_ordinary_field_called_kind_still_merges() {
        let mut m = Merged::new();
        m.apply(&doc(
            "[provider]\nkind = \"anthropic\"\nmodel = \"claude-opus-5-5\"\neffort = \"high\"\n",
            "defaults",
            Layer::Defaults,
        ));
        m.apply(&doc("[provider]\nkind = \"mock\"\n", "u.toml", Layer::User));
        assert_eq!(m.get("provider.kind").and_then(|v| v.as_str()), Some("mock"));
        assert_eq!(
            m.get("provider.model").and_then(|v| v.as_str()),
            Some("claude-opus-5-5"),
            "the rest of the table is not the tag's to discard"
        );
        assert_eq!(m.get("provider.effort").and_then(|v| v.as_str()), Some("high"));
    }

    /// The list of tagged tables is maintained by hand, so this is what keeps
    /// it from falling behind the schema.
    ///
    /// It counts `#[serde(tag = ...)]` in the schema rather than naming the
    /// paths, because the thing that must not happen is a *third* tagged enum
    /// arriving with nobody noticing: its first user would hit the same
    /// `unknown field` refusal, from the same cause, with the same
    /// non-obvious message.
    #[test]
    fn every_tagged_table_in_the_schema_is_listed_here() {
        let schema = include_str!("schema.rs");
        let tagged = schema.matches("serde(tag = ").count();
        assert_eq!(
            tagged,
            TAGGED_TABLES.len(),
            "the schema has {tagged} internally tagged enums and TAGGED_TABLES lists {}. \
             Add the new one's dotted path, or its first user will be told that a key \
             they never wrote is unknown.",
            TAGGED_TABLES.len()
        );
        // And every listed path really is a table with a tag in it, as the
        // defaults serialize.
        let value = toml::Value::try_from(crate::schema::Config::default()).expect("serialize");
        for path in TAGGED_TABLES {
            let mut cur = &value;
            for part in path.split('.') {
                cur = cur.get(part).unwrap_or_else(|| panic!("{path} is not in the schema"));
            }
            assert!(
                cur.as_table().is_some_and(|t| t.contains_key(TAG_KEY)),
                "{path} is listed as a tagged table but has no {TAG_KEY:?} key: {cur:?}"
            );
        }
    }

    #[test]
    fn provenance_points_at_the_winning_file() {
        let mut m = Merged::new();
        m.apply(&doc("[ui]\nmouse = \"off\"\n", "/etc/artm/config.toml", Layer::System));
        m.apply(&doc("[ui]\nmouse = \"artm\"\n", "/home/u/config.toml", Layer::User));
        let o = m.origin_of("ui.mouse").expect("origin recorded");
        assert_eq!(o.file, Path::new("/home/u/config.toml"));
        assert_eq!(o.layer, Layer::User);
        let dump = m.dump();
        assert!(dump.iter().any(|l| l.contains("ui.mouse") && l.contains("/home/u/config.toml")));
    }

    #[test]
    fn plain_arrays_replace_wholesale() {
        let mut m = Merged::new();
        m.apply(&doc("[sandbox]\nenv_allow = [\"a\", \"b\"]\n", "a", Layer::System));
        m.apply(&doc("[sandbox]\nenv_allow = [\"c\"]\n", "b", Layer::User));
        let arr = m.get("sandbox.env_allow").unwrap().as_array().unwrap();
        assert_eq!(arr.len(), 1, "arrays replace rather than merging");
    }

    #[test]
    fn plus_appends_and_minus_removes() {
        let mut m = Merged::new();
        m.apply(&doc("[sandbox]\nenv_allow = [\"a\", \"b\"]\n", "a", Layer::System));
        m.apply(&doc("[sandbox]\n\"+env_allow\" = [\"c\", \"a\"]\n", "b", Layer::User));
        let arr: Vec<&str> = m
            .get("sandbox.env_allow")
            .unwrap()
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|v| v.as_str())
            .collect();
        assert_eq!(arr, vec!["a", "b", "c"], "append must not duplicate an existing entry");

        m.apply(&doc("[sandbox]\n\"-env_allow\" = [\"b\"]\n", "c", Layer::Project));
        let arr: Vec<&str> = m
            .get("sandbox.env_allow")
            .unwrap()
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|v| v.as_str())
            .collect();
        assert_eq!(arr, vec!["a", "c"]);
    }

    /// The property that lets a user override one entry of an identified array
    /// without restating the whole set.
    #[test]
    fn arrays_of_tables_merge_by_identity() {
        let mut m = Merged::new();
        m.apply(&doc(
            r#"
[[rule]]
name = "prompt"
state = "awaiting_input"
regex = "^> $"

[[rule]]
name = "busy"
state = "working"
regex = "thinking"
"#,
            "base",
            Layer::System,
        ));
        m.apply(&doc(
            r#"
[[rule]]
name = "busy"
regex = "esc to interrupt"
"#,
            "user",
            Layer::User,
        ));
        let rules = m.get("rule").unwrap().as_array().unwrap();
        assert_eq!(rules.len(), 2, "redefining by name must not append a duplicate");
        let busy = rules.iter().find(|r| r.get("name").unwrap().as_str() == Some("busy")).unwrap();
        assert_eq!(busy.get("regex").unwrap().as_str(), Some("esc to interrupt"));
        assert_eq!(
            busy.get("state").unwrap().as_str(),
            Some("working"),
            "fields the user did not mention must be preserved"
        );
    }

    #[test]
    fn a_new_identified_entry_is_appended() {
        let mut m = Merged::new();
        m.apply(&doc("[[rule]]\nname = \"a\"\n", "base", Layer::System));
        m.apply(&doc("[[rule]]\nname = \"b\"\n", "user", Layer::User));
        assert_eq!(m.get("rule").unwrap().as_array().unwrap().len(), 2);
    }

    #[test]
    fn a_syntax_error_names_the_file_and_line() {
        let err = Document::parse("[ui]\nmouse = \n", "/x/config.toml", Layer::User).unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("/x/config.toml"), "{msg}");
        assert!(msg.contains(':'), "the message should carry a line number: {msg}");
    }

    #[test]
    fn a_missing_layer_file_is_not_an_error() {
        let r = Document::load(Path::new("/nonexistent/artm/config.toml"), Layer::User).unwrap();
        assert!(r.is_none(), "layers are optional");
    }

    #[test]
    fn layers_order_by_precedence_and_only_project_is_untrusted() {
        assert!(Layer::Defaults < Layer::System);
        assert!(Layer::User < Layer::Project);
        assert!(Layer::Project < Layer::Cli);
        assert!(!Layer::Project.may_execute(), "a repo must not be able to run commands");
        for l in
            [Layer::Defaults, Layer::System, Layer::User, Layer::Env, Layer::Cli, Layer::Runtime]
        {
            assert!(l.may_execute(), "{l:?} should be allowed to specify commands");
        }
    }
}
