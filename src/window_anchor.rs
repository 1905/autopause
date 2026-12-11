//! Keeps the menu-bar popover hanging from its top edge when its height changes.
//!
//! GPUI's `Window::resize` calls `-[NSWindow setContentSize:]`. AppKit keeps the
//! bottom-left corner fixed for that call, so a taller popover grows upward into
//! the menu bar. The functions here set the whole frame instead and keep the top
//! edge where it is: the popover grows and shrinks downward only.

use gpui_kit::{App, Window};
use objc2::msg_send;
use objc2::rc::Retained;
use objc2::runtime::{AnyObject, Bool};
use objc2_app_kit::{NSView, NSWindow};
use objc2_foundation::{NSPoint, NSRect, NSSize};
use raw_window_handle::{HasWindowHandle, RawWindowHandle};

/// Matches the popover panel's `rounded(px(12.0))` border radius so AppKit clips
/// the native window layer cleanly with zero square corner bleed.
const POPOVER_CORNER_RADIUS: f64 = 12.0;

/// Clips the native `NSWindow`'s content view layer to match the 12 px rounded popover.
pub fn apply_rounded_window_clip(window: &Window) {
    let Some(ns_window) = native_window(window) else {
        return;
    };
    clip_window_corners(&ns_window);
}

/// Changes the content height of `window` and keeps its top edge fixed.
///
/// The frame change runs on the next main-loop turn, outside the current GPUI
/// update. AppKit sends `windowDidResize:` synchronously from `setFrame:display:`,
/// and GPUI handles that notification with an `App` update of its own.
pub fn set_content_height_pinned_top(window: &Window, height: f32, cx: &mut App) {
    let Some(ns_window) = native_window(window) else {
        log::warn!("Popover has no native NSWindow; height stays as is");
        return;
    };
    let handle = window.window_handle();
    cx.spawn(async move |cx| {
        let still_open = cx.update(|cx| cx.windows().contains(&handle));
        if still_open && ns_window.isVisible() {
            apply_pinned_top_height(&ns_window, f64::from(height));
        }
    })
    .detach();
}

fn native_window(window: &Window) -> Option<Retained<NSWindow>> {
    let handle = HasWindowHandle::window_handle(window).ok()?;
    let RawWindowHandle::AppKit(appkit) = handle.as_raw() else {
        return None;
    };
    // SAFETY: GPUI hands out a pointer to the live `NSView` that backs this window,
    // and `Window` is only reachable on the main thread.
    let view: &NSView = unsafe { appkit.ns_view.cast::<NSView>().as_ref() };
    view.window()
}

fn apply_pinned_top_height(ns_window: &NSWindow, content_height: f64) {
    let frame = ns_window.frame();
    let content = ns_window.contentRectForFrameRect(frame);
    let chrome_height = frame.size.height - content.size.height;
    let (origin_y, frame_height) = pinned_top_frame(
        frame.origin.y,
        frame.size.height,
        content_height + chrome_height,
    );
    if (frame_height - frame.size.height).abs() < 0.5 {
        return;
    }
    let new_frame = NSRect::new(
        NSPoint::new(frame.origin.x, origin_y),
        NSSize::new(frame.size.width, frame_height),
    );
    ns_window.setFrame_display(new_frame, true);
    clip_window_corners(ns_window);
    // The window is transparent around the rounded panel: its shadow follows the
    // painted shape and must be rebuilt for the new height.
    ns_window.invalidateShadow();
}

fn clip_window_corners(ns_window: &NSWindow) {
    if let Some(content_view) = ns_window.contentView() {
        content_view.setWantsLayer(true);
        unsafe {
            let layer: *mut AnyObject = msg_send![&*content_view, layer];
            if !layer.is_null() {
                let _: () = msg_send![layer, setCornerRadius: POPOVER_CORNER_RADIUS];
                let _: () = msg_send![layer, setMasksToBounds: Bool::YES];
            }
        }
    }
}

/// Returns the `(origin_y, height)` of a frame that has `new_height` and the same
/// top edge. AppKit's origin is the bottom-left corner with the y axis pointing up.
fn pinned_top_frame(origin_y: f64, height: f64, new_height: f64) -> (f64, f64) {
    let top = origin_y + height;
    (top - new_height, new_height)
}

#[cfg(test)]
mod tests {
    use super::pinned_top_frame;

    #[test]
    fn growing_moves_the_origin_down_and_keeps_the_top() {
        let (origin_y, height) = pinned_top_frame(600.0, 300.0, 420.0);
        assert_eq!(height, 420.0);
        assert_eq!(origin_y, 480.0);
        assert_eq!(origin_y + height, 900.0);
    }

    #[test]
    fn shrinking_moves_the_origin_up_and_keeps_the_top() {
        let (origin_y, height) = pinned_top_frame(480.0, 420.0, 300.0);
        assert_eq!(origin_y, 600.0);
        assert_eq!(origin_y + height, 900.0);
    }
}
