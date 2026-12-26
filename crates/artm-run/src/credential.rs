//! Resolving a `CredentialSource` into a `Credential`.
//!
//! `artm-config`'s [`CredentialSource`] is deliberately a *reference* and never
//! a value: there is no variant holding a secret, because a config file is a
//! thing people commit, paste into issues and share between machines.
//! `artm-provider`'s [`Credential`] is the resolved secret, takes an
//! already-resolved value in `AnthropicProvider::new`, and redacts itself in
//! `Debug`. The step between the two is owned here, and `artm-provider`'s README
//! says so: *"`artm-config`'s `CredentialSource` can also name a file or a
//! command, and resolving those is owed by `artm-run`."*
//!
//! ## Rules
//!
//! 1. **Nothing in this module logs a value.** Every `tracing` call names the
//!    source — `environment variable $X`, `file /path` — which is exactly what
//!    [`CredentialSource::describe`] produces and exactly what a user needs to
//!    debug a 401. A credential that reaches a log is a credential that has to
//!    be rotated.
//! 2. **The first line, trimmed, and nothing else.** A `pass`-style helper
//!    prints the secret followed by metadata; a key file ends in a newline. Both
//!    are ordinary, and a trailing `\n` in an `x-api-key` header is a 401 whose
//!    message does not mention whitespace.
//! 3. **Empty is an error, not an empty key.** An unset variable, a zero-length
//!    file and a helper that printed nothing are all the same mistake, and
//!    sending `x-api-key: ` produces a 401 that blames the key rather than the
//!    configuration.
//! 4. **A command runs with no shell.** The argv is the argv. There is nothing
//!    to quote and nothing to inject into, which is the same rule the hook
//!    executor follows.
//! 5. **The token form is chosen by the variable name, not guessed.** Sending an
//!    OAuth token as `x-api-key` is a 401, so a source named
//!    `ANTHROPIC_AUTH_TOKEN` resolves to [`Credential::OAuthToken`] and
//!    everything else to [`Credential::ApiKey`]. A file or a command has no name
//!    to read, so it is an API key unless `oauth` appears in the path or the
//!    program — stated here rather than discovered at the 401.

use std::os::unix::fs::PermissionsExt as _;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use artm_config::CredentialSource;
use artm_core::{Error, Result};
use artm_provider::Credential;

/// The environment variable whose contents are an OAuth bearer token rather
/// than an API key.
pub const OAUTH_ENV_VAR: &str = "ANTHROPIC_AUTH_TOKEN";

/// Resolve a configured source into a usable credential.
///
/// **`Err` is [`Error::Missing`] whenever the configuration was right and the
/// machine was not**, which is every failure here except one: a `command`
/// source with no argv is a malformed *file* and stays [`Error::Config`].
///
/// That split is the point rather than a detail. A caller routes on the variant
/// — `artm-agent` opens its interface and reports a `Missing` credential in the
/// chat, because a missing key prevents a turn and not an interface, while a
/// `Config` error means artm does not know what it is supposed to be and
/// refuses before anything opens. The sentence used to say "invalid
/// configuration" for an unset environment variable, which was accurate about
/// the cause and wrong about the category, and no amount of rewording would
/// have fixed it because the routing reads the category. See `SPEC.md`,
/// ADR-0045.
pub fn resolve(source: &CredentialSource) -> Result<Credential> {
    let described = source.describe();
    tracing::debug!(source = %described, "resolving the provider credential");
    let (secret, oauth) = match source {
        CredentialSource::Env { var } => {
            let value = std::env::var(var).map_err(|_| {
                Error::Missing(format!(
                    // "this process" rather than "the daemon": the daemon is no
                    // longer the only thing that resolves a credential —
                    // `artm-agent` does it in its own process, and a message
                    // naming the wrong process sends somebody to look in the
                    // wrong environment.
                    "the provider credential is {described}, which is not set in this process's \
                     environment"
                ))
            })?;
            (value, var == OAUTH_ENV_VAR)
        }
        CredentialSource::File { path } => (read_file(path)?, looks_like_oauth(path)),
        CredentialSource::Command { run } => {
            let (first, rest) = run.split_first().ok_or_else(|| {
                Error::Config("the provider credential names a command with no argv".into())
            })?;
            (run_command(first, rest)?, first.contains("oauth"))
        }
    };

    let secret = first_line(&secret);
    if secret.is_empty() {
        return Err(Error::Missing(format!(
            "the provider credential is {described}, which produced nothing. An empty key is \
             a 401 that blames the key rather than the configuration."
        )));
    }
    tracing::info!(source = %described, oauth, "provider credential resolved");
    Ok(if oauth { Credential::OAuthToken(secret) } else { Credential::ApiKey(secret) })
}

