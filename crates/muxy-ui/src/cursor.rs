//! Mouse cursor control that GPUI has no style for.

/// Hides the mouse cursor until it moves again. GPUI 0.3 dropped
/// `CursorStyle::None`, which did this. On Linux it stays visible, beside the
/// remote screen's own: GPUI doesn't offer hiding it there.
pub fn hide_until_mouse_moves() {
    #[cfg(target_os = "macos")]
    objc2_app_kit::NSCursor::setHiddenUntilMouseMoves(true);
}
