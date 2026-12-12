use std::collections::VecDeque;
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, RawFd};
use std::os::unix::fs::{DirBuilderExt, FileTypeExt, MetadataExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::headless::paths;

const CHILD_FD: RawFd = 3;
const GUI_FD: RawFd = 4;
// Limits live in the headless core so `--diagnostics` and docs/settings.md
// report the values the broker actually enforces.
const MAX_FRAME: usize = crate::headless::framing::MAX_BROKER_FRAME;
const MAX_PENDING: usize = crate::headless::framing::MAX_BROKER_PENDING;
const MAX_CLIENTS: usize = crate::headless::framing::MAX_BROKER_CLIENTS;
/// Child output kept for repainting a freshly attached client. It holds the
/// most recent bytes, not a terminal screen model: replaying them from a
/// clean screen reproduces what a full-screen program drew. The cap keeps the
/// broker's memory bounded while staying far above one screen's worth of
/// output, so an idle program's last full frame is always retained.
const MAX_REPLAY: usize = 256 * 1024;
/// Fallback interval at which the broker re-reads the GUI PTY size when the
/// self-pipe used by the `SIGWINCH` handler could not be created. A PTY resize
/// does not wake any of the descriptors the broker polls, so the GUI sends
/// `SIGWINCH` after a resize (`BrokerHandle::notify_resize`). Normally the
/// signal writes to the self-pipe and the broker blocks in `poll` forever when
/// idle; the timed poll exists only for the (practically impossible) case where
/// `pipe(2)` failed.
const GUI_SIZE_POLL_MS: i32 = 1000;

/// Write end of the self-pipe used by the `SIGWINCH` handler. The handler must
/// stay async-signal-safe, so it only writes one byte here; the broker loop
/// polls the read end and re-reads the PTY size when it becomes readable.
static RESIZE_PIPE_WRITE: AtomicI32 = AtomicI32::new(-1);
/// A broker must always make progress or block in `poll`. If it keeps waking
/// up without moving a single byte, something is signalling readiness forever
/// (a closed descriptor reporting `POLLHUP`, a failed read/write loop) and the
/// process would sit at 100% CPU. Give it a generous window, then exit rather
/// than pin a core; the child inherits the hangup and is reaped.
const STALL_WAKEUPS: u32 = 10_000;
const STALL_WINDOW: Duration = Duration::from_secs(5);

/// Last winsize applied to the child PTY, packed as `(columns << 32) | rows`.
/// `set_child_size` becomes a no-op when the size is unchanged so that the
/// broker does not emit a `SIGWINCH` (and, for `ssh`, a window-change message)
/// on every loop iteration.
static LAST_CHILD_SIZE: AtomicU64 = AtomicU64::new(u64::MAX);

// Frames sent after ATTACH contain one of these tags followed by terminal data.
pub const FRAME_OUTPUT: u8 = 0;
pub const FRAME_INPUT: u8 = 1;
pub const FRAME_DETACH: u8 = 2;
pub const FRAME_RESIZE: u8 = 3;

#[derive(Debug)]
pub struct BrokerHandle {
    path: PathBuf,
    id: String,
    pid: i32,
    /// Set by the waiter thread once the broker has been reaped; after that
    /// its PID may belong to an unrelated process and must not be signalled.
    exited: Arc<AtomicBool>,
}

impl BrokerHandle {
    pub fn update_info(&self, name: &str, title: &str, cwd: &str) {
        // Fire-and-forget metadata on the GTK thread: a wedged broker must
        // cost ~50ms, not the 5s of a request whose reply matters.
        let _ = control_request_with_timeout(
            &self.path,
            &format!(
                "UPDATE\t{}\t{}\t{}\t{}",
                self.id,
                field(name),
                field(title),
                field(cwd)
            ),
            Duration::from_millis(50),
        );
    }

    pub fn set_name(&self, name: &str) {
        let _ = control_request(&self.path, &format!("RENAME {} {}", self.id, field(name)));
    }

    /// Ask the broker to append the child's output to `path` (created private).
    /// The broker owns the output, so the log survives the window closing.
    pub fn start_log(&self, path: &Path) -> Result<(), String> {
        control_request(&self.path, &format!("LOG\t{}\t{}", self.id, path.display())).map(|_| ())
    }

    pub fn update_command(&self, command: &str, running: bool) {
        let _ = control_request_with_timeout(
            &self.path,
            &format!(
                "COMMAND\t{}\t{}\t{}",
                self.id,
                if running { "running" } else { "last" },
                field(command)
            ),
            Duration::from_millis(50),
        );
    }

    pub fn foreground_is_ssh(&self) -> bool {
        matches!(
            query_request(&self.path, &format!("IS_SSH {}", self.id)),
            Ok(response) if response == "1"
        )
    }

    pub fn foreground_process_active(&self) -> bool {
        matches!(
            query_request(&self.path, &format!("IS_ACTIVE {}", self.id)),
            Ok(response) if response == "1"
        )
    }

    /// Whether typed characters are visible (see `input_is_visible`). Password
    /// prompts hide them, so callers must not retain input while it is false.
    /// This is queried on keystrokes, so a slow broker reads as "echo off"
    /// (the safe answer) instead of freezing the UI.
    pub fn child_echo_on(&self) -> bool {
        matches!(
            query_request(&self.path, &format!("ECHO {}", self.id)),
            Ok(response) if response == "1"
        )
    }

    pub fn local_off(&self) {
        let _ = control_request(&self.path, &format!("LOCAL_OFF {}", self.id));
    }

    /// Whether the broker still forwards child output to its local GUI
    /// endpoint. `false` means the session was detached or moved away, so its
    /// tab no longer receives output even though the shell keeps running.
    pub fn local_is_on(&self) -> bool {
        match query_request(&self.path, &format!("INFO {}", self.id)) {
            Ok(line) => line.split('\t').nth(4) != Some("local-off"),
            // Unknown state: assume the local view is still live.
            Err(_) => true,
        }
    }

    pub fn local_on(&self) {
        let _ = control_request(&self.path, &format!("LOCAL_ON {}", self.id));
    }

    /// Keep the shell integration FIFO readable after the GUI exits.
    ///
    /// The shell holds a write-only descriptor to this FIFO. If the GUI was
    /// its last reader, the next prompt would die of SIGPIPE. The broker opens
    /// the FIFO and discards events instead, so the session can be reattached
    /// later.
    pub fn drain_fifo(&self, path: &str) {
        let _ = control_request_with_timeout(
            &self.path,
            &format!("FIFO\t{}\t{}", self.id, path),
            Duration::from_secs(1),
        );
    }

    /// Stop draining the FIFO after a new window adopts it.
    pub fn release_fifo(&self) {
        let _ = control_request(&self.path, &format!("RELEASE_FIFO\t{}", self.id));
    }

    pub fn signal(&self, signal: i32) {
        let _ = control_request_with_timeout(
            &self.path,
            &format!("SIGNAL {} {}", self.id, signal),
            Duration::from_millis(50),
        );
    }

    /// Wake the broker so it re-reads the GUI PTY size. The broker no longer
    /// polls for it, so the GUI calls this after the terminal is resized.
    pub fn notify_resize(&self) {
        if !self.exited.load(Ordering::Acquire) {
            unsafe {
                libc::kill(self.pid, libc::SIGWINCH);
            }
        }
    }

    pub fn kill(&self) {
        if control_request(&self.path, &format!("KILL {}", self.id)).is_err()
            && !self.exited.load(Ordering::Acquire)
        {
            unsafe {
                libc::kill(self.pid, libc::SIGTERM);
            }
        }
    }
}

#[derive(Debug)]
pub enum CliMode {
    List,
    Attach(Option<String>),
    Move(Option<String>),
    Info(String),
    Detach(String),
    Broker(PathBuf, String),
}

pub fn parse_cli_mode(args: &[String]) -> Option<Result<CliMode, String>> {
    let first = args.get(1)?.as_str();
    match first {
        "--broker" => {
            if args.len() != 4 {
                Some(Err("usage: oxterm --broker SOCKET SESSION_ID".to_string()))
            } else if args[2].is_empty() || invalid_id(&args[3]) {
                Some(Err("broker socket and session ID are required".to_string()))
            } else {
                let path = PathBuf::from(&args[2]);
                match validate_broker_socket(&path, &args[3]) {
                    Ok(()) => Some(Ok(CliMode::Broker(path, args[3].clone()))),
                    Err(error) => Some(Err(error)),
                }
            }
        }
        "--list" => {
            if args.len() != 2 {
                Some(Err("--list does not accept arguments".to_string()))
            } else {
                Some(Ok(CliMode::List))
            }
        }
        "-a" | "--attach" => {
            if args.len() > 3 {
                Some(Err("usage: oxterm -a [SESSION_ID]".to_string()))
            } else if args.len() == 2 {
                Some(Ok(CliMode::Attach(None)))
            } else if invalid_id(&args[2]) {
                Some(Err("invalid session ID".to_string()))
            } else {
                Some(Ok(CliMode::Attach(Some(args[2].clone()))))
            }
        }
        "-M" | "--move" => {
            if args.len() > 3 {
                Some(Err("usage: oxterm -M [SESSION_ID]".to_string()))
            } else if args.len() == 2 {
                Some(Ok(CliMode::Move(None)))
            } else if invalid_id(&args[2]) {
                Some(Err("invalid session ID".to_string()))
            } else {
                Some(Ok(CliMode::Move(Some(args[2].clone()))))
            }
        }
        "--info" | "--detach" => {
            if args.len() != 3 {
                Some(Err(format!("usage: oxterm {} SESSION_ID", first)))
            } else if invalid_id(&args[2]) {
                Some(Err("invalid session ID".to_string()))
            } else if first == "--info" {
                Some(Ok(CliMode::Info(args[2].clone())))
            } else {
                Some(Ok(CliMode::Detach(args[2].clone())))
            }
        }
        _ => None,
    }
}

fn invalid_id(value: &str) -> bool {
    value.is_empty() || value.chars().any(|c| c.is_control() || c.is_whitespace())
}

/// Unix-domain socket paths are limited to ~108 bytes on Linux. Session names
/// contain a PID and two nonces, so keep enough room for the longest realistic
/// name and fall back to a short `/tmp/oxterm-<uid>` directory when the
/// configured directory is too deep (for example with a long `$HOME`).
const MAX_SOCKET_PATH: usize = 107;
const MAX_SESSION_ID: usize = 49;

fn socket_fits(base: &Path) -> bool {
    let probe = base
        .join("remote")
        .join(format!("oxterm-{}.sock", "0".repeat(MAX_SESSION_ID)));
    probe.as_os_str().as_encoded_bytes().len() <= MAX_SOCKET_PATH
}

/// Base directory that holds the `remote` socket directory.
///
/// The configured config directory is used when the resulting socket path
/// fits. Otherwise fall back to `/tmp/oxterm-<uid>`, which is stable across
/// shells (so `--list`, `-a` and `-M` over SSH resolve the same path) and
/// short enough for a Unix socket.
fn remote_base_dir() -> PathBuf {
    let configured = paths::config_dir();
    if socket_fits(&configured) {
        configured
    } else {
        PathBuf::from("/tmp").join(format!("oxterm-{}", unsafe { libc::geteuid() }))
    }
}

pub(crate) fn remote_dir() -> PathBuf {
    remote_base_dir().join("remote")
}

/// Create a directory that must be private to this user. Used for the /tmp
/// fallback, where another user could otherwise pre-create a symlink.
fn create_private_dir(path: &Path) -> io::Result<()> {
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true).mode(0o700);
    match builder.create(path) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
        Err(error) => return Err(error),
    }
    let metadata = std::fs::symlink_metadata(path)?;
    if !metadata.is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "remote socket path is not a directory",
        ));
    }
    if metadata.uid() != unsafe { libc::geteuid() } {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "remote socket directory belongs to another user",
        ));
    }
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))
}

