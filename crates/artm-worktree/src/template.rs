//! `${var}` expansion with filters.
//!
//! Harness definitions are declarative: no scripting, no plugins. The escape
//! hatch is pointing `command` at your own wrapper script. That keeps a harness
//! file something you can read and trust at a glance.
//!
//! An unknown variable is an **error**, never an empty string. Silently expanding
//! `${worktre_path}` to nothing would launch an agent in the wrong directory, and
//! that is exactly the class of mistake a type system would normally catch.

use std::collections::BTreeMap;

use artm_core::{Error, Result};

/// The variables available to a harness template.
#[derive(Debug, Clone, Default)]
pub struct Vars {
    map: BTreeMap<String, String>,
}

impl Vars {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    #[must_use]
    pub fn set(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        self.map.insert(key.into(), value.into());
        self
    }

    pub fn insert(&mut self, key: impl Into<String>, value: impl Into<String>) {
        self.map.insert(key.into(), value.into());
    }

    #[must_use]
    pub fn get(&self, key: &str) -> Option<&str> {
        self.map.get(key).map(String::as_str)
    }

    #[must_use]
    pub fn keys(&self) -> Vec<&str> {
        self.map.keys().map(String::as_str).collect()
    }
}

/// Apply a filter to a value.
fn filter(name: &str, value: &str) -> Result<String> {
    Ok(match name {
        // A JSON string literal, quotes included. This is what makes a render
        // template able to build valid JSON without the harness author thinking
        // about escaping.
        "json" => {
            let mut out = String::with_capacity(value.len() + 2);
            out.push('"');
            for c in value.chars() {
                match c {
                    '"' => out.push_str("\\\""),
                    '\\' => out.push_str("\\\\"),
                    '\n' => out.push_str("\\n"),
                    '\r' => out.push_str("\\r"),
                    '\t' => out.push_str("\\t"),
                    c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
                    c => out.push(c),
                }
            }
            out.push('"');
            out
        }
        // Single-quoted for a shell. Only needed when a harness's own wrapper
        // script re-parses a value; artm itself never builds shell strings.
        "shq" => format!("'{}'", value.replace('\'', r"'\''")),
        "path" => value.to_owned(),
        "base64" => base64(value.as_bytes()),
        "upper" => value.to_uppercase(),
        "lower" => value.to_lowercase(),
        // A filesystem- and branch-safe slug, for worktree paths.
        "slug" => {
            let mut s: String = value
                .chars()
                .map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '-' })
                .collect();
            while s.contains("--") {
                s = s.replace("--", "-");
            }
            s.trim_matches('-').to_owned()
        }
        other => return Err(Error::Config(format!("unknown template filter {other:?}"))),
    })
}

/// Standard base64, written out rather than taken as a dependency for one use.
fn base64(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 64] =
        b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b = [chunk[0], *chunk.get(1).unwrap_or(&0), *chunk.get(2).unwrap_or(&0)];
        let n = (u32::from(b[0]) << 16) | (u32::from(b[1]) << 8) | u32::from(b[2]);
        let idx = [(n >> 18) & 63, (n >> 12) & 63, (n >> 6) & 63, n & 63];
        for (i, &v) in idx.iter().enumerate() {
            if i <= chunk.len() {
                out.push(ALPHABET[v as usize] as char);
            } else {
                out.push('=');
            }
        }
    }
    out
}

/// Expand `${var}`, `${var|filter}` and `${var:-default}` in `template`.
///
/// `$$` is a literal `$`.
pub fn expand(template: &str, vars: &Vars) -> Result<String> {
    let mut out = String::with_capacity(template.len());
    let bytes = template.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] != b'$' {
            // Copy the whole UTF-8 character, not a byte, so multibyte text
            // survives.
            let ch = template[i..].chars().next().unwrap_or('$');
            out.push(ch);
            i += ch.len_utf8();
            continue;
        }
        if bytes.get(i + 1) == Some(&b'$') {
            out.push('$');
            i += 2;
            continue;
        }
        if bytes.get(i + 1) != Some(&b'{') {
            out.push('$');
            i += 1;
            continue;
        }
        let Some(close) = template[i + 2..].find('}') else {
            return Err(Error::Config(format!(
                "unterminated ${{...}} in template {template:?}"
            )));
        };
        let expr = &template[i + 2..i + 2 + close];
        i += 2 + close + 1;

        // `${name:-fallback}` then `${name|filter}`.
        let (expr, fallback) = match expr.split_once(":-") {
            Some((name, default)) => (name, Some(default)),
            None => (expr, None),
        };
        let mut parts = expr.split('|');
        let name = parts.next().unwrap_or("").trim();

        let base = match vars.get(name) {
            Some(v) => v.to_owned(),
            None => match fallback {
                Some(d) => d.to_owned(),
                None => {
                    let mut known = vars.keys();
                    known.sort_unstable();
                    return Err(Error::Config(format!(
                        "unknown template variable ${{{name}}}; available: {}",
                        known.join(", ")
                    )));
                }
            },
        };

        let mut value = base;
        for f in parts {
            value = filter(f.trim(), &value)?;
        }
        out.push_str(&value);
    }
    Ok(out)
}

