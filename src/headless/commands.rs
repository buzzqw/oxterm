//! Short external commands that can be interrupted while their output is read.
//!
//! `Command::output()` waits until the child exits and cannot be cancelled:
//! closing the dock used to leave `ssh` (and its `tail`/`find` helpers) running
//! for minutes. We spawn in a new session, drain both pipes on their own
//! threads and poll `try_wait`, so a stop flag can kill the whole process tree
//! promptly. No GTK here.

use std::io::Read;
use std::os::unix::process::CommandExt;
use std::process::{Child, Command, Output, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::Duration;

/// Why a cancellable command did not produce output.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CommandError {
    /// The caller set the stop flag; the process group was killed.
    Cancelled,
    /// The program could not be started or waited for.
    Failed(String),
}

/// Stop a child and everything it started. The child leads its own session,
/// so a group kill also reaches helpers that would otherwise keep the pipes
/// open long after the parent is gone.
fn kill_tree(child: &mut Child) {
    unsafe {
        libc::killpg(child.id() as libc::pid_t, libc::SIGKILL);
    }
    let _ = child.kill();
    let _ = child.wait();
}

/// Default cap for a drained command stream, matching the control API's
/// request-frame and JSON-line limits: far above any probe/listing output,
/// far below "unbounded".
pub const MAX_STREAM_BYTES: usize = 8 * 1024 * 1024;

/// Result of a capped drain: the bytes kept (at most `max`) and whether the
/// producer wrote more than that. Excess bytes are read and discarded so the
/// producer never blocks on a full pipe.
#[derive(Debug, PartialEq, Eq)]
pub struct CappedOutput {
    pub bytes: Vec<u8>,
    pub truncated: bool,
}

/// Read `reader` to EOF, keeping at most `max` bytes. Reading one byte past
/// the cap distinguishes "exactly at the limit" from "over it", so the
/// allocation is bounded by `max + 1` before the check.
pub fn read_capped<R: Read>(reader: R, max: usize) -> Result<Vec<u8>, String> {
    let mut buffer = Vec::new();
    reader
        .take(max as u64 + 1)
        .read_to_end(&mut buffer)
        .map_err(|error| error.to_string())?;
    if buffer.len() > max {
        return Err(format!("input exceeds the {max} byte limit"));
    }
    Ok(buffer)
}

/// [`read_capped`] decoded as UTF-8. Invalid UTF-8 is an error, like
/// `Read::read_to_string`.
pub fn read_capped_string<R: Read>(reader: R, max: usize) -> Result<String, String> {
    let bytes = read_capped(reader, max)?;
    String::from_utf8(bytes).map_err(|error| error.to_string())
}

/// Drain a pipe on its own thread, keeping at most `max` bytes and discarding
/// (but still reading) the rest, reporting whether anything was discarded.
pub fn drain_capped<R: Read + Send + 'static>(
    mut pipe: R,
    max: usize,
) -> std::thread::JoinHandle<CappedOutput> {
    thread::spawn(move || {
        let mut buffer = Vec::new();
        let mut truncated = false;
        let mut chunk = [0u8; 8192];
        loop {
            match pipe.read(&mut chunk) {
                Ok(0) | Err(_) => break,
                Ok(read) => {
                    let room = max.saturating_sub(buffer.len());
                    if read <= room {
                        buffer.extend_from_slice(&chunk[..read]);
                    } else {
                        buffer.extend_from_slice(&chunk[..room]);
                        truncated = true;
                    }
                }
            }
        }
        CappedOutput {
            bytes: buffer,
            truncated,
        }
    })
}

fn drain<R: Read + Send + 'static>(pipe: R) -> std::thread::JoinHandle<CappedOutput> {
    drain_capped(pipe, MAX_STREAM_BYTES)
}

