//! Decisions of `oxterm-askpass`, and the keyring it reads.
//!
//! With `SSH_ASKPASS_REQUIRE=force`, `ssh` sends *every* prompt to the helper:
//! the password, but also the host-key confirmation, key passphrases and
//! one-time codes. Answering the wrong one is a security bug, so the rule is an
//! allow-list of the password prompt that names the user and host this
//! connection targets. A `ProxyJump` bastion asks with its own name and must
//! never receive the target's password; a generic `Password:` could come from
//! either, so it is not answered. Everything else goes to the terminal, where
//! the person decides.
//!
//! Secrets stay out of argument vectors and the environment: the helper
//! receives the connection id and the expected prompt, and the keyring is read
//! through `secret-tool`, with the password crossing stdin and stdout only.

use std::ffi::OsString;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use super::paths;

pub const ENV_ID: &str = "OXTERM_ASKPASS_ID";
pub const ENV_TARGET: &str = "OXTERM_ASKPASS_TARGET";
pub const ENV_TOTP: &str = "OXTERM_ASKPASS_TOTP";
pub const HELPER_NAME: &str = "oxterm-askpass";

const SECRET_ATTRIBUTE: &str = "oxterm-connection";
const TOTP_ATTRIBUTE: &str = "oxterm-connection-totp";
/// A marker this old belongs to an earlier `ssh` that reused the pid.
const ATTEMPT_MAX_AGE: Duration = Duration::from_secs(300);

/// What the helper should do with one prompt.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Decision {
    /// Answer from the keyring.
    UseStoredPassword,
    /// Answer with a code computed from the secret in the keyring.
    UseTotpCode,
    /// Ask on the terminal with echo: a question such as the host-key check.
    AskVisible,
    /// Ask on the terminal without echo: a passphrase, code or other password.
    AskHidden,
}

/// `user@host` as `ssh -G` resolved it, which is what its prompt will name.
pub fn target_from_config(effective_config: &str) -> Option<String> {
    let value = |key: &str| {
        effective_config.lines().find_map(|line| {
            line.strip_prefix(key)
                .and_then(|rest| rest.strip_prefix(' '))
                .map(str::trim)
                .filter(|value| !value.is_empty())
        })
    };
    Some(format!("{}@{}", value("user")?, value("hostname")?))
}

/// Classify a prompt against the expected target. Only a prompt that names the
/// target is ever answered automatically.
pub fn decide(prompt: &str, target: &str, totp: bool) -> Decision {
    let trimmed = prompt.trim();
    // OpenSSH prefixes what a server asks with `(user@host)`, so this is bound to
    // the target just as the password prompt is. A bastion's code prompt names
    // the bastion, and the secret is not its to receive.
    if totp && !target.is_empty() {
        if let Some(question) = trimmed.strip_prefix(&format!("({}) ", target)) {
            let question = question.to_lowercase();
            if [
                "verification code",
                "one-time",
                "otp",
                "authenticator",
                "token",
            ]
            .iter()
            .any(|word| question.contains(word))
            {
                return Decision::UseTotpCode;
            }
        }
    }
    // Keyboard-interactive (PAM) servers ask through OpenSSH's own
    // `(user@host) Password:`, which names the target just as well. Any other
    // text after the prefix is the server's: a code, or a question.
    if !target.is_empty()
        && (trimmed == format!("{}'s password:", target)
            || trimmed == format!("({}) Password:", target))
    {
        return Decision::UseStoredPassword;
    }
    let lower = trimmed.to_lowercase();
    // The host-key prompt asks for yes/no/[fingerprint]; those answers are not
    // secret, and the person has to read what they type.
    if lower.contains("yes/no") || lower.contains("fingerprint") {
        return Decision::AskVisible;
    }
    Decision::AskHidden
}

fn attempts_dir() -> PathBuf {
    paths::config_dir().join("askpass")
}

/// True the first time it is called for a given `ssh` process. A wrong stored
/// password must not be replayed: `ssh` would retry it until the server locks
/// the account, so a second prompt goes to the person instead.
pub fn first_attempt(ssh_pid: u32, kind: &str) -> bool {
    first_attempt_in(&attempts_dir(), &format!("{}-{}", ssh_pid, kind))
}

fn first_attempt_in(dir: &Path, marker: &str) -> bool {
    let builder = {
        let mut builder = fs::DirBuilder::new();
        builder.recursive(true).mode(0o700);
        builder
    };
    if builder.create(dir).is_err() {
        // Without a marker a retry cannot be detected, so do not answer.
        return false;
    }
    purge_stale(dir);
    OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(dir.join(marker))
        .is_ok()
}

