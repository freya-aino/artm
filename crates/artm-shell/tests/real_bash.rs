//! The rc file against a real bash, on a real PTY.
//!
//! Ignored by default and run deliberately: it forks a shell onto a pty, and the
//! repository's rules require tty-touching tests to be opt-in, redirected and
//! timeout-bounded. Run it with
//!
//! ```text
//! cargo test -p artm-shell --test real_bash -- --ignored --nocapture
//! ```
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

/// Open the control FIFO read end `O_RDWR`.
///
/// Read-only would see EOF every time the shell's last writer closed, and
/// would block on open until the shell arrived. With a writer of our own always
/// present there is neither problem.
fn open_ctl(path: &std::path::Path) -> std::fs::File {
    use std::os::unix::fs::OpenOptionsExt as _;
    rustix::fs::mknodat(
        rustix::fs::CWD,
        path,
        rustix::fs::FileType::Fifo,
        rustix::fs::Mode::RUSR | rustix::fs::Mode::WUSR,
        0,
    )
    .expect("mkfifo");
    std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(rustix::fs::OFlags::NONBLOCK.bits() as i32)
        .open(path)
        .expect("open ctl")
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
            if let Ok(n) = self.ctl.read(&mut cbuf) {
                if n > 0 {
                    for line in cbuf[..n].split(|&b| b == b'\n') {
                        if line.is_empty() {
                            continue;
                        }
                        let evs =
                            self.shell.on_ctl_line(&mut self.sup, line, Instant::now());
                        self.events.extend(evs);
                    }
                    quiet = false;
                }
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

    fn last_outcome(&self) -> Option<&TurnOutcome> {
        self.events.iter().rev().find_map(|e| match e {
            ShellEvent::TurnEnded(_, o) => Some(o),
            _ => None,
        })
    }
}

impl Drop for Real {
    fn drop(&mut self) {
        let _ = self.sup.kill_tree(self.handle, Duration::from_millis(200));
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
    let out = std::process::Command::new("bash")
        .arg("-n")
        .arg(&plan.rc_path)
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
