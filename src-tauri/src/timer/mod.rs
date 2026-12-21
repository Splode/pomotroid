pub mod engine;
pub mod sequence;

use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde::Serialize;
use tauri::{AppHandle, Emitter, Manager};

use crate::audio::{AudioCue, AudioManager};
use crate::db::{queries, DbState};
use crate::settings::Settings;
use crate::tray::{self, TrayState};
use crate::websocket::{self, WsState};

use engine::{EngineHandle, TimerCommand, TimerEvent};
use sequence::{RoundType, SequenceState};

// ---------------------------------------------------------------------------
// Snapshot — serialized to JSON for the frontend
// ---------------------------------------------------------------------------

/// Full timer state snapshot. Sent as the payload of Tauri events and
/// returned by the `timer_get_state` IPC command.
#[derive(Debug, Clone, Serialize)]
pub struct TimerSnapshot {
    /// "work" | "short-break" | "long-break"
    pub round_type: String,
    /// Round type that was active before this one. Empty string on the first round of a session.
    pub previous_round_type: String,
    pub elapsed_secs: u32,
    pub total_secs: u32,
    pub is_running: bool,
    /// True if the timer has been started and then paused (not running, not idle).
    pub is_paused: bool,
    pub work_round_number: u32,
    pub work_rounds_total: u32,
    /// Monotonically-increasing focus round count since last reset. Used as a
    /// session counter when long breaks are disabled.
    pub session_work_count: u32,
}

// ---------------------------------------------------------------------------
// Shared mutable state between the controller and the event-listener thread
// ---------------------------------------------------------------------------

#[derive(Debug, Default)]
struct TimerShared {
    elapsed_secs: u32,
    is_running: bool,
    is_paused: bool,
}

impl TimerShared {
    fn is_idle(&self) -> bool {
        !self.is_running && !self.is_paused
    }

    fn toggle_command(&self) -> TimerCommand {
        if self.is_running {
            TimerCommand::Pause
        } else if self.is_paused {
            TimerCommand::Resume
        } else {
            TimerCommand::Start
        }
    }

    fn apply_event(&mut self, event: &TimerEvent) {
        match event {
            TimerEvent::Started { .. } => {
                self.elapsed_secs = 0;
                self.is_running = true;
                self.is_paused = false;
            }
            TimerEvent::Tick { elapsed_secs, .. } => {
                self.elapsed_secs = *elapsed_secs;
                self.is_running = true;
                self.is_paused = false;
            }
            TimerEvent::Paused { elapsed_secs } | TimerEvent::Suspended { elapsed_secs } => {
                self.elapsed_secs = *elapsed_secs;
                self.is_running = false;
                self.is_paused = true;
            }
            TimerEvent::Resumed { elapsed_secs } => {
                self.elapsed_secs = *elapsed_secs;
                self.is_running = true;
                self.is_paused = false;
            }
            TimerEvent::Complete { .. } | TimerEvent::Reset => {
                self.elapsed_secs = 0;
                self.is_running = false;
                self.is_paused = false;
            }
        }
    }
}

// ---------------------------------------------------------------------------
// TimerController — public API registered as Tauri state
// ---------------------------------------------------------------------------

pub struct TimerController {
    engine: EngineHandle,
    sequence: Arc<Mutex<SequenceState>>,
    settings: Arc<Mutex<Settings>>,
    shared: Arc<Mutex<TimerShared>>,
    /// Kept alive so TrayState is not dropped if lib.rs forgets its copy.
    #[allow(dead_code)]
    tray: Arc<TrayState>,
}

