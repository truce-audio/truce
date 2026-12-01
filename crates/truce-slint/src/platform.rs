//! Platform bridging: custom Slint Platform + baseview window handle bridge.
//!
//! Implements `slint::platform::Platform` so Slint components can be created
//! without a native windowing backend. Rendering goes through Slint's
//! `SoftwareRenderer` to a pixel buffer that we blit via wgpu.

use std::cell::{Cell, RefCell};
use std::rc::Rc;

#[cfg(not(target_os = "ios"))]
use slint::platform::Clipboard;
use slint::platform::software_renderer::{
    MinimalSoftwareWindow, PremultipliedRgbaColor, RepaintBufferType,
};
use slint::platform::{Platform, PlatformError};

// Baseview parent-window bridge + wgpu surface constructor are
// desktop-only (iOS doesn't have baseview and creates its own
// CAMetalLayer-backed UIView in `editor_ios.rs`). `query_backing_scale`
// stays available on every target so the iOS path can read the
// UIScreen scale through the same helper.
#[cfg(not(target_os = "ios"))]
pub use truce_gui::platform::{ParentWindow, create_wgpu_surface};

pub use truce_gui::platform::query_backing_scale;

// Slint Platform - registered once per process

// Thread-local slot used to pass a pre-created `MinimalSoftwareWindow` to
// `create_window_adapter()`. Set this before creating a Slint component so
// the component attaches to our window (not a throwaway one).
thread_local! {
    static NEXT_WINDOW: RefCell<Option<Rc<MinimalSoftwareWindow>>> = const { RefCell::new(None) };
}

/// Full-frame repaint for the editor window. `ReusedBuffer` (partial
/// repaint) composites a `PopupWindow` into the retained buffer, so an
/// open popup is only as intact as the last partial repaint that covered
/// it. A plugin editor re-syncs its params from the host every frame, so
/// the region under an open menu keeps dirtying - and the stale popup
/// pixels get overdrawn by the window content beneath, bleeding through
/// the menu. Full repaint redraws the whole scene each frame, which
/// avoids that; the cost (~1.8ms -> ~4.7ms/frame on a 1120x694 editor)
/// sits well inside a 60fps budget.
const EDITOR_REPAINT_BUFFER: RepaintBufferType = RepaintBufferType::NewBuffer;

struct TrucePlatform;

/// The system clipboard behind Slint's copy and paste.
///
/// One context for the whole process, not one per editor. On X11 nothing
/// is copied anywhere: the copying client *owns* the selection and serves
/// every later paste itself, from copypasta's helper thread, until it lets
/// go. The Slint platform is thread-local, and baseview runs each X11
/// editor on its own thread, so a context held there was dropped - and the
/// copied text with it - when the editor closed. Held here, the selection
/// survives the editor; the helper thread lives until the host exits.
/// macOS and Windows hand the text to the system, so for them the
/// context's lifetime doesn't matter.
#[cfg(not(target_os = "ios"))]
mod clipboard {
    use std::sync::{Mutex, PoisonError};

    use copypasta::{ClipboardContext, ClipboardProvider};

    static CONTEXT: Mutex<Option<ClipboardContext>> = Mutex::new(None);

    type CopypastaResult<T> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

    /// Run `f` on the context, creating it on first use. A failure is
    /// logged at debug level and gives `None`: copy and paste fail
    /// quietly, but "paste does nothing" stays diagnosable.
    fn with<R>(op: &str, f: impl FnOnce(&mut ClipboardContext) -> CopypastaResult<R>) -> Option<R> {
        let mut slot = CONTEXT.lock().unwrap_or_else(PoisonError::into_inner);
        if slot.is_none() {
            // Creation can fail (no display); retry on the next call.
            match ClipboardContext::new() {
                Ok(context) => *slot = Some(context),
                Err(e) => {
                    log::debug!("clipboard unavailable for {op}: {e}");
                    return None;
                }
            }
        }
        f(slot.as_mut()?)
            .map_err(|e| log::debug!("clipboard {op} failed: {e}"))
            .ok()
    }

    pub(super) fn set(text: &str) {
        with("copy", |context| context.set_contents(text.to_owned()));
    }

    /// On X11 this blocks the editor thread for up to 3 s (copypasta's
    /// fixed timeout) when the selection's owner doesn't answer.
    pub(super) fn get() -> Option<String> {
        with("paste", ClipboardProvider::get_contents)
    }
}