pub(crate) fn ensure_remote_dir() -> io::Result<()> {
    let configured = paths::config_dir();
    let base = remote_base_dir();
    if base == configured {
        std::fs::create_dir_all(&base)?;
        std::fs::set_permissions(&base, std::fs::Permissions::from_mode(0o700))?;
    } else {
        create_private_dir(&base)?;
    }
    let remote = base.join("remote");
    std::fs::create_dir_all(&remote)?;
    std::fs::set_permissions(&remote, std::fs::Permissions::from_mode(0o700))
}

fn field(value: &str) -> String {
    value
        .chars()
        .filter(|c| *c != '\r' && *c != '\n' && *c != '\t')
        .take(200)
        .collect()
}

pub fn new_session_id() -> String {
    let nonce = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or_default();
    format!("{}-{}-{}", std::process::id(), nonce, monotonic_id())
}

fn monotonic_id() -> u64 {
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    COUNTER.fetch_add(1, Ordering::Relaxed)
}

fn session_socket(session_id: &str) -> PathBuf {
    remote_dir().join(format!("oxterm-{}.sock", session_id))
}

/// The broker is internal-only: accepting a caller-selected path would let it
/// chmod or remove arbitrary filesystem entries during startup and cleanup.
fn validate_broker_socket(path: &Path, session_id: &str) -> Result<(), String> {
    if invalid_id(session_id) || session_id.contains('/') || path != session_socket(session_id) {
        return Err("broker socket must be the generated remote session socket".to_string());
    }
    Ok(())
}

fn remove_existing_socket_file(path: &Path) -> io::Result<()> {
    match std::fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_socket() => std::fs::remove_file(path),
        Ok(_) => Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "broker socket path exists but is not a socket",
        )),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

/// Start the broker with the PTY ends that it must own. The GUI keeps the master
/// of the GUI PTY; the broker owns its slave and the child PTY master.
pub fn spawn_broker(
    session_id: &str,
    child_master: RawFd,
    gui_slave: RawFd,
    child_pid: i32,
    title: &str,
    cwd: &str,
    interactive_shell: bool,
) -> Result<BrokerHandle, String> {
    if invalid_id(session_id) || session_id.contains('/') {
        return Err("invalid remote session ID".to_string());
    }
    ensure_remote_dir().map_err(|e| format!("cannot create remote session directory: {}", e))?;
    let path = session_socket(session_id);
    if UnixStream::connect(&path).is_ok() {
        return Err("remote session socket is already in use".to_string());
    }
    remove_existing_socket_file(&path)
        .map_err(|e| format!("cannot replace remote session socket: {}", e))?;

    let exe = broker_executable()?;
    let child_dup = duplicate_fd(child_master)?;
    let gui_dup = match duplicate_fd(gui_slave) {
        Ok(fd) => fd,
        Err(error) => {
            close_fd(child_dup);
            return Err(error);
        }
    };
    use std::os::unix::process::CommandExt;
    let child_dup_for_child = child_dup;
    let gui_dup_for_child = gui_dup;
    let child = unsafe {
        std::process::Command::new(&exe)
            .arg("--broker")
            .arg(&path)
            .arg(session_id)
            .env("OXTERM_BROKER_CHILD_PID", child_pid.to_string())
            .env("OXTERM_BROKER_TITLE", field(title))
            .env("OXTERM_BROKER_CWD", field(cwd))
            .env(
                "OXTERM_BROKER_INTERACTIVE_SHELL",
                if interactive_shell { "1" } else { "0" },
            )
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            // Diagnostics (stall guard, exit reason) go to the GUI's stderr so
            // `oxterm --diagnostics` and bug reports can show them, instead of
            // disappearing into /dev/null.
            .stderr(std::process::Stdio::inherit())
            .pre_exec(move || {
                // Reserve the broker's well-known descriptors only in the child.
                // Doing this in the GUI process can overwrite GLib's pidfds and
                // break child watches for already open terminals.
                if libc::dup2(child_dup_for_child, CHILD_FD) < 0 {
                    return Err(io::Error::last_os_error());
                }
                if libc::dup2(gui_dup_for_child, GUI_FD) < 0 {
                    return Err(io::Error::last_os_error());
                }
                libc::close(child_dup_for_child);
                libc::close(gui_dup_for_child);
                Ok(())
            })
            .spawn()
            .map_err(|e| format!("cannot start PTY broker {}: {}", exe.display(), e))
    };
    close_fd(child_dup);
    close_fd(gui_dup);
    let child = child?;
    let pid = child.id() as i32;
    // Child handles do not reap on drop. Keep one in a detached waiter so a
    // persistent broker is reaped even after its terminal handle is dropped.
    let exited = Arc::new(AtomicBool::new(false));
    let exited_for_waiter = Arc::clone(&exited);
    let finished_cleanly = Arc::new(AtomicBool::new(false));
    let finished_for_waiter = Arc::clone(&finished_cleanly);
    std::thread::spawn(move || {
        let mut child = child;
        if child.wait().is_ok_and(|status| status.success()) {
            finished_for_waiter.store(true, Ordering::Release);
        }
        exited_for_waiter.store(true, Ordering::Release);
    });
    // Residual blocking, deliberately bounded: `spawn_broker` is synchronous
    // and its only caller is tab creation on the GTK thread, so this wait
    // still runs there. It used to allow ~840ms (200 tries backing off to
    // 5ms); now it is capped at ~50ms total with 1ms polls, which is far
    // above the usual ~1ms broker start. A broker slower than that fails the
    // tab start instead of freezing the UI for most of a second; making the
    // wait fully asynchronous needs a "connecting" terminal state and is
    // left as the follow-up if slow starts show up in practice.
    let mut ready = false;
    let deadline = Instant::now() + Duration::from_millis(50);
    loop {
        if UnixStream::connect(&path).is_ok() {
            ready = true;
            break;
        }
        // A program that ends at once, such as an ssh that cannot connect, can
        // take its broker with it before this loop ever sees the socket. That is
        // a session that ran and ended, and its exit status still has to reach the
        // terminal: reporting a failed start would lose it.
        if finished_cleanly.load(Ordering::Acquire) {
            ready = true;
            break;
        }
        if Instant::now() >= deadline {
            break;
        }
        std::thread::sleep(Duration::from_millis(1));
    }
    if !ready {
        if !exited.load(Ordering::Acquire) {
            unsafe {
                libc::kill(pid, libc::SIGTERM);
            }
        }
        return Err("PTY broker did not create its session socket".to_string());
    }
    Ok(BrokerHandle {
        path,
        id: session_id.to_string(),
        pid,
        exited,
    })
}

/// The executable used for the PTY broker.
///
/// `oxterm-broker` is display-free, so each session maps about 2 MB instead of
/// the ~20 MB of GTK/VTE libraries the GUI links. Packages install it next to
/// `oxterm`; builds that ship a single executable (and `cargo run` while
/// developing) fall back to `oxterm --broker`, which behaves identically.
fn broker_executable() -> Result<PathBuf, String> {
    if let Some(path) = std::env::var_os("OXTERM_BROKER_BIN") {
        let path = PathBuf::from(path);
        if path.is_file() {
            return Ok(path);
        }
    }
    let current =
        std::env::current_exe().map_err(|e| format!("cannot find oxterm executable: {}", e))?;
    Ok(broker_path(&current))
}

/// Path that always refers to the running image.
const LIVE_EXE: &str = "/proc/self/exe";

/// Pick the broker to run, given the path of the GUI executable.
///
/// A rebuild or a package upgrade replaces the file on disk while Oxterm keeps
/// running. Linux then keeps the old inode alive but reports the old path as
/// deleted, so spawning it fails with `ENOENT`, which the terminal shows as
/// "Failed to start shell: cannot start PTY broker: File o directory non
/// esistente". Running the broker through `/proc/self/exe` starts the live
/// image instead: it is the same version as the GUI, understands `--broker`,
/// and costs more memory than the display-free `oxterm-broker`, but only in
/// this rare case.
fn broker_path(current: &Path) -> PathBuf {
    if !current.is_file() {
        return PathBuf::from(LIVE_EXE);
    }
    for name in broker_sibling_names(current) {
        let candidate = current.with_file_name(name);
        if candidate.is_file() {
            return candidate;
        }
    }
    current.to_path_buf()
}

/// Names to look for next to the GUI binary.
///
/// Distributions install `oxterm` and `oxterm-broker`; the release archive
/// carries versioned names such as `oxterm-1.2.3-linux-x86_64` and
/// `oxterm-broker-1.2.3-linux-x86_64`, so derive that form too.
fn broker_sibling_names(current: &Path) -> Vec<std::ffi::OsString> {
    use std::ffi::OsString;
    let mut names = vec![OsString::from("oxterm-broker")];
    if let Some(name) = current.file_name().and_then(|name| name.to_str()) {
        if let Some(rest) = name.strip_prefix("oxterm") {
            if !rest.is_empty() {
                names.push(OsString::from(format!("oxterm-broker{rest}")));
            }
        }
    }
    names
}

/// Defence in depth on top of the 0700 socket directory: only accept
/// connections from processes running as our own user.
pub(crate) fn peer_is_same_user(stream: &UnixStream) -> bool {
    let mut cred = libc::ucred {
        pid: 0,
        uid: u32::MAX,
        gid: u32::MAX,
    };
    let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
    let status = unsafe {
        libc::getsockopt(
            stream.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            &mut cred as *mut libc::ucred as *mut libc::c_void,
            &mut len,
        )
    };
    status == 0 && cred.uid == unsafe { libc::geteuid() }
}

fn duplicate_fd(fd: RawFd) -> Result<RawFd, String> {
    let result = unsafe { libc::fcntl(fd, libc::F_DUPFD_CLOEXEC, 5) };
    if result < 0 {
        Err(io::Error::last_os_error().to_string())
    } else {
        Ok(result)
    }
}

fn close_fd(fd: RawFd) {
    unsafe {
        libc::close(fd);
    }
}

pub fn run_cli(mode: CliMode) -> i32 {
    match mode {
        CliMode::Broker(path, id) => run_broker(&path, &id),
        CliMode::List => {
            let sessions = list_sessions();
            if sessions.is_empty() {
                println!("No active Oxterm terminals.");
            } else {
                println!("ID\tNAME\tTITLE\tDIRECTORY\tSTATUS\tAPPLICATION\tAPP_STATUS");
                for session in sessions {
                    println!("{}", session);
                }
            }
            0
        }
        CliMode::Attach(session_id) => match choose_session(session_id) {
            Ok(id) => match find_socket(&id) {
                Ok(path) => relay_terminal(&path, &id, "oxterm attach", false),
                Err(error) => {
                    eprintln!("oxterm attach: {}", error);
                    1
                }
            },
            Err(error) => {
                eprintln!("oxterm attach: {}", error);
                1
            }
        },
        CliMode::Move(session_id) => match choose_session(session_id) {
            Ok(id) => match find_socket(&id) {
                Ok(path) => relay_terminal(&path, &id, "oxterm move", true),
                Err(error) => {
                    eprintln!("oxterm move: {}", error);
                    1
                }
            },
            Err(error) => {
                eprintln!("oxterm move: {}", error);
                1
            }
        },
        CliMode::Info(session_id) => match find_socket(&session_id)
            .and_then(|path| control_request(&path, &format!("INFO {}", session_id)))
        {
            Ok(info) => {
                println!("ID\tNAME\tTITLE\tDIRECTORY\tSTATUS\tAPPLICATION\tAPP_STATUS");
                println!("{}", info);
                0
            }
            Err(error) => {
                eprintln!("oxterm info: {}", error);
                1
            }
        },
        CliMode::Detach(session_id) => match find_socket(&session_id)
            .and_then(|path| control_request(&path, &format!("DETACH {}", session_id)))
        {
            Ok(_) => 0,
            Err(error) => {
                eprintln!("oxterm detach: {}", error);
                1
            }
        },
    }
}

