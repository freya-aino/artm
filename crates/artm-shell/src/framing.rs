//! Where a turn's output begins and ends, and the shell integration that says so.
//!
//! The hard part of running a model's command in a persistent shell is knowing
//! which bytes belong to it. Three choices make that tractable:
//!
//! 1. **The command never crosses the PTY.** artm writes it to a file and types
//!    `__artm_turn <seq>`, which sources that file. A canonical-mode terminal
//!    line is capped at `MAX_CANON` (4096 bytes), so a long command would be
//!    silently truncated. Quoting a model's command safely is impossible in
//!    general. And an unclosed quote typed at a prompt leaves bash sitting in
//!    `PS2` forever, which is the most common way a model destroys a shell — as
//!    a sourced file it is merely a syntax error with a non-zero exit.
//! 2. **`source`, not a subshell.** `cd`, `export` and venv activation have to
//!    persist across turns; that is the whole premise of a long-lived shell.
//! 3. **The marks are nonce-signed.** A command can print anything, including
//!    something that looks like a mark. 128 bits of nonce makes accidental
//!    collision — `cat`ting a terminal log, a user's existing shell integration
//!    already emitting OSC 133 — a non-event.
//!
//! What the nonce does *not* do is defend against a hostile command. The command
//! is the shell: it can read `$__ARTM_NONCE`, redefine `__artm_turn`, and forge
//! whatever it likes. There is no boundary to be had here, and pretending
//! otherwise would be worse than admitting it. The boundary is the sandbox,
//! around both.

use std::fmt;
use std::path::Path;

use artm_core::{Error, Result};

/// The per-shell secret that distinguishes artm's marks from a command echoing
/// something mark-shaped.
#[derive(Clone, PartialEq, Eq)]
pub struct ShellNonce(String);

impl ShellNonce {
    /// 16 bytes from the kernel, hex-encoded.
    pub fn generate() -> Result<Self> {
        let mut buf = [0u8; 16];
        rustix::rand::getrandom(&mut buf[..], rustix::rand::GetRandomFlags::empty())
            .map_err(|e| Error::Io(std::io::Error::from(e)))?;
        Ok(Self(buf.iter().fold(String::with_capacity(32), |mut s, b| {
            use fmt::Write as _;
            let _ = write!(s, "{b:02x}");
            s
        })))
    }

    /// A fixed nonce, for tests and golden files only.
    #[must_use]
    pub fn for_test(hex: &str) -> Self {
        Self(hex.to_owned())
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// Never print the nonce: it would end up in a log, and from there in a
/// transcript, and a forged mark stops being an accident.
impl fmt::Debug for ShellNonce {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("ShellNonce(<redacted>)")
    }
}

/// A turn number. Monotonic per shell, and part of every mark so a stale mark
/// from an abandoned turn cannot be mistaken for the current one.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub struct TurnSeq(pub u64);

impl fmt::Display for TurnSeq {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

/// An OSC 133 mark artm recognises as its own.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mark {
    /// `A`: a prompt is being drawn. The shell is idle and ready.
    PromptStart,
    /// `B`: the prompt ended and input is being read.
    PromptEnd,
    /// `C`: a turn's output starts here.
    OutputStart { seq: TurnSeq },
    /// `D`: a turn's output ends here, with its exit status.
    OutputEnd { seq: TurnSeq, exit: i32 },
}

/// Recognises artm's own marks in an OSC payload, and nothing else.
#[derive(Debug, Clone)]
pub struct Framing {
    nonce: ShellNonce,
}

impl Framing {
    #[must_use]
    pub const fn new(nonce: ShellNonce) -> Self {
        Self { nonce }
    }

    #[must_use]
    pub fn nonce(&self) -> &ShellNonce {
        &self.nonce
    }

