//! `artm dash`: the event stream, as lines.
//!
//! Every other daemon verb is one request and one reply, which is what
//! [`crate::cli::run_remote`] serves. `dash` is the exception, and the reason
//! it needs a module of its own is the shape of the thing rather than the
//! amount of code: `Subscribe` is a request the daemon *does not answer*. It
//! records the subscription and then sends events as they happen, so a client
//! that waits for a reply to it waits forever. v0.1.0 did exactly that —
//! `dash` went through `run_remote`, blocked for the ten-second reply timeout
//! and then reported "the daemon accepted the connection and then said
//! nothing", which was true of the socket and false about the daemon.
//!
//! Three decisions shape what is here:
//!
//! - **Lines, not a screen.** `dash` claims no terminal and enters no raw
//!   mode. `artm dash | grep awaiting_input` and `artm dash > watch.log` both
//!   work, and the verb stays usable over ssh in a window that is also doing
//!   something else. The full-screen view of the same data is `artm attach`'s
//!   roster pane, which is a different job.
//! - **A baseline first.** A fresh subscription carries no backlog —
//!   `Subscription::since_seq` is `None`, so the daemon sends what happens
//!   *next* — and a watcher that printed nothing for the first ten minutes
//!   would be indistinguishable from a broken one. So the first thing printed
//!   is the `artm ls` table, and the stream follows it.
//! - **The roster does the interpreting.** [`Roster`] already folds events
//!   into run state for the attach view's roster pane, including the rules
//!   about confidence that must not be lost ([`crate::status`]). `dash` folds
//!   each event into the same type and prints the entry it produced, so the two
//!   views cannot disagree about what a glyph means.

use std::collections::HashMap;

use artm_core::{Error, Result, RunId, SessionId};
use artm_proto::{DaemonMsg, Event, Payload, RunEvent, SessionSummary};

use crate::Client;
use crate::out::Output;
use crate::status::Roster;
use crate::transport::Duplex;

/// Connect, print the baseline, then stream until the daemon stops.
///
/// Returns `Ok(())` when the daemon hangs up, because the ordinary way a
/// `dash` ends is `artm kill-server` in another window, and a watcher that
/// exits non-zero on an orderly shutdown is one no script can use.
pub fn watch(out: &mut Output, cli: &crate::cli::Cli) -> Result<()> {
    let paths = artm_config::Paths::from_env();
    let socket_name = cli.session.clone().unwrap_or_else(|| artm_proto::DEFAULT_SESSION.to_owned());
    let stream = crate::transport::connect(&paths.runtime, &socket_name)?;
    // A timeout for the two exchanges that *do* have replies, so a daemon that
    // accepts and then says nothing is still a sentence rather than a hang.
    stream.set_read_timeout(Some(crate::cli::REPLY_TIMEOUT)).map_err(Error::Io)?;
    let mut client = Client::new(stream, artm_proto::AnyCodec::default());
    client.handshake(artm_proto::Features::client_default())?;

    let DaemonMsg::SessionList(list) = client.exchange(&artm_proto::ClientMsg::ListSessions)?
    else {
        return Err(Error::protocol(
            "the daemon answered ListSessions with something else".to_owned(),
        ));
    };
    crate::cli::render_sessions(out, &list, false)?;
    out.flush()?;

    // The timeout goes away before the stream starts: from here on, having
    // nothing to say is the normal state of a healthy daemon, and the read
    // blocks until something happens rather than spinning. `set_read_timeout`
    // is a property of the open socket, so going through the shared reference
    // is the same socket the connection reads.
    client.connection().channel().set_read_timeout(None).map_err(Error::Io)?;

    // The subscription comes from `cli::request`, so the one place that defines
    // what this verb puts on the wire stays the one place that is tested for
    // it.
    let Some(msg) = crate::cli::request(&crate::cli::Verb::Dash, None) else {
        return Err(Error::protocol("`artm dash` has no subscription to send".to_owned()));
    };
    client.request(&msg)?;

    stream_events(out, &mut client, Watcher::seeded(&list))
}

