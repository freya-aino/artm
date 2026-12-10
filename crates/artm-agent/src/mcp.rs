//! The MCP broker.
//!
//! artm holds **one** registry of MCP servers and injects it into each agent.
//! The thing that makes this work across vendors without hardcoding any of them
//! is splitting injection into two primitives:
//!
//! - **render** turns the selected servers into bytes (a JSON document, an
//!   environment value, a per-server fragment);
//! - **deliver** gets those bytes to the agent (a file plus a flag, an env var, a
//!   repeated flag) and *announces* where they went.
//!
//! Every real agent CLI is some combination of those two, so a new one is a TOML
//! file rather than a code change.
//!
//! artm is deliberately **not** an MCP server itself in this pass. For pooled
//! servers it inserts `artm mcp-shim` as the agent's command — a plain JSON-RPC
//! stdio relay, which needs no MCP SDK and therefore keeps the daemon free of an
//! async runtime.

use std::collections::BTreeMap;
use std::path::PathBuf;

use artm_config::schema::{
    Announce, DeliverKind, DeliverSpec, HarnessMcp, McpPool, McpServerSpec, RenderSpec,
};
use artm_core::{Error, Result};

use crate::template::{Vars, expand};

/// One server selected for a run, with its command already resolved — which for
/// a pooled server means the shim rather than the real command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedServer {
    pub id: String,
    pub transport: String,
    pub command: Option<String>,
    pub args: Vec<String>,
    pub env: BTreeMap<String, String>,
    pub url: Option<String>,
    pub headers: BTreeMap<String, String>,
    pub pool: McpPool,
    /// True when `command` is `artm mcp-shim` rather than the server's own.
    pub via_shim: bool,
}

/// Select the servers a harness wants.
///
/// `wants` entries are evaluated in order: an id, `tag:<t>`, `*` for everything,
/// or `!<id>` to subtract. Order matters, so `["*", "!postgres-dev"]` means
/// "everything except that one".
pub fn select<'a>(
    registry: &'a BTreeMap<String, McpServerSpec>,
    mcp: &HarnessMcp,
) -> Result<Vec<(&'a String, &'a McpServerSpec)>> {
    let mut chosen: Vec<&String> = Vec::new();
    for want in &mcp.wants {
        if let Some(id) = want.strip_prefix('!') {
            chosen.retain(|c| c.as_str() != id);
        } else if want == "*" {
            for id in registry.keys() {
                if !chosen.contains(&id) {
                    chosen.push(id);
                }
            }
        } else if let Some(tag) = want.strip_prefix("tag:") {
            for (id, spec) in registry {
                if spec.tags.iter().any(|t| t == tag) && !chosen.contains(&id) {
                    chosen.push(id);
                }
            }
        } else {
            match registry.get_key_value(want) {
                Some((id, _)) if !chosen.contains(&id) => chosen.push(id),
                Some(_) => {}
                None => {
                    // A missing optional server is a warning the caller surfaces,
                    // not a failure: losing an unrelated tool should not stop an
                    // agent launching.
                    tracing::warn!(server = %want, "harness wants an unknown MCP server");
                }
            }
        }
    }

    for required in &mcp.required {
        if !chosen.iter().any(|id| id.as_str() == required) {
            return Err(Error::Config(format!(
                "harness requires MCP server {required:?}, which is not configured"
            )));
        }
    }

    Ok(chosen.into_iter().filter_map(|id| registry.get_key_value(id)).collect())
}

/// Resolve the selected servers for one run, inserting the shim where pooling
/// calls for it.
pub fn resolve(
    selected: &[(&String, &McpServerSpec)],
    supported_transports: &[String],
    artm_bin: &str,
    run_id: &str,
    vars: &Vars,
) -> Result<(Vec<ResolvedServer>, Vec<String>)> {
    let mut out = Vec::new();
    let mut warnings = Vec::new();
    for (id, spec) in selected {
        if !supported_transports.iter().any(|t| t == &spec.transport) {
            // Skipping loudly beats handing the agent a transport it cannot speak
            // and letting it fail obscurely.
            warnings.push(format!(
                "skipping MCP server {id:?}: harness does not support the {:?} transport",
                spec.transport
            ));
            continue;
        }
        spec.validate(id).map_err(Error::Config)?;

        let via_shim = matches!(spec.pool, McpPool::Shared | McpPool::PerWorkspace)
            && spec.transport == "stdio";
        let (command, args) = if via_shim {
            (
                Some(artm_bin.to_owned()),
                vec![
                    "mcp-shim".to_owned(),
                    "--server".to_owned(),
                    (*id).clone(),
                    "--run".to_owned(),
                    run_id.to_owned(),
                ],
            )
        } else {
            let args = spec
                .args
                .iter()
                .map(|a| expand(a, vars))
                .collect::<Result<Vec<_>>>()?;
            (spec.command.clone(), args)
        };

        let mut env = BTreeMap::new();
        for (k, v) in &spec.env {
            env.insert(k.clone(), expand(v, vars)?);
        }
        let mut headers = BTreeMap::new();
        for (k, v) in &spec.headers {
            headers.insert(k.clone(), expand(v, vars)?);
        }

        out.push(ResolvedServer {
            id: (*id).clone(),
            transport: spec.transport.clone(),
            command,
            args,
            env,
            url: spec.url.as_ref().map(|u| expand(u, vars)).transpose()?,
            headers,
            pool: spec.pool,
            via_shim,
        });
    }
    Ok((out, warnings))
}