    /// Parse an OSC payload, with the leading `133;` still attached.
    ///
    /// Returns `None` for anything that is not one of artm's marks — including a
    /// well-formed OSC 133 sequence from somebody else's shell integration,
    /// which is common enough (kitty, starship, WezTerm) that silently trusting
    /// it would corrupt turns on a normal developer's machine.
    #[must_use]
    pub fn parse_osc(&self, payload: &[u8]) -> Option<Mark> {
        let s = std::str::from_utf8(payload).ok()?;
        let rest = s.strip_prefix("133;")?;
        let mut f = rest.split(';');
        let kind = f.next()?;

        match kind {
            "A" => {
                self.check_nonce(f.next()?)?;
                Some(Mark::PromptStart)
            }
            // `B` carries no nonce: it is emitted from inside PS1 where the
            // shell has already proved it is ours by emitting a valid `A`.
            "B" => Some(Mark::PromptEnd),
            "C" => {
                let seq = self.check_nonce_seq(f.next()?)?;
                Some(Mark::OutputStart { seq })
            }
            "D" => {
                let exit: i32 = f.next()?.parse().ok()?;
                let seq = self.check_nonce_seq(f.next()?)?;
                Some(Mark::OutputEnd { seq, exit })
            }
            _ => None,
        }
    }

    fn check_nonce(&self, field: &str) -> Option<()> {
        let got = field.strip_prefix("artm=")?;
        (got == self.nonce.as_str()).then_some(())
    }

    fn check_nonce_seq(&self, field: &str) -> Option<TurnSeq> {
        let got = field.strip_prefix("artm=")?;
        let (nonce, seq) = got.split_once(':')?;
        (nonce == self.nonce.as_str()).then_some(())?;
        Some(TurnSeq(seq.parse().ok()?))
    }

    /// The one line artm types to run turn `seq`.
    ///
    /// The leading space is load-bearing: with `HISTCONTROL=ignorespace` it keeps
    /// artm's own dispatch lines out of the history a human shares with the
    /// agent in this shell.
    #[must_use]
    pub fn dispatch_line(seq: TurnSeq) -> String {
        format!(" __artm_turn {seq}\n")
    }

    /// The filename a turn's command is written to, relative to the run's dir.
    #[must_use]
    pub fn turn_script_name(seq: TurnSeq) -> String {
        format!("turn.{seq}.sh")
    }

    /// The line that backgrounds a suspended job and reports its identity.
    #[must_use]
    pub fn background_line(job: crate::jobs::JobId) -> String {
        format!(" __artm_bg {job}\n")
    }
}

/// Everything the shell needs to know about itself at launch.
#[derive(Debug, Clone)]
pub struct RcParams<'a> {
    pub nonce: &'a ShellNonce,
    /// Where turn scripts are written and read.
    pub artm_dir: &'a Path,
    /// The control FIFO the shell reports status on.
    pub ctl_path: &'a Path,
    /// The user's own rc file, sourced first so their environment is intact.
    /// `None` skips it, which is what the `--no-user-rc` escape hatch does when
    /// somebody's rc turns out to be hostile to the integration.
    pub user_rc: Option<&'a Path>,
}

