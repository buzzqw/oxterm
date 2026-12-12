//! Background `ssh -N` processes for saved tunnels.
//!
//! The state shown to the user comes from the process and the listening port,
//! never from the configuration: a tunnel is `Up` only after its local port
//! accepted a connection, and it leaves that state when `ssh` exits.
//!
//! One thread owns each child. `PR_SET_PDEATHSIG` is bound to the creating
//! thread, so it stays alive for as long as the child does; that way a crash of
//! Oxterm (the release profile aborts on panic) cannot leave a port forwarded
//! with nobody to stop it.

use std::collections::{BTreeMap, VecDeque};
use std::io::{BufRead, BufReader, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::os::unix::process::CommandExt;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant, SystemTime};

const POLL: Duration = Duration::from_millis(100);
/// Once settled a tunnel or viewer can run for days: a stop request or an exit
/// noticed half a second later costs nothing, ten wakeups a second would.
const SETTLED_POLL: Duration = Duration::from_millis(500);
const PROBE_EVERY: Duration = Duration::from_millis(250);
const PROBE_TIMEOUT: Duration = Duration::from_millis(200);
const STOP_GRACE: Duration = Duration::from_secs(2);
const ERROR_LINES: usize = 3;
/// Cap on one stderr line kept for the log; a single line without a newline
/// must not grow without bound.
const MAX_ERROR_LINE: usize = 4096;
/// Lines kept for the tunnel manager's log, across every tunnel.
const LOG_LINES: usize = 500;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Status {
    /// `ssh` runs and the local port does not answer yet.
    Starting,
    /// The local port accepted a connection.
    Up,
    /// `ssh` runs; a remote forward offers no port to check from here.
    Running,
    /// `ssh` exited unexpectedly, with its last error lines.
    Failed(String),
    Stopped,
}

impl Status {
    pub fn is_active(&self) -> bool {
        matches!(self, Status::Starting | Status::Up | Status::Running)
    }

    pub fn label(&self) -> String {
        match self {
            Status::Starting => "starting".to_string(),
            Status::Up => "listening".to_string(),
            Status::Running => "running".to_string(),
            Status::Failed(reason) => format!("failed: {}", reason),
            Status::Stopped => "stopped".to_string(),
        }
    }
}

/// A tunnel to start. `argv[0]` is the program.
#[derive(Clone, Debug)]
pub struct Spec {
    pub argv: Vec<String>,
    pub env: Vec<(String, String)>,
    pub probe: Option<String>,
    /// Written to standard input: a secret the program reads without a terminal.
    pub stdin: Option<String>,
}

struct Slot {
    status: Arc<Mutex<Status>>,
    stop: Arc<AtomicBool>,
    started: SystemTime,
}

/// One line of the shared tunnel log: what was started, what `ssh` printed and
/// how it ended. Never holds the environment, where a secret could be.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LogLine {
    pub seq: u64,
    pub key: String,
    pub at: SystemTime,
    pub text: String,
}

fn log_store() -> &'static Mutex<(u64, VecDeque<LogLine>)> {
    static LOG: OnceLock<Mutex<(u64, VecDeque<LogLine>)>> = OnceLock::new();
    LOG.get_or_init(|| Mutex::new((0, VecDeque::new())))
}

fn log(key: &str, text: impl Into<String>) {
    if let Ok(mut store) = log_store().lock() {
        store.0 += 1;
        let seq = store.0;
        if store.1.len() == LOG_LINES {
            store.1.pop_front();
        }
        store.1.push_back(LogLine {
            seq,
            key: key.to_string(),
            at: SystemTime::now(),
            text: text.into(),
        });
    }
}

/// Log lines newer than `seq`; pass 0 for everything still kept.
pub fn log_since(seq: u64) -> Vec<LogLine> {
    log_store()
        .lock()
        .map(|store| {
            store
                .1
                .iter()
                .filter(|line| line.seq > seq)
                .cloned()
                .collect()
        })
        .unwrap_or_default()
}