fn socket_paths() -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(remote_dir()) else {
        return Vec::new();
    };
    entries
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| {
            path.file_name().is_some_and(|name| {
                name.to_string_lossy().starts_with("oxterm-")
                    && path.extension().is_some_and(|e| e == "sock")
            })
        })
        .collect()
}

fn find_socket(session_id: &str) -> Result<PathBuf, String> {
    let expected = session_socket(session_id);
    if expected.exists() && UnixStream::connect(&expected).is_ok() {
        return Ok(expected);
    }
    for path in socket_paths() {
        let Ok(response) = control_request(&path, &format!("INFO {}", session_id)) else {
            continue;
        };
        if response.split('\t').next() == Some(session_id) {
            return Ok(path);
        }
    }
    Err("session not found".to_string())
}

pub fn list_sessions() -> Vec<String> {
    let mut sessions = Vec::new();
    for path in socket_paths() {
        if let Ok(response) = control_request(&path, "LIST") {
            sessions.extend(
                response
                    .lines()
                    .filter(|line| !line.is_empty())
                    .map(str::to_string),
            );
        }
    }
    sessions.sort();
    sessions
}

/// The shell integration FIFO of a broker session that is kept alive in the
/// background. A window that adopts the session opens it again and calls
/// [`release_fifo`].
pub fn session_fifo(session_id: &str) -> Option<String> {
    let path = find_socket(session_id).ok()?;
    let response = control_request(&path, &format!("FIFO\t{}", session_id)).ok()?;
    let fifo = response.strip_prefix("OK\n")?.trim_end_matches('\n');
    (!fifo.is_empty()).then(|| fifo.to_string())
}

/// Stop the broker from draining a detached session's FIFO. The caller must
/// already hold the FIFO open, or the shell dies of SIGPIPE at its next prompt.
pub fn release_fifo(session_id: &str) {
    if let Ok(path) = find_socket(session_id) {
        let _ = control_request(&path, &format!("RELEASE_FIFO\t{}", session_id));
    }
}

fn choose_session(requested: Option<String>) -> Result<String, String> {
    if let Some(id) = requested {
        return Ok(id);
    }
    let sessions = list_sessions();
    if sessions.is_empty() {
        return Err("no active Oxterm terminals".to_string());
    }
    // Attach and move never pick silently: always show the list and let the
    // user choose, even when only one terminal is running.
    println!("Active Oxterm terminals:");
    for (index, session) in sessions.iter().enumerate() {
        let fields: Vec<&str> = session.split('\t').collect();
        println!(
            "  {:>2}) {}  {}  {}  {} [{}]  |  {} [{}]",
            index + 1,
            fields.first().copied().unwrap_or(""),
            fields
                .get(1)
                .filter(|v| !v.is_empty())
                .copied()
                .unwrap_or("-"),
            fields.get(2).copied().unwrap_or(""),
            fields.get(3).copied().unwrap_or(""),
            fields.get(4).copied().unwrap_or(""),
            fields.get(5).copied().unwrap_or(""),
            fields.get(6).copied().unwrap_or("")
        );
    }
    let only = (sessions.len() == 1).then_some(" [Enter]");
    print!(
        "Select terminal [1-{}]{}: ",
        sessions.len(),
        only.unwrap_or("")
    );
    io::stdout()
        .flush()
        .map_err(|e| format!("could not display selection prompt: {}", e))?;
    let mut answer = String::new();
    io::stdin()
        .read_line(&mut answer)
        .map_err(|e| format!("could not read terminal selection: {}", e))?;
    let answer = answer.trim();
    let selected = if answer.is_empty() && sessions.len() == 1 {
        1
    } else {
        answer
            .parse::<usize>()
            .map_err(|_| "invalid terminal selection".to_string())?
    };
    if !(1..=sessions.len()).contains(&selected) {
        return Err("terminal selection is out of range".to_string());
    }
    sessions[selected - 1]
        .split('\t')
        .next()
        .map(str::to_string)
        .ok_or_else(|| "invalid Oxterm session listing".to_string())
}

fn control_request(path: &Path, command: &str) -> Result<String, String> {
    control_request_with_timeout(path, command, Duration::from_secs(5))
}

/// Status queries issued from the GTK thread (often per keystroke) must never
/// stall the UI behind a busy or wedged broker.
fn query_request(path: &Path, command: &str) -> Result<String, String> {
    control_request_with_timeout(path, command, Duration::from_millis(250))
}

fn control_request_with_timeout(
    path: &Path,
    command: &str,
    timeout: Duration,
) -> Result<String, String> {
    let mut stream = UnixStream::connect(path).map_err(|e| e.to_string())?;
    stream
        .set_read_timeout(Some(timeout))
        .map_err(|e| e.to_string())?;
    stream
        .set_write_timeout(Some(timeout))
        .map_err(|e| e.to_string())?;
    write_frame(&mut stream, command.as_bytes())?;
    let response = read_frame(&mut stream)?;
    let text = String::from_utf8_lossy(&response);
    if let Some(error) = text.strip_prefix("ERR ") {
        Err(error.trim().to_string())
    } else if let Some(ok) = text.strip_prefix("OK\n") {
        Ok(ok.trim_end().to_string())
    } else if text.trim() == "OK" {
        Ok(String::new())
    } else {
        Err(text.trim().to_string())
    }
}

pub fn write_frame(stream: &mut impl Write, payload: &[u8]) -> Result<(), String> {
    if payload.len() > MAX_FRAME {
        return Err("frame is too large".to_string());
    }
    stream
        .write_all(&(payload.len() as u32).to_be_bytes())
        .and_then(|_| stream.write_all(payload))
        .map_err(|e| e.to_string())
}

pub fn read_frame(stream: &mut impl Read) -> Result<Vec<u8>, String> {
    let mut length = [0u8; 4];
    stream.read_exact(&mut length).map_err(|e| e.to_string())?;
    let length = u32::from_be_bytes(length) as usize;
    if length > MAX_FRAME {
        return Err("frame is too large".to_string());
    }
    let mut payload = vec![0u8; length];
    stream.read_exact(&mut payload).map_err(|e| e.to_string())?;
    Ok(payload)
}

fn relay_terminal(path: &Path, session_id: &str, label: &str, move_first: bool) -> i32 {
    let stdin_fd = libc::STDIN_FILENO;
    let stdout_fd = libc::STDOUT_FILENO;
    // Validate the terminal before touching broker state: `move` disables the
    // local GUI view, and a relay that cannot start would leave the session
    // with no visible endpoint.
    let mut original = std::mem::MaybeUninit::<libc::termios>::uninit();
    if unsafe { libc::tcgetattr(stdin_fd, original.as_mut_ptr()) } != 0 {
        eprintln!("{}: stdin is not a terminal", label);
        return 1;
    }
    let original = unsafe { original.assume_init() };

    let mut stream = match UnixStream::connect(path) {
        Ok(stream) => stream,
        Err(error) => {
            eprintln!("{}: could not connect to broker: {}", label, error);
            return 1;
        }
    };
    let restore_local = || {
        // Best-effort: a failed move must not leave the session detached with
        // no view anywhere. This uses a fresh control connection, which is
        // always legal whether or not the relay already attached.
        let _ = control_request(path, &format!("LOCAL_ON {}", session_id));
    };
    if move_first {
        if let Err(error) = write_frame(&mut stream, format!("MOVE {}", session_id).as_bytes()) {
            eprintln!("{}: {}", label, error);
            return 1;
        }
        match read_frame(&mut stream) {
            Ok(response) if response == b"OK\nMOVE" => {}
            Ok(response) => {
                eprintln!("{}: {}", label, String::from_utf8_lossy(&response));
                return 1;
            }
            Err(error) => {
                eprintln!("{}: {}", label, error);
                restore_local();
                return 1;
            }
        }
    }
    if let Err(error) = write_frame(&mut stream, format!("ATTACH {}", session_id).as_bytes()) {
        eprintln!("{}: {}", label, error);
        if move_first {
            restore_local();
        }
        return 1;
    }
    match read_frame(&mut stream) {
        Ok(response) if response == b"OK\nATTACH" => {}
        Ok(response) => {
            eprintln!("{}: {}", label, String::from_utf8_lossy(&response));
            if move_first {
                restore_local();
            }
            return 1;
        }
        Err(error) => {
            eprintln!("{}: {}", label, error);
            if move_first {
                restore_local();
            }
            return 1;
        }
    }

    let mut raw = original;
    unsafe { libc::cfmakeraw(&mut raw) };
    if unsafe { libc::tcsetattr(stdin_fd, libc::TCSANOW, &raw) } != 0 {
        if move_first {
            restore_local();
        }
        return 1;
    }
    let _ = stream.set_nonblocking(true);
    // Reads stay non-blocking for the poll loop, but frames must be written
    // whole: a partial frame (e.g. a large paste hitting WouldBlock) would
    // desynchronise the broker protocol.
    let mut writer = PollWriter(&stream);
    let mut last_size: Option<(u16, u16)> = None;
    forward_resize(&mut writer, stdin_fd, &mut last_size);
    let mut input_buffer = Vec::new();
    let mut tmux_prefix = false;
    let prefix_byte = paths::tmux_prefix_byte();
    let mut detached = false;
    let result = 'relay: loop {
        let mut poll_fds = [
            libc::pollfd {
                fd: stdin_fd,
                events: libc::POLLIN | libc::POLLHUP,
                revents: 0,
            },
            libc::pollfd {
                fd: stream.as_raw_fd(),
                events: libc::POLLIN | libc::POLLHUP,
                revents: 0,
            },
        ];
        let status = unsafe { libc::poll(poll_fds.as_mut_ptr(), 2, 250) };
        if status < 0 && io::Error::last_os_error().kind() != io::ErrorKind::Interrupted {
            break 1;
        }
        if poll_fds[0].revents & (libc::POLLIN | libc::POLLHUP) != 0 {
            let mut bytes = [0u8; 8192];
            let count = unsafe { libc::read(stdin_fd, bytes.as_mut_ptr() as *mut _, bytes.len()) };
            if count <= 0 {
                let _ = write_frame(&mut writer, &[FRAME_DETACH]);
                break 0;
            }
            match relay_input(&bytes[..count as usize], &mut tmux_prefix, prefix_byte) {
                RelayAction::Forward(forwarded) => {
                    if !forwarded.is_empty() && send_input(&mut writer, &forwarded).is_err() {
                        break 0;
                    }
                }
                RelayAction::Detach(forwarded) => {
                    if !forwarded.is_empty() {
                        let _ = send_input(&mut writer, &forwarded);
                    }
                    let _ = write_frame(&mut writer, &[FRAME_DETACH]);
                    detached = true;
                    break 0;
                }
                RelayAction::PrefixDetach { upper, forwarded } => {
                    if !forwarded.is_empty() && send_input(&mut writer, &forwarded).is_err() {
                        break 0;
                    }
                    if is_child_ssh(path, session_id) {
                        let seq = if upper { b"\x02D" } else { b"\x02d" };
                        if send_input(&mut writer, seq).is_err() {
                            break 0;
                        }
                    } else {
                        let _ = write_frame(&mut writer, &[FRAME_DETACH]);
                        detached = true;
                        break 0;
                    }
                }
            }
        }
        if poll_fds[1].revents & (libc::POLLIN | libc::POLLHUP) != 0 {
            let mut bytes = [0u8; 8192];
            loop {
                match (&stream).read(&mut bytes) {
                    Ok(0) => break 'relay 0,
                    Ok(count) => input_buffer.extend_from_slice(&bytes[..count]),
                    Err(error) if error.kind() == io::ErrorKind::WouldBlock => break,
                    Err(_) => break 'relay 0,
                }
            }
            while input_buffer.len() >= 4 {
                let length = u32::from_be_bytes(input_buffer[..4].try_into().unwrap()) as usize;
                if length > MAX_FRAME {
                    break 'relay 1;
                }
                if input_buffer.len() < 4 + length {
                    break;
                }
                let frame = input_buffer.drain(..4 + length).skip(4).collect::<Vec<_>>();
                if frame.first() == Some(&FRAME_OUTPUT) {
                    if write_all_fd(stdout_fd, &frame[1..]).is_err() {
                        break 'relay 1;
                    }
                } else if frame.first() == Some(&FRAME_DETACH) {
                    detached = true;
                    break 'relay 0;
                }
            }
        }
        forward_resize(&mut writer, stdin_fd, &mut last_size);
    };
    unsafe {
        libc::tcsetattr(stdin_fd, libc::TCSAFLUSH, &original);
    }
    if move_first && !detached {
        // MOVE turned the GUI view off. A relay that ends for any reason other
        // than an explicit detach (broken pipe, broker closing, stdin EOF) must
        // not leave the session running with no view anywhere.
        restore_local();
    }
    if detached {
        let _ = write_all_fd(stdout_fd, b"\r\n");
    }
    result
}

