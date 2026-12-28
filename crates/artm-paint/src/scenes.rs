//! The screens this tool can draw, and the fixtures they are drawn from.
//!
//! A scene is a *composed* screen, built by driving artm's own interface types
//! with plausible content and then taking the buffer the compositor composed. It
//! is not a mock-up: nothing here draws a row itself, and a scene that looks
//! wrong is the real interface looking wrong.
//!
//! The fixtures are the interesting part of the file. A screenshot of an empty
//! chat tells you nothing, and one of a chat full of lorem ipsum tells you
//! something false. These are the states that are actually hard to lay out: a
//! run mid-command with output under it, a run waiting on a person, a run that
//! failed, a terminal too narrow for the content, a setup screen nobody has
//! given a key to. If a scene is comfortable at every one of those, it is
//! finished.

use artm_agent::chat::Entry;
use artm_agent::facts::{Credential, Facts, Sandbox, Workspace};
use artm_agent::screen::Ui;
use artm_core::{Size, TaskState};
use artm_grid::Cell;
use artm_term::compositor::Screen;
use artm_term::{NullBackend, TermCaps};

use crate::theme::Theme;

/// What a caller may ask to be drawn.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Scene {
    /// Every glyph this tool can draw, for checking the font itself.
    Specimen,
    /// The agent chat, mid-run, with a command and its output.
    AgentWorking,
    /// The agent chat with the model waiting on a person. The state the whole
    /// product exists to surface.
    AgentAsking,
    /// The agent chat after artm stopped the run.
    AgentFailed,
    /// The agent chat after the model said it was done.
    AgentFinished,
    /// The agent chat with nothing in it yet.
    AgentEmpty,
    /// The agent with no credential: the vendor list, which is what the
    /// interface shows instead of refusing to open.
    AgentSetup,
    /// A credential being typed at the masked prompt.
    AgentKey,
    /// A run carried on from its transcript, as the chat shows it.
    AgentResumed,
    /// `artm attach`: the sidebar with an agent in every state, across two
    /// projects, and the agent that is asking open beside it.
    Attach,
    /// The same, with the key menu open.
    AttachKeys,
    /// The same, with the dashboard open.
    AttachDashboard,
    /// The same, with a note showing as a toast over the view.
    AttachToast,
    /// The same, with the cursor on an agent in the other project.
    AttachElsewhere,
}

impl Scene {
    /// Every scene, for `--all` and for the test that draws all of them.
    pub(crate) const ALL: [Self; 14] = [
        Self::Specimen,
        Self::AgentWorking,
        Self::AgentAsking,
        Self::AgentFailed,
        Self::AgentFinished,
        Self::AgentEmpty,
        Self::AgentSetup,
        Self::AgentKey,
        Self::AgentResumed,
        Self::Attach,
        Self::AttachKeys,
        Self::AttachDashboard,
        Self::AttachToast,
        Self::AttachElsewhere,
    ];

