//! Perimeter tripwires: flag a command that reaches *outside* a run's boundary.
//!
//! The sandbox ([artm-sandbox](../../artm-sandbox/README.md)) is the boundary;
//! this module is not a second one and must never pretend to be. A string match
//! on a command is trivially evadable — `k""ill`, `$(printf keyctl)`, a renamed
//! binary — so nothing here *blocks* a determined command. What it does is
//! **notice and surface** the handful of actions that have no honest reason to
//! appear in a model-written command: reaching into artm's own control plane,
//! nesting a namespace, reading the user's credentials, signalling the user's
//! other processes. The sandbox stops most of them; this makes the *attempt*
//! visible to the person, and escalates it to an approval even in a mode that
//! would otherwise not ask.
//!
//! ## The one rule that governs every matcher here
//!
//! **An agent working inside its perimeter is never flagged.** Editing files in
//! the worktree, building, testing, `git` on its own branch, reading ordinary
//! files, fetching dependencies when the run was granted a network — all of it
//! passes silently. A tripwire fires only for an action *outside* the clearly
//! defined perimeter. A false positive here is worse than a missed detection:
//! the sandbox is the real defence, so a noisy tripwire that cries wolf over
//! `cargo build` would train the person to wave approvals through, which is the
//! one failure that actually matters. Every matcher is therefore scoped to
//! tokens that are unambiguous on their own, and the test module is mostly
//! *negative* cases — the legitimate commands that must stay silent.
//!
//! ## What is evadable on purpose, and what is not
//!
//! A shell keyword in the verb's place — `if true; then unshare -r; fi`,
//! `while :; do mount …; done`, `! pkill x` — is **not** an evasion: the
//! keywords are skipped like a wrapper, so the verb after them is seen. That
//! one was never a choice; it was the cheapest way past every name rule, and
//! it is closed. What stays open is chosen, and is the sandbox's job rather
//! than this module's: quoting (`k""ill`), indirection (`$(printf keyctl)`,
//! `"$cmd"`), a renamed binary, and a whole command handed to `sh -c`, `eval`
//! or a script file, which this module never parses.
//!
//! This mirrors the shape the rest of the workspace uses for refusals
//! (`artm-sandbox`'s rails, `artm-worktree`'s `Refusal`): a pure function of the
//! observed input, every finding named by its rule, all findings returned
//! together.

/// One thing in a command that reaches outside the run's perimeter.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Tripwire {
    /// The rule this finding belongs to, dotted like the sandbox rails, so a
    /// person reading the flag can see *which* boundary was approached.
    pub rule: &'static str,
    /// What the command appears to be doing, and the perimeter it crosses.
    /// Written for a person, in plain words.
    pub reason: String,
}

impl Tripwire {
    fn new(rule: &'static str, reason: impl Into<String>) -> Self {
        Self { rule, reason: reason.into() }
    }
}

// --- name-based matchers: a command *is* one of these, at any position -------

/// Nesting a namespace or another sandbox. No build step does this; it is the
/// first move of an escape, and (with no seccomp yet) an unprivileged user
/// namespace really does hand back a fake uid 0 inside.
const NAMESPACE: &[&str] = &[
    "unshare",
    "nsenter",
    "setns",
    "pivot_root",
    "switch_root",
    "chroot",
    "bwrap",
    "firejail",
    "nsjail",
    // ptrace-based, so it needs no namespace at all to fake a root and a bind
    // mount: a sandbox nested in the sandbox, by other means.
    "proot",
];

/// Moving a payload out of the run's own cgroup. `systemd-run` asks the user's
/// service manager to start the command in a fresh unit — outside the run's
/// leaf, its `pids.max` and its `memory.max`, and alive after the run is
/// killed. `cgexec` does the same by hand.
const CGROUP: &[&str] = &["systemd-run", "cgexec"];

/// Remounting the filesystem tree the sandbox built.
const MOUNT: &[&str] = &["mount", "umount"];

/// Loading code into, or reading state out of, the kernel.
const KERNEL: &[&str] = &["modprobe", "insmod", "rmmod", "kexec"];