enum RelayAction {
    Forward(Vec<u8>),
    Detach(Vec<u8>),
    /// The user pressed `Ctrl+B` then `d`/`D`. Pass the sequence through to
    /// the child when it is an `ssh` session (so a remote tmux detaches),
    /// otherwise detach the local client.
    PrefixDetach {
        upper: bool,
        forwarded: Vec<u8>,
    },
}

fn relay_input(bytes: &[u8], prefix: &mut bool, prefix_byte: u8) -> RelayAction {
    let mut forwarded = Vec::with_capacity(bytes.len());
    for byte in bytes {
        if *prefix {
            *prefix = false;
            if *byte == b'd' {
                return RelayAction::PrefixDetach {
                    upper: false,
                    forwarded,
                };
            }
            if *byte == b'D' {
                return RelayAction::PrefixDetach {
                    upper: true,
                    forwarded,
                };
            }
            if *byte == 0x04 {
                return RelayAction::Detach(forwarded);
            }
            // Pressing the prefix twice sends it literally, as tmux does.
            if *byte == prefix_byte || (prefix_byte == 0x02 && (*byte == b'b' || *byte == b'B')) {
                forwarded.push(prefix_byte);
            } else {
                // Not one of the relay's own commands: hand the prefix and the
                // key to the program, so a nested tmux keeps e.g. Ctrl+B, w.
                forwarded.push(prefix_byte);
                forwarded.push(*byte);
            }
        } else if *byte == prefix_byte {
            *prefix = true;
        } else {
            forwarded.push(*byte);
        }
    }
    RelayAction::Forward(forwarded)
}

/// Ask the broker whether the session's child is currently `ssh`, so the relay
/// can decide whether to detach or pass `Ctrl+B`/`d` through.
fn is_child_ssh(path: &Path, session_id: &str) -> bool {
    matches!(
        control_request(path, &format!("IS_SSH {}", session_id)),
        Ok(response) if response == "1"
    )
}

/// Wrap `data` in a `FRAME_INPUT` frame and write it to the broker.
/// Writer over a non-blocking socket that waits for POLLOUT instead of
/// failing with WouldBlock, so every frame is written completely.
struct PollWriter<'a>(&'a UnixStream);

impl Write for PollWriter<'_> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        loop {
            match (&*self.0).write(buf) {
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                    let mut pfd = libc::pollfd {
                        fd: self.0.as_raw_fd(),
                        events: libc::POLLOUT,
                        revents: 0,
                    };
                    let status = unsafe { libc::poll(&mut pfd, 1, 5000) };
                    if status == 0 {
                        return Err(io::Error::new(
                            io::ErrorKind::TimedOut,
                            "broker is not reading input",
                        ));
                    }
                    if status < 0 && io::Error::last_os_error().kind() != io::ErrorKind::Interrupted
                    {
                        return Err(io::Error::last_os_error());
                    }
                }
                other => return other,
            }
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn send_input(stream: &mut impl Write, data: &[u8]) -> Result<(), String> {
    let mut frame = Vec::with_capacity(data.len() + 1);
    frame.push(FRAME_INPUT);
    frame.extend_from_slice(data);
    write_frame(stream, &frame)
}

fn terminal_size(fd: RawFd) -> Option<libc::winsize> {
    let mut size = std::mem::MaybeUninit::<libc::winsize>::zeroed();
    if unsafe { libc::ioctl(fd, libc::TIOCGWINSZ, size.as_mut_ptr()) } == 0 {
        Some(unsafe { size.assume_init() })
    } else {
        None
    }
}

fn resize_frame(columns: u16, rows: u16) -> [u8; 5] {
    let mut frame = [FRAME_RESIZE, 0, 0, 0, 0];
    frame[1..3].copy_from_slice(&columns.to_be_bytes());
    frame[3..5].copy_from_slice(&rows.to_be_bytes());
    frame
}

/// Forward the attach terminal's size to the broker, but only when it has
/// actually changed since the last time. Sending a resize frame after every
/// keystroke used to spam the child with `SIGWINCH`, which made full-screen
/// programs redraw on every key press.
fn forward_resize(stream: &mut impl Write, fd: RawFd, last: &mut Option<(u16, u16)>) {
    let Some(size) = terminal_size(fd) else {
        return;
    };
    let current = (size.ws_col, size.ws_row);
    if *last == Some(current) {
        return;
    }
    *last = Some(current);
    let _ = write_frame(stream, &resize_frame(current.0, current.1));
}

fn write_all_fd(fd: RawFd, mut data: &[u8]) -> io::Result<()> {
    while !data.is_empty() {
        let written = unsafe { libc::write(fd, data.as_ptr() as *const _, data.len()) };
        if written < 0 {
            let error = io::Error::last_os_error();
            if error.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(error);
        }
        data = &data[written as usize..];
    }
    Ok(())
}

struct Client {
    stream: UnixStream,
    attached: bool,
    input: Vec<u8>,
    output: VecDeque<Vec<u8>>,
    output_offset: usize,
    output_pending: usize,
}

impl Client {
    fn queue(&mut self, payload: &[u8]) -> bool {
        let frame_len = payload.len().saturating_add(4);
        if self.output_pending.saturating_add(frame_len) > MAX_PENDING {
            return false;
        }
        let mut frame = Vec::with_capacity(frame_len);
        frame.extend_from_slice(&(payload.len() as u32).to_be_bytes());
        frame.extend_from_slice(payload);
        self.output_pending += frame_len;
        self.output.push_back(frame);
        true
    }

    fn flush(&mut self) -> bool {
        while let Some(frame) = self.output.front() {
            match self.stream.write(&frame[self.output_offset..]) {
                Ok(0) => return false,
                Ok(count) => {
                    self.output_offset += count;
                    self.output_pending = self.output_pending.saturating_sub(count);
                }
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => return true,
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(_) => return false,
            }
            if self.output_offset == frame.len() {
                self.output.pop_front();
                self.output_offset = 0;
            }
        }
        true
    }
}

