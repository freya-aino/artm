//! Deciding what an agent is doing.
//!
//! This is irreducibly heuristic, and the design takes that seriously rather than
//! hiding it:
//!
//! - Rules match the **rendered screen tail**, not raw bytes, so spinner redraws
//!   and ANSI noise do not defeat them.
//! - Every verdict carries a [`Confidence`] and a [`Reason`], so a status bar can
//!   show a guess while a desktop notification holds out for something better.
//! - [`TaskState::Unknown`] is a real answer. artm would rather say "I cannot
//!   tell" than assert something false about an agent you are relying on.
//! - Contradicting rules are **detected**, not averaged: see the flap guard in
//!   [`StateMachine`].
//!
//! `artm harness lint` replays a recorded transcript through these rules and
//! prints the resulting timeline. That is the intended tuning loop, and it is why
//! transcripts are persisted.

use std::time::Duration;

use artm_config::schema::{ExitSpec, HarnessSpec, MonitorConfig};
use artm_core::{Confidence, Error, OutcomeClass, Result, TaskState, Urgency};
use artm_proto::event::Reason;
use artm_pty::ExitStatus;
use regex::Regex;

/// What the monitor sampled about a run.
#[derive(Debug, Clone, Default)]
pub struct Signals {
    /// Since the pane last produced output.
    pub idle: Duration,
    /// Since the run started.
    pub since_start: Duration,
    /// Exponentially weighted CPU share of the process subtree, as a percentage.
    pub cpu_ewma: f32,
    /// `Some` once the child has been reaped.
    pub reaped: Option<ExitStatus>,
    /// A required MCP server that is not running.
    pub missing_required_mcp: Option<String>,
}

/// Progress parsed from a harness's `progress_regex`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Progress {
    pub current: u64,
    pub total: Option<u64>,
    pub text: String,
}

/// A classification.
#[derive(Debug, Clone, PartialEq)]
pub struct Verdict {
    pub state: TaskState,
    pub confidence: Confidence,
    pub reason: Reason,
    pub urgency: Urgency,
    pub progress: Option<Progress>,
    /// For a terminal state, how the run should be classified.
    pub outcome: Option<OutcomeClass>,
}

struct CompiledRule {
    name: String,
    priority: i32,
    state: TaskState,
    urgency: Urgency,
    when: Option<Regex>,
    progress: Option<Regex>,
}

/// Classifies from harness rules plus timing and CPU.
pub struct RuleClassifier {
    rules: Vec<CompiledRule>,
    finished: Option<Regex>,
    classify_exit: Vec<(String, Regex, OutcomeClass)>,
    exit: ExitSpec,
    idle_after: Duration,
    stalled_after: Duration,
    start_grace: Duration,
    cpu_working_pct: f32,
    scan_tail_lines: usize,
}

impl std::fmt::Debug for RuleClassifier {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RuleClassifier")
            .field("rules", &self.rules.len())
            .field("idle_after", &self.idle_after)
            .field("stalled_after", &self.stalled_after)
            .field("cpu_working_pct", &self.cpu_working_pct)
            .finish_non_exhaustive()
    }
}

