use std::collections::{BTreeMap, HashMap};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::mpsc;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use rusqlite::hooks::{AuthAction, AuthContext, Authorization};
use rusqlite::{params, Connection};
use serde_json::{json, Value};

// use crate::logging::LOGGER;
use crate::settings;

pub fn history_db_path() -> PathBuf {
    settings::config_dir().join("history.db")
}

const TRIM_CHECK_INTERVAL: u32 = 50;
const TRIM_MAX_ROWS: i64 = 1_000_000;

/// Largest single result cell a `:SQL` query may materialize. One huge cell
/// (e.g. `randomblob(1e9)`) is produced by a single VM instruction, so the
/// progress-handler deadline and the 1000-row cap never get a chance to
/// fire; the cap is enforced on the borrowed cell before it is copied.
const MAX_SQL_CELL_BYTES: usize = 1024 * 1024;

/// A command typed at a shell prompt is one line. Program output that a
/// multi-line paste or `/learn` imported by accident is not: it bloats the FTS
/// index (one row reached 3.6 MB) and drowns every search result.
const MAX_COMMAND_CHARS: usize = 4096;

fn is_command_like(command: &str) -> bool {
    !command.is_empty()
        && !command.contains(['\n', '\r'])
        && command.chars().count() <= MAX_COMMAND_CHARS
}

fn clean_command_sql(alias: &str) -> String {
    format!(
        "instr({alias}.command, char(10)) = 0 AND instr({alias}.command, char(13)) = 0 \
         AND length({alias}.command) <= {MAX_COMMAND_CHARS}"
    )
}

type SearchCallback = Box<dyn FnOnce(Vec<Vec<Value>>) + Send + 'static>;
type SqlCallback = Box<dyn FnOnce(Result<Vec<Vec<Value>>, String>) + Send + 'static>;
type AddManyCallback = Box<dyn FnOnce(usize) + Send + 'static>;
type OptimizeCallback = Box<dyn FnOnce(Result<BTreeMap<String, Value>, String>) + Send + 'static>;

enum HistoryRequest {
    Add {
        ticket: Option<u64>,
        command: String,
        cwd: String,
        exit_code: i64,
        duration_ms: Option<i64>,
        git_branch: Option<String>,
        /// Resolve the git branch of `cwd` on the worker.
        lookup_branch: bool,
    },
    SetResult {
        ticket: u64,
        exit_code: i64,
        duration_ms: Option<i64>,
    },
    AddMany {
        commands: Vec<String>,
        cwd: String,
        exit_code: i64,
        callback: AddManyCallback,
    },
    Search {
        terms: String,
        limit: i64,
        cwd: String,
        callback: SearchCallback,
    },
    SqlSearch {
        sql: String,
        callback: SqlCallback,
    },
    Optimize {
        callback: OptimizeCallback,
    },
    /// Periodic, non-destructive upkeep (WAL, FTS segments, planner stats and
    /// the derived command_stats index). Never deletes a command.
    Maintain,
    Clear,
}

static HISTORY_WORKER: OnceLock<mpsc::Sender<HistoryRequest>> = OnceLock::new();
static HISTORY_TICKET: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

/// One unbounded MPSC channel feeds the history worker. The worker drains it in
/// order, so there is no need for the extra thread (and its OS stack) that used
/// to forward requests from a full bounded channel into an overflow channel.
/// As before, enqueuing never blocks the GTK thread.
fn history_worker() -> &'static mpsc::Sender<HistoryRequest> {
    HISTORY_WORKER.get_or_init(|| {
        let (sender, receiver) = mpsc::channel();
        std::thread::Builder::new()
            .name("oxterm-history".to_string())
            .spawn(move || history_worker_loop(receiver))
            .expect("could not start history worker");
        sender
    })
}

fn history_worker_loop(receiver: mpsc::Receiver<HistoryRequest>) {
    // Opening (and, on upgrade, migrating/rebuilding the FTS index) happens
    // here so the GTK thread never touches the database.
    let dir = settings::config_dir();
    let _ = std::fs::create_dir_all(&dir);
    let _ = std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700));
    let path = history_db_path();
    let manager = HistoryManager::open_and_initialize(&path)
        .map(|conn| {
            let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600));
            HistoryManager {
                conn: Mutex::new(conn),
                inserts_since_trim: Mutex::new(0),
            }
        })
        .unwrap_or_else(|error| {
            crate::logging::Logger::log(
                "WARNING",
                "history",
                "worker using temporary in-memory history",
                Some(&error.to_string()),
            );
            HistoryManager {
                conn: Mutex::new(
                    HistoryManager::initialize_connection(
                        Connection::open_in_memory().expect("open in-memory history database"),
                    )
                    .expect("initialize in-memory history database"),
                ),
                inserts_since_trim: Mutex::new(0),
            }
        });
    let mut pending = BTreeMap::<u64, i64>::new();
    let mut completed = BTreeMap::<u64, (i64, Option<i64>)>::new();

    for request in receiver {
        match request {
            HistoryRequest::Add {
                ticket,
                command,
                cwd,
                exit_code,
                duration_ms,
                git_branch,
                lookup_branch,
            } => {
                let git_branch = git_branch.or_else(|| {
                    if lookup_branch {
                        current_git_branch(&cwd)
                    } else {
                        None
                    }
                });
                let id = manager.add_with_context(
                    &command,
                    &cwd,
                    exit_code,
                    duration_ms,
                    git_branch.as_deref(),
                );
                if let Some(ticket) = ticket {
                    if id != 0 {
                        if let Some((exit_code, duration_ms)) = completed.remove(&ticket) {
                            manager.set_command_result(Some(id), exit_code, duration_ms);
                            continue;
                        }
                        if pending.len() >= 4096 {
                            if let Some(oldest) = pending.keys().next().copied() {
                                pending.remove(&oldest);
                            }
                        }
                        pending.insert(ticket, id);
                    }
                }
            }
            HistoryRequest::SetResult {
                ticket,
                exit_code,
                duration_ms,
            } => {
                if let Some(id) = pending.remove(&ticket) {
                    manager.set_command_result(Some(id), exit_code, duration_ms);
                } else {
                    if completed.len() >= 4096 {
                        if let Some(oldest) = completed.keys().next().copied() {
                            completed.remove(&oldest);
                        }
                    }
                    completed.insert(ticket, (exit_code, duration_ms));
                }
            }
            HistoryRequest::AddMany {
                commands,
                cwd,
                exit_code,
                callback,
            } => {
                let added = manager.add_many(&commands, &cwd, exit_code);
                callback(added);
            }
            HistoryRequest::Search {
                terms,
                limit,
                cwd,
                callback,
            } => callback(manager.search(&terms, limit, &cwd)),
            HistoryRequest::SqlSearch { sql, callback } => {
                callback(manager.sql_search(&sql));
            }
            HistoryRequest::Optimize { callback } => callback(manager.optimize()),
            HistoryRequest::Maintain => manager.maintain(),
            HistoryRequest::Clear => manager.clear(),
        }
    }
}

