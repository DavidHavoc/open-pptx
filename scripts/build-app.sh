#!/bin/sh
# Build open-pptx and assemble a double-clickable macOS application bundle.
#
# Produces ./open-pptx.app with:
#   open-pptx.app/Contents/MacOS/open-pptx   (the release binary)
#   open-pptx.app/Contents/Info.plist        (declares the .pptx document type)
#
# The Info.plist registers open-pptx as an available "Open With" handler for
# PowerPoint (.pptx) files with the Viewer role. It does NOT force itself as the
# system default handler.
#
# Usage:
#   scripts/build-app.sh                 # build the .app next to the repo root
#   DESTDIR=/Applications scripts/build-app.sh   # also copy it into /Applications
#
# After building, make the handler visible to Finder (one-time):
#   /System/Library/Frameworks/CoreServices.framework/Versions/A/Frameworks/LaunchServices.framework/Versions/A/Support/lsregister -f open-pptx.app
# then right-click a .pptx in Finder -> Open With -> open-pptx.
set -eu

# Resolve the repository root (parent of this script's directory).
SCRIPT_DIR=$(cd "$(dirname "$0")" && pwd)
REPO_ROOT=$(cd "$SCRIPT_DIR/.." && pwd)
cd "$REPO_ROOT"

APP_NAME="open-pptx"
APP_BUNDLE="$REPO_ROOT/$APP_NAME.app"

echo "==> Building release binary"
# --offline keeps the build working without network; drop it if you add crates.
if ! cargo build --release --offline; then
	echo "offline build failed; retrying online" >&2
	cargo build --release
fi

BIN="$REPO_ROOT/target/release/$APP_NAME"
if [ ! -x "$BIN" ]; then
	echo "error: release binary not found at $BIN" >&2
	exit 1
fi

echo "==> Assembling $APP_BUNDLE"
rm -rf "$APP_BUNDLE"
mkdir -p "$APP_BUNDLE/Contents/MacOS"
mkdir -p "$APP_BUNDLE/Contents/Resources"

cp "$BIN" "$APP_BUNDLE/Contents/MacOS/$APP_NAME"
cp "$REPO_ROOT/packaging/Info.plist" "$APP_BUNDLE/Contents/Info.plist"

# Optional icon: if packaging/open-pptx.icns exists, bundle it and reference it.
if [ -f "$REPO_ROOT/packaging/$APP_NAME.icns" ]; then
	cp "$REPO_ROOT/packaging/$APP_NAME.icns" "$APP_BUNDLE/Contents/Resources/$APP_NAME.icns"
fi

echo "==> Built $APP_BUNDLE"

if [ "${DESTDIR:-}" != "" ]; then
	echo "==> Installing into $DESTDIR"
	rm -rf "$DESTDIR/$APP_NAME.app"
	cp -R "$APP_BUNDLE" "$DESTDIR/"
	echo "==> Installed $DESTDIR/$APP_NAME.app"
fi

echo
echo "Done. To make it appear in Finder's 'Open With' menu, register it once:"
echo "  /System/Library/Frameworks/CoreServices.framework/Versions/A/Frameworks/LaunchServices.framework/Versions/A/Support/lsregister -f \"$APP_BUNDLE\""
echo "Then right-click a .pptx -> Open With -> open-pptx."
