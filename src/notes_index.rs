//! Full-text index for Markdown notes, backed by SQLite + FTS5.
//!
//! The index mirrors the approach used for command history: a small SQLite
//! database under the config directory with an external-content FTS5 table and
//! triggers keeping it in sync. Every operation runs on a worker thread and
//! reports back on the GTK main loop.

use std::path::PathBuf;
use std::time::Duration;

use rusqlite::{params, Connection};
use serde::{Deserialize, Serialize};

use crate::notes;
use crate::settings;

pub fn notes_db_path() -> PathBuf {
    settings::config_dir().join("notes.db")
}

/// Bump when `init_schema` changes. The DDL only runs once per database
/// instead of on every connection (there is one per note search).
/// v2 adds `note_file_state`, the per-file `(mtime, len)` fingerprints the
/// incremental refresh skips unchanged files with.
const SCHEMA_VERSION: i64 = 2;

/// Largest note file read into the index. A note past this is skipped (and
/// retried on the next refresh) instead of being read whole.
const MAX_NOTE_BYTES: usize = crate::headless::commands::MAX_STREAM_BYTES;

/// `(mtime_secs, mtime_nanos, len)` of one note file.
type Fingerprint = (i64, i64, i64);

fn fingerprint(path: &std::path::Path) -> Option<Fingerprint> {
    let metadata = std::fs::metadata(path).ok()?;
    let modified = metadata.modified().ok()?;
    let since_epoch = modified.duration_since(std::time::UNIX_EPOCH).ok()?;
    Some((
        since_epoch.as_secs() as i64,
        since_epoch.subsec_nanos() as i64,
        metadata.len() as i64,
    ))
}

/// One indexed note entry (a `## timestamp` section).
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct NoteEntry {
    pub note: String,
    pub timestamp: String,
    pub body: String,
    pub tags: String,
}

impl NoteEntry {
    pub fn snippet(&self) -> String {
        let text = self.body.trim();
        let first = text
            .lines()
            .find(|l| !l.trim().is_empty() && !l.trim_start().starts_with("<!--"))
            .unwrap_or("")
            .trim();
        let mut snippet = first.to_string();
        if snippet.chars().count() > 120 {
            snippet = snippet.chars().take(117).collect::<String>() + "...";
        }
        snippet
    }

    pub fn tag_list(&self) -> Vec<String> {
        self.tags
            .split_whitespace()
            .map(|s| s.to_string())
            .collect()
    }
}

/// Rebuild the whole index from the notes directory. Returns the number of
/// indexed entries.
pub fn refresh_async<F>(done: F)
where
    F: FnOnce(Result<usize, String>) + 'static,
{
    let done = crate::Sendable(done);
    std::thread::spawn(move || {
        let result = refresh();
        crate::run_on_main(move || {
            let done = done;
            (done.0)(result)
        });
    });
}

fn refresh() -> Result<usize, String> {
    let conn = open()?;
    refresh_with(&conn, &notes::resolve_notes_dir())
}