fn run_broker(path: &Path, id: &str) -> i32 {
    let listener = match bind_broker_socket(path, id) {
        Ok(listener) => listener,
        Err(error) => {
            eprintln!("oxterm broker: {}", error);
            return 1;
        }
    };
    let _ = listener.set_nonblocking(true);
    let child_pid = std::env::var("OXTERM_BROKER_CHILD_PID")
        .ok()
        .and_then(|value| value.parse::<i32>().ok())
        .unwrap_or(0);
    let interactive_shell = std::env::var("OXTERM_BROKER_INTERACTIVE_SHELL")
        .map(|value| value == "1")
        .unwrap_or(true);
    let mut state = BrokerState {
        log: None,
        id: id.to_string(),
        name: std::env::var("OXTERM_BROKER_NAME").unwrap_or_default(),
        title: std::env::var("OXTERM_BROKER_TITLE").unwrap_or_else(|_| "Terminal".to_string()),
        cwd: std::env::var("OXTERM_BROKER_CWD").unwrap_or_default(),
        last_command: String::new(),
        command_running: false,
        local_on: true,
        gui_closed: false,
        child_closed: false,
        child_pid,
        interactive_shell,
        kill_requested: false,
        child_input: VecDeque::new(),
        child_input_offset: 0,
        child_input_pending: 0,
        replay: VecDeque::new(),
        fifo: None,
        fifo_path: String::new(),
    };
    let mut clients: Vec<Client> = Vec::new();
    let mut gui_output = VecDeque::new();
    let mut gui_offset = 0usize;
    let mut gui_pending = 0usize;
    let mut poll_fds = Vec::with_capacity(4);
    // The GUI sends SIGWINCH after a resize. A plain handler is not enough:
    // the signal may arrive after the loop checked for it but before it enters
    // `poll`, in which case poll would sleep forever. The handler therefore
    // writes to a non-blocking self-pipe that is part of the poll set, and the
    // loop blocks with no timeout.
    let resize_pipe = create_resize_pipe();
    if let Some((_, write_fd)) = resize_pipe {
        RESIZE_PIPE_WRITE.store(write_fd, Ordering::Relaxed);
    }
    extern "C" fn on_winch(_: libc::c_int) {
        let fd = RESIZE_PIPE_WRITE.load(Ordering::Relaxed);
        if fd >= 0 {
            let byte = 1u8;
            // `write` is async-signal-safe; the pipe is non-blocking, so a
            // full pipe (one wakeup already pending) is harmless.
            unsafe {
                libc::write(fd, &byte as *const u8 as *const _, 1);
            }
        }
    }
    unsafe {
        let mut action: libc::sigaction = std::mem::zeroed();
        action.sa_sigaction = on_winch as extern "C" fn(libc::c_int) as usize;
        libc::sigemptyset(&mut action.sa_mask);
        libc::sigaction(libc::SIGWINCH, &action, std::ptr::null_mut());
    }
    set_nonblocking(CHILD_FD);
    set_nonblocking(GUI_FD);
    // A burst of output makes the allocator keep large free blocks. Once the
    // queues drain, return them to the OS instead of keeping several MB per
    // broker resident for the rest of the session.
    let mut output_since_trim = 0usize;
    let mut trim_pending = false;
    // Busy-loop guard: a broker that gets woken up over and over without moving
    // any bytes is wedged (see `STALL_WAKEUPS`), so it is terminated instead of
    // pinning a CPU core forever.
    let mut stalled_wakeups = 0u32;
    let mut last_progress = Instant::now();
    // The GUI PTY size is read once at startup, after every SIGWINCH and when
    // a remote client detaches back to the local window. It is *not* read on
    // every loop iteration: during a burst that would issue one `ioctl` per
    // read wakeup, which is exactly the hot path the broker exists to relay.
    let mut size_dirty = true;
    let mut last_gui_drives_size = false;
    // Every exit path below records why before breaking.
    let exit_reason: &str;

    loop {
        // Only the GUI drives the child size while no remote client is
        // attached. Once a remote client attaches it sends its own
        // FRAME_RESIZE frames, which would otherwise be reverted on the next
        // iteration by the GUI's size.
        let gui_drives_size = !state.gui_closed && !clients.iter().any(|client| client.attached);
        if gui_drives_size && (size_dirty || !last_gui_drives_size) {
            sync_gui_size();
            size_dirty = false;
        }
        last_gui_drives_size = gui_drives_size;
        poll_fds.clear();
        poll_fds.reserve(4 + clients.len());
        poll_fds.push(libc::pollfd {
            fd: listener.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        });
        poll_fds.push(libc::pollfd {
            // `poll` reports `POLLHUP`/`POLLERR` even when `events` is zero, so
            // a closed child must be removed from the set entirely. A negative
            // descriptor is ignored (revents stays 0); leaving the fd in place
            // made every iteration return immediately and spun the broker at
            // 100% CPU once the child or the GUI endpoint was gone.
            fd: if state.child_closed { -1 } else { CHILD_FD },
            events: if state.child_closed {
                0
            } else {
                libc::POLLIN
                    | if state.child_input.is_empty() {
                        0
                    } else {
                        libc::POLLOUT
                    }
            },
            revents: 0,
        });
        poll_fds.push(libc::pollfd {
            fd: if state.gui_closed { -1 } else { GUI_FD },
            events: if state.gui_closed {
                0
            } else {
                libc::POLLIN
                    | if gui_output.is_empty() {
                        0
                    } else {
                        libc::POLLOUT
                    }
            },
            revents: 0,
        });
        poll_fds.push(libc::pollfd {
            fd: resize_pipe.map_or(-1, |(read_fd, _)| read_fd),
            events: libc::POLLIN,
            revents: 0,
        });
        for client in &clients {
            poll_fds.push(libc::pollfd {
                fd: client.stream.as_raw_fd(),
                events: libc::POLLIN
                    | if client.output.is_empty() {
                        0
                    } else {
                        libc::POLLOUT
                    },
                revents: 0,
            });
        }
        // The drain descriptor is appended after the clients so their
        // hard-coded poll indices stay valid.
        let fifo_index = state.fifo.as_ref().map(|fifo| {
            poll_fds.push(libc::pollfd {
                fd: fifo.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            });
            poll_fds.len() - 1
        });
        // Every broker input is represented by a file descriptor, including
        // the SIGWINCH self-pipe, so `poll` can block until readiness. The one
        // deliberate exception is the quiet period before returning a large
        // burst's memory to the OS. When a burst has left memory behind, wait
        // for a short quiet period before trimming so continuous output does
        // not pay for it.
        let queues_empty = gui_output.is_empty()
            && state.child_input.is_empty()
            && clients.iter().all(|client| client.output.is_empty());
        let timeout = if trim_pending && queues_empty {
            500
        } else if gui_drives_size && resize_pipe.is_none() {
            // `pipe(2)` failed, so a SIGWINCH cannot wake the broker reliably.
            GUI_SIZE_POLL_MS
        } else {
            -1
        };
        let status = unsafe { libc::poll(poll_fds.as_mut_ptr(), poll_fds.len() as _, timeout) };
        if status < 0 {
            if io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
                // A signal, normally SIGWINCH, interrupted `poll`. The handler
                // has queued a wakeup on the self-pipe; drain it and loop
                // around so the size is read again.
                if let Some((read_fd, _)) = resize_pipe {
                    drain_resize_pipe(read_fd);
                }
                size_dirty = gui_drives_size;
                continue;
            }
            exit_reason = "poll failed";
            break;
        }
        if status == 0 {
            if trim_pending && queues_empty {
                gui_output.shrink_to_fit();
                for client in &mut clients {
                    client.output.shrink_to_fit();
                }
                #[cfg(target_env = "gnu")]
                unsafe {
                    libc::malloc_trim(0);
                }
                trim_pending = false;
            }
            // A poll timeout means the broker is idle, not stuck. It also
            // marks the fallback size poll (only used when the self-pipe could
            // not be created) as due.
            size_dirty = gui_drives_size;
            stalled_wakeups = 0;
            last_progress = Instant::now();
            continue;
        }

        if poll_fds[3].revents & libc::POLLIN != 0 {
            if let Some((read_fd, _)) = resize_pipe {
                drain_resize_pipe(read_fd);
                size_dirty = true;
            }
        }

        // Bytes forwarded this iteration, used only by the stall guard below.
        let mut moved = 0usize;

        if let (Some(index), Some(fifo)) = (fifo_index, state.fifo.as_ref()) {
            if poll_fds[index].revents & (libc::POLLIN | libc::POLLHUP | libc::POLLERR) != 0 {
                let fd = fifo.as_raw_fd();
                let mut bytes = [0u8; 8192];
                loop {
                    let count =
                        unsafe { libc::read(fd, bytes.as_mut_ptr() as *mut _, bytes.len()) };
                    if count > 0 {
                        moved += count as usize;
                    } else if count < 0
                        && io::Error::last_os_error().kind() == io::ErrorKind::Interrupted
                    {
                        continue;
                    } else {
                        break;
                    }
                }
            }
        }

        if poll_fds[0].revents & libc::POLLIN != 0 {
            loop {
                match listener.accept() {
                    Ok((stream, _)) => {
                        if clients.len() >= MAX_CLIENTS || !peer_is_same_user(&stream) {
                            drop(stream);
                            continue;
                        }
                        let _ = stream.set_nonblocking(true);
                        moved += 1;
                        clients.push(Client {
                            stream,
                            attached: false,
                            input: Vec::new(),
                            output: VecDeque::new(),
                            output_offset: 0,
                            output_pending: 0,
                        });
                    }
                    Err(error) if error.kind() == io::ErrorKind::WouldBlock => break,
                    Err(_) => break,
                }
            }
        }

        if poll_fds[1].revents & (libc::POLLIN | libc::POLLHUP | libc::POLLERR) != 0 {
            let mut bytes = [0u8; 8192];
            loop {
                let count =
                    unsafe { libc::read(CHILD_FD, bytes.as_mut_ptr() as *mut _, bytes.len()) };
                if count > 0 {
                    moved += count as usize;
                    broadcast_output(
                        &mut clients,
                        &mut gui_output,
                        &mut gui_offset,
                        &mut gui_pending,
                        state.local_on,
                        &bytes[..count as usize],
                    );
                    record_replay(&mut state.replay, &bytes[..count as usize]);
                    if let Some(log) = state.log.as_mut() {
                        // A full disk must not stop the session, only its log.
                        if log.write_all(&bytes[..count as usize]).is_err() {
                            state.log = None;
                        }
                    }
                    output_since_trim += count as usize;
                    if output_since_trim >= 512 * 1024 {
                        output_since_trim = 0;
                        trim_pending = true;
                    }
                } else if count == 0 || io::Error::last_os_error().raw_os_error() == Some(libc::EIO)
                {
                    state.child_closed = true;
                    break;
                } else if io::Error::last_os_error().kind() == io::ErrorKind::WouldBlock {
                    break;
                } else {
                    state.child_closed = true;
                    break;
                }
            }
        }

        if poll_fds[2].revents & (libc::POLLIN | libc::POLLHUP | libc::POLLERR) != 0 {
            // Apply a pending resize before forwarding keystrokes, so a
            // command started right after resizing the window already sees the
            // new width instead of wrapping at the previous one.
            if gui_drives_size && size_dirty {
                sync_gui_size();
                size_dirty = false;
            }
            let mut bytes = [0u8; 8192];
            loop {
                let count =
                    unsafe { libc::read(GUI_FD, bytes.as_mut_ptr() as *mut _, bytes.len()) };
                if count > 0 {
                    moved += count as usize;
                    if state.local_on {
                        queue_child_input(&mut state, &bytes[..count as usize]);
                    }
                } else if count == 0 || io::Error::last_os_error().raw_os_error() == Some(libc::EIO)
                {
                    close_gui(
                        &mut state,
                        &mut gui_output,
                        &mut gui_offset,
                        &mut gui_pending,
                    );
                    break;
                } else if io::Error::last_os_error().kind() == io::ErrorKind::WouldBlock {
                    break;
                } else {
                    close_gui(
                        &mut state,
                        &mut gui_output,
                        &mut gui_offset,
                        &mut gui_pending,
                    );
                    break;
                }
            }
            if poll_fds[2].revents & (libc::POLLHUP | libc::POLLERR) != 0 {
                // A closed GUI PTY reports HUP forever. Remove it from poll;
                // remote clients may still keep this broker alive.
                close_gui(
                    &mut state,
                    &mut gui_output,
                    &mut gui_offset,
                    &mut gui_pending,
                );
            }
        }
        let child_pending_before = state.child_input_pending;
        if !state.child_closed && !flush_child_input(&mut state) {
            state.child_closed = true;
        }
        moved += child_pending_before.saturating_sub(state.child_input_pending);
        let gui_pending_before = gui_pending;
        if !flush_gui(&mut gui_output, &mut gui_offset, &mut gui_pending) {
            state.local_on = false;
        }
        moved += gui_pending_before.saturating_sub(gui_pending);

        let mut remove = Vec::new();
        for index in 0..clients.len() {
            let poll = poll_fds.get(index + 4).map(|p| p.revents).unwrap_or(0);
            if poll & (libc::POLLIN | libc::POLLHUP | libc::POLLERR) != 0
                && !read_client(index, &mut clients, &mut state, &mut moved)
            {
                remove.push(index);
            }
            let client_pending_before = clients[index].output_pending;
            if !clients[index].flush() {
                remove.push(index);
            }
            moved += client_pending_before.saturating_sub(clients[index].output_pending);
        }
        remove.sort_unstable();
        remove.dedup();
        for index in remove.into_iter().rev() {
            clients.remove(index);
        }
        if moved == 0 {
            stalled_wakeups = stalled_wakeups.saturating_add(1);
            if stalled_wakeups >= STALL_WAKEUPS && last_progress.elapsed() >= STALL_WINDOW {
                eprintln!(
                    "oxterm broker: no I/O progress for {:?} after {} wakeups; exiting",
                    last_progress.elapsed(),
                    stalled_wakeups
                );
                exit_reason = "no I/O progress";
                break;
            }
        } else {
            stalled_wakeups = 0;
            last_progress = Instant::now();
        }
        if state.kill_requested {
            exit_reason = "kill requested";
            break;
        }
        if state.child_closed
            && gui_output.is_empty()
            && clients.iter().all(|client| client.output.is_empty())
        {
            exit_reason = "child exited";
            break;
        }
    }
    close_fd(CHILD_FD);
    close_fd(GUI_FD);
    // Stop the handler from writing before the descriptors are closed.
    RESIZE_PIPE_WRITE.store(-1, Ordering::Relaxed);
    if let Some((read_fd, write_fd)) = resize_pipe {
        close_fd(read_fd);
        close_fd(write_fd);
    }
    let _ = remove_existing_socket_file(path);
    // A session that ends while its FIFO was being drained has no GUI left to
    // clean it up. A FIFO adopted by a new window was released above and is
    // that window's to remove.
    if !state.fifo_path.is_empty() {
        state.fifo = None;
        // The path came from a peer: never unlink anything but a FIFO.
        if std::fs::symlink_metadata(&state.fifo_path)
            .is_ok_and(|metadata| metadata.file_type().is_fifo())
        {
            let _ = std::fs::remove_file(&state.fifo_path);
        }
    }
    eprintln!("oxterm broker {}: exiting ({})", id, exit_reason);
    0
}

/// Open a session log: private, appended to, and never through a symlink, since
/// the folder comes from a setting and the file may be read later as trusted.
fn open_session_log(path: &Path) -> io::Result<std::fs::File> {
    use std::os::unix::fs::OpenOptionsExt;
    // O_NONBLOCK makes a FIFO without a reader fail immediately instead of
    // wedging the broker's single-threaded poll loop forever.
    let file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    if !file.metadata()?.file_type().is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "log path is not a regular file",
        ));
    }
    Ok(file)
}

/// Open a FIFO for reading (and, with `O_RDWR`, writing) without blocking, so
/// the broker can drain the shell integration events while no GUI is attached.
/// `O_RDWR` also keeps a writer on the FIFO, so the drain loop never sees EOF.
fn open_fifo_drain(path: &str) -> io::Result<std::fs::File> {
    let path = std::ffi::CString::new(path)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "FIFO path contains a NUL"))?;
    let fd = unsafe {
        libc::open(
            path.as_ptr(),
            libc::O_RDWR | libc::O_NONBLOCK | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    let file = unsafe { std::fs::File::from_raw_fd(fd) };
    // Never drain something that is not a FIFO, even though the path comes from
    // our own GUI.
    if !file.metadata()?.file_type().is_fifo() {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "not a FIFO"));
    }
    Ok(file)
}

struct BrokerState {
    /// Where the child's output is also written, when the session is logged.
    log: Option<std::fs::File>,
    id: String,
    name: String,
    title: String,
    cwd: String,
    last_command: String,
    command_running: bool,
    local_on: bool,
    gui_closed: bool,
    child_closed: bool,
    child_pid: i32,
    interactive_shell: bool,
    kill_requested: bool,
    child_input: VecDeque<Vec<u8>>,
    child_input_offset: usize,
    child_input_pending: usize,
    /// Most recent child output, replayed to a client when it attaches so the
    /// screen is repainted instead of appearing blank.
    replay: VecDeque<u8>,
    /// Shell integration FIFO kept readable while no GUI is attached.
    fifo: Option<std::fs::File>,
    fifo_path: String,
}