impl RuleClassifier {
    /// Compile a harness's rules.
    ///
    /// Every regex is compiled once here, so a bad pattern is a load-time error
    /// naming the rule rather than a surprise at classification time.
    pub fn new(spec: &HarnessSpec, monitor: &MonitorConfig) -> Result<Self> {
        let compile = |pattern: &str, rule: &str, field: &str| -> Result<Regex> {
            Regex::new(pattern).map_err(|e| {
                Error::Config(format!("rule {rule:?}: invalid {field} regex: {e}"))
            })
        };

        let mut rules = Vec::new();
        for r in spec.state.rule.iter().filter(|r| r.enabled) {
            rules.push(CompiledRule {
                name: r.name.clone(),
                priority: r.priority,
                state: r.state,
                urgency: r.urgency,
                when: r
                    .when_regex
                    .as_deref()
                    .map(|p| compile(p, &r.name, "when_regex"))
                    .transpose()?,
                progress: r
                    .progress_regex
                    .as_deref()
                    .map(|p| compile(p, &r.name, "progress_regex"))
                    .transpose()?,
            });
        }
        // Highest priority first; ties broken by declaration order, which is
        // stable because sort_by_key is stable.
        rules.sort_by_key(|r| -r.priority);

        let mut classify_exit = Vec::new();
        for c in &spec.exit.classify {
            classify_exit.push((
                c.name.clone(),
                compile(&c.when_regex, &c.name, "when_regex")?,
                c.outcome,
            ));
        }

        Ok(Self {
            rules,
            finished: spec
                .exit
                .finished_regex
                .as_deref()
                .map(|p| compile(p, "exit", "finished_regex"))
                .transpose()?,
            classify_exit,
            exit: spec.exit.clone(),
            idle_after: spec.state.idle_after.unwrap_or(monitor.idle_after).to_duration(),
            stalled_after: spec.state.stalled_after.unwrap_or(monitor.stalled_after).to_duration(),
            start_grace: monitor.start_grace.to_duration(),
            cpu_working_pct: monitor.cpu_working_pct,
            scan_tail_lines: spec.state.scan_tail_lines,
        })
    }

    /// How many rendered lines the rules should be shown.
    #[must_use]
    pub const fn scan_tail_lines(&self) -> usize {
        self.scan_tail_lines
    }

    /// Classify. `tail` is the rendered screen tail; `prev` is the committed
    /// state.
    ///
    /// The precedence is fixed and documented in `docs/spec/12-state-detection.md`
    /// so that two people reading a timeline reach the same conclusion.
    #[must_use]
    pub fn classify(&self, tail: &str, sig: &Signals, prev: TaskState) -> Verdict {
        // 1. Observed facts beat every heuristic.
        if let Some(status) = sig.reaped {
            return self.from_exit(status, tail);
        }

        // 2. A required dependency is gone.
        if let Some(server) = &sig.missing_required_mcp {
            return Verdict {
                state: TaskState::Failed,
                confidence: Confidence::Certain,
                reason: Reason::McpUnavailable { server: server.clone() },
                urgency: Urgency::High,
                progress: None,
                outcome: Some(OutcomeClass::Failure),
            };
        }

        // Progress is extracted in its own pass, independent of state matching.
        // It has to be: progress is *additional information*, not an alternative
        // verdict, so a higher-priority state rule returning early must not
        // suppress it. A spinner saying "esc to interrupt" and a line saying
        // "[2/3] file.rs" are both true at once.
        let progress = self.extract_progress(tail);

        // 3. Harness rules, highest priority first.
        for rule in &self.rules {
            if let Some(re) = &rule.when {
                if let Some(m) = re.find(tail) {
                    return Verdict {
                        state: rule.state,
                        confidence: Confidence::Medium,
                        reason: Reason::Rule {
                            name: rule.name.clone(),
                            priority: rule.priority,
                            matched: m.as_str().chars().take(120).collect(),
                        },
                        urgency: rule.urgency,
                        progress,
                        outcome: None,
                    };
                }
            }
        }

        // A soft finish, for REPL harnesses that never exit. New output can revive
        // them, which is why `Finished` is not a terminal state.
        if let Some(re) = &self.finished {
            if re.is_match(tail) {
                return Verdict {
                    state: TaskState::Finished,
                    confidence: Confidence::Medium,
                    reason: Reason::Rule {
                        name: "finished_regex".to_owned(),
                        priority: i32::MIN,
                        matched: String::new(),
                    },
                    urgency: Urgency::Normal,
                    progress,
                    outcome: Some(OutcomeClass::Success),
                };
            }
        }

        // 4. Still inside the startup grace window.
        if sig.since_start < self.start_grace && sig.idle < self.idle_after {
            return Verdict {
                state: TaskState::Starting,
                confidence: Confidence::Low,
                reason: Reason::Starting,
                urgency: Urgency::Low,
                progress,
                outcome: None,
            };
        }

        // 5. Producing output recently.
        if sig.idle < self.idle_after {
            return Verdict {
                state: TaskState::Working,
                confidence: Confidence::Low,
                #[allow(clippy::cast_possible_truncation)]
                reason: Reason::Quiescence { idle_ms: sig.idle.as_millis() as u64 },
                urgency: Urgency::Low,
                progress,
                outcome: None,
            };
        }

        // 6. Quiet but busy. This is what stops a long tool call looking dead, and
        // it is deliberately checked before Idle and Stalled.
        if sig.cpu_ewma > self.cpu_working_pct {
            return Verdict {
                state: TaskState::Working,
                confidence: Confidence::Low,
                reason: Reason::CpuBusy { cpu_ewma: sig.cpu_ewma },
                urgency: Urgency::Low,
                progress,
                outcome: None,
            };
        }

        // 7. Quiet for a very long time, having previously been working.
        #[allow(clippy::cast_possible_truncation)]
        let idle_ms = sig.idle.as_millis() as u64;
        if sig.idle >= self.stalled_after && prev.is_busy() {
            return Verdict {
                state: TaskState::Stalled,
                confidence: Confidence::Low,
                reason: Reason::Quiescence { idle_ms },
                urgency: Urgency::Normal,
                progress,
                outcome: None,
            };
        }

        Verdict {
            state: TaskState::Idle,
            confidence: Confidence::Low,
            reason: Reason::Quiescence { idle_ms },
            urgency: Urgency::Low,
            progress,
            outcome: None,
        }
    }

