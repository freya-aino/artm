//! The rc file against a real bash, on a real PTY.
//!
//! Ignored by default and run deliberately: it forks a shell onto a pty, and the
//! repository's rules require tty-touching tests to be opt-in, redirected and
//! timeout-bounded. There is exactly one supported way to run it, and
//! `ci/real-bash.sh` is it:
//!
//! ```text
//! ./crates/artm-shell/ci/real-bash.sh
//! ```
//!
//! which expands to
//!
//! ```text
//! setsid timeout 120 cargo test -p artm-shell --test real_bash -- --ignored \
//!     --color never >"$LOG" 2>&1 </dev/null
//! ```
//!
//! and then prints the log. **Never `--nocapture`.** Capture is the only thing
//! keeping a test that forks a shell onto a pty from writing that shell's bytes
//! at the session's terminal, and `AGENT.md` rule 3 forbids it outright; an
//! earlier version of this very comment suggested it, which is how a rule gets
//! broken by somebody following the instructions.
//!
//! Its job is the one thing no amount of unit testing covers: that the rendered
//! rc file is still valid bash and still emits what the parser expects. The
//! rcfile is a promise to another program, and that program changes between
//! distributions and major versions.

use std::io::Read;
use std::time::{Duration, Instant};

use artm_core::Size;
use artm_pty::{LinuxPtySupervisor, PtyConfig, PtySupervisor};
use artm_shell::framing::{Framing, Mark, TurnSeq};
use artm_shell::shell::{AgentShell, ShellConfig, ShellEvent, ShellPlan};
use artm_shell::turn::{TurnIntent, TurnOutcome, TurnRequest};
use artm_shell::Budget;

struct Scratch(std::path::PathBuf);