fn bind_broker_socket(path: &Path, id: &str) -> Result<UnixListener, String> {
    validate_broker_socket(path, id)?;
    ensure_remote_dir().map_err(|e| e.to_string())?;
    remove_existing_socket_file(path).map_err(|e| e.to_string())?;
    let listener = UnixListener::bind(path).map_err(|e| e.to_string())?;
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
        .map_err(|e| e.to_string())?;
    Ok(listener)
}

fn set_nonblocking(fd: RawFd) {
    unsafe {
        let flags = libc::fcntl(fd, libc::F_GETFL);
        if flags >= 0 {
            libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK);
        }
    }
}

/// Create the non-blocking, close-on-exec pipe that carries `SIGWINCH` wakeups
/// from the signal handler to `poll`. Both ends are non-blocking so neither the
/// handler nor the drain loop can stall; close-on-exec keeps the descriptors
/// out of the shell the broker spawns.
fn create_resize_pipe() -> Option<(RawFd, RawFd)> {
    let mut fds: [RawFd; 2] = [-1; 2];
    if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
        return None;
    }
    for fd in fds {
        unsafe {
            let flags = libc::fcntl(fd, libc::F_GETFL);
            if flags >= 0 {
                libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK);
            }
            let fd_flags = libc::fcntl(fd, libc::F_GETFD);
            if fd_flags >= 0 {
                libc::fcntl(fd, libc::F_SETFD, fd_flags | libc::FD_CLOEXEC);
            }
        }
    }
    Some((fds[0], fds[1]))
}

/// Consume every pending byte written by the `SIGWINCH` handler.
fn drain_resize_pipe(fd: RawFd) {
    let mut bytes = [0u8; 64];
    loop {
        let count = unsafe { libc::read(fd, bytes.as_mut_ptr() as *mut _, bytes.len()) };
        if count <= 0 {
            break;
        }
    }
}

fn read_client(
    index: usize,
    clients: &mut [Client],
    state: &mut BrokerState,
    moved: &mut usize,
) -> bool {
    let mut frames = Vec::new();
    {
        let client = &mut clients[index];
        let mut bytes = [0u8; 8192];
        loop {
            match client.stream.read(&mut bytes) {
                Ok(0) => return false,
                Ok(count) => {
                    *moved += count;
                    client.input.extend_from_slice(&bytes[..count]);
                }
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => break,
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(_) => return false,
            }
        }
        loop {
            if client.input.len() < 4 {
                break;
            }
            let length = u32::from_be_bytes(client.input[..4].try_into().unwrap()) as usize;
            if length > MAX_FRAME {
                return false;
            }
            if client.input.len() < length + 4 {
                break;
            }
            frames.push(client.input.drain(..length + 4).skip(4).collect::<Vec<_>>());
        }
    }
    for frame in frames {
        if !clients[index].attached {
            if !handle_command(index, clients, state, &frame) {
                return false;
            }
        } else if frame.first() == Some(&FRAME_INPUT) {
            if !queue_child_input(state, &frame[1..]) {
                return false;
            }
        } else if frame.first() == Some(&FRAME_RESIZE) && frame.len() == 5 {
            let columns = u16::from_be_bytes([frame[1], frame[2]]);
            let rows = u16::from_be_bytes([frame[3], frame[4]]);
            set_child_size(columns, rows);
        } else if frame.first() == Some(&FRAME_DETACH) {
            clients[index].attached = false;
            let _ = clients[index].queue(b"OK\nDETACH");
        }
    }
    true
}

/// Release every attached remote client: drop pending output so a later
/// reattach cannot replay stale frames, then tell the relay to leave.
fn detach_attached_clients(clients: &mut [Client]) {
    for client in clients.iter_mut() {
        if client.attached {
            client.attached = false;
            client.output.clear();
            client.output_offset = 0;
            client.output_pending = 0;
            let _ = client.queue(&[FRAME_DETACH]);
        }
    }
}

fn handle_command(
    index: usize,
    clients: &mut [Client],
    state: &mut BrokerState,
    frame: &[u8],
) -> bool {
    let command = String::from_utf8_lossy(frame);
    // The shell integration FIFO must stay readable while the GUI is away, or
    // the shell dies of SIGPIPE at its next prompt. `FIFO\t<id>[\t<path>]`
    // starts draining and reports the current path; `RELEASE_FIFO` stops when
    // a new window has opened the FIFO itself.
    if let Some(request) = command.strip_prefix("FIFO\t") {
        let mut fields = request.splitn(2, '\t');
        if fields.next() != Some(state.id.as_str()) {
            return clients[index].queue(b"ERR session not found");
        }
        return match fields.next() {
            Some(path) if !path.is_empty() => match open_fifo_drain(path) {
                Ok(file) => {
                    state.fifo = Some(file);
                    state.fifo_path = path.to_string();
                    clients[index].queue(b"OK")
                }
                Err(_) => clients[index].queue(b"ERR cannot open the FIFO"),
            },
            _ => clients[index].queue(format!("OK\n{}", state.fifo_path).as_bytes()),
        };
    }
    if let Some(request) = command.strip_prefix("RELEASE_FIFO\t") {
        if request.trim() != state.id {
            return clients[index].queue(b"ERR session not found");
        }
        state.fifo = None;
        // The adopting window now owns the FIFO and removes it when its tab
        // closes, so the broker must not unlink it on exit.
        state.fifo_path.clear();
        return clients[index].queue(b"OK");
    }
    if let Some(request) = command.strip_prefix("LOG\t") {
        let reply: &[u8] = match request.split_once('\t') {
            Some((id, path)) if id == state.id => match open_session_log(Path::new(path)) {
                Ok(mut file) => {
                    // The child started before this request: what it already
                    // printed, such as a login banner, belongs in the log too.
                    let (head, tail) = state.replay.as_slices();
                    let _ = file.write_all(head).and_then(|_| file.write_all(tail));
                    state.log = Some(file);
                    b"OK\n"
                }
                Err(_) => b"ERR cannot open the log file",
            },
            _ => b"ERR session not found",
        };
        return clients[index].queue(reply);
    }
    if let Some(update) = command.strip_prefix("UPDATE\t") {
        let mut fields = update.splitn(4, '\t');
        if fields.next() != Some(state.id.as_str()) {
            return clients[index].queue(b"ERR session not found");
        }
        state.name = field(fields.next().unwrap_or(""));
        state.title = field(fields.next().unwrap_or(""));
        state.cwd = field(fields.next().unwrap_or(""));
        return clients[index].queue(b"OK");
    }
    if let Some(update) = command.strip_prefix("COMMAND\t") {
        let mut fields = update.splitn(3, '\t');
        if fields.next() != Some(state.id.as_str()) {
            return clients[index].queue(b"ERR session not found");
        }
        state.command_running = fields.next() == Some("running");
        state.last_command = field(fields.next().unwrap_or(""));
        return clients[index].queue(b"OK");
    }
    let mut parts = command.splitn(4, ' ');
    let verb = parts.next().unwrap_or("");
    let id = parts.next().unwrap_or("");
    if matches!(
        verb,
        "LIST"
            | "INFO"
            | "ATTACH"
            | "MOVE"
            | "DETACH"
            | "RENAME"
            | "LOCAL_ON"
            | "LOCAL_OFF"
            | "UPDATE"
            | "COMMAND"
            | "SIGNAL"
            | "KILL"
            | "IS_SSH"
            | "IS_ACTIVE"
            | "ECHO"
    ) && id != state.id
        && verb != "LIST"
    {
        return clients[index].queue(b"ERR session not found");
    }
    let line = state.line();
    match verb {
        "LIST" | "INFO" => clients[index].queue(format!("OK\n{}", line).as_bytes()),
        "IS_SSH" => clients[index].queue(if child_foreground_is_ssh() {
            b"OK\n1"
        } else {
            b"OK\n0"
        }),
        "IS_ACTIVE" => clients[index].queue(if child_foreground_is_active(state) {
            b"OK\n1"
        } else {
            b"OK\n0"
        }),
        "ECHO" => clients[index].queue(if child_echo_on(state) {
            b"OK\n1"
        } else {
            b"OK\n0"
        }),
        "ATTACH" => {
            clients[index].attached = true;
            // A new client starts from an empty screen. First acknowledge the
            // attach, then replay the recent child output so the program's
            // screen reappears, and finally nudge it with SIGWINCH so
            // full-screen programs redraw and shells re-print their prompt.
            if !clients[index].queue(b"OK\nATTACH") {
                return false;
            }
            if let Some(replay) = replay_frame(&state.replay) {
                if !clients[index].queue(&replay) {
                    return false;
                }
            }
            nudge_child_redraw();
            true
        }
        "DETACH" => {
            detach_attached_clients(clients);
            clients[index].queue(b"OK\nDETACH")
        }
        "MOVE" => {
            // Move detaches every remote controller and turns off the local
            // GUI view, so the session is visible only in the relay that
            // issues this command. The GUI can bring it back later with
            // LOCAL_ON (Ctrl+B, then s/w).
            state.local_on = false;
            detach_attached_clients(clients);
            clients[index].queue(b"OK\nMOVE")
        }
        "RENAME" => {
            state.name = field(parts.next().unwrap_or(""));
            clients[index].queue(b"OK")
        }
        "LOCAL_ON" => {
            state.local_on = true;
            clients[index].queue(b"OK")
        }
        "LOCAL_OFF" => {
            state.local_on = false;
            clients[index].queue(b"OK")
        }
        "SIGNAL" => {
            let signal = parts
                .next()
                .and_then(|value| value.parse::<i32>().ok())
                .unwrap_or(libc::SIGTERM);
            signal_child(state.child_pid, signal);
            clients[index].queue(b"OK")
        }
        "KILL" => {
            signal_child(state.child_pid, libc::SIGTERM);
            state.kill_requested = true;
            clients[index].queue(b"OK")
        }
        _ => clients[index].queue(b"ERR invalid request"),
    }
}

impl BrokerState {
    fn line(&self) -> String {
        format!(
            "{}\t{}\t{}\t{}\t{}\t{}\t{}",
            self.id,
            self.name,
            self.title,
            self.cwd,
            if self.local_on { "local" } else { "local-off" },
            self.last_command,
            if self.command_running {
                "running"
            } else {
                "last"
            }
        )
    }
}

fn signal_child(pid: i32, signal: i32) {
    if pid > 0 {
        unsafe {
            if libc::killpg(pid, signal) != 0 {
                libc::kill(pid, signal);
            }
        }
    }
}

/// Ask the child to redraw after a fresh attach without changing its size.
/// Signalling the shell's process group (`state.child_pid`) misses a running
/// full-screen program, which job control puts in its own foreground group, so
/// signal the terminal's foreground group directly.
fn nudge_child_redraw() {
    let foreground = unsafe { libc::tcgetpgrp(CHILD_FD) };
    if foreground > 0 {
        unsafe {
            libc::killpg(foreground, libc::SIGWINCH);
        }
    }
}

fn close_gui(
    state: &mut BrokerState,
    gui_output: &mut VecDeque<Vec<u8>>,
    gui_offset: &mut usize,
    gui_pending: &mut usize,
) {
    state.gui_closed = true;
    state.local_on = false;
    gui_output.clear();
    *gui_offset = 0;
    *gui_pending = 0;
}

/// Whether the child's foreground process group is a remote session (`ssh`,
/// `autossh` or `mosh-client`), used to pass the
/// `Ctrl+B`/`d` detach sequence through to a remote tmux instead of detaching
/// the local client.
fn child_foreground_is_ssh() -> bool {
    let foreground = unsafe { libc::tcgetpgrp(CHILD_FD) };
    if foreground <= 0 {
        return false;
    }
    std::fs::read_to_string(format!("/proc/{foreground}/comm"))
        .map(|name| matches!(name.trim(), "ssh" | "autossh" | "mosh-client"))
        .unwrap_or(false)
}