/// Fold arriving events into a [`Watcher`] and print each line it produces.
///
/// Separate from [`watch`] so it can be driven by
/// [`loopback`](crate::transport::loopback) in a test: everything above this
/// point is a socket, and everything below it is the behaviour worth asserting.
pub fn stream_events<D: Duplex>(
    out: &mut Output,
    client: &mut Client<D>,
    mut watcher: Watcher,
) -> Result<()> {
    loop {
        for msg in client.pump()? {
            match msg {
                DaemonMsg::Events(events) => {
                    for ev in &events {
                        if let Some(line) = watcher.absorb(ev) {
                            out.line(&line)?;
                        }
                    }
                    out.flush()?;
                }
                DaemonMsg::Error { code, text } => {
                    return Err(Error::Unsupported(format!(
                        "the daemon refused the subscription: {text} ({code:?})"
                    )));
                }
                // A stream is allowed to carry messages this verb did not ask
                // for — another verb's reply racing in on the same connection,
                // say — and dropping them is right. `run_remote` treats the
                // same thing as a protocol bug because there one reply is the
                // whole contract.
                _ => {}
            }
        }
        if client.connection().hung_up() {
            out.line("the daemon stopped")?;
            out.flush()?;
            return Ok(());
        }
    }
}

/// What a watcher knows, and the one line each event is worth.
///
/// Two pieces of state, and the second is the less obvious one. The [`Roster`]
/// is run state. The name table is there because a `SessionClosed` carries an
/// id and nothing else: a watcher that printed the id would be telling you
/// `session:3` is gone a minute after telling you `backport` was created, and
/// leaving you to connect the two. Names arrive in `SessionCreated`, and the
/// baseline listing seeds the ones that existed before the stream began.
#[derive(Debug, Default)]
pub struct Watcher {
    roster: Roster,
    names: HashMap<SessionId, String>,
}

impl Watcher {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// A watcher that already knows the sessions the baseline listing showed.
    #[must_use]
    pub fn seeded(sessions: &[SessionSummary]) -> Self {
        Self {
            roster: Roster::new(),
            names: sessions.iter().map(|s| (s.id, s.name.clone())).collect(),
        }
    }

    /// The run state folded so far, for a caller that wants the counts.
    #[must_use]
    pub const fn roster(&self) -> &Roster {
        &self.roster
    }

    /// Fold one event in and return the line it is worth, if any.
    ///
    /// The fold happens first, so a line always reports the state the roster
    /// now holds rather than the one it is leaving.
    pub fn absorb(&mut self, ev: &Event) -> Option<String> {
        self.roster.apply(ev);
        // The clock goes on here rather than inside `describe`, which stays a
        // pure description of *what* happened: the two callers put it in
        // different places on the line and only one of them has a header to say
        // the time is UTC.
        describe(ev, &self.roster, &mut self.names)
            .map(|line| format!("{} {line}", clock_hms(ev.ts_ms)))
    }
}

