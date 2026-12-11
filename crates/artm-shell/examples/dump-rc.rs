//! Write the rendered rc file to a path, for eyeballing and for driving a real
//! bash by hand:
//! `cargo run -p artm-shell --example dump-rc -- ./rc ./rundir`.
//!
//! The run directory is where the shell would look for turn scripts and where
//! it would open the control FIFO, so the default is process-unique rather than
//! a fixed path: two people — or two agents — sharing one `/tmp/artm-rc-demo`
//! would have one shell's control records arriving in the other's FIFO.
fn main() {
    let out = std::env::args().nth(1).expect("usage: dump-rc <path> [run-dir]");
    let dir = std::env::args().nth(2).unwrap_or_else(|| {
        std::env::temp_dir()
            .join(format!("artm-rc-demo.{}", std::process::id()))
            .display()
            .to_string()
    });
    let nonce = artm_shell::ShellNonce::for_test("0123456789abcdef0123456789abcdef");
    let ctl = format!("{dir}/ctl");
    let rc = artm_shell::render_rc(&artm_shell::RcParams {
        nonce: &nonce,
        artm_dir: std::path::Path::new(&dir),
        ctl_path: std::path::Path::new(&ctl),
        user_rc: None,
    });
    std::fs::write(&out, rc).expect("write rc");
}