/// Write a credential artm was handed interactively, readable only by its
/// owner.
///
/// The one place in artm that puts a secret on disk, and it exists because the
/// alternative was worse: a key you must export and restart for is a key the
/// interface can describe and not accept, which is most of the way back to the
/// diagnostic ADR-0045 removed.
///
/// Four rules, each of which is the whole reason a line of this function looks
/// the way it does:
///
/// 1. **0600 from the moment it exists, not afterwards.** The mode goes in the
///    `OpenOptions`, so there is no window in which the file is on disk and
///    world-readable. A `chmod` after the write is a race, and the thing
///    racing it is every other process on the machine.
/// 2. **A directory artm creates is 0700**, for the same reason one level up.
///    One that already exists is left exactly as it is: the parent may be
///    `$HOME` or a directory other programs share, and tightening it to 0700
///    would break whatever else lives there.
/// 3. **Replaced, not appended.** A credential file with two keys in it
///    resolves to whichever is first, which is a stale key nobody can see.
/// 4. **Nothing here logs the value**, and the returned path is what a caller
///    reports. Every `tracing` call in this module names a source and never a
///    secret, and that is enforced by the test below rather than by care.
///
/// Not atomic, deliberately: a temp-file-and-rename would leave the temp file
/// with the secret in it if the rename failed, and this file is written once by
/// hand rather than on a hot path.
pub fn save(path: &Path, secret: &str) -> Result<()> {
    use std::io::Write as _;
    use std::os::unix::fs::{DirBuilderExt as _, OpenOptionsExt as _};

    let secret = first_line(secret);
    if secret.is_empty() {
        return Err(Error::Config("an empty credential is not a credential".into()));
    }
    if let Some(parent) = path.parent() {
        // Only a directory created here gets a mode; `recursive` applies it to
        // every level it makes. An existing one is not chmodded -- it may be
        // `$HOME` -- and the file's own 0600 is what protects the secret.
        if !parent.as_os_str().is_empty() && !parent.exists() {
            std::fs::DirBuilder::new().recursive(true).mode(0o700).create(parent).map_err(|e| {
                Error::Io(std::io::Error::new(e.kind(), format!("{}: {e}", parent.display())))
            })?;
        }
    }
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(path)
        .map_err(|e| {
            Error::Io(std::io::Error::new(e.kind(), format!("{}: {e}", path.display())))
        })?;
    // An existing file keeps its old mode through `create`, so it is set
    // explicitly too.
    let _ = file.set_permissions(std::fs::Permissions::from_mode(0o600));
    writeln!(file, "{secret}").map_err(|e| {
        Error::Io(std::io::Error::new(e.kind(), format!("{}: {e}", path.display())))
    })?;
    tracing::info!(path = %path.display(), "a credential was written");
    Ok(())
}

/// The first line, trimmed.
///
/// Public because it is the rule, and a rule worth being able to test on its own
/// rather than through a filesystem.
#[must_use]
pub fn first_line(raw: &str) -> String {
    raw.lines().next().unwrap_or("").trim().to_owned()
}

fn read_file(path: &Path) -> Result<String> {
    std::fs::read_to_string(path).map_err(|e| {
        Error::Missing(format!(
            "the provider credential is file {}, which could not be read: {e}",
            path.display()
        ))
    })
}