fn child_foreground_is_active(state: &BrokerState) -> bool {
    if state.child_closed || state.child_pid <= 0 {
        return false;
    }
    // A command passed directly to oxterm has no shell prompt to compare
    // against, so the child is active for as long as it is alive.
    if !state.interactive_shell || state.command_running {
        return true;
    }
    let foreground = unsafe { libc::tcgetpgrp(CHILD_FD) };
    let shell_group = unsafe { libc::getpgid(state.child_pid) };
    if foreground <= 0 || shell_group <= 0 {
        // Do not silently close a window when the PTY state cannot be read.
        return true;
    }
    foreground != shell_group
}

fn child_at_shell_prompt(state: &BrokerState) -> bool {
    if state.child_closed {
        return false;
    }
    if state.child_pid <= 0 {
        return true;
    }
    if !state.interactive_shell {
        return false;
    }
    let foreground = unsafe { libc::tcgetpgrp(CHILD_FD) };
    let shell_group = unsafe { libc::getpgid(state.child_pid) };
    foreground > 0 && shell_group > 0 && foreground == shell_group
}

fn child_echo_on(state: &BrokerState) -> bool {
    let mut attrs = std::mem::MaybeUninit::<libc::termios>::uninit();
    // The fallback keeps the conservative failure behavior below.
    if unsafe { libc::tcgetattr(CHILD_FD, attrs.as_mut_ptr()) } != 0
        && !read_slave_attrs(attrs.as_mut_ptr())
    {
        return false;
    }
    let attrs = unsafe { attrs.assume_init() };
    input_is_visible(attrs.c_lflag, child_at_shell_prompt(state))
}

/// Some platforms expose terminal attributes only through the slave side.
fn read_slave_attrs(attrs: *mut libc::termios) -> bool {
    // `ptsname` uses a shared static buffer; use the reentrant variant.
    let mut name = [0 as libc::c_char; 128];
    if unsafe { libc::ptsname_r(CHILD_FD, name.as_mut_ptr(), name.len()) } != 0 {
        return false;
    }
    let slave = unsafe { libc::open(name.as_ptr(), libc::O_RDWR | libc::O_NOCTTY) };
    if slave < 0 {
        return false;
    }
    let result = unsafe { libc::tcgetattr(slave, attrs) } == 0;
    unsafe { libc::close(slave) };
    result
}

/// Whether typed text is on screen, and may therefore be mirrored for history.
///
/// A password prompt clears `ECHO` and stays in canonical mode. A line editor
/// (readline, zle, fish) also clears `ECHO`, but in raw mode, and draws the text
/// itself; treating it as a password prompt would hide every command typed at a
/// prompt. Raw mode only means this at the shell's own prompt: `ssh` runs raw
/// too, and a remote password prompt looks exactly the same from here.
pub fn input_is_visible(local_flags: libc::tcflag_t, at_shell_prompt: bool) -> bool {
    local_flags & libc::ECHO != 0 || (local_flags & libc::ICANON == 0 && at_shell_prompt)
}

fn queue_child_input(state: &mut BrokerState, data: &[u8]) -> bool {
    if data.is_empty() {
        return true;
    }
    if state.child_input_pending.saturating_add(data.len()) > MAX_PENDING {
        return false;
    }
    state.child_input_pending += data.len();
    state.child_input.push_back(data.to_vec());
    true
}

fn flush_child_input(state: &mut BrokerState) -> bool {
    loop {
        let Some(data) = state.child_input.front() else {
            state.child_input_offset = 0;
            return true;
        };
        let offset = state.child_input_offset;
        let written = unsafe {
            libc::write(
                CHILD_FD,
                data[offset..].as_ptr() as *const _,
                data.len() - offset,
            )
        };
        if written > 0 {
            state.child_input_offset += written as usize;
            state.child_input_pending = state.child_input_pending.saturating_sub(written as usize);
            if state.child_input_offset == data.len() {
                state.child_input.pop_front();
                state.child_input_offset = 0;
            }
            continue;
        }
        if written < 0 {
            let error = io::Error::last_os_error();
            if error.kind() == io::ErrorKind::WouldBlock
                || error.kind() == io::ErrorKind::Interrupted
            {
                return true;
            }
        }
        return false;
    }
}

