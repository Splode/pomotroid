//! Linux/X11 workaround for windows that freeze after being covered:
//! the interface is stuck while the timer keeps running.
//!
//! On X11 (including XWayland, which the AppImage always uses) GTK 3 pauses a
//! window's frame clock after every frame until the compositor answers with a
//! `_NET_WM_FRAME_DRAWN` message. Mutter can drop that answer when a maximized
//! window gets covered by another one. GTK has no timeout, so the window then
//! never repaints again.
//!
//! Turning frame synchronization off makes GTK pace itself with its own timer
//! instead of waiting for the compositor.

use gtk::prelude::*;
use tauri::{
    plugin::{Builder, TauriPlugin},
    Runtime,
};

/// Plugin that disables compositor frame sync on every window the app creates,
/// including the settings and statistics windows opened from the frontend.
pub fn init<R: Runtime>() -> TauriPlugin<R> {
    Builder::new("frame-sync")
        .on_window_ready(|window| match window.gtk_window() {
            Ok(gtk_window) => {
                // The GDK window only exists once the widget is realized, and is
                // recreated if the widget is ever realized again.
                gtk_window.connect_realize(disable_frame_sync);
                if gtk_window.is_realized() {
                    disable_frame_sync(&gtk_window);
                }
            }
            Err(e) => log::warn!("[frame-sync] no GTK window for '{}': {e}", window.label()),
        })
        .build()
}

/// No-op on the native Wayland backend, which does not use this protocol.
fn disable_frame_sync(window: &gtk::ApplicationWindow) {
    if let Some(Ok(x11_window)) = window.window().map(|w| w.downcast::<gdkx11::X11Window>()) {
        x11_window.set_frame_sync_enabled(false);
        log::debug!("[frame-sync] disabled for X11 window");
    }
}