/// The one line an event is worth, given the state it has already been folded
/// into.
///
/// Taken out of [`Watcher`] so that a client which already folds the event
/// stream into a [`Roster`] of its own can describe an event without folding it
/// a second time: [`crate::views::EventLog`] is that caller, and the attach
/// loop's roster is the one it passes. Two views of the same stream that
/// disagreed about what a glyph means would be worse than one view, which is
/// the reason this function is shared rather than copied.
///
/// `names` is read *and written*: a `SessionCreated` is where a name comes from
/// and a `SessionClosed` is where it is last needed, so the table is part of
/// the description rather than beside it. A session the table has no name for
/// is reported by its id.
pub fn describe(
    ev: &Event,
    roster: &Roster,
    names: &mut HashMap<SessionId, String>,
) -> Option<String> {
    match &ev.payload {
        Payload::Run(RunEvent::Started { run, .. }) => {
            Some(format!("{} started", run_line(roster, *run)))
        }
        Payload::Run(RunEvent::StateChanged { run, from, to, duration_in_prev_ms, .. }) => {
            Some(format!(
                "{} {from} → {to} (after {})",
                run_line(roster, *run),
                human_ms(*duration_in_prev_ms)
            ))
        }
        Payload::Run(RunEvent::Finished { run, duration_ms, .. }) => {
            Some(format!("{} in {}", run_line(roster, *run), human_ms(*duration_ms)))
        }
        // The remedy named with the fact, and with this run's id in it: the
        // daemon named the run's directory, so it can find the conversation
        // again, and nothing else on screen said it could.
        Payload::Run(RunEvent::Orphaned { run }) => Some(format!(
            "{} orphaned — the daemon restarted and the process is gone; {}",
            run_line(roster, *run),
            orphan_remedy(*run)
        )),
        // A sample, not a transition. `TopicSet::monitoring` does not even ask
        // for these; the branch is here so that a daemon that sends one anyway
        // does not put a CPU reading in a watcher's log every second.
        Payload::Run(RunEvent::Metrics { .. }) => None,

        Payload::SessionCreated { session, name, .. } => {
            names.insert(*session, name.clone());
            Some(format!("session {name} created"))
        }
        Payload::SessionClosed { session } => {
            // Looked up before it is forgotten, which is the whole reason the
            // table exists.
            let line = format!("{} closed", session_phrase(names, *session));
            names.remove(session);
            Some(line)
        }
        Payload::SessionAttached { session, clients } => {
            Some(format!("{} attached ({clients} watching)", session_phrase(names, *session)))
        }
        Payload::SessionDetached { session, clients } => {
            Some(format!("{} detached ({clients} watching)", session_phrase(names, *session)))
        }

        Payload::WorktreeCreated { path, branch, .. } => Some(match branch {
            Some(b) => format!("worktree {path} created on {b}"),
            None => format!("worktree {path} created"),
        }),
        Payload::WorktreeRemoved { path, .. } => Some(format!("worktree {path} removed")),
        Payload::WorktreeStatusChanged { worktree, dirty, ahead, behind } => Some(format!(
            "{worktree} {} (+{ahead}/-{behind})",
            if *dirty { "dirty" } else { "clean" }
        )),
        // Two readers of git state disagreed. Named as a conflict rather than
        // reported as a status, because the daemon will refuse to touch the
        // worktree until it is resolved and a watcher should see why.
        Payload::WorktreeStatusConflict { worktree, detail } => {
            Some(format!("{worktree} status conflict: {detail}"))
        }

        Payload::Notify { urgency, title, body } => Some(format!(
            "{}{title} — {body}",
            if *urgency == artm_core::Urgency::High { "! " } else { "" }
        )),
        // Said as it arrives rather than only in the roster's own header: a
        // stream has no header to keep a flag in, and this is the line that
        // tells a user why the next ones may not add up.
        Payload::SubscriberLagged { dropped, .. } => {
            Some(format!("! {dropped} events were dropped — what follows may not add up"))
        }

        // `DAEMON` is not in `TopicSet::monitoring`, so these do not arrive
        // over a `dash` subscription. The shutdown a user cares about reaches
        // this verb as a hangup, which `stream_events` prints.
        Payload::DaemonStarted { .. } | Payload::DaemonStopping => None,
        Payload::ConfigReloaded { .. } => None,
        // `PANE` is not in `monitoring` either, and a pane's title or bell is
        // not run state.
        Payload::PaneCreated { .. }
        | Payload::PaneClosed { .. }
        | Payload::PaneTitleChanged { .. }
        | Payload::PaneExited { .. }
        | Payload::PaneBell { .. } => None,
    }
}

/// How a line names a session: `session backport`, or `sess:9` when
/// nothing has told this watcher a name.
///
/// One phrase rather than a name slotted into a sentence, so the fallback
/// does not read "session sess:9" — and the fallback is the id's
/// `Display`, not the packed integer `raw()` returns, because `sess:9` is
/// what belongs in a line somebody reads.
fn session_phrase(names: &HashMap<SessionId, String>, id: SessionId) -> String {
    names.get(&id).map_or_else(|| id.to_string(), |name| format!("session {name}"))
}