/// Bring the index in step with `dir`, touching only what changed: a file
/// whose `(mtime, len)` fingerprint matches `note_file_state` keeps its rows
/// (no re-read, no re-parse, no delete/insert), a changed or new file is
/// re-read (capped) and its rows replaced, and a deleted file's rows and
/// state are removed. Everything applies in one transaction, so a failed
/// insert cannot leave a half-rebuilt index.
fn refresh_with(conn: &Connection, dir: &std::path::Path) -> Result<usize, String> {
    struct Scanned {
        name: String,
        path: PathBuf,
        fingerprint: Fingerprint,
    }
    let mut present: Vec<Scanned> = Vec::new();
    // A missing directory is an intentional empty set (all notes deleted),
    // but any other failure (e.g. `dir` is a file) must abort before the
    // transaction below can wipe the index on a guess.
    let read_dir = match std::fs::read_dir(dir) {
        Ok(read) => Some(read),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => {
            return Err(format!(
                "cannot read notes directory {}: {e}",
                dir.display()
            ))
        }
    };
    if let Some(read) = read_dir {
        for file in read.flatten() {
            let path = file.path();
            let is_md = path
                .extension()
                .and_then(|e| e.to_str())
                .map(|e| e.eq_ignore_ascii_case("md"))
                .unwrap_or(false);
            if !is_md || !path.is_file() {
                continue;
            }
            let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            let Some(fingerprint) = fingerprint(&path) else {
                continue;
            };
            present.push(Scanned {
                name: name.to_string(),
                path,
                fingerprint,
            });
        }
    }

    // What the index already knows, before any writes.
    let mut stored: std::collections::HashMap<String, Fingerprint> =
        std::collections::HashMap::new();
    {
        let mut stmt = conn
            .prepare("SELECT name, mtime_secs, mtime_nanos, len FROM note_file_state")
            .map_err(|e| e.to_string())?;
        let rows = stmt
            .query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    (
                        row.get::<_, i64>(1)?,
                        row.get::<_, i64>(2)?,
                        row.get::<_, i64>(3)?,
                    ),
                ))
            })
            .map_err(|e| e.to_string())?;
        for row in rows.flatten() {
            stored.insert(row.0, row.1);
        }
    }
    // Names known only via `note_entries` (no `note_file_state` row) still
    // count: on a v1 database upgraded to v2, `open` creates an empty state
    // table without backfilling it, so a note deleted before the first v2
    // refresh appears only here. Without this union its rows would never be
    // in the deleted set and would stay searchable forever.
    let mut known_names: std::collections::HashSet<String> = stored.keys().cloned().collect();
    {
        let mut stmt = conn
            .prepare("SELECT DISTINCT note FROM note_entries")
            .map_err(|e| e.to_string())?;
        let rows = stmt
            .query_map([], |row| row.get::<_, String>(0))
            .map_err(|e| e.to_string())?;
        for row in rows.flatten() {
            known_names.insert(row);
        }
    }

    // Read and parse only the changed/new files, outside the transaction.
    // A file that cannot be read (oversized, invalid UTF-8, vanished) loses
    // its rows and its state row, so the next refresh retries it instead of
    // skipping it forever.
    let mut changed: Vec<(String, Fingerprint, Vec<NoteEntry>)> = Vec::new();
    let mut unreadable: Vec<String> = Vec::new();
    for scanned in &present {
        if stored.get(&scanned.name) == Some(&scanned.fingerprint) {
            continue;
        }
        let content = std::fs::File::open(&scanned.path).ok().and_then(|file| {
            crate::headless::commands::read_capped_string(file, MAX_NOTE_BYTES).ok()
        });
        match content {
            Some(content) => changed.push((
                scanned.name.clone(),
                scanned.fingerprint,
                parse_entries(&scanned.name, &content),
            )),
            None => unreadable.push(scanned.name.clone()),
        }
    }
    let present_names: std::collections::HashSet<&str> = present
        .iter()
        .map(|scanned| scanned.name.as_str())
        .collect();
    // Present (including unreadable, handled separately below) names keep
    // their rows; everything else known to the index is deleted.
    let deleted: Vec<String> = known_names
        .into_iter()
        .filter(|name| !present_names.contains(name.as_str()))
        .collect();

    let tx = conn.unchecked_transaction().map_err(|e| e.to_string())?;
    {
        let mut drop_note = tx
            .prepare_cached("DELETE FROM note_entries WHERE note = ?1")
            .map_err(|e| e.to_string())?;
        let mut drop_state = tx
            .prepare_cached("DELETE FROM note_file_state WHERE name = ?1")
            .map_err(|e| e.to_string())?;
        for name in deleted.iter().chain(&unreadable) {
            drop_note
                .execute(params![name])
                .map_err(|e| e.to_string())?;
            drop_state
                .execute(params![name])
                .map_err(|e| e.to_string())?;
        }
        drop(drop_note);
        drop(drop_state);

        let mut replace_note = tx
            .prepare_cached("DELETE FROM note_entries WHERE note = ?1")
            .map_err(|e| e.to_string())?;
        let mut insert_entry = tx
            .prepare_cached(
                "INSERT INTO note_entries (note, timestamp, body, tags) VALUES (?1, ?2, ?3, ?4)",
            )
            .map_err(|e| e.to_string())?;
        let mut save_state = tx
            .prepare_cached(
                "INSERT OR REPLACE INTO note_file_state (name, mtime_secs, mtime_nanos, len) \
                 VALUES (?1, ?2, ?3, ?4)",
            )
            .map_err(|e| e.to_string())?;
        for (name, fingerprint, entries) in &changed {
            replace_note
                .execute(params![name])
                .map_err(|e| e.to_string())?;
            // Streamed straight into the transaction, one row at a time.
            for entry in entries {
                insert_entry
                    .execute(params![entry.note, entry.timestamp, entry.body, entry.tags])
                    .map_err(|e| e.to_string())?;
            }
            save_state
                .execute(params![name, fingerprint.0, fingerprint.1, fingerprint.2])
                .map_err(|e| e.to_string())?;
        }
    }
    tx.commit().map_err(|e| e.to_string())?;
    conn.query_row("SELECT COUNT(*) FROM note_entries", [], |row| {
        row.get::<_, i64>(0).map(|n| n as usize)
    })
    .map_err(|e| e.to_string())
}