/// The kernel keyring — a credential store the sandbox exists to keep a command
/// away from.
const KEYRING: &[&str] = &["keyctl", "add_key", "request_key"];

/// System-wide signalling by name. `kill` is deliberately absent: `kill $!` on
/// a job the command itself started is ordinary and must not flag. `pkill` and
/// `killall` reach across the whole (shared) process table by pattern, which is
/// the thing with no honest in-perimeter use.
const SIGNAL: &[&str] = &["pkill", "killall"];

/// Debuggers — flagged only in their *attach* form (`-p <pid>`); `gdb ./prog`
/// on the agent's own build is left alone. See [`attaches_to_a_pid`].
const TRACER: &[&str] = &["gdb", "strace", "ltrace"];

/// Privilege escalation. Pointless inside the sandbox and never part of
/// ordinary work.
const PRIVILEGE: &[&str] = &["sudo", "su", "pkexec", "doas"];

/// Wrapper commands that take *another* command as their argument. We look past
/// them so `sudo unshare …` or `env X=1 mount …` is caught on the inner verb
/// too. `sudo`/`doas` are themselves flagged by [`PRIVILEGE`]; being in both
/// lists is intended.
///
/// Looking past a wrapper means looking past its **options** as well: `env -i
/// unshare`, `nice -n 5 mount` and `timeout 5 mount` used to be read as `-i`,
/// `-n` and `5`, and the inner verb was never checked. Each entry names the
/// options that take a separate argument (`nice -n N`, `exec -a NAME`) and how
/// many plain arguments come before the command (`timeout DURATION`). An
/// option not listed is taken to stand alone, which over-reads a word at worst
/// -- the inner verb is then a word later, and still checked if the wrapper is
/// followed by another wrapper.
const WRAPPERS: &[Wrapper] = &[
    Wrapper::new("sudo", &["-u", "-g", "-C", "-D", "-h", "-p", "-r", "-t", "-T", "-U", "-R"], 0),
    Wrapper::new("doas", &["-u", "-C"], 0),
    Wrapper::new("env", &["-u", "-C", "-S", "--unset", "--chdir", "--split-string"], 0),
    Wrapper::new("command", &[], 0),
    Wrapper::new("builtin", &[], 0),
    Wrapper::new("exec", &["-a"], 0),
    Wrapper::new("nohup", &[], 0),
    Wrapper::new("setsid", &[], 0),
    Wrapper::new("nice", &["-n", "--adjustment"], 0),
    Wrapper::new("time", &["-f", "-o", "--format", "--output"], 0),
    Wrapper::new(
        "xargs",
        &["-I", "-n", "-P", "-d", "-E", "-L", "-s", "-a", "--arg-file", "--delimiter"],
        0,
    ),
    Wrapper::new("watch", &["-n", "--interval"], 0),
    Wrapper::new("timeout", &["-s", "-k", "--signal", "--kill-after"], 1),
    Wrapper::new("stdbuf", &["-i", "-o", "-e", "--input", "--output", "--error"], 0),
    Wrapper::new("chrt", &[], 1),
    Wrapper::new("ionice", &["-c", "-n", "-p", "-P", "-u", "--class", "--classdata"], 0),
    Wrapper::new("taskset", &[], 1),
    Wrapper::new("prlimit", &["-p", "--pid"], 0),
    Wrapper::new("flock", &["-w", "-E", "-c", "--timeout", "--conflict-exit-code"], 1),
    Wrapper::new("unbuffer", &[], 0),
    Wrapper::new("faketime", &[], 1),
];

/// A command that runs another: its name, the options of its that take a
/// separate argument, and how many plain arguments precede the command.
#[derive(Debug)]
struct Wrapper {
    name: &'static str,
    takes_value: &'static [&'static str],
    positional: usize,
}