    /// The name a caller types.
    #[must_use]
    pub(crate) const fn name(self) -> &'static str {
        match self {
            Self::Specimen => "specimen",
            Self::AgentWorking => "agent-working",
            Self::AgentAsking => "agent-asking",
            Self::AgentFailed => "agent-failed",
            Self::AgentFinished => "agent-finished",
            Self::AgentEmpty => "agent-empty",
            Self::AgentSetup => "agent-setup",
            Self::AgentKey => "agent-key",
            Self::AgentResumed => "agent-resumed",
            Self::Attach => "attach",
            Self::AttachKeys => "attach-keys",
            Self::AttachDashboard => "attach-dashboard",
            Self::AttachToast => "attach-toast",
            Self::AttachElsewhere => "attach-elsewhere",
        }
    }

    pub(crate) fn parse(s: &str) -> Result<Self, String> {
        Self::ALL.into_iter().find(|v| v.name() == s).ok_or_else(|| {
            format!("unknown scene {s:?}: expected one of {}", Self::ALL.map(Self::name).join(", "))
        })
    }

    /// Compose this scene at a size, for a terminal of a kind.
    ///
    /// `theme` reaches the *composition* and not only the rasteriser, because
    /// the agent's interface picks its brand accent from the terminal's
    /// reported background: a screen composed without being told would be the
    /// no-answer fallback, rendered in the hues of a theme it never saw. See
    /// [`Theme::appearance`].
    pub(crate) fn compose(self, size: Size, theme: Theme) -> Result<Screen, String> {
        match self {
            Self::Specimen => Ok(specimen(size)),
            Self::AgentWorking => agent(size, Fixture::Working, theme),
            Self::AgentAsking => agent(size, Fixture::Asking, theme),
            Self::AgentFailed => agent(size, Fixture::Failed, theme),
            Self::AgentFinished => agent(size, Fixture::Finished, theme),
            Self::AgentEmpty => agent(size, Fixture::Empty, theme),
            Self::AgentSetup => agent(size, Fixture::Setup, theme),
            Self::AgentKey => agent(size, Fixture::Key, theme),
            Self::AgentResumed => agent(size, Fixture::Resumed, theme),
            Self::Attach => crate::attach::compose(size, theme, crate::attach::Over::Nothing),
            Self::AttachKeys => crate::attach::compose(size, theme, crate::attach::Over::Keys),
            Self::AttachDashboard => {
                crate::attach::compose(size, theme, crate::attach::Over::Dashboard)
            }
            Self::AttachToast => crate::attach::compose(size, theme, crate::attach::Over::Toast),
            Self::AttachElsewhere => {
                crate::attach::compose(size, theme, crate::attach::Over::Elsewhere)
            }
        }
    }
}

/// A worktree the agent has been writing in, for the pane's file list and the
/// footer's diffstat -- which are the same sample, so a picture cannot show
/// them disagreeing.
fn sampled_changes() -> artm_agent::driver::Update {
    use artm_worktree::worktree::{FileChange, FileKind};
    artm_agent::driver::Update::Changes(vec![
        FileChange {
            path: "crates/artm-term/src/compositor.rs".to_owned(),
            kind: FileKind::Modified,
            lines: Some((18, 4)),
        },
        FileChange {
            path: "crates/artm-term/src/line.rs".to_owned(),
            kind: FileKind::Modified,
            lines: Some((6, 2)),
        },
        FileChange {
            path: "notes/diff-termination.md".to_owned(),
            kind: FileKind::Untracked,
            lines: None,
        },
    ])
}

/// Which transcript to put in the chat.
#[derive(Debug, Clone, Copy)]
enum Fixture {
    Working,
    Asking,
    Failed,
    Finished,
    Empty,
    Setup,
    Key,
    Resumed,
}

