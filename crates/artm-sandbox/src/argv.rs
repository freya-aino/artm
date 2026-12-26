//! The argv builder: a profile in, a complete `bwrap` argument list out.
//!
//! This is the heart of the crate and it is a **pure function**. No I/O, no
//! spawning, no clock, no environment read — the parent environment arrives as
//! an explicit [`Environment`] snapshot. That is what makes the golden tests in
//! `tests/golden_argv.rs` possible, and an argv is exactly the kind of thing the
//! project pins with a golden test: *"golden byte tests for anything whose
//! encoding is a promise to another process"*. This one is a promise to `bwrap`.
//!
//! # Two ordering rules that are not cosmetic
//!
//! Both were measured against `bubblewrap 0.13.1`, and both are wrong by
//! default if you assume the argument list is a set:
//!
//! 1. **Mounts apply in argv order, so a parent must be mounted before its
//!    child.** `--bind /tmp/x /tmp/x --tmpfs /tmp` loses the bind: the `tmpfs`
//!    lands on top of it. The builder therefore sorts every mount by
//!    destination depth, shallowest first, stably within a depth. A profile
//!    author never has to think about it.
//! 2. **`--clearenv` must precede every `--setenv`.** Measured: with
//!    `--setenv FOO inner --clearenv`, `FOO` is unset inside. The flag is not a
//!    "start from empty" declaration, it is an operation in sequence.

use std::ffi::OsString;
use std::path::{Component, Path};

use crate::profile::{
    DevPolicy, Environment, Mask, Network, PidPolicy, ProcPolicy, SandboxProfile, TmpPolicy,
};

/// One mount operation, flattened out of the profile so it can be sorted.
#[derive(Debug, Clone)]
struct Mount {
    dst: OsString,
    /// Already-rendered arguments, destination included.
    args: Vec<OsString>,
}

fn depth(path: &Path) -> usize {
    path.components().filter(|c| matches!(c, Component::Normal(_))).count()
}

/// Append a bare flag.
fn flag(argv: &mut Vec<OsString>, s: &str) {
    argv.push(OsString::from(s));
}

/// Build the arguments for `bwrap`, **excluding** the binary itself.
///
/// The returned vector ends with `--` followed by the profile's own argv, so a
/// command whose first word happens to look like a `bwrap` flag cannot be
/// misparsed. (`--` support was measured against 0.13.1 rather than assumed.)
///
/// The caller is expected to have run [`crate::rails::check_profile`] first;
/// `build_argv` deliberately does not, so that it stays a pure rendering of
/// whatever it is given and the two concerns can be tested apart. The backends
/// in [`crate::backend`] run the rails before calling this, which is where the
/// enforcement lives.
#[must_use]
pub fn build_argv(profile: &SandboxProfile, parent: &Environment) -> Vec<OsString> {
    let mut argv: Vec<OsString> = Vec::new();

    // --- lifetime and namespaces -------------------------------------------
    if profile.die_with_parent {
        flag(&mut argv, "--die-with-parent");
    }
    // Always. Everything else here is unprivileged only because of it.
    flag(&mut argv, "--unshare-user");
    if profile.unshare_ipc {
        flag(&mut argv, "--unshare-ipc");
    }
    // A hostname needs a UTS namespace to live in, so asking for one implies it
    // rather than failing at launch with a `bwrap` usage error.
    if profile.unshare_uts || profile.hostname.is_some() {
        flag(&mut argv, "--unshare-uts");
    }
    if profile.unshare_cgroup {
        flag(&mut argv, "--unshare-cgroup");
    }
    if profile.pid == PidPolicy::Isolated {
        flag(&mut argv, "--unshare-pid");
    }
    if profile.network == Network::Isolated {
        flag(&mut argv, "--unshare-net");
    }
    if let Some(name) = &profile.hostname {
        argv.push(OsString::from("--hostname"));
        argv.push(OsString::from(name));
    }

    // --- mounts, sorted shallowest destination first ------------------------
    let mut mounts: Vec<Mount> = Vec::new();

    for bind in &profile.binds {
        mounts.push(Mount {
            dst: bind.dst.clone().into_os_string(),
            args: vec![
                OsString::from(bind.mode.flag(bind.optional)),
                bind.src.clone().into_os_string(),
                bind.dst.clone().into_os_string(),
            ],
        });
    }
    for mask in &profile.masks {
        let args = match mask {
            Mask::Dir(p) => {
                vec![OsString::from("--tmpfs"), p.clone().into_os_string()]
            }
            // `bwrap` has no file mask; `/dev/null` over the file is the idiom,
            // and the source resolves in the host namespace where it exists
            // whatever the sandbox's own `/dev` looks like.
            Mask::File(p) => vec![
                OsString::from("--ro-bind"),
                OsString::from("/dev/null"),
                p.clone().into_os_string(),
            ],
        };
        mounts.push(Mount { dst: mask.path().to_owned().into_os_string(), args });
    }
    match profile.dev {
        DevPolicy::Minimal => mounts.push(Mount {
            dst: OsString::from("/dev"),
            args: vec![OsString::from("--dev"), OsString::from("/dev")],
        }),
        DevPolicy::HostDev => mounts.push(Mount {
            dst: OsString::from("/dev"),
            args: vec![
                OsString::from("--dev-bind"),
                OsString::from("/dev"),
                OsString::from("/dev"),
            ],
        }),
    }
    if profile.proc_fs == ProcPolicy::Mount {
        mounts.push(Mount {
            dst: OsString::from("/proc"),
            args: vec![OsString::from("--proc"), OsString::from("/proc")],
        });
    }
    match profile.tmp {
        TmpPolicy::PrivateTmpfs => mounts.push(Mount {
            dst: OsString::from("/tmp"),
            args: vec![OsString::from("--tmpfs"), OsString::from("/tmp")],
        }),
        TmpPolicy::HostTmp => mounts.push(Mount {
            dst: OsString::from("/tmp"),
            args: vec![OsString::from("--bind"), OsString::from("/tmp"), OsString::from("/tmp")],
        }),
    }

    // Stable sort: a parent destination is always mounted before anything that
    // lands inside it, and two mounts at the same depth keep the order the
    // profile declared them in, so the argv is reproducible.
    mounts.sort_by_key(|m| depth(Path::new(&m.dst)));
    for m in mounts {
        argv.extend(m.args);
    }

    // --- working directory and session --------------------------------------
    argv.push(OsString::from("--chdir"));
    argv.push(profile.effective_cwd().to_owned().into_os_string());
    if profile.new_session {
        argv.push(OsString::from("--new-session"));
    }

    // --- environment: clear, then set, in that order ------------------------
    argv.push(OsString::from("--clearenv"));
    for (k, v) in profile.env.resolve(parent) {
        argv.push(OsString::from("--setenv"));
        argv.push(k);
        argv.push(v);
    }

    argv.push(OsString::from("--"));
    argv.extend(profile.argv.iter().cloned());
    argv
}