/// When the tunnel at `key` was last started, while it is active.
pub fn started_at(key: &str) -> Option<SystemTime> {
    let slots = registry().lock().ok()?;
    let slot = slots.get(key)?;
    slot.status
        .lock()
        .ok()
        .filter(|status| status.is_active())
        .map(|_| slot.started)
}

/// "45s", "12m", "3h 05m", "2d 04h": how long a tunnel has been up.
pub fn format_uptime(elapsed: Duration) -> String {
    let seconds = elapsed.as_secs();
    match seconds {
        0..=59 => format!("{}s", seconds),
        60..=3599 => format!("{}m", seconds / 60),
        3600..=86399 => format!("{}h {:02}m", seconds / 3600, seconds % 3600 / 60),
        _ => format!("{}d {:02}h", seconds / 86400, seconds % 86400 / 3600),
    }
}

fn registry() -> &'static Mutex<BTreeMap<String, Slot>> {
    static REGISTRY: OnceLock<Mutex<BTreeMap<String, Slot>>> = OnceLock::new();
    REGISTRY.get_or_init(|| Mutex::new(BTreeMap::new()))
}

fn set(status: &Mutex<Status>, value: Status) {
    if let Ok(mut guard) = status.lock() {
        *guard = value;
    }
}

/// Key of one tunnel of one connection.
pub fn key(connection_id: &str, tunnel: &str) -> String {
    format!("{}\n{}", connection_id, tunnel)
}

/// Start a tunnel unless it already runs. Returns immediately.
pub fn start(key: &str, spec: Spec) {
    let mut slots = match registry().lock() {
        Ok(slots) => slots,
        Err(_) => return,
    };
    if let Some(slot) = slots.get(key) {
        if slot.status.lock().is_ok_and(|status| status.is_active()) {
            return;
        }
    }
    let status = Arc::new(Mutex::new(Status::Starting));
    let stop = Arc::new(AtomicBool::new(false));
    slots.insert(
        key.to_string(),
        Slot {
            status: Arc::clone(&status),
            stop: Arc::clone(&stop),
            started: SystemTime::now(),
        },
    );
    let spawned = thread::Builder::new()
        .name("oxterm-tunnel".to_string())
        .spawn({
            let status = Arc::clone(&status);
            let key = key.to_string();
            move || supervise(&key, spec, &status, &stop)
        });
    if let Err(error) = spawned {
        log(key, format!("failed: {}", error));
        set(&status, Status::Failed(error.to_string()));
    }
}

/// Ask a tunnel to stop. The owning thread does the waiting.
pub fn stop(key: &str) {
    if let Ok(slots) = registry().lock() {
        if let Some(slot) = slots.get(key) {
            slot.stop.store(true, Ordering::SeqCst);
        }
    }
}

/// Stop everything and wait, within reason, for the children to go. Called when
/// the application shuts down.
pub fn stop_all() {
    let statuses: Vec<Arc<Mutex<Status>>> = match registry().lock() {
        Ok(slots) => slots
            .values()
            .map(|slot| {
                slot.stop.store(true, Ordering::SeqCst);
                Arc::clone(&slot.status)
            })
            .collect(),
        Err(_) => return,
    };
    let deadline = Instant::now() + STOP_GRACE + Duration::from_millis(500);
    while Instant::now() < deadline {
        let busy = statuses
            .iter()
            .any(|status| status.lock().is_ok_and(|status| status.is_active()));
        if !busy {
            return;
        }
        thread::sleep(POLL);
    }
}

pub fn status(key: &str) -> Status {
    registry()
        .lock()
        .ok()
        .and_then(|slots| {
            slots
                .get(key)
                .and_then(|slot| slot.status.lock().ok().map(|status| status.clone()))
        })
        .unwrap_or(Status::Stopped)
}

