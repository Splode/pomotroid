/// Window presentation helpers for round-end notifications.
///
/// - `bring_main_to_front`: restores the main timer window (even when hidden to
///   the system tray or minimized) and raises it above other windows.
/// - `show_reminder_popup`: creates or refreshes a centered, always-on-top
///   reminder window announcing the round transition.
use std::sync::Mutex;

use serde::Serialize;
use tauri::{AppHandle, Emitter, Manager, WebviewUrl, WebviewWindowBuilder};

/// Payload describing the round transition shown in the centered reminder popup.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct ReminderPayload {
    /// "work" | "short-break" | "long-break"
    pub round_type: String,
    /// Round type that just completed ("work" | "short-break" | "long-break").
    pub previous_round_type: String,
    /// Duration of the upcoming round in seconds.
    pub duration_secs: u32,
    /// Whether the upcoming round was auto-started.
    pub auto_started: bool,
}

/// Tauri-managed state holding the most recent reminder payload so the
/// `/reminder` window can hydrate on mount without relying on URL query params.
#[derive(Default)]
pub struct ReminderState {
    latest: Mutex<Option<ReminderPayload>>,
}

impl ReminderState {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn set(&self, payload: ReminderPayload) {
        *self.latest.lock().unwrap() = Some(payload);
    }

    pub fn get(&self) -> Option<ReminderPayload> {
        self.latest.lock().unwrap().clone()
    }
}

/// Restore and raise the `main` window above other windows.
///
/// `effective_always_on_top` is the always-on-top state that should remain in
/// effect after raising (accounting for `always_on_top` and
/// `break_always_on_top`).
pub fn bring_main_to_front(app: &AppHandle, effective_always_on_top: bool) {
    let Some(window) = app.get_webview_window("main") else {
        return;
    };

    log::debug!("[window] bringing main window to front");
    let _ = window.show();
    let _ = window.unminimize();

    // On Windows, `SetForegroundWindow` can be blocked by the OS foreground
    // lock when another application owns input focus, resulting only in a
    // flashing taskbar button. Temporarily toggling always-on-top reliably
    // raises the window to the top of the Z-order across platforms before
    // restoring the user's configured preference.
    if !effective_always_on_top {
        let _ = window.set_always_on_top(true);
    }
    let _ = window.set_focus();
    if !effective_always_on_top {
        let _ = window.set_always_on_top(false);
    }
}

/// Open (or update and re-center) the always-on-top centered reminder popup.
pub fn show_reminder_popup(app: &AppHandle, payload: ReminderPayload) {
    if let Some(state) = app.try_state::<ReminderState>() {
        state.set(payload.clone());
    }

    if let Some(existing) = app.get_webview_window("reminder") {
        log::debug!("[window] updating existing reminder popup");
        let _ = existing.emit("reminder:updated", &payload);
        let _ = existing.center();
        let _ = existing.show();
        let _ = existing.unminimize();
        let _ = existing.set_always_on_top(true);
        let _ = existing.set_focus();
        return;
    }

    log::debug!("[window] creating reminder popup window");
    let builder = WebviewWindowBuilder::new(
        app,
        "reminder",
        WebviewUrl::App("/reminder".into()),
    )
    .title("Pomotroid")
    .inner_size(380.0, 240.0)
    .resizable(false)
    .center()
    .always_on_top(true)
    .visible(false);

    #[cfg(target_os = "macos")]
    let builder = builder
        .decorations(true)
        .title_bar_style(tauri::TitleBarStyle::Overlay)
        .hidden_title(true);

    #[cfg(not(target_os = "macos"))]
    let builder = builder.decorations(false).skip_taskbar(true);

    if let Err(e) = builder.build() {
        log::warn!("[window] failed to build reminder popup window: {e}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reminder_state_stores_latest_payload() {
        let state = ReminderState::new();
        assert!(state.get().is_none());

        let first = ReminderPayload {
            round_type: "short-break".to_string(),
            previous_round_type: "work".to_string(),
            duration_secs: 300,
            auto_started: false,
        };
        state.set(first.clone());
        assert_eq!(state.get(), Some(first));

        let second = ReminderPayload {
            round_type: "work".to_string(),
            previous_round_type: "short-break".to_string(),
            duration_secs: 1500,
            auto_started: true,
        };
        state.set(second.clone());
        assert_eq!(state.get(), Some(second));
    }
}
