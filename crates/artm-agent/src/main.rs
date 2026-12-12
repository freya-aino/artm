//! The `artm-agent` binary.
//!
//! Filled in by the commits that follow. The crate's library half is where the
//! logic lives, so that the terminal is the only thing this file owns — the
//! same division `artm`'s own `main.rs` keeps, and for the same reason: a
//! process that claims a terminal must give it back on every path, including a
//! panic, and that is easier to see when nothing else is in the way.
fn main() -> std::process::ExitCode {
    // Not `eprintln!`: this workspace denies writing to a stream nobody handed
    // the code. One write to fd 2 through `rustix`, as `artmd`'s own `main`
    // does where there is no logger yet.
    let _ = rustix::io::write(
        rustix::stdio::stderr(),
        b"artm-agent: the chat is built and the binary is not wired up yet\n",
    );
    std::process::ExitCode::FAILURE
}
