//! PDF page rasterization via macOS Core Graphics (CGPDF).
//!
//! # Why Core Graphics
//!
//! The common Rust options for PDF rasterization each need a native library
//! that is not present on the target host and that we would otherwise have to
//! download or bundle:
//!
//! * `pdfium-render` needs a `pdfium` dynamic library (not installed; bundling
//!   an arm64 build inflates size and is fragile across macOS versions).
//! * `mupdf` needs the MuPDF native library (also absent).
//! * Pure-Rust stacks such as `pdf` + `pdf_render` build self-contained but
//!   trade away fidelity, and in this environment no crates can be fetched at
//!   all (offline, with no PDF crates in the local cargo cache).
//!
//! macOS ships Core Graphics, whose `CGPDFDocument` API reads PDFs and whose
//! `CGContext` rasterizes pages. It is always present, needs no download or
//! bundle, renders at full fidelity, and keeps the binary tiny. We bind the few
//! C functions we need directly, so open-pptx carries zero third-party
//! dependencies.

use std::ffi::c_void;
use std::path::Path;

#[repr(C)]
#[derive(Clone, Copy)]
struct CGPoint {
    x: f64,
    y: f64,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct CGSize {
    width: f64,
    height: f64,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct CGRect {
    origin: CGPoint,
    size: CGSize,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct CGAffineTransform {
    a: f64,
    b: f64,
    c: f64,
    d: f64,
    tx: f64,
    ty: f64,
}

type CfTypeRef = *mut c_void;
type CfAllocatorRef = *mut c_void;
type CfStringRef = *mut c_void;
type CfUrlRef = *mut c_void;
type CgPdfDocumentRef = *mut c_void;
type CgPdfPageRef = *mut c_void;
type CgContextRef = *mut c_void;
type CgColorSpaceRef = *mut c_void;

const K_CF_STRING_ENCODING_UTF8: u32 = 0x0800_0100;
const K_CG_PDF_CROP_BOX: i32 = 1;
// kCGImageAlphaPremultipliedLast (RGBA, alpha last).
const K_CG_IMAGE_ALPHA_PREMULTIPLIED_LAST: u32 = 1;

#[link(name = "CoreFoundation", kind = "framework")]
extern "C" {
    fn CFStringCreateWithBytes(
        alloc: CfAllocatorRef,
        bytes: *const u8,
        num_bytes: isize,
        encoding: u32,
        is_external_representation: bool,
    ) -> CfStringRef;
    fn CFURLCreateWithFileSystemPath(
        alloc: CfAllocatorRef,
        file_path: CfStringRef,
        path_style: isize,
        is_directory: bool,
    ) -> CfUrlRef;
    fn CFRelease(cf: CfTypeRef);
}

#[link(name = "CoreGraphics", kind = "framework")]
extern "C" {
    fn CGPDFDocumentCreateWithURL(url: CfUrlRef) -> CgPdfDocumentRef;
    fn CGPDFDocumentGetNumberOfPages(doc: CgPdfDocumentRef) -> usize;
    fn CGPDFDocumentGetPage(doc: CgPdfDocumentRef, page_number: usize) -> CgPdfPageRef;
    fn CGPDFDocumentRelease(doc: CgPdfDocumentRef);
    fn CGPDFPageGetBoxRect(page: CgPdfPageRef, box_type: i32) -> CGRect;
    fn CGPDFPageGetDrawingTransform(
        page: CgPdfPageRef,
        box_type: i32,
        rect: CGRect,
        rotate: i32,
        preserve_aspect_ratio: bool,
    ) -> CGAffineTransform;

    fn CGColorSpaceCreateDeviceRGB() -> CgColorSpaceRef;
    fn CGColorSpaceRelease(space: CgColorSpaceRef);
    fn CGBitmapContextCreate(
        data: *mut c_void,
        width: usize,
        height: usize,
        bits_per_component: usize,
        bytes_per_row: usize,
        space: CgColorSpaceRef,
        bitmap_info: u32,
    ) -> CgContextRef;
    fn CGContextRelease(ctx: CgContextRef);
    fn CGContextSetRGBFillColor(ctx: CgContextRef, r: f64, g: f64, b: f64, a: f64);
    fn CGContextFillRect(ctx: CgContextRef, rect: CGRect);
    fn CGContextConcatCTM(ctx: CgContextRef, transform: CGAffineTransform);
    fn CGContextDrawPDFPage(ctx: CgContextRef, page: CgPdfPageRef);
}

/// A rendered page as tightly packed RGBA8 pixels.
pub struct Bitmap {
    pub width: u32,
    pub height: u32,
    /// `width * height * 4` bytes, row-major, no padding, alpha last.
    pub rgba: Vec<u8>,
}

/// Errors from PDF loading or rendering.
#[derive(Debug)]
pub enum PdfError {
    /// The PDF could not be opened (missing, unreadable, or not a PDF).
    Open(String),
    /// A page index was out of range.
    PageOutOfRange { index: usize, count: usize },
    /// A Core Graphics object could not be created.
    Render(String),
}

impl std::fmt::Display for PdfError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            PdfError::Open(p) => write!(f, "could not open PDF: {p}"),
            PdfError::PageOutOfRange { index, count } => {
                write!(f, "page index {index} out of range (document has {count} pages)")
            }
            PdfError::Render(m) => write!(f, "failed to render PDF page: {m}"),
        }
    }
}