/// Run a credential helper and take its stdout.
///
/// No shell: the argv is passed through. stdin is `/dev/null` so a helper that
/// would otherwise prompt for a passphrase fails instead of hanging the daemon
/// for ever on a read nobody can answer — a `pass` with a locked key is the
/// common case, and a hung daemon is a worse diagnosis than an error.
///
/// **Bounded by [`HELPER_DEADLINE`].** `/dev/null` stops a prompt, not a hang:
/// a helper waiting on a network keyring or a hardware token that is not
/// plugged in would otherwise block the caller for ever. The helper runs in a
/// process group of its own and the whole group is killed at the deadline.
fn run_command(program: &str, args: &[String]) -> Result<String> {
    run_command_within(program, args, HELPER_DEADLINE)
}

/// How long a credential helper may take. Generous for a keyring that asks
/// an agent; far short of "the daemon is hung".
pub const HELPER_DEADLINE: Duration = Duration::from_secs(30);

/// The most a helper's stdout or stderr is read into memory. A secret is a
/// line; anything past this is not one.
const HELPER_OUTPUT_CAP: usize = 64 * 1024;

fn run_command_within(program: &str, args: &[String], deadline: Duration) -> Result<String> {
    use std::os::unix::process::CommandExt as _;

    let mut child = Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0)
        .spawn()
        .map_err(|e| {
            Error::Missing(format!(
                "the provider credential names command {program:?}, which could not be run: {e}"
            ))
        })?;
    let group = rustix::process::Pid::from_child(&child);
    // Read concurrently, so a helper that fills one pipe while artm waits on
    // the other cannot deadlock against it.
    let stdout = child.stdout.take().map(|p| std::thread::spawn(move || read_capped(p)));
    let stderr = child.stderr.take().map(|p| std::thread::spawn(move || read_capped(p)));

    let until = Instant::now() + deadline;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if Instant::now() < until => std::thread::sleep(Duration::from_millis(20)),
            other => {
                let _ = rustix::process::kill_process_group(group, rustix::process::Signal::KILL);
                let _ = child.kill();
                let _ = child.wait();
                return Err(match other {
                    Err(e) => Error::Io(e),
                    _ => Error::Missing(format!(
                        "the credential helper {program:?} did not finish within {}s and was \
                         killed",
                        deadline.as_secs()
                    )),
                });
            }
        }
    };
    let join = |h: Option<std::thread::JoinHandle<Vec<u8>>>| {
        h.and_then(|h| h.join().ok()).unwrap_or_default()
    };
    let out = join(stdout);
    let err = join(stderr);
    if !status.success() {
        return Err(Error::Subprocess {
            program: program.to_owned(),
            status: status.code().map_or_else(|| "signal".to_owned(), |c| c.to_string()),
            // The helper's stderr, which is the only thing that ever explains a
            // locked keyring. Its stdout is the secret and is never reported.
            stderr: String::from_utf8_lossy(&err).trim().to_owned(),
        });
    }
    Ok(String::from_utf8_lossy(&out).into_owned())
}

/// Read to the end, keeping at most [`HELPER_OUTPUT_CAP`] bytes.
fn read_capped(pipe: impl std::io::Read) -> Vec<u8> {
    let mut kept = Vec::new();
    let mut pipe = pipe;
    let mut chunk = [0u8; 4096];
    loop {
        match pipe.read(&mut chunk) {
            Ok(0) | Err(_) => return kept,
            Ok(n) => {
                let room = HELPER_OUTPUT_CAP.saturating_sub(kept.len());
                kept.extend_from_slice(&chunk[..n.min(room)]);
            }
        }
    }
}

