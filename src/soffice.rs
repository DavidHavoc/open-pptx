//! LibreOffice `soffice` discovery and PPTX -> PDF conversion.
//!
//! open-pptx never renders PPTX itself. It shells out to an existing
//! LibreOffice `soffice` binary to convert a presentation to PDF once, caches
//! the result, and renders the PDF pages. This module owns two jobs:
//!
//! 1. Locate a usable `soffice` at runtime through a robust chain so the app
//!    works on the developer's machine and on other people's Macs.
//! 2. Run the headless conversion and return the produced PDF path.
//!
//! Open-only guarantee: the input `.pptx` is only ever read. The conversion
//! writes a new PDF into a cache directory and never modifies the source.

use std::ffi::OsStr;
use std::fmt;
use std::path::{Path, PathBuf};
use std::process::Command;

/// Environment variable that, when set to an executable path, overrides every
/// other detection step.
pub const SOFFICE_ENV: &str = "OPEN_PPTX_SOFFICE";

/// Standard macOS install locations checked, in order, after PATH.
const STANDARD_LOCATIONS: &[&str] = &[
    "/Applications/LibreOffice.app/Contents/MacOS/soffice",
    "/Applications/LibreOfficeDev.app/Contents/MacOS/soffice",
    // "~/Applications/..." is expanded at runtime against $HOME.
    "~/Applications/LibreOffice.app/Contents/MacOS/soffice",
    "/opt/homebrew/bin/soffice",
    "/usr/local/bin/soffice",
];

/// Errors raised while locating `soffice` or converting a file.
#[derive(Debug)]
pub enum SofficeError {
    /// No usable `soffice` could be found through any detection step.
    NotFound,
    /// The conversion process ran but failed.
    Conversion(String),
    /// An I/O error occurred while running or locating `soffice`.
    Io(std::io::Error),
}

impl fmt::Display for SofficeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SofficeError::NotFound => write!(
                f,
                "Could not find LibreOffice (soffice).\n\
                 open-pptx needs LibreOffice to convert PPTX to PDF.\n\
                 Install it from https://www.libreoffice.org/download/ \
                 (or `brew install --cask libreoffice`), or set the \
                 {SOFFICE_ENV} environment variable to the full path of a \
                 `soffice` binary."
            ),
            SofficeError::Conversion(msg) => write!(f, "PPTX -> PDF conversion failed: {msg}"),
            SofficeError::Io(e) => write!(f, "I/O error running soffice: {e}"),
        }
    }
}

impl std::error::Error for SofficeError {}

impl From<std::io::Error> for SofficeError {
    fn from(e: std::io::Error) -> Self {
        SofficeError::Io(e)
    }
}

/// Return true if `path` exists and has an executable bit set.
fn is_executable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    match std::fs::metadata(path) {
        Ok(meta) => meta.is_file() && (meta.permissions().mode() & 0o111 != 0),
        Err(_) => false,
    }
}

/// Expand a leading `~/` against `$HOME`. Leaves other paths untouched.
fn expand_home(path: &str) -> PathBuf {
    if let Some(rest) = path.strip_prefix("~/") {
        if let Some(home) = std::env::var_os("HOME") {
            return Path::new(&home).join(rest);
        }
    }
    PathBuf::from(path)
}

/// Look up an executable by bare name on `$PATH`.
fn find_on_path(name: &str) -> Option<PathBuf> {
    let paths = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&paths) {
        let candidate = dir.join(name);
        if is_executable(&candidate) {
            return Some(candidate);
        }
    }
    None
}

/// Use Spotlight (`mdfind`) to locate a `LibreOffice*.app` bundle and derive the
/// `soffice` binary inside it. Best-effort: any failure yields `None`.
fn find_via_mdfind() -> Option<PathBuf> {
    let output = Command::new("mdfind")
        .arg("kMDItemFSName == 'LibreOffice*.app'")
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    for line in stdout.lines() {
        let app = Path::new(line.trim());
        if app.as_os_str().is_empty() {
            continue;
        }
        let candidate = app.join("Contents/MacOS/soffice");
        if is_executable(&candidate) {
            return Some(candidate);
        }
    }
    None
}

/// Locate a usable `soffice` binary.
///
/// Detection order:
/// 1. `OPEN_PPTX_SOFFICE` env var, if set and executable.
/// 2. `soffice`, then `libreoffice`, on `$PATH`.
/// 3. Standard macOS install locations, in listed order.
/// 4. Spotlight (`mdfind`) fallback for `LibreOffice*.app`.
pub fn find_soffice() -> Result<PathBuf, SofficeError> {
    // 1. Explicit override.
    if let Some(val) = std::env::var_os(SOFFICE_ENV) {
        if !val.is_empty() {
            let path = PathBuf::from(&val);
            if is_executable(&path) {
                return Ok(path);
            }
        }
    }

    // 2. PATH lookup.
    for name in ["soffice", "libreoffice"] {
        if let Some(path) = find_on_path(name) {
            return Ok(path);
        }
    }

    // 3. Standard install locations.
    for loc in STANDARD_LOCATIONS {
        let path = expand_home(loc);
        if is_executable(&path) {
            return Ok(path);
        }
    }

    // 4. Spotlight fallback.
    if let Some(path) = find_via_mdfind() {
        return Ok(path);
    }

    Err(SofficeError::NotFound)
}