/// Drive the real [`Ui`] and take what it composed.
fn agent(size: Size, fixture: Fixture, theme: Theme) -> Result<Screen, String> {
    let caps = TermCaps { unicode: true, truecolor: true, ..TermCaps::minimal() };
    // A fully configured agent for every scene but the setup one, which is
    // about what the interface does when it is *not* configured.
    let facts = if matches!(fixture, Fixture::Setup) {
        // Unconfigured is nothing chosen: artm assumes no vendor and no model.
        Facts { chosen: artm_agent::facts::Chosen::NEITHER, ..Facts::default() }
    } else if matches!(fixture, Fixture::Key) {
        Facts::default()
    } else {
        Facts {
            credential: Credential::Ready {
                source: "environment variable $ANTHROPIC_API_KEY".to_owned(),
            },
            sandbox: Sandbox { name: "bubblewrap".to_owned() },
            workspace: Workspace {
                path: "/home/you/.local/share/artm/wt/artm-fix-build".into(),
                branch: "artm/fix-build".to_owned(),
                is_worktree: true,
                repo: None,
            },
            ..Facts::default()
        }
    };
    let mut ui = Ui::with_facts(size, caps, facts);
    // What the terminal would have answered. Without it the interface draws in
    // the palette it keeps for a terminal that said nothing, which is not the
    // palette any of these pictures is meant to be of.
    ui.set_appearance(theme.appearance());
    let mut backend = NullBackend::new(size);
    ui.set_task("the artm-term suite is failing on main, find out why");

    match fixture {
        Fixture::Empty => {
            ui.set_task("");
            ui.invite_task();
        }
        Fixture::Setup => {
            ui.set_task("");
            // What the binary says to a new agent with no task, setup or not.
            ui.invite_task();
        }
        Fixture::Resumed => {
            // Exactly what `--resume` puts on the screen: artm's own notes
            // about the recovery, then the conversation replayed out of the
            // transcript, then a run owing an answer to the call it was
            // making when it died.
            use artm_provider::conv::{Conversation, Message, SystemPrompt, ToolSet};
            for note in [
                "carried on from ~/.local/state/artm/runs/4242/conversation.jsonl - 5 message(s)",
                "it was interrupted mid-turn; the call it was making is still outstanding and \
                 your next message answers it",
                "the shell is a new one: nothing the previous shell exported, changed directory \
                 to, or left running has survived, and the agent has been told so",
            ] {
                ui.push(Entry::Note { text: note.to_owned() });
            }
            let mut c = Conversation::new(
                SystemPrompt::harness(ToolSet::full(), artm_shell::Budget::default().into()),
                "the artm-term suite is failing on main, find out why",
            );
            c.push_assistant(vec![
                serde_json::json!({"type": "text",
                    "text": "Looking at the failure first rather than the code."}),
                serde_json::json!({"type": "tool_use", "id": "t1", "name": "bash",
                    "input": {"command": "./scripts/test.sh artm-term"}}),
            ]);
            c.push(Message::tool_result(
                "t1",
                "test result: FAILED. 89 passed; 1 failed\n\nfailures:\n    \
                 compositor::tests::a_single_edit_on_a_blank_row_terminates",
                true,
            ));
            c.push_assistant(vec![serde_json::json!({
                "type": "tool_use", "id": "t2", "name": "ask_user",
                "input": {"question": "The fix touches `Compositor::diff`. Shall I change it?"}
            })]);
            for entry in artm_agent::chat::replay(&c) {
                ui.push(entry);
            }
            ui.apply(artm_agent::driver::Update::State(TaskState::AwaitingInput));
            ui.apply(artm_agent::driver::Update::Tokens(artm_agent::driver::Tokens {
                input: 41200,
                cached: 0,
                output: 2900,
                turns: 4,
            }));
        }
        Fixture::Key => {
            use artm_config::{Key, KeyCode};
            ui.set_task("");
            for c in "/key save".chars() {
                ui.key(Key::plain(KeyCode::Char(c)));
            }
            ui.key(Key::plain(KeyCode::Enter));
            // A plausible key length, typed. Nothing of it may be drawn.
            for c in "sk-ant-api03-not-a-real-key".chars() {
                ui.key(Key::plain(KeyCode::Char(c)));
            }
        }
        Fixture::Working => {
            replay(&mut ui);
            ui.apply(artm_agent::driver::Update::State(TaskState::Working));
            ui.apply(artm_agent::driver::Update::Tokens(artm_agent::driver::Tokens {
                input: 48210,
                cached: 0,
                output: 3904,
                turns: 6,
            }));
            ui.apply(sampled_changes());
            ui.apply(artm_agent::driver::Update::Context { used: 184_000, window: 1_000_000 });
            ui.set_elapsed(Some(std::time::Duration::from_secs(134)));
        }
        Fixture::Asking => {
            replay(&mut ui);
            // The question was put 41 seconds before the picture: the card
            // counts from when it arrived, by the interface's own clock.
            let asked = std::time::Instant::now();
            ui.set_clock(artm_agent::screen::Clock::new(move || asked));
            ui.push(Entry::Asked {
                question: "`cargo test -p artm-term` is the suite AGENT.md says to run capped. \
                           Shall I run it through scripts/test.sh instead?"
                    .to_owned(),
                options: vec![
                    "Yes, through scripts/test.sh".to_owned(),
                    "Run it directly, uncapped".to_owned(),
                    "Skip the tests for now".to_owned(),
                ],
            });
            ui.set_clock(artm_agent::screen::Clock::new(move || {
                asked + std::time::Duration::from_secs(41)
            }));
            ui.apply(artm_agent::driver::Update::State(TaskState::AwaitingInput));
            ui.apply(artm_agent::driver::Update::Tokens(artm_agent::driver::Tokens {
                input: 96400,
                cached: 0,
                output: 7150,
                turns: 11,
            }));
            ui.apply(sampled_changes());
            ui.apply(artm_agent::driver::Update::Context { used: 311_000, window: 1_000_000 });
            ui.set_elapsed(Some(std::time::Duration::from_secs(41)));
        }
        // Drawn after the match, below.
        Fixture::Finished => {}
        Fixture::Failed => {
            replay(&mut ui);
            // The end is four minutes before the picture, by the interface's
            // own clock, as the question is in the asking scene.
            let ended = std::time::Instant::now();
            ui.set_clock(artm_agent::screen::Clock::new(move || ended));
            ui.apply(artm_agent::driver::Update::State(TaskState::Failed));
            ui.push(Entry::Stopped {
                reason: "this run has taken 40 turns, which is run.max_turns = 40.".to_owned(),
            });
            ui.set_clock(artm_agent::screen::Clock::new(move || {
                ended + std::time::Duration::from_secs(4 * 60)
            }));
            ui.apply(artm_agent::driver::Update::Tokens(artm_agent::driver::Tokens {
                input: 2410000,
                cached: 0,
                output: 184000,
                turns: 212,
            }));
        }
    }
    if let Fixture::Finished = fixture {
        replay(&mut ui);
        let ended = std::time::Instant::now();
        ui.set_clock(artm_agent::screen::Clock::new(move || ended));
        ui.apply(artm_agent::driver::Update::State(TaskState::Finished));
        ui.push(Entry::Done {
            summary: "Fixed the off-by-one in Compositor::diff: the trailing run of matching \
                      cells was subtracted twice. The artm-term suite passes, 90 of 90."
                .to_owned(),
        });
        ui.set_clock(artm_agent::screen::Clock::new(move || {
            ended + std::time::Duration::from_secs(4 * 60)
        }));
    }
    ui.draw(&mut backend).map_err(|e| e.to_string())?;
    Ok(ui.screen().clone())
}