/// Queue a request for the worker without ever blocking the caller. A single
/// FIFO queue keeps ordering (e.g. a Clear cannot overtake an earlier Add).
/// Returns false if the worker has stopped and the request was dropped.
fn send_history_request(request: HistoryRequest, what: &str) -> bool {
    if history_worker().send(request).is_err() {
        crate::logging::log_warning(&format!("history worker stopped; {} dropped", what));
        return false;
    }
    true
}

/// Branch of the git repository containing `cwd`, if any.
///
/// Reads `.git/HEAD` directly instead of spawning `git rev-parse`: this runs on
/// the history worker for shell prompts, and a fork/exec costs a few
/// milliseconds while reading one small file costs microseconds. Worktrees and
/// submodules are handled through the `.git` file's `gitdir:` indirection.
fn current_git_branch(cwd: &str) -> Option<String> {
    // A command can emit more than one OSC 133 command-start event in quick
    // succession; a short TTL avoids repeating even the cheap filesystem walk.
    type BranchCache = Mutex<HashMap<String, (Instant, Option<String>)>>;
    static CACHE: OnceLock<BranchCache> = OnceLock::new();
    let cache = CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    if let Ok(entries) = cache.lock() {
        if let Some((at, branch)) = entries.get(cwd) {
            if at.elapsed() < Duration::from_secs(2) {
                return branch.clone();
            }
        }
    }
    let branch = read_git_branch(Path::new(cwd));
    if let Ok(mut entries) = cache.lock() {
        if entries.len() >= 256 {
            entries.clear();
        }
        entries.insert(cwd.to_string(), (Instant::now(), branch.clone()));
    }
    branch
}

/// Resolve the checked-out branch below `start` without running git.
fn read_git_branch(start: &Path) -> Option<String> {
    // Match `git -C`: an explicit GIT_DIR overrides repository discovery.
    if let Some(git_dir) = std::env::var_os("GIT_DIR") {
        let git_dir = Path::new(&git_dir);
        let git_dir = if git_dir.is_absolute() {
            git_dir.to_path_buf()
        } else {
            start.join(git_dir)
        };
        return branch_from_git_dir(&git_dir);
    }
    let mut directory = start;
    loop {
        let dot_git = directory.join(".git");
        if let Ok(metadata) = std::fs::metadata(&dot_git) {
            if metadata.is_dir() {
                return branch_from_git_dir(&dot_git);
            }
            if metadata.is_file() {
                let contents = std::fs::read_to_string(&dot_git).ok()?;
                let target = contents
                    .lines()
                    .find_map(|line| line.strip_prefix("gitdir:"))?;
                let target = Path::new(target.trim());
                let git_dir = if target.is_absolute() {
                    target.to_path_buf()
                } else {
                    directory.join(target)
                };
                return branch_from_git_dir(&git_dir);
            }
        }
        // A bare repository has no `.git` entry: it is the git directory.
        if directory.join("HEAD").is_file() && directory.join("objects").is_dir() {
            return branch_from_git_dir(directory);
        }
        directory = directory.parent()?;
    }
}

fn branch_from_git_dir(git_dir: &Path) -> Option<String> {
    let head = std::fs::read_to_string(git_dir.join("HEAD")).ok()?;
    let reference = head.trim().strip_prefix("ref: ")?;
    let branch = reference.strip_prefix("refs/heads/")?;
    (!branch.is_empty()).then(|| branch.to_string())
}

/// Owns the SQLite connection. Only the history worker thread (and tests)
/// create one; everything else goes through [`History`].
pub struct HistoryManager {
    conn: Mutex<Connection>,
    inserts_since_trim: Mutex<u32>,
}

/// Handle used by the UI. Every operation is queued to the worker thread, so
/// none of them can block GTK on disk I/O or a long VACUUM.
pub struct History;

static HISTORY: History = History;

pub fn history() -> &'static History {
    &HISTORY
}

impl History {
    /// Queue a history entry. Used for commands whose result is not updated.
    pub fn add_async(&self, command: &str, cwd: &str, exit_code: i64) {
        let request = HistoryRequest::Add {
            ticket: None,
            command: command.to_string(),
            cwd: cwd.to_string(),
            exit_code,
            duration_ms: None,
            git_branch: None,
            lookup_branch: false,
        };
        let _ = send_history_request(request, "history entry");
    }

    /// Queue a command-start entry and return a ticket that can later be used
    /// to update its exit code and duration. The ticket is deliberately local
    /// to the worker and is not exposed as a database row ID. The git branch
    /// of `cwd` is resolved on the worker.
    pub fn add_command_start_async(&self, command: &str, cwd: &str) -> Option<u64> {
        let ticket = HISTORY_TICKET.fetch_add(1, Ordering::Relaxed);
        let request = HistoryRequest::Add {
            ticket: Some(ticket),
            command: command.to_string(),
            cwd: cwd.to_string(),
            exit_code: -1,
            duration_ms: None,
            git_branch: None,
            lookup_branch: true,
        };
        let _ = send_history_request(request, "history entry");
        Some(ticket)
    }

    pub fn set_command_result_async(&self, ticket: u64, exit_code: i64, duration_ms: Option<i64>) {
        let request = HistoryRequest::SetResult {
            ticket,
            exit_code,
            duration_ms,
        };
        let _ = send_history_request(request, "result update");
    }

    pub fn add_many_async(
        &self,
        commands: Vec<String>,
        cwd: String,
        exit_code: i64,
        callback: AddManyCallback,
    ) {
        let request = HistoryRequest::AddMany {
            commands,
            cwd,
            exit_code,
            callback,
        };
        let _ = send_history_request(request, "import");
    }

    pub fn search_async(&self, terms: String, limit: i64, cwd: String, callback: SearchCallback) {
        let request = HistoryRequest::Search {
            terms,
            limit,
            cwd,
            callback,
        };
        let _ = send_history_request(request, "search");
    }

    pub fn sql_search_async(&self, sql: String, callback: SqlCallback) {
        let _ = send_history_request(HistoryRequest::SqlSearch { sql, callback }, "SQL search");
    }

    /// Returns false if the request could not be queued (worker stopped).
    pub fn optimize_async(&self, callback: OptimizeCallback) -> bool {
        send_history_request(HistoryRequest::Optimize { callback }, "optimize")
    }

    /// Queue non-destructive upkeep on the worker. Cheap enough to run every
    /// few minutes, and it never removes a command from the history.
    pub fn maintain_async(&self) {
        let _ = send_history_request(HistoryRequest::Maintain, "maintenance");
    }

    pub fn clear_async(&self) {
        let _ = send_history_request(HistoryRequest::Clear, "history clear");
    }
}

/// Start periodic history upkeep on the GTK main loop. A first pass runs
/// shortly after startup to compact a WAL left behind by a previous session,
/// then maintenance repeats every 30 minutes. All work happens on the history
/// worker thread, so neither pass can block the UI.
pub fn start_history_maintenance() {
    glib::timeout_add_seconds_local(20, || {
        history().maintain_async();
        glib::ControlFlow::Break
    });
    glib::timeout_add_seconds_local(30 * 60, || {
        history().maintain_async();
        glib::ControlFlow::Continue
    });
}

impl HistoryManager {
    fn open_and_initialize(path: &std::path::Path) -> rusqlite::Result<Connection> {
        let conn = Connection::open(path)?;
        Self::initialize_connection(conn)
    }