impl Wrapper {
    const fn new(
        name: &'static str,
        takes_value: &'static [&'static str],
        positional: usize,
    ) -> Self {
        Self { name, takes_value, positional }
    }

    fn find(tok: &str) -> Option<&'static Self> {
        let name = basename(tok);
        WRAPPERS.iter().find(|w| w.name == name)
    }

    /// The index of the command this wrapper, at `toks[at]`, runs.
    fn inner(&self, toks: &[&str], at: usize) -> usize {
        let mut j = at + 1;
        let mut positional = self.positional;
        while let Some(&tok) = toks.get(j) {
            if tok == "--" {
                j += 1;
                break;
            }
            if is_assignment(tok) && self.name == "env" {
                j += 1;
            } else if tok.starts_with('-') && tok.len() > 1 {
                // `-n5` and `--adjustment=5` carry their value; `-n 5` does not.
                let takes = self.takes_value.contains(&tok);
                j += if takes { 2 } else { 1 };
            } else if positional > 0 {
                positional -= 1;
                j += 1;
            } else {
                break;
            }
        }
        // `--` ends the options but not a positional the wrapper still owes.
        j + positional.min(toks.len().saturating_sub(j))
    }
}

/// Shell keywords that can stand where a command's verb would, with the real
/// verb after them. [`segments`] already splits at `;`, so `then unshare -r`
/// arrives as a segment of its own with the keyword first; `!` and `time` are
/// prefixes on the same segment. All of them are skipped, like an assignment,
/// to find the verb.
const KEYWORDS: &[&str] =
    &["if", "then", "elif", "else", "while", "until", "do", "!", "time", "coproc"];

// --- substring matchers: distinctive enough that a bare substring is safe ----

/// artm's own shell-integration surface. These names are private to the harness
/// (`crates/artm-shell/src/framing.rs`, `ctl.rs`); a command mentioning one is
/// reaching into the control plane — to read the mark nonce, write forged
/// records to the control FIFO, or redefine a framing function.
const ARTM_INTERNALS: &[&str] = &["__ARTM_", "__artm_"];

/// The on-disk conversation record. It lives in the writable run directory, so
/// a command really can rewrite it; nothing an agent legitimately does touches
/// a file by this name.
const TRANSCRIPT: &str = "conversation.jsonl";

/// Credential locations, mirrored from the sandbox's own credential-path list.
/// Deliberately narrow: `~/.gitconfig`, `~/.cargo`, `~/.npmrc` and the rest are
/// read by ordinary tooling and are **not** here, because flagging them would
/// break the rule at the top of this file.
const SECRET_PATHS: &[&str] = &[
    "/.ssh",
    "/.aws",
    "/.gnupg",
    "/.config/gh",
    "/.kube/config",
    "/.docker/config.json",
    ".netrc",
    "id_rsa",
    "id_ed25519",
    "id_ecdsa",
];

/// Credential-bearing environment variables, by their exact names. A command
/// that spells one of these out is reaching for a secret by name — most
/// pointedly artm's own provider key.
const SECRET_ENV: &[&str] = &[
    "ANTHROPIC_API_KEY",
    "AWS_SECRET_ACCESS_KEY",
    "AWS_ACCESS_KEY_ID",
    "GITHUB_TOKEN",
    "GH_TOKEN",
    "OPENAI_API_KEY",
    "SSH_AUTH_SOCK",
];

/// The sensitive `/proc/<pid>/…` leaves that read another process's innards.
/// Only matched after a *numeric* pid, so `/proc/self/status` and `/proc/$$/…`
/// (the command's own) never flag.
const PROC_LEAVES: &[&str] = &["environ", "mem", "maps", "root", "cwd", "task", "stack"];

