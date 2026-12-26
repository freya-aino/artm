//! The argv is a promise to another process.
//!
//! The project pins golden bytes "for anything whose encoding is a promise to
//! another process" — so far the wire protocol. A `bwrap` argument list is
//! exactly that: `bwrap` applies mounts in argv order, treats `--clearenv` as an
//! operation in sequence rather than a declaration, and silently does something
//! different if either assumption is wrong. None of that shows up as a
//! compilation error, and most of it does not show up as a test failure either
//! unless the argv itself is pinned.
//!
//! When one of these fails, the question is never "update the expected text?"
//! but **what changed about the isolation**. Three specific things to look for:
//!
//! - A **mount moved later** than something that lands inside it. Measured
//!   against bubblewrap 0.13.1: `--bind /tmp/x /tmp/x --tmpfs /tmp` loses the
//!   bind entirely, with no diagnostic.
//! - A `--setenv` moved **before** `--clearenv`, which silently unsets it.
//! - A new writable bind, a new pass-through variable, or `--unshare-pid`
//!   appearing in the default profile. Each of those is a change to what a
//!   model-written command can reach, and belongs in a commit that says so.
//!
//! Regenerate the material for a changed profile with
//! `cargo run -p artm-sandbox --example dump-argv -- <out>`, which renders
//! through the same function.

use artm_sandbox::{
    Bind, Environment, Mask, Network, PidPolicy, SandboxProfile, Supervision, build_argv,
};

const WT: &str = "/w/proj/feat";
const RUN: &str = "/state/run/7";

/// A fixed parent environment. Golden tests must not read the real one.
fn parent() -> Environment {
    Environment::from_pairs([
        ("PATH", "/usr/bin:/bin"),
        ("TERM", "xterm-256color"),
        ("LANG", "en_US.UTF-8"),
        ("HOME", "/home/u"),
        ("ANTHROPIC_API_KEY", "sk-must-not-appear"),
        ("SSH_AUTH_SOCK", "/run/user/1000/ssh-agent-must-not-appear"),
    ])
}

fn profile() -> SandboxProfile {
    SandboxProfile::for_run(WT, RUN, vec!["bash".into(), "--noprofile".into(), "-i".into()])
}

/// One argument per line, which is how a diff stays readable.
fn lines(profile: &SandboxProfile, env: &Environment) -> String {
    build_argv(profile, env).iter().map(|a| format!("{}\n", a.to_string_lossy())).collect()
}

fn pin(actual: &str, expected: &str) {
    assert_eq!(
        actual.trim_end(),
        expected.trim_end(),
        "\nthe bwrap argv changed.\n\
         This is not a formatting detail: mounts apply in order, --clearenv is an operation in \
         sequence, and a new writable bind or pass-through variable changes what a \
         model-written command can reach. Say what changed about the isolation in the commit \
         message, then update this.\n"
    );
}

/// The default agent-run profile, in full. The most load-bearing assertion in
/// the crate: this is what every run gets unless something overrides it.
#[test]
fn the_default_run_profile_argv_is_pinned() {
    pin(
        &lines(&profile(), &parent()),
        "\
--die-with-parent
--unshare-user
--unshare-ipc
--unshare-uts
--unshare-cgroup
--unshare-net
--ro-bind-try
/nix
/nix
--ro-bind-try
/usr
/usr
--ro-bind-try
/bin
/bin
--ro-bind-try
/sbin
/sbin
--ro-bind-try
/lib
/lib
--ro-bind-try
/lib64
/lib64
--ro-bind-try
/opt
/opt
--dev
/dev
--proc
/proc
--tmpfs
/tmp
--ro-bind-try
/run/current-system
/run/current-system
--ro-bind-try
/run/opengl-driver
/run/opengl-driver
--ro-bind-try
/etc/passwd
/etc/passwd
--ro-bind-try
/etc/group
/etc/group
--ro-bind-try
/etc/nsswitch.conf
/etc/nsswitch.conf
--ro-bind-try
/etc/resolv.conf
/etc/resolv.conf
--ro-bind-try
/etc/hosts
/etc/hosts
--ro-bind-try
/etc/localtime
/etc/localtime
--ro-bind-try
/etc/ssl
/etc/ssl
--ro-bind-try
/etc/pki
/etc/pki
--ro-bind-try
/etc/ca-certificates
/etc/ca-certificates
--ro-bind-try
/etc/static
/etc/static
--bind
/w/proj/feat
/w/proj/feat
--bind
/state/run/7/home
/state/run/7/home
--bind
/state/run/7/shell
/state/run/7/shell
--chdir
/w/proj/feat
--clearenv
--setenv
HOME
/state/run/7/home
--setenv
LANG
en_US.UTF-8
--setenv
PATH
/usr/bin:/bin
--setenv
TERM
xterm-256color
--setenv
TMPDIR
/tmp
--
bash
--noprofile
-i
",
    );
}

/// The whole credential story in one assertion: the parent's key and agent
/// socket are in the environment the builder was handed, and nowhere in the
/// argv.
#[test]
fn no_credential_from_the_parent_environment_appears_anywhere_in_the_argv() {
    let rendered = lines(&profile(), &parent());
    assert!(parent().get("ANTHROPIC_API_KEY").is_some(), "the fixture must hold a key to miss");
    for secret in ["sk-must-not-appear", "ssh-agent-must-not-appear", "/home/u"] {
        assert!(!rendered.contains(secret), "{secret} reached the argv:\n{rendered}");
    }
}