    fn initialize_connection(conn: Connection) -> rusqlite::Result<Connection> {
        conn.busy_timeout(Duration::from_secs(2))?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        // NORMAL is durable against application crashes in WAL mode and
        // avoids an fsync on every single command insert.
        conn.pragma_update(None, "synchronous", "NORMAL")?;
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS commands (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                command TEXT NOT NULL,
                cwd TEXT,
                exit_code INTEGER,
                timestamp TEXT NOT NULL,
                duration_ms INTEGER,
                git_branch TEXT
            );
            CREATE INDEX IF NOT EXISTS idx_commands_ts ON commands(timestamp);
            CREATE INDEX IF NOT EXISTS idx_commands_command_cwd ON commands(command, cwd);",
        )?;
        // Existing installations predate command duration and branch metadata.
        // SQLite has no IF NOT EXISTS form for ADD COLUMN, so only ignore the
        // expected duplicate-column error from an already migrated database.
        Self::add_column_if_missing(&conn, "ALTER TABLE commands ADD COLUMN duration_ms INTEGER")?;
        Self::add_column_if_missing(&conn, "ALTER TABLE commands ADD COLUMN git_branch TEXT")?;
        if let Err(error) = Self::initialize_fts(&conn) {
            crate::logging::Logger::log(
                "WARNING",
                "history",
                "history FTS index unavailable; using LIKE search",
                Some(&error.to_string()),
            );
        }
        Self::initialize_command_stats(&conn)?;
        match Self::remove_non_command_rows(&conn) {
            Ok(removed) if removed > 0 => crate::logging::Logger::log(
                "INFO",
                "history",
                "removed non-command rows from history",
                Some(&format!("{removed} rows")),
            ),
            Ok(_) => {}
            Err(error) => crate::logging::Logger::log(
                "WARNING",
                "history",
                "could not clean history",
                Some(&error.to_string()),
            ),
        }
        Ok(conn)
    }

    /// One-time migration: output of a program imported as a "command" is not
    /// a shell command. These rows can be megabytes long and their trigram FTS
    /// entries dominate every search, so remove them once and never recheck.
    fn remove_non_command_rows(conn: &Connection) -> rusqlite::Result<usize> {
        let version: i64 = conn.query_row("PRAGMA user_version", [], |row| row.get(0))?;
        if version >= 1 {
            return Ok(0);
        }
        let removed = conn.execute(
            "DELETE FROM commands
             WHERE instr(command, char(10)) > 0 OR instr(command, char(13)) > 0
                OR length(command) > 4096",
            [],
        )?;
        conn.execute(
            "DELETE FROM command_stats WHERE last_id NOT IN (SELECT id FROM commands)",
            [],
        )?;
        conn.execute_batch("PRAGMA user_version = 1;")?;
        if removed > 0 {
            // Best effort: another Oxterm process may hold the WAL open.
            // VACUUM reclaims the megabytes held by the removed FTS entries.
            let _ = conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE); VACUUM;");
        }
        Ok(removed)
    }

    /// A tiny `command -> newest row` table so the default history view does not
    /// aggregate a million rows on every open. New databases create it empty and
    /// the first insert fills it; existing databases are populated once here.
    fn initialize_command_stats(conn: &Connection) -> rusqlite::Result<()> {
        let exists: bool = conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'command_stats')",
            [],
            |row| row.get(0),
        )?;
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS command_stats (
                command TEXT PRIMARY KEY,
                last_id INTEGER NOT NULL
            );
            CREATE INDEX IF NOT EXISTS idx_command_stats_last_id
                ON command_stats(last_id DESC);",
        )?;
        let stats_empty: bool = conn.query_row(
            "SELECT NOT EXISTS(SELECT 1 FROM command_stats LIMIT 1)",
            [],
            |row| row.get(0),
        )?;
        if !exists || stats_empty {
            conn.execute(
                "INSERT OR REPLACE INTO command_stats(command, last_id)
                 SELECT command, MAX(id) FROM commands GROUP BY command",
                [],
            )?;
        }
        Ok(())
    }

    fn initialize_fts(conn: &Connection) -> rusqlite::Result<()> {
        let exists: bool = conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'commands_fts')",
            [],
            |row| row.get(0),
        )?;
        if !exists {
            conn.execute_batch(
                "CREATE VIRTUAL TABLE commands_fts USING fts5(
                    command,
                    content='commands',
                    content_rowid='id',
                    tokenize='trigram'
                );
                INSERT INTO commands_fts(commands_fts) VALUES ('rebuild');",
            )?;
        }
        conn.execute_batch(
            "CREATE TRIGGER IF NOT EXISTS commands_fts_ai AFTER INSERT ON commands BEGIN
                 INSERT INTO commands_fts(rowid, command) VALUES (new.id, new.command);
             END;
             CREATE TRIGGER IF NOT EXISTS commands_fts_ad AFTER DELETE ON commands BEGIN
                 INSERT INTO commands_fts(commands_fts, rowid, command)
                 VALUES ('delete', old.id, old.command);
             END;
             CREATE TRIGGER IF NOT EXISTS commands_fts_au AFTER UPDATE OF command ON commands BEGIN
                 INSERT INTO commands_fts(commands_fts, rowid, command)
                 VALUES ('delete', old.id, old.command);
                 INSERT INTO commands_fts(rowid, command) VALUES (new.id, new.command);
             END;",
        )
    }

    fn add_column_if_missing(conn: &Connection, sql: &str) -> rusqlite::Result<()> {
        match conn.execute(sql, []) {
            Ok(_) => Ok(()),
            Err(rusqlite::Error::SqliteFailure(_, Some(message)))
                if message.contains("duplicate column name") =>
            {
                Ok(())
            }
            Err(error) => Err(error),
        }
    }

    fn now_ts() -> String {
        crate::logging::utc_iso_now()
    }

    fn bump_inserts(&self, n: usize) {
        let should_trim = {
            let mut c = self.inserts_since_trim.lock().unwrap();
            *c += n as u32;
            if *c >= TRIM_CHECK_INTERVAL {
                *c = 0;
                true
            } else {
                false
            }
        };
        if should_trim {
            self.trim();
        }
    }

    #[cfg(test)]
    pub fn add(&self, command: &str, cwd: &str, exit_code: i64) -> i64 {
        self.add_with_context(command, cwd, exit_code, None, None)
    }

    pub fn add_with_context(
        &self,
        command: &str,
        cwd: &str,
        exit_code: i64,
        duration_ms: Option<i64>,
        git_branch: Option<&str>,
    ) -> i64 {
        if !is_command_like(command) {
            return 0;
        }
        let Ok(conn) = self.conn.lock() else {
            crate::logging::log_warning("history database lock is unavailable");
            return 0;
        };
        let ts = Self::now_ts();
        let id = match conn
            .prepare_cached(
                "INSERT INTO commands
                     (command, cwd, exit_code, timestamp, duration_ms, git_branch)
                     VALUES (?1,?2,?3,?4,?5,?6)",
            )
            .and_then(|mut stmt| {
                stmt.execute(params![
                    command,
                    cwd,
                    exit_code,
                    ts,
                    duration_ms,
                    git_branch
                ])
            }) {
            Ok(_) => conn.last_insert_rowid(),
            Err(error) => {
                crate::logging::Logger::log(
                    "WARNING",
                    "history",
                    "could not add history entry",
                    Some(&error.to_string()),
                );
                0
            }
        };
        if id != 0 {
            if let Err(error) = conn
                .prepare_cached(
                    "INSERT INTO command_stats(command, last_id) VALUES (?1, ?2)
                     ON CONFLICT(command) DO UPDATE SET last_id = excluded.last_id",
                )
                .and_then(|mut stmt| stmt.execute(params![command, id]))
            {
                crate::logging::Logger::log(
                    "WARNING",
                    "history",
                    "could not update command stats",
                    Some(&error.to_string()),
                );
            }
        }
        drop(conn);
        if id != 0 {
            self.bump_inserts(1);
        }
        id
    }

    pub fn add_many(&self, commands: &[String], cwd: &str, exit_code: i64) -> usize {
        if commands.is_empty() {
            return 0;
        }
        let Ok(conn) = self.conn.lock() else {
            crate::logging::log_warning("history database lock is unavailable");
            return 0;
        };
        let mut n = 0usize;
        // One transaction for the whole import instead of a commit per row.
        let Ok(tx) = conn.unchecked_transaction() else {
            crate::logging::log_warning("could not start history import");
            return 0;
        };
        {
            let Ok(mut stmt) = tx.prepare(
                "INSERT INTO commands (command, cwd, exit_code, timestamp) VALUES (?1,?2,?3,?4)",
            ) else {
                crate::logging::log_warning("could not prepare history import");
                return 0;
            };
            let Ok(mut stats) = tx.prepare(
                "INSERT INTO command_stats(command, last_id) VALUES (?1, ?2)
                 ON CONFLICT(command) DO UPDATE SET last_id = excluded.last_id",
            ) else {
                crate::logging::log_warning("could not prepare command stats import");
                return 0;
            };
            let ts = Self::now_ts();
            let mut failed = false;
            for cmd in commands {
                if !is_command_like(cmd) {
                    continue;
                }
                if stmt.execute(params![cmd, cwd, exit_code, ts]).is_ok() {
                    let id = tx.last_insert_rowid();
                    if stats.execute(params![cmd, id]).is_err() {
                        failed = true;
                    }
                    n += 1;
                } else {
                    failed = true;
                }
            }
            if failed {
                crate::logging::log_warning("some history import entries could not be written");
            }
        }
        if let Err(error) = tx.commit() {
            crate::logging::Logger::log(
                "WARNING",
                "history",
                "could not commit history import",
                Some(&error.to_string()),
            );
            return 0;
        }
        drop(conn);
        self.bump_inserts(n);
        n
    }

    pub fn set_command_result(
        &self,
        row_id: Option<i64>,
        exit_code: i64,
        duration_ms: Option<i64>,
    ) {
        if let Some(id) = row_id {
            let Ok(conn) = self.conn.lock() else {
                crate::logging::log_warning("history database lock is unavailable");
                return;
            };
            let updated = conn
                .prepare_cached(
                    "UPDATE commands SET exit_code = ?1, duration_ms = ?2 WHERE id = ?3",
                )
                .and_then(|mut stmt| stmt.execute(params![exit_code, duration_ms, id]));
            if let Err(error) = updated {
                crate::logging::Logger::log(
                    "WARNING",
                    "history",
                    "could not update history entry",
                    Some(&error.to_string()),
                );
            }
        }
    }

    fn like_escape(term: &str) -> String {
        term.replace('\\', "\\\\")
            .replace('%', "\\%")
            .replace('_', "\\_")
    }

    pub fn search(&self, terms: &str, limit: i64, cwd: &str) -> Vec<Vec<Value>> {
        let Ok(conn) = self.conn.lock() else {
            crate::logging::log_warning("history database lock is unavailable");
            return Vec::new();
        };
        if terms.trim().is_empty() {
            let clean = clean_command_sql("c");
            let result = if !cwd.is_empty() {
                (|| -> rusqlite::Result<Vec<Vec<Value>>> {
                    let mut stmt = conn.prepare(&format!(
                        "SELECT c.id, c.command, c.cwd, c.timestamp, c.exit_code, c.duration_ms, c.git_branch \
                         FROM command_stats s JOIN commands c ON c.id = s.last_id \
                         WHERE c.command NOT LIKE '/%' ESCAPE '\\' AND {clean} \
                         ORDER BY CASE WHEN c.cwd = ?1 THEN 0 ELSE 1 END, s.last_id DESC LIMIT ?2",
                    ))?;
                    let iter = stmt.query_map(params![cwd, limit], Self::map_row_7)?;
                    iter.collect()
                })()
            } else {
                (|| -> rusqlite::Result<Vec<Vec<Value>>> {
                    let mut stmt = conn.prepare(&format!(
                        "SELECT c.id, c.command, c.cwd, c.timestamp, c.exit_code, c.duration_ms, c.git_branch \
                         FROM command_stats s JOIN commands c ON c.id = s.last_id \
                         WHERE c.command NOT LIKE '/%' ESCAPE '\\' AND {clean} \
                         ORDER BY s.last_id DESC LIMIT ?1",
                    ))?;
                    let iter = stmt.query_map(params![limit], Self::map_row_7)?;
                    iter.collect()
                })()
            };
            return Self::search_result(result);
        }

        let parts: Vec<&str> = terms.split_whitespace().collect();
        let mut pos: Vec<&str> = Vec::new();
        let mut neg: Vec<&str> = Vec::new();
        for p in &parts {
            if p.starts_with('-') && p.len() > 1 {
                neg.push(&p[1..]);
            } else {
                pos.push(p);
            }
        }

        if !pos.is_empty() && pos.iter().all(|term| term.chars().count() >= 3) {
            if let Some(result) = Self::search_fts(&conn, &pos, &neg, limit, cwd) {
                return result;
            }
        }

        let mut where_clauses: Vec<String> = Vec::new();
        let mut where_params: Vec<Box<dyn rusqlite::ToSql>> = Vec::new();
        if pos.len() == 1 {
            let escaped = Self::like_escape(pos[0]);
            where_clauses.push(
                "((command LIKE ? ESCAPE '\\') OR (REPLACE(command, ' ', '') LIKE ? ESCAPE '\\'))"
                    .to_string(),
            );
            where_params.push(Box::new(format!("%{}%", escaped)));
            where_params.push(Box::new(format!("%{}%", escaped)));
        } else if pos.len() > 1 {
            let conds = vec!["command LIKE ? ESCAPE '\\'"; pos.len()].join(" AND ");
            where_clauses.push(format!("({})", conds));
            for p in &pos {
                where_params.push(Box::new(format!("%{}%", Self::like_escape(p))));
            }
        }
        for n in &neg {
            where_clauses.push("command NOT LIKE ? ESCAPE '\\'".to_string());
            where_params.push(Box::new(format!("%{}%", Self::like_escape(n))));
        }
        where_clauses.push("command NOT LIKE '/%' ESCAPE '\\'".to_string());
        where_clauses.push(clean_command_sql("commands"));
        let where_sql = where_clauses.join(" AND ");

        let mut order_parts: Vec<String> = Vec::new();
        let mut order_params: Vec<Box<dyn rusqlite::ToSql>> = Vec::new();
        if !pos.is_empty() {
            let first = pos[0];
            order_parts.push("CASE WHEN command LIKE ? ESCAPE '\\' THEN 0 ELSE 1 END".to_string());
            order_params.push(Box::new(format!("{}%", Self::like_escape(first))));
        }
        if !cwd.is_empty() {
            order_parts.push("CASE WHEN cwd = ? THEN 0 ELSE 1 END".to_string());
            order_params.push(Box::new(cwd.to_string()));
        }
        if pos.len() > 1 {
            let sum = pos
                .iter()
                .map(|_| "INSTR(LOWER(command), ?)".to_string())
                .collect::<Vec<_>>()
                .join(" + ");
            order_parts.push(format!("({})", sum));
            for p in &pos {
                order_params.push(Box::new(p.to_lowercase()));
            }
        }
        order_parts.push("LENGTH(command)".to_string());
        order_parts.push("id DESC".to_string());
        let order_sql = order_parts.join(", ");

        let sql = format!(
            "SELECT MAX(id) AS id, command, cwd, timestamp, exit_code, duration_ms, git_branch FROM commands \
             WHERE {} GROUP BY command ORDER BY {} LIMIT ?",
            where_sql, order_sql
        );

        let mut all: Vec<Box<dyn rusqlite::ToSql>> = Vec::new();
        all.extend(where_params);
        all.extend(order_params);
        all.push(Box::new(limit));
        let result = (|| -> rusqlite::Result<Vec<Vec<Value>>> {
            let mut stmt = conn.prepare(&sql)?;
            let iter = stmt.query_map(rusqlite::params_from_iter(all), Self::map_row_7)?;
            iter.collect()
        })();
        Self::search_result(result)
    }

    fn search_fts(
        conn: &Connection,
        positive: &[&str],
        negative: &[&str],
        limit: i64,
        cwd: &str,
    ) -> Option<Vec<Vec<Value>>> {
        let fts_query = positive
            .iter()
            .map(|term| format!("\"{}\"", term.replace('"', "\"\"")))
            .collect::<Vec<_>>()
            .join(" AND ");
        let mut subquery = vec![
            "f.commands_fts MATCH ?".to_string(),
            "c2.command NOT LIKE '/%' ESCAPE '\\'".to_string(),
            clean_command_sql("c2"),
        ];
        let mut params: Vec<Box<dyn rusqlite::ToSql>> = vec![Box::new(fts_query)];
        for term in negative {
            subquery.push("c2.command NOT LIKE ? ESCAPE '\\'".to_string());
            params.push(Box::new(format!("%{}%", Self::like_escape(term))));
        }

        let mut candidates = format!(
            "SELECT MAX(c2.id) FROM commands c2 \
             JOIN commands_fts f ON f.rowid = c2.id \
             WHERE {} GROUP BY c2.command",
            subquery.join(" AND ")
        );
        // Preserve the historical compact-match behavior (`gitstatus` also
        // matched `git status`) alongside the normal FTS substring match.
        if positive.len() == 1 {
            let mut compact = vec![
                "REPLACE(c3.command, ' ', '') LIKE ? ESCAPE '\\'".to_string(),
                "c3.command NOT LIKE '/%' ESCAPE '\\'".to_string(),
                clean_command_sql("c3"),
            ];
            params.push(Box::new(format!("%{}%", Self::like_escape(positive[0]))));
            for term in negative {
                compact.push("c3.command NOT LIKE ? ESCAPE '\\'".to_string());
                params.push(Box::new(format!("%{}%", Self::like_escape(term))));
            }
            candidates.push_str(&format!(
                " UNION SELECT MAX(c3.id) FROM commands c3 WHERE {} GROUP BY c3.command",
                compact.join(" AND ")
            ));
        }

        let mut order_parts = Vec::new();
        let mut order_params: Vec<Box<dyn rusqlite::ToSql>> = Vec::new();
        order_parts.push("CASE WHEN c.command LIKE ? ESCAPE '\\' THEN 0 ELSE 1 END".to_string());
        order_params.push(Box::new(format!("{}%", Self::like_escape(positive[0]))));
        if !cwd.is_empty() {
            order_parts.push("CASE WHEN c.cwd = ? THEN 0 ELSE 1 END".to_string());
            order_params.push(Box::new(cwd.to_string()));
        }
        if positive.len() > 1 {
            let sum = positive
                .iter()
                .map(|_| "INSTR(LOWER(c.command), ?)".to_string())
                .collect::<Vec<_>>()
                .join(" + ");
            order_parts.push(format!("({})", sum));
            for term in positive {
                order_params.push(Box::new(term.to_lowercase()));
            }
        }
        order_parts.push("LENGTH(c.command)".to_string());
        order_parts.push("c.id DESC".to_string());

        let sql = format!(
            "SELECT c.id, c.command, c.cwd, c.timestamp, c.exit_code, c.duration_ms, c.git_branch \
             FROM commands c WHERE c.id IN ( \
                 {} \
             ) ORDER BY {} LIMIT ?",
            candidates,
            order_parts.join(", ")
        );
        params.extend(order_params);
        params.push(Box::new(limit));
        let result = (|| -> rusqlite::Result<Vec<Vec<Value>>> {
            let mut stmt = conn.prepare(&sql)?;
            let iter = stmt.query_map(rusqlite::params_from_iter(params), Self::map_row_7)?;
            iter.collect()
        })();
        result.ok()
    }

    fn search_result(result: rusqlite::Result<Vec<Vec<Value>>>) -> Vec<Vec<Value>> {
        result.unwrap_or_else(|error| {
            crate::logging::Logger::log(
                "WARNING",
                "history",
                "history search failed",
                Some(&error.to_string()),
            );
            Vec::new()
        })
    }

    fn map_row_7(row: &rusqlite::Row) -> rusqlite::Result<Vec<Value>> {
        Ok(vec![
            Value::Number(serde_json::Number::from(row.get::<_, i64>(0)?)),
            Value::String(row.get::<_, String>(1)?),
            Value::String(row.get::<_, Option<String>>(2)?.unwrap_or_default()),
            Value::String(row.get::<_, String>(3)?),
            row.get::<_, Option<i64>>(4)?
                .map_or(Value::Null, |value| Value::Number(value.into())),
            row.get::<_, Option<i64>>(5)?
                .map_or(Value::Null, |value| Value::Number(value.into())),
            row.get::<_, Option<String>>(6)?
                .map_or(Value::Null, Value::String),
        ])
    }

    pub fn sql_search(&self, sql: &str) -> Result<Vec<Vec<Value>>, String> {
        let sql_stripped = sql.trim();
        if !is_read_only_sql(sql_stripped) {
            return Err("Only SELECT and EXPLAIN queries are supported".to_string());
        }
        let path = history_db_path();
        let mut conn = Connection::open_with_flags(
            &path,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_URI,
        )
        .map_err(|e| e.to_string())?;
        sql_search_on(&mut conn, sql_stripped)
    }

    /// Keep at most TRIM_MAX_ROWS commands. Runs on the worker's own
    /// connection, so it cannot race other writes or hit busy timeouts.
    fn trim(&self) {
        let Ok(conn) = self.conn.lock() else {
            return;
        };
        // Cheap upper bound first: ids are monotonic, so if the id span fits
        // there is nothing to trim and no index scan is needed.
        let span: i64 = conn
            .query_row(
                "SELECT COALESCE(MAX(id) - MIN(id) + 1, 0) FROM commands",
                [],
                |r| r.get(0),
            )
            .unwrap_or(0);
        if span <= TRIM_MAX_ROWS {
            return;
        }
        let cutoff: Option<i64> = conn
            .query_row(
                "SELECT id FROM commands ORDER BY id DESC LIMIT 1 OFFSET ?1",
                params![TRIM_MAX_ROWS],
                |r| r.get(0),
            )
            .ok();
        if let Some(cutoff) = cutoff {
            if let Err(error) = conn.execute("DELETE FROM commands WHERE id <= ?1", params![cutoff])
            {
                crate::logging::Logger::log(
                    "WARNING",
                    "history",
                    "could not trim history",
                    Some(&error.to_string()),
                );
            }
            // Every command whose newest row was trimmed has no row left.
            if let Err(error) = conn.execute(
                "DELETE FROM command_stats WHERE last_id <= ?1",
                params![cutoff],
            ) {
                crate::logging::Logger::log(
                    "WARNING",
                    "history",
                    "could not trim command stats",
                    Some(&error.to_string()),
                );
            }
        }
    }

    /// Delete all history. Commands can contain secrets, so freed pages are
    /// zeroed, the FTS index is emptied and the WAL is truncated rather than
    /// leaving the old text recoverable from the database files.
    pub fn clear(&self) {
        let Ok(conn) = self.conn.lock() else {
            crate::logging::log_warning("history database lock is unavailable");
            return;
        };
        let has_fts = Self::has_fts(&conn);
        let mut sql = String::from("PRAGMA secure_delete = ON; DELETE FROM commands;");
        if has_fts {
            sql.push_str(" INSERT INTO commands_fts(commands_fts) VALUES ('delete-all');");
        }
        sql.push_str(" DELETE FROM command_stats;");
        sql.push_str(" PRAGMA secure_delete = OFF; PRAGMA wal_checkpoint(TRUNCATE);");
        if let Err(error) = conn.execute_batch(&sql) {
            crate::logging::Logger::log(
                "WARNING",
                "history",
                "could not clear history",
                Some(&error.to_string()),
            );
        }
    }

    /// Periodic, non-destructive upkeep. It only refreshes derived state: the
    /// compact `command_stats` index, FTS segments, planner statistics and the
    /// WAL. No row of `commands` is ever deleted here (that is the explicit
    /// `/history optimize`), so maintenance can run unattended.
    fn maintain(&self) {
        let Ok(conn) = self.conn.lock() else {
            crate::logging::log_warning("history database lock is unavailable");
            return;
        };

        // Repair the derived index after a crash or a manual edit. Both
        // statements are no-ops when the index is already consistent.
        let repaired = conn
            .execute_batch(
                "DELETE FROM command_stats WHERE last_id NOT IN (SELECT id FROM commands);
                 INSERT OR IGNORE INTO command_stats(command, last_id)
                     SELECT command, MAX(id) FROM commands GROUP BY command;",
            )
            .map(|_| ())
            .map_err(|error| error.to_string());

        // Merge FTS5 b-tree segments: without this, thousands of small
        // segments accumulate and every search has to visit all of them.
        let fts = if Self::has_fts(&conn) {
            conn.execute(
                "INSERT INTO commands_fts(commands_fts) VALUES ('optimize')",
                [],
            )
            .map(|_| ())
            .map_err(|error| error.to_string())
        } else {
            Ok(())
        };

        // Refresh planner statistics and truncate the WAL left by a previous
        // session (it can grow to tens of MB otherwise).
        let vacuum = conn
            .execute_batch("PRAGMA optimize; PRAGMA wal_checkpoint(TRUNCATE);")
            .map(|_| ())
            .map_err(|error| error.to_string());

        match (repaired, fts, vacuum) {
            (Ok(()), Ok(()), Ok(())) => {
                crate::logging::Logger::info("history", "maintenance completed")
            }
            (r, f, v) => crate::logging::Logger::log(
                "WARNING",
                "history",
                "history maintenance failed",
                Some(&format!("{r:?} {f:?} {v:?}")),
            ),
        }
    }

    fn has_fts(conn: &Connection) -> bool {
        conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'commands_fts')",
            [],
            |row| row.get(0),
        )
        .unwrap_or(false)
    }

    pub fn optimize(&self) -> Result<BTreeMap<String, Value>, String> {
        let db_path = history_db_path();
        let mut stats = BTreeMap::new();
        // Runs on the worker, on the same connection as every other history
        // operation, so maintenance cannot race inserts or block the UI.
        let mut conn = self
            .conn
            .lock()
            .map_err(|_| "history database lock is unavailable".to_string())?;
        let rows_before = conn
            .query_row("SELECT COUNT(*) FROM commands", [], |r| r.get::<_, i64>(0))
            .map_err(|error| error.to_string())?;
        let size_before = std::fs::metadata(&db_path)
            .map(|m| m.len() as i64)
            .unwrap_or(0);

        {
            let tx = conn.transaction().map_err(|error| error.to_string())?;
            Self::remove_duplicates(&tx).map_err(|error| error.to_string())?;
            tx.commit().map_err(|error| error.to_string())?;
        }
        // Duplicate removal can drop the row a command's stats point at.
        conn.execute_batch(
            "DELETE FROM command_stats;
             INSERT INTO command_stats(command, last_id)
                 SELECT command, MAX(id) FROM commands GROUP BY command;",
        )
        .map_err(|error| error.to_string())?;
        conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")
            .map_err(|error| error.to_string())?;
        conn.execute_batch("ANALYZE; VACUUM;")
            .map_err(|error| error.to_string())?;
        if let Ok(mut inserts_since_trim) = self.inserts_since_trim.lock() {
            *inserts_since_trim = 0;
        }

        let rows_after = conn
            .query_row("SELECT COUNT(*) FROM commands", [], |r| r.get::<_, i64>(0))
            .map_err(|error| error.to_string())?;
        let size_after = std::fs::metadata(&db_path)
            .map(|m| m.len() as i64)
            .unwrap_or(0);

        stats.insert("rows_before".into(), json!(rows_before));
        stats.insert("rows_after".into(), json!(rows_after));
        stats.insert("duplicates_removed".into(), json!(rows_before - rows_after));
        stats.insert("size_before".into(), json!(size_before));
        stats.insert("size_after".into(), json!(size_after));
        Ok(stats)
    }

    fn remove_duplicates(conn: &rusqlite::Transaction<'_>) -> rusqlite::Result<usize> {
        // Also drop rows that are not shell commands (multi-line program output
        // or >4 KB text). Their FTS delete re-tokenizes the text, which is why
        // this happens during the explicit /history optimize, not at startup.
        conn.execute(
            "DELETE FROM commands
             WHERE instr(command, char(10)) > 0 OR instr(command, char(13)) > 0
                OR length(command) > 4096
                OR id NOT IN (SELECT MAX(id) FROM commands GROUP BY command, cwd)",
            [],
        )
    }
}