/// Full-text search across all notes. `tag`, when non-empty, restricts results
/// to entries carrying that tag.
pub fn search_async<F>(query: String, tag: String, limit: i64, done: F)
where
    F: FnOnce(Result<Vec<NoteEntry>, String>) + 'static,
{
    let done = crate::Sendable(done);
    std::thread::spawn(move || {
        let result = search(&query, &tag, limit);
        crate::run_on_main(move || {
            let done = done;
            (done.0)(result)
        });
    });
}

fn search(query: &str, tag: &str, limit: i64) -> Result<Vec<NoteEntry>, String> {
    let conn = open()?;
    let terms: Vec<String> = query.split_whitespace().map(|t| t.to_string()).collect();
    let tag_filter = tag.trim();
    let mut rows: Vec<NoteEntry> = Vec::new();

    if !terms.is_empty() {
        // Trigram FTS supports substring matches; quote each term to avoid FTS
        // syntax errors from punctuation.
        let fts: String = terms
            .iter()
            .map(|t| format!("\"{}\"", t.replace('"', "\"\"")))
            .collect::<Vec<_>>()
            .join(" AND ");
        rows = run_fts(&conn, &fts, tag_filter, limit).unwrap_or_default();
    }
    if rows.is_empty() {
        rows = run_like(&conn, &terms, tag_filter, limit)?;
    }
    Ok(rows)
}

fn run_fts(conn: &Connection, fts: &str, tag: &str, limit: i64) -> Result<Vec<NoteEntry>, String> {
    let tag_clause = if tag.is_empty() {
        "".to_string()
    } else {
        format!("AND e.tags LIKE '% {} %' ESCAPE '\\'", escape_like(tag))
    };
    let sql = format!(
        "SELECT e.note, e.timestamp, e.body, e.tags \
         FROM note_entries e JOIN note_entries_fts f ON f.rowid = e.id \
         WHERE f.note_entries_fts MATCH ?1 {tag_clause} \
         ORDER BY e.id DESC LIMIT ?2"
    );
    let mut stmt = conn.prepare(&sql).map_err(|e| e.to_string())?;
    let iter = stmt
        .query_map(params![fts, limit], map_entry)
        .map_err(|e| e.to_string())?;
    iter.collect::<rusqlite::Result<Vec<_>>>()
        .map_err(|e| e.to_string())
}

fn run_like(
    conn: &Connection,
    terms: &[String],
    tag: &str,
    limit: i64,
) -> Result<Vec<NoteEntry>, String> {
    let mut where_parts: Vec<String> = Vec::new();
    let mut args: Vec<Box<dyn rusqlite::ToSql>> = Vec::new();
    for term in terms {
        where_parts.push("e.body LIKE ? ESCAPE '\\'".to_string());
        args.push(Box::new(format!("%{}%", escape_like(term))));
    }
    if !tag.is_empty() {
        where_parts.push("e.tags LIKE ? ESCAPE '\\'".to_string());
        args.push(Box::new(format!("% {} %", escape_like(tag))));
    }
    let where_sql = if where_parts.is_empty() {
        "1".to_string()
    } else {
        where_parts.join(" AND ")
    };
    let sql = format!(
        "SELECT e.note, e.timestamp, e.body, e.tags FROM note_entries e \
         WHERE {where_sql} ORDER BY e.id DESC LIMIT ?"
    );
    args.push(Box::new(limit));
    let mut stmt = conn.prepare(&sql).map_err(|e| e.to_string())?;
    let iter = stmt
        .query_map(rusqlite::params_from_iter(args), map_entry)
        .map_err(|e| e.to_string())?;
    iter.collect::<rusqlite::Result<Vec<_>>>()
        .map_err(|e| e.to_string())
}