impl TimerController {
    /// Construct and start the background threads.
    /// Call once from `lib.rs` during Tauri `setup`.
    pub fn new(
        app: AppHandle,
        settings: Settings,
        tray: Arc<TrayState>,
        db: DbState,
    ) -> Self {
        let seq = SequenceState::new(settings.long_break_interval);
        let duration = seq.current_duration_secs(&settings);

        let (engine, event_rx) = engine::spawn(duration, Duration::from_secs(1));

        let sequence = Arc::new(Mutex::new(seq));
        let settings_arc = Arc::new(Mutex::new(settings));
        let shared = Arc::new(Mutex::new(TimerShared::default()));

        // Clone handles for the event-listener thread.
        let seq_thread = Arc::clone(&sequence);
        let settings_thread = Arc::clone(&settings_arc);
        let shared_thread = Arc::clone(&shared);
        let engine_thread = engine.clone();
        let tray_thread = Arc::clone(&tray);

        std::thread::Builder::new()
            .name("timer-events".to_string())
            .spawn(move || {
                listen_events(
                    app,
                    event_rx,
                    ListenContext {
                        sequence: seq_thread,
                        settings: settings_thread,
                        shared: shared_thread,
                        engine: engine_thread,
                        tray: tray_thread,
                        db,
                    },
                );
            })
            .expect("failed to spawn timer event listener");

        Self {
            engine,
            sequence,
            settings: settings_arc,
            shared,
            tray,
        }
    }

    // --- Commands ---

    /// Toggle: start a fresh timer if idle, resume if paused, pause if running.
    pub fn toggle(&self) {
        let cmd = self.shared.lock().unwrap().toggle_command();
        match cmd {
            TimerCommand::Pause => log::info!("[timer] pause"),
            TimerCommand::Resume => log::info!("[timer] resume"),
            TimerCommand::Start => log::info!("[timer] start"),
            _ => {}
        }
        self.engine.send(cmd);
    }

    pub fn reset(&self) {
        log::info!("[timer] reset");
        self.sequence.lock().unwrap().reset();
        // Send only Reset — the event listener's Reset handler will follow up
        // with Prime once the engine is confirmed Idle. Sending a duration
        // update here first would race the Reset and can leave the UI stale.
        self.engine.send(TimerCommand::Reset);
    }

    /// Restart only the current round's timer without touching the sequence.
    /// Round type, round number, and position in the work/break cycle are all
    /// preserved — only the elapsed time is zeroed.
    pub fn restart_round(&self) {
        log::info!("[timer] restart round");
        self.engine.send(TimerCommand::Reset);
    }

    pub fn skip(&self) {
        log::info!("[timer] skip");
        self.engine.send(TimerCommand::Skip);
    }

    pub fn suspend(&self) {
        self.engine.send(TimerCommand::Suspend);
    }

    pub fn wake_resume(&self) {
        self.engine.send(TimerCommand::WakeResume);
    }

    /// Update the duration for the current round when settings change.
    /// Only takes effect after the next Start/Resume (current countdown is not interrupted).
    pub fn reconfigure(&self) {
        let duration = {
            let seq = self.sequence.lock().unwrap();
            let settings = self.settings.lock().unwrap();
            seq.current_duration_secs(&settings)
        };
        self.engine.send(TimerCommand::Reconfigure { duration_secs: duration });
    }

    // --- Query ---

    pub fn get_snapshot(&self) -> TimerSnapshot {
        build_snapshot(&self.sequence, &self.settings, &self.shared)
    }

    /// Apply new settings values. Updates the in-memory copy and, if the
    /// timer is idle (not running and not paused), reconfigures the
    /// engine so the next Start uses the new duration.
    ///
    /// When the timer is running or paused, the current countdown is left
    /// untouched; the new duration takes effect at the start of the next
    /// round or after a manual reset.  Sending Reconfigure to a running
    /// engine transitions it to Idle, which would freeze the timer.
    pub fn apply_settings(&self, new: Settings) {
        // Sync work_rounds_total so the round counter and advance() logic both
        // reflect the new long_break_interval immediately.
        self.sequence.lock().unwrap().work_rounds_total = new.long_break_interval;
        *self.settings.lock().unwrap() = new;
        let is_idle = self.shared.lock().unwrap().is_idle();
        if is_idle {
            self.reconfigure();
        }
    }
}

// ---------------------------------------------------------------------------
// Background event listener thread
// ---------------------------------------------------------------------------

struct ListenContext {
    sequence: Arc<Mutex<SequenceState>>,
    settings: Arc<Mutex<Settings>>,
    shared: Arc<Mutex<TimerShared>>,
    engine: EngineHandle,
    tray: Arc<TrayState>,
    db: DbState,
}