/// Every known tunnel with its current state.
pub fn snapshot() -> BTreeMap<String, Status> {
    registry()
        .lock()
        .map(|slots| {
            slots
                .iter()
                .filter_map(|(key, slot)| {
                    slot.status
                        .lock()
                        .ok()
                        .map(|status| (key.clone(), status.clone()))
                })
                .collect()
        })
        .unwrap_or_default()
}

fn port_answers(address: &str) -> bool {
    let Ok(mut addresses) = address.to_socket_addrs() else {
        return false;
    };
    addresses.any(|socket| TcpStream::connect_timeout(&socket, PROBE_TIMEOUT).is_ok())
}

fn supervise(key: &str, spec: Spec, status: &Mutex<Status>, stop: &AtomicBool) {
    let outcome = run(key, spec, status, stop);
    log(key, outcome.label());
    set(status, outcome);
}

fn run(key: &str, spec: Spec, status: &Mutex<Status>, stop: &AtomicBool) -> Status {
    let Some((program, args)) = spec.argv.split_first() else {
        return Status::Failed("empty command".to_string());
    };
    log(key, format!("start: {}", shell_words::join(&spec.argv)));
    // A port already in use would make a stale listener look like our tunnel.
    // Refuse early, with a clearer message than ExitOnForwardFailure's.
    if let Some(address) = spec.probe.as_deref() {
        if port_answers(address) {
            return Status::Failed(format!("{} is already in use", address));
        }
    }
    let mut command = Command::new(program);
    command
        .args(args)
        .envs(spec.env.iter().map(|(key, value)| (key, value)))
        .stdin(if spec.stdin.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    // If the parent dies between fork and `prctl`, no signal will ever be
    // delivered, so remember the parent and give up in that window instead of
    // leaving a forwarded port behind.
    let parent = std::process::id() as libc::pid_t;
    // SAFETY: only async-signal-safe calls between fork and exec. A new session
    // gives `ssh` no controlling terminal, so nothing can block on a prompt that
    // nobody sees.
    unsafe {
        command.pre_exec(move || {
            // Fail the spawn loudly if no new session was created: silently
            // continuing would leave the child in our own group, where the
            // group signalling in `terminate` could reach the wrong processes.
            if libc::setsid() == -1 {
                return Err(std::io::Error::last_os_error());
            }
            libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM);
            if libc::getppid() != parent {
                libc::_exit(1);
            }
            Ok(())
        });
    }
    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(error) => return Status::Failed(format!("cannot run {}: {}", program, error)),
    };
    if let (Some(text), Some(mut stdin)) = (spec.stdin.as_deref(), child.stdin.take()) {
        // A viewer that exits without reading must not take this thread down;
        // its exit is reported below like any other.
        let _ = writeln!(stdin, "{}", text);
    }
    let errors = Arc::new(Mutex::new(VecDeque::<String>::new()));
    let reader = child.stderr.take().map(|stderr| {
        let errors = Arc::clone(&errors);
        let key = key.to_string();
        thread::spawn(move || {
            let mut reader = BufReader::new(stderr);
            while let Some(line) = capped_line(&mut reader) {
                log(&key, line.clone());
                if let Ok(mut errors) = errors.lock() {
                    if errors.len() == ERROR_LINES {
                        errors.pop_front();
                    }
                    errors.push_back(line);
                }
            }
        })
    });
    if spec.probe.is_none() {
        set(status, Status::Running);
    }
    let mut last_probe: Option<Instant> = None;
    let mut up = spec.probe.is_none();
    let outcome = loop {
        if stop.load(Ordering::SeqCst) {
            terminate(&mut child);
            break Status::Stopped;
        }
        match child.try_wait() {
            Ok(Some(exit)) => {
                if let Some(reader) = reader {
                    let _ = reader.join();
                }
                let text = errors
                    .lock()
                    .map(|lines| lines.iter().cloned().collect::<Vec<_>>().join("; "))
                    .unwrap_or_default();
                // A viewer closed by the person is not a failure.
                if exit.success() {
                    break Status::Stopped;
                }
                break Status::Failed(if text.is_empty() {
                    format!("exited: {}", exit)
                } else {
                    text
                });
            }
            Ok(None) => {}
            Err(error) => break Status::Failed(error.to_string()),
        }
        // Probe only until the first success: each probe opens a forwarded
        // connection on the far side, which is noise on a healthy tunnel. From
        // then on the process state is the signal, and keepalives make `ssh`
        // exit when the network is gone.
        if !up && last_probe.is_none_or(|at| at.elapsed() >= PROBE_EVERY) {
            last_probe = Some(Instant::now());
            if let Some(address) = spec
                .probe
                .as_deref()
                .filter(|address| port_answers(address))
            {
                up = true;
                log(key, format!("listening on {}", address));
                set(status, Status::Up);
            }
        }
        thread::sleep(if up { SETTLED_POLL } else { POLL });
    };
    outcome
}

