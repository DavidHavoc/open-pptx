//! Per-file PDF cache.
//!
//! Converting a presentation with LibreOffice is the slow part of opening a
//! file, so open-pptx does it once and reuses the result. Each source `.pptx`
//! gets a cache key derived from its absolute path, modification time, and
//! size. The converted PDF is stored under a dedicated cache directory keyed by
//! that hash. On a later open, if a cached PDF for the key already exists and
//! is newer than the source, it is reused without invoking LibreOffice.

use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

/// Name of the subdirectory used under the system cache/temp directory.
const CACHE_SUBDIR: &str = "open-pptx";

/// Identifying metadata for a source file used to build its cache key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CacheKey {
    abs_path: PathBuf,
    mtime_nanos: u128,
    size: u64,
}

impl CacheKey {
    /// Build a cache key from a source `.pptx` path by reading its metadata.
    pub fn from_path(path: &Path) -> std::io::Result<Self> {
        let abs_path = std::fs::canonicalize(path)?;
        let meta = std::fs::metadata(&abs_path)?;
        let mtime_nanos = meta
            .modified()
            .ok()
            .and_then(|m| m.duration_since(SystemTime::UNIX_EPOCH).ok())
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        Ok(CacheKey {
            abs_path,
            mtime_nanos,
            size: meta.len(),
        })
    }

    /// Stable hex hash of the key, suitable as a filesystem name component.
    pub fn hash_hex(&self) -> String {
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        self.abs_path.hash(&mut hasher);
        self.mtime_nanos.hash(&mut hasher);
        self.size.hash(&mut hasher);
        format!("{:016x}", hasher.finish())
    }
}

/// Root directory where converted PDFs and conversion profiles are stored.
///
/// Uses `$XDG_CACHE_HOME` or `$HOME/Library/Caches` when available, falling
/// back to the system temp directory.
pub fn cache_root() -> PathBuf {
    if let Some(xdg) = std::env::var_os("XDG_CACHE_HOME") {
        if !xdg.is_empty() {
            return Path::new(&xdg).join(CACHE_SUBDIR);
        }
    }
    if let Some(home) = std::env::var_os("HOME") {
        if !home.is_empty() {
            return Path::new(&home)
                .join("Library/Caches")
                .join(CACHE_SUBDIR);
        }
    }
    std::env::temp_dir().join(CACHE_SUBDIR)
}

/// Directory holding converted PDFs.
pub fn pdf_dir() -> PathBuf {
    cache_root().join("pdf")
}

/// Directory used as the LibreOffice user profile during conversion.
pub fn profile_dir() -> PathBuf {
    cache_root().join("profile")
}

/// Path where the cached PDF for `key` should live.
pub fn cached_pdf_path(key: &CacheKey) -> PathBuf {
    pdf_dir().join(format!("{}.pdf", key.hash_hex()))
}

/// A unique, per-process temporary directory used as soffice's `--outdir` for a
/// single conversion of `key`.
///
/// The directory lives under the same `pdf/` cache dir as the final file so a
/// later rename into `<hash>.pdf` stays on one filesystem and is therefore
/// atomic. Including the key hash and the process id keeps concurrent
/// conversions (same or different decks, same or different processes) from
/// sharing soffice's `<stem>.pdf` intermediate.
pub fn conversion_tmp_dir(key: &CacheKey) -> PathBuf {
    pdf_dir().join(format!(".tmp-{}-{}", key.hash_hex(), std::process::id()))
}

/// Atomically place the freshly produced PDF at its final `<hash>.pdf` path.
///
/// Returns the final path. The rename is atomic on a single filesystem, so a
/// reader never observes a partial file under the final name. If another
/// process won the race and already produced a valid final PDF, that is treated
/// as success and the local `produced` file is discarded.
pub fn finalize_cached_pdf(produced: &Path, target: &Path) -> std::io::Result<PathBuf> {
    if produced == target {
        return Ok(target.to_path_buf());
    }
    match std::fs::rename(produced, target) {
        Ok(()) => Ok(target.to_path_buf()),
        Err(e) => {
            // Tolerate the race: if a concurrent process already produced a
            // valid final PDF, reuse it and drop our own copy.
            if is_nonempty_file(target) {
                let _ = std::fs::remove_file(produced);
                Ok(target.to_path_buf())
            } else {
                Err(e)
            }
        }
    }
}

/// True if `path` is a regular file with non-zero length.
fn is_nonempty_file(path: &Path) -> bool {
    std::fs::metadata(path)
        .map(|m| m.is_file() && m.len() > 0)
        .unwrap_or(false)
}