fn purge_stale(dir: &Path) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let stale = entry
            .metadata()
            .and_then(|metadata| metadata.modified())
            .ok()
            .and_then(|modified| modified.elapsed().ok())
            .is_some_and(|age| age > ATTEMPT_MAX_AGE);
        if stale {
            let _ = fs::remove_file(entry.path());
        }
    }
}

// ── Keyring ──────────────────────────────────────────────────

/// `secret-tool` talks to the user's keyring daemon; a wedged daemon must not
/// wedge the password prompt that asked for it.
const KEYRING_TIMEOUT: Duration = Duration::from_secs(5);
/// More stdout than this is not a stored secret; stop reading there.
const MAX_KEYRING_OUTPUT: u64 = 128 * 1024;

struct BoundedOutput {
    status: ExitStatus,
    stdout: Vec<u8>,
}

/// Run a keyring command with a deadline and capped output. On expiry the
/// child is killed (a direct kill is enough: `secret-tool` helpers do not
/// outlive it holding the pipes) and the caller sees an error, never a hang.
///
/// Both pipes are drained on their own threads from the start (as in
/// `commands::drain_capped`), and stdin is written on its own thread too:
/// otherwise a child emitting more than a pipe buffer holds (64 KiB) would
/// block until the deadline, and a large secret written before the deadline
/// was even computed could block forever against a child that never reads.
fn run_bounded(
    command: &mut Command,
    input: Option<&[u8]>,
    timeout: Duration,
) -> Result<BoundedOutput, String> {
    command
        .stdin(if input.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = command
        .spawn()
        .map_err(|error| format!("cannot run secret-tool: {}", error))?;
    // The deadline is fixed before any pipe I/O, stdin writing included.
    let deadline = Instant::now() + timeout;
    let cap = MAX_KEYRING_OUTPUT as usize;
    let mut stdout_reader = child
        .stdout
        .take()
        .map(|pipe| super::commands::drain_capped(pipe, cap));
    let mut stderr_reader = child
        .stderr
        .take()
        .map(|pipe| super::commands::drain_capped(pipe, cap));
    let mut stdin_writer = None;
    if let Some(bytes) = input {
        let Some(mut stdin) = child.stdin.take() else {
            let _ = child.kill();
            let _ = child.wait();
            return Err("cannot run secret-tool: no stdin".to_string());
        };
        let bytes = bytes.to_vec();
        stdin_writer = Some(thread::spawn(move || {
            // Dropping `stdin` at the end of the closure closes it,
            // signalling the end of the secret.
            stdin
                .write_all(&bytes)
                .map_err(|error| format!("cannot write to secret-tool: {}", error))
        }));
    }
    // A failed stdin write is fatal, as it was when written inline; check it
    // without blocking (the writer thread may be parked on a full pipe, in
    // which case the deadline below governs and the child is killed).
    let take_stdin_error =
        |writer: &mut Option<thread::JoinHandle<Result<(), String>>>| match writer {
            Some(handle) if handle.is_finished() => match writer.take().unwrap().join() {
                Ok(Ok(())) => None,
                Ok(Err(error)) => Some(error),
                Err(_) => Some("cannot write to secret-tool: writer panicked".to_string()),
            },
            _ => None,
        };
    let status = loop {
        if let Some(error) = take_stdin_error(&mut stdin_writer) {
            let _ = child.kill();
            let _ = child.wait();
            return Err(error);
        }
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err("secret-tool timed out".to_string());
                }
                thread::sleep(Duration::from_millis(10));
            }
            Err(error) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!("secret-tool failed: {}", error));
            }
        }
    };
    // The child has exited; its pipes close once it is gone, but a helper it
    // spawned could in principle hold one open. Join the drain/writer threads
    // only within the same deadline, then report a timeout rather than hang.
    loop {
        let readers_done = stdout_reader
            .as_ref()
            .is_none_or(|handle| handle.is_finished())
            && stderr_reader
                .as_ref()
                .is_none_or(|handle| handle.is_finished());
        let writer_done = stdin_writer
            .as_ref()
            .is_none_or(|handle| handle.is_finished());
        if readers_done && writer_done {
            break;
        }
        if Instant::now() >= deadline {
            return Err("secret-tool timed out".to_string());
        }
        thread::sleep(Duration::from_millis(10));
    }
    if let Some(error) = take_stdin_error(&mut stdin_writer) {
        return Err(error);
    }
    let empty = || super::commands::CappedOutput {
        bytes: Vec::new(),
        truncated: false,
    };
    let stdout = stdout_reader
        .take()
        .map(|handle| handle.join().unwrap_or_else(|_| empty()))
        .unwrap_or_else(empty);
    let _stderr = stderr_reader
        .take()
        .map(|handle| handle.join().unwrap_or_else(|_| empty()));
    if stdout.truncated {
        // More output than could be a stored secret: refuse it rather than
        // hand a truncated prefix to ssh as if it were the whole secret.
        return Err(format!(
            "secret-tool output exceeds the {} byte limit",
            MAX_KEYRING_OUTPUT
        ));
    }
    Ok(BoundedOutput {
        status,
        stdout: stdout.bytes,
    })
}