/// Run a read-only `:SQL` query on `conn` under the authorizer, deadline,
/// row and single-cell caps. Split out of `HistoryManager::sql_search` so
/// tests can drive it against a disposable connection.
fn sql_search_on(conn: &mut Connection, sql: &str) -> Result<Vec<Vec<Value>>, String> {
    conn.authorizer(Some(|context: AuthContext<'_>| match context.action {
        AuthAction::Function { function_name } => {
            // Deny by name as hardening on top of the cell cap below: these
            // manufacture arbitrarily large single cells in one VM step,
            // before the progress handler can ever fire.
            if function_name.eq_ignore_ascii_case("randomblob")
                || function_name.eq_ignore_ascii_case("zeroblob")
            {
                Authorization::Deny
            } else {
                Authorization::Allow
            }
        }
        AuthAction::Select | AuthAction::Read { .. } => Authorization::Allow,
        _ => Authorization::Deny,
    }))
    .map_err(|e| e.to_string())?;
    let deadline = Instant::now() + Duration::from_secs(2);
    conn.progress_handler(10_000, Some(move || Instant::now() >= deadline))
        .map_err(|e| e.to_string())?;
    let mut stmt = conn.prepare(sql).map_err(|e| e.to_string())?;
    let col_count = stmt.column_count();
    let mut rows = Vec::new();
    {
        let mut query = stmt.query([]).map_err(|e| e.to_string())?;
        while let Some(row) = query.next().map_err(|e| e.to_string())? {
            let mut values = Vec::new();
            for i in 0..col_count {
                let cell = row.get_ref(i).map_err(|e| e.to_string())?;
                let cell_len = match cell {
                    rusqlite::types::ValueRef::Text(bytes)
                    | rusqlite::types::ValueRef::Blob(bytes) => bytes.len(),
                    _ => 0,
                };
                if cell_len > MAX_SQL_CELL_BYTES {
                    return Err(format!(
                        "query result cell exceeds {MAX_SQL_CELL_BYTES} bytes"
                    ));
                }
                let v =
                    rusqlite::types::Value::try_from(cell).unwrap_or(rusqlite::types::Value::Null);
                values.push(rusqlite_value_to_json(v));
            }
            rows.push(values);
            if rows.len() >= 1000 {
                break;
            }
        }
    }
    Ok(rows)
}

