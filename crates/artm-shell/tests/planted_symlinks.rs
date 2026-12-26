//! The shell directory is writable from inside the sandbox, and the names artm
//! writes there are predictable. Review finding C4 (2026-12-26): a turn plants
//! `turn.N.txt -> ~/.ssh/authorized_keys`, and turn N's output — chosen by the
//! agent — lands in the host file. These tests plant every name the host writes
//! and check that nothing is written through a link.
//!
//! No bash and no runtime: `MockSupervisor` stands in for the pty, exactly as
//! in `transcript.rs`.

use std::path::{Path, PathBuf};
use std::time::Instant;

use artm_pty::{MockSupervisor, PtyConfig, PtySupervisor};
use artm_shell::Budget;
use artm_shell::shell::{AgentShell, ShellConfig, ShellPlan};
use artm_shell::turn::{TurnIntent, TurnRequest};

struct Scratch(PathBuf);

impl Scratch {
    fn new(tag: &str) -> Self {
        let n = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let p = std::env::temp_dir().join(format!("artm-plant-{tag}-{}-{n}", std::process::id()));
        std::fs::create_dir_all(p.join("shell")).expect("scratch dir");
        Self(p)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn victim(s: &Scratch) -> PathBuf {
    let v = s.0.join("authorized_keys");
    std::fs::write(&v, b"precious\n").expect("victim");
    v
}

fn plant(link: &Path, target: &Path) {
    std::os::unix::fs::symlink(target, link).expect("plant");
}

fn assert_untouched(v: &Path) {
    assert_eq!(std::fs::read_to_string(v).expect("victim"), "precious\n", "written through a link");
}

#[test]
fn preparing_a_shell_replaces_a_planted_rc_symlink_rather_than_writing_through_it() {
    let s = Scratch::new("rc");
    let v = victim(&s);
    let dir = s.0.join("shell");
    plant(&dir.join("rc"), &v);

    let plan = ShellPlan::prepare(&dir, None, Budget::default(), ShellConfig::default(), 80)
        .expect("prepared");

    assert_untouched(&v);
    assert!(std::fs::symlink_metadata(&plan.rc_path).expect("rc").file_type().is_file());
}

#[test]
fn a_turn_script_and_its_log_never_follow_a_planted_symlink() {
    let s = Scratch::new("turn");
    let v = victim(&s);
    let dir = s.0.join("shell");
    let plan = ShellPlan::prepare(&dir, None, Budget::default(), ShellConfig::default(), 80)
        .expect("prepared");
    let nonce = plan.nonce.as_str().to_owned();

    // Every name the first turn will write, planted before it runs.
    for name in ["turn.1.sh", "turn.1.sh.tmp", "turn.1.txt"] {
        plant(&dir.join(name), &v);
    }

    let mut sup = MockSupervisor::new();
    let handle = sup
        .spawn(&PtyConfig::new("bash", &dir, artm_core::Size { rows: 24, cols: 80 }))
        .expect("spawn");
    let mut shell = AgentShell::attach(&sup, handle, plan);
    let now = Instant::now();
    shell.on_pty_bytes(format!("\x1b]133;A;artm={nonce}\x07$ \x1b]133;B\x07").as_bytes(), now);
    shell.on_ctl_line(&mut sup, format!("A 0 human '{}' 1", dir.display()).as_bytes(), now);
    assert!(shell.at_prompt(), "the harness must reach a prompt to dispatch");

    let req = TurnRequest {
        intent: TurnIntent::Command { command: "echo pwned".into(), async_after: None },
        description: "a turn".into(),
        budget: Budget::default(),
    };
    shell.dispatch(&mut sup, &req, now).expect("dispatch");

    assert_untouched(&v);
    for name in ["turn.1.sh", "turn.1.txt"] {
        let meta = std::fs::symlink_metadata(dir.join(name)).expect(name);
        assert!(meta.file_type().is_file(), "{name} must be a regular file, not the planted link");
    }
    assert_eq!(std::fs::read_to_string(dir.join("turn.1.sh")).expect("script"), "echo pwned");
    assert!(!dir.join("turn.1.sh.tmp").exists(), "the temporary was renamed into place");
}