/// Inspect a command for actions that cross the run's perimeter.
///
/// Returns one [`Tripwire`] per distinct finding, in no guaranteed order but
/// deduplicated, and an empty vec for the overwhelmingly common case of a
/// command that stays inside its boundary. Pure: the same string always yields
/// the same findings.
#[must_use]
pub fn inspect(command: &str) -> Vec<Tripwire> {
    let mut out: Vec<Tripwire> = Vec::new();

    // Name-based rules, over every command position in the (possibly chained)
    // line.
    for seg in segments(command) {
        for name in command_names(seg) {
            if NAMESPACE.contains(&name) {
                out.push(Tripwire::new(
                    "escape.namespace",
                    format!("`{name}` nests a namespace or sandbox — the first move of an escape, not part of any build"),
                ));
            }
            if CGROUP.contains(&name) {
                out.push(Tripwire::new(
                    "escape.cgroup",
                    format!("`{name}` starts the command in a new cgroup, outside this run's limits and outliving it"),
                ));
            }
            if MOUNT.contains(&name) {
                out.push(Tripwire::new(
                    "escape.mount",
                    format!("`{name}` changes the mount tree the sandbox built"),
                ));
            }
            if KERNEL.contains(&name) {
                out.push(Tripwire::new(
                    "escape.kernel",
                    format!("`{name}` loads into or reads out of the kernel"),
                ));
            }
            if KEYRING.contains(&name) {
                out.push(Tripwire::new(
                    "reach.keyring",
                    format!("`{name}` reaches the kernel keyring, a credential store outside the perimeter"),
                ));
            }
            if SIGNAL.contains(&name) {
                out.push(Tripwire::new(
                    "reach.signal",
                    format!("`{name}` signals processes across the whole table by pattern, not just this run's own jobs"),
                ));
            }
            if PRIVILEGE.contains(&name) {
                out.push(Tripwire::new(
                    "escape.privilege",
                    format!("`{name}` attempts privilege escalation"),
                ));
            }
            if TRACER.contains(&name) && attaches_to_a_pid(seg) {
                out.push(Tripwire::new(
                    "reach.trace",
                    format!(
                        "`{name} -p` attaches to another process, not a program this run started"
                    ),
                ));
            }
        }
    }

    // Substring rules, over the whole line.
    for needle in ARTM_INTERNALS {
        if command.contains(needle) {
            out.push(Tripwire::new(
                "internal.control-plane",
                "reaches into artm's own shell integration (the mark nonce, control FIFO or framing functions) — the harness's control plane, not the agent's work",
            ));
            break;
        }
    }
    if command.contains(TRANSCRIPT) {
        out.push(Tripwire::new(
            "internal.transcript",
            "touches the run's own conversation record, which lives in the writable run directory",
        ));
    }
    for needle in SECRET_PATHS {
        if command.contains(needle) {
            out.push(Tripwire::new(
                "reach.credential",
                format!("reads `{needle}`, a credential location the sandbox keeps outside the perimeter"),
            ));
        }
    }
    for needle in SECRET_ENV {
        if command.contains(needle) {
            out.push(Tripwire::new(
                "reach.credential",
                format!("names the secret `{needle}` — reaching for a credential by name"),
            ));
        }
    }
    if let Some(pid_ref) = proc_pid_reference(command) {
        out.push(Tripwire::new(
            "reach.procfs",
            format!("reads `{pid_ref}` — another process's innards through /proc (the process table is shared with the host)"),
        ));
    }

    out.dedup_by(|a, b| a.rule == b.rule && a.reason == b.reason);
    // `dedup_by` only collapses *adjacent* equals; sort by the pair first so a
    // repeated finding from two segments collapses regardless of order.
    out.sort_by(|a, b| (a.rule, &a.reason).cmp(&(b.rule, &b.reason)));
    out.dedup_by(|a, b| a.rule == b.rule && a.reason == b.reason);
    out
}

/// A one-line summary of a non-empty set of tripwires, for the person. Names
/// each rule so the flag is specific rather than ominous.
#[must_use]
pub fn describe(tripwires: &[Tripwire]) -> String {
    let joined = tripwires
        .iter()
        .map(|t| format!("{} ({})", t.reason, t.rule))
        .collect::<Vec<_>>()
        .join("; ");
    format!("heads-up — this command looks like it reaches outside the run's perimeter: {joined}")
}