/// What to do about a run the daemon lost, in the words both the dash and the
/// attached client use.
#[must_use]
pub fn orphan_remedy(run: RunId) -> String {
    format!("`artm agent restart {run}` carries its conversation on in a new pane")
}

/// A run as the roster draws it, unclipped.
///
/// `u16::MAX` rather than a terminal width: this line goes to a pipe or a
/// scrollback, and clipping a label to a column count nobody measured would
/// lose the part a `grep` is looking for.
///
/// The roster's two-column glyph slot and its urgency column are kept as they
/// are rather than trimmed for prose, so `◐  label` and `✗ !label` mean here
/// exactly what they mean in the attach view's roster pane — and so names line
/// up down a watcher's output. The qualifier that marks an unconfirmed state
/// lives in that slot, and it is the thing that must not be lost.
///
/// A run the roster has never heard of still gets a line, because the event
/// itself is evidence that it exists: a subscription starts from *now*, so the
/// first thing a watcher hears about a run that was already going is a state
/// change.
fn run_line(roster: &Roster, run: RunId) -> String {
    roster.get(run).map_or_else(|| format!("?  {run}"), |e| e.line(u16::MAX))
}

/// A wire timestamp as a clock time, in UTC.
///
/// **`Event::ts_ms` was already on the wire and thrown away by both readers.**
/// `artm dash` is described as "cheap enough to leave open", and a stream a
/// user leaves open for hours with no clock on it cannot answer the one
/// question they come back with -- *when did that happen*.
///
/// UTC, and said out loud wherever these are drawn, because local time needs a
/// timezone database and this workspace has no date dependency to read one
/// with. A clock that is honest about which clock it is beats either a
/// dependency nobody asked for or an hour's silent error.
///
/// Days are deliberately absent: these are read beside a running session, where
/// the question is "how long ago" and not "which date". A stream older than a
/// day wraps, and the `--json` form carries the full ISO-8601 instant instead.
#[must_use]
pub fn clock_hms(ts_ms: u64) -> String {
    let secs = (ts_ms / 1000) % 86_400;
    format!("{:02}:{:02}:{:02}", secs / 3600, (secs % 3600) / 60, secs % 60)
}

/// Milliseconds as a duration a person reads.
///
/// Two significant units at most, and never a bare millisecond count: the
/// numbers here come from `duration_in_prev_ms` and `duration_ms`, which span
/// a shell command and a model's whole turn, and `431218ms` is not a duration
/// anyone can read at a glance.
#[must_use]
pub fn human_ms(ms: u64) -> String {
    if ms < 1000 {
        return format!("{ms}ms");
    }
    let secs = ms / 1000;
    if secs < 60 {
        // One decimal below a minute, because the difference between 1.2s and
        // 1.9s is the difference between a fast turn and a slow one.
        return format!("{}.{}s", secs, (ms % 1000) / 100);
    }
    let (mins, secs) = (secs / 60, secs % 60);
    if mins < 60 {
        return format!("{mins}m{secs:02}s");
    }
    format!("{}h{:02}m", mins / 60, mins % 60)
}

#[cfg(test)]
mod tests {
    use artm_core::{Confidence, Key as _, OutcomeClass, PaneId, TaskState, Urgency};
    use artm_proto::{Reason, Subscription, TopicSet};

    use super::*;

    fn run(n: u32) -> RunId {
        RunId::from_parts(n, 1)
    }

    fn pane(n: u32) -> PaneId {
        PaneId::from_parts(n, 1)
    }

    fn event(seq: u64, payload: Payload) -> Event {
        Event { seq, ts_ms: seq * 1000, payload }
    }

    fn started(run_id: RunId, label: &str) -> Event {
        event(
            1,
            Payload::Run(RunEvent::Started {
                run: run_id,
                pane: pane(1),
                label: Some(label.to_owned()),
                worktree: None,
            }),
        )
    }

