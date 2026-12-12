use std::fs::{File, OpenOptions};
use std::io::{Read, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

/// Validates names used by Oxterm persistence.
pub fn validate_name(name: &str, kind: &str) -> Result<String, String> {
    let name = name.trim();
    if name.is_empty() || name == "." || name == ".." {
        return Err(format!("{} name cannot be empty", kind));
    }
    if name.chars().count() > 100 {
        return Err(format!("{} name is too long", kind));
    }
    for c in name.chars() {
        if c == '/' || c == '\\' || c == '\0' || (c as u32) < 32 {
            return Err(format!("{} name contains invalid characters", kind));
        }
    }
    let base = std::path::Path::new(name)
        .file_name()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_default();
    if base != name {
        return Err(format!("{} name must not contain a path", kind));
    }
    Ok(name.to_string())
}

/// Return a process-unique temporary path for an atomic persistence write.
pub fn temporary_path(dir: &Path, prefix: &str) -> PathBuf {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    dir.join(format!(".{}_{}_{}", prefix, std::process::id(), n))
}

/// Create a private temporary file without following a pre-existing symlink.
/// Retry on a name collision so the predictable process-local counter cannot
/// be used to force a write failure or redirect the write target.
pub fn write_private_temp(dir: &Path, prefix: &str, contents: &[u8]) -> std::io::Result<PathBuf> {
    for _ in 0..32 {
        let path = temporary_path(dir, prefix);
        let mut file = match OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(&path)
        {
            Ok(file) => file,
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        };
        if let Err(e) = file.write_all(contents).and_then(|_| file.sync_all()) {
            let _ = std::fs::remove_file(&path);
            return Err(e);
        }
        return Ok(path);
    }
    Err(std::io::Error::new(
        std::io::ErrorKind::AlreadyExists,
        "could not allocate a unique temporary file",
    ))
}

/// Atomically replace `path` with `contents`: write a private (0600) temp
/// file in the same directory, fsync it, rename it over the target and fsync
/// the directory so the new entry survives a crash.
pub fn atomic_write(path: &Path, contents: &[u8]) -> std::io::Result<()> {
    let dir = path.parent().unwrap_or_else(|| Path::new("."));
    let prefix = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "tmp".to_string());
    let tmp = write_private_temp(dir, &prefix, contents)?;
    if let Err(e) = std::fs::rename(&tmp, path) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    sync_parent_directory(path)
}

/// Read `path` into memory, refusing files larger than `max_bytes`.
///
/// The file is read through `take(max_bytes + 1)`, so at most `max_bytes + 1`
/// bytes are ever held: checking `metadata().len()` first would be a TOCTOU
/// race (the file could grow between the check and the read). A file of
/// exactly `max_bytes` bytes is accepted; anything larger is an
/// [`std::io::ErrorKind::InvalidData`] error. Callers pick `max_bytes` from
/// the largest file their format can legitimately produce (see the
/// `MAX_*_BYTES` constants at the call sites); `max_bytes` is expected to be
/// far below `u64::MAX`.
pub fn read_bounded(path: &Path, max_bytes: u64) -> std::io::Result<Vec<u8>> {
    let mut file = File::open(path)?;
    let mut buffer = Vec::new();
    (&mut file)
        .take(max_bytes.saturating_add(1))
        .read_to_end(&mut buffer)?;
    if buffer.len() as u64 > max_bytes {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("file is larger than {} bytes", max_bytes),
        ));
    }
    Ok(buffer)
}

/// [`read_bounded`] decoded as UTF-8. Invalid UTF-8 is an error, exactly as
/// with `read_to_string`: callers that used the strict read keep its
/// strictness, they are not silently switched to lossy decoding.
pub fn read_bounded_string(path: &Path, max_bytes: u64) -> std::io::Result<String> {
    let bytes = read_bounded(path, max_bytes)?;
    String::from_utf8(bytes)
        .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error))
}

/// Flush the directory entry created by an atomic rename.
pub fn sync_parent_directory(path: &Path) -> std::io::Result<()> {
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    File::open(parent)?.sync_all()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_names_like_python() {
        assert!(validate_name("work", "Profile").is_ok());
        assert!(validate_name("../work", "Profile").is_err());
        assert!(validate_name("", "Profile").is_err());
        assert!(validate_name("a\0b", "Profile").is_err());
    }

    #[test]
    fn temporary_paths_are_unique() {
        let dir = Path::new("/tmp");
        assert_ne!(
            temporary_path(dir, "settings"),
            temporary_path(dir, "settings")
        );
    }

    #[test]
    fn bounded_reads_accept_at_limit_and_reject_over_it() {
        let dir = std::env::temp_dir().join(format!(
            "oxterm-bounded-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let at_limit = dir.join("at-limit");
        let over_limit = dir.join("over-limit");
        std::fs::write(&at_limit, b"12345678").unwrap();
        std::fs::write(&over_limit, b"123456789").unwrap();

        assert_eq!(read_bounded(&at_limit, 8).unwrap(), b"12345678");
        assert_eq!(read_bounded_string(&at_limit, 8).unwrap(), "12345678");
        for read in [
            read_bounded(&over_limit, 8).map(|_| ()),
            read_bounded_string(&over_limit, 8).map(|_| ()),
        ] {
            let error = read.unwrap_err();
            assert_eq!(error.kind(), std::io::ErrorKind::InvalidData);
            assert!(error.to_string().contains("larger than 8 bytes"), "{error}");
        }

        // Invalid UTF-8: bytes are fine, the String variant stays strict.
        let invalid = dir.join("invalid-utf8");
        std::fs::write(&invalid, [0xff, 0xfe]).unwrap();
        assert_eq!(read_bounded(&invalid, 8).unwrap(), [0xff, 0xfe]);
        assert_eq!(
            read_bounded_string(&invalid, 8).unwrap_err().kind(),
            std::io::ErrorKind::InvalidData
        );

        // A missing file keeps its NotFound kind, which callers rely on.
        assert_eq!(
            read_bounded_string(&dir.join("missing"), 8)
                .unwrap_err()
                .kind(),
            std::io::ErrorKind::NotFound
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn syncs_existing_parent_directory() {
        let path = std::env::temp_dir().join("oxterm-persistence-test");
        assert!(sync_parent_directory(&path).is_ok());
    }
}