/// List the distinct tags present in the index.
pub fn tags_async<F>(done: F)
where
    F: FnOnce(Result<Vec<String>, String>) + 'static,
{
    let done = crate::Sendable(done);
    std::thread::spawn(move || {
        let result = (|| -> Result<Vec<String>, String> {
            let conn = open()?;
            let mut stmt = conn
                .prepare("SELECT tags FROM note_entries")
                .map_err(|e| e.to_string())?;
            let rows = stmt
                .query_map([], |row| row.get::<_, String>(0))
                .map_err(|e| e.to_string())?;
            let mut tags = std::collections::BTreeSet::new();
            for value in rows.flatten() {
                for tag in value.split_whitespace() {
                    tags.insert(tag.to_string());
                }
            }
            Ok(tags.into_iter().collect())
        })();
        crate::run_on_main(move || {
            let done = done;
            (done.0)(result)
        });
    });
}

fn map_entry(row: &rusqlite::Row<'_>) -> rusqlite::Result<NoteEntry> {
    Ok(NoteEntry {
        note: row.get(0)?,
        timestamp: row.get(1)?,
        body: row.get(2)?,
        tags: row.get(3)?,
    })
}

fn escape_like(value: &str) -> String {
    value
        .replace('\\', "\\\\")
        .replace('%', "\\%")
        .replace('_', "\\_")
}

fn open() -> Result<Connection, String> {
    let dir = settings::config_dir();
    let _ = std::fs::create_dir_all(&dir);
    let conn = Connection::open(notes_db_path()).map_err(|e| e.to_string())?;
    conn.busy_timeout(Duration::from_secs(2))
        .map_err(|e| e.to_string())?;
    conn.pragma_update(None, "journal_mode", "WAL")
        .map_err(|e| e.to_string())?;
    conn.pragma_update(None, "synchronous", "NORMAL")
        .map_err(|e| e.to_string())?;
    let version: i64 = conn
        .pragma_query_value(None, "user_version", |row| row.get(0))
        .map_err(|e| e.to_string())?;
    if version < SCHEMA_VERSION {
        init_schema(&conn)?;
        conn.execute_batch(&format!("PRAGMA user_version = {SCHEMA_VERSION};"))
            .map_err(|e| e.to_string())?;
    }
    Ok(conn)
}

fn init_schema(conn: &Connection) -> Result<(), String> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS note_entries (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            note TEXT NOT NULL,
            timestamp TEXT NOT NULL,
            body TEXT NOT NULL,
            tags TEXT NOT NULL DEFAULT ''
        );
        CREATE INDEX IF NOT EXISTS idx_note_entries_note ON note_entries(note);
        CREATE TABLE IF NOT EXISTS note_file_state (
            name TEXT PRIMARY KEY,
            mtime_secs INTEGER NOT NULL,
            mtime_nanos INTEGER NOT NULL,
            len INTEGER NOT NULL
        );",
    )
    .map_err(|e| e.to_string())?;

    let exists: bool = conn
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'note_entries_fts')",
            [],
            |row| row.get(0),
        )
        .map_err(|e| e.to_string())?;
    if !exists {
        conn.execute_batch(
            "CREATE VIRTUAL TABLE note_entries_fts USING fts5(
                body, note, tags,
                content='note_entries',
                content_rowid='id',
                tokenize='trigram'
            );
            INSERT INTO note_entries_fts(note_entries_fts) VALUES ('rebuild');",
        )
        .map_err(|e| e.to_string())?;
    }
    conn.execute_batch(
        "CREATE TRIGGER IF NOT EXISTS note_entries_ai AFTER INSERT ON note_entries BEGIN
             INSERT INTO note_entries_fts(rowid, body, note, tags)
             VALUES (new.id, new.body, new.note, new.tags);
         END;
         CREATE TRIGGER IF NOT EXISTS note_entries_ad AFTER DELETE ON note_entries BEGIN
             INSERT INTO note_entries_fts(note_entries_fts, rowid, body, note, tags)
             VALUES ('delete', old.id, old.body, old.note, old.tags);
         END;
         CREATE TRIGGER IF NOT EXISTS note_entries_au AFTER UPDATE ON note_entries BEGIN
             INSERT INTO note_entries_fts(note_entries_fts, rowid, body, note, tags)
             VALUES ('delete', old.id, old.body, old.note, old.tags);
             INSERT INTO note_entries_fts(rowid, body, note, tags)
             VALUES (new.id, new.body, new.note, new.tags);
         END;",
    )
    .map_err(|e| e.to_string())?;
    Ok(())
}