    /// Fold and describe, the way `stream_events` does it, **with the clock
    /// stripped**: every line now carries one (see [`clock_hms`]) and the tests
    /// below are about what a line says, not when. The clock itself is asserted
    /// once, by `every_line_is_stamped_with_the_time_it_happened`.
    fn lines(events: &[Event]) -> Vec<String> {
        stamped(events).into_iter().map(|l| l[9..].to_owned()).collect()
    }

    /// The same fold, clock and all.
    fn stamped(events: &[Event]) -> Vec<String> {
        let mut watcher = Watcher::new();
        events.iter().filter_map(|e| watcher.absorb(e)).collect()
    }

    /// A run the daemon lost says how to carry it on: the conversation is on
    /// disk, and nothing on screen used to name the command that reads it.
    #[test]
    fn an_orphaned_run_names_the_way_to_carry_it_on() {
        let out = lines(&[
            started(run(1), "fix"),
            event(2, Payload::Run(RunEvent::Orphaned { run: run(1) })),
        ]);
        let line = out.last().expect("an orphan is worth a line");
        assert!(line.contains("orphaned"), "{line}");
        assert!(line.contains("artm agent restart run:1"), "the remedy, for this run: {line}");
    }

    /// `artm dash` is "cheap enough to leave open", and a stream left open for
    /// hours with no clock on it cannot answer "when did that happen".
    /// `Event::ts_ms` was already on the wire and both readers dropped it.
    #[test]
    fn every_line_is_stamped_with_the_time_it_happened() {
        let out = stamped(&[started(run(1), "fix-tests")]);
        let line = out.first().expect("a started run is worth a line");
        assert!(line.starts_with("00:00:01 "), "the event's own ts_ms, as a clock time: {line:?}");
        assert_eq!(clock_hms(0), "00:00:00", "the epoch");
        assert_eq!(clock_hms(3_661_000), "01:01:01", "an hour, a minute and a second in");
        assert_eq!(
            clock_hms(86_400_000 + 7_200_000),
            "02:00:00",
            "and it is a time of day, so a day later reads the same"
        );
    }

    #[test]
    fn a_started_run_is_announced_with_the_label_the_user_chose() {
        let out = lines(&[started(run(1), "fix-tests")]);
        // `◌` is `Starting`: a dotted circle is a thing not yet formed. It was
        // `○` until the sidebar and the status bar were found to be drawing one
        // run two ways; `artm-core` now carries the only vocabulary.
        assert_eq!(out, vec!["◌  fix-tests started"]);
    }

    #[test]
    fn a_state_change_names_both_states_and_how_long_the_last_one_took() {
        let out = lines(&[
            started(run(1), "fix-tests"),
            event(
                2,
                Payload::Run(RunEvent::StateChanged {
                    run: run(1),
                    from: TaskState::Working,
                    to: TaskState::AwaitingInput,
                    confidence: Confidence::Certain,
                    reason: Reason::ModelAsked,
                    duration_in_prev_ms: 72_000,
                    urgency: Urgency::Normal,
                }),
            ),
        ]);
        assert_eq!(out[1], "◐  fix-tests working → awaiting_input (after 1m12s)");
    }

    /// The rule `status.rs` exists to enforce, carried into this view: an
    /// unconfirmed state must not render the way a certain one does, or the
    /// product's central signal becomes one you double-check.
    #[test]
    fn an_unconfirmed_state_is_qualified_in_the_stream_too() {
        let out = lines(&[
            started(run(1), "fix-tests"),
            event(
                2,
                Payload::Run(RunEvent::StateChanged {
                    run: run(1),
                    from: TaskState::Working,
                    to: TaskState::AwaitingInput,
                    confidence: Confidence::Low,
                    reason: Reason::FramingLost { detail: "channels disagreed".into() },
                    duration_in_prev_ms: 500,
                    urgency: Urgency::Normal,
                }),
            ),
        ]);
        assert!(out[1].starts_with("◐?"), "{}", out[1]);
    }

