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

In windowed (non-fullscreen) mode a small controls hint sits in the lower-left
corner of the window. It is hidden in fullscreen so the slide stays clean.

### Thumbnail navigator

Move the mouse to the left edge of the window and a panel slides in showing a
thumbnail of every slide, each labelled with its page number, plus an overall
"current / total" count (for example `3 / 12`) at the top. The current slide is
highlighted. Click any thumbnail to jump straight to that slide. The panel
hides again when the mouse leaves the left region. Thumbnails are rendered from
the already-converted PDF, downscaled, and cached as they first become visible.

## Installing as an app (Open With)

open-pptx can be packaged as a double-clickable `open-pptx.app` that Finder
offers in the "Open With" menu for `.pptx` files.

Build the bundle:

```sh
scripts/build-app.sh
```

This compiles the release binary and assembles `open-pptx.app` in the repo root
with an `Info.plist` that declares the PowerPoint OpenXML document type
(`org.openxmlformats.presentationml.presentation`, extension `pptx`) with the
Viewer role. It registers open-pptx as an *available* handler; it does not make
it the system default for `.pptx`.

Move it into Applications (optional, or pass `DESTDIR`):

```sh
cp -R open-pptx.app /Applications/
# or build and install in one step:
DESTDIR=/Applications scripts/build-app.sh
```

Make Finder aware of the new handler (one time). Finder usually picks it up
after the app is copied into `/Applications`; if it does not appear in "Open
With" immediately, register it explicitly:

```sh
/System/Library/Frameworks/CoreServices.framework/Versions/A/Frameworks/LaunchServices.framework/Versions/A/Support/lsregister -f /Applications/open-pptx.app
```

Then in Finder, right-click a `.pptx` file and choose **Open With → open-pptx**.
To make open-pptx the default for every `.pptx`, use Finder's **Get Info** on a
`.pptx` file, set "Open with" to open-pptx, and click **Change All…**. This is
optional; open-pptx does not claim the default handler on its own.

When launched from Finder (double-click or Open With), the app receives the file
path through the AppKit application delegate (`application:openFile:`) and runs
the same convert-and-view pipeline as the command line.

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
events for paging, zoom, and fullscreen. The same view draws the lower-left
controls hint and the left-edge thumbnail navigator, and uses an
`NSTrackingArea` to receive mouse-move events that reveal and hide the panel.
Finder "Open With" and double-click are handled by a runtime-registered
application delegate implementing `application:openFile:` /
`application:openFiles:`, which feeds the opened path into the same pipeline as
the command line. Conversion runs on a background thread so the window appears
immediately in a "Converting..." state and stays responsive.

The whole app has zero external crate dependencies and links only macOS system
frameworks (CoreFoundation, CoreGraphics, Foundation, AppKit). The size-tuned
release build produces a stripped binary of roughly 365 KB.

## License

MIT
