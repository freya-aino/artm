//! Turning a harness spec plus a request into something artm can spawn.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use artm_config::schema::{CwdPolicy, HarnessSpec, McpServerSpec, MonitorConfig};
use artm_core::{Error, Result, Size};
use artm_pty::{PtyConfig, Signal};

use crate::classify::RuleClassifier;
use crate::mcp;
use crate::template::{Vars, expand, expand_all};

/// What the user asked for.
#[derive(Debug, Clone, Default)]
pub struct RunRequest {
    pub harness: String,
    pub label: Option<String>,
    pub prompt: Option<String>,
    pub extra_args: Vec<String>,
    pub workspace_root: PathBuf,
    pub workspace_name: String,
    pub worktree_path: Option<PathBuf>,
    pub branch: Option<String>,
    pub session_name: String,
    pub session_cwd: PathBuf,
    /// Per-run scratch directory, created before spawn and GC'd with the run.
    pub run_dir: PathBuf,
    pub run_id: String,
    pub pane_id: String,
    pub size: Size,
    /// Path to the `artm` binary, for the pooled-MCP shim.
    pub artm_bin: String,
}

/// A harness resolved for one run: everything needed to spawn, plus how to read
/// the resulting pane.
pub struct Prepared {
    pub pty: PtyConfig,
    /// Files to write before exec, as `(path, contents, mode)`.
    pub files: Vec<(PathBuf, String, Option<u32>)>,
    /// Bytes to write to the child before handing over the PTY.
    pub stdin: Option<String>,
    pub classifier: RuleClassifier,
    /// MCP server ids actually injected, recorded on the run for forensics.
    pub mcp_servers: Vec<String>,
    pub kill_signal: Signal,
    pub kill_grace: std::time::Duration,
    /// Non-fatal problems: a skipped server, an unknown optional one.
    pub warnings: Vec<String>,
}

impl std::fmt::Debug for Prepared {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Prepared")
            .field("argv", &self.pty.argv)
            .field("cwd", &self.pty.cwd)
            .field("files", &self.files.len())
            .field("mcp_servers", &self.mcp_servers)
            .field("warnings", &self.warnings)
            .finish_non_exhaustive()
    }
}

/// Build the template variables for a run.
///
/// Every variable a harness may reference is defined here, and nowhere else, so
/// the set in `docs/spec/10-harness.md` has exactly one implementation.
#[must_use]
pub fn vars_for(req: &RunRequest, cwd: &Path) -> Vars {
    let mut v = Vars::new();
    v.insert("workspace_root", req.workspace_root.to_string_lossy());
    v.insert("workspace_name", &req.workspace_name);
    v.insert(
        "worktree_path",
        req.worktree_path.as_ref().map_or_else(
            || req.workspace_root.to_string_lossy().into_owned(),
            |p| p.to_string_lossy().into_owned(),
        ),
    );
    v.insert("branch", req.branch.clone().unwrap_or_default());
    v.insert("session_name", &req.session_name);
    v.insert("pane_id", &req.pane_id);
    v.insert("run_id", &req.run_id);
    v.insert("run_dir", req.run_dir.to_string_lossy());
    v.insert("cwd", cwd.to_string_lossy());
    v.insert("label", req.label.clone().unwrap_or_default());
    v.insert("prompt", req.prompt.clone().unwrap_or_default());
    v.insert("extra_args", req.extra_args.join(" "));
    v.insert("artm_bin", &req.artm_bin);
    v
}

/// Resolve the working directory from the policy.
fn resolve_cwd(spec: &HarnessSpec, req: &RunRequest) -> Result<PathBuf> {
    Ok(match spec.cwd_policy {
        CwdPolicy::Session => req.session_cwd.clone(),
        CwdPolicy::Workspace => req.workspace_root.clone(),
        // Falling back to the workspace root rather than failing: a session
        // without a worktree is perfectly normal.
        CwdPolicy::Worktree => {
            req.worktree_path.clone().unwrap_or_else(|| req.workspace_root.clone())
        }
        CwdPolicy::Fixed => spec.cwd_fixed.clone().ok_or_else(|| {
            Error::Config("cwd_policy is \"fixed\" but cwd_fixed is not set".into())
        })?,
    })
}

fn parse_signal(name: &str) -> Result<Signal> {
    Ok(match name.trim().to_ascii_uppercase().trim_start_matches("SIG") {
        "INT" => Signal::Int,
        "TERM" => Signal::Term,
        "HUP" => Signal::Hup,
        "KILL" => Signal::Kill,
        "QUIT" => Signal::Quit,
        other => return Err(Error::Config(format!("unknown signal {other:?}"))),
    })
}

