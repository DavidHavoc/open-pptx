# open-pptx

A small, fast, open-only PPTX viewer for macOS (Apple Silicon).

open-pptx does one thing: open PowerPoint files and page through them. It does
not edit or create presentations.

## How it works

open-pptx does not render PPTX itself. It converts a presentation to PDF once
using an existing LibreOffice `soffice` binary, caches that PDF, and renders the
PDF pages. This keeps the application tiny and gives high-fidelity output.

Pipeline:

1. Find a usable `soffice` at runtime (see detection order below).
2. Convert `file.pptx` to `file.pdf` with
   `soffice --headless --convert-to pdf --outdir <cache> file.pptx`, once per
   file. The result is cached and reused on later opens.
3. Render PDF pages to images on demand with macOS Core Graphics and page
   through them in a native AppKit window.

The input `.pptx` is only ever read, never modified.

## Requirements

- macOS on Apple Silicon (arm64).
- [LibreOffice](https://www.libreoffice.org/download/) installed, for the
  PPTX to PDF conversion. Install the app, or `brew install --cask libreoffice`.

### Finding LibreOffice

open-pptx looks for `soffice` in this order:

1. The `OPEN_PPTX_SOFFICE` environment variable, if set to an executable path.
2. `soffice`, then `libreoffice`, on your `PATH`.
3. Standard install locations:
   - `/Applications/LibreOffice.app/Contents/MacOS/soffice`
   - `/Applications/LibreOfficeDev.app/Contents/MacOS/soffice`
   - `~/Applications/LibreOffice.app/Contents/MacOS/soffice`
   - `/opt/homebrew/bin/soffice`
   - `/usr/local/bin/soffice`
4. A Spotlight (`mdfind`) search for a `LibreOffice*.app` bundle.

If none is found, open-pptx prints a clear message telling you to install
LibreOffice or set `OPEN_PPTX_SOFFICE`.

## Building

```sh
cargo build --release
```

The release profile is tuned for a small binary: `opt-level = "z"`, LTO,
one codegen unit, `panic = "abort"`, and stripped symbols.

## Usage

```sh
# Open a presentation in the viewer window
open-pptx deck.pptx

# Convert to PDF and print the cached PDF path and page count (no GUI)
open-pptx --convert-only deck.pptx

# Show help
open-pptx --help
```

From a release build, the binary is at `./target/release/open-pptx`:

```sh
./target/release/open-pptx deck.pptx
```

The first open of a file runs the LibreOffice conversion and caches the PDF
under `$XDG_CACHE_HOME/open-pptx` (falling back to `~/Library/Caches/open-pptx`).
Later opens of the same file reuse the cached PDF, so they start instantly.

### Overriding the LibreOffice path

If `soffice` lives somewhere the auto-detection does not cover, point
`OPEN_PPTX_SOFFICE` at it:

```sh
OPEN_PPTX_SOFFICE="/Applications/LibreOfficeDev.app/Contents/MacOS/soffice" \
  ./target/release/open-pptx deck.pptx
```

### Controls

- Left / Right arrow: previous / next slide
- Space: next slide
- `+` / `-`: zoom in / out on the current slide
- `F`: toggle fullscreen
- `Esc`: exit fullscreen

## Design notes

### PDF rasterization: macOS Core Graphics

open-pptx rasterizes PDF pages with the macOS Core Graphics `CGPDF` API, bound
directly through FFI, with no third-party dependencies.

The common Rust alternatives each need a native library that is not guaranteed
to be present and would have to be downloaded or bundled:

- `pdfium-render` needs a `pdfium` dynamic library. Bundling an arm64 build
  inflates size and is fragile across macOS versions.
- `mupdf` needs the MuPDF native library.
- Pure-Rust stacks (`pdf` + `pdf_render`) build self-contained but trade away
  fidelity.

Core Graphics ships with every macOS install, needs nothing downloaded or
bundled, renders at full fidelity, and keeps the binary small. The tradeoff is
that rasterization is macOS-only, which matches the project's target.

### GUI: native AppKit via Objective-C runtime FFI

The window, view, and keyboard handling are built with direct FFI to AppKit
(`NSApplication`, `NSWindow`, `NSView`, `NSEvent`) through the Objective-C
runtime, again with no third-party dependencies. A runtime-registered `NSView`
subclass draws the current slide bitmap (aspect-fit, centered) and handles key
events for paging, zoom, and fullscreen. Conversion runs on a background thread
so the window appears immediately in a "Converting..." state and stays
responsive.

The whole app has zero external crate dependencies and links only macOS system
frameworks (CoreFoundation, CoreGraphics, Foundation, AppKit). The size-tuned
release build produces a stripped binary of roughly 365 KB.

## License

MIT
