//! Write the rendered rc file to a path, for eyeballing and for driving a real
//! bash by hand: `cargo run -p artm-shell --example dump-rc -- /tmp/rc`.
fn main() {
    let out = std::env::args().nth(1).expect("usage: dump-rc <path>");
    let dir = std::env::args().nth(2).unwrap_or_else(|| "/tmp/artm-rc-demo".into());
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
