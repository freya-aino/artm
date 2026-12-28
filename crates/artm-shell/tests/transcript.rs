//! The turn harness driven end to end, with no bash and no runtime.
//!
//! `FakeShell` plays the part of the shell: it reads what artm actually wrote
//! into `MockSupervisor` and answers with the bytes and control records a real
//! bash produces. That makes this a test of the *protocol* between artm and its
//! rc file, which is the part that can drift silently — the rc file is a promise
//! to another program, and nothing else checks that both halves still agree.
//!
//! Every scenario is replayed at several chunk sizes. Chunk boundaries are
//! arbitrary in production (the daemon reads whatever the kernel has), and a
//! mark split across two reads is the classic way framing breaks.

use std::path::PathBuf;
use std::time::{Duration, Instant};

use artm_core::{ClientId, Confidence, Key};
use artm_pty::{MockSupervisor, PtyConfig, PtyHandle, PtySupervisor};
use artm_shell::Budget;
use artm_shell::capture::TextSource;
use artm_shell::framing::{ShellNonce, TurnSeq};
use artm_shell::shell::{AgentShell, ShellConfig, ShellEvent, ShellPlan};
use artm_shell::turn::{TurnIntent, TurnOutcome, TurnRequest};

const NONCE: &str = "0123456789abcdef0123456789abcdef";

/// What the fake shell should do with the next turn it is asked to run.
#[derive(Debug, Clone)]
enum Behaviour {
    /// Print this, then exit with that status.
    Output { text: String, exit: i32 },
    /// Never finish on its own. Only a suspend or an interrupt ends it.
    Hang,
    /// Print this, then vanish without an end record: the framing-loss case.
    NoEndRecord { text: String },
    /// Run, but emit no in-band marks at all, as if something owns PS1.
    NoMarks { text: String, exit: i32 },
}

/// A scratch directory removed on drop.
struct Scratch(PathBuf);