/// Split the content of a note into entries and extract tags.
fn parse_entries(note: &str, content: &str) -> Vec<NoteEntry> {
    // Compiling a regex is not free and this runs for every Markdown file on
    // every refresh, so build it once.
    static TAG_RE: once_cell::sync::Lazy<regex::Regex> = once_cell::sync::Lazy::new(|| {
        regex::Regex::new(r"(?:^|\s)#([A-Za-z0-9][A-Za-z0-9_\-/]*)").unwrap()
    });
    let mut entries = Vec::new();
    let mut timestamp: Option<String> = None;
    let mut body = String::new();

    let mut flush = |timestamp: &mut Option<String>, body: &mut String| {
        if let Some(ts) = timestamp.take() {
            let tags: std::collections::BTreeSet<String> = TAG_RE
                .captures_iter(body)
                .filter_map(|c| c.get(1).map(|m| m.as_str().to_string()))
                .collect();
            let joined = if tags.is_empty() {
                String::new()
            } else {
                format!(" {} ", tags.into_iter().collect::<Vec<_>>().join(" "))
            };
            entries.push(NoteEntry {
                note: note.to_string(),
                timestamp: ts,
                body: body.trim_end().to_string(),
                tags: joined,
            });
        }
        body.clear();
    };

    for line in content.lines() {
        if let Some(rest) = line.strip_prefix("## ") {
            flush(&mut timestamp, &mut body);
            timestamp = Some(rest.trim().to_string());
        } else if timestamp.is_some() {
            body.push_str(line);
            body.push('\n');
        }
    }
    flush(&mut timestamp, &mut body);
    entries
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_entries_and_tags() {
        let content = "# Oxterm Notes\n\n\
            ## 2026-10-14 09:00:00\n\n\
            fixed the build #ci #rust\n\n\
            ## 2026-10-14 10:00:00\n\n\
            <!-- source: selection | cwd: /tmp -->\n\
            note without tags\n";
        let entries = parse_entries("notes.md", content);
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].timestamp, "2026-10-14 09:00:00");
        assert_eq!(entries[0].tag_list(), vec!["ci", "rust"]);
        assert!(entries[1].tags.trim().is_empty());
        assert!(entries[1].body.contains("note without tags"));
    }

    #[test]
    fn snippet_skips_context_comment() {
        let entry = NoteEntry {
            note: "n.md".into(),
            timestamp: "t".into(),
            body: "<!-- source: selection -->\nreal content here".into(),
            tags: String::new(),
        };
        assert_eq!(entry.snippet(), "real content here");
    }

    #[test]
    fn refresh_is_incremental_and_tracks_deletions() {
        let dir = std::env::temp_dir().join(format!(
            "oxterm-notes-index-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let conn = Connection::open_in_memory().unwrap();
        init_schema(&conn).unwrap();
        let write = |name: &str, body: &str| {
            std::fs::write(
                dir.join(name),
                format!("## 2026-10-14 09:00:00\n\n{body}\n"),
            )
            .unwrap();
        };
        write("a.md", "alpha staging");
        write("b.md", "beta content");

        assert_eq!(refresh_with(&conn, &dir).unwrap(), 2);
        // Second refresh: nothing changed, same total, rows intact.
        assert_eq!(refresh_with(&conn, &dir).unwrap(), 2);
        assert_eq!(
            run_like(&conn, &["staging".to_string()], "", 10)
                .unwrap()
                .len(),
            1
        );

        // Changed file (different length): its rows are replaced, the other
        // file's are left alone.
        write("a.md", "alpha production");
        assert_eq!(refresh_with(&conn, &dir).unwrap(), 2);
        assert!(run_like(&conn, &["staging".to_string()], "", 10)
            .unwrap()
            .is_empty());
        assert_eq!(
            run_like(&conn, &["production".to_string()], "", 10)
                .unwrap()
                .len(),
            1
        );
        assert_eq!(
            run_like(&conn, &["beta".to_string()], "", 10)
                .unwrap()
                .len(),
            1
        );

        // Deleted file: its rows go away with it.
        std::fs::remove_file(dir.join("b.md")).unwrap();
        assert_eq!(refresh_with(&conn, &dir).unwrap(), 1);
        assert!(run_like(&conn, &["beta".to_string()], "", 10)
            .unwrap()
            .is_empty());
        std::fs::remove_dir_all(dir).unwrap();
    }

    fn temp_notes_dir(label: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "oxterm-{label}-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn v1_rows_without_state_are_pruned_when_file_is_gone() {
        // Simulate a v1 database upgraded to v2: entries exist (and the FTS
        // shadow rebuilt from them) but `note_file_state` is empty, because
        // `open`/`init_schema` creates it without backfilling. The ghost
        // note was deleted before the first v2 refresh, so only the
        // `note_entries` union can put it in the deleted set.
        let dir = temp_notes_dir("notes-v1");
        std::fs::write(
            dir.join("present.md"),
            "## 2026-10-14 09:00:00\n\nfresh present content\n",
        )
        .unwrap();
        let conn = Connection::open_in_memory().unwrap();
        init_schema(&conn).unwrap();
        for (note, body) in [
            ("ghost.md", "ghost orphan content"),
            ("present.md", "stale present content"),
        ] {
            conn.execute(
                "INSERT INTO note_entries (note, timestamp, body, tags) VALUES (?1, ?2, ?3, ?4)",
                params![note, "t", body, ""],
            )
            .unwrap();
        }
        assert!(
            conn.query_row("SELECT COUNT(*) FROM note_file_state", [], |r| {
                r.get::<_, i64>(0)
            })
            .unwrap()
                == 0
        );

        assert_eq!(refresh_with(&conn, &dir).unwrap(), 1);
        assert!(run_like(&conn, &["ghost".to_string()], "", 10)
            .unwrap()
            .is_empty());
        assert!(run_like(&conn, &["stale".to_string()], "", 10)
            .unwrap()
            .is_empty());
        assert_eq!(
            run_like(&conn, &["fresh".to_string()], "", 10)
                .unwrap()
                .len(),
            1
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn read_dir_failure_other_than_not_found_keeps_index() {
        let dir = temp_notes_dir("notes-readfail");
        let conn = Connection::open_in_memory().unwrap();
        init_schema(&conn).unwrap();
        conn.execute(
            "INSERT INTO note_entries (note, timestamp, body, tags) VALUES (?1, ?2, ?3, ?4)",
            params!["a.md", "t", "kept content", ""],
        )
        .unwrap();

        // A file where a directory is expected: ENOTDIR is not NotFound, so
        // refresh must fail before touching the index instead of treating
        // the notes as all deleted.
        let file = dir.join("not-a-dir");
        std::fs::write(&file, "x").unwrap();
        assert!(refresh_with(&conn, &file).is_err());
        assert_eq!(
            conn.query_row("SELECT COUNT(*) FROM note_entries", [], |r| {
                r.get::<_, i64>(0)
            })
            .unwrap(),
            1
        );

        // A genuinely missing directory still means "no notes present".
        assert_eq!(refresh_with(&conn, &dir.join("missing")).unwrap(), 0);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn tag_filter_escapes_like_wildcards() {
        let conn = Connection::open_in_memory().unwrap();
        init_schema(&conn).unwrap();
        for (note, tags) in [("under.md", " a_b "), ("cross.md", " aXb ")] {
            conn.execute(
                "INSERT INTO note_entries (note, timestamp, body, tags) VALUES (?1, ?2, ?3, ?4)",
                params![note, "t", "deploy staging server", tags],
            )
            .unwrap();
        }
        // `_` in `a_b` is escaped, so it must not match `aXb` like a wildcard.
        let fts = run_fts(&conn, "\"deploy\"", "a_b", 10).unwrap();
        assert_eq!(fts.len(), 1);
        assert_eq!(fts[0].note, "under.md");
        let like = run_like(&conn, &["deploy".to_string()], "a_b", 10).unwrap();
        assert_eq!(like.len(), 1);
        assert_eq!(like[0].note, "under.md");
    }

    #[test]
    fn indexes_and_searches() {
        let conn = Connection::open_in_memory().unwrap();
        init_schema(&conn).unwrap();
        conn.execute(
            "INSERT INTO note_entries (note, timestamp, body, tags) VALUES (?1, ?2, ?3, ?4)",
            params!["a.md", "t1", "deploy staging server #ops", " ops "],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO note_entries (note, timestamp, body, tags) VALUES (?1, ?2, ?3, ?4)",
            params!["b.md", "t2", "unrelated text", ""],
        )
        .unwrap();

        let all = run_fts(&conn, "\"staging\"", "", 10).unwrap();
        assert_eq!(all.len(), 1);
        assert_eq!(all[0].note, "a.md");

        let tagged = run_fts(&conn, "\"deploy\"", "ops", 10).unwrap();
        assert_eq!(tagged.len(), 1);

        let excluded = run_fts(&conn, "\"deploy\"", "missing", 10).unwrap();
        assert!(excluded.is_empty());

        // LIKE fallback finds the same row.
        let like = run_like(&conn, &["staging".to_string()], "", 10).unwrap();
        assert_eq!(like.len(), 1);
    }
}
