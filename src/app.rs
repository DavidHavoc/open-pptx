//! Native macOS (AppKit) viewer for the converted slides.
//!
//! # Why hand-written AppKit FFI
//!
//! open-pptx carries zero third-party crates (see `pdf.rs` for the full
//! reasoning: the host is offline and no GUI crates are available in the local
//! cargo cache). The window, view, event handling, and fullscreen toggle are
//! therefore built with direct FFI to AppKit through the Objective-C runtime,
//! in the same dependency-free spirit as the Core Graphics code in `pdf.rs`.
//! This keeps the binary tiny and self-contained.
//!
//! The viewer is strictly open-only: it reads the cached PDF and draws pixels.
//! It never writes to or modifies the source `.pptx`.

use std::ffi::{c_void, CString};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use crate::pdf::{Bitmap, Document};

// ---------------------------------------------------------------------------
// Objective-C runtime + Core Graphics FFI
// ---------------------------------------------------------------------------

type Id = *mut c_void;
type Sel = *mut c_void;
type Class = *mut c_void;
type Imp = *const c_void;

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

type CgColorSpaceRef = *mut c_void;
type CgDataProviderRef = *mut c_void;
type CgImageRef = *mut c_void;
type CgContextRef = *mut c_void;

const K_CG_IMAGE_ALPHA_PREMULTIPLIED_LAST: u32 = 1;
// kCGRenderingIntentDefault.
const K_CG_RENDERING_INTENT_DEFAULT: i32 = 0;

#[link(name = "objc", kind = "dylib")]
extern "C" {
    fn objc_getClass(name: *const i8) -> Class;
    fn objc_allocateClassPair(superclass: Class, name: *const i8, extra_bytes: usize) -> Class;
    fn objc_registerClassPair(cls: Class);
    fn sel_registerName(name: *const i8) -> Sel;
    fn class_addMethod(cls: Class, name: Sel, imp: Imp, types: *const i8) -> bool;
    fn objc_msgSend();
}

#[link(name = "CoreGraphics", kind = "framework")]
extern "C" {
    fn CGColorSpaceCreateDeviceRGB() -> CgColorSpaceRef;
    fn CGColorSpaceRelease(space: CgColorSpaceRef);
    fn CGDataProviderCreateWithData(
        info: *mut c_void,
        data: *const c_void,
        size: usize,
        release: Option<extern "C" fn(*mut c_void, *const c_void, usize)>,
    ) -> CgDataProviderRef;
    fn CGDataProviderRelease(provider: CgDataProviderRef);
    fn CGImageCreate(
        width: usize,
        height: usize,
        bits_per_component: usize,
        bits_per_pixel: usize,
        bytes_per_row: usize,
        space: CgColorSpaceRef,
        bitmap_info: u32,
        provider: CgDataProviderRef,
        decode: *const f64,
        should_interpolate: bool,
        intent: i32,
    ) -> CgImageRef;
    fn CGImageRelease(image: CgImageRef);
    fn CGContextDrawImage(ctx: CgContextRef, rect: CGRect, image: CgImageRef);
    fn CGContextSetRGBFillColor(ctx: CgContextRef, r: f64, g: f64, b: f64, a: f64);
    fn CGContextFillRect(ctx: CgContextRef, rect: CGRect);
    fn CGContextSetRGBStrokeColor(ctx: CgContextRef, r: f64, g: f64, b: f64, a: f64);
    fn CGContextSetLineWidth(ctx: CgContextRef, w: f64);
    fn CGContextStrokeRect(ctx: CgContextRef, rect: CGRect);
}

// Typed wrappers around the single variadic `objc_msgSend` symbol. Casting the
// bare symbol to a correctly-typed function pointer is the standard way to call
// it from Rust without an objc crate.

unsafe fn msg_send_id(obj: Id, sel: Sel) -> Id {
    let f: extern "C" fn(Id, Sel) -> Id = std::mem::transmute(objc_msgSend as *const c_void);
    f(obj, sel)
}

unsafe fn msg_send_void(obj: Id, sel: Sel) {
    let f: extern "C" fn(Id, Sel) = std::mem::transmute(objc_msgSend as *const c_void);
    f(obj, sel)
}

unsafe fn msg_send_void_id(obj: Id, sel: Sel, a: Id) {
    let f: extern "C" fn(Id, Sel, Id) = std::mem::transmute(objc_msgSend as *const c_void);
    f(obj, sel, a)
}

unsafe fn msg_send_void_bool(obj: Id, sel: Sel, a: bool) {
    let f: extern "C" fn(Id, Sel, bool) = std::mem::transmute(objc_msgSend as *const c_void);
    f(obj, sel, a)
}

unsafe fn msg_send_u64(obj: Id, sel: Sel) -> u64 {
    let f: extern "C" fn(Id, Sel) -> u64 = std::mem::transmute(objc_msgSend as *const c_void);
    f(obj, sel)
}

/// `NSPoint` / `CGPoint` are identical layout; used for mouse location.
unsafe fn msg_send_point(obj: Id, sel: Sel) -> CGPoint {
    let f: extern "C" fn(Id, Sel) -> CGPoint = std::mem::transmute(objc_msgSend as *const c_void);
    f(obj, sel)
}

unsafe fn class(name: &str) -> Class {
    let c = CString::new(name).unwrap();
    objc_getClass(c.as_ptr())
}

unsafe fn sel(name: &str) -> Sel {
    let c = CString::new(name).unwrap();
    sel_registerName(c.as_ptr())
}

/// NSApplicationActivationPolicyRegular.
const NS_APP_ACTIVATION_POLICY_REGULAR: i64 = 0;
/// NSWindowStyleMask bits: Titled | Closable | Miniaturizable | Resizable.
const NS_WINDOW_STYLE_MASK: u64 = 1 | (1 << 1) | (1 << 2) | (1 << 3);
/// NSBackingStoreBuffered.
const NS_BACKING_STORE_BUFFERED: u64 = 2;

// ---------------------------------------------------------------------------
// Shared viewer state
// ---------------------------------------------------------------------------

/// Zoom clamp range, matching the confirmed controls.
const MIN_ZOOM: f32 = 0.25;
const MAX_ZOOM: f32 = 6.0;

/// What the view should currently show.
enum Phase {
    /// Conversion is running on a background thread.
    Converting,
    /// The deck is ready; `doc` renders pages on demand.
    Ready {
        doc: Document,
        page_count: usize,
        /// Cached render for the current (page, zoom-bucket).
        current: Option<RenderedPage>,
    },
    /// Something failed; show this message in the window.
    Error(String),
}

/// A rasterized page kept in memory so repeated draws are cheap.
struct RenderedPage {
    page: usize,
    zoom_bucket: i32,
    bitmap: Bitmap,
}

/// Width of the left-edge hot region (in view points) that reveals the
/// thumbnail navigator, and the width of the panel once shown.
const LEFT_HOT_REGION: f64 = 48.0;
const PANEL_WIDTH: f64 = 180.0;
/// Vertical space allotted to each thumbnail row (image + page number).
const THUMB_ROW_HEIGHT: f64 = 108.0;
/// Padding inside the panel.
const PANEL_PADDING: f64 = 12.0;