/// Render the servers into bytes using one named render spec.
pub fn render(spec: &RenderSpec, servers: &[ResolvedServer], vars: &Vars) -> Result<String> {
    let mut fragments = Vec::new();
    for s in servers {
        let fragment_template = match s.transport.as_str() {
            "stdio" => &spec.server_stdio,
            _ => &spec.server_http,
        };
        if fragment_template.is_empty() {
            continue;
        }
        // Per-server variables shadow the run-level ones for this fragment only.
        let mut sv = vars.clone();
        sv.insert("name", &s.id);
        sv.insert("command", s.command.clone().unwrap_or_default());
        sv.insert("args", json_array(&s.args));
        sv.insert("env", json_object(&s.env));
        sv.insert("url", s.url.clone().unwrap_or_default());
        sv.insert("headers", json_object(&s.headers));
        sv.insert("transport", &s.transport);
        fragments.push(expand(fragment_template, &sv)?);
    }
    let mut tv = vars.clone();
    tv.insert("servers", fragments.join(&spec.separator));
    expand(&spec.template, &tv)
}

fn json_array(items: &[String]) -> String {
    let parts: Vec<String> = items.iter().map(|i| json_string(i)).collect();
    format!("[{}]", parts.join(","))
}

fn json_object(map: &BTreeMap<String, String>) -> String {
    let parts: Vec<String> =
        map.iter().map(|(k, v)| format!("{}:{}", json_string(k), json_string(v))).collect();
    format!("{{{}}}", parts.join(","))
}

fn json_string(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// What delivering MCP config to one agent requires.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Injection {
    /// Files to write before exec, as `(path, contents, mode)`.
    pub files: Vec<(PathBuf, String, Option<u32>)>,
    pub env: BTreeMap<String, String>,
    /// Arguments appended to the harness's argv.
    pub args: Vec<String>,
    /// Bytes to write to the child's stdin before handing over the PTY.
    pub stdin: Option<String>,
}

impl Injection {
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.files.is_empty() && self.env.is_empty() && self.args.is_empty() && self.stdin.is_none()
    }
}

/// Build the injection for a harness's `deliver` blocks.
///
/// Every block is applied, because real harnesses need combinations: a file for
/// the content plus a flag naming it.
pub fn inject(
    mcp: &HarnessMcp,
    servers: &[ResolvedServer],
    vars: &Vars,
) -> Result<Injection> {
    let mut out = Injection::default();
    if servers.is_empty() && mcp.deliver.is_empty() {
        return Ok(out);
    }

    let renders: BTreeMap<&str, &RenderSpec> =
        mcp.render.iter().map(|r| (r.name.as_str(), r)).collect();

    for deliver in &mcp.deliver {
        let spec = renders.get(deliver.render.as_str()).ok_or_else(|| {
            Error::Config(format!(
                "deliver block references render {:?}, which is not defined; defined: {}",
                deliver.render,
                renders.keys().copied().collect::<Vec<_>>().join(", ")
            ))
        })?;

        apply_deliver(deliver, spec, servers, vars, &mut out)?;
    }
    Ok(out)
}

