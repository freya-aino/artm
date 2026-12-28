//! Noticing an agent somebody started from a plain shell.
//!
//! A shell pane is the person's own, and what they run in it is theirs. But an
//! agent run in it — `claude`, `codex`, `artm-agent` — is the one program that
//! should not take the shell with it: the design (ADR-0026 in `artm`'s SPEC)
//! is that an agent lives in a pane of its own, a sidebar row, and that there
//! is always a plain shell to step back to. So the daemon watches the
//! **foreground process group** of each shell pane's pty, which the kernel
//! keeps and nobody has to print. When it is a program named in
//! `defaults.detect_agents`, the pane becomes the agent's and a fresh shell
//! takes its slot in the layout; when the agent's group is gone and the shell
//! has the terminal back, the agent's pane goes.
//!
//! The reading of `/proc` sits behind [`Procs`] so the decision can be tested
//! without real processes: [`NoProcs`] is what every daemon starts with, and
//! it sees nothing, which is what makes detection opt-in for tests and on for
//! `main`.

use std::path::PathBuf;

/// The three facts about other processes the watch needs.
pub trait Procs: std::fmt::Debug + Send {
    /// `/proc/<pid>/cmdline`: NUL-separated argv. `None` when unreadable.
    fn cmdline(&self, pid: i32) -> Option<Vec<u8>>;
    /// `/proc/<pid>/cwd`, the directory a process is standing in now.
    fn cwd(&self, pid: i32) -> Option<PathBuf>;
    /// Whether `pid` still exists as something other than a zombie.
    ///
    /// Asked of a process group's leader. A stopped leader (`^Z`) is alive:
    /// ending an agent the user suspended would kill it.
    fn alive(&self, pid: i32) -> bool;
}

/// Sees nothing: no command line, no cwd, nothing alive.
///
/// The default, so a daemon built without [`crate::Daemon::with_procs`] never
/// detects an agent and never ends a detected one by mistake: a detected run
/// is only ever made by a `Procs` that can see.
#[derive(Debug, Default, Clone, Copy)]
pub struct NoProcs;

impl Procs for NoProcs {
    fn cmdline(&self, _pid: i32) -> Option<Vec<u8>> {
        None
    }
    fn cwd(&self, _pid: i32) -> Option<PathBuf> {
        None
    }
    fn alive(&self, _pid: i32) -> bool {
        true
    }
}

/// The real thing: `/proc`.
#[derive(Debug, Default, Clone, Copy)]
pub struct ProcFs;

impl Procs for ProcFs {
    fn cmdline(&self, pid: i32) -> Option<Vec<u8>> {
        std::fs::read(format!("/proc/{pid}/cmdline")).ok()
    }
    fn cwd(&self, pid: i32) -> Option<PathBuf> {
        std::fs::read_link(format!("/proc/{pid}/cwd")).ok()
    }
    fn alive(&self, pid: i32) -> bool {
        let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) else {
            return false;
        };
        // `pid (comm) S ...`: the state is the first field after the last `)`,
        // because `comm` may itself contain parentheses and spaces.
        let state = stat.rsplit_once(')').and_then(|(_, rest)| rest.trim_start().chars().next());
        !matches!(state, Some('Z' | 'X'))
    }
}

/// How many argv words are looked at: the program, and the two after it.
///
/// Two, because an interpreter's script is the first argument (`node
/// …/bin/codex.js`) and sometimes the second (`node --no-warnings …/cli.js`).
const WORDS: usize = 3;

/// Which of `names` this command line is running, if any.
///
/// Pure, for the tests: the basename of each of the first three words,
/// with a `.js`, `.mjs` or `.cjs` dropped, compared exactly. Flags are
/// skipped rather than counted, so `node --flag cli.js` still finds `cli`.
#[must_use]
pub fn agent_name(cmdline: &[u8], names: &[String]) -> Option<String> {
    let words = cmdline.split(|b| *b == 0).filter(|w| !w.is_empty()).take(WORDS);
    for (i, word) in words.enumerate() {
        let word = String::from_utf8_lossy(word);
        if i > 0 && word.starts_with('-') {
            continue;
        }
        let base = word.rsplit('/').next().unwrap_or(&word);
        let base =
            [".js", ".mjs", ".cjs"].iter().find_map(|ext| base.strip_suffix(ext)).unwrap_or(base);
        if let Some(n) = names.iter().find(|n| n.as_str() == base) {
            return Some(n.clone());
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names() -> Vec<String> {
        ["artm-agent", "claude", "codex", "lumo"].iter().map(|s| (*s).to_owned()).collect()
    }

    fn argv(words: &[&str]) -> Vec<u8> {
        let mut out = Vec::new();
        for w in words {
            out.extend_from_slice(w.as_bytes());
            out.push(0);
        }
        out
    }

    #[test]
    fn a_native_binary_is_found_by_its_basename() {
        assert_eq!(agent_name(&argv(&["/usr/bin/claude"]), &names()).as_deref(), Some("claude"));
        assert_eq!(agent_name(&argv(&["lumo", "--flag"]), &names()).as_deref(), Some("lumo"));
        assert_eq!(agent_name(&argv(&["artm-agent"]), &names()).as_deref(), Some("artm-agent"));
    }

    #[test]
    fn an_npm_cli_is_found_through_its_interpreter() {
        let codex = argv(&["node", "/home/u/.npm/lib/node_modules/@openai/codex/bin/codex.js"]);
        assert_eq!(agent_name(&codex, &names()).as_deref(), Some("codex"));
        let flagged = argv(&["node", "--no-warnings", "/x/claude.mjs"]);
        assert_eq!(agent_name(&flagged, &names()).as_deref(), Some("claude"));
    }

    /// The real reader, against the one process a test can be sure of.
    #[test]
    fn procfs_reads_this_process() {
        let me = i32::try_from(std::process::id()).expect("a pid fits");
        assert!(ProcFs.alive(me));
        assert!(ProcFs.cmdline(me).is_some_and(|c| !c.is_empty()));
        assert_eq!(ProcFs.cwd(me), std::env::current_dir().ok());
        assert!(!ProcFs.alive(i32::MAX), "no such process");
    }

    #[test]
    fn anything_else_is_not_an_agent() {
        assert_eq!(agent_name(&argv(&["vim", "claude.md"]), &names()), None);
        assert_eq!(agent_name(&argv(&["node", "server.js"]), &names()), None);
        assert_eq!(agent_name(&argv(&["claudette"]), &names()), None);
        assert_eq!(agent_name(b"", &names()), None);
        assert_eq!(agent_name(&argv(&["claude"]), &[]), None, "an empty list detects nothing");
    }
}