/// Prepare a run.
///
/// Fails rather than launching a half-configured agent: a missing required MCP
/// server, an unresolvable template variable or a bad regex all stop here, where
/// the error can name the harness file.
pub fn prepare(
    spec: &HarnessSpec,
    req: &RunRequest,
    registry: &BTreeMap<String, McpServerSpec>,
    monitor: &MonitorConfig,
) -> Result<Prepared> {
    if spec.command.is_empty() {
        return Err(Error::Config(format!("harness {:?} has no command", req.harness)));
    }

    let cwd = resolve_cwd(spec, req)?;
    let vars = vars_for(req, &cwd);

    let selected = mcp::select(registry, &spec.mcp)?;
    let (servers, mut warnings) = mcp::resolve(
        &selected,
        &spec.supports_transports,
        &req.artm_bin,
        &req.run_id,
        &vars,
    )?;
    // A required server skipped for transport reasons is still missing.
    for required in &spec.mcp.required {
        if !servers.iter().any(|s| &s.id == required) {
            return Err(Error::Config(format!(
                "harness {:?} requires MCP server {required:?}, which could not be prepared",
                req.harness
            )));
        }
    }

    let injection = mcp::inject(&spec.mcp, &servers, &vars)?;

    let command = expand(&spec.command, &vars)?;
    let mut argv: Vec<std::ffi::OsString> = vec![command.into()];
    for arg in expand_all(&spec.args, &vars)? {
        // `${extra_args}` expands to a single space-joined string; splitting it
        // here is what makes `artm agent new claude -- --foo bar` behave as typed.
        if arg.is_empty() {
            continue;
        }
        if spec.args.iter().any(|a| a.trim() == "${extra_args}") && arg == req.extra_args.join(" ") {
            argv.extend(req.extra_args.iter().map(Into::into));
        } else {
            argv.push(arg.into());
        }
    }
    argv.extend(injection.args.iter().map(Into::into));

    let mut env: Vec<(std::ffi::OsString, std::ffi::OsString)> = Vec::new();
    for (k, v) in &spec.env {
        env.push((k.clone().into(), expand(v, &vars)?.into()));
    }
    for (k, v) in &injection.env {
        env.push((k.clone().into(), v.clone().into()));
    }
    // Let an agent (and any tool it spawns) find this run.
    env.push(("ARTM_RUN_ID".into(), req.run_id.clone().into()));
    env.push(("ARTM_SESSION".into(), req.session_name.clone().into()));
    if let Some(label) = &req.label {
        env.push(("ARTM_LABEL".into(), label.clone().into()));
    }

    let classifier = RuleClassifier::new(spec, monitor)?;
    if classifier.scan_tail_lines() == 0 {
        warnings.push(format!(
            "harness {:?} has scan_tail_lines = 0, so no state rule can ever match",
            req.harness
        ));
    }

    Ok(Prepared {
        pty: PtyConfig {
            argv,
            cwd,
            env,
            env_clear: false,
            size: req.size,
            term: "xterm-256color".to_owned(),
        },
        files: injection.files,
        stdin: injection.stdin,
        classifier,
        mcp_servers: servers.iter().map(|s| s.id.clone()).collect(),
        kill_signal: parse_signal(&spec.kill_signal)?,
        kill_grace: spec.kill_grace.to_duration(),
        warnings,
    })
}

