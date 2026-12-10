//! Replaying a recorded transcript through the classifier.
//!
//! This is the test that makes artm's state detection reviewable. The heuristics
//! in `classify.rs` are the least provable part of the system, so rather than
//! asserting them by inspection, a real PTY byte stream — spinner redraws, ANSI
//! colour, an approval prompt, progress lines — is fed through the same grid the
//! daemon uses and the resulting state timeline is pinned.
//!
//! It is also the fixture behind `artm harness lint`, which prints this timeline
//! for a user tuning their own regexes.

use std::collections::BTreeMap;
use std::time::Duration;

use artm_agent::classify::{RuleClassifier, Signals, StateMachine};
use artm_config::schema::{HarnessSpec, Millis, MonitorConfig, StateRule, StateSpec};
use artm_core::{Size, TaskState};
use artm_grid::Grid;
use artm_pty::ExitStatus;

const TRANSCRIPT: &[u8] = include_bytes!("fixtures/agent-session.raw");

/// A harness shaped like a real agent CLI, with the rules a user would write.
fn harness() -> HarnessSpec {
    let rule = |name: &str, priority: i32, state: TaskState, regex: &str, urgency| StateRule {
        name: name.into(),
        priority,
        state,
        when_regex: Some(regex.into()),
        urgency,
        ..Default::default()
    };
    HarnessSpec {
        command: "fake-agent".into(),
        state: StateSpec {
            idle_after: Some(Millis(2500)),
            scan_tail_lines: 40,
            rule: vec![
                rule(
                    "approval",
                    200,
                    TaskState::AwaitingInput,
                    r"(?i)do you want to proceed\?\s*\(y/n\)",
                    artm_core::Urgency::High,
                ),
                rule(
                    "prompt",
                    100,
                    TaskState::AwaitingInput,
                    r"(?m)^\s*>\s*$",
                    artm_core::Urgency::Normal,
                ),
                rule(
                    "busy",
                    50,
                    TaskState::Working,
                    r"(?i)esc to interrupt",
                    artm_core::Urgency::Low,
                ),
                StateRule {
                    name: "progress".into(),
                    priority: 10,
                    state: TaskState::Working,
                    progress_regex: Some(
                        r"\[(?P<current>\d+)/(?P<total>\d+)\]\s+(?P<text>\S+)".into(),
                    ),
                    ..Default::default()
                },
            ],
            ..Default::default()
        },
        ..Default::default()
    }
}

/// Feed the transcript in chunks, classifying after each, and return the
/// committed timeline.
fn replay(chunk_size: usize) -> (Vec<TaskState>, Vec<String>) {
    let monitor = MonitorConfig::default();
    let classifier = RuleClassifier::new(&harness(), &monitor).expect("rules must compile");
    let mut machine = StateMachine::new(&monitor);
    let mut grid = Grid::with_size(Size::new(100, 30));

    let mut timeline = vec![machine.state()];
    let mut progress_seen = Vec::new();
    // Each chunk advances the clock past the debounce window, so a legitimate
    // transition commits rather than being swallowed.
    let mut now = Duration::from_secs(5);

    for chunk in TRANSCRIPT.chunks(chunk_size) {
        grid.feed(chunk);
        let tail = grid.tail_lines(classifier.scan_tail_lines()).join("\n");
        let sig = Signals {
            idle: Duration::ZERO,
            since_start: now,
            cpu_ewma: 0.0,
            reaped: None,
            missing_required_mcp: None,
        };
        let verdict = classifier.classify(&tail, &sig, machine.state());
        if let Some(p) = &verdict.progress {
            let rendered = format!("{}/{} {}", p.current, p.total.unwrap_or(0), p.text);
            if !progress_seen.contains(&rendered) {
                progress_seen.push(rendered);
            }
        }
        if let Some(t) = machine.observe(&verdict, now) {
            timeline.push(t.to);
        }
        now += Duration::from_secs(1);
    }

    // The child exits successfully.
    let sig = Signals {
        reaped: Some(ExitStatus { code: Some(0), signal: None }),
        since_start: now,
        ..Default::default()
    };
    let tail = grid.tail_lines(40).join("\n");
    let verdict = classifier.classify(&tail, &sig, machine.state());
    if let Some(t) = machine.observe(&verdict, now) {
        timeline.push(t.to);
    }

    (timeline, progress_seen)
}

