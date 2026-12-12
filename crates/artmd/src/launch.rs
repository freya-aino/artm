//! The production launcher: a real sandboxed bash, a real model call.
//!
//! This is the assembly `artm-run`'s module doc describes from the other side.
//! Five crates meet here and none of them knows about the others:
//!
//! ```text
//! artm-config  -> RunSettings            what the user asked for
//! artm-sandbox -> LaunchSpec             what the shell may reach
//! artm-shell   -> ShellPlan, AgentShell  the framed bash
//! artm-pty     -> PtyHandle              the fork
//! artm-provider-> AnthropicProvider      the model call
//! artm-run     -> drive()                the loop over all of it
//! ```
//!
//! Each run gets **its own [`PtySupervisor`]**. The daemon's supervisor owns
//! the panes a user types into; a run's shell is a different thing with a
//! different lifetime, and `artm-shell`'s driver wants `&mut` on the supervisor
//! for the length of a turn. One supervisor per run keeps that borrow inside
//! the run's own task, which is also what keeps the no-locking invariant from
//! coming under pressure.
//!
//! ## What the pane shows
//!
//! Not the shell's raw pty bytes. The run's shell lives inside a sandbox and
//! its output is *framed* — `artm-shell`'s decoder reads it to find where one
//! turn's output ends and the next begins — so forwarding those bytes to a
//! terminal would put framing records on a user's screen. The pane shows the
//! turn transcript instead: the command the model chose, then
//! [`render_outcome`](artm_run::render_outcome)'s account of what happened,
//! which is the same text the model itself is shown. A user reading the pane
//! sees what the model sees.
//!
//! ## What this cannot be tested against
//!
//! A real run forks bash inside bubblewrap and makes an HTTPS call to
//! Anthropic. There is no test here and there cannot be a useful one — which
//! is the whole reason [`crate::runs::Launcher`] exists as a trait. What *is*
//! tested is everything above it: see `crate::daemon`'s tests, which drive runs
//! through a scripted launcher.

use std::rc::Rc;
use std::time::{Duration, Instant};

use artm_core::{Confidence, Error, OutcomeClass, Result, TaskState};
use artm_proto::Reason;
use artm_provider::{AnthropicProvider, Conversation, SystemPrompt};
use artm_pty::{LinuxPtySupervisor, PtyConfig, PtySupervisor};
use artm_run::{DriverShell, Run, RunSettings, Shape, ShellSide as _, Step};
use artm_shell::{AgentShell, ShellDriver};
use tokio::sync::mpsc;

use crate::runs::{Control, Deferred, LaunchRequest, Launcher, Spawned, Update};

/// How long a run's shell gets to reach its first prompt.
///
/// A turn dispatched before the first prompt is typed into a half-started
/// shell, which is how a shell gets wedged. Ten seconds is generous for `bash
/// --rcfile`; what it bounds is the case where the rc file was never sourced,
/// and the error says so.
const READY_TIMEOUT: Duration = Duration::from_secs(10);

/// A guard against a bug in this crate, not a policy knob.
///
/// The policy ceiling is `run.max_turns`, enforced in `artm-run`'s `Limits`. A
/// loop that ignored it would spend a user's money on artm's mistake.
const MAX_STEPS: u32 = 10_000;

/// Builds and drives real runs.
pub struct RealLauncher {
    cfg: Rc<artm_config::Loaded>,
    updates: mpsc::UnboundedSender<Update>,
    /// Answers to requests the daemon could not answer on its own thread.
    deferred: mpsc::UnboundedSender<Deferred>,
    /// Where each run's directory goes, under the state directory.
    runs_dir: std::path::PathBuf,
}

impl std::fmt::Debug for RealLauncher {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RealLauncher").field("runs_dir", &self.runs_dir).finish_non_exhaustive()
    }
}

impl RealLauncher {
    #[must_use]
    pub fn new(
        cfg: Rc<artm_config::Loaded>,
        updates: mpsc::UnboundedSender<Update>,
        deferred: mpsc::UnboundedSender<Deferred>,
        state_dir: &std::path::Path,
    ) -> Self {
        Self { cfg, updates, deferred, runs_dir: state_dir.join("runs") }
    }
}