impl Platform for TrucePlatform {
    fn create_window_adapter(
        &self,
    ) -> Result<Rc<dyn slint::platform::WindowAdapter>, PlatformError> {
        // Return the pre-created window if one was set, otherwise create a new one.
        let window = NEXT_WINDOW.with(|slot| slot.borrow_mut().take());
        Ok(window.unwrap_or_else(|| MinimalSoftwareWindow::new(EDITOR_REPAINT_BUFFER)))
    }

    #[cfg(not(target_os = "ios"))]
    fn set_clipboard_text(&self, text: &str, clipboard: Clipboard) {
        if matches!(clipboard, Clipboard::DefaultClipboard) {
            clipboard::set(text);
        }
    }

    #[cfg(not(target_os = "ios"))]
    fn clipboard_text(&self, clipboard: Clipboard) -> Option<String> {
        if matches!(clipboard, Clipboard::DefaultClipboard) {
            clipboard::get()
        } else {
            None
        }
    }
}

thread_local! {
    /// Per-thread outcome of the one-time `set_platform` attempt.
    ///
    /// `None` = haven't attempted yet, `Some(Ok(()))` = our `TrucePlatform`
    /// is the active platform on this thread (so the `NEXT_WINDOW`
    /// hand-off in `create_window_adapter` will fire), `Some(Err(()))` =
    /// another platform was already registered (Slint's `set_platform`
    /// is itself a `OnceCell` and refuses to be replaced) and our
    /// `create_window_adapter` override will never run on this thread.
    static PLATFORM_STATE: Cell<Option<Result<(), ()>>> = const { Cell::new(None) };
}

/// Ensure the custom Slint platform is registered on the calling thread.
///
/// Slint's `set_platform` is thread-local *and* one-shot: the first
/// successful call wins; subsequent calls - by us or anyone else
/// linking against the same `slint` runtime - return `Err`. We can't
/// recover from that, so the goal here is to record what actually
/// happened the first time `ensure_platform` ran on this thread and
/// stop trying. The retained `Some(Ok)` / `Some(Err)` distinction lets
/// diagnostic code tell "we own the platform" from "we're a guest on
/// someone else's".
///
/// Must be called on every thread that creates Slint components -
/// including the baseview render thread, not just the plugin thread.
/// Idempotent per thread.
pub fn ensure_platform() {
    PLATFORM_STATE.with(|state| {
        if state.get().is_some() {
            return;
        }
        if let Ok(()) = slint::platform::set_platform(Box::new(TrucePlatform)) {
            state.set(Some(Ok(())));
        } else {
            state.set(Some(Err(())));
            log::warn!(
                "[truce-slint] slint::platform::set_platform returned Err - \
                 another platform is already registered on this thread; the \
                 pre-attached MinimalSoftwareWindow handed off via NEXT_WINDOW \
                 won't be picked up by Component::new(), so the editor will \
                 render to a different window than the one we hold for blitting"
            );
        }
    });
}

/// Create a `MinimalSoftwareWindow` and register it so the next Slint
/// component creation attaches to it. Returns the window for rendering.
///
/// Call this immediately before `MyComponent::new()`. Panics if
/// `ensure_platform` failed on this thread (typically because some
/// other crate or earlier `slint::platform::set_platform` won the
/// per-thread one-shot first); in that scenario the
/// `NEXT_WINDOW` hand-off would silently *not* be picked up by the
/// active platform's `create_window_adapter`, and we'd end up
/// rendering to a different window than the one the handler holds for
/// blitting. The panic surfaces the failure at editor open time
/// instead of producing a black or stale frame at runtime.
///
/// # Panics
///
/// Panics if `ensure_platform` was never called on this thread, or
/// returned `Err` (another platform was registered first). Both
/// branches print a precise reason - the panic is preferred over a
/// black-frame failure mode at runtime.
#[must_use]
pub fn create_slint_window() -> Rc<MinimalSoftwareWindow> {
    PLATFORM_STATE.with(|state| match state.get() {
        Some(Ok(())) => {}
        Some(Err(())) => panic!(
            "[truce-slint] cannot create a Slint window - `ensure_platform` \
             returned Err on this thread (another platform was registered \
             first). The pre-attached MinimalSoftwareWindow handed off via \
             NEXT_WINDOW won't be picked up by Component::new(), so the \
             editor would render to the wrong window."
        ),
        None => panic!(
            "[truce-slint] cannot create a Slint window - `ensure_platform` \
             has not been called on this thread. Call it before creating \
             Slint components."
        ),
    });
    let window = MinimalSoftwareWindow::new(EDITOR_REPAINT_BUFFER);
    NEXT_WINDOW.with(|slot| *slot.borrow_mut() = Some(window.clone()));
    window
}