fn apply_deliver(
    deliver: &DeliverSpec,
    spec: &RenderSpec,
    servers: &[ResolvedServer],
    vars: &Vars,
    out: &mut Injection,
) -> Result<()> {
    match &deliver.kind {
        DeliverKind::File { path, mode } => {
            let rendered = render(spec, servers, vars)?;
            let path = expand(path, vars)?;
            let mode = mode
                .as_ref()
                .map(|m| u32::from_str_radix(m.trim_start_matches("0o"), 8))
                .transpose()
                .map_err(|e| Error::Config(format!("bad file mode: {e}")))?;
            // `${path}` is available to `announce`, which is how a flag learns
            // where the file went without the author repeating the path.
            let mut av = vars.clone();
            av.insert("path", &path);
            out.files.push((PathBuf::from(&path), rendered, mode));
            announce(&deliver.announce, &av, out)?;
        }
        DeliverKind::Env { name } => {
            let rendered = render(spec, servers, vars)?;
            out.env.insert(name.clone(), rendered.clone());
            let mut av = vars.clone();
            av.insert("value", &rendered);
            announce(&deliver.announce, &av, out)?;
        }
        DeliverKind::Flag { flag } => {
            let rendered = render(spec, servers, vars)?;
            out.args.push(flag.clone());
            out.args.push(rendered);
        }
        DeliverKind::FlagPerServer { flag } => {
            // One flag per server, each rendered with that server's own fragment.
            for s in servers {
                let one = render(spec, std::slice::from_ref(s), vars)?;
                out.args.push(flag.clone());
                out.args.push(one);
            }
        }
        DeliverKind::Stdin => {
            let rendered = render(spec, servers, vars)?;
            out.stdin = Some(rendered);
        }
    }
    Ok(())
}