/// Put [`working_transcript`] on the screen the way a run does: each command
/// announced as running and then as done around its entry, so the pane's
/// command count and last verdict are what a real run would show beside it.
fn replay(ui: &mut Ui) {
    for entry in working_transcript() {
        if let Entry::Ran { command, .. } = &entry {
            ui.apply(artm_agent::driver::Update::Running(Some(command.clone())));
            ui.apply(artm_agent::driver::Update::Running(None));
        }
        ui.push(entry);
    }
}

/// A transcript with every shape of entry in it, in a plausible order.
fn working_transcript() -> Vec<Entry> {
    vec![
        Entry::You { text: "the artm-term suite is failing on main, find out why".to_owned() },
        Entry::Said {
            text: "Looking at the failure first rather than the code: a count that disagrees with \
                   AGENT.md is usually the document."
                .to_owned(),
        },
        Entry::Ran {
            command: "./scripts/test.sh artm-term".to_owned(),
            outcome: "[exit 101 after 12s]\n\
                      running artm-term capped at 2048 MiB\n\
                      test result: FAILED. 89 passed; 1 failed\n\
                      \n\
                      failures:\n    \
                      compositor::tests::a_single_edit_on_a_blank_row_terminates"
                .to_owned(),
            failed: true,
        },
        Entry::Said {
            text: "One test, and it is the diff's own termination property. That is the loop \
                   AGENT.md describes, so the fix is in `Compositor::diff`."
                .to_owned(),
        },
        Entry::Ran {
            command: "rg -n 'trailing run of matching cells' crates/artm-term/src/compositor.rs"
                .to_owned(),
            outcome:
                "[exit 0 after 0s]\n  741:            // subtract the trailing run of matching \
                      cells"
                    .to_owned(),
            failed: false,
        },
    ]
}