fn is_read_only_sql(sql: &str) -> bool {
    let upper = sql.trim().to_uppercase();
    upper.starts_with("SELECT") || upper.starts_with("EXPLAIN")
}

fn rusqlite_value_to_json(v: rusqlite::types::Value) -> Value {
    match v {
        rusqlite::types::Value::Null => Value::Null,
        rusqlite::types::Value::Integer(i) => json!(i),
        rusqlite::types::Value::Real(f) => json!(f),
        rusqlite::types::Value::Text(s) => Value::String(s),
        rusqlite::types::Value::Blob(b) => Value::String(format!("{:?}", b)),
    }
}

#[cfg(test)]
mod tests {
    use super::{
        is_read_only_sql, read_git_branch, sql_search_on, HistoryManager, MAX_COMMAND_CHARS,
        MAX_SQL_CELL_BYTES,
    };
    use rusqlite::Connection;
    use std::fs;
    use std::sync::Mutex;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_dir() -> std::path::PathBuf {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("oxterm-git-{}-{unique}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn reads_branch_from_git_head_without_running_git() {
        let root = temp_dir();
        fs::create_dir_all(root.join(".git")).unwrap();
        fs::write(root.join(".git/HEAD"), "ref: refs/heads/feature/x\n").unwrap();
        let nested = root.join("src/deep");
        fs::create_dir_all(&nested).unwrap();
        assert_eq!(read_git_branch(&nested).as_deref(), Some("feature/x"));

        fs::write(
            root.join(".git/HEAD"),
            "0123456789012345678901234567890123456789\n",
        )
        .unwrap();
        assert_eq!(read_git_branch(&root), None);

        fs::remove_dir_all(root.join(".git")).unwrap();
        fs::write(root.join("HEAD"), "ref: refs/heads/bare\n").unwrap();
        fs::create_dir_all(root.join("objects")).unwrap();
        assert_eq!(read_git_branch(&root).as_deref(), Some("bare"));
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn follows_gitdir_files_for_worktrees() {
        let root = temp_dir();
        let git_dir = root.join("real-git");
        fs::create_dir_all(&git_dir).unwrap();
        fs::write(git_dir.join("HEAD"), "ref: refs/heads/worktree-branch\n").unwrap();
        let worktree = root.join("worktree");
        fs::create_dir_all(&worktree).unwrap();
        fs::write(
            worktree.join(".git"),
            format!("gitdir: {}\n", git_dir.display()),
        )
        .unwrap();
        assert_eq!(
            read_git_branch(&worktree).as_deref(),
            Some("worktree-branch")
        );

        fs::write(worktree.join(".git"), "gitdir: ../real-git\n").unwrap();
        assert_eq!(
            read_git_branch(&worktree).as_deref(),
            Some("worktree-branch")
        );
        fs::remove_dir_all(&root).unwrap();
    }

    fn test_history() -> HistoryManager {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE commands (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                command TEXT NOT NULL,
                cwd TEXT,
                exit_code INTEGER,
                timestamp TEXT NOT NULL,
                duration_ms INTEGER,
                git_branch TEXT
            );",
        )
        .unwrap();
        HistoryManager::initialize_fts(&conn).unwrap();
        HistoryManager::initialize_command_stats(&conn).unwrap();
        HistoryManager {
            conn: Mutex::new(conn),
            inserts_since_trim: Mutex::new(0),
        }
    }

    #[test]
    fn sql_filter_accepts_only_select_and_explain() {
        assert!(is_read_only_sql("SELECT * FROM commands"));
        assert!(is_read_only_sql("EXPLAIN SELECT 1"));
        assert!(!is_read_only_sql("PRAGMA table_info(commands)"));
        assert!(!is_read_only_sql("DELETE FROM commands"));
    }

    #[test]
    fn sql_search_rejects_oversized_cells_and_blob_factories() {
        let mut conn = Connection::open_in_memory().unwrap();

        // Normal queries keep their previous shape, blobs included.
        let rows = sql_search_on(&mut conn, "SELECT 1, 'hi', x'0102', NULL").unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0][0].as_i64(), Some(1));
        assert_eq!(rows[0][1].as_str(), Some("hi"));
        assert_eq!(rows[0][2].as_str(), Some("[1, 2]"));
        assert!(rows[0][3].is_null());