pub fn keyring_available() -> bool {
    let mut command = Command::new("secret-tool");
    command.arg("--version");
    run_bounded(&mut command, None, KEYRING_TIMEOUT).is_ok()
}

/// The stored password, without its line ending.
pub fn lookup_secret(id: &str) -> Option<String> {
    lookup(SECRET_ATTRIBUTE, id)
}

/// The current one-time code, computed from what is stored for this entry.
///
/// Old entries hold a bare Base32 secret (six digits, SHA-1, 30 seconds). An
/// `otpauth://` URI also carries digits, period and algorithm, so it is parsed
/// and those parameters are used. Nothing else is interpreted as a URI: a bare
/// secret pasted with surrounding spaces still works as before.
pub fn lookup_totp_code(id: &str) -> Option<String> {
    totp_code_from_secret(&lookup(TOTP_ATTRIBUTE, id)?)
}

/// Compute a code from a stored TOTP value. Kept separate from the keyring read
/// so the two formats can be tested without `secret-tool`.
pub fn totp_code_from_secret(stored: &str) -> Option<String> {
    let text = stored.trim();
    if text.to_ascii_lowercase().starts_with("otpauth://") {
        let (secret, params) = super::totp::parse_otpauth_uri(text).ok()?;
        super::totp::current_code_with(&secret, params)
    } else {
        super::totp::current_code(text)
    }
}

fn lookup(attribute: &str, id: &str) -> Option<String> {
    let mut command = Command::new("secret-tool");
    command.args(["lookup", attribute, id]);
    let output = run_bounded(&mut command, None, KEYRING_TIMEOUT).ok()?;
    if !output.status.success() {
        return None;
    }
    let secret = String::from_utf8(output.stdout).ok()?;
    let secret = secret.trim_end_matches(['\n', '\r']);
    (!secret.is_empty()).then(|| secret.to_string())
}

pub fn store_secret(id: &str, label: &str, secret: &str) -> Result<(), String> {
    store(
        SECRET_ATTRIBUTE,
        id,
        &format!("Oxterm SSH: {}", label),
        secret,
    )
}

pub fn store_totp_secret(id: &str, label: &str, secret: &str) -> Result<(), String> {
    store(
        TOTP_ATTRIBUTE,
        id,
        &format!("Oxterm SSH one-time code: {}", label),
        secret,
    )
}

fn store(attribute: &str, id: &str, label: &str, secret: &str) -> Result<(), String> {
    let mut command = Command::new("secret-tool");
    command.args(["store", &format!("--label={}", label), attribute, id]);
    let output = run_bounded(&mut command, Some(secret.as_bytes()), KEYRING_TIMEOUT)?;
    if output.status.success() {
        Ok(())
    } else {
        Err("the system keyring refused the password".to_string())
    }
}

pub fn clear_secret(id: &str) {
    clear(SECRET_ATTRIBUTE, id);
}

pub fn clear_totp_secret(id: &str) {
    clear(TOTP_ATTRIBUTE, id);
}

fn clear(attribute: &str, id: &str) {
    let mut command = Command::new("secret-tool");
    command.args(["clear", attribute, id]);
    let _ = run_bounded(&mut command, None, KEYRING_TIMEOUT);
}

/// Environment that makes `ssh` use the helper for this connection. It holds no
/// secret, so it may appear in the process list.
pub fn ssh_environment(helper: &Path, id: &str, target: &str) -> Vec<(String, String)> {
    vec![
        ("SSH_ASKPASS".to_string(), helper.display().to_string()),
        ("SSH_ASKPASS_REQUIRE".to_string(), "force".to_string()),
        (ENV_ID.to_string(), id.to_string()),
        (ENV_TARGET.to_string(), target.to_string()),
    ]
}

/// The helper installed next to `oxterm`, as the broker is.
///
/// Packages install it as `oxterm-askpass`; release archives carry versioned
/// names such as `oxterm-1.2.3-linux-x86_64` and
/// `oxterm-askpass-1.2.3-linux-x86_64`, so the suffix is derived like the
/// broker's.
pub fn helper_path() -> Option<PathBuf> {
    helper_path_for(&std::env::current_exe().ok()?)
}