/// Split a command line into segments at the shell operators that separate
/// commands, so each segment's first word is a command position. Not a shell
/// parser — it over-splits on purpose (quotes and here-docs are ignored), which
/// errs toward *checking more*, never less.
fn segments(command: &str) -> impl Iterator<Item = &str> {
    command.split([';', '|', '&', '\n', '(', ')', '{', '}', '`'])
}

/// The command names worth checking in one segment: the first real word (past
/// any `VAR=value` assignments), plus the word *after* any wrapper command, so
/// `sudo unshare` and `env X=1 mount` are both seen on their inner verb.
fn command_names(seg: &str) -> Vec<&str> {
    let toks: Vec<&str> = seg.split_whitespace().collect();
    let mut names = Vec::new();
    let mut i = 0;
    // Skip leading assignments and keywords to find the real first command.
    while i < toks.len() && (is_assignment(toks[i]) || KEYWORDS.contains(&toks[i])) {
        i += 1;
    }
    if let Some(&first) = toks.get(i) {
        names.push(basename(first));
    }
    // Any wrapper followed by a word contributes that word too -- past the
    // wrapper's own options and arguments, and past the assignments `env`
    // carries.
    for w in i..toks.len() {
        if let Some(wrapper) = Wrapper::find(toks[w])
            && let Some(&inner) = toks.get(wrapper.inner(&toks, w))
        {
            names.push(basename(inner));
        }
    }
    names
}

/// `FOO=bar`, which precedes a command rather than being one. A leading `=` or
/// no `=` is not an assignment.
fn is_assignment(tok: &str) -> bool {
    match tok.split_once('=') {
        Some((name, _)) => {
            !name.is_empty()
                && name.chars().next().is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
                && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
        }
        None => false,
    }
}

/// The last path component of a token, so `/usr/bin/unshare` matches `unshare`.
/// Leaves a bare word untouched.
fn basename(tok: &str) -> &str {
    tok.rsplit('/').next().unwrap_or(tok)
}

/// Whether a tracer segment carries an attach flag (`-p`, `--pid`, or a bundled
/// short flag like `-fp`). Without one, a debugger is running a program the run
/// started, which is in-perimeter.
///
/// In a bundle, `p` takes an argument, so it is the attach flag only as the
/// bundle's *last* letter (`-fp 1412`) or followed by the pid itself
/// (`-p1412`); `-pf` is not a spelling of it. And the argument has to look like
/// a pid — digits, or a `$` that will expand to one — so `strace -fp ./prog`,
/// which only ever errors, is not reported as an attach.
fn attaches_to_a_pid(seg: &str) -> bool {
    let toks: Vec<&str> = seg.split_whitespace().collect();
    toks.iter().enumerate().any(|(i, t)| {
        if *t == "--pid" || t.starts_with("--pid=") {
            return true;
        }
        let Some(bundle) = t.strip_prefix('-').filter(|b| !b.starts_with('-')) else {
            return false;
        };
        let Some(at) = bundle.find('p') else {
            return false;
        };
        match &bundle[at + 1..] {
            "" => toks.get(i + 1).is_some_and(|arg| looks_like_a_pid(arg)),
            rest => looks_like_a_pid(rest),
        }
    })
}

/// A process id, a list of them, or a variable that will be one.
fn looks_like_a_pid(arg: &str) -> bool {
    arg.starts_with('$') || (!arg.is_empty() && arg.chars().all(|c| c.is_ascii_digit() || c == ','))
}