/// Every glyph the font module can draw, laid out in rows.
///
/// Not a screen artm ever shows: this one is for checking the tool rather than
/// the interface, and it is the first thing to look at when a frame comes out
/// looking wrong, because it answers "is it the font or is it the layout".
fn specimen(size: Size) -> Screen {
    let mut screen = Screen::new(size);
    let rows = [
        " !\"#$%&'()*+,-./0123456789:;<=>?",
        "@ABCDEFGHIJKLMNOPQRSTUVWXYZ[\\]^_",
        "`abcdefghijklmnopqrstuvwxyz{|}~",
        "",
        // Spaced on purpose. Box-drawing characters are *meant* to join their
        // neighbours, so a crowded specimen row shows one long tangle and tells
        // you nothing about any single glyph. Every row below reads one glyph
        // at a time; the joining is checked by the frames, where it matters.
        "lines    \u{2500} \u{2501} \u{2502} \u{2503} \u{2550} \u{2551}    corners  \u{250c} \u{2510} \u{2514} \u{2518}   \u{250f} \u{2513} \u{2517} \u{251b}   \u{2554} \u{2557} \u{255a} \u{255d}",
        "joins    \u{251c} \u{2524} \u{252c} \u{2534} \u{253c}      heavy    \u{2523} \u{252b} \u{2533} \u{253b} \u{254b}   double \u{2560} \u{2563} \u{2566} \u{2569} \u{256c}",
        "blocks   \u{2588} \u{2580} \u{2584} \u{258c} \u{2590} \u{2581} \u{2594} \u{258f} \u{2595}  shades   \u{2591} \u{2592} \u{2593}",
        "states   \u{25cf} \u{25cb} \u{25d0} \u{25cc} \u{25cd} \u{2298} \u{25c6} \u{25c7}  marks    \u{2713} \u{2717} \u{00d7} \u{00b1} \u{2022} \u{00b7} \u{2026}",
        "arrows   \u{2192} \u{2190} \u{2191} \u{2193} \u{00bb} \u{00ab} \u{203a} \u{2039}  points   \u{25b8} \u{25c2} \u{25be} \u{25b4}",
        "",
        "colours below: 0-7 then 8-15, foreground then background",
    ];
    for (r, text) in rows.iter().enumerate() {
        screen.write_str(0, u16::try_from(r).unwrap_or(0), text, Cell::BLANK);
    }
    // The palette, so a theme change is visible at a glance.
    let base = u16::try_from(rows.len()).unwrap_or(0) + 1;
    for i in 0..16u8 {
        let col = u16::from(i) * 4;
        screen.write_str(
            col,
            base,
            &format!("{i:>3} "),
            Cell { fg: artm_grid::Color::indexed(i), ..Cell::BLANK },
        );
        screen.write_str(
            col,
            base + 1,
            "    ",
            Cell { bg: artm_grid::Color::indexed(i), ..Cell::BLANK },
        );
    }
    screen
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every scene has to compose at the sizes somebody will ask for, including
    /// the narrow one — a scene that panics at 80 columns is a scene nobody can
    /// use to check the narrow case, which is the case that is usually wrong.
    #[test]
    fn every_scene_composes_at_every_width_worth_drawing() {
        for scene in Scene::ALL {
            for cols in [60u16, 80, 120, 200] {
                let size = Size::new(cols, 36);
                scene
                    .compose(size, Theme::Dark)
                    .unwrap_or_else(|e| panic!("{} at {cols} columns: {e}", scene.name()));
            }
        }
    }

    #[test]
    fn a_scene_name_round_trips() {
        for scene in Scene::ALL {
            assert_eq!(Scene::parse(scene.name()), Ok(scene));
        }
        assert!(Scene::parse("nope").is_err());
    }

    /// The composed screen is the size it was asked for, or the picture is of a
    /// different layout than the one being judged.
    #[test]
    fn a_composed_scene_is_the_size_it_was_asked_for() {
        let size = Size::new(100, 30);
        let screen = Scene::AgentAsking.compose(size, Theme::Dark).expect("composed");
        assert_eq!(screen.size(), size);
    }
}