/// Read one line, keeping at most [`MAX_ERROR_LINE`] bytes of it and
/// discarding the rest up to the newline. `BufRead::lines` would allocate a
/// whole newline-less line however long it grew.
fn capped_line<R: BufRead>(reader: &mut R) -> Option<String> {
    let mut bytes: Vec<u8> = Vec::new();
    let mut saw_any = false;
    let mut saw_newline = false;
    while !saw_newline {
        let chunk = reader.fill_buf().ok()?;
        if chunk.is_empty() {
            break;
        }
        saw_any = true;
        let upto = chunk
            .iter()
            .position(|byte| *byte == b'\n')
            .map_or(chunk.len(), |at| at + 1);
        saw_newline = upto <= chunk.len() && chunk[upto - 1] == b'\n';
        let kept = upto.min(MAX_ERROR_LINE.saturating_sub(bytes.len()));
        bytes.extend_from_slice(&chunk[..kept]);
        reader.consume(upto);
    }
    if !saw_any {
        return None;
    }
    let mut text = String::from_utf8_lossy(&bytes).into_owned();
    if text.ends_with('\n') {
        text.pop();
        if text.ends_with('\r') {
            text.pop();
        }
    }
    if text.len() > MAX_ERROR_LINE {
        // Lossy replacement can widen invalid bytes past the byte cap.
        let mut end = MAX_ERROR_LINE;
        while end > 0 && !text.is_char_boundary(end) {
            end -= 1;
        }
        text.truncate(end);
    }
    Some(text)
}

/// Signal the child's process group, but only while the child is still its
/// leader (`getpgid(pid) == pid`). Once the leader has been reaped its pid
/// can be recycled, and an unconditional `killpg(pid)` could then signal an
/// unrelated group that happens to have been assigned the same id; when the
/// leader is gone `getpgid` fails (`ESRCH`) and the group signal is skipped.
fn signal_group(pid: libc::pid_t, signal: libc::c_int) {
    // SAFETY: `getpgid`/`killpg` with the child's own ids; no memory involved.
    unsafe {
        if libc::getpgid(pid) == pid {
            libc::killpg(pid, signal);
        }
    }
}