impl Launcher for RealLauncher {
    /// One request to the provider, answered when it comes back.
    ///
    /// The provider is built the same way a run builds it — the same config,
    /// the same credential, the same HTTP client settings — because a check
    /// that constructed its own would be checking something else. The seed is a
    /// constant here: it only perturbs retry jitter, and a probe does not
    /// retry.
    fn probe(
        &mut self,
        to: artm_core::ClientId,
        mut status: artm_proto::ProviderStatus,
        credential: artm_provider::Credential,
    ) -> Result<()> {
        let anthropic = artm_run::settings::anthropic_config(&self.cfg.config.provider)?;
        let provider = AnthropicProvider::new(anthropic, credential, 0)?;
        let deferred = self.deferred.clone();
        tokio::task::spawn_local(async move {
            let (outcome, latency) = provider.probe().await;
            status.probe = Some(artm_proto::ProbeReport {
                verdict: verdict_of(&outcome),
                detail: outcome.describe(),
                latency_ms: u64::try_from(latency.as_millis()).unwrap_or(u64::MAX),
            });
            tracing::info!(
                verdict = ?verdict_of(&outcome),
                latency_ms = latency.as_millis(),
                "a provider probe finished"
            );
            // A client that hung up while waiting is not an error: the send
            // fails or `dispatch` drops it, and either way nobody is owed
            // anything.
            let _ = deferred.send(Deferred {
                to,
                msg: artm_proto::DaemonMsg::ProviderStatus(Box::new(status)),
            });
        });
        Ok(())
    }

    fn launch(&mut self, req: &LaunchRequest) -> Result<Spawned> {
        // Everything that can fail *before* anything is forked happens here, on
        // the caller's thread, so a run that cannot start fails at `artm run`
        // with a sentence rather than appearing and dying.
        let settings = RunSettings::from_config(&self.cfg.config);
        let credential = artm_run::resolve_credential(&self.cfg.config.provider.credential)?;
        let anthropic = artm_run::settings::anthropic_config(&self.cfg.config.provider)?;
        let requirement = match self.cfg.config.sandbox.profile {
            artm_config::schema::SandboxProfile::None => artm_sandbox::Requirement::Disabled,
            artm_config::schema::SandboxProfile::Bubblewrap => artm_sandbox::Requirement::Preferred,
        };
        let backend = artm_sandbox::detect(requirement)?;
        let run_dir = self.runs_dir.join(req.run.to_string());
        let launched = artm_run::plan_shell(
            &req.cwd,
            &run_dir,
            &settings,
            None,
            req.size.cols,
            backend.as_ref(),
        )?;

        let (control_tx, control_rx) = mpsc::unbounded_channel::<Control>();
        let updates = self.updates.clone();
        let prompt = req.prompt.clone();
        let run_id = req.run;
        let cwd = req.cwd.clone();
        let size = req.size;
        let seed = req.run.to_string().len() as u64;

        tokio::task::spawn_local(async move {
            let outcome = drive_run(
                run_id, settings, anthropic, credential, seed, launched, cwd, size, prompt,
                control_rx, &updates,
            )
            .await;
            if let Err(e) = outcome {
                // A run that broke is a fact about the run, so it goes down the
                // update channel rather than only into the log.
                tracing::error!(run = %run_id, error = %e, "a run ended in an artm error");
                let _ = updates.send(Update::Failed { run: run_id, reason: e.to_string() });
            }
        });

        Ok(Spawned { control: Some(control_tx) })
    }
}

/// artm-provider's verdict as the wire's.
///
/// A translation rather than one shared type, because `artm-proto` does not
/// depend on `artm-provider` and should not: the wire's vocabulary outlives any
/// one backend's.
const fn verdict_of(outcome: &artm_provider::ProbeOutcome) -> artm_proto::ProbeVerdict {
    use artm_proto::ProbeVerdict as V;
    use artm_provider::ProbeOutcome as O;
    match outcome {
        O::Accepted { .. } => V::Accepted,
        O::NotImplemented { .. } => V::NotImplemented,
        O::Unauthorized { .. } => V::Unauthorized,
        O::ModelRejected { .. } => V::ModelRejected,
        O::Unreachable { .. } => V::Unreachable,
    }
}