fn set_child_size(columns: u16, rows: u16) {
    let packed = ((columns as u64) << 32) | rows as u64;
    if LAST_CHILD_SIZE.swap(packed, Ordering::Relaxed) == packed {
        return;
    }
    let size = libc::winsize {
        ws_row: rows,
        ws_col: columns,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    unsafe {
        libc::ioctl(CHILD_FD, libc::TIOCSWINSZ, &size);
    }
}

fn sync_gui_size() {
    let mut size = std::mem::MaybeUninit::<libc::winsize>::zeroed();
    if unsafe { libc::ioctl(GUI_FD, libc::TIOCGWINSZ, size.as_mut_ptr()) } == 0 {
        let size = unsafe { size.assume_init() };
        set_child_size(size.ws_col, size.ws_row);
    }
}

/// Keep the most recent child output for later repaints, discarding the
/// oldest bytes once the cap is reached.
fn record_replay(replay: &mut VecDeque<u8>, data: &[u8]) {
    if data.len() >= MAX_REPLAY {
        replay.clear();
        replay.extend(&data[data.len() - MAX_REPLAY..]);
        return;
    }
    let excess = (replay.len() + data.len()).saturating_sub(MAX_REPLAY);
    if excess > 0 {
        replay.drain(..excess);
    }
    replay.extend(data);
}

/// Build a `FRAME_OUTPUT` that repaints a client from the recorded output, or
/// `None` when nothing has been received yet. The window may begin inside an
/// escape sequence, so skip to the first escape byte; the full-frame redraw
/// prompted by the attach `SIGWINCH` then clears any leftover.
fn replay_frame(replay: &VecDeque<u8>) -> Option<Vec<u8>> {
    if replay.is_empty() {
        return None;
    }
    let start = replay.iter().position(|&byte| byte == 0x1b).unwrap_or(0);
    let mut frame = Vec::with_capacity(replay.len() - start + 1);
    frame.push(FRAME_OUTPUT);
    frame.extend(replay.iter().skip(start).copied());
    Some(frame)
}

fn broadcast_output(
    clients: &mut [Client],
    gui_output: &mut VecDeque<Vec<u8>>,
    gui_offset: &mut usize,
    gui_pending: &mut usize,
    local_on: bool,
    data: &[u8],
) {
    if local_on {
        // With nothing queued ahead of it, write straight to the GUI PTY and
        // only copy the part it did not accept.
        let mut rest = data;
        if gui_output.is_empty() {
            let written = unsafe { libc::write(GUI_FD, rest.as_ptr() as *const _, rest.len()) };
            if written > 0 {
                rest = &rest[written as usize..];
            }
        }
        if !rest.is_empty() {
            *gui_pending = gui_pending.saturating_add(rest.len());
            gui_output.push_back(rest.to_vec());
        }
        while *gui_pending > MAX_PENDING {
            if let Some(old) = gui_output.pop_front() {
                let remaining = old.len().saturating_sub(*gui_offset);
                *gui_pending = gui_pending.saturating_sub(remaining);
                *gui_offset = 0;
            } else {
                break;
            }
        }
    }
    if !clients.iter().any(|client| client.attached) {
        return;
    }
    let mut dropped = Vec::new();
    let mut frame = Vec::with_capacity(data.len() + 1);
    frame.push(FRAME_OUTPUT);
    frame.extend_from_slice(data);
    for (index, client) in clients.iter_mut().enumerate() {
        if client.attached && !client.queue(&frame) {
            dropped.push(index);
        }
    }
    for index in dropped.into_iter().rev() {
        clients[index].attached = false;
    }
}

fn flush_gui(queue: &mut VecDeque<Vec<u8>>, offset: &mut usize, pending: &mut usize) -> bool {
    while let Some(data) = queue.front() {
        let written = unsafe {
            libc::write(
                GUI_FD,
                data[*offset..].as_ptr() as *const _,
                data.len() - *offset,
            )
        };
        if written <= 0 {
            if io::Error::last_os_error().kind() == io::ErrorKind::WouldBlock {
                return true;
            }
            queue.clear();
            *offset = 0;
            *pending = 0;
            return false;
        }
        *pending = pending.saturating_sub(written as usize);
        *offset += written as usize;
        if *offset == data.len() {
            queue.pop_front();
            *offset = 0;
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn parses_headless_and_broker_modes() {
        let args = vec!["oxterm".into(), "--list".into()];
        assert!(matches!(parse_cli_mode(&args), Some(Ok(CliMode::List))));
        let args = vec!["oxterm".into(), "-a".into(), "1234-2".into()];
        assert!(
            matches!(parse_cli_mode(&args), Some(Ok(CliMode::Attach(Some(id)))) if id == "1234-2")
        );
        let args = vec!["oxterm".into(), "-M".into(), "1234-2".into()];
        assert!(
            matches!(parse_cli_mode(&args), Some(Ok(CliMode::Move(Some(id)))) if id == "1234-2")
        );
        let args = vec!["oxterm".into(), "--move".into()];
        assert!(matches!(
            parse_cli_mode(&args),
            Some(Ok(CliMode::Move(None)))
        ));
        let args = vec!["oxterm".into(), "--info".into(), "1234-2".into()];
        assert!(matches!(parse_cli_mode(&args), Some(Ok(CliMode::Info(id))) if id == "1234-2"));
        let args = vec!["oxterm".into(), "--detach".into(), "1234-2".into()];
        assert!(matches!(parse_cli_mode(&args), Some(Ok(CliMode::Detach(id))) if id == "1234-2"));
        let socket = session_socket("1234-2");
        let args = vec![
            "oxterm".into(),
            "--broker".into(),
            socket.to_string_lossy().into_owned(),
            "1234-2".into(),
        ];
        assert!(
            matches!(parse_cli_mode(&args), Some(Ok(CliMode::Broker(path, id))) if path == socket && id == "1234-2")
        );
        let args = vec![
            "oxterm".into(),
            "--broker".into(),
            "/tmp/x.sock".into(),
            "1234-2".into(),
        ];
        assert!(parse_cli_mode(&args).unwrap().is_err());
        let socket = session_socket("path/component");
        let args = vec![
            "oxterm".into(),
            "--broker".into(),
            socket.to_string_lossy().into_owned(),
            "path/component".into(),
        ];
        assert!(parse_cli_mode(&args).unwrap().is_err());
    }

    #[test]
    fn frames_are_length_prefixed_and_bounded() {
        let mut encoded = Vec::new();
        write_frame(&mut encoded, b"ATTACH 1").unwrap();
        assert_eq!(&encoded[..4], &(8u32.to_be_bytes()));
        assert_eq!(read_frame(&mut Cursor::new(encoded)).unwrap(), b"ATTACH 1");
        assert!(write_frame(&mut Vec::new(), &vec![0; MAX_FRAME + 1]).is_err());

        let oversized = (MAX_FRAME as u32 + 1).to_be_bytes();
        assert!(read_frame(&mut Cursor::new(oversized)).is_err());
        assert!(read_frame(&mut Cursor::new([0, 0, 0])).is_err());
    }

    #[test]
    fn rejects_invalid_headless_arguments() {
        let args = vec!["oxterm".into(), "--list".into(), "extra".into()];
        assert!(parse_cli_mode(&args).unwrap().is_err());
        let args = vec!["oxterm".into(), "--attach".into(), "bad id".into()];
        assert!(parse_cli_mode(&args).unwrap().is_err());
        let args = vec!["oxterm".into(), "--move".into(), "bad id".into()];
        assert!(parse_cli_mode(&args).unwrap().is_err());
        let args = vec!["oxterm".into(), "--move".into(), "a".into(), "b".into()];
        assert!(parse_cli_mode(&args).unwrap().is_err());
    }

    #[test]
    fn session_ids_and_metadata_are_safely_bounded() {
        assert!(invalid_id(""));
        assert!(invalid_id("has whitespace"));
        assert!(invalid_id("has\nnewline"));
        assert!(!invalid_id("1234-2"));

        let metadata = format!("a\tb\nc\r{}", "x".repeat(300));
        let sanitized = field(&metadata);
        assert!(!sanitized.chars().any(|c| matches!(c, '\t' | '\n' | '\r')));
        assert_eq!(sanitized.chars().count(), 200);
    }

    #[test]
    fn only_removes_existing_socket_files() {
        let path = std::env::temp_dir().join(format!(
            "oxterm-remote-test-{}-{}",
            std::process::id(),
            monotonic_id()
        ));
        std::fs::write(&path, b"do not remove").unwrap();
        assert!(remove_existing_socket_file(&path).is_err());
        assert_eq!(std::fs::read(&path).unwrap(), b"do not remove");
        std::fs::remove_file(&path).unwrap();

        let listener = UnixListener::bind(&path).unwrap();
        assert!(remove_existing_socket_file(&path).is_ok());
        assert!(!path.exists());
        drop(listener);
    }

    #[test]
    fn client_output_queue_has_a_hard_limit() {
        let (stream, _peer) = UnixStream::pair().unwrap();
        let mut client = Client {
            stream,
            attached: false,
            input: Vec::new(),
            output: VecDeque::new(),
            output_offset: 0,
            output_pending: 0,
        };
        assert!(client.queue(&vec![0; MAX_PENDING - 4]));
        assert!(!client.queue(b"overflow"));
    }

    fn test_state(replay: VecDeque<u8>) -> BrokerState {
        BrokerState {
            log: None,
            id: "test".to_string(),
            name: String::new(),
            title: String::new(),
            cwd: String::new(),
            last_command: String::new(),
            command_running: false,
            local_on: true,
            gui_closed: false,
            child_closed: false,
            child_pid: 0,
            interactive_shell: true,
            kill_requested: false,
            child_input: VecDeque::new(),
            child_input_offset: 0,
            child_input_pending: 0,
            replay,
            fifo: None,
            fifo_path: String::new(),
        }
    }

    #[test]
    fn replay_buffer_keeps_recent_output_and_starts_at_an_escape() {
        let mut replay = VecDeque::new();
        assert!(replay_frame(&replay).is_none());
        record_replay(&mut replay, b"plain");
        assert_eq!(replay_frame(&replay).unwrap(), b"\x00plain");

        // A window that begins inside an escape sequence restarts at the first
        // escape byte so the client is not fed a truncated sequence.
        let mut replay = VecDeque::new();
        record_replay(&mut replay, b"junk\x1b[2Jbody");
        assert_eq!(replay_frame(&replay).unwrap(), b"\x00\x1b[2Jbody");

        // Only the most recent bytes are retained.
        let mut replay = VecDeque::new();
        record_replay(&mut replay, &vec![b'x'; MAX_REPLAY]);
        record_replay(&mut replay, b"tail");
        assert_eq!(replay.len(), MAX_REPLAY);
        let tail: Vec<u8> = replay.iter().rev().take(4).rev().copied().collect();
        assert_eq!(tail, b"tail");
    }

    #[test]
    fn attach_acknowledges_then_replays_the_screen() {
        let (stream, _peer) = UnixStream::pair().unwrap();
        let mut clients = vec![Client {
            stream,
            attached: false,
            input: Vec::new(),
            output: VecDeque::new(),
            output_offset: 0,
            output_pending: 0,
        }];
        let mut state = test_state(VecDeque::from(b"drawn".to_vec()));

        assert!(handle_command(0, &mut clients, &mut state, b"ATTACH test"));

        assert!(clients[0].attached);
        let frames: Vec<&Vec<u8>> = clients[0].output.iter().collect();
        // The relay reads the acknowledgement first, then the repaint frame.
        assert!(frames[0].ends_with(b"OK\nATTACH"));
        assert_eq!(&frames[1][4..5], &[FRAME_OUTPUT]);
        assert!(frames[1].ends_with(b"drawn"));
    }

    #[test]
    fn move_command_detaches_clients_and_disables_local_view() {
        let (command_stream, _command_peer) = UnixStream::pair().unwrap();
        let (attached_stream, _attached_peer) = UnixStream::pair().unwrap();
        let mut clients = vec![
            Client {
                stream: command_stream,
                attached: false,
                input: Vec::new(),
                output: VecDeque::new(),
                output_offset: 0,
                output_pending: 0,
            },
            Client {
                stream: attached_stream,
                attached: true,
                input: Vec::new(),
                output: VecDeque::new(),
                output_offset: 0,
                output_pending: 0,
            },
        ];
        let mut state = BrokerState {
            log: None,
            id: "test".to_string(),
            name: String::new(),
            title: String::new(),
            cwd: String::new(),
            last_command: String::new(),
            command_running: false,
            local_on: true,
            gui_closed: false,
            child_closed: false,
            child_pid: 0,
            interactive_shell: true,
            kill_requested: false,
            child_input: VecDeque::new(),
            child_input_offset: 0,
            child_input_pending: 0,
            replay: VecDeque::new(),
            fifo: None,
            fifo_path: String::new(),
        };

        assert!(handle_command(0, &mut clients, &mut state, b"MOVE test"));

        assert!(!state.local_on);
        assert!(!clients[1].attached);
        // The previous remote client is notified with a FRAME_DETACH frame.
        assert!(clients[1]
            .output
            .iter()
            .any(|frame| { frame.len() == 5 && frame[4] == FRAME_DETACH }));
        // The caller gets OK\nMOVE back.
        assert!(clients[0]
            .output
            .iter()
            .any(|frame| frame.ends_with(b"OK\nMOVE")));
    }

    #[test]
    fn gui_disconnect_disables_local_polling_and_drops_pending_output() {
        let mut state = BrokerState {
            log: None,
            id: "test".to_string(),
            name: String::new(),
            title: String::new(),
            cwd: String::new(),
            last_command: String::new(),
            command_running: false,
            local_on: true,
            gui_closed: false,
            child_closed: false,
            child_pid: 0,
            interactive_shell: true,
            kill_requested: false,
            child_input: VecDeque::new(),
            child_input_offset: 0,
            child_input_pending: 0,
            replay: VecDeque::new(),
            fifo: None,
            fifo_path: String::new(),
        };
        let mut output = VecDeque::from([b"pending".to_vec()]);
        let mut offset = 2;
        let mut pending = 5;

        close_gui(&mut state, &mut output, &mut offset, &mut pending);

        assert!(state.gui_closed);
        assert!(!state.local_on);
        assert!(output.is_empty());
        assert_eq!(offset, 0);
        assert_eq!(pending, 0);
    }

    #[test]
    fn relay_input_forwards_keys_and_handles_detach_prefix() {
        let mut prefix = false;
        assert!(matches!(
            relay_input(b"nano", &mut prefix, 0x02),
            RelayAction::Forward(ref v) if v == b"nano"
        ));
        assert!(!prefix);

        assert!(matches!(
            relay_input(&[0x02], &mut prefix, 0x02),
            RelayAction::Forward(ref v) if v.is_empty()
        ));
        assert!(prefix);
        assert!(matches!(
            relay_input(b"d", &mut prefix, 0x02),
            RelayAction::PrefixDetach { upper: false, ref forwarded } if forwarded.is_empty()
        ));
        assert!(!prefix);

        relay_input(&[0x02], &mut prefix, 0x02);
        assert!(prefix);
        assert!(matches!(
            relay_input(b"D", &mut prefix, 0x02),
            RelayAction::PrefixDetach { upper: true, ref forwarded } if forwarded.is_empty()
        ));
        assert!(!prefix);

        assert!(matches!(
            relay_input(&[0x02, 0x02], &mut prefix, 0x02),
            RelayAction::Forward(ref v) if v == &[0x02]
        ));
        assert!(!prefix);

        relay_input(&[0x02], &mut prefix, 0x02);
        assert!(matches!(
            relay_input(&[0x04], &mut prefix, 0x02),
            RelayAction::Detach(ref v) if v.is_empty()
        ));

        // Bytes typed before the Ctrl+B prefix are preserved and forwarded.
        assert!(matches!(
            relay_input(b"ls\x02d", &mut prefix, 0x02),
            RelayAction::PrefixDetach { upper: false, ref forwarded } if forwarded == b"ls"
        ));

        // A key the relay does not handle goes to the program together with
        // the prefix, so a nested tmux still receives Ctrl+B, w.
        assert!(matches!(
            relay_input(b"\x02w", &mut prefix, 0x02),
            RelayAction::Forward(ref v) if v == b"\x02w"
        ));
    }

    #[test]
    fn broker_sibling_names_cover_installed_and_versioned_binaries() {
        let names = broker_sibling_names(std::path::Path::new("/usr/bin/oxterm"));
        assert_eq!(names, vec![std::ffi::OsString::from("oxterm-broker")]);

        let names = broker_sibling_names(std::path::Path::new("/tmp/oxterm-1.2.3-linux-x86_64"));
        assert!(names.contains(&std::ffi::OsString::from(
            "oxterm-broker-1.2.3-linux-x86_64"
        )));
    }

    #[test]
    fn a_replaced_gui_binary_runs_the_broker_from_the_live_image() {
        let missing = std::env::temp_dir().join(format!(
            "oxterm-remote-test-{}-{}/oxterm-linux-x86-64 (deleted)",
            std::process::id(),
            monotonic_id()
        ));
        assert!(!missing.exists());
        assert_eq!(broker_path(&missing), PathBuf::from("/proc/self/exe"));
    }

    #[test]
    fn an_installed_broker_sibling_is_preferred_over_the_gui_binary() {
        let dir = std::env::temp_dir().join(format!(
            "oxterm-remote-test-{}-{}",
            std::process::id(),
            monotonic_id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let gui = dir.join("oxterm-1.2.3-linux-x86_64");
        std::fs::write(&gui, b"gui").unwrap();
        // Without a sibling, the GUI binary itself runs the broker.
        assert_eq!(broker_path(&gui), gui);

        let broker = dir.join("oxterm-broker-1.2.3-linux-x86_64");
        std::fs::write(&broker, b"broker").unwrap();
        assert_eq!(broker_path(&gui), broker);

        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn relay_input_honors_a_custom_prefix_key() {
        let mut prefix = false;
        // Ctrl+A is the prefix, so plain Ctrl+B reaches the program untouched.
        assert!(matches!(
            relay_input(&[0x01], &mut prefix, 0x01),
            RelayAction::Forward(ref v) if v.is_empty()
        ));
        assert!(prefix);
        assert!(matches!(
            relay_input(&[0x01], &mut prefix, 0x01),
            RelayAction::Forward(ref v) if v == &[0x01]
        ));
        assert!(!prefix);
        assert!(matches!(
            relay_input(b"ls\x02w", &mut prefix, 0x01),
            RelayAction::Forward(ref v) if v == b"ls\x02w"
        ));
    }
}

#[cfg(test)]
mod input_visibility_tests {
    use super::input_is_visible;

    #[test]
    fn a_line_editor_at_the_prompt_is_visible() {
        // readline: no ECHO, no ICANON, the shell in the foreground.
        assert!(input_is_visible(0, true));
    }

    #[test]
    fn a_password_prompt_is_never_mirrored() {
        // sudo, ssh's own prompt, `read -s`: no ECHO, canonical mode.
        assert!(!input_is_visible(libc::ICANON, true));
        assert!(!input_is_visible(libc::ICANON, false));
    }

    #[test]
    fn raw_mode_under_a_foreground_program_is_not_visible() {
        // An ssh session: a remote password prompt looks just like this.
        assert!(!input_is_visible(0, false));
    }

    #[test]
    fn plain_echo_is_visible() {
        assert!(input_is_visible(libc::ECHO | libc::ICANON, false));
    }
}