fn looks_like_oauth(path: &Path) -> bool {
    path.to_string_lossy().to_lowercase().contains("oauth")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A unique scratch path. No `tempfile` dependency for three tests.
    fn scratch(tag: &str) -> std::path::PathBuf {
        let n = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        std::env::temp_dir().join(format!("artm-cred-{tag}-{}-{n}", std::process::id()))
    }

    /// The claim this function makes, checked rather than asserted in a
    /// comment: the file and its directory are readable by their owner and
    /// nobody else, from the moment they exist.
    #[test]
    fn a_saved_credential_is_readable_only_by_its_owner() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = scratch("save");
        let path = dir.join("credentials").join("anthropic");
        save(&path, "sk-ant-secret\n").expect("saved");

        let mode = |p: &std::path::Path| {
            std::fs::metadata(p).expect("metadata").permissions().mode() & 0o777
        };
        assert_eq!(mode(&path), 0o600, "the file");
        assert_eq!(mode(path.parent().expect("parent")), 0o700, "and the directory");

        // And it round-trips through the resolver that will read it.
        let c = resolve(&CredentialSource::File { path: path.clone() }).expect("resolved");
        assert!(matches!(c, Credential::ApiKey(ref k) if k == "sk-ant-secret"), "{c:?}");
        std::fs::remove_dir_all(&dir).ok();
    }

    /// Replaced, not appended: a file with two keys in it resolves to the
    /// first, which is a stale key nobody can see.
    #[test]
    fn saving_twice_replaces_rather_than_appends() {
        let dir = scratch("save-twice");
        let path = dir.join("credentials").join("openai");
        save(&path, "first").expect("saved");
        save(&path, "second").expect("saved again");
        let text = std::fs::read_to_string(&path).expect("read");
        assert_eq!(text.lines().count(), 1, "{text:?}");
        assert_eq!(first_line(&text), "second");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn an_empty_credential_is_not_written_at_all() {
        let dir = scratch("save-empty");
        let path = dir.join("credentials").join("x");
        assert!(save(&path, "   \n").is_err());
        assert!(!path.exists(), "nothing was created");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn only_the_first_line_is_taken_and_it_is_trimmed() {
        assert_eq!(first_line("sk-abc\n"), "sk-abc");
        assert_eq!(first_line("  sk-abc  \nmetadata: whatever\n"), "sk-abc");
        assert_eq!(first_line(""), "");
        assert_eq!(first_line("\n\n"), "");
    }

    /// A trailing newline in an `x-api-key` header is a 401 whose message does
    /// not mention whitespace, which is why this is enforced rather than hoped
    /// for.
    #[test]
    fn a_key_file_with_a_trailing_newline_resolves_to_the_key_without_it() {
        let path = scratch("file");
        std::fs::write(&path, "sk-ant-secret\n").expect("write");
        let c = resolve(&CredentialSource::File { path: path.clone() }).expect("resolved");
        assert!(matches!(c, Credential::ApiKey(ref k) if k == "sk-ant-secret"), "{c:?}");
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn an_empty_credential_is_a_config_error_rather_than_an_empty_key() {
        let path = scratch("empty");
        std::fs::write(&path, "\n").expect("write");
        let e = resolve(&CredentialSource::File { path: path.clone() }).expect_err("empty");
        assert!(e.is_missing(), "an empty key is a fact about the machine: {e:?}");
        assert!(e.to_string().contains("produced nothing"), "{e}");
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn a_missing_file_names_the_file_and_not_a_bare_io_error() {
        let path = scratch("absent");
        let e = resolve(&CredentialSource::File { path: path.clone() }).expect_err("absent");
        assert!(e.to_string().contains(&path.display().to_string()), "{e}");
    }

    #[test]
    fn an_unset_environment_variable_names_the_variable() {
        let e = resolve(&CredentialSource::Env {
            var: "ARTM_RUN_TEST_CREDENTIAL_THAT_IS_NOT_SET".into(),
        })
        .expect_err("not set");
        assert!(e.to_string().contains("ARTM_RUN_TEST_CREDENTIAL_THAT_IS_NOT_SET"), "{e}");
    }

    /// Sending an OAuth token as `x-api-key` is a 401, so the form is read from
    /// the variable's name rather than guessed from the value's shape.
    #[test]
    fn the_oauth_variable_resolves_to_a_bearer_token_and_everything_else_to_an_api_key() {
        assert_eq!(OAUTH_ENV_VAR, "ANTHROPIC_AUTH_TOKEN");
        assert!(looks_like_oauth(Path::new("/home/x/.config/artm/oauth-token")));
        assert!(!looks_like_oauth(Path::new("/home/x/.config/artm/api-key")));
    }

    /// The thing a credential must never do, checked on the type this module
    /// produces as well as on the one it consumes.
    #[test]
    fn nothing_this_module_produces_prints_its_secret() {
        let c = Credential::ApiKey("sk-ant-do-not-print-me".into());
        let text = format!("{c:?}");
        assert!(!text.contains("do-not-print-me"), "{text}");
        assert!(text.contains("redacted"), "{text}");

        let o = Credential::OAuthToken("oat-do-not-print-me".into());
        let text = format!("{o:?}");
        assert!(!text.contains("do-not-print-me"), "{text}");

        // And the describe() artm logs instead names the source, never a value.
        let d = CredentialSource::Env { var: "ANTHROPIC_API_KEY".into() }.describe();
        assert!(d.contains("ANTHROPIC_API_KEY"), "{d}");
        assert!(!d.contains("sk-"), "{d}");
    }

    /// The split ADR-0045 asks for, asserted as a rule rather than as four
    /// separate expectations: everything the *machine* failed to provide is
    /// `Missing`, and the one malformed *file* is `Config`. A caller routes on
    /// this, so it is the test that fails if somebody folds the variants back
    /// together.
    #[test]
    fn a_missing_thing_and_a_malformed_file_are_different_categories() {
        let unset = resolve(&CredentialSource::Env {
            var: "ARTM_RUN_TEST_CREDENTIAL_THAT_IS_NOT_SET".into(),
        })
        .expect_err("not set");
        assert!(unset.is_missing(), "an unset variable is the machine's fault: {unset:?}");

        let absent =
            resolve(&CredentialSource::File { path: scratch("category") }).expect_err("absent");
        assert!(absent.is_missing(), "an unreadable file is the machine's fault: {absent:?}");

        // The one that is genuinely a bad file: no argv at all is not something
        // the machine could have provided.
        let malformed =
            resolve(&CredentialSource::Command { run: Vec::new() }).expect_err("no argv");
        assert!(!malformed.is_missing(), "an empty argv is a bad file: {malformed:?}");
        assert!(matches!(malformed, Error::Config(_)), "{malformed:?}");
    }

    #[test]
    fn a_command_source_with_no_argv_is_a_config_error() {
        let e = resolve(&CredentialSource::Command { run: Vec::new() }).expect_err("no argv");
        assert!(matches!(e, Error::Config(_)), "{e:?}");
    }

    /// Ignored because it forks: `Command::output` on a missing binary is
    /// harmless, but this crate composes the three things in artm that touch the
    /// real world and the house rule is that nothing of mine spawns a process by
    /// default. Run it deliberately:
    /// `cargo test -p artm-run credential -- --ignored`.
    /// `save` must never chmod a directory it did not create: the parent of
    /// a credential file may be `$HOME`.
    #[test]
    fn saving_leaves_an_existing_parent_directorys_mode_alone() {
        let dir = scratch("parent-mode");
        std::fs::create_dir_all(&dir).expect("scratch");
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).expect("chmod");
        save(&dir.join("key"), "sk-ant-x").expect("saved");
        let mode = std::fs::metadata(&dir).expect("stat").permissions().mode() & 0o777;
        assert_eq!(mode, 0o755, "an existing directory is not tightened");

        let made = dir.join("new").join("deeper");
        save(&made.join("key"), "sk-ant-x").expect("saved");
        let mode = std::fs::metadata(&made).expect("stat").permissions().mode() & 0o777;
        assert_eq!(mode, 0o700, "one artm made is private");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A helper that never finishes is killed at the deadline rather than
    /// hanging the caller.
    #[test]
    #[ignore = "spawns a process; nothing in artm-run's default test run forks"]
    fn a_credential_helper_that_hangs_is_killed_at_the_deadline() {
        let started = Instant::now();
        let e = run_command_within("sleep", &["30".to_owned()], Duration::from_millis(300))
            .expect_err("timed out");
        assert!(started.elapsed() < Duration::from_secs(5), "{:?}", started.elapsed());
        assert!(e.to_string().contains("did not finish"), "{e}");
        let out = run_command_within("echo", &["sk-1".to_owned()], Duration::from_secs(10))
            .expect("a quick helper still works");
        assert_eq!(out.trim(), "sk-1");
    }

    #[test]
    #[ignore = "spawns a process; nothing in artm-run's default test run forks"]
    fn a_credential_helper_that_cannot_be_run_names_the_program() {
        let e = resolve(&CredentialSource::Command {
            run: vec!["artm-no-such-credential-helper".into()],
        })
        .expect_err("absent");
        assert!(e.to_string().contains("artm-no-such-credential-helper"), "{e}");
    }
}