/// The headline assertion: a real transcript produces the expected timeline.
#[test]
fn the_recorded_session_produces_the_expected_state_timeline() {
    let (timeline, _) = replay(64);

    assert_eq!(
        timeline.first(),
        Some(&TaskState::Starting),
        "a run begins in Starting"
    );
    assert_eq!(
        timeline.last(),
        Some(&TaskState::Finished),
        "a clean exit must end Finished, got {timeline:?}"
    );

    // The spinner must be read as work, and the approval prompt must be caught.
    assert!(
        timeline.contains(&TaskState::Working),
        "the spinner should register as Working: {timeline:?}"
    );
    assert!(
        timeline.contains(&TaskState::AwaitingInput),
        "the approval prompt is the whole point and must be detected: {timeline:?}"
    );

    // Working must be reached before the prompt, and the prompt before the end.
    let working = timeline.iter().position(|s| *s == TaskState::Working);
    let awaiting = timeline.iter().position(|s| *s == TaskState::AwaitingInput);
    assert!(
        working < awaiting,
        "the agent works before it asks: {timeline:?}"
    );

    assert!(
        !timeline.contains(&TaskState::Unknown),
        "a clean session must not trip the flap guard: {timeline:?}"
    );
    assert!(
        !timeline.contains(&TaskState::Failed),
        "nothing in this transcript failed: {timeline:?}"
    );
}

/// Read boundaries must not change the *conclusions*.
///
/// The exact list of intermediate states legitimately can vary: see
/// `a_transient_screen_state_can_be_missed_by_coarse_sampling` below. What must
/// never vary is where the run starts and ends, that a blocked agent is noticed,
/// and that nothing spurious appears.
#[test]
fn the_conclusions_are_the_same_whatever_the_read_boundaries() {
    for chunk in [1usize, 7, 13, 64, 256, 4096] {
        let (timeline, _) = replay(chunk);
        assert_eq!(
            timeline.first(),
            Some(&TaskState::Starting),
            "chunk {chunk}: {timeline:?}"
        );
        assert_eq!(
            timeline.last(),
            Some(&TaskState::Finished),
            "chunk {chunk}: a clean exit must end Finished, got {timeline:?}"
        );
        assert!(
            timeline.contains(&TaskState::AwaitingInput),
            "chunk {chunk}: the approval prompt stays on screen long enough that it \
             must always be caught: {timeline:?}"
        );
        assert!(
            !timeline.contains(&TaskState::Unknown) && !timeline.contains(&TaskState::Failed),
            "chunk {chunk}: nothing here failed or flapped: {timeline:?}"
        );
    }
}

/// A documented limitation, pinned so it is a known property rather than a
/// surprise.
///
/// The spinner is redrawn in place, so it exists on screen only between two
/// redraws. If a whole burst of output arrives between two classifier samples,
/// the spinner is overwritten before anyone looks and `Working` is never
/// observed. Sampling faster cannot fully fix this, which is exactly why the
/// classifier also has the CPU-based `Working` signal: a busy agent that happens
/// to be between redraws still reads as busy.
#[test]
fn a_transient_screen_state_can_be_missed_by_coarse_sampling() {
    let fine = replay(16).0;
    let coarse = replay(4096).0;
    assert!(
        fine.contains(&TaskState::Working),
        "sampling finely than the redraw should see the spinner: {fine:?}"
    );
    assert!(
        !coarse.contains(&TaskState::Working),
        "and sampling coarsely should miss it, which is the property being pinned: {coarse:?}"
    );
    // Both still reach the same conclusion.
    assert_eq!(fine.last(), coarse.last());
}

