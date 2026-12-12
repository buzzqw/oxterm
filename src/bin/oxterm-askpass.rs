//! `SSH_ASKPASS` helper for connections whose password lives in the keyring.
//!
//! `ssh` runs this with the prompt as its argument and reads the answer from
//! stdout. It answers on its own only for a password or one-time code prompt that
//! names the connection's target, once per `ssh` process (see
//! `headless::askpass`). Every
//! other prompt is shown on the controlling terminal, which `ssh` shares with
//! this process, so host-key checks and passphrases stay with the person. With
//! no terminal the helper fails, which `ssh` treats as a refusal.
//!
//! It links neither GTK nor VTE: it starts for a single prompt and must work
//! wherever `ssh` does.

use std::fs::{File, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::os::unix::io::AsRawFd;
use std::process::ExitCode;

use oxterm::headless::askpass::{self, Decision};

fn main() -> ExitCode {
    // `args()` panics on a non-UTF-8 prompt (the server controls this
    // argument); lossy conversion keeps valid UTF-8 prompts byte-identical.
    let prompt = std::env::args_os()
        .nth(1)
        .map(|arg| arg.to_string_lossy().into_owned())
        .unwrap_or_default();
    let target = std::env::var(askpass::ENV_TARGET).unwrap_or_default();
    let id = std::env::var(askpass::ENV_ID).unwrap_or_default();
    let totp = std::env::var_os(askpass::ENV_TOTP).is_some();
    let answer = match askpass::decide(&prompt, &target, totp) {
        Decision::UseStoredPassword => stored_password(&id).or_else(|| ask(&prompt, false)),
        Decision::UseTotpCode => stored_code(&id).or_else(|| ask(&prompt, false)),
        Decision::AskVisible => ask(&prompt, true),
        Decision::AskHidden => ask(&prompt, false),
    };
    match answer {
        Some(answer) => {
            let mut stdout = std::io::stdout().lock();
            if writeln!(stdout, "{}", answer).is_err() {
                return ExitCode::FAILURE;
            }
            ExitCode::SUCCESS
        }
        None => ExitCode::FAILURE,
    }
}

fn stored_password(id: &str) -> Option<String> {
    if id.is_empty() || !first_attempt("password") {
        return None;
    }
    askpass::lookup_secret(id)
}

fn stored_code(id: &str) -> Option<String> {
    if id.is_empty() || !first_attempt("totp") {
        return None;
    }
    askpass::lookup_totp_code(id)
}

/// The parent is the `ssh` process that asked.
fn first_attempt(kind: &str) -> bool {
    askpass::first_attempt(std::os::unix::process::parent_id(), kind)
}

// Saved terminal state for the signal handler below. Plain statics (not a
// `Mutex`/`OnceLock`) because the handler must read them without locking:
// `tcsetattr`, `signal` and `raise` are async-signal-safe, a lock is not.
// Written once, before echo is disabled, and only ever read afterwards.
static mut SAVED_FD: libc::c_int = -1;
static mut SAVED_TERMIOS: Option<libc::termios> = None;

/// Restore the saved terminal settings, then die the way the signal asked:
/// reset the disposition to default and re-raise, so the exit status (and
/// any core/dump semantics) is exactly the unhandled-signal one. Without
/// this, SIGINT/SIGTERM/SIGHUP during the hidden prompt would leave the
/// user's terminal with ECHO off and ECHONL on.
extern "C" fn restore_echo_and_reraise(sig: libc::c_int) {
    // SAFETY: `SAVED_FD`/`SAVED_TERMIOS` are set before the handler is
    // installed and never mutated afterwards; both are copied out rather
    // than referenced. `tcsetattr` only reads the copy.
    unsafe {
        if SAVED_FD >= 0 {
            if let Some(saved) = SAVED_TERMIOS {
                libc::tcsetattr(SAVED_FD, libc::TCSAFLUSH, &saved);
            }
        }
        libc::signal(sig, libc::SIG_DFL);
        libc::raise(sig);
    }
}

/// Install `restore_echo_and_reraise` for the terminating signals. Called
/// just before echo is disabled, closing the race where a signal arrives
/// after `tcsetattr` but before a handler could be installed.
fn install_echo_restore_handler(fd: libc::c_int, saved: libc::termios) {
    // SAFETY: handler and statics as above; `sigaction` with a zeroed
    // struct (empty mask, no flags) only sets the disposition.
    unsafe {
        SAVED_FD = fd;
        SAVED_TERMIOS = Some(saved);
        let mut action: libc::sigaction = std::mem::zeroed();
        action.sa_sigaction = restore_echo_and_reraise as extern "C" fn(libc::c_int) as usize;
        libc::sigemptyset(&mut action.sa_mask);
        for sig in [libc::SIGINT, libc::SIGTERM, libc::SIGHUP] {
            libc::sigaction(sig, &action, std::ptr::null_mut());
        }
    }
}

/// Ask on `/dev/tty`; `None` when there is no terminal or it is closed.
fn ask(prompt: &str, echo: bool) -> Option<String> {
    let mut tty: File = OpenOptions::new()
        .read(true)
        .write(true)
        .open("/dev/tty")
        .ok()?;
    let fd = tty.as_raw_fd();
    let mut saved = std::mem::MaybeUninit::<libc::termios>::uninit();
    // SAFETY: `fd` is open for the whole function and `saved` is only read after
    // `tcgetattr` initialized it.
    let saved = unsafe {
        if libc::tcgetattr(fd, saved.as_mut_ptr()) != 0 {
            return None;
        }
        saved.assume_init()
    };
    if !echo {
        install_echo_restore_handler(fd, saved);
        let mut hidden = saved;
        hidden.c_lflag &= !libc::ECHO;
        hidden.c_lflag |= libc::ECHONL;
        // SAFETY: as above. Reading a secret with echo still on would print it
        // in cleartext, so fail closed if the terminal refuses the change.
        if unsafe { libc::tcsetattr(fd, libc::TCSAFLUSH, &hidden) } != 0 {
            return None;
        }
    }
    let _ = tty.write_all(prompt.as_bytes());
    let _ = tty.flush();
    let mut line = String::new();
    let read = BufReader::new(&tty).read_line(&mut line);
    if !echo {
        // SAFETY: as above.
        unsafe {
            libc::tcsetattr(fd, libc::TCSAFLUSH, &saved);
        }
    }
    match read {
        Ok(0) | Err(_) => None,
        Ok(_) => Some(line.trim_end_matches(['\n', '\r']).to_string()),
    }
}