/// A downscaled thumbnail for one page, cached after first render.
struct Thumbnail {
    page: usize,
    bitmap: Bitmap,
}

/// State shared between the main thread (AppKit) and the conversion thread.
pub struct ViewerState {
    phase: Phase,
    page: usize,
    zoom: f32,
    fullscreen: bool,
    /// Whether the left thumbnail navigator panel is currently shown.
    panel_visible: bool,
    /// Last known mouse location in view coordinates (origin lower-left).
    mouse: CGPoint,
    /// Scroll offset of the thumbnail panel, in points from the top.
    panel_scroll: f64,
    /// Lazily rendered thumbnails keyed by page index.
    thumbnails: Vec<Option<Thumbnail>>,
}

impl ViewerState {
    fn new() -> Self {
        ViewerState {
            phase: Phase::Converting,
            page: 0,
            zoom: 1.0,
            fullscreen: false,
            panel_visible: false,
            mouse: CGPoint { x: 0.0, y: 0.0 },
            panel_scroll: 0.0,
            thumbnails: Vec::new(),
        }
    }

    /// Current page count if the deck is ready, else 0.
    fn page_count(&self) -> usize {
        match &self.phase {
            Phase::Ready { page_count, .. } => *page_count,
            _ => 0,
        }
    }

    /// Current thumbnail-panel scroll offset.
    fn panel_scroll(&self) -> f64 {
        self.panel_scroll
    }
}

/// Discretize a zoom factor so the in-memory render cache has stable keys.
fn zoom_bucket(zoom: f32) -> i32 {
    (zoom * 100.0).round() as i32
}

// ---------------------------------------------------------------------------
// Thumbnail navigator layout math (pure, unit-tested)
// ---------------------------------------------------------------------------

/// True when the mouse x lies within the left hot region that reveals the
/// panel. Coordinates are view points with origin at the lower-left.
fn in_left_hot_region(mouse_x: f64, panel_visible: bool) -> bool {
    // While the panel is open, keep it open until the mouse leaves the wider
    // panel area; otherwise a thin strip would flicker it closed.
    let threshold = if panel_visible {
        PANEL_WIDTH
    } else {
        LEFT_HOT_REGION
    };
    mouse_x >= 0.0 && mouse_x <= threshold
}

/// The rect (in view coordinates, origin lower-left) of the thumbnail image for
/// page `index`, given the total view height and a scroll offset measured in
/// points from the top of the content.
///
/// Rows are laid out top-to-bottom. Each row reserves `THUMB_ROW_HEIGHT`
/// points: the thumbnail image fills most of it and a page-number label sits
/// just below. Returns the image rect.
fn thumb_rect(index: usize, view_height: f64, scroll: f64) -> CGRect {
    let x = PANEL_PADDING;
    let w = PANEL_WIDTH - 2.0 * PANEL_PADDING;
    // Distance from the top of the content area to the top of this row.
    let top_offset = PANEL_PADDING + index as f64 * THUMB_ROW_HEIGHT - scroll;
    // Image occupies the upper part of the row; leave ~18pt for the label.
    let img_h = THUMB_ROW_HEIGHT - 24.0;
    // Convert "distance from top" to a lower-left origin y.
    let y = view_height - top_offset - img_h;
    CGRect {
        origin: CGPoint { x, y },
        size: CGSize {
            width: w,
            height: img_h,
        },
    }
}

/// Total scrollable content height for `count` thumbnails.
fn thumb_content_height(count: usize) -> f64 {
    PANEL_PADDING * 2.0 + count as f64 * THUMB_ROW_HEIGHT
}

/// Which thumbnail, if any, contains the point `(px, py)` (view coordinates,
/// origin lower-left). Returns the page index. Only considers points inside the
/// panel width.
fn thumb_hit_test(px: f64, py: f64, count: usize, view_height: f64, scroll: f64) -> Option<usize> {
    if px < 0.0 || px > PANEL_WIDTH {
        return None;
    }
    for i in 0..count {
        let r = thumb_rect(i, view_height, scroll);
        // Treat the whole row (image + label strip) as the click target.
        let row_top = r.origin.y + r.size.height;
        let row_bottom = r.origin.y - 20.0;
        if py <= row_top && py >= row_bottom && px >= r.origin.x && px <= r.origin.x + r.size.width {
            return Some(i);
        }
    }
    None
}

type SharedState = Arc<Mutex<ViewerState>>;

/// Global handles the AppKit callbacks reach through. There is exactly one
/// window, so a single set of globals is simpler than stashing pointers in the
/// Objective-C instance and avoids any aliasing of the Rust state.
struct Globals {
    state: SharedState,
    view: Id,
    window: Id,
}

// The AppKit callbacks only ever run on the main thread, so the raw `Id`
// pointers are never touched concurrently.
unsafe impl Send for Globals {}

static mut GLOBALS: Option<Globals> = None;

/// Read-only access to the single global handle set up before the event loop.
/// Reads and writes happen only on the main thread (writes once at startup,
/// reads from AppKit callbacks), so this raw-pointer read is sound.
unsafe fn globals() -> Option<&'static Globals> {
    (*std::ptr::addr_of!(GLOBALS)).as_ref()
}

// ---------------------------------------------------------------------------
// View callbacks (registered as Objective-C methods)
// ---------------------------------------------------------------------------

/// `-[SlideView drawRect:]`
extern "C" fn draw_rect(this: Id, _cmd: Sel, _dirty: CGRect) {
    unsafe {
        let globals = match globals() {
            Some(g) => g,
            None => return,
        };

        // Current graphics context -> CGContextRef.
        let ns_ctx = msg_send_id(class("NSGraphicsContext") as Id, sel("currentContext"));
        if ns_ctx.is_null() {
            return;
        }
        let cg_ctx = msg_send_id(ns_ctx, sel("CGContext")) as CgContextRef;
        if cg_ctx.is_null() {
            return;
        }

        let bounds = view_bounds(this);

        // Dark backdrop behind the slide.
        CGContextSetRGBFillColor(cg_ctx, 0.12, 0.12, 0.12, 1.0);
        CGContextFillRect(cg_ctx, bounds);

        let mut st = globals.state.lock().unwrap();
        // Ensure the current page is rendered at the current zoom.
        ensure_current_render(&mut st);

        match &st.phase {
            Phase::Converting => {
                draw_message(globals.window, "Converting presentation...");
            }
            Phase::Error(msg) => {
                draw_message(globals.window, msg);
            }
            Phase::Ready { current, .. } => {
                if let Some(rp) = current {
                    draw_bitmap_centered(cg_ctx, bounds, &rp.bitmap);
                }
            }
        }

        // Overlays. The thumbnail navigator draws on top of the slide when the
        // mouse is near the left edge; the controls hint only shows in windowed
        // mode so fullscreen stays clean.
        let fullscreen = st.fullscreen;
        let panel_visible = st.panel_visible;
        if panel_visible {
            draw_thumbnail_panel(cg_ctx, bounds, &mut st);
        }
        if !fullscreen && !panel_visible {
            draw_controls_hint(cg_ctx, bounds);
        }
    }
}