impl std::error::Error for PdfError {}

/// An opened PDF document. Holds a Core Graphics document handle and releases it
/// on drop.
pub struct Document {
    doc: CgPdfDocumentRef,
}

// The Core Graphics document handle is owned exclusively by this struct and is
// only touched through `&self`/`&mut self`, so it is safe to move across
// threads.
unsafe impl Send for Document {}

impl Document {
    /// Open a PDF file at `path`.
    pub fn open(path: &Path) -> Result<Document, PdfError> {
        let path_str = path.to_string_lossy();
        let bytes = path_str.as_bytes();
        unsafe {
            let cf_path = CFStringCreateWithBytes(
                std::ptr::null_mut(),
                bytes.as_ptr(),
                bytes.len() as isize,
                K_CF_STRING_ENCODING_UTF8,
                false,
            );
            if cf_path.is_null() {
                return Err(PdfError::Open(path_str.into_owned()));
            }
            // path_style 0 == kCFURLPOSIXPathStyle.
            let url = CFURLCreateWithFileSystemPath(std::ptr::null_mut(), cf_path, 0, false);
            CFRelease(cf_path);
            if url.is_null() {
                return Err(PdfError::Open(path_str.into_owned()));
            }
            let doc = CGPDFDocumentCreateWithURL(url);
            CFRelease(url);
            if doc.is_null() {
                return Err(PdfError::Open(path_str.into_owned()));
            }
            Ok(Document { doc })
        }
    }

    /// Number of pages in the document.
    pub fn page_count(&self) -> usize {
        unsafe { CGPDFDocumentGetNumberOfPages(self.doc) }
    }

    /// Render page `index` (0-based) at `scale` (1.0 == native 72 dpi) into an
    /// RGBA bitmap. Page rotation in the PDF is honored, and the page is drawn
    /// on a white background.
    pub fn render_page(&self, index: usize, scale: f32) -> Result<Bitmap, PdfError> {
        let count = self.page_count();
        if index >= count {
            return Err(PdfError::PageOutOfRange { index, count });
        }
        let scale = if scale.is_finite() && scale > 0.0 {
            scale as f64
        } else {
            1.0
        };

        unsafe {
            // Core Graphics page numbers are 1-based.
            let page = CGPDFDocumentGetPage(self.doc, index + 1);
            if page.is_null() {
                return Err(PdfError::Render(format!("page {index} missing")));
            }

            let crop = CGPDFPageGetBoxRect(page, K_CG_PDF_CROP_BOX);
            let width = ((crop.size.width * scale).round() as i64).max(1) as usize;
            let height = ((crop.size.height * scale).round() as i64).max(1) as usize;

            let bytes_per_row = width * 4;
            let mut buffer = vec![0u8; bytes_per_row * height];

            let color_space = CGColorSpaceCreateDeviceRGB();
            if color_space.is_null() {
                return Err(PdfError::Render("could not create RGB color space".into()));
            }

            let ctx = CGBitmapContextCreate(
                buffer.as_mut_ptr() as *mut c_void,
                width,
                height,
                8,
                bytes_per_row,
                color_space,
                K_CG_IMAGE_ALPHA_PREMULTIPLIED_LAST,
            );
            if ctx.is_null() {
                CGColorSpaceRelease(color_space);
                return Err(PdfError::Render("could not create bitmap context".into()));
            }

            // White background so slides with transparent regions read cleanly.
            let full = CGRect {
                origin: CGPoint { x: 0.0, y: 0.0 },
                size: CGSize {
                    width: width as f64,
                    height: height as f64,
                },
            };
            CGContextSetRGBFillColor(ctx, 1.0, 1.0, 1.0, 1.0);
            CGContextFillRect(ctx, full);

            // Scale the drawing, then apply CG's own transform that fits the
            // page (respecting rotation) into the target rect.
            let scale_t = CGAffineTransform {
                a: scale,
                b: 0.0,
                c: 0.0,
                d: scale,
                tx: 0.0,
                ty: 0.0,
            };
            CGContextConcatCTM(ctx, scale_t);
            let fit = CGPDFPageGetDrawingTransform(page, K_CG_PDF_CROP_BOX, crop, 0, true);
            CGContextConcatCTM(ctx, fit);
            CGContextDrawPDFPage(ctx, page);

            CGContextRelease(ctx);
            CGColorSpaceRelease(color_space);

            Ok(Bitmap {
                width: width as u32,
                height: height as u32,
                rgba: buffer,
            })
        }
    }
}

impl Drop for Document {
    fn drop(&mut self) {
        unsafe { CGPDFDocumentRelease(self.doc) }
    }
}

/// Convenience: number of pages in the PDF at `path`.
pub fn page_count(path: &Path) -> Result<usize, PdfError> {
    Ok(Document::open(path)?.page_count())
}

/// Convenience: render one page from the PDF at `path`.
pub fn render_page(path: &Path, index: usize, scale: f32) -> Result<Bitmap, PdfError> {
    Document::open(path)?.render_page(index, scale)
}