    /// Scan every progress rule, newest match winning.
    fn extract_progress(&self, tail: &str) -> Option<Progress> {
        for rule in &self.rules {
            let Some(re) = &rule.progress else { continue };
            // `captures_iter().last()` rather than `captures()`: a pane showing
            // `[1/3]` through `[3/3]` should report the most recent line, not the
            // oldest one still on screen.
            if let Some(caps) = re.captures_iter(tail).last() {
                return Some(Progress {
                    current: caps.name("current").and_then(|m| m.as_str().parse().ok()).unwrap_or(0),
                    total: caps.name("total").and_then(|m| m.as_str().parse().ok()),
                    text: caps.name("text").map(|m| m.as_str().trim().to_owned()).unwrap_or_default(),
                });
            }
        }
        None
    }

    /// Classify a reaped child.
    fn from_exit(&self, status: ExitStatus, tail: &str) -> Verdict {
        let reason = Reason::Exited { code: status.code, signal: status.signal };

        // A screen-based classify rule can override a zero exit code: a tool that
        // prints a traceback and exits 0 has still failed.
        for (_, re, outcome) in &self.classify_exit {
            if re.is_match(tail) {
                let state = match outcome {
                    OutcomeClass::Success => TaskState::Finished,
                    _ => TaskState::Failed,
                };
                return Verdict {
                    state,
                    confidence: Confidence::Certain,
                    reason,
                    urgency: if state == TaskState::Failed { Urgency::High } else { Urgency::Normal },
                    progress: None,
                    outcome: Some(*outcome),
                };
            }
        }

        if let Some(sig) = status.signal {
            // SIGINT means the user asked it to stop, which is not a crash.
            let user_abort = sig == 2;
            return Verdict {
                state: if user_abort { TaskState::Killed } else { TaskState::Failed },
                confidence: Confidence::Certain,
                reason,
                urgency: if user_abort { Urgency::Low } else { Urgency::High },
                progress: None,
                outcome: Some(if user_abort { OutcomeClass::UserAbort } else { OutcomeClass::Crash }),
            };
        }

        let code = status.code.unwrap_or(-1);
        let (state, outcome, urgency) = if self.exit.success_codes.contains(&code) {
            (TaskState::Finished, OutcomeClass::Success, Urgency::Normal)
        } else if self.exit.abort_codes.contains(&code) {
            (TaskState::Killed, OutcomeClass::UserAbort, Urgency::Low)
        } else {
            (TaskState::Failed, OutcomeClass::Failure, Urgency::High)
        };
        Verdict { state, confidence: Confidence::Certain, reason, urgency, progress: None, outcome: Some(outcome) }
    }
}