/// Return the cached PDF for `source` if one exists and is newer than (or as
/// new as) the source file. Returns `None` when there is no valid cache entry.
pub fn lookup(source: &Path, key: &CacheKey) -> Option<PathBuf> {
    let cached = cached_pdf_path(key);
    let cached_meta = std::fs::metadata(&cached).ok()?;
    if !cached_meta.is_file() {
        return None;
    }
    let source_meta = std::fs::metadata(source).ok()?;
    let cached_mtime = cached_meta.modified().ok()?;
    let source_mtime = source_meta.modified().ok()?;
    if cached_mtime >= source_mtime {
        Some(cached)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn write_temp(name: &str, bytes: &[u8]) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("open-pptx-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(name);
        let mut f = std::fs::File::create(&path).unwrap();
        f.write_all(bytes).unwrap();
        f.sync_all().unwrap();
        path
    }

    #[test]
    fn key_stable_for_identical_inputs() {
        let path = write_temp("stable.pptx", b"hello world");
        let k1 = CacheKey::from_path(&path).unwrap();
        let k2 = CacheKey::from_path(&path).unwrap();
        assert_eq!(k1, k2);
        assert_eq!(k1.hash_hex(), k2.hash_hex());
    }

    #[test]
    fn key_changes_when_size_changes() {
        let path = write_temp("grow.pptx", b"small");
        let before = CacheKey::from_path(&path).unwrap();
        // Rewrite with a different size (and necessarily a newer/equal mtime).
        let mut f = std::fs::File::create(&path).unwrap();
        f.write_all(b"a much larger body of bytes").unwrap();
        f.sync_all().unwrap();
        let after = CacheKey::from_path(&path).unwrap();
        assert_ne!(before.size, after.size);
        assert_ne!(before.hash_hex(), after.hash_hex());
    }

    #[test]
    fn key_changes_when_mtime_changes() {
        let path = write_temp("touch.pptx", b"same length!!");
        let before = CacheKey::from_path(&path).unwrap();
        // Rewrite identical content but bump mtime far into the future.
        std::thread::sleep(std::time::Duration::from_millis(10));
        let future = SystemTime::now() + std::time::Duration::from_secs(3600);
        let f = std::fs::File::options()
            .write(true)
            .open(&path)
            .unwrap();
        f.set_modified(future).unwrap();
        f.sync_all().unwrap();
        let after = CacheKey::from_path(&path).unwrap();
        assert_eq!(before.size, after.size);
        assert_ne!(before.mtime_nanos, after.mtime_nanos);
        assert_ne!(before.hash_hex(), after.hash_hex());
    }

    #[test]
    fn different_paths_differ() {
        let a = write_temp("one.pptx", b"body");
        let b = write_temp("two.pptx", b"body");
        let ka = CacheKey::from_path(&a).unwrap();
        let kb = CacheKey::from_path(&b).unwrap();
        assert_ne!(ka.hash_hex(), kb.hash_hex());
    }

    #[test]
    fn finalize_renames_produced_to_target() {
        let dir = std::env::temp_dir().join(format!(
            "open-pptx-finalize-{}-{}",
            std::process::id(),
            "rename"
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let produced = dir.join("tmp.pdf");
        let target = dir.join("final.pdf");
        std::fs::write(&produced, b"%PDF-1.4 produced").unwrap();

        let out = finalize_cached_pdf(&produced, &target).unwrap();
        assert_eq!(out, target);
        assert!(target.is_file());
        assert!(!produced.exists(), "produced file should have moved");
        assert_eq!(std::fs::read(&target).unwrap(), b"%PDF-1.4 produced");
    }

    #[test]
    fn finalize_tolerates_existing_final_from_race() {
        let dir = std::env::temp_dir().join(format!(
            "open-pptx-finalize-{}-{}",
            std::process::id(),
            "race"
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let produced = dir.join("tmp.pdf");
        let target = dir.join("final.pdf");
        // Simulate a winning concurrent process: a valid final PDF already
        // exists, and we still produced our own copy.
        std::fs::write(&target, b"%PDF winner").unwrap();
        std::fs::write(&produced, b"%PDF loser").unwrap();

        let out = finalize_cached_pdf(&produced, &target).unwrap();
        assert_eq!(out, target);
        // The pre-existing winner is kept; our copy is discarded (or renamed
        // over the top). Either way the target remains a valid, non-empty PDF.
        assert!(is_nonempty_file(&target));
    }

    #[test]
    fn conversion_tmp_dir_is_unique_per_key_and_process() {
        let path = write_temp("tmpdir.pptx", b"content");
        let key = CacheKey::from_path(&path).unwrap();
        let d = conversion_tmp_dir(&key);
        // Lives under the pdf/ cache dir so the final rename stays on one fs.
        assert_eq!(d.parent().unwrap(), pdf_dir());
        let name = d.file_name().unwrap().to_string_lossy();
        assert!(name.starts_with(".tmp-"));
        assert!(name.contains(&std::process::id().to_string()));
        assert!(name.contains(&key.hash_hex()));
    }
}
