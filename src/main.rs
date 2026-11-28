//! open-pptx: a small, fast, open-only macOS PPTX viewer.
//!
//! The pipeline is: find LibreOffice `soffice`, convert the `.pptx` to a PDF
//! once (cached), then render PDF pages. This file wires the modules together
//! and exposes the non-GUI `--convert-only` path used for verification. The GUI
//! is added in a later feature.

mod app;
mod cache;
mod pdf;
mod soffice;

use std::path::{Path, PathBuf};
use std::process::ExitCode;

/// Convert `pptx` to a PDF, reusing a cached conversion when possible.
///
/// Returns the path to the (cached or freshly produced) PDF.
pub fn open_or_convert(pptx: &Path) -> Result<PathBuf, Box<dyn std::error::Error>> {
    if !pptx.is_file() {
        return Err(format!("input file does not exist: {}", pptx.display()).into());
    }

    let key = cache::CacheKey::from_path(pptx)?;
    if let Some(cached) = cache::lookup(pptx, &key) {
        return Ok(cached);
    }

    let soffice = soffice::find_soffice()?;
    let profile = cache::profile_dir();
    let target = cache::cached_pdf_path(&key);

    // Convert into a unique per-process temp dir so two processes converting
    // the same deck cannot collide on soffice's `<stem>.pdf` intermediate.
    // Then atomically rename the finished PDF into its final `<hash>.pdf` path.
    let out_dir = cache::conversion_tmp_dir(&key);
    let produced = soffice::convert_to_pdf(&soffice, pptx, &out_dir, &profile)?;

    let final_pdf = cache::finalize_cached_pdf(&produced, &target)?;
    // Best-effort cleanup of the now-empty temp dir; ignore failures.
    let _ = std::fs::remove_dir_all(&out_dir);
    Ok(final_pdf)
}

fn print_usage() {
    eprintln!(
        "open-pptx - open-only PPTX viewer\n\n\
         Usage:\n\
         \u{20}\u{20}open-pptx <file.pptx>                 Open a presentation (GUI)\n\
         \u{20}\u{20}open-pptx --convert-only <file.pptx>  Convert to PDF and print path + page count\n\
         \u{20}\u{20}open-pptx --help                      Show this help\n\n\
         Environment:\n\
         \u{20}\u{20}OPEN_PPTX_SOFFICE  Full path to a LibreOffice `soffice` binary (overrides auto-detection)."
    );
}

/// Run the non-GUI conversion path and print the PDF path and page count.
fn run_convert_only(pptx: &Path) -> Result<(), Box<dyn std::error::Error>> {
    let pdf_path = open_or_convert(pptx)?;
    let pages = pdf::page_count(&pdf_path)?;
    // Sanity-render the first page so rasterization is exercised end to end.
    let first = pdf::render_page(&pdf_path, 0, 1.0)?;
    println!("pdf: {}", pdf_path.display());
    println!("pages: {pages}");
    println!(
        "first_page: {}x{} ({} bytes rgba)",
        first.width,
        first.height,
        first.rgba.len()
    );
    Ok(())
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();

    match args.as_slice() {
        [] => {
            print_usage();
            ExitCode::FAILURE
        }
        [flag] if flag == "--help" || flag == "-h" => {
            print_usage();
            ExitCode::SUCCESS
        }
        [flag, file] if flag == "--convert-only" => match run_convert_only(Path::new(file)) {
            Ok(()) => ExitCode::SUCCESS,
            Err(e) => {
                eprintln!("error: {e}");
                ExitCode::FAILURE
            }
        },
        [file] if !file.starts_with('-') => {
            // GUI viewer. Conversion runs on a background thread inside the
            // viewer so the window appears immediately in a converting state
            // and shows an in-window error if detection or conversion fails.
            let path = PathBuf::from(file);
            if !path.is_file() {
                eprintln!("error: input file does not exist: {}", path.display());
                return ExitCode::FAILURE;
            }
            // Launch the window. The conversion runs exactly once, on the
            // viewer's background thread, so the window can appear immediately
            // instead of blocking on the main thread. The closure also emits
            // the same stderr diagnostics (soffice detected / pdf path / page
            // count / first page rendered) so headless hosts can still verify
            // the pipeline without a displayed window.
            app::run(&path, |p| {
                let pdf_path = open_or_convert(p).map_err(|e| e.to_string())?;
                match pdf::page_count(&pdf_path) {
                    Ok(pages) => {
                        eprintln!(
                            "soffice detected; converted/cached PDF: {}",
                            pdf_path.display()
                        );
                        eprintln!("pages: {pages}");
                        if let Ok(first) = pdf::render_page(&pdf_path, 0, 1.0) {
                            eprintln!(
                                "rendered page 0: {}x{} ({} bytes rgba)",
                                first.width,
                                first.height,
                                first.rgba.len()
                            );
                        }
                    }
                    Err(e) => eprintln!("warning: could not read page count: {e}"),
                }
                Ok(pdf_path)
            });
            ExitCode::SUCCESS
        }
        _ => {
            print_usage();
            ExitCode::FAILURE
        }
    }
}