// Pixel buffer rendering helper

/// Per-α reciprocal table: `UNPREMUL_LUT[a] = floor((255 << 16) / a)`
/// for `a ∈ 1..=255`, slot `0` unused (the `α == 0` fast path skips
/// the lookup). Lets us replace the per-channel divide in
/// `render_to_rgba` with a multiply + shift, which is ~5-10× faster
/// on x86 (a 32-bit divide is ~20 cycles vs ~3 for a multiply).
///
/// Bit-for-bit-equivalent to the direct `(c * 255) / a` formulation
/// for `c ≤ a` (the premultiplied-alpha invariant):
/// `floor(c * floor(255 << 16 / a) / 65536) == floor(c * 255 / a)`,
/// since the LUT-side floor's drop is at most `(a-1) * c / (a * 65536)`
/// < `c / 65536` ≤ `255/65536 ≈ 0.004`, never enough to cross an
/// integer boundary.
const UNPREMUL_LUT: [u32; 256] = build_unpremul_lut();

const fn build_unpremul_lut() -> [u32; 256] {
    let mut lut = [0u32; 256];
    let mut a: u32 = 1;
    while a <= 255 {
        lut[a as usize] = (255u32 << 16) / a;
        a += 1;
    }
    lut
}

/// Render a `MinimalSoftwareWindow` to an RGBA pixel buffer.
///
/// Uses `PremultipliedRgbaColor` as the native pixel type. The returned
/// buffer is reused across frames, sized to `width * height * 4`.
// `(u32::from(channel) * inv_a) >> 16` is bounded in `[0, 255]` by the
// LUT shape; the `as u8` truncations are lossless.
#[allow(clippy::cast_possible_truncation)]
pub fn render_to_rgba(
    window: &MinimalSoftwareWindow,
    width: u32,
    height: u32,
    px_buf: &mut Vec<PremultipliedRgbaColor>,
    rgba_buf: &mut Vec<u8>,
) {
    let pixel_count = (width * height) as usize;
    px_buf.resize(pixel_count, PremultipliedRgbaColor::default());

    window.draw_if_needed(|renderer| {
        renderer.render(px_buf, width as usize);
    });

    // Un-premultiply Slint's premultiplied output before uploading.
    // The blit shader re-premultiplies in linear space, which is what
    // an `Rgba8UnormSrgb` texture + sRGB surface needs to draw
    // antialiased edges and translucent overlays at the correct
    // brightness. Slint premultiplies in sRGB byte space, so writing
    // those bytes directly would attenuate every alpha < 1 pixel by
    // sRGB(α) instead of α and render too dark on screen. Matches the
    // screenshot path's un-premultiplication so the live window and
    // reference PNGs agree on color.
    //
    // The translucent branch goes through `UNPREMUL_LUT` to avoid a
    // per-channel integer divide on every non-edge pixel - the divide
    // dominated this loop's CPU on a 600×400 editor at 2× scale
    // (480k pixels per frame, 3 divides each = 1.4M divides/frame).
    //
    // `clear` + `extend_from_slice` instead of `resize(..., 0)` +
    // index-write: the resize-with-fill seeds new bytes with a
    // sentinel that's never observed (every byte is overwritten on
    // the next line), but if it ever leaked through it'd be wrong in
    // a different way for each fill value (0 = transparent black,
    // 255 = opaque white), so we just don't write a sentinel at all.
    rgba_buf.clear();
    rgba_buf.reserve(pixel_count * 4);
    for px in px_buf.iter() {
        let bytes = if px.alpha == 0 {
            [0, 0, 0, 0]
        } else if px.alpha == 255 {
            [px.red, px.green, px.blue, 255]
        } else {
            let inv_a = UNPREMUL_LUT[px.alpha as usize];
            [
                ((u32::from(px.red) * inv_a) >> 16) as u8,
                ((u32::from(px.green) * inv_a) >> 16) as u8,
                ((u32::from(px.blue) * inv_a) >> 16) as u8,
                px.alpha,
            ]
        };
        rgba_buf.extend_from_slice(&bytes);
    }
}