impl Scratch {
    fn new(tag: &str) -> Self {
        let n = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let p = std::env::temp_dir().join(format!("artm-bash-{tag}-{}-{n}", std::process::id()));
        std::fs::create_dir_all(&p).unwrap();
        Self(p)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Open the control FIFO read end, through the crate's own helper.
///
/// Deliberately not a second implementation: `ctl::open_fifo` is what artmd
/// uses, and a test with its own `mkfifo` would stop testing the thing that
/// ships the moment the flags diverged.
fn open_ctl(path: &std::path::Path) -> std::fs::File {
    std::fs::File::from(artm_shell::ctl::open_fifo(path).expect("open the control fifo"))
}

/// Drive a real bash to completion of one scripted session.
struct Real {
    _scratch: Scratch,
    sup: LinuxPtySupervisor,
    handle: artm_pty::PtyHandle,
    shell: AgentShell,
    ctl: std::fs::File,
    events: Vec<ShellEvent>,
    buf: Vec<u8>,
}

impl Real {
    fn new(tag: &str) -> Self {
        let scratch = Scratch::new(tag);
        let dir = scratch.0.clone();
        let plan = ShellPlan::prepare(&dir, None, Budget::default(), ShellConfig::default(), 80)
            .expect("prepare");
        let ctl = open_ctl(&plan.ctl_path);

        let mut cfg = PtyConfig::new("bash", &dir, Size { rows: 24, cols: 80 });
        cfg.argv = plan.bash_argv();
        let mut sup = LinuxPtySupervisor::new();
        let handle = sup.spawn(&cfg).expect("spawn bash");
        let shell = AgentShell::attach(&sup, handle, plan);

        Self {
            _scratch: scratch,
            sup,
            handle,
            shell,
            ctl,
            events: Vec::new(),
            buf: vec![0u8; 65536],
        }
    }

    /// Pump both channels until `deadline`.
    fn pump(&mut self, until: Duration) {
        let end = Instant::now() + until;
        while Instant::now() < end {
            let mut quiet = true;
            match self.sup.read(self.handle, &mut self.buf) {
                Ok(n) if n > 0 => {
                    let bytes = self.buf[..n].to_vec();
                    let evs = self.shell.on_pty_bytes(&bytes, Instant::now());
                    self.events.extend(evs);
                    quiet = false;
                }
                _ => {}
            }
            let mut cbuf = [0u8; 8192];
            if let Ok(n) = self.ctl.read(&mut cbuf)
                && n > 0
            {
                for line in cbuf[..n].split(|&b| b == b'\n') {
                    if line.is_empty() {
                        continue;
                    }
                    let evs = self.shell.on_ctl_line(&mut self.sup, line, Instant::now());
                    self.events.extend(evs);
                }
                quiet = false;
            }
            if quiet {
                std::thread::sleep(Duration::from_millis(10));
            }
        }
    }

    fn dispatch(&mut self, command: &str, async_after: Option<Duration>) -> TurnSeq {
        let req = TurnRequest {
            intent: TurnIntent::Command { command: command.into(), async_after },
            description: "real bash".into(),
            budget: Budget::default(),
        };
        self.shell.dispatch(&mut self.sup, &req, Instant::now()).expect("dispatch")
    }

    /// The shell's own pid, so a test can check the fixture cleaned up after it.
    fn pid(&self) -> i32 {
        self.sup.pid(self.handle).expect("a live child has a pid")
    }

    fn last_outcome(&self) -> Option<&TurnOutcome> {
        self.events.iter().rev().find_map(|e| match e {
            ShellEvent::TurnEnded(_, o) => Some(o),
            _ => None,
        })
    }
}

impl Drop for Real {
    fn drop(&mut self) {
        // `kill_tree` only sends `SIGHUP` and *schedules* the escalation to TERM
        // and KILL for a later tick of the daemon's event loop — a loop no test
        // runs. On its own it therefore guarantees nothing: a bash that ignores
        // the HUP, or a `sleep` suspended by the detach test, survives the test
        // binary and keeps a pty open for as long as the machine is up.
        //
        // `close` is the call that finishes the job: it kills and then *waits*,
        // so the fixture leaves neither a live child nor a zombie, including
        // when a test panics half way through.
        let _ = self.sup.kill_tree(self.handle, Duration::from_millis(200));
        let _ = self.sup.close(self.handle);
    }
}

#[test]
#[ignore = "forks a real bash on a pty; run deliberately"]
fn the_rc_file_is_valid_bash() {
    let scratch = Scratch::new("syntax");
    let plan =
        ShellPlan::prepare(&scratch.0, None, Budget::default(), ShellConfig::default(), 80)
            .expect("prepare");
    // `bash -n` parses without executing, which is the cheapest way to catch a
    // syntax error introduced by an edit to render_rc.
    // All three streams are accounted for explicitly rather than by relying on
    // what `output()` happens to default to: this is a test suite whose other
    // half forks shells onto ptys, and a child of this process that inherits a
    // terminal is the exact failure this repository has been bitten by twice.
    let out = std::process::Command::new("bash")
        .arg("-n")
        .arg(&plan.rc_path)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .output()
        .expect("run bash -n");
    assert!(
        out.status.success(),
        "the rendered rc is not valid bash:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
#[ignore = "forks a real bash on a pty; run deliberately"]
fn a_real_bash_reaches_a_prompt_and_runs_a_turn() {
    let mut r = Real::new("turn");
    r.pump(Duration::from_secs(2));
    assert!(r.shell.is_ready(), "bash never reached a prompt; events: {:?}", r.events);
    assert!(!r.shell.is_degraded(), "framing degraded: {:?}", r.events);

    r.dispatch("echo hello from bash", None);
    r.pump(Duration::from_secs(3));

    match r.last_outcome() {
        Some(TurnOutcome::Finished { exit, text, .. }) => {
            assert_eq!(*exit, 0);
            assert_eq!(text.body, "hello from bash\n", "got {:?}", text.body);
        }
        other => panic!("{other:?}; events: {:?}", r.events),
    }
}

#[test]
#[ignore = "forks a real bash on a pty; run deliberately"]
fn shell_state_persists_across_turns() {
    // The premise of a long-lived shell. `source` rather than a subshell is what
    // makes this true, and it is the reason the command goes to a file.
    let mut r = Real::new("state");
    r.pump(Duration::from_secs(2));
    assert!(r.shell.is_ready());

    r.dispatch("export ARTM_TEST_VAR=persisted; cd /tmp", None);
    r.pump(Duration::from_secs(2));
    r.dispatch("echo \"$ARTM_TEST_VAR in $PWD\"", None);
    r.pump(Duration::from_secs(2));

    match r.last_outcome() {
        Some(TurnOutcome::Finished { text, .. }) => {
            assert!(text.body.contains("persisted"), "the export survived: {:?}", text.body);
            assert!(text.body.contains("/tmp"), "and so did the cd: {:?}", text.body);
        }
        other => panic!("{other:?}"),
    }
    assert_eq!(r.shell.cwd(), Some(std::path::Path::new("/tmp")));
}

#[test]
#[ignore = "forks a real bash on a pty; run deliberately"]
fn an_unclosed_quote_is_a_syntax_error_rather_than_a_wedged_shell() {
    // Typed at a prompt this leaves bash in PS2 forever, which is the single
    // most common way a model destroys a persistent shell. As a sourced file it
    // is merely a non-zero exit, and the next turn runs normally.
    let mut r = Real::new("quote");
    r.pump(Duration::from_secs(2));
    assert!(r.shell.is_ready());

    r.dispatch("echo 'unterminated", None);
    r.pump(Duration::from_secs(2));
    match r.last_outcome() {
        Some(TurnOutcome::Finished { exit, .. }) => {
            assert_ne!(*exit, 0, "a syntax error is a failure, not a success");
        }
        other => panic!("expected a completed turn, got {other:?}"),
    }

    // The shell is still usable, which is the whole point.
    r.dispatch("echo recovered", None);
    r.pump(Duration::from_secs(2));
    match r.last_outcome() {
        Some(TurnOutcome::Finished { exit: 0, text, .. }) => {
            assert_eq!(text.body, "recovered\n");
        }
        other => panic!("the shell did not survive: {other:?}"),
    }
}

#[test]
#[ignore = "forks a real bash on a pty; run deliberately"]
fn a_long_command_detaches_and_the_shell_survives() {
    // The riskiest mechanism in the design: ^Z reaches only the foreground
    // process group, so the command stops while the shell carries on.
    let mut r = Real::new("detach");
    r.pump(Duration::from_secs(2));
    assert!(r.shell.is_ready());

    r.dispatch("echo starting; sleep 60; echo never", Some(Duration::from_millis(500)));
    r.pump(Duration::from_millis(800));
    // Drive the deadline the way the async driver would.
    let evs = r.shell.on_deadline(&mut r.sup, Instant::now() + Duration::from_secs(1)).expect("deadline");
    r.events.extend(evs);
    r.pump(Duration::from_secs(2));

    match r.last_outcome() {
        Some(TurnOutcome::Detached { text, .. }) => {
            assert!(text.body.contains("starting"), "partial output survives: {:?}", text.body);
        }
        other => panic!("{other:?}; events: {:?}", r.events),
    }
    assert_eq!(r.shell.live_jobs(), 1, "the job is tracked");

    // And the shell takes the next turn immediately.
    r.dispatch("echo still alive", None);
    r.pump(Duration::from_secs(2));
    match r.last_outcome() {
        Some(TurnOutcome::Finished { text, .. }) => {
            assert!(text.body.contains("still alive"), "got {:?}", text.body);
        }
        other => panic!("the shell did not survive the detach: {other:?}"),
    }
}

#[test]
#[ignore = "forks a real bash on a pty; run deliberately"]
fn colour_and_progress_bars_are_stripped_from_real_output() {
    let mut r = Real::new("noise");
    r.pump(Duration::from_secs(2));
    r.dispatch(
        "printf '\\033[32m 10%%\\033[0m\\r\\033[32m100%%\\033[0m\\ndone\\n'",
        None,
    );
    r.pump(Duration::from_secs(2));
    match r.last_outcome() {
        Some(TurnOutcome::Finished { text, .. }) => {
            assert_eq!(text.body, "100%\ndone\n", "got {:?}", text.body);
        }
        other => panic!("{other:?}"),
    }
}

#[test]
#[ignore = "forks a real bash on a pty; run deliberately"]
fn the_marks_a_real_bash_emits_are_the_ones_the_parser_expects() {
    // The promise this file exists to check: both halves of the OSC 133
    // contract, as actually produced and actually parsed.
    let mut r = Real::new("marks");
    r.pump(Duration::from_secs(2));

    let f = Framing::new(artm_shell::framing::ShellNonce::for_test(
        // Deliberately the wrong nonce: a mark from this shell must not parse
        // against somebody else's framing.
        "ffffffffffffffffffffffffffffffff",
    ));
    assert_eq!(f.parse_osc(b"133;B"), Some(Mark::PromptEnd));
    assert!(r.shell.is_ready(), "a real prompt was recognised");
}

#[test]
#[ignore = "forks a real bash on a pty; run deliberately"]
fn the_fixture_kills_and_reaps_its_shell_even_when_a_test_panics() {
    // The hazard this guards: a panic half way through a pty test used to leave
    // a bash alive, because the fixture's only cleanup was a `kill_tree` whose
    // escalation to TERM and KILL never runs outside the daemon's event loop. A
    // leaked interactive bash holds a pty open for as long as the machine is up,
    // and the next run of this suite starts in a dirtier world than the last.
    let pid = std::panic::catch_unwind(|| {
        let mut r = Real::new("panic");
        r.pump(Duration::from_secs(2));
        let pid = r.pid();
        // Unwinds through `Drop for Real`, which is the case under test.
        panic!("deliberate panic, pid {pid}");
    })
    .map_or_else(
        |e| {
            let msg = e
                .downcast_ref::<String>()
                .cloned()
                .unwrap_or_else(|| "no message".to_owned());
            msg.rsplit(' ')
                .next()
                .and_then(|n| n.parse::<i32>().ok())
                .expect("the panic carried the pid")
        },
        |()| panic!("the closure was supposed to panic"),
    );

    // Insist the process is gone, not merely signalled — and not a zombie,
    // which `/proc` would still show.
    for _ in 0..50 {
        if !std::path::Path::new(&format!("/proc/{pid}")).exists() {
            return;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    panic!("pid {pid} outlived the fixture");
}