/// A minimal profile, so the pinned default above cannot hide an unconditional
/// flag. Every namespace off, no `/proc`, host `/tmp`, network shared, nothing
/// but the worktree and the run's home and shell directories.
#[test]
fn a_minimal_profile_emits_only_what_it_asked_for() {
    let mut p = profile();
    p.binds.retain(|b| b.mode.is_writable());
    p.unshare_ipc = false;
    p.unshare_uts = false;
    p.unshare_cgroup = false;
    p.die_with_parent = false;
    p.network = Network::Shared;
    p.proc_fs = artm_sandbox::ProcPolicy::Omit;
    p.tmp = artm_sandbox::TmpPolicy::HostTmp;
    p.env = artm_sandbox::EnvPolicy::default();
    p.argv = vec!["bash".into()];

    pin(
        &lines(&p, &parent()),
        "\
--unshare-user
--dev
/dev
--bind
/tmp
/tmp
--bind
/w/proj/feat
/w/proj/feat
--bind
/state/run/7/home
/state/run/7/home
--bind
/state/run/7/shell
/state/run/7/shell
--chdir
/w/proj/feat
--clearenv
--
bash
",
    );
}

/// `--unshare-user` is the one flag that is never conditional: everything else
/// here is unprivileged only because of it.
#[test]
fn unshare_user_is_unconditional() {
    let mut p = profile();
    p.binds.clear();
    p.die_with_parent = false;
    p.unshare_ipc = false;
    p.unshare_uts = false;
    p.unshare_cgroup = false;
    p.network = Network::Shared;
    let argv = build_argv(&p, &Environment::default());
    assert_eq!(argv[0], std::ffi::OsString::from("--unshare-user"));
}

/// The ordering rule, pinned on the case that motivates it: a run directory
/// under `/tmp`, where a `tmpfs` emitted later would erase the bind.
#[test]
fn a_run_directory_under_tmp_is_bound_after_the_tmpfs_that_would_erase_it() {
    let mut p = SandboxProfile::for_run("/tmp/wt/proj", "/tmp/run/7", vec!["bash".into()]);
    p.binds.retain(|b| b.mode.is_writable());
    p.proc_fs = artm_sandbox::ProcPolicy::Omit;
    p.env = artm_sandbox::EnvPolicy::default();

    pin(
        &lines(&p, &parent()),
        "\
--die-with-parent
--unshare-user
--unshare-ipc
--unshare-uts
--unshare-cgroup
--unshare-net
--dev
/dev
--tmpfs
/tmp
--bind
/tmp/wt/proj
/tmp/wt/proj
--bind
/tmp/run/7/home
/tmp/run/7/home
--bind
/tmp/run/7/shell
/tmp/run/7/shell
--chdir
/tmp/wt/proj
--clearenv
--
bash
",
    );
}

/// Masks, both kinds, and the fact that a masked file is a `/dev/null` bind
/// because `bwrap` has no file-masking primitive.
#[test]
fn the_two_mask_forms_are_pinned() {
    let mut p = profile();
    p.binds.retain(|b| b.mode.is_writable());
    p.binds.push(Bind::ro("/opt/toolchain").optional());
    p.masks.push(Mask::Dir("/opt/toolchain/scratch".into()));
    p.masks.push(Mask::File("/opt/toolchain/token.json".into()));
    p.proc_fs = artm_sandbox::ProcPolicy::Omit;
    p.env = artm_sandbox::EnvPolicy::default();

    pin(
        &lines(&p, &parent()),
        "\
--die-with-parent
--unshare-user
--unshare-ipc
--unshare-uts
--unshare-cgroup
--unshare-net
--dev
/dev
--tmpfs
/tmp
--ro-bind-try
/opt/toolchain
/opt/toolchain
--bind
/w/proj/feat
/w/proj/feat
--tmpfs
/opt/toolchain/scratch
--ro-bind
/dev/null
/opt/toolchain/token.json
--bind
/state/run/7/home
/state/run/7/home
--bind
/state/run/7/shell
/state/run/7/shell
--chdir
/w/proj/feat
--clearenv
--
bash
--noprofile
-i
",
    );
}

/// The ADR-0016 profile: a private PID namespace, which is legal only with
/// in-band supervision. Pinned so that `--unshare-pid` can never appear by
/// accident — the default-profile test above pins its absence, and this one
/// pins that asking for it is the only way to get it.
#[test]
fn the_pid_namespace_flag_appears_only_when_asked_for_with_in_band_supervision() {
    let mut p = profile();
    p.binds.retain(|b| b.mode.is_writable());
    p.proc_fs = artm_sandbox::ProcPolicy::Omit;
    p.env = artm_sandbox::EnvPolicy::default();
    p.pid = PidPolicy::Isolated;
    p.supervision = Supervision::InBand;

    let rendered = lines(&p, &parent());
    assert!(rendered.contains("--unshare-pid\n"));
    pin(
        &rendered,
        "\
--die-with-parent
--unshare-user
--unshare-ipc
--unshare-uts
--unshare-cgroup
--unshare-pid
--unshare-net
--dev
/dev
--tmpfs
/tmp
--bind
/w/proj/feat
/w/proj/feat
--bind
/state/run/7/home
/state/run/7/home
--bind
/state/run/7/shell
/state/run/7/shell
--chdir
/w/proj/feat
--clearenv
--
bash
--noprofile
-i
",
    );

    let mut shared = p.clone();
    shared.pid = PidPolicy::Shared;
    assert!(!lines(&shared, &parent()).contains("--unshare-pid"));
}

/// A command whose first word looks like a flag must still be the command.
#[test]
fn a_command_that_looks_like_a_flag_is_still_the_command() {
    let mut p = profile();
    p.argv = vec!["--version".into()];
    let argv = build_argv(&p, &parent());
    let n = argv.len();
    assert_eq!(argv[n - 2], std::ffi::OsString::from("--"));
    assert_eq!(argv[n - 1], std::ffi::OsString::from("--version"));
}