/// Render the rc file that makes a plain bash into an artm shell.
///
/// Three constraints shape this text, and all three are easy to violate by
/// accident:
///
/// - **Bash builtins only.** The sandbox may have no coreutils at all, so no
///   `base64`, no `date`, no `stty`, no `sed`. `printf`, `read`, `exec` and
///   `${var@Q}` are all that is used. This is also why the control channel is a
///   FIFO rather than a unix socket: bash can `exec {fd}>path` on a FIFO and
///   cannot connect to an `AF_UNIX` socket.
/// - **The integration installs last.** direnv, conda, starship, oh-my-posh and
///   powerline all rewrite `PS1` and `PROMPT_COMMAND`, and several re-run every
///   prompt. Sourcing the user's rc first and appending to `PROMPT_COMMAND` as
///   an array element is what stops them winning the race.
/// - **It is a promise to another program.** This text is golden-tested, for the
///   same reason `artm-proto` pins its wire bytes: the parser on the other side
///   is this crate, and drift between them is silent.
#[must_use]
pub fn render_rc(p: &RcParams<'_>) -> String {
    let nonce = p.nonce.as_str();
    let dir = p.artm_dir.display();
    let ctl = p.ctl_path.display();

    let mut s = String::with_capacity(2048);

    s.push_str("# artm shell integration. Generated per shell; do not edit.\n");
    s.push_str("# Sourced by `bash --noprofile --rcfile`.\n\n");

    // The user's world first, so their PATH, aliases and tooling are present.
    // `|| true`: a broken user rc must degrade this shell, not prevent it.
    if let Some(rc) = p.user_rc {
        s.push_str(&format!(
            "if [[ -r {rc} ]]; then source {rc} || true; fi\n\n",
            rc = sh_quote(&rc.display().to_string())
        ));
    }

    s.push_str(&format!("__ARTM_NONCE={nonce}\n"));
    s.push_str(&format!("__ARTM_DIR={}\n", sh_quote(&dir.to_string())));
    s.push_str(&format!("__ARTM_CTL_PATH={}\n", sh_quote(&ctl.to_string())));
    s.push_str("__ARTM_SEQ=0\n__ARTM_ACTOR=human\n");
    // Keep artm's dispatch lines out of the history the human shares with the
    // agent, and keep the history file out of the way entirely.
    s.push_str("HISTCONTROL=ignorespace\nHISTFILE=\n");
    s.push('\n');

    // One writable fd to the FIFO for the life of the shell. Opening per record
    // would block on a reader for every single line.
    s.push_str("if [[ -z ${__ARTM_READY:-} ]]; then\n");
    s.push_str("  exec {__ARTM_CTL}>\"$__ARTM_CTL_PATH\" && __ARTM_READY=1\n");
    s.push_str("fi\n\n");

    s.push_str(
        "__artm_ctl() { [[ -n ${__ARTM_READY:-} ]] && printf '%s\\n' \"$*\" >&\"$__ARTM_CTL\"; }\n",
    );
    s.push_str("__artm_mark() { printf '\\033]133;%s\\007' \"$1\"; }\n\n");

    // A cheap fingerprint of the exported environment. The point is to tell the
    // agent "something changed under you", not to diff it: counting changes is
    // answerable from one number, and a real diff would cost a blob per prompt.
    s.push_str("__artm_envhash() {\n");
    s.push_str("  local h=0 v val\n");
    // Indirect expansion into a local first: bash cannot nest ${#${!v}}, and
    // the failure is a silent `bad substitution` that leaves the field empty.
    s.push_str("  for v in $(compgen -e); do val=${!v}; h=$(( (h * 31 + ${#v} + ${#val}) % 1000000007 )); done\n");
    s.push_str("  printf '%s' \"$h\"\n");
    s.push_str("}\n\n");

    // Whether the turn left a stopped job behind. Reported rather than deduced
    // from the exit code, because a suspended command and a command that chose
    // to exit 148 are indistinguishable by status alone.
    s.push_str("__artm_flags() { if [[ -n $(jobs -s) ]]; then printf 'stopped'; else printf '%s' -; fi; }\n\n");

    // Background the job the suspend left stopped, and tell artm its identity.
    // `bg` rather than `disown`, so `wait` keeps working: the model's way to
    // collect a detached result is `wait %1`, which is plain bash.
    s.push_str("__artm_bg() {\n");
    s.push_str("  local __j=$1 __p\n");
    s.push_str("  bg %% >/dev/null 2>&1\n");
    s.push_str("  __p=$(jobs -p %%)\n");
    s.push_str("  __artm_ctl \"J $__j ${__p:--} ${__p:--} running\"\n");
    s.push_str("}\n\n");

    // The turn itself. `set --` so a sourced script cannot inherit the caller's
    // positional parameters and silently act on them.
    s.push_str("__artm_turn() {\n");
    s.push_str("  local __s=$1 __e\n");
    s.push_str("  __ARTM_SEQ=$__s\n");
    s.push_str("  __ARTM_ACTOR=agent\n");
    s.push_str("  set --\n");
    s.push_str("  __artm_ctl \"C $__s agent -\"\n");
    s.push_str("  __artm_mark \"C;artm=$__ARTM_NONCE:$__s\"\n");
    s.push_str("  source \"$__ARTM_DIR/turn.$__s.sh\"\n");
    s.push_str("  __e=$?\n");
    s.push_str("  __artm_mark \"D;$__e;artm=$__ARTM_NONCE:$__s\"\n");
    s.push_str("  __artm_ctl \"E $__s $__e $(__artm_flags)\"\n");
    s.push_str("  __ARTM_ACTOR=human\n");
    s.push_str("  return $__e\n");
    s.push_str("}\n\n");

    // The shell's own pid and process group, so artm can tell "the shell is in
    // the foreground" from "a command is" without trusting
    // `PtySupervisor::pid`, which under a sandbox is the sandbox's launcher and
    // not bash. Read from `/proc/$$/stat` with `read` alone, once, at the first
    // prompt -- by then job control has put bash in a group of its own. Field 4
    // after the pid is the pgrp; `(bash)` is one field because bash's comm has
    // no space in it, and a stat that does not look like that reports `-`.
    s.push_str("__artm_self() {\n");
    s.push_str("  local -a __f\n");
    s.push_str("  __ARTM_SELF=\"$$ -\"\n");
    s.push_str("  if read -r -a __f </proc/$$/stat 2>/dev/null && [[ ${__f[1]} == *')' && ${__f[4]} =~ ^[0-9]+$ ]]; then\n");
    s.push_str("    __ARTM_SELF=\"$$ ${__f[4]}\"\n");
    s.push_str("  fi\n");
    s.push_str("}\n\n");

    s.push_str("__artm_prompt() {\n");
    s.push_str("  local __e=$?\n");
    s.push_str("  [[ -n ${__ARTM_SELF:-} ]] || __artm_self\n");
    s.push_str(
        "  __artm_ctl \"A ${__ARTM_SEQ:-0} ${__ARTM_ACTOR:-human} ${PWD@Q} $(__artm_envhash) $__ARTM_SELF\"\n",
    );
    s.push_str("  return $__e\n");
    s.push_str("}\n");
    // An array element, not a string: a user's PROMPT_COMMAND must keep working,
    // and appending to a string breaks when theirs lacks a trailing semicolon.
    s.push_str("if [[ ${PROMPT_COMMAND@a} == *a* ]]; then\n");
    s.push_str("  PROMPT_COMMAND+=(__artm_prompt)\n");
    s.push_str("else\n");
    s.push_str("  PROMPT_COMMAND=(\"${PROMPT_COMMAND:-}\" __artm_prompt)\n");
    s.push_str("fi\n\n");

    // Short and fixed, so its echo is exactly predictable -- but not empty: a
    // human attached to this shell needs to see a prompt.
    s.push_str(&format!(
        "PS1=$'\\033]133;A;artm={nonce}\\007''\\[\\e[2m\\]artm:\\w\\$\\[\\e[0m\\] '$'\\033]133;B\\007'\n"
    ));
    s.push_str("PS2='> '\n\n");

    // artm never pastes a command, but a human attached to this shell might, and
    // the paste guards would land in the capture as literal escape bytes.
    s.push_str("bind 'set enable-bracketed-paste off' 2>/dev/null\n");
    s.push_str("set -m\n\n");

    // Every human command gets framed too, so a turn can be told what happened
    // while it was not driving. The text comes from $BASH_COMMAND rather than
    // from parsing the echo off the screen.
    //
    // This installs LAST, and that ordering is load-bearing: a DEBUG trap set
    // earlier fires for the remainder of this rc file, reporting artm's own
    // `PS1=` and `set -m` lines as commands a human ran.
    s.push_str("__artm_debug_trap() {\n");
    s.push_str("  [[ $__ARTM_ACTOR == human && -n ${BASH_COMMAND:-} ]] || return 0\n");
    s.push_str("  [[ $BASH_COMMAND == __artm_* ]] && return 0\n");
    s.push_str("  __artm_ctl \"C - human ${BASH_COMMAND@Q}\"\n");
    s.push_str("}\n");
    s.push_str("trap __artm_debug_trap DEBUG\n");
    // No explicit `__artm_prompt` call: bash runs PROMPT_COMMAND before the
    // first prompt, so calling it here only emits a duplicate `A` record.

    s
}