        // Blob factories are denied by the authorizer before any cell exists.
        assert!(sql_search_on(&mut conn, "SELECT randomblob(2000000)").is_err());
        assert!(sql_search_on(&mut conn, "SELECT zeroblob(2000000)").is_err());

        // A >1 MiB cell built without those functions hits the cell cap,
        // measured on the borrowed cell before it is copied out.
        let oversized = format!("SELECT printf('%{}s', '')", MAX_SQL_CELL_BYTES + 1);
        let err = sql_search_on(&mut conn, &oversized).unwrap_err();
        assert!(err.contains("exceeds"), "{err}");
    }

    #[test]
    fn search_matches_every_positive_term() {
        let history = test_history();
        history.add("ssh andres@example.test", "/workspace", 0);
        history.add("ssh other@example.test", "/workspace", 0);

        let commands: Vec<_> = history
            .search("ssh andres", 50, "/workspace")
            .into_iter()
            .map(|row| row[1].as_str().unwrap().to_string())
            .collect();

        assert_eq!(commands, ["ssh andres@example.test"]);
    }

    #[test]
    fn default_view_shows_the_latest_row_per_command() {
        let history = test_history();
        history.add("git status", "/workspace/a", 0);
        history.add("cargo build", "/workspace", 0);
        history.add("git status", "/workspace/b", 1);

        let rows = history.search("", 50, "");
        let commands: Vec<_> = rows
            .iter()
            .map(|row| row[1].as_str().unwrap().to_string())
            .collect();
        assert_eq!(commands, ["git status", "cargo build"]);
        assert_eq!(rows[0][2].as_str(), Some("/workspace/b"));
        assert_eq!(rows[0][4].as_i64(), Some(1));

        // A command from the current directory sorts before the others.
        let preferred = history.search("", 50, "/workspace");
        assert_eq!(preferred[0][1].as_str(), Some("cargo build"));
    }

    #[test]
    fn command_stats_are_rebuilt_for_an_existing_history() {
        let history = test_history();
        history.add("git status", "/workspace", 0);
        history.add("cargo build", "/workspace", 0);
        {
            let conn = history.conn.lock().unwrap();
            conn.execute_batch("DROP TABLE command_stats;").unwrap();
            HistoryManager::initialize_command_stats(&conn).unwrap();
            let rows: i64 = conn
                .query_row("SELECT COUNT(*) FROM command_stats", [], |row| row.get(0))
                .unwrap();
            assert_eq!(rows, 2);
        }
        assert_eq!(history.search("", 10, "").len(), 2);
    }

    #[test]
    fn search_preserves_compact_single_term_matching() {
        let history = test_history();
        history.add("git status", "/workspace", 0);
        history.add("git stash", "/workspace", 0);

        let commands: Vec<_> = history
            .search("gitstatus", 50, "/workspace")
            .into_iter()
            .map(|row| row[1].as_str().unwrap().to_string())
            .collect();

        assert_eq!(commands, ["git status"]);
    }

    #[test]
    fn fts_index_tracks_history_deletes() {
        let history = test_history();
        history.add("kubectl get pods", "/workspace", 0);
        assert_eq!(history.search("kubectl", 50, "/workspace").len(), 1);

        history.clear();

        assert!(history.search("kubectl", 50, "/workspace").is_empty());
    }

    #[test]
    fn deduplicate_keeps_the_latest_command_per_directory() {
        let history = test_history();
        history.add("git status", "/workspace/a", 0);
        history.add("git status", "/workspace/b", 0);
        history.add("git status", "/workspace/a", 0);

        let mut conn = history.conn.lock().unwrap();
        let tx = conn.transaction().unwrap();
        assert_eq!(HistoryManager::remove_duplicates(&tx).unwrap(), 1);
        tx.commit().unwrap();

        let rows: i64 = conn
            .query_row("SELECT COUNT(*) FROM commands", [], |row| row.get(0))
            .unwrap();
        assert_eq!(rows, 2);
    }

    fn count(history: &HistoryManager) -> i64 {
        history
            .conn
            .lock()
            .unwrap()
            .query_row("SELECT COUNT(*) FROM commands", [], |row| row.get(0))
            .unwrap()
    }

    #[test]
    fn add_many_imports_in_one_transaction() {
        let history = test_history();
        let commands: Vec<String> = (0..500).map(|i| format!("echo {}", i)).collect();
        assert_eq!(history.add_many(&commands, "/w", 0), 500);
        assert_eq!(count(&history), 500);
    }

    #[test]
    fn clear_removes_commands_and_fts_rows() {
        let history = test_history();
        history.add("export TOKEN=secret", "/w", 0);
        history.clear();
        assert_eq!(count(&history), 0);
        assert!(history.search("secret", 10, "/w").is_empty());
    }

    /// Ctrl+R must see a command immediately after it was recorded, both in
    /// the default list and when the user types a term.
    #[test]
    fn a_newly_recorded_command_is_searchable() {
        let history = test_history();
        history.add("oxterm_probe_needle", "/workspace", 0);

        let recent: Vec<_> = history
            .search("", 50, "/workspace")
            .into_iter()
            .map(|row| row[1].as_str().unwrap().to_string())
            .collect();
        assert!(recent.contains(&"oxterm_probe_needle".to_string()));

        let found: Vec<_> = history
            .search("oxterm_probe_needle", 50, "/workspace")
            .into_iter()
            .map(|row| row[1].as_str().unwrap().to_string())
            .collect();
        assert_eq!(found, ["oxterm_probe_needle"]);
    }

    /// Program output imported by accident must neither be stored nor drown
    /// search results: a shell command is a single, reasonably short line.
    #[test]
    fn program_output_is_not_a_command() {
        let history = test_history();
        let junk = "oxterm_junk_marker\n".to_string() + &"log line ".repeat(1000);
        assert_eq!(history.add(&junk, "/w", 0), 0);
        assert_eq!(count(&history), 0);

        history.add("echo ok", "/w", 0);
        assert!(history.search("oxterm_junk_marker", 50, "/w").is_empty());

        let oversized = "x".repeat(MAX_COMMAND_CHARS + 1);
        assert_eq!(history.add(&oversized, "/w", 0), 0);
        assert_eq!(count(&history), 1);
    }

    /// The worker opens a real file at startup; a migration error there would
    /// silently fall back to an in-memory database and lose all history.
    #[test]
    fn a_disk_database_initializes_and_is_searchable() {
        let dir = temp_dir();
        let path = dir.join("history.db");
        let conn = HistoryManager::open_and_initialize(&path).expect("initialize on-disk db");
        let manager = HistoryManager {
            conn: Mutex::new(conn),
            inserts_since_trim: Mutex::new(0),
        };
        assert!(path.exists());
        assert!(manager.add("git rebase", "/w", 0) > 0);
        assert_eq!(manager.search("git rebase", 10, "/w").len(), 1);
        drop(manager);
        fs::remove_dir_all(dir).unwrap();
    }

    /// Automatic maintenance must never delete a command, and must repair the
    /// derived compact index after a crash left it stale or dangling.
    #[test]
    fn maintenance_is_non_destructive_and_repairs_the_index() {
        let history = test_history();
        history.add("alpha command", "/w", 0);
        history.add("beta command", "/w", 0);
        let before = count(&history);

        {
            let conn = history.conn.lock().unwrap();
            conn.execute("DELETE FROM command_stats", []).unwrap();
            conn.execute(
                "INSERT INTO command_stats(command, last_id) VALUES ('ghost', 99999)",
                [],
            )
            .unwrap();
        }

        history.maintain();

        assert_eq!(count(&history), before, "maintenance deleted commands");
        let stats: i64 = history
            .conn
            .lock()
            .unwrap()
            .query_row("SELECT COUNT(*) FROM command_stats", [], |row| row.get(0))
            .unwrap();
        assert_eq!(stats, 2);
        assert_eq!(history.search("", 10, "/w").len(), 2);
        assert_eq!(history.search("alpha", 10, "/w").len(), 1);
    }
}