/// `-[SlideView keyDown:]`
extern "C" fn key_down(_this: Id, _cmd: Sel, event: Id) {
    unsafe {
        let globals = match globals() {
            Some(g) => g,
            None => return,
        };

        let key_code = msg_send_u64(event, sel("keyCode"));
        let chars = msg_send_id(event, sel("charactersIgnoringModifiers"));
        let first = ns_string_first_char(chars);

        let mut st = globals.state.lock().unwrap();
        let mut redraw = false;

        // Key codes: Left=123, Right=124, Esc=53. Space and +/- by character.
        match key_code {
            123 => {
                if prev_page(&mut st) {
                    redraw = true;
                }
            }
            124 => {
                if next_page(&mut st) {
                    redraw = true;
                }
            }
            53 => {
                // Esc: exit fullscreen if in it; otherwise ignore (do not quit).
                if st.fullscreen {
                    drop(st);
                    toggle_fullscreen(globals.window);
                    return;
                }
            }
            _ => match first {
                Some(' ') => {
                    if next_page(&mut st) {
                        redraw = true;
                    }
                }
                Some('+') | Some('=') => {
                    if zoom_in(&mut st) {
                        redraw = true;
                    }
                }
                Some('-') | Some('_') => {
                    if zoom_out(&mut st) {
                        redraw = true;
                    }
                }
                Some('f') | Some('F') => {
                    drop(st);
                    toggle_fullscreen(globals.window);
                    return;
                }
                _ => {}
            },
        }

        if redraw {
            drop(st);
            set_needs_display(globals.view);
        }
    }
}

/// `-[SlideView acceptsFirstResponder]` -> YES so the view receives key events.
extern "C" fn accepts_first_responder(_this: Id, _cmd: Sel) -> bool {
    true
}

/// Convert an event's window-relative location to this view's coordinates.
unsafe fn event_point_in_view(this: Id, event: Id) -> CGPoint {
    let win_pt = msg_send_point(event, sel("locationInWindow"));
    // -[NSView convertPoint:fromView:] with nil fromView converts from window.
    let f: extern "C" fn(Id, Sel, CGPoint, Id) -> CGPoint =
        std::mem::transmute(objc_msgSend as *const c_void);
    f(
        this,
        sel("convertPoint:fromView:"),
        win_pt,
        std::ptr::null_mut(),
    )
}

/// `-[SlideView mouseMoved:]` and `mouseEntered:`: update the panel visibility
/// based on whether the cursor is near the left edge.
extern "C" fn mouse_moved(this: Id, _cmd: Sel, event: Id) {
    unsafe {
        let globals = match globals() {
            Some(g) => g,
            None => return,
        };
        let pt = event_point_in_view(this, event);
        let mut st = globals.state.lock().unwrap();
        st.mouse = pt;
        let want = st.page_count() > 1 && in_left_hot_region(pt.x, st.panel_visible);
        if want != st.panel_visible {
            st.panel_visible = want;
            drop(st);
            set_needs_display(globals.view);
        }
    }
}

/// `-[SlideView mouseExited:]`: hide the panel when the cursor leaves the view.
extern "C" fn mouse_exited(_this: Id, _cmd: Sel, _event: Id) {
    unsafe {
        let globals = match globals() {
            Some(g) => g,
            None => return,
        };
        let mut st = globals.state.lock().unwrap();
        if st.panel_visible {
            st.panel_visible = false;
            drop(st);
            set_needs_display(globals.view);
        }
    }
}

/// `-[SlideView mouseDown:]`: when the panel is open, jump to a clicked
/// thumbnail.
extern "C" fn mouse_down(this: Id, _cmd: Sel, event: Id) {
    unsafe {
        let globals = match globals() {
            Some(g) => g,
            None => return,
        };
        let pt = event_point_in_view(this, event);
        let bounds = view_bounds(this);
        let mut st = globals.state.lock().unwrap();
        if !st.panel_visible {
            return;
        }
        let count = st.page_count();
        if let Some(idx) = thumb_hit_test(pt.x, pt.y, count, bounds.size.height, st.panel_scroll()) {
            if idx != st.page {
                st.page = idx;
                invalidate_current(&mut st);
                drop(st);
                set_needs_display(globals.view);
            }
        }
    }
}

/// `-[SlideView updateTrackingAreas]`: install a tracking area covering the
/// whole view so mouseMoved:/mouseExited: fire. Called by AppKit on resize.
extern "C" fn update_tracking_areas(this: Id, _cmd: Sel) {
    unsafe {
        // Remove existing tracking areas, then add a fresh one for the bounds.
        let existing = msg_send_id(this, sel("trackingAreas"));
        if !existing.is_null() {
            let n = msg_send_u64(existing, sel("count"));
            for _ in 0..n {
                // Always remove index 0; the array shrinks as we go.
                let f: extern "C" fn(Id, Sel, u64) -> Id =
                    std::mem::transmute(objc_msgSend as *const c_void);
                let area = f(existing, sel("objectAtIndex:"), 0);
                if area.is_null() {
                    break;
                }
                msg_send_void_id(this, sel("removeTrackingArea:"), area);
            }
        }

        let bounds = view_bounds(this);
        // NSTrackingMouseEnteredAndExited(1) | NSTrackingMouseMoved(2)
        // | NSTrackingActiveAlways(0x80).
        let options: u64 = 1 | 2 | 0x80;
        let alloc = msg_send_id(class("NSTrackingArea") as Id, sel("alloc"));
        let f: extern "C" fn(Id, Sel, CGRect, u64, Id, Id) -> Id =
            std::mem::transmute(objc_msgSend as *const c_void);
        let area = f(
            alloc,
            sel("initWithRect:options:owner:userInfo:"),
            bounds,
            options,
            this,
            std::ptr::null_mut(),
        );
        if !area.is_null() {
            msg_send_void_id(this, sel("addTrackingArea:"), area);
        }
    }
}

// ---------------------------------------------------------------------------
// State transitions (pure-ish helpers operating on the locked state)
// ---------------------------------------------------------------------------

fn next_page(st: &mut ViewerState) -> bool {
    if let Phase::Ready { page_count, .. } = st.phase {
        if page_count > 0 && st.page + 1 < page_count {
            st.page += 1;
            invalidate_current(st);
            return true;
        }
    }
    false
}

fn prev_page(st: &mut ViewerState) -> bool {
    if matches!(st.phase, Phase::Ready { .. }) && st.page > 0 {
        st.page -= 1;
        invalidate_current(st);
        return true;
    }
    false
}

fn zoom_in(st: &mut ViewerState) -> bool {
    let new = (st.zoom * 1.25).min(MAX_ZOOM);
    if (new - st.zoom).abs() > f32::EPSILON {
        st.zoom = new;
        invalidate_current(st);
        return true;
    }
    false
}

fn zoom_out(st: &mut ViewerState) -> bool {
    let new = (st.zoom / 1.25).max(MIN_ZOOM);
    if (new - st.zoom).abs() > f32::EPSILON {
        st.zoom = new;
        invalidate_current(st);
        return true;
    }
    false
}

/// Drop the cached render so the next draw re-rasterizes.
fn invalidate_current(st: &mut ViewerState) {
    if let Phase::Ready { current, .. } = &mut st.phase {
        *current = None;
    }
}