/// Single-quote a string for bash, closing and reopening around any quote.
fn sh_quote(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('\'');
    for c in s.chars() {
        if c == '\'' {
            out.push_str("'\\''");
        } else {
            out.push(c);
        }
    }
    out.push('\'');
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const N: &str = "0123456789abcdef0123456789abcdef";

    fn framing() -> Framing {
        Framing::new(ShellNonce::for_test(N))
    }

    #[test]
    fn our_own_marks_parse() {
        let f = framing();
        assert_eq!(f.parse_osc(format!("133;A;artm={N}").as_bytes()), Some(Mark::PromptStart));
        assert_eq!(f.parse_osc(b"133;B"), Some(Mark::PromptEnd));
        assert_eq!(
            f.parse_osc(format!("133;C;artm={N}:7").as_bytes()),
            Some(Mark::OutputStart { seq: TurnSeq(7) })
        );
        assert_eq!(
            f.parse_osc(format!("133;D;0;artm={N}:7").as_bytes()),
            Some(Mark::OutputEnd { seq: TurnSeq(7), exit: 0 })
        );
    }

    #[test]
    fn a_nonzero_exit_survives_the_round_trip() {
        let f = framing();
        assert_eq!(
            f.parse_osc(format!("133;D;148;artm={N}:3").as_bytes()),
            Some(Mark::OutputEnd { seq: TurnSeq(3), exit: 148 })
        );
    }

    #[test]
    fn somebody_elses_shell_integration_is_ignored() {
        // kitty, starship and WezTerm all emit bare OSC 133. Trusting these
        // would corrupt turns on an ordinary developer's machine, so this is
        // the single most important thing the nonce buys.
        let f = framing();
        assert_eq!(f.parse_osc(b"133;A"), None);
        assert_eq!(f.parse_osc(b"133;C"), None);
        assert_eq!(f.parse_osc(b"133;D;0"), None);
        assert_eq!(f.parse_osc(b"133;P;k=i"), None);
    }

    #[test]
    fn a_forged_mark_with_the_wrong_nonce_is_ignored() {
        let f = framing();
        let other = "ffffffffffffffffffffffffffffffff";
        assert_eq!(f.parse_osc(format!("133;A;artm={other}").as_bytes()), None);
        assert_eq!(f.parse_osc(format!("133;D;0;artm={other}:1").as_bytes()), None);
    }

    #[test]
    fn non_133_osc_is_ignored() {
        let f = framing();
        assert_eq!(f.parse_osc(b"0;window title"), None);
        assert_eq!(f.parse_osc(b"52;c;aGk="), None);
    }

    #[test]
    fn malformed_marks_are_ignored_rather_than_guessed_at() {
        let f = framing();
        assert_eq!(f.parse_osc(format!("133;C;artm={N}").as_bytes()), None, "no seq");
        assert_eq!(f.parse_osc(format!("133;C;artm={N}:x").as_bytes()), None, "bad seq");
        assert_eq!(f.parse_osc(format!("133;D;x;artm={N}:1").as_bytes()), None, "bad exit");
        assert_eq!(f.parse_osc(b"133;"), None);
        assert_eq!(f.parse_osc(b""), None);
        assert_eq!(f.parse_osc(&[0xff, 0xfe]), None, "invalid utf-8");
    }

    #[test]
    fn the_nonce_never_appears_in_debug_output() {
        // A nonce in a log ends up in a transcript, and a forged mark stops
        // being an accident.
        let n = ShellNonce::for_test(N);
        let shown = format!("{n:?}");
        assert!(!shown.contains(N), "{shown}");
        assert!(format!("{:?}", framing()).contains("redacted"));
    }

    #[test]
    fn a_generated_nonce_is_32_hex_chars_and_not_constant() {
        let a = ShellNonce::generate().expect("getrandom");
        let b = ShellNonce::generate().expect("getrandom");
        assert_eq!(a.as_str().len(), 32);
        assert!(a.as_str().chars().all(|c| c.is_ascii_hexdigit()));
        assert_ne!(a.as_str(), b.as_str(), "128 bits should not repeat");
    }

    #[test]
    fn the_dispatch_line_is_one_short_line_starting_with_a_space() {
        // The leading space keeps it out of history; being short keeps it under
        // MAX_CANON with room to spare, which is the entire point of not
        // sending the command itself.
        let line = Framing::dispatch_line(TurnSeq(7));
        assert_eq!(line, " __artm_turn 7\n");
        assert!(line.starts_with(' '), "HISTCONTROL=ignorespace needs this");
        assert!(line.len() < 64, "nowhere near the 4096-byte line limit");
        assert_eq!(line.matches('\n').count(), 1, "exactly one line");
    }

    #[test]
    fn quoting_survives_a_single_quote_in_a_path() {
        assert_eq!(sh_quote("/home/u/it's"), r"'/home/u/it'\''s'");
        assert_eq!(sh_quote("/plain"), "'/plain'");
    }

    #[test]
    fn the_rc_sources_the_user_rc_first_and_installs_last() {
        let n = ShellNonce::for_test(N);
        let rc = render_rc(&RcParams {
            nonce: &n,
            artm_dir: Path::new("/run/artm/r1"),
            ctl_path: Path::new("/run/artm/r1/ctl"),
            user_rc: Some(Path::new("/home/u/.bashrc")),
        });
        let user = rc.find(".bashrc").expect("user rc is sourced");
        let ours = rc.find("__artm_turn()").expect("integration is installed");
        let ps1 = rc.find("PS1=").expect("PS1 is set");
        assert!(user < ours, "the user's rc must run before ours");
        assert!(user < ps1, "our PS1 must be set after theirs, or starship wins the race");
    }

    #[test]
    fn the_rc_appends_to_prompt_command_rather_than_replacing_it() {
        let n = ShellNonce::for_test(N);
        let rc = render_rc(&RcParams {
            nonce: &n,
            artm_dir: Path::new("/d"),
            ctl_path: Path::new("/c"),
            user_rc: None,
        });
        assert!(rc.contains("PROMPT_COMMAND+=(__artm_prompt)"), "{rc}");
        assert!(!rc.contains("PROMPT_COMMAND=__artm_prompt"), "never clobber theirs");
    }

    #[test]
    fn the_rc_uses_only_bash_builtins() {
        // The sandbox may have no coreutils. Anything here that needs /usr/bin
        // fails at launch, in a shell with no way to tell you why.
        let n = ShellNonce::for_test(N);
        let rc = render_rc(&RcParams {
            nonce: &n,
            artm_dir: Path::new("/d"),
            ctl_path: Path::new("/c"),
            user_rc: None,
        });
        for forbidden in ["base64", "sed ", "awk ", "date ", "stty ", "/usr/bin", "xxd", "od "] {
            assert!(!rc.contains(forbidden), "rc must not need {forbidden:?}:\n{rc}");
        }
    }

    #[test]
    fn the_debug_trap_installs_last_so_it_does_not_trace_the_rc_itself() {
        // A DEBUG trap set before the end of this file fires for every
        // remaining line of it, reporting artm's own setup as human commands.
        let n = ShellNonce::for_test(N);
        let rc = render_rc(&RcParams {
            nonce: &n,
            artm_dir: Path::new("/d"),
            ctl_path: Path::new("/c"),
            user_rc: None,
        });
        let trap = rc.find("trap __artm_debug_trap DEBUG").expect("trap installed");
        for earlier in ["PS1=", "set -m", "PROMPT_COMMAND", "__artm_turn()"] {
            let at = rc.find(earlier).unwrap_or_else(|| panic!("{earlier} present"));
            assert!(at < trap, "{earlier:?} must be set before the DEBUG trap");
        }
    }

    #[test]
    fn the_env_fingerprint_does_not_nest_parameter_expansions() {
        // `${#${!v}}` is a `bad substitution` in bash, and it fails silently:
        // the field just arrives empty. Real bash caught this; a unit test
        // would not have.
        let n = ShellNonce::for_test(N);
        let rc = render_rc(&RcParams {
            nonce: &n,
            artm_dir: Path::new("/d"),
            ctl_path: Path::new("/c"),
            user_rc: None,
        });
        assert!(!rc.contains("${#${"), "nested expansion in:\n{rc}");
    }

    #[test]
    fn the_rc_keeps_history_out_of_the_way() {
        let n = ShellNonce::for_test(N);
        let rc = render_rc(&RcParams {
            nonce: &n,
            artm_dir: Path::new("/d"),
            ctl_path: Path::new("/c"),
            user_rc: None,
        });
        assert!(rc.contains("HISTCONTROL=ignorespace"));
        assert!(rc.contains("set -m"), "job control is needed to detach");
    }
}