/// Write the files a prepared run needs, creating `run_dir` first.
pub fn write_files(prepared: &Prepared) -> Result<()> {
    for (path, contents, mode) in &prepared.files {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(Error::Io)?;
        }
        std::fs::write(path, contents).map_err(Error::Io)?;
        if let Some(m) = mode {
            // MCP config can carry tokens, so an explicit mode is honoured rather
            // than left to the umask.
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(*m))
                .map_err(Error::Io)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use artm_config::schema::{
        Announce, DeliverKind, DeliverSpec, HarnessMcp, Millis, RenderSpec, StateRule, StateSpec,
    };
    use artm_core::TaskState;

    fn req() -> RunRequest {
        RunRequest {
            harness: "claude".into(),
            label: Some("fix the flaky test".into()),
            extra_args: vec!["--verbose".into(), "--model".into(), "opus".into()],
            workspace_root: "/src/proj".into(),
            workspace_name: "proj".into(),
            worktree_path: Some("/wt/proj/feat-auth".into()),
            branch: Some("feat/auth".into()),
            session_name: "feat-auth".into(),
            session_cwd: "/src/proj".into(),
            run_dir: "/state/runs/55".into(),
            run_id: "55".into(),
            pane_id: "30".into(),
            size: Size::new(120, 40),
            artm_bin: "/usr/bin/artm".into(),
            ..Default::default()
        }
    }

    fn spec() -> HarnessSpec {
        HarnessSpec {
            display: "Claude Code".into(),
            command: "claude".into(),
            args: vec!["${extra_args}".into()],
            env: BTreeMap::from([("CLAUDE_LABEL".to_owned(), "${label}".to_owned())]),
            cwd_policy: CwdPolicy::Worktree,
            kill_signal: "SIGINT".into(),
            kill_grace: Millis(3000),
            state: StateSpec {
                rule: vec![StateRule {
                    name: "prompt".into(),
                    priority: 100,
                    state: TaskState::AwaitingInput,
                    when_regex: Some(r"(?m)^\s*>\s*$".into()),
                    ..Default::default()
                }],
                ..Default::default()
            },
            ..Default::default()
        }
    }

    fn registry() -> BTreeMap<String, McpServerSpec> {
        BTreeMap::from([(
            "fs".to_owned(),
            McpServerSpec {
                transport: "stdio".into(),
                command: Some("npx".into()),
                args: vec!["-y".into(), "@mcp/fs".into(), "${workspace_root}".into()],
                tags: vec!["default".into()],
                ..Default::default()
            },
        )])
    }

    #[test]
    fn a_minimal_harness_prepares_an_argv_and_cwd() {
        let p = prepare(&spec(), &req(), &BTreeMap::new(), &MonitorConfig::default()).unwrap();
        assert_eq!(p.pty.argv[0], "claude");
        assert_eq!(p.pty.cwd, PathBuf::from("/wt/proj/feat-auth"), "worktree policy");
        assert_eq!(p.kill_signal, Signal::Int);
        assert_eq!(p.kill_grace, std::time::Duration::from_secs(3));
    }

    /// `artm agent new claude -- --foo bar` must reach the agent as two
    /// arguments, not one string.
    #[test]
    fn extra_args_are_passed_as_separate_arguments() {
        let p = prepare(&spec(), &req(), &BTreeMap::new(), &MonitorConfig::default()).unwrap();
        let args: Vec<String> =
            p.pty.argv[1..].iter().map(|a| a.to_string_lossy().into_owned()).collect();
        assert_eq!(args, vec!["--verbose", "--model", "opus"]);
    }

    #[test]
    fn env_is_expanded_and_run_identity_is_exported() {
        let p = prepare(&spec(), &req(), &BTreeMap::new(), &MonitorConfig::default()).unwrap();
        let env: BTreeMap<String, String> = p
            .pty
            .env
            .iter()
            .map(|(k, v)| (k.to_string_lossy().into_owned(), v.to_string_lossy().into_owned()))
            .collect();
        assert_eq!(env["CLAUDE_LABEL"], "fix the flaky test");
        assert_eq!(env["ARTM_RUN_ID"], "55");
        assert_eq!(env["ARTM_SESSION"], "feat-auth");
        assert_eq!(env["ARTM_LABEL"], "fix the flaky test");
    }

    #[test]
    fn each_cwd_policy_resolves_to_the_right_directory() {
        for (policy, expected) in [
            (CwdPolicy::Worktree, "/wt/proj/feat-auth"),
            (CwdPolicy::Workspace, "/src/proj"),
            (CwdPolicy::Session, "/src/proj"),
        ] {
            let s = HarnessSpec { cwd_policy: policy, ..spec() };
            let p = prepare(&s, &req(), &BTreeMap::new(), &MonitorConfig::default()).unwrap();
            assert_eq!(p.pty.cwd, PathBuf::from(expected), "{policy:?}");
        }
    }

    #[test]
    fn a_worktree_policy_without_a_worktree_falls_back_to_the_workspace() {
        let mut r = req();
        r.worktree_path = None;
        let p = prepare(&spec(), &r, &BTreeMap::new(), &MonitorConfig::default()).unwrap();
        assert_eq!(p.pty.cwd, PathBuf::from("/src/proj"), "a session without a worktree is normal");
    }

    #[test]
    fn a_fixed_policy_without_a_path_is_a_config_error() {
        let s = HarnessSpec { cwd_policy: CwdPolicy::Fixed, cwd_fixed: None, ..spec() };
        assert!(prepare(&s, &req(), &BTreeMap::new(), &MonitorConfig::default()).is_err());
    }

    #[test]
    fn a_harness_with_no_command_is_refused() {
        let s = HarnessSpec { command: String::new(), ..spec() };
        let err = prepare(&s, &req(), &BTreeMap::new(), &MonitorConfig::default())
            .unwrap_err()
            .to_string();
        assert!(err.contains("no command"), "{err}");
    }

    /// The end-to-end harness story: select servers, render, write a file, name
    /// it with a flag.
    #[test]
    fn mcp_config_is_rendered_written_and_announced() {
        let mut s = spec();
        s.mcp = HarnessMcp {
            wants: vec!["tag:default".into()],
            required: vec!["fs".into()],
            render: vec![RenderSpec {
                name: "cfg".into(),
                template: r#"{"mcpServers":{${servers}}}"#.into(),
                server_stdio: r#"${name|json}:{"command":${command|json},"args":${args}}"#.into(),
                server_http: String::new(),
                separator: ",".into(),
            }],
            deliver: vec![DeliverSpec {
                render: "cfg".into(),
                kind: DeliverKind::File { path: "${run_dir}/mcp.json".into(), mode: Some("0600".into()) },
                announce: Announce::Flag { flag: "--mcp-config".into(), value: "${path}".into() },
            }],
        };

        let p = prepare(&s, &req(), &registry(), &MonitorConfig::default()).unwrap();
        assert_eq!(p.mcp_servers, vec!["fs".to_owned()]);
        assert_eq!(p.files.len(), 1);
        let (path, contents, mode) = &p.files[0];
        assert_eq!(path, &PathBuf::from("/state/runs/55/mcp.json"));
        assert_eq!(*mode, Some(0o600));
        let json: serde_json::Value = serde_json::from_str(contents).unwrap();
        assert_eq!(json["mcpServers"]["fs"]["args"][2], "/src/proj");

        let args: Vec<String> =
            p.pty.argv[1..].iter().map(|a| a.to_string_lossy().into_owned()).collect();
        assert!(
            args.windows(2).any(|w| w[0] == "--mcp-config" && w[1] == "/state/runs/55/mcp.json"),
            "the flag must follow the extra args: {args:?}"
        );
    }

    #[test]
    fn a_required_server_that_cannot_be_prepared_refuses_the_launch() {
        let mut s = spec();
        s.supports_transports = vec!["http".into()];
        s.mcp = HarnessMcp {
            wants: vec!["fs".into()],
            required: vec!["fs".into()],
            ..Default::default()
        };
        let err = prepare(&s, &req(), &registry(), &MonitorConfig::default())
            .unwrap_err()
            .to_string();
        assert!(err.contains("fs"), "{err}");
        assert!(
            err.contains("could not be prepared"),
            "a required server skipped for transport reasons is still missing: {err}"
        );
    }

    #[test]
    fn an_unresolvable_template_variable_fails_before_spawning() {
        let mut s = spec();
        s.args = vec!["${no_such_variable}".into()];
        assert!(prepare(&s, &req(), &BTreeMap::new(), &MonitorConfig::default()).is_err());
    }

    #[test]
    fn an_unknown_kill_signal_is_a_config_error() {
        let s = HarnessSpec { kill_signal: "SIGBANANA".into(), ..spec() };
        assert!(prepare(&s, &req(), &BTreeMap::new(), &MonitorConfig::default()).is_err());
    }

    #[test]
    fn signal_names_parse_with_or_without_the_sig_prefix() {
        assert_eq!(parse_signal("SIGINT").unwrap(), Signal::Int);
        assert_eq!(parse_signal("int").unwrap(), Signal::Int);
        assert_eq!(parse_signal("TERM").unwrap(), Signal::Term);
        assert!(parse_signal("nope").is_err());
    }

    #[test]
    fn a_zero_scan_tail_warns_because_no_rule_could_ever_match() {
        let mut s = spec();
        s.state.scan_tail_lines = 0;
        let p = prepare(&s, &req(), &BTreeMap::new(), &MonitorConfig::default()).unwrap();
        assert!(p.warnings.iter().any(|w| w.contains("scan_tail_lines")), "{:?}", p.warnings);
    }

    #[test]
    fn files_are_written_with_their_mode() {
        let dir = std::env::temp_dir().join(format!("artm-harness-{}", std::process::id()));
        std::fs::remove_dir_all(&dir).ok();

        let mut s = spec();
        s.mcp = HarnessMcp {
            render: vec![RenderSpec { name: "r".into(), template: "{}".into(), ..Default::default() }],
            deliver: vec![DeliverSpec {
                render: "r".into(),
                kind: DeliverKind::File {
                    path: format!("{}/mcp.json", dir.display()),
                    mode: Some("0600".into()),
                },
                announce: Announce::None,
            }],
            ..Default::default()
        };
        let p = prepare(&s, &req(), &BTreeMap::new(), &MonitorConfig::default()).unwrap();
        write_files(&p).expect("writing should create the directory");

        let file = dir.join("mcp.json");
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "{}");
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&file).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "config that can carry tokens must not be world-readable");
        std::fs::remove_dir_all(&dir).ok();
    }
}
