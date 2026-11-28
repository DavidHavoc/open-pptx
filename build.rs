//! Link the macOS system frameworks open-pptx uses.
//!
//! PDF pages are rasterized with Core Graphics (CGPDF), which lives in the
//! CoreGraphics framework, using CoreFoundation for the URL/string plumbing.
//! Short on-screen labels (the controls hint and thumbnail page numbers) are
//! drawn with AppKit's NSString/NSAttributedString text drawing. The GUI is
//! built with direct FFI to AppKit (NSApplication, NSWindow, NSView, NSEvent)
//! via the Objective-C runtime (`objc`), with Foundation for the supporting
//! object types. All of these ship with every macOS install, so nothing needs
//! to be downloaded or bundled and the binary stays self-contained and small.

fn main() {
    println!("cargo:rustc-link-lib=framework=CoreFoundation");
    println!("cargo:rustc-link-lib=framework=CoreGraphics");
    println!("cargo:rustc-link-lib=framework=Foundation");
    println!("cargo:rustc-link-lib=framework=AppKit");
    println!("cargo:rustc-link-lib=dylib=objc");
}