    #[test]
    fn a_finished_run_carries_its_exit_code_and_its_duration() {
        let out = lines(&[
            started(run(1), "fix-tests"),
            event(
                2,
                Payload::Run(RunEvent::Finished {
                    run: run(1),
                    code: Some(0),
                    signal: None,
                    outcome: OutcomeClass::Success,
                    duration_ms: 243_000,
                    worktree_dirty: false,
                }),
            ),
        ]);
        assert_eq!(out[1], "✓  fix-tests (0) in 4m03s");
    }

    /// A subscription starts from "now", so the first event about a run can be
    /// one the roster has never seen. The line still has to exist, and the id
    /// in it is the readable form rather than the packed integer.
    #[test]
    fn an_event_about_an_unknown_run_is_still_reported() {
        let out = lines(&[event(
            9,
            Payload::Run(RunEvent::StateChanged {
                run: run(7),
                from: TaskState::Starting,
                to: TaskState::Working,
                confidence: Confidence::Certain,
                reason: Reason::Starting,
                duration_in_prev_ms: 200,
                urgency: Urgency::Normal,
            }),
        )]);
        assert_eq!(out, vec!["?  run:7 starting → working (after 200ms)"]);
    }

    #[test]
    fn a_metrics_sample_is_not_a_line() {
        let out = lines(&[event(
            1,
            Payload::Run(RunEvent::Metrics {
                run: run(1),
                cpu_pct: 12.0,
                cpu_ewma: 11.0,
                rss_bytes: 1024,
                children: 2,
                out_bytes: 64,
                idle_ms: 0,
            }),
        )]);
        assert!(out.is_empty(), "{out:?}");
    }

    fn session(n: u32) -> SessionId {
        SessionId::from_parts(n, 1)
    }

    fn summary(id: SessionId, name: &str) -> SessionSummary {
        SessionSummary {
            id,
            name: name.to_owned(),
            workspace: artm_core::WorkspaceId::from_parts(0, 1),
            worktree: None,
            panes: 1,
            windows: 1,
            attached: 0,
            run_states: Vec::new(),
            created_ms: 0,
            last_activity_ms: 0,
            memory_bytes: 0,
        }
    }

    /// The reason the name table exists: a `SessionClosed` carries an id, and
    /// "session backport closed" is the line that means something.
    #[test]
    fn a_session_is_closed_under_the_name_it_was_created_with() {
        let out = lines(&[
            event(
                1,
                Payload::SessionCreated {
                    session: session(3),
                    name: "backport".to_owned(),
                    workspace: artm_core::WorkspaceId::from_parts(0, 1),
                },
            ),
            event(2, Payload::SessionClosed { session: session(3) }),
        ]);
        assert_eq!(out, vec!["session backport created", "session backport closed"]);
    }

    /// The sessions that existed before the stream did are named too: they are
    /// in the baseline listing `watch` prints above the stream.
    #[test]
    fn a_session_from_the_baseline_listing_is_named_when_it_closes() {
        let mut watcher = Watcher::seeded(&[summary(session(4), "already-running")]);
        let line = watcher.absorb(&event(1, Payload::SessionClosed { session: session(4) }));
        assert_eq!(line, Some("00:00:01 session already-running closed".to_owned()));
    }

    /// A session nobody named — no baseline entry and no `SessionCreated` — is
    /// reported by its id, and that id reads as `sess:9` rather than as the
    /// packed integer behind it.
    #[test]
    fn an_unnamed_session_falls_back_to_a_readable_id() {
        let out = lines(&[event(1, Payload::SessionClosed { session: session(9) })]);
        assert_eq!(out, vec!["sess:9 closed"]);
    }

    #[test]
    fn dropped_events_are_announced_before_the_counts_they_invalidate() {
        let out = lines(&[event(5, Payload::SubscriberLagged { dropped: 12, resume_seq: 17 })]);
        assert_eq!(out, vec!["! 12 events were dropped — what follows may not add up"]);
    }

    #[test]
    fn durations_read_as_durations() {
        assert_eq!(human_ms(0), "0ms");
        assert_eq!(human_ms(999), "999ms");
        assert_eq!(human_ms(1_000), "1.0s");
        assert_eq!(human_ms(1_250), "1.2s");
        assert_eq!(human_ms(59_900), "59.9s");
        assert_eq!(human_ms(60_000), "1m00s");
        assert_eq!(human_ms(3_599_000), "59m59s");
        assert_eq!(human_ms(3_600_000), "1h00m");
        assert_eq!(human_ms(7_380_000), "2h03m");
    }