/// The spinner is written with `\r` and `ESC[2K`, so a raw-byte matcher would see
/// every intermediate frame. Matching the rendered screen is what avoids that.
#[test]
fn spinner_redraws_do_not_reach_the_rules_as_separate_lines() {
    let mut grid = Grid::with_size(Size::new(100, 30));
    grid.feed(TRANSCRIPT);
    let text = grid.tail_lines(40).join("\n");
    assert_eq!(
        text.matches("Thinking").count(),
        0,
        "the spinner line was overwritten, so it must not appear in the rendered tail"
    );
    assert!(
        !text.contains('\x1b'),
        "the rendered tail must carry no escape bytes: {text:?}"
    );
}

/// `artm harness lint` prints exactly this, which is how a user tunes regexes.
#[test]
fn a_lint_style_report_can_be_produced_from_a_transcript() {
    let monitor = MonitorConfig::default();
    let classifier = RuleClassifier::new(&harness(), &monitor).unwrap();
    let mut machine = StateMachine::new(&monitor);
    let mut grid = Grid::with_size(Size::new(100, 30));
    let mut report = Vec::new();
    let mut now = Duration::from_secs(5);

    for chunk in TRANSCRIPT.chunks(128) {
        grid.feed(chunk);
        let tail = grid.tail_lines(classifier.scan_tail_lines()).join("\n");
        let v = classifier.classify(&tail, &Signals { since_start: now, ..Default::default() }, machine.state());
        if let Some(t) = machine.observe(&v, now) {
            report.push(format!("{:>6}s {} -> {} ({:?})", now.as_secs(), t.from, t.to, t.reason));
        }
        now += Duration::from_secs(1);
    }

    assert!(!report.is_empty(), "a transcript should produce a timeline to read");
    // Every line must name why, or the report is not actionable.
    for line in &report {
        assert!(
            line.contains("Rule") || line.contains("Quiescence") || line.contains("Starting") || line.contains("CpuBusy"),
            "every transition must carry a reason: {line}"
        );
    }
    assert!(
        report.iter().any(|l| l.contains("approval")),
        "the report should name the rule that fired: {report:?}"
    );
}

#[test]
fn a_harness_with_no_rules_reports_unknown_rather_than_guessing() {
    let monitor = MonitorConfig::default();
    let bare = HarnessSpec { command: "x".into(), ..Default::default() };
    let classifier = RuleClassifier::new(&bare, &monitor).unwrap();
    let mut grid = Grid::with_size(Size::new(100, 30));
    grid.feed(TRANSCRIPT);
    let tail = grid.tail_lines(40).join("\n");

    // Long silence, no CPU, no rules: artm says Idle, never AwaitingInput.
    let sig = Signals {
        idle: Duration::from_secs(60),
        since_start: Duration::from_secs(120),
        ..Default::default()
    };
    let v = classifier.classify(&tail, &sig, TaskState::Idle);
    assert_eq!(
        v.state,
        TaskState::Idle,
        "without rules artm must not claim to know an agent is blocked"
    );
    assert_eq!(v.confidence, artm_core::Confidence::Low);
}

/// A sanity check on the fixture itself, so a corrupted file fails loudly.
#[test]
fn the_fixture_contains_the_features_it_is_meant_to_exercise() {
    let text = String::from_utf8_lossy(TRANSCRIPT);
    assert!(text.contains("\x1b"), "the fixture must contain real escape sequences");
    assert!(text.contains("esc to interrupt"), "spinner text");
    assert!(text.contains("(y/n)"), "approval prompt");
    assert!(text.contains("[3/3]"), "progress lines");
    assert!(TRANSCRIPT.len() > 300, "the fixture looks truncated");
    let _ = BTreeMap::<u8, u8>::new();
}