/// One committed transition.
#[derive(Debug, Clone, PartialEq)]
pub struct Transition {
    pub from: TaskState,
    pub to: TaskState,
    pub confidence: Confidence,
    pub reason: Reason,
    pub urgency: Urgency,
    pub held_for: Duration,
}

/// Commits verdicts into a state, with debounce and flap detection.
///
/// Kept separate from [`RuleClassifier`] because the classifier is a pure
/// function of its inputs while this holds history — which makes the classifier
/// easy to test exhaustively and this easy to test for its own narrow job.
#[derive(Debug)]
pub struct StateMachine {
    state: TaskState,
    /// A verdict waiting out the debounce window.
    pending: Option<(TaskState, Verdict, Duration)>,
    /// Elapsed time in the committed state.
    held: Duration,
    debounce: Duration,
    flap_window: Duration,
    flap_max: u32,
    /// Timestamps (as elapsed-since-start) of recent transitions.
    recent: Vec<Duration>,
    /// Rule names seen while flapping, which is the actionable part of the report.
    flapping_rules: Vec<String>,
    latched_unknown: bool,
    now: Duration,
}

impl StateMachine {
    #[must_use]
    pub fn new(monitor: &MonitorConfig) -> Self {
        Self {
            state: TaskState::Starting,
            pending: None,
            held: Duration::ZERO,
            debounce: monitor.debounce.to_duration(),
            flap_window: monitor.flap_window.to_duration(),
            flap_max: monitor.flap_max_transitions,
            recent: Vec::new(),
            flapping_rules: Vec::new(),
            latched_unknown: false,
            now: Duration::ZERO,
        }
    }

    #[must_use]
    pub const fn state(&self) -> TaskState {
        self.state
    }

    #[must_use]
    pub const fn is_flapping(&self) -> bool {
        self.latched_unknown
    }

    /// Rule names that were competing when flapping was detected.
    #[must_use]
    pub fn flapping_rules(&self) -> &[String] {
        &self.flapping_rules
    }