/// Convert `pptx` to a PDF placed in `out_dir` using `soffice`.
///
/// Returns the path to the produced `<stem>.pdf`. A unique LibreOffice user
/// profile directory is used so the conversion does not clash with a running
/// LibreOffice instance.
pub fn convert_to_pdf(
    soffice: &Path,
    pptx: &Path,
    out_dir: &Path,
    profile_dir: &Path,
) -> Result<PathBuf, SofficeError> {
    std::fs::create_dir_all(out_dir)?;
    std::fs::create_dir_all(profile_dir)?;

    // LibreOffice expects a file:// URL for the user installation override.
    let profile_url = format!("-env:UserInstallation=file://{}", profile_dir.display());

    let output = Command::new(soffice)
        .arg("--headless")
        .arg("--norestore")
        .arg("--convert-to")
        .arg("pdf")
        .arg("--outdir")
        .arg(out_dir)
        .arg(profile_url)
        .arg(pptx)
        .output()?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let stdout = String::from_utf8_lossy(&output.stdout);
        return Err(SofficeError::Conversion(format!(
            "soffice exited with {}: {}{}",
            output.status, stdout, stderr
        )));
    }

    let pdf_path = pdf_output_path(out_dir, pptx);
    if !pdf_path.is_file() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let stdout = String::from_utf8_lossy(&output.stdout);
        return Err(SofficeError::Conversion(format!(
            "expected PDF at {} was not produced. soffice output: {}{}",
            pdf_path.display(),
            stdout,
            stderr
        )));
    }

    Ok(pdf_path)
}

/// Compute the PDF path soffice writes for a given input: `<out_dir>/<stem>.pdf`.
pub fn pdf_output_path(out_dir: &Path, pptx: &Path) -> PathBuf {
    let stem = pptx
        .file_stem()
        .and_then(OsStr::to_str)
        .unwrap_or("output");
    out_dir.join(format!("{stem}.pdf"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn env_override_rejects_non_executable() {
        // A path that exists but is not executable (the source tree's Cargo.toml)
        // must be rejected by the executable check.
        let manifest = Path::new(env!("CARGO_MANIFEST_DIR")).join("Cargo.toml");
        assert!(manifest.is_file());
        assert!(!is_executable(&manifest));
    }

    #[test]
    fn env_override_accepts_executable() {
        // `/bin/sh` is always executable on macOS.
        let sh = Path::new("/bin/sh");
        assert!(is_executable(sh));
    }

    #[test]
    fn env_override_honored_when_set() {
        // Use /bin/sh as a stand-in executable to prove the override path wins.
        let prev = std::env::var_os(SOFFICE_ENV);
        std::env::set_var(SOFFICE_ENV, "/bin/sh");
        let found = find_soffice().expect("override should resolve");
        assert_eq!(found, PathBuf::from("/bin/sh"));
        // Restore to avoid leaking into other tests.
        match prev {
            Some(v) => std::env::set_var(SOFFICE_ENV, v),
            None => std::env::remove_var(SOFFICE_ENV),
        }
    }

    #[test]
    fn empty_env_override_is_ignored() {
        let prev = std::env::var_os(SOFFICE_ENV);
        std::env::set_var(SOFFICE_ENV, "");
        // Should not panic and should not resolve to an empty path; falls through
        // to the rest of the chain (which may or may not find soffice).
        let _ = find_soffice();
        match prev {
            Some(v) => std::env::set_var(SOFFICE_ENV, v),
            None => std::env::remove_var(SOFFICE_ENV),
        }
    }

    #[test]
    fn home_expansion() {
        std::env::set_var("HOME", "/Users/tester");
        let p = expand_home("~/Applications/LibreOffice.app/Contents/MacOS/soffice");
        assert_eq!(
            p,
            PathBuf::from("/Users/tester/Applications/LibreOffice.app/Contents/MacOS/soffice")
        );
        // Non-tilde paths are untouched.
        assert_eq!(expand_home("/opt/homebrew/bin/soffice"), PathBuf::from("/opt/homebrew/bin/soffice"));
    }

    #[test]
    fn pdf_output_path_uses_stem() {
        let out = pdf_output_path(Path::new("/tmp/cache"), Path::new("/docs/My Talk.pptx"));
        assert_eq!(out, PathBuf::from("/tmp/cache/My Talk.pdf"));
    }
}
