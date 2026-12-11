//! Write the `bwrap` argv for a profile to a path, one argument per line, for
//! eyeballing and for driving a real sandbox by hand:
//! `cargo run -p artm-sandbox --example dump-argv -- /tmp/argv /w/proj /state/run/7`.
//!
//! The same rendering the golden test pins, so a regenerated golden and a
//! hand-driven sandbox can never disagree.
fn main() {
    let out = std::env::args().nth(1).expect("usage: dump-argv <out> [worktree] [run-dir]");
    let worktree = std::env::args().nth(2).unwrap_or_else(|| "/w/proj/feat".into());
    let run_dir = std::env::args().nth(3).unwrap_or_else(|| "/state/run/7".into());

    let profile = artm_sandbox::SandboxProfile::for_run(
        &worktree,
        &run_dir,
        vec!["bash".into(), "--noprofile".into(), "-i".into()],
    );
    let argv = artm_sandbox::build_argv(&profile, &artm_sandbox::Environment::from_parent());
    let text: String =
        argv.iter().map(|a| format!("{}\n", a.to_string_lossy())).collect();
    std::fs::write(&out, text).expect("write argv");
}