fn terminate(child: &mut std::process::Child) {
    // The child was put in its own session in `run`, so its pid is also its
    // process-group id: signal the group, or helpers it spawned keep running
    // (and keep the forwarded port) after `ssh` itself is gone. If the child
    // has not finished `setsid` yet there is no such group and both calls
    // simply miss. The group signals are guarded by `signal_group`: a leader
    // already reaped here must not leave a bare `killpg` on a recyclable id.
    let pid = child.id() as libc::pid_t;
    signal_group(pid, libc::SIGTERM);
    // SAFETY: plain pid signal to our own not-yet-reaped child.
    unsafe {
        libc::kill(pid, libc::SIGTERM);
    }
    let deadline = Instant::now() + STOP_GRACE;
    while Instant::now() < deadline {
        if matches!(child.try_wait(), Ok(Some(_))) {
            break;
        }
        thread::sleep(Duration::from_millis(20));
    }
    // Guarded as above, but still sent after the grace: a helper that ignored
    // SIGTERM must not be left behind while the leader is still around to
    // vouch for the group id. (When the leader exited inside the grace it has
    // been reaped, `getpgid` fails, and the reused-pid risk wins.)
    signal_group(pid, libc::SIGKILL);
    let _ = child.kill();
    let _ = child.wait();
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;

    fn wait_for(key: &str, wanted: impl Fn(&Status) -> bool) -> Status {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let current = status(key);
            if wanted(&current) {
                return current;
            }
            assert!(Instant::now() < deadline, "stuck in {:?}", current);
            thread::sleep(Duration::from_millis(20));
        }
    }

    fn sh(script: &str, probe: Option<String>) -> Spec {
        Spec {
            argv: vec!["sh".to_string(), "-c".to_string(), script.to_string()],
            env: Vec::new(),
            probe,
            stdin: None,
        }
    }

    fn free_port() -> u16 {
        TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port()
    }

    #[test]
    fn failure_reports_the_error_output() {
        let key = key("t", "fail");
        start(
            &key,
            sh("echo first >&2; echo 'bind: denied' >&2; exit 3", None),
        );
        let result = wait_for(&key, |status| matches!(status, Status::Failed(_)));
        let Status::Failed(reason) = result else {
            unreachable!()
        };
        assert!(reason.contains("first; bind: denied"), "{}", reason);
    }

    #[test]
    fn remote_forward_runs_until_stopped() {
        let key = key("t", "remote");
        start(&key, sh("exec sleep 60", None));
        wait_for(&key, |status| *status == Status::Running);
        stop(&key);
        wait_for(&key, |status| *status == Status::Stopped);
    }

    #[test]
    fn local_forward_is_up_only_once_the_port_answers() {
        let port = free_port();
        let key = key("t", "local");
        let address = format!("127.0.0.1:{}", port);
        start(&key, sh("exec sleep 60", Some(address.clone())));
        thread::sleep(Duration::from_millis(400));
        assert_eq!(status(&key), Status::Starting, "nothing listens yet");
        let _listener = TcpListener::bind(&address).unwrap();
        wait_for(&key, |status| *status == Status::Up);
        stop(&key);
        wait_for(&key, |status| *status == Status::Stopped);
    }

    #[test]
    fn a_port_in_use_fails_without_starting_ssh() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap().to_string();
        let key = key("t", "busy");
        start(&key, sh("exec sleep 60", Some(address)));
        let result = wait_for(&key, |status| matches!(status, Status::Failed(_)));
        assert!(result.label().contains("already in use"), "{:?}", result);
    }

    #[test]
    fn starting_twice_keeps_one_process_and_restarts_after_a_stop() {
        let key = key("t", "twice");
        start(&key, sh("exec sleep 60", None));
        wait_for(&key, |status| *status == Status::Running);
        start(&key, sh("exit 9", None));
        thread::sleep(Duration::from_millis(200));
        assert_eq!(
            status(&key),
            Status::Running,
            "second start must be a no-op"
        );
        stop(&key);
        wait_for(&key, |status| *status == Status::Stopped);
        start(&key, sh("exec sleep 60", None));
        wait_for(&key, |status| *status == Status::Running);
        stop(&key);
        wait_for(&key, |status| *status == Status::Stopped);
    }

    #[test]
    fn a_missing_program_fails_cleanly() {
        let key = key("t", "missing");
        start(
            &key,
            Spec {
                argv: vec!["/nonexistent/oxterm-test".to_string()],
                env: Vec::new(),
                probe: None,
                stdin: None,
            },
        );
        wait_for(&key, |status| matches!(status, Status::Failed(_)));
    }

    #[test]
    fn a_clean_exit_is_stopped_and_stdin_reaches_the_program() {
        let dir = std::env::temp_dir().join(format!("oxterm-tunnel-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("got");
        let key = key("t", "stdin");
        let mut spec = sh(&format!("cat > {}", file.display()), None);
        spec.stdin = Some("secret".to_string());
        start(&key, spec);
        wait_for(&key, |status| *status == Status::Stopped);
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "secret\n");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn the_log_follows_a_tunnel_from_start_to_failure() {
        let key = key("t", "log");
        start(&key, sh("echo 'Permission denied' >&2; exit 255", None));
        wait_for(&key, |status| matches!(status, Status::Failed(_)));
        let lines: Vec<String> = log_since(0)
            .into_iter()
            .filter(|line| line.key == key)
            .map(|line| line.text)
            .collect();
        assert!(lines[0].starts_with("start: sh -c"), "{:?}", lines);
        assert!(
            lines.contains(&"Permission denied".to_string()),
            "{:?}",
            lines
        );
        assert!(lines.last().unwrap().starts_with("failed:"), "{:?}", lines);
        let last = log_since(0).last().unwrap().seq;
        assert!(log_since(last).is_empty());
        assert_eq!(started_at(&key), None, "a failed tunnel has no uptime");
    }

    #[test]
    fn uptime_is_short_and_readable() {
        assert_eq!(format_uptime(Duration::from_secs(45)), "45s");
        assert_eq!(format_uptime(Duration::from_secs(720)), "12m");
        assert_eq!(format_uptime(Duration::from_secs(3 * 3600 + 300)), "3h 05m");
        assert_eq!(
            format_uptime(Duration::from_secs(2 * 86400 + 4 * 3600)),
            "2d 04h"
        );
    }

    #[test]
    fn stopping_kills_helpers_in_the_childs_process_group() {
        let dir = std::env::temp_dir().join(format!("oxterm-tunnel-group-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let pid_file = dir.join("helper-pid");
        let key = key("t", "group-kill");
        start(
            &key,
            sh(
                &format!("sleep 60 & echo $! > {}; wait", pid_file.display()),
                None,
            ),
        );
        wait_for(&key, |status| *status == Status::Running);
        let helper: libc::pid_t = {
            let deadline = Instant::now() + Duration::from_secs(10);
            loop {
                if let Ok(text) = std::fs::read_to_string(&pid_file) {
                    if let Ok(pid) = text.trim().parse() {
                        break pid;
                    }
                }
                assert!(Instant::now() < deadline, "helper pid never written");
                thread::sleep(Duration::from_millis(20));
            }
        };
        stop(&key);
        wait_for(&key, |status| *status == Status::Stopped);
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            // SAFETY: signal 0 only probes existence.
            let alive = unsafe { libc::kill(helper, 0) } == 0;
            if !alive {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "helper {helper} survived the group kill"
            );
            thread::sleep(Duration::from_millis(20));
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_stderr_line_is_capped_and_the_rest_of_it_discarded() {
        use std::io::Cursor;
        let input = format!("{}tail\nnext\n", "x".repeat(5000)).into_bytes();
        let mut buffered = BufReader::new(Cursor::new(input));
        let first = capped_line(&mut buffered).unwrap();
        assert_eq!(first.len(), MAX_ERROR_LINE);
        assert!(first.bytes().all(|byte| byte == b'x'));
        assert_eq!(capped_line(&mut buffered).as_deref(), Some("next"));
        assert_eq!(capped_line(&mut buffered), None);
    }

    #[test]
    fn unknown_tunnels_read_as_stopped() {
        assert_eq!(status("no such tunnel"), Status::Stopped);
        assert!(!Status::Stopped.is_active());
        assert!(Status::Up.is_active());
    }
}