fn announce(a: &Announce, vars: &Vars, out: &mut Injection) -> Result<()> {
    match a {
        Announce::None => {}
        Announce::Flag { flag, value } => {
            out.args.push(flag.clone());
            out.args.push(expand(value, vars)?);
        }
        Announce::FlagEq { flag, value } => {
            out.args.push(format!("{flag}={}", expand(value, vars)?));
        }
        Announce::Env { name, value } => {
            out.env.insert(name.clone(), expand(value, vars)?);
        }
        Announce::Arg { value } => out.args.push(expand(value, vars)?),
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn registry() -> BTreeMap<String, McpServerSpec> {
        BTreeMap::from([
            (
                "fs".to_owned(),
                McpServerSpec {
                    transport: "stdio".into(),
                    command: Some("npx".into()),
                    args: vec!["-y".into(), "@mcp/fs".into(), "${workspace_root}".into()],
                    tags: vec!["default".into(), "files".into()],
                    pool: McpPool::PerAgent,
                    ..Default::default()
                },
            ),
            (
                "github".to_owned(),
                McpServerSpec {
                    transport: "stdio".into(),
                    command: Some("gh-mcp".into()),
                    args: vec!["serve".into()],
                    tags: vec!["default".into(), "vcs".into()],
                    pool: McpPool::Shared,
                    ..Default::default()
                },
            ),
            (
                "pg".to_owned(),
                McpServerSpec {
                    transport: "http".into(),
                    url: Some("http://127.0.0.1:7788/mcp".into()),
                    headers: BTreeMap::from([("Authorization".to_owned(), "Bearer ${token}".to_owned())]),
                    tags: vec!["db".into()],
                    pool: McpPool::Shared,
                    ..Default::default()
                },
            ),
        ])
    }

    fn vars() -> Vars {
        Vars::new()
            .set("workspace_root", "/src/proj")
            .set("run_dir", "/state/runs/55")
            .set("token", "secret")
    }

    fn resolved(ids: &[&str], transports: &[&str]) -> Vec<ResolvedServer> {
        let reg = registry();
        let selected: Vec<(&String, &McpServerSpec)> =
            ids.iter().filter_map(|id| reg.get_key_value(*id)).collect();
        let supported: Vec<String> = transports.iter().map(|t| (*t).to_owned()).collect();
        resolve(&selected, &supported, "/usr/bin/artm", "55", &vars()).unwrap().0
    }

    #[test]
    fn selection_handles_ids_tags_wildcards_and_subtraction() {
        let reg = registry();
        let by_id = select(&reg, &HarnessMcp { wants: vec!["fs".into()], ..Default::default() }).unwrap();
        assert_eq!(by_id.len(), 1);

        let by_tag =
            select(&reg, &HarnessMcp { wants: vec!["tag:default".into()], ..Default::default() }).unwrap();
        assert_eq!(by_tag.len(), 2, "two servers carry the default tag");

        let all = select(&reg, &HarnessMcp { wants: vec!["*".into()], ..Default::default() }).unwrap();
        assert_eq!(all.len(), 3);

        let minus = select(
            &reg,
            &HarnessMcp { wants: vec!["*".into(), "!pg".into()], ..Default::default() },
        )
        .unwrap();
        assert_eq!(minus.len(), 2);
        assert!(!minus.iter().any(|(id, _)| id.as_str() == "pg"));
    }

    #[test]
    fn selection_does_not_duplicate_a_server_named_twice() {
        let reg = registry();
        let s = select(
            &reg,
            &HarnessMcp { wants: vec!["fs".into(), "tag:files".into()], ..Default::default() },
        )
        .unwrap();
        assert_eq!(s.len(), 1);
    }

    /// A missing optional server is tolerated; a missing required one is not.
    #[test]
    fn a_missing_required_server_refuses_the_launch() {
        let reg = registry();
        let err = select(
            &reg,
            &HarnessMcp {
                wants: vec!["tag:default".into()],
                required: vec!["absent".into()],
                ..Default::default()
            },
        )
        .unwrap_err();
        assert!(err.to_string().contains("absent"), "{err}");

        let ok = select(
            &reg,
            &HarnessMcp { wants: vec!["fs".into(), "nonexistent".into()], ..Default::default() },
        )
        .unwrap();
        assert_eq!(ok.len(), 1, "an unknown optional server is skipped, not fatal");
    }

    #[test]
    fn per_agent_servers_get_their_real_command() {
        let servers = resolved(&["fs"], &["stdio"]);
        assert_eq!(servers[0].command.as_deref(), Some("npx"));
        assert!(!servers[0].via_shim, "per-agent pooling needs no shim");
        assert_eq!(
            servers[0].args,
            vec!["-y".to_owned(), "@mcp/fs".to_owned(), "/src/proj".to_owned()],
            "server args are template-expanded"
        );
    }

    /// Pooling is what the shim exists for, and why artm needs no MCP SDK.
    #[test]
    fn shared_servers_are_routed_through_the_shim() {
        let servers = resolved(&["github"], &["stdio"]);
        assert!(servers[0].via_shim);
        assert_eq!(servers[0].command.as_deref(), Some("/usr/bin/artm"));
        assert_eq!(
            servers[0].args,
            vec!["mcp-shim", "--server", "github", "--run", "55"],
            "the agent talks to artm, which multiplexes the one real server"
        );
    }

    #[test]
    fn an_unsupported_transport_is_skipped_with_a_warning() {
        let reg = registry();
        let selected: Vec<(&String, &McpServerSpec)> =
            vec![reg.get_key_value("pg").unwrap()];
        let (servers, warnings) =
            resolve(&selected, &["stdio".to_owned()], "/usr/bin/artm", "1", &vars()).unwrap();
        assert!(servers.is_empty());
        assert_eq!(warnings.len(), 1);
        assert!(warnings[0].contains("transport"), "{:?}", warnings);
    }

    #[test]
    fn http_server_urls_and_headers_are_expanded() {
        let servers = resolved(&["pg"], &["http"]);
        assert_eq!(servers[0].url.as_deref(), Some("http://127.0.0.1:7788/mcp"));
        assert_eq!(servers[0].headers["Authorization"], "Bearer secret");
    }

    /// The claude-shaped case: render a JSON document, write it, name it with a
    /// flag.
    #[test]
    fn file_delivery_writes_valid_json_and_announces_it_with_a_flag() {
        let mcp = HarnessMcp {
            wants: vec!["tag:default".into()],
            required: vec![],
            render: vec![RenderSpec {
                name: "config_json".into(),
                template: r#"{ "mcpServers": { ${servers} } }"#.into(),
                server_stdio:
                    r#"${name|json}: {"command": ${command|json}, "args": ${args}, "env": ${env}}"#
                        .into(),
                server_http: r#"${name|json}: {"type":"http","url": ${url|json}}"#.into(),
                separator: ",".into(),
            }],
            deliver: vec![DeliverSpec {
                render: "config_json".into(),
                kind: DeliverKind::File {
                    path: "${run_dir}/mcp.json".into(),
                    mode: Some("0600".into()),
                },
                announce: Announce::Flag {
                    flag: "--mcp-config".into(),
                    value: "${path}".into(),
                },
            }],
        };

        let servers = resolved(&["fs", "github"], &["stdio"]);
        let inj = inject(&mcp, &servers, &vars()).unwrap();

        assert_eq!(inj.files.len(), 1);
        let (path, contents, mode) = &inj.files[0];
        assert_eq!(path, &PathBuf::from("/state/runs/55/mcp.json"));
        assert_eq!(*mode, Some(0o600), "MCP config can carry tokens, so it is not world-readable");

        let parsed: serde_json::Value =
            serde_json::from_str(contents).unwrap_or_else(|e| panic!("invalid JSON {contents}: {e}"));
        assert_eq!(parsed["mcpServers"]["fs"]["command"], "npx");
        assert_eq!(parsed["mcpServers"]["fs"]["args"][2], "/src/proj");
        assert_eq!(
            parsed["mcpServers"]["github"]["command"], "/usr/bin/artm",
            "the pooled server must point at the shim"
        );

        assert_eq!(
            inj.args,
            vec!["--mcp-config".to_owned(), "/state/runs/55/mcp.json".to_owned()],
            "the flag must name the file that was just written"
        );
    }

    /// The aider-shaped case: no file at all, just an environment variable.
    #[test]
    fn env_delivery_puts_the_rendered_value_in_a_variable() {
        let mcp = HarnessMcp {
            wants: vec![],
            required: vec![],
            render: vec![RenderSpec {
                name: "servers_env".into(),
                template: r#"{"servers": [${servers}]}"#.into(),
                server_stdio: r#"{"name": ${name|json}, "cmd": ${command|json}}"#.into(),
                server_http: String::new(),
                separator: ",".into(),
            }],
            deliver: vec![DeliverSpec {
                render: "servers_env".into(),
                kind: DeliverKind::Env { name: "AIDER_MCP_SERVERS".into() },
                announce: Announce::None,
            }],
        };
        let servers = resolved(&["fs"], &["stdio"]);
        let inj = inject(&mcp, &servers, &vars()).unwrap();
        assert!(inj.files.is_empty(), "this harness wants no config file");
        assert!(inj.args.is_empty());
        let json: serde_json::Value =
            serde_json::from_str(&inj.env["AIDER_MCP_SERVERS"]).unwrap();
        assert_eq!(json["servers"][0]["name"], "fs");
    }

    /// The plain-script case: repeat a flag once per server.
    #[test]
    fn flag_per_server_repeats_the_flag() {
        let mcp = HarnessMcp {
            wants: vec![],
            required: vec![],
            render: vec![RenderSpec {
                name: "one".into(),
                template: "${servers}".into(),
                server_stdio: "${name}=${command}".into(),
                server_http: String::new(),
                separator: ",".into(),
            }],
            deliver: vec![DeliverSpec {
                render: "one".into(),
                kind: DeliverKind::FlagPerServer { flag: "--mcp".into() },
                announce: Announce::None,
            }],
        };
        let servers = resolved(&["fs", "github"], &["stdio"]);
        let inj = inject(&mcp, &servers, &vars()).unwrap();
        assert_eq!(
            inj.args,
            vec!["--mcp", "fs=npx", "--mcp", "github=/usr/bin/artm"],
            "one flag per server, each rendered with its own values"
        );
    }

    #[test]
    fn several_deliver_blocks_all_apply() {
        let render_spec = RenderSpec {
            name: "r".into(),
            template: "${servers}".into(),
            server_stdio: "${name}".into(),
            server_http: String::new(),
            separator: ",".into(),
        };
        let mcp = HarnessMcp {
            wants: vec![],
            required: vec![],
            render: vec![render_spec],
            deliver: vec![
                DeliverSpec {
                    render: "r".into(),
                    kind: DeliverKind::File { path: "/tmp/a.json".into(), mode: None },
                    announce: Announce::Env { name: "CFG".into(), value: "${path}".into() },
                },
                DeliverSpec {
                    render: "r".into(),
                    kind: DeliverKind::Flag { flag: "--servers".into() },
                    announce: Announce::None,
                },
            ],
        };
        let servers = resolved(&["fs"], &["stdio"]);
        let inj = inject(&mcp, &servers, &vars()).unwrap();
        assert_eq!(inj.files.len(), 1);
        assert_eq!(inj.env["CFG"], "/tmp/a.json");
        assert_eq!(inj.args, vec!["--servers", "fs"]);
    }

    #[test]
    fn a_deliver_block_naming_an_undefined_render_is_an_error() {
        let mcp = HarnessMcp {
            wants: vec![],
            required: vec![],
            render: vec![RenderSpec { name: "defined".into(), ..Default::default() }],
            deliver: vec![DeliverSpec { render: "typo".into(), ..Default::default() }],
        };
        let err = inject(&mcp, &resolved(&["fs"], &["stdio"]), &vars()).unwrap_err().to_string();
        assert!(err.contains("typo"), "{err}");
        assert!(err.contains("defined"), "the error should list what exists: {err}");
    }

    #[test]
    fn a_harness_wanting_no_mcp_gets_an_empty_injection() {
        let inj = inject(&HarnessMcp::default(), &[], &vars()).unwrap();
        assert!(inj.is_empty());
    }
}
