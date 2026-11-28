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

/// State shared between the main thread (AppKit) and the conversion thread.
pub struct ViewerState {
    phase: Phase,
    page: usize,
    zoom: f32,
    fullscreen: bool,
}

impl ViewerState {
    fn new() -> Self {
        ViewerState {
            phase: Phase::Converting,
            page: 0,
            zoom: 1.0,
            fullscreen: false,
        }
    }
}

/// Discretize a zoom factor so the in-memory render cache has stable keys.
fn zoom_bucket(zoom: f32) -> i32 {
    (zoom * 100.0).round() as i32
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
// Public entry point
// ---------------------------------------------------------------------------

/// Launch the viewer window for `pptx`. Conversion runs on a background thread
/// so the window appears immediately in a "Converting..." state and becomes
/// interactive once the deck is ready. Returns when the user closes the app.
///
/// `convert`: the FEAT-001 pipeline that returns the cached/produced PDF path.
pub fn run<F>(pptx: &Path, convert: F)
where
    F: FnOnce(&Path) -> Result<PathBuf, String> + Send + 'static,
{
    let state: SharedState = Arc::new(Mutex::new(ViewerState::new()));
    let title = pptx
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "open-pptx".to_string());

    unsafe {
        // NSApplication shared instance, regular activation policy.
        let app = msg_send_id(class("NSApplication") as Id, sel("sharedApplication"));
        let f_policy: extern "C" fn(Id, Sel, i64) -> bool =
            std::mem::transmute(objc_msgSend as *const c_void);
        f_policy(app, sel("setActivationPolicy:"), NS_APP_ACTIVATION_POLICY_REGULAR);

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

        set_window_title(window, &format!("{title} - Converting..."));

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
        msg_send_void_bool(app, sel("activateIgnoringOtherApps:"), true);

        GLOBALS = Some(Globals {
            state: Arc::clone(&state),
            view,
            window,
        });

        // Kick off conversion on a background thread.
        let bg_state = Arc::clone(&state);
        let pptx_owned = pptx.to_path_buf();
        let title_for_bg = title.clone();
        std::thread::spawn(move || {
            let result = convert(&pptx_owned);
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
                        drop(st);
                        post_refresh(&title_for_bg, count);
                    }
                    Err(e) => {
                        set_error(&bg_state, format!("Failed to open converted PDF: {e}"));
                        post_refresh(&title_for_bg, 0);
                    }
                },
                Err(msg) => {
                    set_error(&bg_state, msg);
                    post_refresh(&title_for_bg, 0);
                }
            }
        });

        // Run the main event loop. This blocks until the app terminates.
        msg_send_void(app, sel("run"));
    }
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
}