/// Render the current page at the current zoom if not already cached.
fn ensure_current_render(st: &mut ViewerState) {
    let page = st.page;
    let zoom = st.zoom;
    let bucket = zoom_bucket(zoom);
    if let Phase::Ready {
        doc,
        page_count,
        current,
    } = &mut st.phase
    {
        if *page_count == 0 {
            return;
        }
        let fresh = match current {
            Some(rp) => rp.page == page && rp.zoom_bucket == bucket,
            None => false,
        };
        if fresh {
            return;
        }
        // Scale 2.0 == a crisp baseline (Retina-ish); multiply by zoom.
        match doc.render_page(page, 2.0 * zoom) {
            Ok(bitmap) => {
                *current = Some(RenderedPage {
                    page,
                    zoom_bucket: bucket,
                    bitmap,
                });
            }
            Err(_) => {
                *current = None;
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Drawing helpers
// ---------------------------------------------------------------------------

/// Draw an RGBA bitmap centered and aspect-fit inside `bounds`.
unsafe fn draw_bitmap_centered(ctx: CgContextRef, bounds: CGRect, bmp: &Bitmap) {
    if bmp.width == 0 || bmp.height == 0 {
        return;
    }
    let space = CGColorSpaceCreateDeviceRGB();
    if space.is_null() {
        return;
    }
    let bytes_per_row = (bmp.width * 4) as usize;
    let len = bytes_per_row * bmp.height as usize;
    let provider = CGDataProviderCreateWithData(
        std::ptr::null_mut(),
        bmp.rgba.as_ptr() as *const c_void,
        len,
        None,
    );
    if provider.is_null() {
        CGColorSpaceRelease(space);
        return;
    }
    let image = CGImageCreate(
        bmp.width as usize,
        bmp.height as usize,
        8,
        32,
        bytes_per_row,
        space,
        K_CG_IMAGE_ALPHA_PREMULTIPLIED_LAST,
        provider,
        std::ptr::null(),
        false,
        K_CG_RENDERING_INTENT_DEFAULT,
    );

    if !image.is_null() {
        // Aspect-fit the slide into the view bounds.
        let bw = bounds.size.width;
        let bh = bounds.size.height;
        let iw = bmp.width as f64;
        let ih = bmp.height as f64;
        let scale = (bw / iw).min(bh / ih);
        let dw = iw * scale;
        let dh = ih * scale;
        let dx = bounds.origin.x + (bw - dw) / 2.0;
        let dy = bounds.origin.y + (bh - dh) / 2.0;
        let dest = CGRect {
            origin: CGPoint { x: dx, y: dy },
            size: CGSize {
                width: dw,
                height: dh,
            },
        };
        CGContextDrawImage(ctx, dest, image);
        CGImageRelease(image);
    }

    CGDataProviderRelease(provider);
    CGColorSpaceRelease(space);
}

/// Draw an RGBA bitmap into an explicit destination rect (aspect-fit inside it).
/// Used for thumbnails.
unsafe fn draw_bitmap_in_rect(ctx: CgContextRef, dest_box: CGRect, bmp: &Bitmap) {
    if bmp.width == 0 || bmp.height == 0 {
        return;
    }
    let space = CGColorSpaceCreateDeviceRGB();
    if space.is_null() {
        return;
    }
    let bytes_per_row = (bmp.width * 4) as usize;
    let len = bytes_per_row * bmp.height as usize;
    let provider = CGDataProviderCreateWithData(
        std::ptr::null_mut(),
        bmp.rgba.as_ptr() as *const c_void,
        len,
        None,
    );
    if provider.is_null() {
        CGColorSpaceRelease(space);
        return;
    }
    let image = CGImageCreate(
        bmp.width as usize,
        bmp.height as usize,
        8,
        32,
        bytes_per_row,
        space,
        K_CG_IMAGE_ALPHA_PREMULTIPLIED_LAST,
        provider,
        std::ptr::null(),
        false,
        K_CG_RENDERING_INTENT_DEFAULT,
    );
    if !image.is_null() {
        let bw = dest_box.size.width;
        let bh = dest_box.size.height;
        let iw = bmp.width as f64;
        let ih = bmp.height as f64;
        let scale = (bw / iw).min(bh / ih);
        let dw = iw * scale;
        let dh = ih * scale;
        let dx = dest_box.origin.x + (bw - dw) / 2.0;
        let dy = dest_box.origin.y + (bh - dh) / 2.0;
        let dest = CGRect {
            origin: CGPoint { x: dx, y: dy },
            size: CGSize {
                width: dw,
                height: dh,
            },
        };
        CGContextDrawImage(ctx, dest, image);
        CGImageRelease(image);
    }
    CGDataProviderRelease(provider);
    CGColorSpaceRelease(space);
}

// ---------------------------------------------------------------------------
// Text drawing (AppKit NSString drawAtPoint:withAttributes:)
// ---------------------------------------------------------------------------

/// Return a non-nil system font of the given `size`, or null if AppKit cannot
/// vend one. Tries `+[NSFont systemFontOfSize:]` first and falls back to
/// `+[NSFont userFontOfSize:]`; both take a single CGFloat (f64 on arm64).
unsafe fn system_font(size: f64) -> Id {
    let f: extern "C" fn(Id, Sel, f64) -> Id =
        std::mem::transmute(objc_msgSend as *const c_void);
    let cls = class("NSFont") as Id;
    if cls.is_null() {
        return std::ptr::null_mut();
    }
    let font = f(cls, sel("systemFontOfSize:"), size);
    if !font.is_null() {
        return font;
    }
    f(cls, sel("userFontOfSize:"), size)
}

/// Return a non-nil grayscale `NSColor`, or null if AppKit cannot vend one.
unsafe fn gray_color(gray: f64) -> Id {
    let f: extern "C" fn(Id, Sel, f64, f64) -> Id =
        std::mem::transmute(objc_msgSend as *const c_void);
    let cls = class("NSColor") as Id;
    if cls.is_null() {
        return std::ptr::null_mut();
    }
    f(cls, sel("colorWithCalibratedWhite:alpha:"), gray, 1.0)
}

/// Build an attributes NSDictionary with a system font at `size` and a white
/// (or given gray) foreground color. Returns an autoreleased dictionary id, or
/// null if no valid attributes could be built (caller skips drawing).
///
/// This deliberately avoids `+[NSDictionary dictionaryWithObjectsAndKeys:]`.
/// That method is variadic, and calling a variadic Objective-C method through a
/// fixed-arity `extern "C" fn` transmute puts the arguments in the wrong place
/// under the arm64 calling convention (variadic args go on the stack, not in
/// registers). The old code did exactly that, so the method read garbage,
/// missed the nil terminator, and raised NSInvalidArgumentException on the first
/// window paint. Instead use the non-variadic
/// `+[NSDictionary dictionaryWithObjects:forKeys:count:]`, which has a stable
/// fixed ABI, and only pass entries whose values are non-nil.
unsafe fn text_attributes(size: f64, gray: f64) -> Id {
    let font = system_font(size);
    let color = gray_color(gray);

    // Attribute-name keys. The exported AppKit constants NSFontAttributeName and
    // NSForegroundColorAttributeName are NSStrings whose literal values are
    // "NSFont" and "NSColor" respectively.
    let k_font = ns_string("NSFont");
    let k_color = ns_string("NSColor");

    // Collect only non-nil (value, key) pairs so no nil ever enters the array.
    let mut objects: [Id; 2] = [std::ptr::null_mut(); 2];
    let mut keys: [Id; 2] = [std::ptr::null_mut(); 2];
    let mut n: usize = 0;
    if !font.is_null() && !k_font.is_null() {
        objects[n] = font;
        keys[n] = k_font;
        n += 1;
    }
    if !color.is_null() && !k_color.is_null() {
        objects[n] = color;
        keys[n] = k_color;
        n += 1;
    }
    if n == 0 {
        return std::ptr::null_mut();
    }

    // +[NSDictionary dictionaryWithObjects:forKeys:count:] (non-variadic).
    let f_dict: extern "C" fn(Id, Sel, *const Id, *const Id, usize) -> Id =
        std::mem::transmute(objc_msgSend as *const c_void);
    f_dict(
        class("NSDictionary") as Id,
        sel("dictionaryWithObjects:forKeys:count:"),
        objects.as_ptr(),
        keys.as_ptr(),
        n,
    )
}

/// Draw `text` at `(x, y)` (view coordinates, lower-left origin) with the given
/// font size and gray level. Uses NSString's AppKit text drawing, which sets up
/// Core Text under the hood. If the attributes dictionary cannot be built (a nil
/// font/color), the label is skipped rather than crashing the whole paint.
unsafe fn draw_text(text: &str, x: f64, y: f64, size: f64, gray: f64) {
    let ns = ns_string(text);
    if ns.is_null() {
        return;
    }
    let attrs = text_attributes(size, gray);
    if attrs.is_null() {
        return;
    }
    let point = CGPoint { x, y };
    let f: extern "C" fn(Id, Sel, CGPoint, Id) =
        std::mem::transmute(objc_msgSend as *const c_void);
    f(ns, sel("drawAtPoint:withAttributes:"), point, attrs);
}

// ---------------------------------------------------------------------------
// Overlays: controls hint + thumbnail navigator
// ---------------------------------------------------------------------------

/// The lines shown in the lower-left controls hint (windowed mode only).
const HINT_LINES: [&str; 4] = [
    "< >  slides",
    "+ -  zoom",
    "F    fullscreen",
    "Esc  exit",
];

/// Draw a small, unobtrusive controls hint in the lower-left corner.
unsafe fn draw_controls_hint(ctx: CgContextRef, bounds: CGRect) {
    let line_h = 15.0;
    let pad = 8.0;
    let box_w = 128.0;
    let box_h = pad * 2.0 + line_h * HINT_LINES.len() as f64;
    let margin = 12.0;
    let bx = bounds.origin.x + margin;
    let by = bounds.origin.y + margin;

    // Translucent dark rounded-ish panel (plain rect; subtle).
    CGContextSetRGBFillColor(ctx, 0.0, 0.0, 0.0, 0.55);
    CGContextFillRect(
        ctx,
        CGRect {
            origin: CGPoint { x: bx, y: by },
            size: CGSize {
                width: box_w,
                height: box_h,
            },
        },
    );

    // Lines, top-to-bottom.
    for (i, line) in HINT_LINES.iter().enumerate() {
        let ty = by + box_h - pad - line_h - i as f64 * line_h + 2.0;
        draw_text(line, bx + pad, ty, 11.0, 0.9);
    }
}

/// Draw the left-edge thumbnail navigator panel with per-thumbnail page numbers
/// and an overall "current / total" label. Renders thumbnails lazily.
unsafe fn draw_thumbnail_panel(ctx: CgContextRef, bounds: CGRect, st: &mut ViewerState) {
    let count = st.page_count();
    if count == 0 {
        return;
    }
    let vh = bounds.size.height;

    // Panel backdrop.
    CGContextSetRGBFillColor(ctx, 0.08, 0.08, 0.08, 0.92);
    CGContextFillRect(
        ctx,
        CGRect {
            origin: CGPoint {
                x: bounds.origin.x,
                y: bounds.origin.y,
            },
            size: CGSize {
                width: PANEL_WIDTH,
                height: vh,
            },
        },
    );

    // Keep the current page visible: adjust scroll so its row is on screen.
    let content_h = thumb_content_height(count);
    let max_scroll = (content_h - vh).max(0.0);
    let cur_top = PANEL_PADDING + st.page as f64 * THUMB_ROW_HEIGHT;
    if cur_top - st.panel_scroll < PANEL_PADDING {
        st.panel_scroll = (cur_top - PANEL_PADDING).max(0.0);
    } else if cur_top + THUMB_ROW_HEIGHT - st.panel_scroll > vh {
        st.panel_scroll = (cur_top + THUMB_ROW_HEIGHT - vh).min(max_scroll).max(0.0);
    }
    st.panel_scroll = st.panel_scroll.min(max_scroll).max(0.0);
    let scroll = st.panel_scroll;

    let current = st.page;

    // Ensure thumbnail storage sized to the page count.
    if st.thumbnails.len() != count {
        st.thumbnails = (0..count).map(|_| None).collect();
    }

    for i in 0..count {
        let r = thumb_rect(i, vh, scroll);
        // Skip rows fully outside the view.
        if r.origin.y + r.size.height < bounds.origin.y - THUMB_ROW_HEIGHT
            || r.origin.y > bounds.origin.y + vh
        {
            continue;
        }

        // Lazily render this thumbnail if not cached.
        if st.thumbnails[i].is_none() {
            if let Phase::Ready { doc, .. } = &st.phase {
                if let Ok(bmp) = doc.render_page(i, 0.35) {
                    st.thumbnails[i] = Some(Thumbnail {
                        page: i,
                        bitmap: bmp,
                    });
                }
            }
        }

        // White frame behind thumbnail.
        CGContextSetRGBFillColor(ctx, 1.0, 1.0, 1.0, 1.0);
        CGContextFillRect(ctx, r);
        if let Some(thumb) = &st.thumbnails[i] {
            draw_bitmap_in_rect(ctx, r, &thumb.bitmap);
            let _ = thumb.page;
        }

        // Highlight the current slide with an accent border.
        if i == current {
            CGContextSetRGBStrokeColor(ctx, 0.25, 0.6, 1.0, 1.0);
            CGContextSetLineWidth(ctx, 3.0);
            CGContextStrokeRect(ctx, r);
        } else {
            CGContextSetRGBStrokeColor(ctx, 0.4, 0.4, 0.4, 1.0);
            CGContextSetLineWidth(ctx, 1.0);
            CGContextStrokeRect(ctx, r);
        }

        // Per-thumbnail page number just below the image.
        let label = format!("{}", i + 1);
        let gray = if i == current { 1.0 } else { 0.75 };
        draw_text(&label, r.origin.x + 2.0, r.origin.y - 17.0, 11.0, gray);
    }

    // Overall "current / total" header at the top of the panel.
    let header = format!("{} / {}", current + 1, count);
    draw_text(
        &header,
        bounds.origin.x + PANEL_PADDING,
        bounds.origin.y + vh - 18.0,
        13.0,
        1.0,
    );
}

/// Show a short text message in the window title bar region by setting the
/// window title. Full text layout is overkill for the two transient states
/// (converting / error), and the window title is always visible.
unsafe fn draw_message(window: Id, msg: &str) {
    set_window_title(window, msg);
}

/// Read a view's `bounds` rect.
unsafe fn view_bounds(view: Id) -> CGRect {
    let f: extern "C" fn(Id, Sel) -> CGRect = std::mem::transmute(objc_msgSend as *const c_void);
    f(view, sel("bounds"))
}

/// Mark the view dirty so AppKit redraws it.
unsafe fn set_needs_display(view: Id) {
    msg_send_void_bool(view, sel("setNeedsDisplay:"), true);
}

// ---------------------------------------------------------------------------
// NSString helpers
// ---------------------------------------------------------------------------

unsafe fn ns_string(s: &str) -> Id {
    let c = CString::new(s).unwrap();
    let f: extern "C" fn(Id, Sel, *const i8) -> Id =
        std::mem::transmute(objc_msgSend as *const c_void);
    f(
        class("NSString") as Id,
        sel("stringWithUTF8String:"),
        c.as_ptr(),
    )
}

/// First character of an NSString (`charactersIgnoringModifiers`), if any.
unsafe fn ns_string_first_char(s: Id) -> Option<char> {
    if s.is_null() {
        return None;
    }
    let len = msg_send_u64(s, sel("length"));
    if len == 0 {
        return None;
    }
    // characterAtIndex: returns unichar (u16).
    let f: extern "C" fn(Id, Sel, u64) -> u16 =
        std::mem::transmute(objc_msgSend as *const c_void);
    let ch = f(s, sel("characterAtIndex:"), 0);
    char::from_u32(ch as u32)
}

unsafe fn set_window_title(window: Id, title: &str) {
    let ns = ns_string(title);
    msg_send_void_id(window, sel("setTitle:"), ns);
}

// ---------------------------------------------------------------------------
// Fullscreen
// ---------------------------------------------------------------------------

unsafe fn is_fullscreen(window: Id) -> bool {
    // styleMask & NSWindowStyleMaskFullScreen (1<<14).
    let f: extern "C" fn(Id, Sel) -> u64 = std::mem::transmute(objc_msgSend as *const c_void);
    let mask = f(window, sel("styleMask"));
    (mask & (1 << 14)) != 0
}

unsafe fn toggle_fullscreen(window: Id) {
    msg_send_void_id(window, sel("toggleFullScreen:"), std::ptr::null_mut());
    if let Some(g) = globals() {
        let mut st = g.state.lock().unwrap();
        st.fullscreen = is_fullscreen(window);
    }
}

// ---------------------------------------------------------------------------
// Application delegate (Finder "Open With" / double-click support)
// ---------------------------------------------------------------------------

/// Conversion entry point. A plain function pointer (not a closure) so it can
/// be stored in a global and called from both the CLI launch and the AppKit
/// `application:openFile:` delegate callback.
type ConvertFn = fn(&std::path::Path) -> Result<PathBuf, String>;

/// Stored so the delegate can kick off conversion for a Finder-opened file.
static mut CONVERT_FN: Option<ConvertFn> = None;

/// `-[OpenPptxAppDelegate application:openFile:]` -> BOOL.
///
/// Finder calls this when the user double-clicks a `.pptx` or picks the app via
/// "Open With". The path is handed to the same convert/open pipeline the CLI
/// uses. Returns YES to report the file was handled.
extern "C" fn application_open_file(_this: Id, _cmd: Sel, _app: Id, filename: Id) -> bool {
    unsafe {
        let path = match ns_string_to_path(filename) {
            Some(p) => p,
            None => return false,
        };
        open_path(&path);
        true
    }
}

/// `-[OpenPptxAppDelegate application:openFiles:]` for multi-file opens.
/// open-pptx is a single-window viewer, so it opens the first file and
/// acknowledges the request.
extern "C" fn application_open_files(_this: Id, _cmd: Sel, app: Id, filenames: Id) {
    unsafe {
        if !filenames.is_null() {
            let n = msg_send_u64(filenames, sel("count"));
            if n > 0 {
                let f: extern "C" fn(Id, Sel, u64) -> Id =
                    std::mem::transmute(objc_msgSend as *const c_void);
                let first = f(filenames, sel("objectAtIndex:"), 0);
                if let Some(path) = ns_string_to_path(first) {
                    open_path(&path);
                }
            }
        }
        // NSApplicationDelegateReplySuccess == 0.
        let f: extern "C" fn(Id, Sel, u64) = std::mem::transmute(objc_msgSend as *const c_void);
        f(app, sel("replyToOpenOrPrint:"), 0);
    }
}

/// Convert an NSString* file path into a Rust `PathBuf`.
unsafe fn ns_string_to_path(ns: Id) -> Option<PathBuf> {
    if ns.is_null() {
        return None;
    }
    let f: extern "C" fn(Id, Sel) -> *const i8 =
        std::mem::transmute(objc_msgSend as *const c_void);
    let c = f(ns, sel("UTF8String"));
    if c.is_null() {
        return None;
    }
    let s = std::ffi::CStr::from_ptr(c).to_string_lossy().into_owned();
    Some(PathBuf::from(s))
}

/// Start (or restart) the viewer pipeline for `path`: update the title, reset
/// to a converting state, and spawn the background conversion.
fn open_path(path: &Path) {
    let convert = match unsafe { CONVERT_FN } {
        Some(f) => f,
        None => return,
    };
    let title = path
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "open-pptx".to_string());

    unsafe {
        if let Some(g) = globals() {
            {
                let mut st = g.state.lock().unwrap();
                st.phase = Phase::Converting;
                st.page = 0;
                st.thumbnails.clear();
                st.panel_scroll = 0.0;
            }
            set_window_title(g.window, &format!("{title} - Converting..."));
            set_needs_display(g.view);
        }
    }

    spawn_conversion(path.to_path_buf(), title, convert);
}

/// Register (once) an AppDelegate class and attach an instance so Finder file
/// opens are delivered.
unsafe fn install_app_delegate(app: Id) {
    let existing = class("OpenPptxAppDelegate");
    let cls = if existing.is_null() {
        let superclass = class("NSObject");
        let name = CString::new("OpenPptxAppDelegate").unwrap();
        let c = objc_allocateClassPair(superclass, name.as_ptr(), 0);

        // application:openFile: -> B@:@@
        let of_types = CString::new("B@:@@").unwrap();
        class_addMethod(
            c,
            sel("application:openFile:"),
            application_open_file as *const c_void,
            of_types.as_ptr(),
        );
        // application:openFiles: -> v@:@@
        let ofs_types = CString::new("v@:@@").unwrap();
        class_addMethod(
            c,
            sel("application:openFiles:"),
            application_open_files as *const c_void,
            ofs_types.as_ptr(),
        );
        objc_registerClassPair(c);
        c
    } else {
        existing
    };

    let delegate = msg_send_id(cls as Id, sel("new"));
    msg_send_void_id(app, sel("setDelegate:"), delegate);
}

// ---------------------------------------------------------------------------
// Public entry point
// ---------------------------------------------------------------------------

/// Launch the viewer window. If `pptx` is `Some`, conversion starts
/// immediately; otherwise the window waits for a file delivered by Finder via
/// the application delegate (`application:openFile:`). `convert` is the
/// FEAT-001 pipeline that returns the cached/produced PDF path.
///
/// Conversion runs on a background thread so the window appears immediately and
/// stays responsive. Returns when the user quits the app.
pub fn run(pptx: Option<&Path>, convert: ConvertFn) {
    let state: SharedState = Arc::new(Mutex::new(ViewerState::new()));
    let title = pptx
        .and_then(|p| p.file_name())
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "open-pptx".to_string());

    unsafe {
        CONVERT_FN = Some(convert);

        // NSApplication shared instance, regular activation policy.
        let app = msg_send_id(class("NSApplication") as Id, sel("sharedApplication"));
        let f_policy: extern "C" fn(Id, Sel, i64) -> bool =
            std::mem::transmute(objc_msgSend as *const c_void);
        f_policy(app, sel("setActivationPolicy:"), NS_APP_ACTIVATION_POLICY_REGULAR);

        install_app_delegate(app);

        // Window frame.
        let frame = CGRect {
            origin: CGPoint { x: 0.0, y: 0.0 },
            size: CGSize {
                width: 1024.0,
                height: 768.0,
            },
        };

        let window: Id = {
            let alloc = msg_send_id(class("NSWindow") as Id, sel("alloc"));
            let f: extern "C" fn(Id, Sel, CGRect, u64, u64, bool) -> Id =
                std::mem::transmute(objc_msgSend as *const c_void);
            f(
                alloc,
                sel("initWithContentRect:styleMask:backing:defer:"),
                frame,
                NS_WINDOW_STYLE_MASK,
                NS_BACKING_STORE_BUFFERED,
                false,
            )
        };

        let initial_title = if pptx.is_some() {
            format!("{title} - Converting...")
        } else {
            "open-pptx - open a .pptx".to_string()
        };
        set_window_title(window, &initial_title);

        // Register the SlideView subclass of NSView.
        let view_class = register_view_class();
        let view: Id = {
            let alloc = msg_send_id(view_class as Id, sel("alloc"));
            let f: extern "C" fn(Id, Sel, CGRect) -> Id =
                std::mem::transmute(objc_msgSend as *const c_void);
            f(alloc, sel("initWithFrame:"), frame)
        };

        msg_send_void_id(window, sel("setContentView:"), view);
        msg_send_void_id(window, sel("makeFirstResponder:"), view);
        msg_send_void_id(window, sel("makeKeyAndOrderFront:"), std::ptr::null_mut());
        // Receive mouseMoved: events without requiring a click first.
        msg_send_void_bool(window, sel("setAcceptsMouseMovedEvents:"), true);
        msg_send_void_bool(app, sel("activateIgnoringOtherApps:"), true);

        GLOBALS = Some(Globals {
            state: Arc::clone(&state),
            view,
            window,
        });

        // If a file was given on the command line, start converting it now.
        if let Some(p) = pptx {
            spawn_conversion(p.to_path_buf(), title, convert);
        }

        // Run the main event loop. This blocks until the app terminates.
        msg_send_void(app, sel("run"));
    }
}

/// Spawn a background thread that converts `pptx`, opens the PDF, and flips the
/// shared state to `Ready` (or `Error`), then refreshes the window.
fn spawn_conversion(pptx: PathBuf, title: String, convert: ConvertFn) {
    let bg_state = match unsafe { globals() } {
        Some(g) => Arc::clone(&g.state),
        None => return,
    };
    std::thread::spawn(move || {
        let result = convert(&pptx);
        match result {
            Ok(pdf_path) => match Document::open(&pdf_path) {
                Ok(doc) => {
                    let count = doc.page_count();
                    let mut st = bg_state.lock().unwrap();
                    st.phase = Phase::Ready {
                        doc,
                        page_count: count,
                        current: None,
                    };
                    st.thumbnails = (0..count).map(|_| None).collect();
                    drop(st);
                    post_refresh(&title, count);
                }
                Err(e) => {
                    set_error(&bg_state, format!("Failed to open converted PDF: {e}"));
                    post_refresh(&title, 0);
                }
            },
            Err(msg) => {
                set_error(&bg_state, msg);
                post_refresh(&title, 0);
            }
        }
    });
}

/// Store an error message in the shared state.
fn set_error(state: &SharedState, msg: String) {
    let mut st = state.lock().unwrap();
    st.phase = Phase::Error(msg);
}

/// Ask the main thread to update the title and redraw once conversion settles.
///
/// Called from the background thread, so it hops to the main thread via
/// `performSelectorOnMainThread:` semantics using a dispatch to the main queue.
fn post_refresh(title: &str, page_count: usize) {
    unsafe {
        // Update title text to reflect readiness/error, then redraw.
        if let Some(g) = globals() {
            let st = g.state.lock().unwrap();
            let new_title = match &st.phase {
                Phase::Ready { .. } => {
                    if page_count > 0 {
                        format!("{title} - 1 / {page_count}")
                    } else {
                        title.to_string()
                    }
                }
                Phase::Error(_) => format!("{title} - error"),
                Phase::Converting => format!("{title} - Converting..."),
            };
            drop(st);
            dispatch_main_refresh(g.window, g.view, new_title);
        }
    }
}

/// Dispatch a title update + redraw onto the main queue so AppKit state is only
/// touched on the main thread.
unsafe fn dispatch_main_refresh(window: Id, view: Id, title: String) {
    // Use libdispatch to run a closure on the main queue.
    extern "C" {
        fn dispatch_async_f(
            queue: *mut c_void,
            context: *mut c_void,
            work: extern "C" fn(*mut c_void),
        );
        static _dispatch_main_q: c_void;
    }

    struct Payload {
        window: Id,
        view: Id,
        title: String,
    }

    extern "C" fn work(ctx: *mut c_void) {
        unsafe {
            let payload = Box::from_raw(ctx as *mut Payload);
            set_window_title(payload.window, &payload.title);
            set_needs_display(payload.view);
        }
    }

    let payload = Box::new(Payload {
        window,
        view,
        title,
    });
    let ctx = Box::into_raw(payload) as *mut c_void;
    let main_q = &_dispatch_main_q as *const c_void as *mut c_void;
    dispatch_async_f(main_q, ctx, work);
}

/// Register (once) an NSView subclass named "SlideView" with our callbacks.
unsafe fn register_view_class() -> Class {
    let existing = class("SlideView");
    if !existing.is_null() {
        return existing;
    }
    let superclass = class("NSView");
    let name = CString::new("SlideView").unwrap();
    let cls = objc_allocateClassPair(superclass, name.as_ptr(), 0);

    // drawRect: -> v@:{CGRect}
    let draw_types = CString::new("v@:{CGRect={CGPoint=dd}{CGSize=dd}}").unwrap();
    class_addMethod(
        cls,
        sel("drawRect:"),
        draw_rect as *const c_void,
        draw_types.as_ptr(),
    );

    // keyDown: -> v@:@
    let key_types = CString::new("v@:@").unwrap();
    class_addMethod(
        cls,
        sel("keyDown:"),
        key_down as *const c_void,
        key_types.as_ptr(),
    );

    // acceptsFirstResponder -> B@:
    let afr_types = CString::new("B@:").unwrap();
    class_addMethod(
        cls,
        sel("acceptsFirstResponder"),
        accepts_first_responder as *const c_void,
        afr_types.as_ptr(),
    );

    // Mouse tracking methods -> v@:@ (take an NSEvent).
    let event_types = CString::new("v@:@").unwrap();
    class_addMethod(
        cls,
        sel("mouseMoved:"),
        mouse_moved as *const c_void,
        event_types.as_ptr(),
    );
    class_addMethod(
        cls,
        sel("mouseEntered:"),
        mouse_moved as *const c_void,
        event_types.as_ptr(),
    );
    class_addMethod(
        cls,
        sel("mouseExited:"),
        mouse_exited as *const c_void,
        event_types.as_ptr(),
    );
    class_addMethod(
        cls,
        sel("mouseDown:"),
        mouse_down as *const c_void,
        event_types.as_ptr(),
    );

    // updateTrackingAreas -> v@:
    let uta_types = CString::new("v@:").unwrap();
    class_addMethod(
        cls,
        sel("updateTrackingAreas"),
        update_tracking_areas as *const c_void,
        uta_types.as_ptr(),
    );

    objc_registerClassPair(cls);
    cls
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn zoom_bucket_is_stable() {
        assert_eq!(zoom_bucket(1.0), 100);
        assert_eq!(zoom_bucket(1.25), 125);
        assert_eq!(zoom_bucket(0.25), 25);
    }

    #[test]
    fn zoom_in_clamps_at_max() {
        let mut st = ViewerState::new();
        st.phase = Phase::Converting;
        st.zoom = MAX_ZOOM;
        // No Ready phase, but zoom math should still clamp and report no change.
        assert!(!zoom_in(&mut st));
        assert!((st.zoom - MAX_ZOOM).abs() < f32::EPSILON);
    }

    #[test]
    fn zoom_out_clamps_at_min() {
        let mut st = ViewerState::new();
        st.zoom = MIN_ZOOM;
        assert!(!zoom_out(&mut st));
        assert!((st.zoom - MIN_ZOOM).abs() < f32::EPSILON);
    }

    #[test]
    fn zoom_in_then_out_returns_near_start() {
        let mut st = ViewerState::new();
        st.zoom = 1.0;
        assert!(zoom_in(&mut st));
        assert!(st.zoom > 1.0);
        assert!(zoom_out(&mut st));
        assert!((st.zoom - 1.0).abs() < 0.01);
    }

    #[test]
    fn paging_requires_ready_phase() {
        let mut st = ViewerState::new();
        // Converting phase: paging is a no-op.
        assert!(!next_page(&mut st));
        assert!(!prev_page(&mut st));
        assert_eq!(st.page, 0);
    }

    #[test]
    fn left_hot_region_uses_narrow_strip_when_hidden() {
        // When the panel is hidden, only the narrow strip triggers it.
        assert!(in_left_hot_region(10.0, false));
        assert!(in_left_hot_region(LEFT_HOT_REGION, false));
        assert!(!in_left_hot_region(LEFT_HOT_REGION + 1.0, false));
        assert!(!in_left_hot_region(-1.0, false));
    }

    #[test]
    fn left_hot_region_stays_open_across_panel_width() {
        // Once open, the whole panel width keeps it open (no flicker).
        assert!(in_left_hot_region(PANEL_WIDTH - 1.0, true));
        assert!(in_left_hot_region(PANEL_WIDTH, true));
        assert!(!in_left_hot_region(PANEL_WIDTH + 1.0, true));
    }

    #[test]
    fn thumb_rects_are_ordered_top_to_bottom() {
        let vh = 800.0;
        let r0 = thumb_rect(0, vh, 0.0);
        let r1 = thumb_rect(1, vh, 0.0);
        let r2 = thumb_rect(2, vh, 0.0);
        // Row 0 is highest on screen (largest y with lower-left origin).
        assert!(r0.origin.y > r1.origin.y);
        assert!(r1.origin.y > r2.origin.y);
        // Each row drops by exactly one row height.
        assert!((r0.origin.y - r1.origin.y - THUMB_ROW_HEIGHT).abs() < 0.001);
        // Thumbnails sit inside the panel width.
        assert!(r0.origin.x >= 0.0);
        assert!(r0.origin.x + r0.size.width <= PANEL_WIDTH);
    }

    #[test]
    fn thumb_hit_test_matches_the_drawn_rect() {
        let vh = 800.0;
        let count = 5;
        // A point in the middle of row 2's image must hit page index 2.
        let r = thumb_rect(2, vh, 0.0);
        let cx = r.origin.x + r.size.width / 2.0;
        let cy = r.origin.y + r.size.height / 2.0;
        assert_eq!(thumb_hit_test(cx, cy, count, vh, 0.0), Some(2));
    }

    #[test]
    fn thumb_hit_test_rejects_points_outside_panel() {
        let vh = 800.0;
        // x beyond the panel width is never a hit.
        assert_eq!(thumb_hit_test(PANEL_WIDTH + 5.0, 700.0, 5, vh, 0.0), None);
        // Negative x is never a hit.
        assert_eq!(thumb_hit_test(-2.0, 700.0, 5, vh, 0.0), None);
    }

    #[test]
    fn thumb_content_height_grows_with_count() {
        assert!(thumb_content_height(10) > thumb_content_height(3));
        // Zero pages is just the padding.
        assert!((thumb_content_height(0) - PANEL_PADDING * 2.0).abs() < 0.001);
    }

    #[test]
    fn page_count_is_zero_until_ready() {
        let st = ViewerState::new();
        assert_eq!(st.page_count(), 0);
    }

    // Exercises the text-attributes builder off the draw loop. The on-screen
    // labels (controls hint + thumbnail page numbers) call text_attributes()
    // during drawRect:; building the NSDictionary of attributes is what crashed
    // on a real display when it went through the variadic
    // dictionaryWithObjectsAndKeys:. This test asserts the fixed builder returns
    // a usable dictionary without a window, so the failure mode is caught here
    // instead of only on first paint.
    #[test]
    fn text_attributes_builds_a_valid_dictionary() {
        unsafe {
            // A font and color are available on any macOS test host, so the
            // dictionary must be non-null and contain both attributes.
            let attrs = text_attributes(13.0, 1.0);
            assert!(!attrs.is_null(), "attributes dictionary must not be nil");

            let count = msg_send_u64(attrs, sel("count"));
            assert_eq!(count, 2, "expected font + foreground color attributes");

            // The stored font/color must be the non-nil objects we put in.
            let font = objectforkey(attrs, ns_string("NSFont"));
            let color = objectforkey(attrs, ns_string("NSColor"));
            assert!(!font.is_null(), "font attribute must be present");
            assert!(!color.is_null(), "color attribute must be present");
        }
    }

    #[test]
    fn system_font_is_non_nil() {
        unsafe {
            assert!(!system_font(12.0).is_null());
            assert!(!gray_color(0.9).is_null());
        }
    }

    // -[NSDictionary objectForKey:] helper, test-only.
    unsafe fn objectforkey(dict: Id, key: Id) -> Id {
        let f: extern "C" fn(Id, Sel, Id) -> Id =
            std::mem::transmute(objc_msgSend as *const c_void);
        f(dict, sel("objectForKey:"), key)
    }
}