    /// The bug this module was written for: `Subscribe` has no reply, so a
    /// stream must not be built out of `exchange`. The assertion is that a
    /// subscriber which is told nothing for a while and then hears about two
    /// runs prints both, rather than failing on the silence.
    #[test]
    fn silence_is_not_an_error_and_the_events_after_it_are_printed() {
        let (duplex, mut peer) = crate::transport::loopback();
        let mut client = Client::new(duplex, artm_proto::AnyCodec::default());
        client.offer(artm_proto::Features::client_default()).expect("offer");
        let hello = peer.expect_one().expect("hello");
        peer.answer_hello(&hello, artm_proto::Features::daemon_default(), true, false)
            .expect("answer");
        client.settle().expect("settle");

        client.subscribe(Subscription::default()).expect("subscribe");
        assert!(
            matches!(peer.expect_one(), Ok(artm_proto::ClientMsg::Subscribe(_))),
            "the subscription must reach the daemon"
        );

        // Nothing said yet, which is the state v0.1.0 reported as a protocol
        // error. Then two events, then a hangup.
        peer.say(&DaemonMsg::Events(vec![started(run(1), "fix-tests")])).expect("say");
        peer.say(&DaemonMsg::Events(vec![event(
            2,
            Payload::Run(RunEvent::Finished {
                run: run(1),
                code: Some(1),
                signal: None,
                outcome: OutcomeClass::Failure,
                duration_ms: 1_500,
                worktree_dirty: false,
            }),
        )]))
        .expect("say");
        peer.close();

        let (mut out, captured) = Output::buffer();
        stream_events(&mut out, &mut client, Watcher::new())
            .expect("a closed stream is not a failure");
        assert_eq!(
            captured.lines(),
            vec![
                "00:00:01 ◌  fix-tests started",
                "00:00:02 ✗  fix-tests (1) in 1.5s",
                // Not an event, so no clock: it is this client's own last word
                // rather than something the daemon reported happening.
                "the daemon stopped"
            ]
        );
    }

    /// A refusal is the one thing on this stream that ends it non-zero: a
    /// subscription the daemon would not accept means the watcher is watching
    /// nothing.
    #[test]
    fn a_refused_subscription_ends_the_stream_with_the_daemons_own_words() {
        let (duplex, mut peer) = crate::transport::loopback();
        let mut client = Client::new(duplex, artm_proto::AnyCodec::default());
        client.offer(artm_proto::Features::client_default()).expect("offer");
        let hello = peer.expect_one().expect("hello");
        peer.answer_hello(&hello, artm_proto::Features::daemon_default(), true, false)
            .expect("answer");
        client.settle().expect("settle");
        peer.say(&DaemonMsg::Error {
            code: artm_proto::ErrorCode::Refused,
            text: "this daemon is shutting down".to_owned(),
        })
        .expect("say");

        let (mut out, _captured) = Output::buffer();
        let err = stream_events(&mut out, &mut client, Watcher::new())
            .expect_err("a refusal must be an error");
        assert!(err.to_string().contains("this daemon is shutting down"), "{err}");
    }

    /// What the verb asks for is the cheap half of the stream and nothing more.
    /// Asserted here as well as in `cli.rs` because this module is now what
    /// sends it.
    #[test]
    fn the_subscription_dash_sends_asks_for_no_terminal_content() {
        let msg = crate::cli::request(&crate::cli::Verb::Dash, None).expect("a subscription");
        let artm_proto::ClientMsg::Subscribe(sub) = msg else { panic!("not a subscription") };
        assert!(!sub.topics.contains(TopicSet::FRAMES));
        assert!(sub.topics.contains(TopicSet::RUN));
        assert!(sub.since_seq.is_none(), "a fresh watcher starts from now");
    }
}