fn listen_events(
    app: AppHandle,
    event_rx: std::sync::mpsc::Receiver<TimerEvent>,
    ctx: ListenContext,
) {
    let ListenContext { sequence, settings, shared, engine, tray, db } = ctx;
    // Track last tray progress to throttle redraws to ≥ 1% delta.
    let mut last_tray_progress: f32 = -1.0;
    // Active session row ID for recording (None = not started yet).
    let mut current_session_id: Option<i64> = None;

    while let Ok(event) = event_rx.recv() {
        shared.lock().unwrap().apply_event(&event);
        match event {
            TimerEvent::Started { total_secs } => {
                log::info!("[timer] started total={total_secs}s");
                let _ = app.emit("timer:started", serde_json::json!({ "total_secs": total_secs }));
                if let Some(ws) = app.try_state::<Arc<WsState>>() {
                    websocket::broadcast_started(&ws, total_secs);
                }
                tray::update_menu_items(&tray, true, false);
            }

            TimerEvent::Tick { elapsed_secs, total_secs } => {
                let _ = app.emit(
                    "timer:tick",
                    serde_json::json!({ "elapsed_secs": elapsed_secs, "total_secs": total_secs }),
                );

                // --- Session recording: start on first tick of a new round ---
                if elapsed_secs == 1 && current_session_id.is_none() {
                    let rt = sequence.lock().unwrap().current_round.as_str().to_string();
                    let total = {
                        let seq = sequence.lock().unwrap();
                        let s = settings.lock().unwrap();
                        seq.current_duration_secs(&s)
                    };
                    if let Ok(conn) = db.lock() {
                        match queries::insert_session(&conn, &rt, total) {
                            Ok(id) => current_session_id = Some(id),
                            Err(e) => log::error!("[timer] failed to record session: {e}"),
                        }
                    }
                }

                // --- Tick sound ---
                let rt = sequence.lock().unwrap().current_round.as_str().to_string();
                if let Some(audio) = app.try_state::<Arc<AudioManager>>() {
                    if audio.tick_enabled_for(&rt) {
                        audio.play_cue(AudioCue::Tick);
                    }
                }

                // Update tray arc — throttle to 1% visual change.
                let progress = if total_secs > 0 {
                    elapsed_secs as f32 / total_secs as f32
                } else {
                    0.0
                };
                if (progress - last_tray_progress).abs() >= 0.01 {
                    tray::update_icon(&tray, &rt, false, progress);
                    last_tray_progress = progress;
                }
            }

            TimerEvent::Complete { skipped: was_skipped } => {
                let completed_round = sequence.lock().unwrap().current_round.as_str().to_string();
                log::info!(
                    "[timer] round complete type={completed_round} skipped={was_skipped}"
                );

                // --- Session recording: mark the completed round ---
                if let Some(session_id) = current_session_id.take() {
                    if let Ok(conn) = db.lock() {
                        let _ = queries::complete_session(&conn, session_id, !was_skipped);
                    }
                }

                // Advance sequence.
                let (next_round, next_duration, auto_start_work, auto_start_break) = {
                    let mut seq = sequence.lock().unwrap();
                    let s = settings.lock().unwrap();
                    let (rt, dur) = seq.advance(&s);
                    (rt, dur, s.auto_start_work, s.auto_start_break)
                };

                // Arm the next round's duration without risking a late
                // reconfigure that kicks a freshly-started timer back to Idle.
                engine.send(TimerCommand::Prime {
                    duration_secs: next_duration,
                });

                // Emit round-change with the new snapshot.
                let snapshot = build_snapshot(&sequence, &settings, &shared);
                let _ = app.emit("timer:round-change", snapshot);

                // Desktop notifications are dispatched by the frontend via the
                // notification_show command after receiving the timer:round-change
                // event, so translated strings can be used.

                // Audio alert for the new round.
                if let Some(audio) = app.try_state::<Arc<AudioManager>>() {
                    let cue = match next_round {
                        RoundType::Work => AudioCue::WorkAlert,
                        RoundType::ShortBreak => AudioCue::ShortBreakAlert,
                        RoundType::LongBreak => AudioCue::LongBreakAlert,
                    };
                    audio.play_cue(cue);
                }

                // Lower-priority-during-breaks: when always_on_top is on and
                // break_always_on_top is enabled, disable always-on-top for
                // breaks and restore it when work resumes.
                let (always_on_top, break_always_on_top) = {
                    let s = settings.lock().unwrap();
                    (s.always_on_top, s.break_always_on_top)
                };
                if always_on_top {
                    if let Some(window) = app.get_webview_window("main") {
                        let is_break = next_round != RoundType::Work;
                        let _ = window.set_always_on_top(!(break_always_on_top && is_break));
                    }
                }

                // Update tray to reflect new round type and reset progress.
                // Use -1.0 (same as initialisation and Reset) so the very
                // first tick of the new round always passes the ≥1% threshold,
                // regardless of how long the round is.  Using 0.0 here caused
                // a ≥15-second blank period before the arc started animating.
                let rt = sequence.lock().unwrap().current_round.as_str().to_string();
                tray::update_icon(&tray, &rt, false, 0.0);
                last_tray_progress = -1.0;

                // Broadcast round-change to any connected WebSocket clients.
                if let Some(ws) = app.try_state::<Arc<WsState>>() {
                    let snap = build_snapshot(&sequence, &settings, &shared);
                    websocket::broadcast_round_change(&ws, snap);
                }

                // Auto-start if configured.
                let should_auto = match next_round {
                    RoundType::Work => auto_start_work,
                    _ => auto_start_break,
                };
                if should_auto {
                    log::debug!("[timer] auto-starting {}", next_round.as_str());
                    engine.send(TimerCommand::Start);
                } else {
                    // Timer is idle waiting for the user to start the new round.
                    // Reset the tray menu to "Start" so it doesn't keep showing
                    // "Pause" from the round that just completed.
                    tray::update_menu_items(&tray, false, false);
                }
            }

            TimerEvent::Paused { elapsed_secs } => {
                log::info!("[timer] paused elapsed={elapsed_secs}s");
                let _ = app.emit("timer:paused", serde_json::json!({ "elapsed_secs": elapsed_secs }));
                if let Some(ws) = app.try_state::<Arc<WsState>>() {
                    websocket::broadcast_paused(&ws, elapsed_secs);
                }

                // Show pause bars in tray.
                let rt = sequence.lock().unwrap().current_round.as_str().to_string();
                let total = {
                    let seq = sequence.lock().unwrap();
                    let s = settings.lock().unwrap();
                    seq.current_duration_secs(&s)
                };
                let progress = if total > 0 { elapsed_secs as f32 / total as f32 } else { 0.0 };
                tray::update_icon(&tray, &rt, true, progress);
                tray::update_menu_items(&tray, false, true);
            }

            TimerEvent::Resumed { elapsed_secs } => {
                log::info!("[timer] resumed elapsed={elapsed_secs}s");
                let _ = app.emit("timer:resumed", serde_json::json!({ "elapsed_secs": elapsed_secs }));
                if let Some(ws) = app.try_state::<Arc<WsState>>() {
                    websocket::broadcast_resumed(&ws, elapsed_secs);
                }

                // Restore arc in tray.
                let rt = sequence.lock().unwrap().current_round.as_str().to_string();
                let total = {
                    let seq = sequence.lock().unwrap();
                    let s = settings.lock().unwrap();
                    seq.current_duration_secs(&s)
                };
                let progress = if total > 0 { elapsed_secs as f32 / total as f32 } else { 0.0 };
                tray::update_icon(&tray, &rt, false, progress);
                last_tray_progress = progress;
                tray::update_menu_items(&tray, true, false);
            }

            TimerEvent::Reset => {
                log::debug!("[timer] idle");
                // Abandon the active session (leave DB row as-is).
                current_session_id = None;

                let snapshot = build_snapshot(&sequence, &settings, &shared);
                let _ = app.emit("timer:reset", snapshot);
                if let Some(ws) = app.try_state::<Arc<WsState>>() {
                    websocket::broadcast_reset(&ws);
                }

                // Prime the engine with the current round's duration so the
                // next Start uses the correct (possibly settings-updated)
                // total. Using the lighter-weight command here avoids a race
                // where a fast user click on Start is immediately clobbered by
                // a late follow-up duration update.
                let duration = {
                    let seq = sequence.lock().unwrap();
                    let s = settings.lock().unwrap();
                    seq.current_duration_secs(&s)
                };
                engine.send(TimerCommand::Prime { duration_secs: duration });

                // Reset tray to idle (empty arc).
                let rt = sequence.lock().unwrap().current_round.as_str().to_string();
                tray::update_icon(&tray, &rt, false, 0.0);
                last_tray_progress = -1.0;
                tray::update_menu_items(&tray, false, false);
            }

            TimerEvent::Suspended { elapsed_secs } => {
                log::info!("[timer] suspended by system elapsed={elapsed_secs}s");
                let _ = app.emit(
                    "timer:suspended",
                    serde_json::json!({ "elapsed_secs": elapsed_secs }),
                );

                // Show pause bars while suspended.
                let rt = sequence.lock().unwrap().current_round.as_str().to_string();
                let total = {
                    let seq = sequence.lock().unwrap();
                    let s = settings.lock().unwrap();
                    seq.current_duration_secs(&s)
                };
                let progress = if total > 0 { elapsed_secs as f32 / total as f32 } else { 0.0 };
                tray::update_icon(&tray, &rt, true, progress);
            }
        }
    }
}