    /// Feed a verdict observed at `now`, returning a transition if one committed.
    pub fn observe(&mut self, verdict: &Verdict, now: Duration) -> Option<Transition> {
        let dt = now.saturating_sub(self.now);
        self.now = now;
        self.held += dt;

        if verdict.state == self.state {
            self.pending = None;
            return None;
        }

        // High-urgency attention and terminal states skip the debounce: making a
        // user wait 400 ms to learn an agent is blocked would defeat the purpose.
        let immediate = verdict.urgency >= Urgency::High
            || verdict.state.is_terminal()
            || verdict.confidence == Confidence::Certain;

        if !immediate {
            match &mut self.pending {
                Some((state, _, waited)) if *state == verdict.state => {
                    *waited += dt;
                    if *waited < self.debounce {
                        return None;
                    }
                }
                _ => {
                    self.pending = Some((verdict.state, verdict.clone(), Duration::ZERO));
                    return None;
                }
            }
        }

        self.pending = None;

        // Flap guard: too many transitions in the window means the rules are
        // contradicting each other, so latch Unknown rather than oscillating.
        self.recent.retain(|t| now.saturating_sub(*t) <= self.flap_window);
        self.recent.push(now);
        if self.recent.len() as u32 > self.flap_max {
            if let Reason::Rule { name, .. } = &verdict.reason {
                if !self.flapping_rules.contains(name) {
                    self.flapping_rules.push(name.clone());
                }
            }
            if !self.latched_unknown {
                self.latched_unknown = true;
                let from = self.state;
                self.state = TaskState::Unknown;
                let held = std::mem::replace(&mut self.held, Duration::ZERO);
                return Some(Transition {
                    from,
                    to: TaskState::Unknown,
                    confidence: Confidence::Low,
                    reason: Reason::Flapping { transitions: self.recent.len() as u32 },
                    urgency: Urgency::Normal,
                    held_for: held,
                });
            }
            return None;
        }

        let from = self.state;
        self.state = verdict.state;
        let held = std::mem::replace(&mut self.held, Duration::ZERO);
        Some(Transition {
            from,
            to: verdict.state,
            confidence: verdict.confidence,
            reason: verdict.reason.clone(),
            urgency: verdict.urgency,
            held_for: held,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use artm_config::schema::{ExitClassify, StateRule, StateSpec};

    fn rule(name: &str, priority: i32, state: TaskState, regex: &str, urgency: Urgency) -> StateRule {
        StateRule {
            name: name.into(),
            priority,
            state,
            when_regex: Some(regex.into()),
            urgency,
            ..Default::default()
        }
    }

    /// A harness shaped like a real agent CLI.
    fn harness() -> HarnessSpec {
        HarnessSpec {
            command: "fake-agent".into(),
            state: StateSpec {
                scan_tail_lines: 40,
                rule: vec![
                    rule(
                        "approval",
                        200,
                        TaskState::AwaitingInput,
                        r"(?i)(do you want to proceed|\(y/n\))",
                        Urgency::High,
                    ),
                    rule("prompt", 100, TaskState::AwaitingInput, r"(?m)^\s*>\s*$", Urgency::Normal),
                    rule("busy", 50, TaskState::Working, r"(?i)esc to interrupt", Urgency::Low),
                    StateRule {
                        name: "progress".into(),
                        priority: 10,
                        state: TaskState::Working,
                        progress_regex: Some(
                            r"\[(?P<current>\d+)/(?P<total>\d+)\]\s+(?P<text>.+)".into(),
                        ),
                        ..Default::default()
                    },
                ],
                ..Default::default()
            },
            ..Default::default()
        }
    }

    fn classifier() -> RuleClassifier {
        RuleClassifier::new(&harness(), &MonitorConfig::default()).unwrap()
    }

    fn sig(idle_ms: u64) -> Signals {
        Signals {
            idle: Duration::from_millis(idle_ms),
            since_start: Duration::from_secs(60),
            ..Default::default()
        }
    }

    #[test]
    fn a_bad_regex_fails_at_load_time_naming_the_rule() {
        let mut h = harness();
        h.state.rule.push(rule("broken", 1, TaskState::Idle, "([unclosed", Urgency::Low));
        let err = RuleClassifier::new(&h, &MonitorConfig::default()).unwrap_err().to_string();
        assert!(err.contains("broken"), "the error must name the rule: {err}");
    }

    #[test]
    fn higher_priority_rules_win() {
        let c = classifier();
        // Both the approval rule and the busy rule match this screen.
        let tail = "Running tool (esc to interrupt)\nDo you want to proceed?";
        let v = c.classify(tail, &sig(100), TaskState::Working);
        assert_eq!(v.state, TaskState::AwaitingInput);
        assert_eq!(v.urgency, Urgency::High);
        match &v.reason {
            Reason::Rule { name, priority, matched } => {
                assert_eq!(name, "approval");
                assert_eq!(*priority, 200);
                assert!(matched.to_lowercase().contains("proceed"), "{matched}");
            }
            other => panic!("expected a rule reason, got {other:?}"),
        }
    }

    #[test]
    fn a_prompt_at_the_end_of_the_screen_means_awaiting_input() {
        let c = classifier();
        let v = c.classify("some output\n> ", &sig(5000), TaskState::Working);
        assert_eq!(v.state, TaskState::AwaitingInput);
        assert_eq!(v.confidence, Confidence::Medium);
    }

    #[test]
    fn progress_is_extracted_alongside_the_state() {
        let c = classifier();
        let v = c.classify("[14/48] crates/pty/src/lib.rs", &sig(100), TaskState::Working);
        assert_eq!(
            v.progress,
            Some(Progress { current: 14, total: Some(48), text: "crates/pty/src/lib.rs".into() })
        );
    }

    /// Progress must survive a higher-priority state rule firing.
    #[test]
    fn progress_is_extracted_even_when_a_higher_priority_rule_wins() {
        let c = classifier();
        // The busy rule (priority 50) matches and wins the state, while the
        // progress rule (priority 10) still has to be consulted.
        let tail = "Applying edits (esc to interrupt)\n[2/3] crates/pty/src/linux.rs";
        let v = c.classify(tail, &sig(100), TaskState::Working);
        assert_eq!(v.state, TaskState::Working);
        match &v.reason {
            Reason::Rule { name, .. } => assert_eq!(name, "busy"),
            other => panic!("expected the busy rule, got {other:?}"),
        }
        assert_eq!(
            v.progress,
            Some(Progress { current: 2, total: Some(3), text: "crates/pty/src/linux.rs".into() }),
            "progress is additional information, not an alternative verdict"
        );
    }

    #[test]
    fn progress_reports_the_newest_line_on_screen() {
        let c = classifier();
        let tail = "[1/3] a\n[2/3] b\n[3/3] c";
        let v = c.classify(tail, &sig(100), TaskState::Working);
        assert_eq!(v.progress.unwrap().current, 3, "the latest line wins, not the oldest");
    }

    #[test]
    fn recent_output_with_no_rule_match_means_working() {
        let c = classifier();
        let v = c.classify("just some text", &sig(100), TaskState::Idle);
        assert_eq!(v.state, TaskState::Working);
        assert!(matches!(v.reason, Reason::Quiescence { .. }));
        assert_eq!(v.confidence, Confidence::Low, "a timing guess is low confidence");
    }

    #[test]
    fn silence_with_no_rule_match_means_idle() {
        let c = classifier();
        let v = c.classify("just some text", &sig(10_000), TaskState::Working);
        assert_eq!(v.state, TaskState::Idle);
    }

    /// The signal that stops a long tool call looking dead.
    #[test]
    fn silence_while_burning_cpu_still_counts_as_working() {
        let c = classifier();
        let s = Signals { idle: Duration::from_secs(60), cpu_ewma: 80.0, ..sig(60_000) };
        let v = c.classify("no output for a while", &s, TaskState::Working);
        assert_eq!(v.state, TaskState::Working);
        assert!(matches!(v.reason, Reason::CpuBusy { .. }));
    }

    #[test]
    fn long_silence_after_working_means_stalled() {
        let c = classifier();
        let s = Signals { idle: Duration::from_secs(1200), ..sig(1_200_000) };
        assert_eq!(c.classify("x", &s, TaskState::Working).state, TaskState::Stalled);
        // But not from Idle: it was never working, so it is not stuck.
        assert_eq!(c.classify("x", &s, TaskState::Idle).state, TaskState::Idle);
    }

    #[test]
    fn the_startup_grace_window_suppresses_idle() {
        let c = classifier();
        let s = Signals {
            idle: Duration::from_millis(100),
            since_start: Duration::from_millis(500),
            ..Default::default()
        };
        assert_eq!(c.classify("", &s, TaskState::Starting).state, TaskState::Starting);
    }

    #[test]
    fn exit_codes_map_to_outcomes() {
        let c = classifier();
        let cases = [
            (Some(0), None, TaskState::Finished, OutcomeClass::Success),
            (Some(1), None, TaskState::Failed, OutcomeClass::Failure),
            (Some(130), None, TaskState::Killed, OutcomeClass::UserAbort),
            (None, Some(2), TaskState::Killed, OutcomeClass::UserAbort),
            (None, Some(9), TaskState::Failed, OutcomeClass::Crash),
        ];
        for (code, signal, state, outcome) in cases {
            let s = Signals { reaped: Some(ExitStatus { code, signal }), ..Default::default() };
            let v = c.classify("", &s, TaskState::Working);
            assert_eq!(v.state, state, "code={code:?} signal={signal:?}");
            assert_eq!(v.outcome, Some(outcome));
            assert_eq!(v.confidence, Confidence::Certain, "an observed exit is certain");
        }
    }

    /// A tool that prints a traceback and exits 0 has still failed.
    #[test]
    fn a_screen_classify_rule_overrides_a_zero_exit_code() {
        let mut h = harness();
        h.exit.classify.push(ExitClassify {
            name: "traceback".into(),
            when_regex: "(?i)(traceback|panicked at)".into(),
            outcome: OutcomeClass::Failure,
        });
        let c = RuleClassifier::new(&h, &MonitorConfig::default()).unwrap();
        let s = Signals {
            reaped: Some(ExitStatus { code: Some(0), signal: None }),
            ..Default::default()
        };
        let v = c.classify("Traceback (most recent call last):", &s, TaskState::Working);
        assert_eq!(v.state, TaskState::Failed);
        assert_eq!(v.outcome, Some(OutcomeClass::Failure));
    }

    #[test]
    fn a_missing_required_mcp_server_fails_the_run() {
        let c = classifier();
        let s = Signals { missing_required_mcp: Some("fs".into()), ..sig(100) };
        let v = c.classify("", &s, TaskState::Working);
        assert_eq!(v.state, TaskState::Failed);
        assert!(matches!(v.reason, Reason::McpUnavailable { .. }));
    }

    /// REPL harnesses never exit, so `Finished` must be revivable.
    #[test]
    fn a_soft_finish_is_not_terminal() {
        let mut h = harness();
        h.exit.finished_regex = Some("(?m)^BATCH COMPLETE".into());
        let c = RuleClassifier::new(&h, &MonitorConfig::default()).unwrap();
        let v = c.classify("work\nBATCH COMPLETE", &sig(100), TaskState::Working);
        assert_eq!(v.state, TaskState::Finished);
        assert!(!v.state.is_terminal(), "new output must be able to revive it");

        let again = c.classify("more work now", &sig(100), TaskState::Finished);
        assert_eq!(again.state, TaskState::Working);
    }

    #[test]
    fn a_disabled_rule_is_not_compiled() {
        let mut h = harness();
        h.state.rule[0].enabled = false;
        let c = RuleClassifier::new(&h, &MonitorConfig::default()).unwrap();
        let v = c.classify("Do you want to proceed?", &sig(100), TaskState::Working);
        assert_ne!(v.state, TaskState::AwaitingInput, "the disabled rule must not fire");
    }

    // ---- state machine ----

    fn verdict(state: TaskState, urgency: Urgency) -> Verdict {
        Verdict {
            state,
            confidence: Confidence::Medium,
            reason: Reason::Rule { name: "r".into(), priority: 1, matched: String::new() },
            urgency,
            progress: None,
            outcome: None,
        }
    }

    #[test]
    fn a_transition_must_hold_for_the_debounce_window() {
        let m = MonitorConfig::default();
        let mut sm = StateMachine::new(&m);
        let v = verdict(TaskState::Idle, Urgency::Low);

        assert!(sm.observe(&v, Duration::from_millis(0)).is_none(), "first sighting only arms it");
        assert!(sm.observe(&v, Duration::from_millis(100)).is_none(), "still inside the window");
        let t = sm
            .observe(&v, Duration::from_millis(600))
            .expect("should commit once the window passes");
        assert_eq!((t.from, t.to), (TaskState::Starting, TaskState::Idle));
        assert_eq!(sm.state(), TaskState::Idle);
    }

    #[test]
    fn a_flicker_within_the_window_never_commits() {
        let mut sm = StateMachine::new(&MonitorConfig::default());
        sm.observe(&verdict(TaskState::Idle, Urgency::Low), Duration::from_millis(0));
        // Changes its mind before the window elapses.
        let t = sm.observe(&verdict(TaskState::Working, Urgency::Low), Duration::from_millis(100));
        assert!(t.is_none());
        assert_eq!(sm.state(), TaskState::Starting, "nothing should have committed");
    }

    /// Making a user wait to learn an agent is blocked would defeat the point.
    #[test]
    fn high_urgency_awaiting_input_skips_the_debounce() {
        let mut sm = StateMachine::new(&MonitorConfig::default());
        let t = sm
            .observe(&verdict(TaskState::AwaitingInput, Urgency::High), Duration::from_millis(0))
            .expect("high urgency must commit immediately");
        assert_eq!(t.to, TaskState::AwaitingInput);
    }

    #[test]
    fn terminal_states_skip_the_debounce_too() {
        let mut sm = StateMachine::new(&MonitorConfig::default());
        let t = sm
            .observe(&verdict(TaskState::Failed, Urgency::Low), Duration::ZERO)
            .expect("a terminal state is observed, not guessed");
        assert_eq!(t.to, TaskState::Failed);
    }

    #[test]
    fn held_time_is_reported_on_each_transition() {
        let mut sm = StateMachine::new(&MonitorConfig::default());
        let v = verdict(TaskState::AwaitingInput, Urgency::High);
        sm.observe(&v, Duration::from_secs(10)).unwrap();
        let t = sm.observe(&verdict(TaskState::Working, Urgency::High), Duration::from_secs(25)).unwrap();
        assert_eq!(t.held_for, Duration::from_secs(15), "how long it was blocked");
    }

    /// Contradicting rules are detected rather than averaged, and the report names
    /// the rules so the user knows which regex to fix.
    #[test]
    fn rapid_oscillation_latches_unknown_and_names_the_rules() {
        let mut sm = StateMachine::new(&MonitorConfig::default());
        let mut t_ms = 0u64;
        let mut latched = None;
        for i in 0..20 {
            let (state, name) = if i % 2 == 0 {
                (TaskState::Working, "busy")
            } else {
                (TaskState::AwaitingInput, "prompt")
            };
            let v = Verdict {
                state,
                confidence: Confidence::Certain,
                reason: Reason::Rule { name: name.into(), priority: 1, matched: String::new() },
                urgency: Urgency::High,
                progress: None,
                outcome: None,
            };
            if let Some(t) = sm.observe(&v, Duration::from_millis(t_ms)) {
                if t.to == TaskState::Unknown {
                    latched = Some(t);
                }
            }
            t_ms += 200;
        }
        let t = latched.expect("flapping should latch Unknown");
        assert!(matches!(t.reason, Reason::Flapping { .. }));
        assert!(sm.is_flapping());
        assert_eq!(sm.state(), TaskState::Unknown, "artm would rather say it cannot tell");
        let rules = sm.flapping_rules();
        assert!(rules.contains(&"busy".to_owned()) && rules.contains(&"prompt".to_owned()),
            "the competing rules are the actionable part: {rules:?}");
    }

    #[test]
    fn slow_legitimate_transitions_do_not_trip_the_flap_guard() {
        let mut sm = StateMachine::new(&MonitorConfig::default());
        let mut t = Duration::ZERO;
        for i in 0..20 {
            let state = if i % 2 == 0 { TaskState::Working } else { TaskState::AwaitingInput };
            sm.observe(&verdict(state, Urgency::High), t);
            // Well outside the flap window.
            t += Duration::from_secs(30);
        }
        assert!(!sm.is_flapping(), "normal agent back-and-forth must not be called flapping");
    }

    #[test]
    fn repeating_the_current_state_is_not_a_transition() {
        let mut sm = StateMachine::new(&MonitorConfig::default());
        let v = verdict(TaskState::Starting, Urgency::High);
        assert!(sm.observe(&v, Duration::ZERO).is_none());
        assert!(sm.observe(&v, Duration::from_secs(5)).is_none());
    }
}