/// One run, from fork to last turn.
#[allow(clippy::too_many_arguments)]
async fn drive_run(
    run_id: artm_core::RunId,
    settings: RunSettings,
    anthropic: artm_provider::AnthropicConfig,
    credential: artm_provider::Credential,
    seed: u64,
    launched: artm_run::LaunchedShell,
    cwd: std::path::PathBuf,
    size: artm_core::Size,
    prompt: String,
    mut control: mpsc::UnboundedReceiver<Control>,
    updates: &mpsc::UnboundedSender<Update>,
) -> Result<()> {
    let say = |u: Update| {
        let _ = updates.send(u);
    };

    // The fork. From here on a failure has to tear down a child, which is why
    // everything fallible that does not need one happened before it.
    let mut sup = LinuxPtySupervisor::new();
    let mut pty = PtyConfig::new(launched.spec.program()?.clone(), &launched.spec.host_cwd, size);
    pty.argv = launched.spec.argv.clone();
    pty.env = launched.spec.host_env.clone();
    let handle = sup.spawn(&pty)?;

    let shell = AgentShell::attach(&sup, handle, launched.plan.clone());
    let driver =
        ShellDriver::attach(&sup, shell, launched.ctl, artm_shell::DriverConfig::default())?;
    let mut side = DriverShell::new(driver, sup);
    side.wait_until_ready(READY_TIMEOUT).await?;

    let mut provider = AnthropicProvider::new(anthropic, credential, seed)?;
    let shape = Shape::default();
    let system = SystemPrompt::harness(shape.tools, Shape::brief(settings.budget));
    let conversation = Conversation::new(system, prompt);
    let mut run = Run::new(run_id, settings, conversation, Instant::now());

    say(Update::State {
        run: run_id,
        to: TaskState::Working,
        confidence: Confidence::Certain,
        reason: Reason::Starting,
    });
    say(Update::Output {
        run: run_id,
        bytes: format!("artm: run {run_id} working in {}\r\n", cwd.display()).into_bytes(),
    });

    // The loop. One turn at a time rather than `artm_run::drive`, because the
    // daemon has two things to do between turns that the library loop knows
    // nothing about: publish what happened, and honour a control message that
    // arrived while the turn was in flight.
    for _ in 0..MAX_STEPS {
        // A kill between turns is honoured before spending another model call.
        match control.try_recv() {
            Ok(Control::Kill) => {
                let _ = side.interrupt(artm_shell::InterruptLevel::Kill);
                run.kill("the user killed this run");
                say(Update::State {
                    run: run_id,
                    to: TaskState::Killed,
                    confidence: Confidence::Certain,
                    reason: Reason::Exited { code: None, signal: None },
                });
                return Ok(());
            }
            Ok(Control::Interrupt) => {
                let _ = side.interrupt(artm_shell::InterruptLevel::Int);
            }
            Ok(Control::Answer(text)) => {
                run.answer(text, Instant::now())?;
            }
            Err(mpsc::error::TryRecvError::Empty) => {}
            Err(mpsc::error::TryRecvError::Disconnected) => {}
        }

        let step =
            artm_run::step(&mut run, &mut provider, &mut side, shape, Instant::now()).await?;
        for event in side.drain_events() {
            tracing::debug!(run = %run_id, ?event, "shell event");
        }
        match step {
            Step::Continued { state, .. } => {
                say(Update::State {
                    run: run_id,
                    to: state,
                    confidence: Confidence::Certain,
                    reason: Reason::Exited { code: None, signal: None },
                });
                // `description` is the one line `artm-run` writes for the
                // roster — what you read when you glance at six agents at
                // once. The pane gets the same line, which keeps the pane and
                // the roster from being able to disagree.
                say(Update::Output {
                    run: run_id,
                    bytes: format!("artm: {}\r\n", run.description()).into_bytes(),
                });
            }
            Step::Suspended { question, .. } => {
                say(Update::Output {
                    run: run_id,
                    bytes: format!("artm: {question}\r\n").into_bytes(),
                });
                say(Update::Asked { run: run_id, question });
                // The run is the user's turn now. Waiting on the channel here
                // is the whole point of `AwaitingInput`: no model call, no
                // command, nothing spent until somebody answers.
                match control.recv().await {
                    None | Some(Control::Kill) => {
                        say(Update::State {
                            run: run_id,
                            to: TaskState::Killed,
                            confidence: Confidence::Certain,
                            reason: Reason::Exited { code: None, signal: None },
                        });
                        return Ok(());
                    }
                    Some(Control::Interrupt) => {}
                    Some(Control::Answer(text)) => run.answer(text, Instant::now())?,
                }
            }
            Step::Finished { summary, .. } => {
                say(Update::Finished {
                    run: run_id,
                    summary,
                    outcome: OutcomeClass::Success,
                    code: Some(0),
                });
                return Ok(());
            }
            Step::Stopped { state, reason, .. } => {
                say(match state {
                    TaskState::Killed => Update::Failed { run: run_id, reason },
                    _ => Update::Failed { run: run_id, reason },
                });
                return Ok(());
            }
        }
    }
    Err(Error::Unsupported(format!(
        "run {run_id} took {MAX_STEPS} turns without stopping, which is a bug in artm rather \
         than a run worth continuing"
    )))
}