fn build_snapshot(
    sequence: &Arc<Mutex<SequenceState>>,
    settings: &Arc<Mutex<Settings>>,
    shared: &Arc<Mutex<TimerShared>>,
) -> TimerSnapshot {
    let seq = sequence.lock().unwrap();
    let s = settings.lock().unwrap();
    let sh = shared.lock().unwrap();

    TimerSnapshot {
        round_type: seq.current_round.as_str().to_string(),
        previous_round_type: seq.previous_round.map(|r| r.as_str().to_string()).unwrap_or_default(),
        elapsed_secs: sh.elapsed_secs,
        total_secs: seq.current_duration_secs(&s),
        is_running: sh.is_running,
        is_paused: sh.is_paused,
        work_round_number: seq.work_round_number,
        work_rounds_total: seq.work_rounds_total,
        session_work_count: seq.session_work_count,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const TICK: Duration = Duration::from_millis(80);
    const EVENT_TIMEOUT: Duration = Duration::from_millis(300);

    struct TestState {
        sequence: Arc<Mutex<SequenceState>>,
        settings: Arc<Mutex<Settings>>,
        shared: Arc<Mutex<TimerShared>>,
    }

    impl TestState {
        fn new() -> Self {
            let settings = Settings::default();
            let sequence = SequenceState::new(settings.long_break_interval);
            Self {
                sequence: Arc::new(Mutex::new(sequence)),
                settings: Arc::new(Mutex::new(settings)),
                shared: Arc::new(Mutex::new(TimerShared::default())),
            }
        }

        fn toggle(&self, engine: &EngineHandle) {
            let cmd = self.shared.lock().unwrap().toggle_command();
            engine.send(cmd);
        }

        fn apply(&self, event: &TimerEvent) {
            self.shared.lock().unwrap().apply_event(event);
        }

        fn snapshot(&self) -> TimerSnapshot {
            build_snapshot(&self.sequence, &self.settings, &self.shared)
        }

        fn is_idle(&self) -> bool {
            self.shared.lock().unwrap().is_idle()
        }
    }

    #[test]
    fn pause_at_zero_then_toggle_resumes_and_reports_paused() {
        let state = TestState::new();
        let (engine, rx) = engine::spawn(3, TICK);

        // 1. Toggle from Idle -> Started.
        state.toggle(&engine);
        let ev = rx.recv_timeout(EVENT_TIMEOUT).expect("expected Started event");
        assert!(matches!(ev, TimerEvent::Started { total_secs: 3 }));
        state.apply(&ev);

        // 2. Toggle again immediately (before first tick) -> Paused at elapsed 0.
        state.toggle(&engine);
        let ev = rx.recv_timeout(EVENT_TIMEOUT).expect("expected Paused event");
        assert!(
            matches!(ev, TimerEvent::Paused { elapsed_secs: 0 }),
            "expected Paused at elapsed 0, got {ev:?}"
        );
        state.apply(&ev);

        // Snapshot must report paused (not idle), and apply_settings must not treat it as idle.
        let snap = state.snapshot();
        assert_eq!(snap.elapsed_secs, 0);
        assert!(!snap.is_running);
        assert!(snap.is_paused, "snapshot should report is_paused=true when paused at elapsed 0");
        assert!(!state.is_idle(), "paused at elapsed 0 must not be treated as idle");

        // 3. Toggle again -> must Resume (not send Start, which Paused drops) and tick.
        state.toggle(&engine);
        let ev = rx
            .recv_timeout(EVENT_TIMEOUT)
            .expect("expected Resumed event after toggling from pause at elapsed 0");
        assert!(
            matches!(ev, TimerEvent::Resumed { elapsed_secs: 0 }),
            "expected Resumed at elapsed 0, got {ev:?}"
        );
        state.apply(&ev);

        let snap = state.snapshot();
        assert!(snap.is_running, "snapshot should report is_running=true after resume");
        assert!(!snap.is_paused, "snapshot should report is_paused=false after resume");

        // Verify the engine actually continues ticking.
        let ev = rx
            .recv_timeout(EVENT_TIMEOUT)
            .expect("expected Tick event after resuming from pause at elapsed 0");
        assert!(
            matches!(ev, TimerEvent::Tick { elapsed_secs: 1, total_secs: 3 }),
            "expected Tick elapsed=1, got {ev:?}"
        );

        engine.send(TimerCommand::Shutdown);
    }

    #[test]
    fn reset_and_skip_clear_paused_at_zero() {
        let state = TestState::new();
        let (engine, rx) = engine::spawn(3, TICK);

        // Pause at 0, then Reset -> back to Idle so next toggle sends Start.
        state.toggle(&engine);
        let ev = rx.recv_timeout(EVENT_TIMEOUT).expect("expected Started");
        state.apply(&ev);

        state.toggle(&engine);
        let ev = rx.recv_timeout(EVENT_TIMEOUT).expect("expected Paused");
        state.apply(&ev);

        engine.send(TimerCommand::Reset);
        let ev = rx.recv_timeout(EVENT_TIMEOUT).expect("expected Reset");
        assert!(matches!(ev, TimerEvent::Reset));
        state.apply(&ev);

        let snap = state.snapshot();
        assert!(!snap.is_running);
        assert!(!snap.is_paused);
        assert!(state.is_idle());
        assert!(matches!(state.shared.lock().unwrap().toggle_command(), TimerCommand::Start));

        // Pause at 0 again, then Skip -> Complete clears paused and returns to Idle.
        state.toggle(&engine);
        let ev = rx.recv_timeout(EVENT_TIMEOUT).expect("expected Started");
        state.apply(&ev);

        state.toggle(&engine);
        let ev = rx.recv_timeout(EVENT_TIMEOUT).expect("expected Paused");
        state.apply(&ev);

        engine.send(TimerCommand::Skip);
        let ev = rx.recv_timeout(EVENT_TIMEOUT).expect("expected Complete");
        assert!(matches!(ev, TimerEvent::Complete { skipped: true }));
        state.apply(&ev);

        let snap = state.snapshot();
        assert!(!snap.is_running);
        assert!(!snap.is_paused);
        assert!(state.is_idle());
        assert!(matches!(state.shared.lock().unwrap().toggle_command(), TimerCommand::Start));

        engine.send(TimerCommand::Shutdown);
    }

    #[test]
    fn suspended_at_zero_then_toggle_resumes() {
        let state = TestState::new();
        let (engine, rx) = engine::spawn(3, TICK);

        state.toggle(&engine);
        let ev = rx.recv_timeout(EVENT_TIMEOUT).expect("expected Started");
        state.apply(&ev);

        engine.send(TimerCommand::Suspend);
        let ev = rx.recv_timeout(EVENT_TIMEOUT).expect("expected Suspended");
        assert!(matches!(ev, TimerEvent::Suspended { elapsed_secs: 0 }));
        state.apply(&ev);

        let snap = state.snapshot();
        assert!(!snap.is_running);
        assert!(snap.is_paused);

        state.toggle(&engine);
        let ev = rx
            .recv_timeout(EVENT_TIMEOUT)
            .expect("expected Resumed after toggling from suspend at elapsed 0");
        assert!(matches!(ev, TimerEvent::Resumed { elapsed_secs: 0 }));

        engine.send(TimerCommand::Shutdown);
    }
}