impl Scratch {
    fn new(tag: &str) -> Self {
        let n = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let p = std::env::temp_dir().join(format!("artm-tr-{tag}-{}-{n}", std::process::id()));
        std::fs::create_dir_all(&p).expect("scratch dir");
        Self(p)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// artm, a fake shell, and the wire between them.
struct Harness {
    _scratch: Scratch,
    sup: MockSupervisor,
    handle: PtyHandle,
    shell: AgentShell,
    /// How far through `MockSupervisor::written` the fake shell has read.
    consumed: usize,
    behaviours: Vec<Behaviour>,
    /// The behaviour of the turn currently running, if any.
    running: Option<(TurnSeq, Behaviour)>,
    chunk: usize,
    events: Vec<ShellEvent>,
    cwd: PathBuf,
    now: Instant,
    /// What the rc reports as bash's `$$` and process group on each prompt
    /// record. `None` plays an older rc that reported neither.
    self_ids: Option<(i32, i32)>,
}

impl Harness {
    fn new(tag: &str, chunk: usize) -> Self {
        Self::with_config(tag, chunk, ShellConfig::default())
    }

    fn with_config(tag: &str, chunk: usize, config: ShellConfig) -> Self {
        let scratch = Scratch::new(tag);
        let dir = scratch.0.clone();
        let mut sup = MockSupervisor::new();
        let handle = sup
            .spawn(&PtyConfig::new("bash", &dir, artm_core::Size { rows: 24, cols: 80 }))
            .expect("spawn");

        let plan = ShellPlan {
            dir: dir.clone(),
            ctl_path: dir.join("ctl"),
            rc_path: dir.join("rc"),
            budget: Budget::default(),
            config,
            nonce: ShellNonce::for_test(NONCE),
            cols: 80,
        };
        let shell = AgentShell::attach(&sup, handle, plan);
        Self {
            _scratch: scratch,
            sup,
            handle,
            shell,
            consumed: 0,
            behaviours: Vec::new(),
            running: None,
            chunk,
            events: Vec::new(),
            cwd: dir,
            now: Instant::now(),
            self_ids: None,
        }
    }

    fn expect(&mut self, b: Behaviour) {
        self.behaviours.push(b);
    }

    /// Feed PTY bytes the way the daemon does: in chunks of whatever size.
    fn pty(&mut self, bytes: &[u8]) {
        for c in bytes.chunks(self.chunk.max(1)) {
            let evs = self.shell.on_pty_bytes(c, self.now);
            self.events.extend(evs);
        }
    }

    fn ctl(&mut self, line: &str) {
        let evs = self.shell.on_ctl_line(&mut self.sup, line.as_bytes(), self.now);
        self.events.extend(evs);
    }

    /// The shell draws a prompt: a control record plus the in-band marks.
    fn prompt(&mut self, seq: u64, with_marks: bool) {
        if with_marks {
            self.pty(format!("\x1b]133;A;artm={NONCE}\x07artm:~$ \x1b]133;B\x07").as_bytes());
        } else {
            self.pty(b"$ ");
        }
        let cwd = self.cwd.display().to_string();
        let ids = self.self_ids.map_or_else(String::new, |(p, g)| format!(" {p} {g}"));
        self.ctl(&format!("A {seq} human '{cwd}' 12345{ids}"));
    }

    /// Bring the shell up to its first prompt.
    fn start(&mut self) {
        self.prompt(0, true);
        assert!(self.shell.is_ready(), "the first prompt makes the shell ready");
    }

    fn dispatch(&mut self, command: &str, async_after: Option<Duration>) -> TurnSeq {
        let req = TurnRequest {
            intent: TurnIntent::Command { command: command.into(), async_after },
            description: "a turn".into(),
            budget: Budget::default(),
        };
        let seq = self.shell.dispatch(&mut self.sup, &req, self.now).expect("dispatch");
        let evs = self.shell_events();
        self.events.extend(evs);
        seq
    }

    fn shell_events(&mut self) -> Vec<ShellEvent> {
        // Events queued by dispatch surface on the next input call; draining
        // through a zero-length feed keeps the test's view complete.
        self.shell.on_pty_bytes(b"", self.now)
    }

    /// Read what artm wrote and respond as bash would.
    fn step(&mut self) -> bool {
        let written = self.sup.written(self.handle).unwrap_or_default().to_vec();
        if self.consumed >= written.len() {
            return false;
        }
        let fresh = written[self.consumed..].to_vec();
        self.consumed = written.len();

        let mut acted = false;
        for piece in split_input(&fresh) {
            match piece {
                Input::Turn(seq) => {
                    let b = if self.behaviours.is_empty() {
                        Behaviour::Output { text: String::new(), exit: 0 }
                    } else {
                        self.behaviours.remove(0)
                    };
                    // bash echoes the line it read, before the turn's own marks.
                    // This byte range must not end up in the turn's text.
                    self.pty(format!(" __artm_turn {seq}\n").as_bytes());
                    self.ctl(&format!("C {seq} agent -"));
                    self.run_behaviour(seq, b);
                    acted = true;
                }
                Input::Background(job) => {
                    self.ctl(&format!("J {job} 4242 4243 running"));
                    self.prompt(0, true);
                    acted = true;
                }
                Input::Suspend => {
                    if let Some((seq, _)) = self.running.take() {
                        // ^Z reaches the foreground group only: the command
                        // stops, the shell carries on and draws a prompt.
                        self.pty(format!("\x1b]133;D;0;artm={NONCE}:{seq}\x07").as_bytes());
                        self.ctl(&format!("E {seq} 0 stopped"));
                    }
                    acted = true;
                }
                Input::Interrupt => {
                    if let Some((seq, _)) = self.running.take() {
                        self.pty(format!("^C\x1b]133;D;130;artm={NONCE}:{seq}\x07").as_bytes());
                        self.ctl(&format!("E {seq} 130 -"));
                        self.prompt(seq.0, true);
                    }
                    acted = true;
                }
                Input::Other(_) => {}
            }
        }
        acted
    }

    /// Run a dispatched turn to its end record and stop there, before bash
    /// draws the prompt that follows it.
    fn step_without_prompt(&mut self, seq: TurnSeq) {
        let written = self.sup.written(self.handle).unwrap_or_default().to_vec();
        self.consumed = written.len();
        self.pty(format!(" __artm_turn {seq}\n").as_bytes());
        self.ctl(&format!("C {seq} agent -"));
        self.pty(format!("\x1b]133;C;artm={NONCE}:{seq}\x07").as_bytes());
        self.pty(b"/tmp\n");
        self.pty(format!("\x1b]133;D;0;artm={NONCE}:{seq}\x07").as_bytes());
        self.ctl(&format!("E {seq} 0 -"));
    }

    fn run_behaviour(&mut self, seq: TurnSeq, b: Behaviour) {
        match b {
            Behaviour::Output { text, exit } => {
                self.pty(format!("\x1b]133;C;artm={NONCE}:{seq}\x07").as_bytes());
                self.pty(text.as_bytes());
                self.pty(format!("\x1b]133;D;{exit};artm={NONCE}:{seq}\x07").as_bytes());
                self.ctl(&format!("E {seq} {exit} -"));
                self.prompt(seq.0, true);
            }
            Behaviour::Hang => {
                self.pty(format!("\x1b]133;C;artm={NONCE}:{seq}\x07").as_bytes());
                self.pty(b"starting\n");
                self.running = Some((seq, Behaviour::Hang));
            }
            Behaviour::NoEndRecord { text } => {
                self.pty(format!("\x1b]133;C;artm={NONCE}:{seq}\x07").as_bytes());
                self.pty(text.as_bytes());
                // No D mark, no E record -- just a prompt, as if the integration
                // was clobbered mid-turn.
                self.prompt(seq.0, true);
            }
            Behaviour::NoMarks { text, exit } => {
                self.pty(text.as_bytes());
                self.ctl(&format!("E {seq} {exit} -"));
                self.prompt(seq.0, true);
            }
        }
    }

    /// Pump until nothing more happens.
    fn run(&mut self) {
        for _ in 0..64 {
            if !self.step() {
                return;
            }
        }
        panic!("the harness did not settle");
    }

    fn advance(&mut self, d: Duration) {
        self.now += d;
        let evs = self.shell.on_deadline(&mut self.sup, self.now).expect("deadline");
        self.events.extend(evs);
    }

    fn outcomes(&self) -> Vec<&TurnOutcome> {
        self.events
            .iter()
            .filter_map(|e| match e {
                ShellEvent::TurnEnded(_, o) => Some(o),
                _ => None,
            })
            .collect()
    }

    fn last_outcome(&self) -> &TurnOutcome {
        self.outcomes().last().copied().expect("a turn ended")
    }

    fn text(&self) -> String {
        self.last_outcome().text().expect("text").body.clone()
    }

    fn has_event(&self, pred: impl Fn(&ShellEvent) -> bool) -> bool {
        self.events.iter().any(pred)
    }
}

/// What artm typed at the shell.
#[derive(Debug, PartialEq, Eq)]
enum Input {
    Turn(TurnSeq),
    Background(u64),
    Suspend,
    Interrupt,
    Other(Vec<u8>),
}

/// Parse artm's writes the way bash's line discipline would.
fn split_input(bytes: &[u8]) -> Vec<Input> {
    let mut out = Vec::new();
    let mut line = Vec::new();
    for &b in bytes {
        match b {
            0x1a => out.push(Input::Suspend),
            0x03 => out.push(Input::Interrupt),
            b'\n' => {
                let s = String::from_utf8_lossy(&line).trim().to_owned();
                if let Some(n) = s.strip_prefix("__artm_turn ") {
                    out.push(Input::Turn(TurnSeq(n.trim().parse().unwrap_or(0))));
                } else if let Some(n) = s.strip_prefix("__artm_bg ") {
                    out.push(Input::Background(n.trim().parse().unwrap_or(0)));
                } else if !s.is_empty() {
                    out.push(Input::Other(line.clone()));
                }
                line.clear();
            }
            other => line.push(other),
        }
    }
    out
}

/// Chunk sizes to replay every scenario at. 1 is the pathological case where
/// every escape sequence is split at every byte.
const CHUNKS: &[usize] = &[1, 3, 7, 64, 4096];

// ------------------------------------------------------------------- tests

#[test]
fn a_turns_output_reaches_the_model_and_nothing_else_does() {
    for &c in CHUNKS {
        let mut h = Harness::new("basic", c);
        h.start();
        h.expect(Behaviour::Output { text: "hello\n".into(), exit: 0 });
        h.dispatch("echo hello", None);
        h.run();

        assert_eq!(h.text(), "hello\n", "chunk {c}");
        // The echo of artm's own dispatch line, the prompt, and the marks all
        // fall outside the fence. If any of them leak in, every turn pays for
        // it in context forever.
        assert!(!h.text().contains("__artm_turn"), "chunk {c}: {:?}", h.text());
        assert!(!h.text().contains("artm:~$"), "chunk {c}");
        assert!(!h.text().contains("133"), "chunk {c}");
    }
}

#[test]
fn artm_types_exactly_one_short_line_per_turn() {
    // The command itself never crosses the PTY. This is what makes a 6 KB
    // command, an unclosed quote and a heredoc all unremarkable.
    let mut h = Harness::new("one-line", 64);
    h.start();
    let long = format!("echo '{}'", "x".repeat(8192));
    h.expect(Behaviour::Output { text: "ok\n".into(), exit: 0 });
    h.dispatch(&long, None);

    let written = h.sup.written(h.handle).unwrap_or_default();
    assert_eq!(written, b" __artm_turn 1\n", "artm wrote {:?}", String::from_utf8_lossy(written));
    assert!(written.len() < 4096, "nowhere near the canonical line limit");

    // The command went to a file instead.
    let script = h.cwd.join("turn.1.sh");
    assert_eq!(std::fs::read_to_string(script).expect("script written"), long);
}

#[test]
fn the_exit_status_comes_from_the_control_channel() {
    for &c in CHUNKS {
        let mut h = Harness::new("exit", c);
        h.start();
        h.expect(Behaviour::Output { text: "boom\n".into(), exit: 2 });
        h.dispatch("false", None);
        h.run();
        match h.last_outcome() {
            TurnOutcome::Finished { exit, text, .. } => {
                assert_eq!(*exit, 2, "chunk {c}");
                assert_eq!(text.confidence, Confidence::Certain, "read, not inferred");
                assert_eq!(text.source, TextSource::Captured);
            }
            other => panic!("chunk {c}: {other:?}"),
        }
    }
}

#[test]
fn several_turns_run_in_sequence_in_the_same_shell() {
    let mut h = Harness::new("sequence", 7);
    h.start();
    for i in 0..3 {
        h.expect(Behaviour::Output { text: format!("out {i}\n"), exit: 0 });
        h.dispatch(&format!("echo out {i}"), None);
        h.run();
    }
    let outs = h.outcomes();
    assert_eq!(outs.len(), 3);
    for (i, o) in outs.iter().enumerate() {
        assert_eq!(o.text().unwrap().body, format!("out {i}\n"));
    }
}

#[test]
fn colour_and_a_progress_bar_cost_almost_no_context() {
    let mut h = Harness::new("noise", 5);
    h.start();
    h.expect(Behaviour::Output {
        text: "\x1b[32m  0%\x1b[0m\r\x1b[32m 50%\x1b[0m\r\x1b[32m100%\x1b[0m\ndone\n".into(),
        exit: 0,
    });
    h.dispatch("build", None);
    h.run();
    // A thousand redraws of one line is the commonest shape of wasted context.
    assert_eq!(h.text(), "100%\ndone\n");
}

#[test]
fn a_command_that_outlives_its_timeout_detaches_and_the_shell_stays_usable() {
    for &c in CHUNKS {
        let mut h = Harness::new("detach", c);
        h.start();
        h.expect(Behaviour::Hang);
        h.dispatch("sleep 300", Some(Duration::from_secs(5)));
        h.run();

        // Nothing is due yet.
        assert!(h.outcomes().is_empty(), "chunk {c}");

        h.advance(Duration::from_secs(6));
        h.run();

        match h.last_outcome() {
            TurnOutcome::Detached { job, text, .. } => {
                assert_eq!(job.0, 1, "chunk {c}");
                assert!(text.body.contains("starting"), "partial output survives: {:?}", text.body);
            }
            other => panic!("chunk {c}: {other:?}"),
        }
        // artm suspended the foreground group, never the shell.
        let written = h.sup.written(h.handle).unwrap_or_default();
        assert!(written.contains(&0x1a), "chunk {c}: ^Z was sent");
        assert!(
            h.sup.signals(h.handle).unwrap_or_default().is_empty(),
            "chunk {c}: the shell itself was never signalled"
        );
        // And the job's identity arrived.
        assert!(h.has_event(|e| matches!(e, ShellEvent::JobDetached { .. })), "chunk {c}");
        assert_eq!(h.shell.live_jobs(), 1);

        // The whole point: the next turn goes straight through.
        h.expect(Behaviour::Output { text: "still works\n".into(), exit: 0 });
        h.dispatch("echo still works", None);
        h.run();
        assert_eq!(h.text(), "still works\n", "chunk {c}");
    }
}

#[test]
fn a_live_job_is_mentioned_on_every_later_turn() {
    // A job that never finishes must stay visible, not be forgotten after the
    // turn that spawned it.
    let mut h = Harness::new("preamble", 64);
    h.start();
    h.expect(Behaviour::Hang);
    h.dispatch("sleep 300", Some(Duration::from_secs(1)));
    h.run();
    h.advance(Duration::from_secs(2));
    h.run();

    let p = h.shell.jobs_preamble(h.now);
    assert!(p.contains("job 1"), "{p}");
    assert!(p.contains("running"), "{p}");
}

#[test]
fn a_turn_running_alongside_a_live_job_says_its_text_may_be_contaminated() {
    // One PTY is one byte stream. Once a detached job keeps writing to it, its
    // output cannot be told apart from the next turn's -- so the model is told,
    // because it cannot be fixed.
    let mut h = Harness::new("contaminate", 64);
    h.start();
    h.expect(Behaviour::Hang);
    h.dispatch("sleep 300", Some(Duration::from_secs(1)));
    h.run();
    h.advance(Duration::from_secs(2));
    h.run();

    h.expect(Behaviour::Output { text: "mine\n".into(), exit: 0 });
    h.dispatch("echo mine", None);
    h.run();

    let t = h.last_outcome().text().unwrap();
    assert_eq!(t.contaminated_by.len(), 1, "the live job is named");
}

/// A shell whose pids are host pids, whose rc reports `$$` = `SHELL`, and
/// whose one detached job (`J n 4242 4243`) is a real child of it.
const SHELL: i32 = 777;

fn host_harness(tag: &str, confirm_job: bool) -> Harness {
    let mut h = Harness::with_config(
        tag,
        64,
        ShellConfig {
            jobs: artm_shell::JobPolicy { max_detached: 4, max_lifetime: Duration::from_secs(60) },
            host_pids: true,
            ..ShellConfig::default()
        },
    );
    h.self_ids = Some((SHELL, SHELL));
    if confirm_job {
        h.sup.add_job(4243, 4242, SHELL);
    }
    h.start();
    h
}

fn detach_one(h: &mut Harness) {
    h.expect(Behaviour::Hang);
    h.dispatch("sleep 9999", Some(Duration::from_secs(1)));
    h.run();
    h.advance(Duration::from_secs(2));
    h.run();
    assert_eq!(h.shell.live_jobs(), 1);
}

fn finished_with(h: &Harness) -> Vec<artm_shell::JobOutcome> {
    h.events
        .iter()
        .filter_map(|e| match e {
            ShellEvent::JobFinished(_, o) => Some(o.clone()),
            _ => None,
        })
        .collect()
}

#[test]
fn a_detached_job_that_outlives_the_policy_is_killed_and_the_rule_is_named() {
    let mut h = host_harness("policy", true);
    detach_one(&mut h);
    assert!(h.shell.job_fd(artm_shell::JobId(1)).is_some(), "confirmed at detach");

    h.advance(Duration::from_secs(120));
    assert_eq!(h.shell.live_jobs(), 0, "the ceiling bit");
    let killed = h.events.iter().any(|e| {
        matches!(
            e,
            ShellEvent::JobFinished(_, artm_shell::JobOutcome::KilledByPolicy { rule })
                if rule.contains("detached_max_ms")
        )
    });
    assert!(killed, "a kill you can argue with: {:?}", h.events);
    // Targeted at the job's group, not the shell.
    let pg = h.sup.pgrp_signals(h.handle).unwrap_or_default();
    assert_eq!(pg.len(), 1, "{pg:?}");
    assert_eq!(pg[0].0, 4242, "the job's pgid, not the shell's");
    assert!(h.shell.job_fd(artm_shell::JobId(1)).is_none(), "and the pidfd is let go");
}

#[test]
fn a_job_whose_leader_already_exited_is_abandoned_and_its_group_number_is_not_signalled() {
    // The leader exited and was reaped: its pid -- and so the group id equal to
    // it -- is free to belong to anybody now.
    let mut h = host_harness("exited", true);
    detach_one(&mut h);
    h.sup.end_job(4243);

    h.advance(Duration::from_secs(120));
    assert_eq!(h.shell.live_jobs(), 0);
    assert!(h.sup.pgrp_signals(h.handle).unwrap_or_default().is_empty(), "nothing signalled");
    assert!(
        matches!(finished_with(&h)[..], [artm_shell::JobOutcome::Abandoned { .. }]),
        "never reported as a kill artm did not make: {:?}",
        h.events
    );
}

#[test]
fn a_job_that_is_not_the_shells_child_is_never_confirmed_or_signalled() {
    // The J record names pid 4243, but the process with that pid is in another
    // group or has another parent: a recycled pid.
    let mut h = host_harness("recycled", false);
    h.sup.add_job(4243, 4242, SHELL + 1);
    detach_one(&mut h);
    assert!(h.shell.job_fd(artm_shell::JobId(1)).is_none());

    h.advance(Duration::from_secs(120));
    assert!(h.sup.pgrp_signals(h.handle).unwrap_or_default().is_empty());
    assert!(matches!(finished_with(&h)[..], [artm_shell::JobOutcome::Abandoned { .. }]));
}

#[test]
fn under_an_isolated_pid_namespace_no_job_is_watched_or_signalled_by_pid() {
    // The default: the shell's pids are not host pids. 4242 and 4243 are
    // numbers in the sandbox's own numbering, and the same numbers on the host
    // are somebody else.
    let mut h = Harness::with_config(
        "isolated",
        64,
        ShellConfig {
            jobs: artm_shell::JobPolicy { max_detached: 4, max_lifetime: Duration::from_secs(60) },
            ..ShellConfig::default()
        },
    );
    assert!(!ShellConfig::default().host_pids, "the safe reading is the default");
    h.self_ids = Some((2, 2));
    h.sup.add_job(4243, 4242, 2);
    h.start();
    detach_one(&mut h);

    let detached = h.events.iter().find_map(|e| match e {
        ShellEvent::JobDetached { pgid, leader, .. } => Some((*pgid, *leader)),
        _ => None,
    });
    assert_eq!(detached, Some((None, None)), "no namespace-local pid leaves the core");
    assert!(h.shell.job_fd(artm_shell::JobId(1)).is_none());

    h.advance(Duration::from_secs(120));
    assert_eq!(h.shell.live_jobs(), 0, "the ceiling still ends artm's tracking");
    assert!(h.sup.pgrp_signals(h.handle).unwrap_or_default().is_empty());
    assert!(matches!(finished_with(&h)[..], [artm_shell::JobOutcome::Abandoned { .. }]));
}

#[test]
fn the_shells_own_group_comes_from_the_rc_and_not_from_the_supervisors_pid() {
    // Under a sandbox the supervisor's pid is the launcher's (here 1000-ish),
    // and bash is 777. A builtin loop leaves bash itself in the foreground; the
    // ladder must never signal that group, and must not error out of the
    // driver either -- it runs to its end and reports the shell broken.
    let mut h = host_harness("selfpgrp", false);
    assert_ne!(h.sup.pid(h.handle), Some(SHELL));
    assert_eq!(h.shell.shell_pgrp(), Some(SHELL));

    h.expect(Behaviour::Hang);
    h.dispatch("while :; do :; done", None);
    h.run();
    h.sup.set_foreground_pgrp(h.handle, SHELL);

    let refused = h.shell.interrupt(&mut h.sup, artm_shell::InterruptLevel::Term);
    assert!(matches!(refused, Err(artm_core::Error::Refused(_))), "{refused:?}");

    // ^C, then ^\, then the two signal rungs -- both skipped -- then broken.
    h.shell.interrupt(&mut h.sup, artm_shell::InterruptLevel::Int).expect("^C is a keystroke");
    for _ in 0..6 {
        h.advance(Duration::from_secs(5));
    }
    assert!(h.sup.pgrp_signals(h.handle).unwrap_or_default().is_empty(), "bash never signalled");
    assert!(h.has_event(|e| matches!(e, ShellEvent::Broken { .. })), "{:?}", h.events);
}

#[test]
fn the_shell_in_the_foreground_is_not_a_command_blocked_on_input() {
    // `check_stdin_block` compares against the shell's group as reported, not
    // the supervisor's pid, which would call bash's own idle a blocked read.
    let mut h = host_harness("selfstdin", false);
    h.expect(Behaviour::Hang);
    h.dispatch("something", None);
    h.run();
    h.sup.set_foreground_pgrp(h.handle, SHELL);
    h.advance(Duration::from_secs(30));
    assert!(!h.has_event(|e| matches!(e, ShellEvent::AwaitingStdin { .. })), "{:?}", h.events);
}

#[test]
fn a_turn_whose_end_mark_never_arrived_is_not_reported_certain() {
    // The control channel says the turn ended, but the in-band end mark was
    // swallowed -- by an unterminated escape, say -- and so may whatever came
    // with it.
    let mut h = Harness::new("nodmark", 64);
    h.start();
    h.expect(Behaviour::Hang);
    let seq = h.dispatch("printf 'x'", None);
    h.run();
    h.running = None;
    h.ctl(&format!("E {seq} 0 -"));
    match h.last_outcome() {
        TurnOutcome::Finished { exit, text, .. } => {
            assert_eq!(*exit, 0);
            assert_ne!(text.confidence, Confidence::Certain);
        }
        other => panic!("{other:?}"),
    }
}

#[test]
fn a_turn_with_no_end_record_reports_lost_framing_rather_than_a_status() {
    for &c in CHUNKS {
        let mut h = Harness::new("lost", c);
        h.start();
        h.expect(Behaviour::NoEndRecord { text: "partial output\n".into() });
        h.dispatch("something", None);
        h.run();

        match h.last_outcome() {
            TurnOutcome::FramingLost { reason, text } => {
                assert!(reason.contains("without an end record"), "chunk {c}: {reason}");
                // What was captured is still worth having.
                assert!(text.body.contains("partial output"), "chunk {c}");
                assert_eq!(text.confidence, Confidence::Low, "chunk {c}");
            }
            other => panic!("chunk {c}: inventing a status is worse: {other:?}"),
        }
    }
}

#[test]
fn a_turn_with_no_marks_completes_at_low_confidence_and_says_why() {
    // The commonest field failure: direnv, starship or conda has taken over
    // PS1, so the in-band marks never arrive. The control channel still works,
    // so turns still complete -- but artm says it is no longer sure.
    let mut h = Harness::new("nomarks", 11);
    h.start();
    h.expect(Behaviour::NoMarks { text: "ran anyway\n".into(), exit: 0 });
    h.dispatch("echo ran anyway", None);
    h.run();

    assert!(h.shell.is_degraded(), "the watchdog fired");
    assert!(
        h.has_event(|e| matches!(e, ShellEvent::FramingDegraded { .. })),
        "and it is reported, not silent"
    );
    let t = h.last_outcome().text().unwrap();
    assert_eq!(t.confidence, Confidence::Low);
}

#[test]
fn repeated_prompts_without_marks_degrade_the_framing() {
    let mut h = Harness::new("watchdog", 64);
    h.start();
    assert!(!h.shell.is_degraded(), "one prompt is not evidence");
    for i in 0..3 {
        h.prompt(i, false);
    }
    assert!(h.shell.is_degraded(), "three in a row is");
}

#[test]
fn an_unreadable_control_record_degrades_rather_than_crashing() {
    let mut h = Harness::new("badctl", 64);
    h.start();
    h.ctl("Z nonsense");
    assert!(h.shell.is_degraded());
}

#[test]
fn a_dispatch_is_refused_when_the_shell_is_not_at_a_prompt() {
    // Typing a turn into a full-screen program, or into a half-finished line,
    // is how a shell gets wedged.
    let mut h = Harness::new("notprompt", 64);
    h.start();
    h.expect(Behaviour::Hang);
    h.dispatch("sleep 300", None);
    h.run();

    let req = TurnRequest {
        intent: TurnIntent::Command { command: "echo nope".into(), async_after: None },
        description: "second".into(),
        budget: Budget::default(),
    };
    let err = h.shell.dispatch(&mut h.sup, &req, h.now).expect_err("refused");
    assert!(err.to_string().contains("refused"), "{err}");
}

#[test]
fn a_question_never_touches_the_shell() {
    // This is what makes a question cheap, and why Blocked is its own state:
    // there is no PTY interaction to interleave with a human.
    let mut h = Harness::new("question", 64);
    h.start();
    let before = h.sup.written(h.handle).unwrap_or_default().len();

    let req = TurnRequest {
        intent: TurnIntent::Question { text: "which database?".into(), options: Vec::new() },
        description: "asking".into(),
        budget: Budget::default(),
    };
    assert!(h.shell.dispatch(&mut h.sup, &req, h.now).is_err(), "not a shell turn");
    h.shell.block();
    assert_eq!(h.shell.holder().to_string(), "waiting on you");
    assert_eq!(
        h.sup.written(h.handle).unwrap_or_default().len(),
        before,
        "not one byte was written"
    );
    // And the shell is still free, so you can poke around while it waits.
    assert!(h.shell.holder().agent_may_dispatch());
}

#[test]
fn a_human_holds_the_shell_and_the_agent_is_refused_meanwhile() {
    let mut h = Harness::new("lease", 64);
    h.start();
    let me = ClientId::from_parts(1, 1);
    h.shell.acquire_human(me, h.now).expect("acquire");

    let req = TurnRequest {
        intent: TurnIntent::Command { command: "echo nope".into(), async_after: None },
        description: "x".into(),
        budget: Budget::default(),
    };
    let err = h.shell.dispatch(&mut h.sup, &req, h.now).expect_err("refused");
    assert!(err.to_string().contains("held by"), "{err}");

    // A keystroke from somebody who does not hold it is refused, not merged.
    let other = ClientId::from_parts(2, 1);
    assert!(h.shell.human_input(&mut h.sup, other, b"rm -rf /\n").is_err());
    h.shell.human_input(&mut h.sup, me, b"pwd\n").expect("the holder may type");
}

#[test]
fn releasing_the_shell_tells_the_agent_what_moved_under_it() {
    let mut h = Harness::new("interlude", 64);
    h.start();
    let me = ClientId::from_parts(1, 1);
    h.shell.acquire_human(me, h.now).expect("acquire");

    // The human runs something, and it changes the working directory.
    h.ctl("C - human 'cd sub && git stash'");
    h.cwd = h.cwd.join("sub");
    h.prompt(0, true);

    h.now += Duration::from_secs(12);
    let i = h.shell.release_human(&mut h.sup, h.now);
    let block = i.to_prompt_block();
    assert!(block.contains("a human took over"), "{block}");
    assert!(block.contains("cd sub && git stash"), "{block}");
    // The thing that would otherwise silently break its next five turns.
    assert!(block.contains("sub"), "the new cwd is named: {block}");
    assert!(block.contains("for 12s"), "{block}");
}

#[test]
fn taking_over_a_running_turn_is_refused_until_it_is_interrupted() {
    let mut h = Harness::new("takeover", 64);
    h.start();
    h.expect(Behaviour::Hang);
    h.dispatch("sleep 300", None);
    h.run();

    let me = ClientId::from_parts(1, 1);
    let err = h.shell.acquire_human(me, h.now).expect_err("refused mid-turn");
    assert!(err.to_string().contains("interrupt it first"), "{err}");

    h.shell.interrupt(&mut h.sup, artm_shell::InterruptLevel::Int).expect("interrupt");
    h.run();
    match h.last_outcome() {
        TurnOutcome::Interrupted { signal, note, .. } => {
            assert_eq!(*signal, 2);
            assert!(note.contains("interrupted"), "{note}");
        }
        other => panic!("{other:?}"),
    }
    h.shell.acquire_human(me, h.now).expect("now it is free");
}

/// `shell.interrupt_max`: the ladder starts at ^C and stops at the ceiling the
/// caller set, rather than climbing to SIGKILL regardless.
#[test]
fn the_interrupt_ladder_stops_at_the_ceiling_it_was_given() {
    let mut h = Harness::new("ceiling", 64);
    h.start();
    h.expect(Behaviour::Hang);
    h.dispatch("trap '' INT QUIT; sleep 300", None);
    h.run();
    // A command is in the foreground, and it ignores every keystroke: the
    // fake shell is not stepped, so nothing answers the ^C.
    h.sup.set_foreground_pgrp(h.handle, 9999);
    let before = h.sup.written(h.handle).unwrap_or_default().len();

    h.shell
        .interrupt_up_to(
            &mut h.sup,
            artm_shell::InterruptLevel::Int,
            artm_shell::InterruptLevel::Quit,
        )
        .expect("interrupt");
    for _ in 0..6 {
        h.advance(Duration::from_secs(3));
    }
    let written = h.sup.written(h.handle).unwrap_or_default()[before..].to_vec();
    assert_eq!(written, vec![0x03, 0x1c], "^C, then ^\\, and no further");
    assert!(
        h.sup.pgrp_signals(h.handle).unwrap_or_default().is_empty(),
        "no SIGTERM or SIGKILL past a Quit ceiling"
    );
    assert!(!h.has_event(|e| matches!(e, ShellEvent::Broken { .. })), "{:?}", h.events);
}

/// The deadline fires just as the command ends: the shell is back in the
/// foreground and the next rung is refused. That is a finished turn, not an
/// error out of `on_deadline`.
#[test]
fn escalating_into_a_shell_already_back_at_its_prompt_is_not_an_error() {
    let mut h = Harness::new("ceiling-late", 64);
    h.start();
    h.expect(Behaviour::Hang);
    h.dispatch("sleep 300", None);
    h.run();
    h.sup.set_foreground_pgrp(h.handle, 9999);
    h.shell
        .interrupt_up_to(
            &mut h.sup,
            artm_shell::InterruptLevel::Quit,
            artm_shell::InterruptLevel::Kill,
        )
        .expect("interrupt");
    // The command ended; the shell's own group is in the foreground again.
    let shell = h.sup.pid(h.handle).expect("the mock has a pid");
    h.sup.set_foreground_pgrp(h.handle, shell);
    h.advance(Duration::from_secs(3));
    h.advance(Duration::from_secs(3));
    assert!(
        h.sup.pgrp_signals(h.handle).unwrap_or_default().is_empty(),
        "the shell's own group is never signalled"
    );
    assert!(!h.has_event(|e| matches!(e, ShellEvent::Broken { .. })), "{:?}", h.events);
}

#[test]
fn a_command_blocked_on_terminal_input_is_surfaced() {
    // The state the whole product exists to notice -- and here it is observed
    // from the foreground process group, not guessed from the screen.
    let mut h = Harness::new("stdin", 64);
    h.start();
    h.expect(Behaviour::Hang);
    let seq = h.dispatch("cat", None);
    h.run();

    // Somebody else's process group is in the foreground: a command is running.
    h.sup.set_foreground_pgrp(h.handle, 9999);
    h.advance(Duration::from_secs(11));

    assert!(
        h.has_event(|e| matches!(e, ShellEvent::AwaitingStdin { seq: s } if *s == seq)),
        "{:?}",
        h.events
    );
}

#[test]
fn a_silent_shell_at_a_prompt_is_not_reported_as_blocked_on_input() {
    // The inverse: quiet with the shell's own group in the foreground means
    // nothing is running, so claiming it waits on input would be a false alarm
    // in the one place artm must not cry wolf.
    let mut h = Harness::new("quiet", 64);
    h.start();
    h.expect(Behaviour::Hang);
    h.dispatch("sleep 300", None);
    h.run();

    // MockSupervisor defaults the foreground group to the shell's own pid.
    h.advance(Duration::from_secs(30));
    assert!(!h.has_event(|e| matches!(e, ShellEvent::AwaitingStdin { .. })), "{:?}", h.events);
}

#[test]
fn enormous_output_is_budgeted_and_the_log_is_named() {
    let mut h = Harness::new("budget", 4096);
    h.start();
    let big: String = (0..40_000).map(|i| format!("line {i}\n")).collect();
    h.expect(Behaviour::Output { text: big, exit: 0 });
    h.dispatch("cat huge", None);
    h.run();

    let t = h.last_outcome().text().unwrap();
    let b = Budget::default();
    assert!(t.body.len() < b.total_bytes() + 1024, "turn text was {} bytes", t.body.len());
    let e = t.elided.as_ref().expect("something was dropped");
    assert!(e.bytes > 0);
    assert!(t.body.contains("elided"), "the gap is never silent");

    // The log is the retrieval mechanism, and it exists on disk.
    let p = t.log_path.as_ref().expect("a log path");
    assert!(p.exists(), "{}", p.display());
    let on_disk = std::fs::read_to_string(p).expect("readable");
    assert!(on_disk.contains("line 39999"), "the whole output is there to grep");
}

#[test]
fn the_cwd_is_tracked_from_the_control_channel() {
    let mut h = Harness::new("cwd", 64);
    h.start();
    let was = h.shell.cwd().map(PathBuf::from);
    h.cwd = PathBuf::from("/somewhere/else");
    h.prompt(0, true);
    assert_eq!(h.shell.cwd(), Some(PathBuf::from("/somewhere/else").as_path()));
    assert_ne!(h.shell.cwd().map(PathBuf::from), was);
    assert!(h.has_event(|e| matches!(e, ShellEvent::Cwd(_))));
}

/// A turn is over at its end record, and the shell is at rest only at the
/// prompt record after it. In between, a second dispatch is refused — which
/// is why `artm_run::DriverShell` steps the shell until `at_prompt` before it
/// dispatches, rather than trusting that a finished turn means a free shell.
#[test]
fn a_finished_turn_is_not_a_shell_at_a_prompt_until_the_prompt_record() {
    let mut h = Harness::new("settle", 4096);
    h.start();
    let seq = h.dispatch("pwd", None);
    h.step_without_prompt(seq);
    assert!(
        h.events.iter().any(|e| matches!(e, ShellEvent::TurnEnded(s, _) if *s == seq)),
        "the turn ended: {:?}",
        h.events
    );
    assert!(!h.shell.at_prompt(), "but no prompt has been drawn yet");
    let req = TurnRequest {
        intent: TurnIntent::Command { command: "ls".into(), async_after: None },
        description: "a turn".into(),
        budget: Budget::default(),
    };
    let refused = h.shell.dispatch(&mut h.sup, &req, h.now);
    assert!(matches!(&refused, Err(e) if e.to_string().contains("not at a prompt")), "{refused:?}");

    h.prompt(seq.0, true);
    assert!(h.shell.at_prompt());
    h.shell.dispatch(&mut h.sup, &req, h.now).expect("at a prompt, the next turn goes");
}