/// Run `command` like `Command::output()`, but return `CommandError::Cancelled`
/// as soon as `cancel` is set, killing the child process group.
pub fn output_cancellable(
    command: &mut Command,
    cancel: &AtomicBool,
) -> Result<Output, CommandError> {
    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    unsafe {
        command.pre_exec(|| {
            libc::setsid();
            Ok(())
        });
    }
    let mut child = command.spawn().map_err(|error| {
        if cancel.load(Ordering::SeqCst) {
            CommandError::Cancelled
        } else {
            CommandError::Failed(format!("Impossibile avviare il comando: {error}"))
        }
    })?;
    let mut stdout_reader = child.stdout.take().map(drain);
    let mut stderr_reader = child.stderr.take().map(drain);
    loop {
        if cancel.load(Ordering::SeqCst) {
            kill_tree(&mut child);
            // Detach, do not join: a grandchild that escaped the process group
            // and holds a pipe open must not keep this thread blocked forever.
            // Dropping the handles detaches the reader threads.
            drop(stdout_reader.take());
            drop(stderr_reader.take());
            return Err(CommandError::Cancelled);
        }
        match child.try_wait() {
            Ok(Some(status)) => {
                let stdout = stdout_reader
                    .take()
                    .and_then(|handle| handle.join().ok())
                    .unwrap_or(CappedOutput {
                        bytes: Vec::new(),
                        truncated: false,
                    });
                let stderr = stderr_reader
                    .take()
                    .and_then(|handle| handle.join().ok())
                    .unwrap_or(CappedOutput {
                        bytes: Vec::new(),
                        truncated: false,
                    });
                if stdout.truncated || stderr.truncated {
                    return Err(CommandError::Failed(format!(
                        "command output exceeds the {MAX_STREAM_BYTES} byte limit"
                    )));
                }
                return Ok(Output {
                    status,
                    stdout: stdout.bytes,
                    stderr: stderr.bytes,
                });
            }
            Ok(None) => thread::sleep(Duration::from_millis(50)),
            Err(error) => {
                kill_tree(&mut child);
                return Err(CommandError::Failed(format!(
                    "Errore durante l'attesa del comando: {error}"
                )));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_running_command_can_be_cancelled() {
        let cancel = std::sync::Arc::new(AtomicBool::new(false));
        let worker_flag = cancel.clone();
        let worker = thread::spawn(move || {
            thread::sleep(Duration::from_millis(120));
            worker_flag.store(true, Ordering::SeqCst);
        });
        let mut command = Command::new("sh");
        command.arg("-c").arg("echo before; sleep 30; echo after");
        let start = std::time::Instant::now();
        let result = output_cancellable(&mut command, &cancel);
        worker.join().unwrap();
        assert_eq!(result, Err(CommandError::Cancelled));
        assert!(
            start.elapsed() < Duration::from_secs(5),
            "cancellation must not wait for the 30 s sleep"
        );
    }

    #[test]
    fn capped_reads_reject_input_over_the_limit() {
        assert_eq!(read_capped(&b"abc"[..], 3).unwrap(), b"abc");
        assert!(read_capped(&b"abcd"[..], 3)
            .unwrap_err()
            .contains("exceeds"));
        assert_eq!(read_capped_string(&b"abc"[..], 8).unwrap(), "abc");
        assert!(read_capped_string(&[0xff][..], 8).is_err());
        // The drain keeps reading past the cap instead of leaving the writer
        // blocked on a full pipe; the excess is only flagged.
        let drained = drain_capped(std::io::Cursor::new(vec![7u8; 100]), 10)
            .join()
            .unwrap();
        assert_eq!(drained.bytes.len(), 10);
        assert!(drained.truncated);
    }

    #[test]
    fn a_finished_command_returns_its_output() {
        let cancel = AtomicBool::new(false);
        let mut command = Command::new("sh");
        command.arg("-c").arg("echo ready; echo problem 1>&2");
        let output = output_cancellable(&mut command, &cancel).expect("command ran");
        assert!(output.status.success());
        assert_eq!(String::from_utf8_lossy(&output.stdout).trim(), "ready");
        assert_eq!(String::from_utf8_lossy(&output.stderr).trim(), "problem");
    }
}