fn helper_path_for(current: &Path) -> Option<PathBuf> {
    for name in helper_sibling_names(current) {
        let candidate = current.with_file_name(name);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

/// Names to look for next to the GUI binary.
fn helper_sibling_names(current: &Path) -> Vec<OsString> {
    let mut names = vec![OsString::from(HELPER_NAME)];
    if let Some(name) = current.file_name().and_then(|name| name.to_str()) {
        if let Some(rest) = name.strip_prefix("oxterm") {
            if !rest.is_empty() {
                names.push(OsString::from(format!("{HELPER_NAME}{rest}")));
            }
        }
    }
    names
}

#[cfg(test)]
mod tests {
    use super::*;

    const TARGET: &str = "admin@10.0.0.1";

    #[test]
    fn only_the_exact_target_password_prompt_is_answered() {
        assert_eq!(
            decide("admin@10.0.0.1's password: ", TARGET, false),
            Decision::UseStoredPassword
        );
        assert_eq!(
            decide("(admin@10.0.0.1) Password: ", TARGET, false),
            Decision::UseStoredPassword
        );
    }

    #[test]
    fn a_bastion_never_receives_the_target_password() {
        for prompt in [
            "admin@bastion's password: ",
            "(admin@bastion) Password: ",
            "(admin@10.0.0.1) Verification code: ",
            "root@10.0.0.1's password: ",
            "Password: ",
            "password: ",
            "admin@10.0.0.1.evil.example's password: ",
            "x admin@10.0.0.1's password: ",
        ] {
            assert_eq!(
                decide(prompt, TARGET, false),
                Decision::AskHidden,
                "{}",
                prompt
            );
        }
    }

    #[test]
    fn host_key_questions_are_visible_and_never_answered() {
        let prompt = "The authenticity of host 'h (1.2.3.4)' can't be established.\n\
                      ED25519 key fingerprint is SHA256:abc.\n\
                      Are you sure you want to continue connecting (yes/no/[fingerprint])? ";
        assert_eq!(decide(prompt, TARGET, false), Decision::AskVisible);
        assert_eq!(
            decide(
                "Please type 'yes', 'no' or the fingerprint: ",
                TARGET,
                false
            ),
            Decision::AskVisible
        );
    }

    #[test]
    fn passphrases_and_codes_go_to_the_person() {
        for prompt in [
            "Enter passphrase for key '/home/a/.ssh/id': ",
            "Verification code: ",
            "One-time password (OATH) for `admin': ",
        ] {
            assert_eq!(
                decide(prompt, TARGET, false),
                Decision::AskHidden,
                "{}",
                prompt
            );
        }
    }

    #[test]
    fn a_code_goes_only_to_the_target_and_only_when_enabled() {
        let prompt = "(admin@10.0.0.1) Verification code: ";
        assert_eq!(decide(prompt, TARGET, true), Decision::UseTotpCode);
        assert_eq!(decide(prompt, TARGET, false), Decision::AskHidden);
        for other in [
            "(admin@bastion) Verification code: ",
            "Verification code: ",
            "(admin@10.0.0.1) Enter your favorite color: ",
        ] {
            assert_eq!(
                decide(other, TARGET, true),
                Decision::AskHidden,
                "{}",
                other
            );
        }
        assert_eq!(
            decide("(admin@10.0.0.1) Password: ", TARGET, true),
            Decision::UseStoredPassword
        );
    }

    #[test]
    fn an_unknown_target_answers_nothing() {
        assert_eq!(decide("'s password: ", "", false), Decision::AskHidden);
    }

    #[test]
    fn target_comes_from_the_effective_configuration() {
        let config = "user admin\nhostname 10.0.0.1\nport 22\n";
        assert_eq!(target_from_config(config).as_deref(), Some(TARGET));
        assert_eq!(target_from_config("port 22\n"), None);
    }

    #[test]
    fn a_stored_password_is_offered_only_once_per_ssh() {
        let dir = std::env::temp_dir().join(format!("oxterm-askpass-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        assert!(first_attempt_in(&dir, "41-password"));
        assert!(
            !first_attempt_in(&dir, "41-password"),
            "a retry goes to the person"
        );
        assert!(
            first_attempt_in(&dir, "42-password"),
            "another ssh starts over"
        );
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(&dir).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o700);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn the_environment_carries_no_secret() {
        let env = ssh_environment(Path::new("/x/oxterm-askpass"), "c1", TARGET);
        assert!(env
            .iter()
            .any(|(k, v)| k == "SSH_ASKPASS_REQUIRE" && v == "force"));
        assert!(env.iter().any(|(k, v)| k == ENV_TARGET && v == TARGET));
        assert_eq!(env.len(), 4);
    }

    #[test]
    fn a_versioned_helper_is_found_next_to_a_versioned_gui() {
        let dir = std::env::temp_dir().join(format!("oxterm-askpass-path-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let gui = dir.join("oxterm-linux-x86-64");
        fs::write(&gui, b"gui").unwrap();
        assert_eq!(helper_path_for(&gui), None);

        let helper = dir.join("oxterm-askpass-linux-x86-64");
        fs::write(&helper, b"helper").unwrap();
        assert_eq!(helper_path_for(&gui), Some(helper));
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn helper_sibling_names_cover_installed_and_versioned_binaries() {
        assert_eq!(
            helper_sibling_names(Path::new("/usr/bin/oxterm")),
            vec![OsString::from("oxterm-askpass")]
        );
        assert_eq!(
            helper_sibling_names(Path::new("/tmp/oxterm-1.2.3-linux-x86_64")),
            vec![
                OsString::from("oxterm-askpass"),
                OsString::from("oxterm-askpass-1.2.3-linux-x86_64"),
            ]
        );
    }

    #[test]
    fn a_bare_secret_still_gives_the_six_digit_code() {
        let secret = "GEZDGNBVGY3TQOJQGEZDGNBVGY3TQOJQ";
        assert_eq!(
            totp_code_from_secret(&format!(" {} \n", secret)),
            super::super::totp::current_code(secret)
        );
    }

    #[test]
    fn a_stored_uri_honours_digits_period_and_algorithm() {
        let secret = "GEZDGNBVGY3TQOJQGEZDGNBVGY3TQOJQ";
        let uri = format!(
            "otpauth://totp/Issuer:user?secret={}&digits=8&period=60&algorithm=SHA256",
            secret
        );
        let (parsed, params) = super::super::totp::parse_otpauth_uri(&uri).unwrap();
        assert_eq!(
            totp_code_from_secret(&uri),
            super::super::totp::current_code_with(&parsed, params)
        );
        assert_eq!(totp_code_from_secret(&uri).unwrap().len(), 8);
        assert_ne!(totp_code_from_secret(&uri), totp_code_from_secret(secret));
    }

    #[test]
    fn a_keyring_command_is_bounded_in_time_and_output() {
        let mut printf = Command::new("printf");
        printf.arg("hello");
        let output = run_bounded(&mut printf, None, Duration::from_secs(5)).unwrap();
        assert!(output.status.success());
        assert_eq!(output.stdout, b"hello");

        let started = Instant::now();
        let mut sleeper = Command::new("sh");
        sleeper.args(["-c", "exec sleep 30"]);
        let result = run_bounded(&mut sleeper, None, Duration::from_millis(100));
        assert!(result.is_err(), "a hung keyring tool must not hang us");
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "killed at the deadline, not after the sleep"
        );
    }

    #[test]
    fn output_past_a_pipe_buffer_is_drained_not_deadlocked() {
        // More than a 64 KiB pipe buffer on both streams: without concurrent
        // draining the child blocks until the deadline instead of finishing.
        let started = Instant::now();
        let mut noisy = Command::new("sh");
        noisy.args([
            "-c",
            "head -c 200000 /dev/zero >&2; head -c 200000 /dev/zero",
        ]);
        let result = run_bounded(&mut noisy, None, Duration::from_secs(5));
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "drained and refused at the cap, not burned to the deadline"
        );
        assert!(
            result.is_err(),
            "output over the cap is an error, not a truncated secret"
        );
    }

    #[test]
    fn a_large_secret_to_a_non_reading_child_still_times_out() {
        // The stdin write runs on its own thread under the same deadline:
        // >64 KiB to a child that never reads must not block here forever.
        let started = Instant::now();
        let mut sleeper = Command::new("sh");
        sleeper.args(["-c", "exec sleep 30"]);
        let secret = vec![b'x'; 200_000];
        let result = run_bounded(&mut sleeper, Some(&secret), Duration::from_millis(200));
        assert!(
            result.is_err(),
            "a non-reading child is killed at the deadline"
        );
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "the stdin write did not block past the deadline"
        );
    }

    #[test]
    fn a_broken_uri_is_not_answered() {
        assert_eq!(totp_code_from_secret("otpauth://totp/x?issuer=y"), None);
        assert_eq!(
            totp_code_from_secret("otpauth://totp/x?secret=GEZDGNBV&digits=9"),
            None
        );
        assert_eq!(totp_code_from_secret("not base32!"), None);
    }
}