/// Expand every element of a list.
pub fn expand_all(items: &[String], vars: &Vars) -> Result<Vec<String>> {
    items.iter().map(|t| expand(t, vars)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn vars() -> Vars {
        Vars::new()
            .set("branch", "feat/auth-v2")
            .set("worktree_path", "/home/u/.local/share/artm/wt/proj/feat-auth-v2")
            .set("label", "fix the flaky test")
            .set("empty", "")
    }

    #[test]
    fn plain_variables_expand() {
        assert_eq!(expand("branch is ${branch}", &vars()).unwrap(), "branch is feat/auth-v2");
        assert_eq!(expand("${branch}${branch}", &vars()).unwrap(), "feat/auth-v2feat/auth-v2");
        assert_eq!(expand("nothing here", &vars()).unwrap(), "nothing here");
        assert_eq!(expand("", &vars()).unwrap(), "");
    }

    /// The decision that stops an agent being launched in the wrong directory.
    #[test]
    fn an_unknown_variable_is_an_error_naming_the_alternatives() {
        let err = expand("${worktre_path}", &vars()).unwrap_err().to_string();
        assert!(err.contains("worktre_path"), "{err}");
        assert!(err.contains("worktree_path"), "the message should list what is available: {err}");
    }

    #[test]
    fn an_empty_value_is_not_the_same_as_a_missing_one() {
        assert_eq!(expand("[${empty}]", &vars()).unwrap(), "[]");
        assert!(expand("[${absent}]", &vars()).is_err());
    }

    #[test]
    fn defaults_cover_missing_variables_only() {
        assert_eq!(expand("${absent:-fallback}", &vars()).unwrap(), "fallback");
        assert_eq!(expand("${branch:-fallback}", &vars()).unwrap(), "feat/auth-v2");
        assert_eq!(expand("${absent:-}", &vars()).unwrap(), "");
    }

    #[test]
    fn unterminated_expressions_are_rejected() {
        assert!(expand("${branch", &vars()).is_err());
        // A bare `$` is literal, which matters for shell snippets in args.
        assert_eq!(expand("cost: $5", &vars()).unwrap(), "cost: $5");
        assert_eq!(expand("$$HOME", &vars()).unwrap(), "$HOME");
    }

    /// The filter that makes JSON render templates safe to write.
    #[test]
    fn the_json_filter_quotes_and_escapes() {
        let v = Vars::new().set("x", r#"he said "hi"\n"#).set("nl", "a\nb").set("tab", "a\tb");
        assert_eq!(expand("${x|json}", &v).unwrap(), r#""he said \"hi\"\\n""#);
        assert_eq!(expand("${nl|json}", &v).unwrap(), r#""a\nb""#);
        assert_eq!(expand("${tab|json}", &v).unwrap(), r#""a\tb""#);
    }

    #[test]
    fn json_escaping_survives_a_real_parse() {
        let v = Vars::new().set("cmd", "/usr/bin/npx \"weird\"\\path");
        let rendered = expand(r#"{"command": ${cmd|json}}"#, &v).unwrap();
        let parsed: serde_json::Value =
            serde_json::from_str(&rendered).expect("rendered JSON must parse");
        assert_eq!(parsed["command"], "/usr/bin/npx \"weird\"\\path");
    }

    #[test]
    fn the_shell_quote_filter_survives_embedded_quotes() {
        let v = Vars::new().set("x", "it's");
        assert_eq!(expand("${x|shq}", &v).unwrap(), r"'it'\''s'");
    }

    #[test]
    fn the_slug_filter_makes_a_branch_into_a_path_component() {
        assert_eq!(expand("${branch|slug}", &vars()).unwrap(), "feat-auth-v2");
        let v = Vars::new().set("b", "feature//weird  name!!");
        assert_eq!(expand("${b|slug}", &v).unwrap(), "feature-weird-name");
    }

    #[test]
    fn filters_chain_left_to_right() {
        let v = Vars::new().set("b", "Feat/Auth");
        assert_eq!(expand("${b|slug|lower}", &v).unwrap(), "feat-auth");
    }

    #[test]
    fn an_unknown_filter_is_an_error() {
        assert!(expand("${branch|nonsense}", &vars()).is_err());
    }

    #[test]
    fn base64_matches_the_standard_encoding() {
        let v = Vars::new().set("a", "f").set("b", "fo").set("c", "foo").set("d", "foobar");
        assert_eq!(expand("${a|base64}", &v).unwrap(), "Zg==");
        assert_eq!(expand("${b|base64}", &v).unwrap(), "Zm8=");
        assert_eq!(expand("${c|base64}", &v).unwrap(), "Zm9v");
        assert_eq!(expand("${d|base64}", &v).unwrap(), "Zm9vYmFy");
    }

    #[test]
    fn multibyte_text_is_preserved() {
        let v = Vars::new().set("x", "yes");
        assert_eq!(expand("\u{4F60}\u{597D} ${x} \u{1F980}", &v).unwrap(), "\u{4F60}\u{597D} yes \u{1F980}");
    }

    #[test]
    fn expanding_a_list_expands_every_element() {
        let items = vec!["--branch".to_owned(), "${branch}".to_owned()];
        assert_eq!(
            expand_all(&items, &vars()).unwrap(),
            vec!["--branch".to_owned(), "feat/auth-v2".to_owned()]
        );
        assert!(expand_all(&["${bad}".to_owned()], &vars()).is_err());
    }
}