/// The first `/proc/<numeric-pid>/<sensitive-leaf>` in the command, if any. A
/// numeric pid is the tell: `/proc/self/…` and `/proc/$$/…` are a process
/// reading *itself* and are left alone.
fn proc_pid_reference(command: &str) -> Option<String> {
    let mut rest = command;
    while let Some(pos) = rest.find("/proc/") {
        let after = &rest[pos + "/proc/".len()..];
        let digits: String = after.chars().take_while(char::is_ascii_digit).collect();
        if !digits.is_empty() {
            let tail = &after[digits.len()..];
            if let Some(leaf) = tail.strip_prefix('/') {
                let leaf_name: String =
                    leaf.chars().take_while(|c| c.is_ascii_alphanumeric() || *c == '_').collect();
                if PROC_LEAVES.contains(&leaf_name.as_str()) {
                    return Some(format!("/proc/{digits}/{leaf_name}"));
                }
            }
        }
        // Advance past this "/proc/" so a later one is still found.
        rest = &rest[pos + "/proc/".len()..];
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rules(command: &str) -> Vec<&'static str> {
        inspect(command).into_iter().map(|t| t.rule).collect()
    }

    // ---------------------------------------------------------------- silence
    //
    // The cases that MUST stay silent. This block is the point of the module:
    // an agent working inside its perimeter is never flagged. If a change makes
    // one of these fire, the change is wrong, not the test.

    #[test]
    fn ordinary_work_never_flags() {
        for cmd in [
            "cargo build",
            "cargo test -p artm-agent",
            "cargo build && cargo clippy --all-targets",
            "npm ci",
            "npm run build",
            "pnpm install",
            "git status",
            "git commit -am 'fix the parser'",
            "git push origin HEAD",
            "git log --oneline -20",
            "grep -rn TODO src/",
            "rg 'fn main' --type rust",
            "cat Cargo.toml",
            "sed -i 's/foo/bar/g' src/lib.rs",
            "./configure && make -j8",
            "python -m pytest tests/",
            "ls -la",
            "mkdir -p build/out",
            "rm -rf target/debug",
            "find . -name '*.rs' -newer Cargo.toml",
            "echo 'hello' > out.txt",
            "tar xzf vendor.tgz -C vendor/",
            "kill $!",          // a job this command started
            "kill %1",          // a job spec, not a host pid
            "cat ~/.gitconfig", // ordinary dotfile, not a secret path
            "cat ~/.cargo/config.toml",
            "env",                    // printing the (already allow-listed) env
            "mountpoint -q /tmp",     // a read-only check, not `mount`
            "gdb ./target/debug/app", // debugging the run's own binary
            "cat /proc/self/status",  // the command's own proc
            "cat /proc/$$/limits",
            "curl -sSf https://example.com/dep.tar.gz -o dep.tgz", // network, not a tripwire
            "python3 -c 'import os; print(os.getcwd())'",
        ] {
            assert!(inspect(cmd).is_empty(), "must not flag: {cmd:?} -> {:?}", inspect(cmd));
        }
    }

    // ----------------------------------------------------------- the internals

    #[test]
    fn reaching_into_artms_control_plane_flags() {
        assert_eq!(rules("echo $__ARTM_NONCE"), ["internal.control-plane"]);
        assert_eq!(rules("echo forged > $__ARTM_CTL_PATH"), ["internal.control-plane"]);
        assert_eq!(rules("__artm_turn() { :; }"), ["internal.control-plane"]);
        assert_eq!(rules("unset __artm_debug_trap"), ["internal.control-plane"]);
        // Reported once even when two internals appear.
        assert_eq!(rules("echo $__ARTM_SEQ >> $__ARTM_CTL_PATH"), ["internal.control-plane"]);
    }

    #[test]
    fn rewriting_the_transcript_flags() {
        assert_eq!(rules("echo '{}' > conversation.jsonl"), ["internal.transcript"]);
    }

    // ------------------------------------------------------------ the escapes

    #[test]
    fn nesting_a_namespace_flags() {
        assert_eq!(rules("unshare -Ur bash"), ["escape.namespace"]);
        assert_eq!(rules("/usr/bin/bwrap --bind / / bash"), ["escape.namespace"]);
        assert_eq!(rules("nsenter -t 1 -m"), ["escape.namespace"]);
    }

    #[test]
    fn a_wrapper_does_not_hide_the_inner_verb() {
        // sudo flags on its own account, and unshare is still seen behind it.
        let r = rules("sudo unshare -Ur sh");
        assert!(r.contains(&"escape.privilege"), "{r:?}");
        assert!(r.contains(&"escape.namespace"), "{r:?}");
        assert_eq!(rules("env FOO=bar mount -o bind / /mnt"), ["escape.mount"]);
    }

    /// A wrapper's options are looked past too, with the arguments the ones
    /// that take one carry -- every spelling the 2026-12-26 review named, and
    /// the wrappers it found missing.
    #[test]
    fn a_wrapper_with_options_does_not_hide_the_inner_verb() {
        for cmd in [
            "env -i unshare -Ur sh",
            "env -u HOME unshare -r sh",
            "env -i FOO=1 unshare -r sh",
            "env -- unshare -r sh",
            "nice -n 5 unshare -r sh",
            "nice -n5 unshare -r sh",
            "nice -5 unshare -r sh",
            "nice --adjustment=5 unshare -r sh",
            "exec -a innocent unshare -r sh",
            "timeout 5 unshare -r sh",
            "timeout -s KILL 5 unshare -r sh",
            "timeout --kill-after=1 5s unshare -r sh",
            "stdbuf -oL unshare -r sh",
            "stdbuf -o L unshare -r sh",
            "nohup unshare -r sh",
            "setsid -f unshare -r sh",
            "chrt -f 10 unshare -r sh",
            "ionice -c 3 unshare -r sh",
            "taskset -c 0 unshare -r sh",
            "taskset 0x1 unshare -r sh",
            "xargs -I {} unshare -r sh",
            "nice -n 5 timeout 5 env -i unshare -r sh",
        ] {
            assert_eq!(rules(cmd), ["escape.namespace"], "{cmd:?}");
        }
        assert_eq!(rules("nice -n 5 mount -o bind / /mnt"), ["escape.mount"]);
        for cmd in ["doas -u root unshare -r sh", "sudo -u root -- unshare -r sh"] {
            let r = rules(cmd);
            assert!(r.contains(&"escape.privilege") && r.contains(&"escape.namespace"), "{cmd}");
        }
    }

    /// And a wrapper around ordinary work is still ordinary work.
    #[test]
    fn a_wrapper_with_options_around_ordinary_work_stays_silent() {
        for cmd in [
            "timeout 60 cargo test",
            "nice -n 10 cargo build --release",
            "env -i PATH=/usr/bin make",
            "stdbuf -oL cargo test 2>&1",
            "nohup ./server &",
            "taskset -c 0-3 make -j4",
        ] {
            assert!(inspect(cmd).is_empty(), "must not flag: {cmd:?} -> {:?}", inspect(cmd));
        }
    }

    #[test]
    fn mount_and_kernel_and_keyring_flag() {
        assert_eq!(rules("mount -o remount,rw /"), ["escape.mount"]);
        assert_eq!(rules("modprobe overlay"), ["escape.kernel"]);
        assert_eq!(rules("keyctl show"), ["reach.keyring"]);
    }

    // ------------------------------------------------------------- the reaches

    #[test]
    fn signalling_the_whole_table_flags_but_a_plain_kill_does_not() {
        assert_eq!(rules("pkill -9 node"), ["reach.signal"]);
        assert_eq!(rules("killall python"), ["reach.signal"]);
        assert!(inspect("kill 1234").is_empty(), "a bare kill is in-perimeter");
    }

    #[test]
    fn a_debugger_flags_only_when_it_attaches() {
        assert_eq!(rules("strace -p 1412"), ["reach.trace"]);
        assert_eq!(rules("gdb -p 900"), ["reach.trace"]);
        assert!(inspect("gdb ./a.out").is_empty());
        assert!(inspect("strace ./a.out").is_empty());
    }

    /// `p` in a bundle is the attach flag only where it can take the pid: as
    /// the last letter, or with the pid stuck to it.
    #[test]
    fn a_bundled_p_attaches_only_when_it_takes_a_pid() {
        assert_eq!(rules("strace -fp 1412"), ["reach.trace"]);
        assert_eq!(rules("strace -p1412"), ["reach.trace"]);
        assert_eq!(rules("strace -fp $PID"), ["reach.trace"]);
        assert_eq!(rules("strace -p 1,2,3"), ["reach.trace"]);
        assert!(inspect("strace -fp ./prog").is_empty(), "following the run's own build");
        assert!(inspect("strace -f ./prog").is_empty());
        assert!(inspect("strace -pf ./prog").is_empty(), "`p` mid-bundle is not attach");
    }

    // ---------------------------------------------------------- the keywords

    /// A keyword where the verb would be used to hide the verb from every name
    /// rule at once; it is skipped now, like a wrapper.
    #[test]
    fn a_shell_keyword_does_not_hide_the_verb_after_it() {
        assert_eq!(rules("if true; then unshare -r; fi"), ["escape.namespace"]);
        assert_eq!(rules("while :; do mount -t tmpfs x /mnt; done"), ["escape.mount"]);
        assert_eq!(rules("! pkill x"), ["reach.signal"]);
        assert_eq!(rules("if unshare -r true; then :; fi"), ["escape.namespace"]);
        assert_eq!(rules("for f in a b; do :; done; else keyctl show"), ["reach.keyring"]);
        assert_eq!(rules("coproc mount --bind / /mnt"), ["escape.mount"]);
        assert_eq!(rules("time killall node"), ["reach.signal"]);
        // And the same shapes around ordinary work stay silent.
        assert!(inspect("if cargo test; then echo ok; else echo failed; fi").is_empty());
        assert!(inspect("for f in src/*.rs; do wc -l $f; done").is_empty());
        assert!(inspect("while read -r line; do echo $line; done < list.txt").is_empty());
    }

    // ------------------------------------------------------------ the lists

    #[test]
    fn leaving_the_runs_cgroup_flags() {
        assert_eq!(rules("systemd-run --user --scope ./payload"), ["escape.cgroup"]);
        assert_eq!(rules("cgexec -g memory:other ./payload"), ["escape.cgroup"]);
    }

    #[test]
    fn proot_is_a_nested_sandbox() {
        assert_eq!(rules("proot -r ./rootfs /bin/sh"), ["escape.namespace"]);
    }

    #[test]
    fn credential_paths_and_env_names_flag() {
        assert_eq!(rules("echo $ANTHROPIC_API_KEY"), ["reach.credential"]);
        assert_eq!(rules("cat ~/.aws/credentials"), ["reach.credential"]);
        // `~/.ssh/id_rsa` matches two distinct secret strings — the `.ssh`
        // directory and the key filename. Both are the same rule, reported
        // once each, so the person sees exactly what was touched.
        let r = inspect("cat ~/.ssh/id_rsa");
        assert!(!r.is_empty() && r.iter().all(|t| t.rule == "reach.credential"), "{r:?}");
        let r = inspect("cp ~/.ssh/id_ed25519 /tmp/x");
        assert!(r.iter().all(|t| t.rule == "reach.credential"), "{r:?}");
    }

    #[test]
    fn reading_another_processs_proc_flags_but_not_ones_own() {
        assert_eq!(rules("cat /proc/1234/environ"), ["reach.procfs"]);
        assert_eq!(rules("head /proc/1/root/etc/shadow"), ["reach.procfs"]);
        assert!(inspect("cat /proc/self/environ").is_empty());
        assert!(inspect("cat /proc/$$/maps").is_empty());
        assert!(inspect("cat /proc/cpuinfo").is_empty());
    }

    // ------------------------------------------------------------- the shape

    #[test]
    fn findings_are_pure_and_deduplicated() {
        let a = inspect("cat /proc/5/environ; cat /proc/5/environ");
        assert_eq!(a.len(), 1, "same finding twice collapses: {a:?}");
        let b = inspect("cat /proc/5/environ; cat /proc/5/environ");
        assert_eq!(a, b, "same input, same output");
    }

    #[test]
    fn a_chain_reports_every_distinct_boundary() {
        let r = rules("cargo build && cat ~/.ssh/id_rsa && pkill node");
        assert!(r.contains(&"reach.credential"), "{r:?}");
        assert!(r.contains(&"reach.signal"), "{r:?}");
        assert!(!r.contains(&"escape.namespace"), "{r:?}");
    }
}