/// Render an argv the way a human would retype it.
///
/// For `tracing` and for `artm doctor`: the whole point of shelling out is that
/// every invocation is one you can run yourself, and that is only true if artm
/// will show it to you. Quoting is deliberately naive — single quotes around
/// anything with whitespace — because this is for reading, not for feeding back
/// to a shell.
#[must_use]
pub fn render_argv(argv: &[OsString]) -> String {
    argv.iter()
        .map(|a| {
            let s = a.to_string_lossy();
            if s.is_empty() || s.contains(char::is_whitespace) {
                format!("'{s}'")
            } else {
                s.into_owned()
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::profile::{Bind, Supervision};
    use std::ffi::OsStr;

    fn strs(argv: &[OsString]) -> Vec<&str> {
        argv.iter().map(|a| a.to_str().expect("utf8 in tests")).collect()
    }

    fn position(argv: &[OsString], needle: &str) -> usize {
        argv.iter().position(|a| a == OsStr::new(needle)).unwrap_or_else(|| {
            panic!("{needle} not in {}", render_argv(argv));
        })
    }

    fn profile() -> SandboxProfile {
        SandboxProfile::for_run("/w/proj", "/state/run/7", vec!["bash".into(), "-i".into()])
    }

    #[test]
    fn the_command_comes_last_after_a_double_dash() {
        let argv = build_argv(&profile(), &Environment::default());
        let tail = &strs(&argv)[argv.len() - 3..];
        assert_eq!(tail, ["--", "bash", "-i"]);
    }

    #[test]
    fn clearenv_precedes_every_setenv() {
        let p = profile();
        let argv = build_argv(&p, &Environment::from_pairs([("PATH", "/host/bin")]));
        let clear = position(&argv, "--clearenv");
        let first_set = position(&argv, "--setenv");
        assert!(
            clear < first_set,
            "measured against bwrap 0.13.1: a --setenv before --clearenv is wiped"
        );
    }

    #[test]
    fn a_tmpfs_is_mounted_before_anything_that_lands_inside_it() {
        // The bug this ordering rule exists for: a run directory under /tmp.
        let p = SandboxProfile::for_run("/tmp/wt/proj", "/tmp/run/7", vec!["bash".into()]);
        let argv = build_argv(&p, &Environment::default());
        let tmpfs = position(&argv, "/tmp");
        let run = position(&argv, "/tmp/run/7/shell");
        assert!(
            tmpfs < run,
            "the tmpfs on /tmp must come first or the run directory binds are lost: {}",
            render_argv(&argv)
        );
    }

    /// Review finding C3 (2026-12-26): the argv binds the run directory's
    /// `home` and `shell` read-write and never the run directory itself, so
    /// `run.json` and `conversation.jsonl` are out of the sandbox's reach.
    #[test]
    fn the_run_directory_is_not_mounted_and_only_home_and_shell_are_writable() {
        let built = build_argv(&profile(), &Environment::default());
        let argv = strs(&built);
        assert!(!argv.contains(&"/state/run/7"), "{}", render_argv(&built));
        for sub in ["/state/run/7/home", "/state/run/7/shell"] {
            let i = position(&built, sub);
            assert_eq!(&argv[i - 1..=i + 1], ["--bind", sub, sub]);
        }
    }

    #[test]
    fn mounts_are_ordered_by_destination_depth_whatever_order_they_were_declared() {
        let p = profile()
            .with_bind(Bind::ro("/a/b/c/d"))
            .with_bind(Bind::ro("/a"))
            .with_bind(Bind::ro("/a/b"));
        let argv = build_argv(&p, &Environment::default());
        assert!(position(&argv, "/a") < position(&argv, "/a/b"));
        assert!(position(&argv, "/a/b") < position(&argv, "/a/b/c/d"));
    }

    #[test]
    fn an_isolated_network_unshares_it_and_a_shared_one_does_not() {
        let argv = build_argv(&profile(), &Environment::default());
        assert!(strs(&argv).contains(&"--unshare-net"));

        let argv = build_argv(&profile().with_network(Network::Shared), &Environment::default());
        assert!(!strs(&argv).contains(&"--unshare-net"));
    }

    #[test]
    fn the_default_profile_does_not_unshare_the_pid_namespace() {
        let argv = build_argv(&profile(), &Environment::default());
        assert!(!strs(&argv).contains(&"--unshare-pid"), "ADR-0016");

        let mut p = profile();
        p.pid = PidPolicy::Isolated;
        p.supervision = Supervision::InBand;
        assert!(strs(&build_argv(&p, &Environment::default())).contains(&"--unshare-pid"));
    }

    #[test]
    fn a_hostname_implies_a_uts_namespace() {
        let mut p = profile();
        p.unshare_uts = false;
        p.hostname = Some("artm-run-7".to_owned());
        let argv = build_argv(&p, &Environment::default());
        assert!(
            strs(&argv).contains(&"--unshare-uts"),
            "--hostname without a UTS namespace is a bwrap usage error"
        );
        let i = position(&argv, "--hostname");
        assert_eq!(argv[i + 1], OsString::from("artm-run-7"));
    }

    #[test]
    fn a_masked_file_becomes_a_read_only_bind_of_dev_null() {
        let p = profile().with_mask(Mask::File("/etc/secret.conf".into()));
        let built = build_argv(&p, &Environment::default());
        let argv = strs(&built);
        let i = argv.iter().position(|a| *a == "/etc/secret.conf").expect("masked path");
        assert_eq!(&argv[i - 2..=i], ["--ro-bind", "/dev/null", "/etc/secret.conf"]);
    }

    #[test]
    fn a_masked_directory_becomes_an_empty_tmpfs() {
        let p = profile().with_mask(Mask::Dir("/opt/vendor".into()));
        let built = build_argv(&p, &Environment::default());
        let argv = strs(&built);
        let i = argv.iter().position(|a| *a == "/opt/vendor").expect("masked path");
        assert_eq!(&argv[i - 1..=i], ["--tmpfs", "/opt/vendor"]);
    }

    #[test]
    fn an_optional_bind_uses_the_try_spelling_so_a_missing_root_is_not_fatal() {
        let built = build_argv(&profile(), &Environment::default());
        let argv = strs(&built);
        assert!(argv.contains(&"--ro-bind-try"), "the system roots must all be optional");
    }

    #[test]
    fn only_allow_listed_variables_reach_the_sandbox() {
        let parent = Environment::from_pairs([
            ("PATH", "/host/bin"),
            ("TERM", "xterm-256color"),
            ("ANTHROPIC_API_KEY", "sk-secret"),
            ("SSH_AUTH_SOCK", "/run/agent"),
        ]);
        let rendered = render_argv(&build_argv(&profile(), &parent));
        assert!(rendered.contains("--setenv PATH /host/bin"));
        assert!(rendered.contains("--setenv TERM xterm-256color"));
        assert!(!rendered.contains("sk-secret"), "the provider key must never cross: {rendered}");
        assert!(!rendered.contains("/run/agent"), "the agent socket must never cross");
    }

    #[test]
    fn the_builder_is_a_pure_function_of_its_two_inputs() {
        let p = profile();
        let env = Environment::from_pairs([("PATH", "/bin")]);
        assert_eq!(build_argv(&p, &env), build_argv(&p, &env));
    }

    #[test]
    fn the_rendered_form_is_something_a_human_could_retype() {
        let argv = vec![OsString::from("--setenv"), OsString::from("A"), OsString::from("b c")];
        assert_eq!(render_argv(&argv), "--setenv A 'b c'");
    }
}
