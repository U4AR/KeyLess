mod audio;
mod clipboard;
mod context;
mod gesture;
mod injection;
mod logging;
mod model;
mod parser;
mod realtime;
mod safety;
mod settings;
mod types;

use crate::{
    audio::{to_mono_16k, write_wav_16k, AudioInputDevice, AudioManager},
    gesture::{GestureEvent, GestureHook, TriggerButton},
    injection::InjectionAbort,
    logging::AuditLogger,
    model::{InterpretationMode, ModelClient, RecentTextContext},
    realtime::RealtimeTranscription,
    safety::SafetyTier,
    settings::Settings,
    types::{
        Action, FocusedTextContext, ModelInputSnapshot, RecordingEntry, RequestLog, StatusSnapshot,
        WindowContext,
    },
};
use base64::{engine::general_purpose, Engine as _};
use chrono::Utc;
use parking_lot::Mutex;
use std::{
    collections::{HashSet, VecDeque},
    fs::{self, OpenOptions},
    io::Write,
    path::PathBuf,
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc, Arc,
    },
    time::{Duration, Instant},
};
use tauri::{Emitter, Manager, WebviewUrl, WebviewWindowBuilder, WindowEvent};

const MAX_RECORDING_DURATION: Duration = Duration::from_secs(20);
const FINAL_STILLNESS_MS: u64 = 250;

#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "lowercase")]
enum FeedbackLabel {
    Positive,
    Negative,
}

#[derive(Debug, Clone)]
struct FeedbackCandidate {
    recording: RecordingEntry,
    model_inputs: Vec<ModelInputSnapshot>,
    window: Option<WindowContext>,
}

struct RuntimeState {
    status: String,
    transcript: String,
    parsed_actions: Vec<Action>,
    current_window: Option<WindowContext>,
    pending_actions: Option<Vec<Action>>,
    pending_replacement_context: Option<FocusedTextContext>,
    request_logs: VecDeque<RequestLog>,
    model_inputs: VecDeque<ModelInputSnapshot>,
    recordings: VecDeque<RecordingEntry>,
    pending_feedback_recording: Option<RecordingEntry>,
    feedback_candidate: Option<FeedbackCandidate>,
    next_recording_id: u64,
}

impl Default for RuntimeState {
    fn default() -> Self {
        Self {
            status: "ready".to_string(),
            transcript: String::new(),
            parsed_actions: Vec::new(),
            current_window: None,
            pending_actions: None,
            pending_replacement_context: None,
            request_logs: VecDeque::new(),
            model_inputs: VecDeque::new(),
            recordings: VecDeque::new(),
            pending_feedback_recording: None,
            feedback_candidate: None,
            next_recording_id: 1,
        }
    }
}

struct GestureSession {
    button: TriggerButton,
    start: Instant,
    start_x: f64,
    start_y: f64,
    last_x: f64,
    last_y: f64,
    last_move_at: Instant,
    listening: bool,
    context: Option<WindowContext>,
    realtime: Option<Arc<RealtimeTranscription>>,
    /// Cumulative absolute turning angle (radians) accumulated from successive
    /// path segments during the press. Used for circle-pattern detection.
    cumulative_turn: f64,
    /// Direction angle (radians) of the previous path segment.
    last_segment_angle: Option<f64>,
    /// Bounding box of all sampled points (min_x, min_y, max_x, max_y).
    bbox: (f64, f64, f64, f64),
    /// Whether autonomous mode was already triggered for this gesture session,
    /// so we don't trigger it twice while the user keeps drawing.
    autonomous_triggered: bool,
    /// Whether we've already emitted the "arming" visual cue (cumulative turn
    /// crossed ~30°). Prevents spamming overlay updates while drawing.
    arming_cue_shown: bool,
}

pub struct AppCore {
    app: Mutex<Option<tauri::AppHandle>>,
    settings: Mutex<Settings>,
    audio: AudioManager,
    gesture_hook: GestureHook,
    model: ModelClient,
    logger: AuditLogger,
    state: Mutex<RuntimeState>,
    gesture: Mutex<Option<GestureSession>>,
    abort: InjectionAbort,
    processing: AtomicBool,
    paused: AtomicBool,
    /// Set while an autonomous (circle-triggered) session is running. Prevents
    /// a second autonomous session from starting on top, and prevents the
    /// standard pointer_up pipeline from disturbing it.
    autonomous_active: AtomicBool,
    /// Time of the last mouse-button-down event (any button). Used for double-click abort.
    last_press: Mutex<Option<Instant>>,
}

impl AppCore {
    fn new() -> Arc<Self> {
        let settings = settings::load_settings();
        let logger = AuditLogger::new(settings.log_retention_bytes);
        Arc::new(Self {
            app: Mutex::new(None),
            audio: AudioManager::new(Duration::from_secs(settings.rolling_history_seconds)),
            settings: Mutex::new(settings),
            gesture_hook: GestureHook::new(),
            model: ModelClient::new(),
            logger,
            state: Mutex::new(RuntimeState::default()),
            gesture: Mutex::new(None),
            abort: InjectionAbort::new(),
            processing: AtomicBool::new(false),
            paused: AtomicBool::new(false),
            autonomous_active: AtomicBool::new(false),
            last_press: Mutex::new(None),
        })
    }

    fn set_app(&self, app: tauri::AppHandle) {
        *self.app.lock() = Some(app);
    }

    fn snapshot(&self) -> StatusSnapshot {
        let state = self.state.lock();
        StatusSnapshot {
            status: state.status.clone(),
            hook_running: self.gesture_hook.is_enabled(),
            audio_running: self.audio.is_running(),
            paused: self.paused.load(Ordering::SeqCst),
            model_status: self.model.status(),
            current_window: state.current_window.clone(),
            transcript: state.transcript.clone(),
            parsed_actions: state.parsed_actions.clone(),
            pending_confirmation: state.pending_actions.is_some(),
            pending_text: state
                .pending_actions
                .as_ref()
                .map(|actions| text_from_actions(actions))
                .unwrap_or_default(),
            logs: self.logger.recent(),
            request_logs: state.request_logs.iter().cloned().collect(),
            model_inputs: state.model_inputs.iter().cloned().collect(),
            recordings: state.recordings.iter().cloned().collect(),
            settings: self.settings.lock().clone(),
        }
    }

    fn emit_snapshot(&self) {
        if let Some(app) = self.app.lock().as_ref() {
            let _ = app.emit("status", self.snapshot());
        }
    }

    fn set_status(&self, status: impl Into<String>) {
        self.state.lock().status = status.into();
        self.emit_snapshot();
    }

    fn log(&self, level: &str, message: impl Into<String>) {
        self.logger.log(level, message);
        self.emit_snapshot();
    }

    fn save_feedback(
        &self,
        label: FeedbackLabel,
        recording_id: Option<u64>,
        expected_output: Option<String>,
    ) -> anyhow::Result<PathBuf> {
        let candidate = {
            let state = self.state.lock();
            if let Some(id) = recording_id {
                let recording = state
                    .recordings
                    .iter()
                    .find(|r| r.id == id)
                    .cloned()
                    .ok_or_else(|| anyhow::anyhow!("recording {} not found", id))?;
                FeedbackCandidate {
                    recording,
                    model_inputs: state.model_inputs.iter().cloned().collect(),
                    window: state.current_window.clone(),
                }
            } else if let Some(candidate) = state.feedback_candidate.clone() {
                candidate
            } else {
                let recording = state
                    .recordings
                    .front()
                    .cloned()
                    .ok_or_else(|| anyhow::anyhow!("no completed recording to save"))?;
                FeedbackCandidate {
                    recording,
                    model_inputs: state.model_inputs.iter().cloned().collect(),
                    window: state.current_window.clone(),
                }
            }
        };

        let path = write_feedback_example(&candidate, &label, expected_output)?;
        self.log(
            "info",
            format!("saved {:?} feedback example to {}", label, path.display()),
        );
        Ok(path)
    }

    fn push_request_log(&self, entry: RequestLog) {
        self.logger.log(
            if entry.ok { "info" } else { "error" },
            format!(
                "request {}: ok={} ttft={:?}ms tps={:?} transcript={:?} output={:?}",
                entry.stage,
                entry.ok,
                entry.ttft_ms,
                entry.tokens_per_second,
                entry.transcript,
                entry.output
            ),
        );
        let mut state = self.state.lock();
        state.request_logs.push_front(entry);
        while state.request_logs.len() > 80 {
            state.request_logs.pop_back();
        }
        drop(state);
        self.emit_snapshot();
    }

    fn push_model_input(&self, entry: ModelInputSnapshot) {
        let mut state = self.state.lock();
        state.model_inputs.push_front(entry);
        while state.model_inputs.len() > 12 {
            state.model_inputs.pop_back();
        }
        drop(state);
        self.emit_snapshot();
    }

    fn attach_model_output(&self, stage: &str, output: &str, ok: bool) {
        let mut state = self.state.lock();
        if let Some(entry) = state
            .model_inputs
            .iter_mut()
            .find(|e| e.stage == stage && e.output.is_none())
        {
            entry.output = Some(output.to_string());
            entry.output_ts = Some(Utc::now().to_rfc3339());
            entry.output_ok = Some(ok);
        }
        drop(state);
        self.emit_snapshot();
    }

    fn recent_text_context(
        &self,
        settings: &Settings,
        current_transcript: &str,
        max_items_override: Option<usize>,
        context: Option<&WindowContext>,
    ) -> Vec<RecentTextContext> {
        if !settings.recent_context_enabled {
            return Vec::new();
        }

        let now = Utc::now();
        let window_cutoff =
            now - chrono::Duration::seconds(settings.recent_context_window_seconds as i64);
        let request_cap = settings.recent_context_max_requests.max(1);
        let has_selection = context_has_selection(context);
        let item_cap = max_items_override
            .unwrap_or(settings.recent_context_max_items)
            .max(1)
            .min(if has_selection { 2 } else { usize::MAX });

        let logs = self
            .state
            .lock()
            .request_logs
            .iter()
            .cloned()
            .collect::<Vec<_>>();
        let mut seen = HashSet::new();
        let mut preferred = Vec::new();
        let mut fallback = Vec::new();

        for (index, log) in logs.into_iter().enumerate() {
            if !log.ok {
                continue;
            }
            if log.transcript.trim().is_empty() && log.output.trim().is_empty() {
                continue;
            }
            if log.stage == "transcription" && log.output.trim() == current_transcript.trim() {
                continue;
            }
            if is_recent_command_noise(&log) {
                continue;
            }

            let within_request_cap = index < request_cap;
            let parsed_ts = chrono::DateTime::parse_from_rfc3339(&log.ts)
                .ok()
                .map(|ts| ts.with_timezone(&Utc));
            let within_time_window = parsed_ts.map(|ts| ts >= window_cutoff).unwrap_or(false);
            if !within_request_cap && !within_time_window {
                continue;
            }

            let age_seconds = parsed_ts
                .map(|ts| now.signed_duration_since(ts).num_seconds().max(0) as u64)
                .unwrap_or(0);
            let item = RecentTextContext {
                stage: log.stage.clone(),
                transcript: log.transcript.trim().to_string(),
                output: log.output.trim().to_string(),
                age_seconds,
            };
            let key = format!("{}|{}|{}", item.stage, item.transcript, item.output);
            if !seen.insert(key) {
                continue;
            }

            if has_selection && !is_continuity_worthy(&item) {
                continue;
            }

            if is_continuity_worthy(&item) {
                preferred.push(item);
            } else {
                fallback.push(item);
            }
        }

        preferred.extend(fallback);
        preferred.truncate(item_cap);
        preferred
    }

    fn push_recording(&self, mut entry: RecordingEntry) -> RecordingEntry {
        let mut state = self.state.lock();
        entry.id = state.next_recording_id;
        state.next_recording_id += 1;
        state.recordings.push_front(entry);
        while state.recordings.len() > 10 {
            if let Some(old) = state.recordings.pop_back() {
                let _ = std::fs::remove_file(old.audio_path);
            }
        }
        let saved = state
            .recordings
            .front()
            .cloned()
            .expect("recording was just saved");
        drop(state);
        self.emit_snapshot();
        saved
    }

    fn start_workers(self: &Arc<Self>) -> anyhow::Result<()> {
        let settings = self.settings.lock().clone();
        self.audio
            .buffer()
            .set_max_history(Duration::from_secs(settings.rolling_history_seconds));
        self.audio.start_with_device(&settings.microphone_device)?;
        self.log("info", format!("audio started: {}", self.audio.status()));

        // Run an initial mic calibration in the background so the VAD
        // threshold reflects the user's actual ambient noise. We give the
        // audio buffer ~3.5s to accumulate samples first so calibration has
        // real data to measure against.
        let calibrate_core = Arc::clone(self);
        std::thread::Builder::new()
            .name("voice-keyboard-initial-calibration".to_string())
            .spawn(move || {
                std::thread::sleep(Duration::from_millis(3500));
                if let Err(err) = calibrate_core.auto_calibrate_vad() {
                    calibrate_core
                        .log("warn", format!("initial mic calibration skipped: {err}"));
                }
            })?;

        let (tx, rx) = mpsc::channel();
        let core_for_capture = Arc::clone(self);
        let capture: gesture::ContextCapture = Arc::new(move |x: i32, y: i32| {
            if !core_for_capture.settings.lock().context_enabled {
                return None;
            }
            context::window_context_at_point(x, y)
        });
        self.gesture_hook.start(tx, capture)?;
        self.log("info", "global mouse/keyboard hook enabled");

        let core = Arc::clone(self);
        std::thread::Builder::new()
            .name("voice-keyboard-controller".to_string())
            .spawn(move || {
                while let Ok(event) = rx.recv() {
                    core.handle_gesture_event(event);
                }
            })?;

        self.model.set_status("online");
        self.log("info", "online backend configured");

        self.set_status("ready");
        Ok(())
    }

    fn stop_hook(&self) {
        self.gesture_hook.stop();
        self.set_status("hook stopped");
        self.log("info", "global hook disabled");
    }

    fn set_paused(&self, paused: bool) {
        self.paused.store(paused, Ordering::SeqCst);
        if paused {
            self.gesture.lock().take();
            self.update_overlay("idle", None);
            self.set_status("paused");
            self.log("info", "recording trigger paused");
        } else {
            self.set_status("ready");
            self.log("info", "recording trigger resumed");
        }
    }

    async fn shutdown(&self) {
        self.abort.abort();
        self.gesture.lock().take();
        self.gesture_hook.stop();
        self.audio.stop();
        let settings = self.settings.lock().clone();
        self.model.shutdown(&settings).await;
        self.update_overlay("idle", None);
        self.log("info", "application shutdown requested");
        let app = self.app.lock().clone();
        if let Some(app) = app {
            app.exit(0);
        }
    }

    fn handle_gesture_event(self: &Arc<Self>, event: GestureEvent) {
        if self.paused.load(Ordering::SeqCst) {
            if matches!(event, GestureEvent::Escape) {
                self.abort.abort();
                self.log("warn", "Escape kill switch requested while paused");
            }
            return;
        }
        match event {
            GestureEvent::Down {
                button,
                at,
                x,
                y,
                context,
            } => self.pointer_down(button, at, x, y, context),
            GestureEvent::LeftMove { at, x, y } => self.left_move(at, x, y),
            GestureEvent::Up { button, at, x, y } => self.pointer_up(button, at, x, y),
            GestureEvent::Escape => {
                self.abort.abort();
                self.log("warn", "Escape kill switch requested");
            }
        }
    }

    fn pointer_down(
        self: &Arc<Self>,
        button: TriggerButton,
        at: Instant,
        x: f64,
        y: f64,
        prefetched_context: Option<WindowContext>,
    ) {
        // Double-click anywhere abort: two presses (any button) within 400 ms while the
        // model is busy = bail out. Mirrors the right-click abort but fires for left-click
        // double-clicks too, so users can interrupt regardless of which button they prefer.
        let mut last_press = self.last_press.lock();
        let is_double_click = last_press
            .map(|prev| at.saturating_duration_since(prev).as_millis() < 400)
            .unwrap_or(false);
        *last_press = Some(at);
        drop(last_press);

        if is_double_click {
            let status = self.state.lock().status.clone();
            if matches!(
                status.as_str(),
                "listening" | "transcribing" | "interpreting" | "injecting" | "processing"
            ) {
                self.abort.abort();
                self.gesture.lock().take();
                self.set_status("aborted");
                self.update_overlay("idle", None);
                self.log("info", "double-click abort");
                if status == "injecting" {
                    std::thread::spawn(|| {
                        std::thread::sleep(Duration::from_millis(150));
                        let _ = injection::send_undo();
                    });
                }
                return;
            }
        }

        if button == TriggerButton::Right {
            let status = self.state.lock().status.clone();
            if matches!(
                status.as_str(),
                "listening" | "transcribing" | "interpreting" | "injecting"
            ) {
                self.abort.abort();
                self.gesture.lock().take();
                self.set_status("aborted");
                self.log("info", "right-click abort");
                if status == "injecting" {
                    std::thread::spawn(|| {
                        std::thread::sleep(Duration::from_millis(150));
                        let _ = injection::send_undo();
                    });
                }
                return;
            }
            if !self.settings.lock().right_click_trigger_enabled {
                return;
            }
        }
        // If the previous segment is still being processed, ignore new presses entirely so
        // we don't leave a stale gesture session behind that gets stuck in "listening".
        if self.processing.load(Ordering::SeqCst) {
            self.log(
                "debug",
                "ignored mouse press while a previous segment is still processing",
            );
            return;
        }
        *self.gesture.lock() = Some(GestureSession {
            button,
            start: at,
            start_x: x,
            start_y: y,
            last_x: x,
            last_y: y,
            last_move_at: at,
            listening: false,
            // Prefer the context captured inside the rdev hook callback (which fires before
            // the click is delivered to the target window and therefore still sees any
            // selection). Only fall back to a fresh capture if the prefetched one is missing.
            context: if self.settings.lock().context_enabled {
                prefetched_context.or_else(|| {
                    context::window_context_at_point(x.round() as i32, y.round() as i32)
                })
            } else {
                None
            },
            realtime: None,
            cumulative_turn: 0.0,
            last_segment_angle: None,
            bbox: (x, y, x, y),
            autonomous_triggered: false,
            arming_cue_shown: false,
        });

        let release_watcher = Arc::clone(self);
        std::thread::spawn(move || loop {
            std::thread::sleep(Duration::from_millis(20));
            let still_tracking = release_watcher
                .gesture
                .lock()
                .as_ref()
                .map(|session| session.start == at && session.button == button)
                .unwrap_or(false);
            if !still_tracking {
                break;
            }
            if !trigger_button_down(button) {
                let (x, y) = context::cursor_position()
                    .map(|(x, y)| (x as f64, y as f64))
                    .unwrap_or((0.0, 0.0));
                release_watcher.log(
                    "debug",
                    "trigger button release observed by physical button watcher",
                );
                release_watcher.pointer_up(button, Instant::now(), x, y);
                break;
            }
        });

        let core = Arc::clone(self);
        let hold = self.settings.lock().trigger_hold_ms;
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(hold));
            let mut gesture = core.gesture.lock();
            if let Some(session) = gesture.as_mut() {
                if session.start == at && !session.listening {
                    if !trigger_button_down(session.button) {
                        gesture.take();
                        drop(gesture);
                        core.set_status("ready");
                        core.update_overlay("idle", None);
                        core.log(
                            "debug",
                            "ignored hold timer because trigger button is no longer down",
                        );
                        return;
                    }
                    session.listening = true;
                    let start = session.start;
                    let button = session.button;
                    let settings = core.settings.lock().clone();
                    let buffer = core.audio.buffer();
                    let partial_core = Arc::clone(&core);
                    let log_core = Arc::clone(&core);
                    let raw_logger: realtime::RawLogger = Arc::new(move |level, message| {
                        log_core.log(level, message);
                    });
                    session.realtime = Some(RealtimeTranscription::start_with_logger(
                        settings,
                        buffer,
                        start,
                        move |partial| {
                            {
                                let mut state = partial_core.state.lock();
                                state.transcript = partial.clone();
                            }
                            partial_core.emit_snapshot();
                            partial_core.update_overlay("recording", Some(partial));
                        },
                        Some(raw_logger),
                    ));
                    drop(gesture);
                    core.set_status("listening");
                    core.update_overlay("recording", None);

                    // Try to capture selected text via clipboard while the user is still
                    // holding down — many apps preserve the selection during a static
                    // mouse-down on the selection itself, even though UIA may not expose
                    // it on the keyboard-focused element. We Ctrl+C, read the clipboard,
                    // and put the original clipboard back. Best-effort; runs in the
                    // background so it doesn't delay recording.
                    let clipboard_core = Arc::clone(&core);
                    std::thread::spawn(move || {
                        let Some(captured) = clipboard::capture_selection_via_clipboard() else {
                            return;
                        };
                        let trimmed = captured.trim().to_string();
                        if trimmed.is_empty() {
                            return;
                        }
                        let mut gesture = clipboard_core.gesture.lock();
                        let Some(session) = gesture.as_mut() else {
                            return;
                        };
                        if session.start != start {
                            return; // gesture changed/ended already
                        }
                        let mut ctx = session.context.clone().unwrap_or_else(|| WindowContext {
                            title: String::new(),
                            app_name: String::new(),
                            cursor_x: 0,
                            cursor_y: 0,
                            focused_text: None,
                            cursor_screenshot: None,
                        });
                        let mut ft =
                            ctx.focused_text
                                .clone()
                                .unwrap_or_else(|| FocusedTextContext {
                                    source: "clipboard probe".to_string(),
                                    element_name: None,
                                    control_type: None,
                                    class_name: None,
                                    automation_id: None,
                                    parent_name: None,
                                    parent_class: None,
                                    parent_control_type: None,
                                    text_before_cursor: None,
                                    selected_text: None,
                                    text_after_cursor: None,
                                    full_text: None,
                                    truncated: false,
                                    cursor_known: false,
                                    element_bounds: None,
                                });
                        // Merge: keep UIA-derived selection if present and non-empty,
                        // otherwise fill it from clipboard. Always also stash the clipboard
                        // copy under full_text so the model still has access to it.
                        let already_has_selection = ft
                            .selected_text
                            .as_ref()
                            .map(|s| !s.is_empty())
                            .unwrap_or(false);
                        if !already_has_selection {
                            ft.selected_text = Some(trimmed.clone());
                            ft.source = if ft.source == "clipboard probe" {
                                "clipboard probe".to_string()
                            } else {
                                format!("{} + clipboard", ft.source)
                            };
                        }
                        ctx.focused_text = Some(ft);
                        session.context = Some(ctx);
                        clipboard_core.log(
                            "info",
                            format!(
                                "captured {} chars of selected text via clipboard probe",
                                trimmed.chars().count()
                            ),
                        );
                    });

                    let watchdog = Arc::clone(&core);
                    std::thread::spawn(move || {
                        std::thread::sleep(MAX_RECORDING_DURATION);
                        let should_stop = watchdog
                            .gesture
                            .lock()
                            .as_ref()
                            .map(|session| {
                                session.start == start
                                    && session.button == button
                                    && session.listening
                            })
                            .unwrap_or(false);
                        if should_stop {
                            let (x, y) = context::cursor_position()
                                .map(|(x, y)| (x as f64, y as f64))
                                .unwrap_or((0.0, 0.0));
                            watchdog.log("warn", "recording auto-stopped after max duration");
                            watchdog.pointer_up(button, Instant::now(), x, y);
                        }
                    });
                }
            }
        });
    }

    fn left_move(self: &Arc<Self>, at: Instant, x: f64, y: f64) {
        let settings = self.settings.lock().clone();
        let autonomous_enabled = settings.autonomous_mode_enabled;
        let mut trigger_autonomous = None;
        let mut cancel_autonomous = false;
        let mut arming_hint: Option<ArmingHint> = None;
        if let Some(session) = self.gesture.lock().as_mut() {
            let dx = x - session.last_x;
            let dy = y - session.last_y;
            session.last_x = x;
            session.last_y = y;
            session.last_move_at = at;
            // Update bounding box.
            session.bbox.0 = session.bbox.0.min(x);
            session.bbox.1 = session.bbox.1.min(y);
            session.bbox.2 = session.bbox.2.max(x);
            session.bbox.3 = session.bbox.3.max(y);

            // Only track turn when the segment is long enough to give a stable
            // direction estimate — skips per-pixel jitter.
            if autonomous_enabled
                && !session.autonomous_triggered
                && !session.listening
                && (dx * dx + dy * dy).sqrt() >= 6.0
            {
                let angle = dy.atan2(dx);
                if let Some(prev) = session.last_segment_angle {
                    let mut diff = angle - prev;
                    while diff > std::f64::consts::PI {
                        diff -= 2.0 * std::f64::consts::PI;
                    }
                    while diff < -std::f64::consts::PI {
                        diff += 2.0 * std::f64::consts::PI;
                    }
                    // Signed accumulator: positive in screen-coordinates means
                    // clockwise (since y grows downward and we use atan2(dy,dx)).
                    // Negative means counter-clockwise. Random jitter cancels
                    // out, so reaching the trigger threshold requires a real
                    // sustained rotation in one direction.
                    session.cumulative_turn += diff;
                }
                session.last_segment_angle = Some(angle);

                let bbox_dx = session.bbox.2 - session.bbox.0;
                let bbox_dy = session.bbox.3 - session.bbox.1;
                let bbox_diag = (bbox_dx * bbox_dx + bbox_dy * bbox_dy).sqrt();
                let abs_turn = session.cumulative_turn.abs();

                // Arming cue at ~30° of sustained rotation: tell the overlay to
                // start animating so the user knows their pattern is being
                // detected and which direction will activate / cancel.
                let arming_threshold = std::f64::consts::PI / 6.0; // ≈30°
                let full_threshold = settings.autonomous_circle_min_turn_radians;
                if abs_turn >= arming_threshold && !session.arming_cue_shown {
                    session.arming_cue_shown = true;
                    let cw = session.cumulative_turn > 0.0;
                    arming_hint = Some(ArmingHint {
                        clockwise: cw,
                        progress: (abs_turn / full_threshold).clamp(0.0, 1.0),
                    });
                } else if abs_turn >= arming_threshold && session.arming_cue_shown {
                    // Continuously update progress as the user keeps drawing.
                    let cw = session.cumulative_turn > 0.0;
                    arming_hint = Some(ArmingHint {
                        clockwise: cw,
                        progress: (abs_turn / full_threshold).clamp(0.0, 1.0),
                    });
                }

                if abs_turn >= full_threshold
                    && bbox_diag >= settings.autonomous_circle_min_diameter_px
                {
                    session.autonomous_triggered = true;
                    if session.cumulative_turn > 0.0 {
                        // Clockwise → activate autonomous mode.
                        trigger_autonomous = Some((session.start, session.context.clone()));
                    } else {
                        // Counter-clockwise → cancel any active autonomous
                        // session and drop the recording.
                        cancel_autonomous = true;
                    }
                }
            }
        }

        if let Some(hint) = arming_hint {
            let state_name = if hint.clockwise {
                "autonomous-arming"
            } else {
                "autonomous-disarming"
            };
            let label = if hint.clockwise {
                format!(
                    "Keep circling clockwise to unlock agent mode ({}%)",
                    (hint.progress * 100.0).round() as u32
                )
            } else {
                format!(
                    "Counter-clockwise circle will cancel ({}%)",
                    (hint.progress * 100.0).round() as u32
                )
            };
            self.update_overlay(state_name, Some(label));
        }

        if cancel_autonomous {
            self.log(
                "info",
                "counter-clockwise circle detected — cancelling autonomous mode / recording",
            );
            self.abort.abort();
            self.gesture.lock().take();
            if self.autonomous_active.swap(false, Ordering::SeqCst) {
                self.set_status("aborted");
            } else {
                self.set_status("ready");
            }
            self.update_overlay("idle", None);
        }

        if let Some((start, context)) = trigger_autonomous {
            // Mark the global flag first so concurrent moves don't re-trigger.
            if !self.autonomous_active.swap(true, Ordering::SeqCst) {
                let core = Arc::clone(self);
                tauri::async_runtime::spawn(async move {
                    core.run_autonomous_session(start, context).await;
                });
            }
        }
    }

    fn pointer_up(self: &Arc<Self>, button: TriggerButton, at: Instant, x: f64, y: f64) {
        // If autonomous mode is in flight, the autonomous task already owns the
        // realtime session and ends recording via VAD. Releasing the mouse must
        // not tear that down. Just clear the gesture session and exit.
        if self.autonomous_active.load(Ordering::SeqCst) {
            self.gesture.lock().take();
            return;
        }
        let Some(session) = self.gesture.lock().take() else {
            return;
        };
        if session.button != button {
            *self.gesture.lock() = Some(session);
            return;
        }
        let settings = self.settings.lock().clone();
        let duration_ms = at.saturating_duration_since(session.start).as_millis() as u64;
        let moved = ((x - session.start_x).powi(2) + (y - session.start_y).powi(2)).sqrt();
        let stable_ms = at
            .saturating_duration_since(session.last_move_at)
            .as_millis() as u64;
        if duration_ms < settings.trigger_hold_ms {
            self.log(
                "debug",
                format!("ignored short mouse gesture ({duration_ms} ms, {moved:.1}px)"),
            );
            self.set_status("ready");
            return;
        }
        if stable_ms < FINAL_STILLNESS_MS {
            self.log(
                "debug",
                format!(
                    "ignored held gesture because pointer was still moving {stable_ms} ms before release"
                ),
            );
            self.set_status("ready");
            self.update_overlay("idle", None);
            return;
        }
        if session.button == TriggerButton::Right && session.listening {
            injection::dismiss_context_menu_soon();
        }
        if self.processing.swap(true, Ordering::SeqCst) {
            self.log(
                "warn",
                "ignored gesture while another segment is processing",
            );
            // Recovery path: if the hold-timer thread already flipped status to "listening"
            // while a previous segment was running, reset the UI back to ready so the user
            // doesn't see the app stuck recording forever.
            self.set_status("ready");
            self.update_overlay("idle", None);
            return;
        }

        self.update_overlay("processing", None);

        let core = Arc::clone(self);
        let initial_context = session.context.clone();
        let realtime = session.realtime.clone();
        tauri::async_runtime::spawn(async move {
            core.clone()
                .process_segment(session.start, at, settings, initial_context, realtime)
                .await;
            core.processing.store(false, Ordering::SeqCst);
            core.emit_snapshot();
        });
    }

    async fn process_segment(
        self: Arc<Self>,
        start: Instant,
        end: Instant,
        settings: Settings,
        initial_context: Option<WindowContext>,
        realtime: Option<Arc<RealtimeTranscription>>,
    ) {
        self.set_status("processing");
        let pre_roll = Duration::from_millis(settings.pre_roll_ms);
        let segment = self.audio.buffer().extract(start - pre_roll, end);
        let samples = to_mono_16k(&segment);
        let audio_duration_ms = (samples.len() as u64 * 1000) / audio::TARGET_SAMPLE_RATE as u64;
        let level = audio::max_window_rms(&samples, 160);
        if samples.is_empty() || level < settings.vad_rms_threshold {
            if let Some(session) = realtime {
                let _ = session.finish().await;
            }
            self.set_status("ready");
            self.update_overlay("idle", None);
            self.log(
                "info",
                format!(
                    "discarded audio: no speech detected (peak rms {level:.4}, threshold {:.4})",
                    settings.vad_rms_threshold
                ),
            );
            return;
        }

        let wav_path = temp_wav_path();
        if let Err(err) = write_wav_16k(&wav_path, &samples) {
            self.set_status("error");
            self.log("error", format!("failed to write wav: {err}"));
            return;
        }

        let context = if settings.context_enabled {
            initial_context.or_else(context::active_window_context_with_screenshot)
        } else {
            None
        };
        self.state.lock().current_window = context.clone();
        self.emit_snapshot();
        self.update_overlay("processing", None);
        self.push_model_input(ModelInputSnapshot {
            ts: Utc::now().to_rfc3339(),
            stage: "transcription".to_string(),
            endpoint: format!(
                "{}/elevenlabs-token -> wss://api.elevenlabs.io/v1/speech-to-text/realtime",
                settings.backend_url.trim_end_matches('/')
            ),
            prompt: format!(
                "{}\nKeyterms: {}",
                model::transcription_prompt(context.as_ref(), &settings.spoken_languages),
                settings.scribe_keyterms
            ),
            reasoning_mode: Some("off".to_string()),
            reasoning_budget: None,
            context: context.clone(),
            audio_path: Some(wav_path.to_string_lossy().to_string()),
            audio_duration_ms: Some(audio_duration_ms),
            audio_format: Some("wav 16kHz mono pcm_s16le".to_string()),
            output: None,
            output_ts: None,
            output_ok: None,
        });

        let transcript_response = match realtime {
            Some(session) => match session.finish().await {
                Ok(response) => model::ModelResponse {
                    content: response.text,
                    ttft_ms: response.ttft_ms,
                    tokens_per_second: None,
                    total_ms: response.total_ms,
                },
                Err(err) => {
                    self.set_status("error");
                    self.update_overlay("error", Some(format!("Transcription failed: {err}")));
                    self.push_request_log(RequestLog {
                        ts: Utc::now().to_rfc3339(),
                        stage: "transcription".to_string(),
                        ok: false,
                        transcript: String::new(),
                        output: err.to_string(),
                        ttft_ms: None,
                        tokens_per_second: None,
                        total_ms: None,
                    });
                    self.attach_model_output("transcription", &err.to_string(), false);
                    self.log("error", format!("transcription failed: {err}"));
                    return;
                }
            },
            None => {
                let err = anyhow::anyhow!("realtime transcription was not started");
                self.set_status("error");
                self.update_overlay("error", Some(format!("Transcription failed: {err}")));
                self.push_request_log(RequestLog {
                    ts: Utc::now().to_rfc3339(),
                    stage: "transcription".to_string(),
                    ok: false,
                    transcript: String::new(),
                    output: err.to_string(),
                    ttft_ms: None,
                    tokens_per_second: None,
                    total_ms: None,
                });
                self.attach_model_output("transcription", &err.to_string(), false);
                self.log("error", format!("transcription failed: {err}"));
                return;
            }
        };
        let transcript = transcript_response.content.clone();
        self.push_request_log(RequestLog {
            ts: Utc::now().to_rfc3339(),
            stage: "transcription".to_string(),
            ok: true,
            transcript: transcript.clone(),
            output: transcript.clone(),
            ttft_ms: transcript_response.ttft_ms,
            tokens_per_second: transcript_response.tokens_per_second,
            total_ms: transcript_response.total_ms,
        });
        self.attach_model_output("transcription", &transcript, true);
        self.state.lock().transcript = transcript.clone();
        self.emit_snapshot();
        self.update_overlay("transcript", Some(transcript.clone()));

        let replacement_context = preserved_selection_context(context.as_ref());
        let prepared_transcript =
            normalize_transcript_for_interpretation(&transcript, context.as_ref());
        if prepared_transcript != transcript {
            self.log(
                "info",
                format!(
                    "normalized transcript for interpretation: {:?} -> {:?}",
                    transcript, prepared_transcript
                ),
            );
        }
        let interpretation_mode =
            if should_use_thinking_handoff(&settings, &prepared_transcript, context.as_ref()) {
                InterpretationMode::Thinking
            } else {
                InterpretationMode::Fast
            };
        let recent_context = self.recent_text_context(
            &settings,
            &prepared_transcript,
            Some(match interpretation_mode {
                InterpretationMode::Fast => settings.recent_context_max_items,
                InterpretationMode::Thinking => settings.thinking_handoff_context_items,
            }),
            context.as_ref(),
        );
        let stream_live_text = prepared_transcript.chars().count()
            < settings.confirm_large_text_chars
            && replacement_context.is_none()
            && interpretation_mode == InterpretationMode::Fast
            && !should_buffer_interpretation(&prepared_transcript, context.as_ref());
        let streaming_cursor = injection::begin_streaming_injection();
        self.abort.reset();
        let abort = self.abort.clone();
        let streaming_settings = settings.clone();
        let streamed_text_accumulator: Arc<Mutex<String>> = Arc::new(Mutex::new(String::new()));
        if interpretation_mode == InterpretationMode::Thinking {
            self.set_status("specialized-agent");
            self.update_overlay(
                "processing",
                Some("Passing task to specialized agent".to_string()),
            );
            self.log(
                "info",
                format!(
                    "passing task to specialized agent with reasoning=on budget={}",
                    settings.thinking_handoff_reasoning_budget
                ),
            );
        } else {
            self.set_status("interpreting");
            self.update_overlay("processing", Some("Interpreting transcript".to_string()));
        }
        let interpretation_prompt = match interpretation_mode {
            InterpretationMode::Fast => model::interpretation_prompt(
                &prepared_transcript,
                context.as_ref(),
                false,
                &settings.common_terms,
                &settings.spoken_languages,
                &recent_context,
            ),
            InterpretationMode::Thinking => model::thinking_interpretation_prompt(
                &prepared_transcript,
                context.as_ref(),
                false,
                &settings.common_terms,
                &settings.spoken_languages,
                &recent_context,
            ),
        };
        let direct_override = if interpretation_mode == InterpretationMode::Fast {
            direct_interpretation_override(&prepared_transcript, context.as_ref())
        } else {
            None
        };
        let interpreted_result = if let Some(output) = direct_override {
            self.log(
                "info",
                format!(
                    "used direct interpretation override for {:?}",
                    prepared_transcript
                ),
            );
            Ok(model::StreamingInterpretation {
                response: model::ModelResponse {
                    content: output,
                    ttft_ms: Some(0.0),
                    tokens_per_second: None,
                    total_ms: Some(0.0),
                },
                streamed_text: String::new(),
                used_fallback_prompt: false,
            })
        } else {
            self.push_model_input(ModelInputSnapshot {
                ts: Utc::now().to_rfc3339(),
                stage: interpretation_mode.stage_name().to_string(),
                endpoint: format!(
                    "{}/ai",
                    settings.backend_url.trim_end_matches('/')
                ),
                prompt: interpretation_prompt,
                reasoning_mode: Some(if interpretation_mode == InterpretationMode::Thinking {
                    "on".to_string()
                } else {
                    "off".to_string()
                }),
                reasoning_budget: if interpretation_mode == InterpretationMode::Thinking {
                    Some(settings.thinking_handoff_reasoning_budget)
                } else {
                    None
                },
                context: context.clone(),
                audio_path: None,
                audio_duration_ms: None,
                audio_format: None,
                output: None,
                output_ts: None,
                output_ok: None,
            });
            self.model
                .interpret_streaming_text(
                    &settings,
                    &prepared_transcript,
                    context.as_ref(),
                    &recent_context,
                    interpretation_mode,
                    {
                        let accumulator = streamed_text_accumulator.clone();
                        move |text| {
                            if !stream_live_text {
                                return Ok(());
                            }
                            // If the chunk mixes shortcuts and text, order
                            // matters (e.g. `{{Enter}}Share it on Twitter.`).
                            // Skip live typing and let the post-parse
                            // injection handle everything in the right order.
                            if parser::has_shortcut_token(text) {
                                return Ok(());
                            }
                            injection::inject_text_chunk(
                                text,
                                &streaming_settings,
                                &abort,
                                streaming_cursor,
                            )?;
                            accumulator.lock().push_str(text);
                            Ok(())
                        }
                    },
                )
                .await
        };
        let (interpreted_result, interpretation_ok) = match interpreted_result {
            Ok(result) => {
                if result.used_fallback_prompt {
                    self.log(
                        "warn",
                        "interpretation succeeded only after retrying with the legacy fallback prompt",
                    );
                }
                (result, true)
            }
            Err(err) => {
                self.log(
                    "warn",
                    format!(
                        "streaming interpretation failed, falling back to transcript text: {err}"
                    ),
                );
                (
                    model::StreamingInterpretation {
                        response: model::ModelResponse {
                            content: transcript.clone(),
                            ttft_ms: None,
                            tokens_per_second: None,
                            total_ms: None,
                        },
                        streamed_text: String::new(),
                        used_fallback_prompt: false,
                    },
                    false,
                )
            }
        };
        let interpreted_response = interpreted_result.response;
        let streamed_text = if stream_live_text {
            let captured = streamed_text_accumulator.lock().clone();
            if captured.is_empty() {
                interpreted_result.streamed_text
            } else {
                captured
            }
        } else {
            String::new()
        };
        let interpreted = interpreted_response.content.clone();
        self.push_request_log(RequestLog {
            ts: Utc::now().to_rfc3339(),
            stage: interpretation_mode.stage_name().to_string(),
            ok: interpretation_ok,
            transcript: transcript.clone(),
            output: interpreted.clone(),
            ttft_ms: interpreted_response.ttft_ms,
            tokens_per_second: interpreted_response.tokens_per_second,
            total_ms: interpreted_response.total_ms,
        });
        self.attach_model_output(
            interpretation_mode.stage_name(),
            &interpreted,
            interpretation_ok,
        );
        let parsed = parser::parse_output(&interpreted, settings.shortcuts_enabled);
        if parsed.actions.is_empty() {
            self.set_status("ready");
            self.update_overlay("idle", None);
            self.log("warn", "model produced no usable actions");
            return;
        }

        self.state.lock().parsed_actions = parsed.actions.clone();
        let recording = self.push_recording(RecordingEntry {
            id: 0,
            ts: Utc::now().to_rfc3339(),
            audio_duration_ms,
            audio_path: wav_path.to_string_lossy().to_string(),
            transcript: transcript.clone(),
            output: interpreted.clone(),
            actions: parsed.actions.clone(),
            transcription_ttft_ms: transcript_response.ttft_ms,
            interpretation_ttft_ms: interpreted_response.ttft_ms,
            transcription_total_ms: transcript_response.total_ms,
            interpretation_total_ms: interpreted_response.total_ms,
            context: context.clone(),
        });
        self.state.lock().pending_feedback_recording = Some(recording);
        self.emit_snapshot();

        let decision = safety::evaluate(&parsed.actions, &settings);
        match decision.tier {
            SafetyTier::Block => {
                self.state.lock().pending_feedback_recording = None;
                self.set_status("blocked");
                self.update_overlay("blocked", Some(decision.reason.clone()));
                self.log("warn", format!("blocked actions: {}", decision.reason));
            }
            SafetyTier::Confirm => {
                let mut state = self.state.lock();
                state.pending_actions = Some(parsed.actions);
                state.pending_replacement_context = replacement_context;
                drop(state);
                self.set_status("confirm");
                self.update_overlay("confirm", Some(decision.reason.clone()));
                self.log(
                    "warn",
                    format!("confirmation required: {}", decision.reason),
                );
            }
            SafetyTier::Allow => {
                if !streamed_text.is_empty() {
                    let remaining = actions_after_streamed_text(&parsed.actions, &streamed_text);
                    if remaining.is_empty() {
                        self.set_status("ready");
                        self.update_overlay(
                            "done",
                            Some("Streamed text into the active app".to_string()),
                        );
                        self.log("info", "streamed text action while JSON was arriving");
                    } else {
                        self.inject_actions(remaining, settings).await;
                    }
                } else {
                    self.inject_actions_with_context(parsed.actions, settings, replacement_context)
                        .await;
                }
            }
        }
    }

    async fn inject_actions(&self, actions: Vec<Action>, settings: Settings) {
        self.inject_actions_with_context(actions, settings, None)
            .await;
    }

    async fn inject_actions_with_context(
        &self,
        actions: Vec<Action>,
        settings: Settings,
        replacement_context: Option<FocusedTextContext>,
    ) {
        self.set_status("injecting");
        self.update_overlay("injecting", None);
        let abort = self.abort.clone();
        let logger = self.logger.clone();
        let result = tauri::async_runtime::spawn_blocking(move || {
            let mut replaced_selection = false;
            let actions_to_inject = if let Some(context) = replacement_context {
                let replacement = text_from_actions(&actions);
                if !replacement.is_empty()
                    && context::replace_preserved_selection(&context, &replacement)?
                {
                    replaced_selection = true;
                    actions
                        .iter()
                        .filter(|action| matches!(action, Action::Shortcut { .. }))
                        .cloned()
                        .collect::<Vec<_>>()
                } else {
                    actions.clone()
                }
            } else {
                actions.clone()
            };
            injection::inject(&actions_to_inject, &settings, &abort)?;
            Ok::<_, anyhow::Error>((actions, replaced_selection))
        })
        .await;

        match result {
            Ok(Ok((actions, replaced_selection))) => {
                let current_window = self.state.lock().current_window.clone();
                {
                    let mut state = self.state.lock();
                    if let Some(recording) = state.pending_feedback_recording.take() {
                        let model_inputs = state.model_inputs.iter().cloned().collect();
                        state.feedback_candidate = Some(FeedbackCandidate {
                            recording,
                            model_inputs,
                            window: current_window,
                        });
                    }
                }
                self.set_status("ready");
                self.update_overlay(
                    "done",
                    Some(format!("Injected {} action(s)", actions.len())),
                );
                if replaced_selection {
                    logger.log(
                        "info",
                        format!(
                            "replaced preserved selection via UI Automation, then handled {} action(s)",
                            actions.len()
                        ),
                    );
                } else {
                    logger.log("info", format!("injected {} action(s)", actions.len()));
                }
            }
            Ok(Err(err)) => {
                self.set_status("error");
                self.update_overlay("error", Some(format!("Injection failed: {err}")));
                logger.log("error", format!("injection failed: {err}"));
            }
            Err(err) => {
                self.set_status("error");
                self.update_overlay("error", Some(format!("Injection task failed: {err}")));
                logger.log("error", format!("injection task failed: {err}"));
            }
        }
    }

    fn update_overlay(&self, state: &str, text: Option<String>) {
        if let Some(app) = self.app.lock().as_ref() {
            if let Some(window) = app.get_webview_window("overlay") {
                let (transcript, pending_text) = {
                    let runtime = self.state.lock();
                    (
                        runtime.transcript.clone(),
                        runtime
                            .pending_actions
                            .as_ref()
                            .map(|actions| text_from_actions(actions))
                            .unwrap_or_default(),
                    )
                };
                let payload = serde_json::json!({
                    "state": state,
                    "text": text.unwrap_or_default(),
                    "transcript": transcript,
                    "pending_text": pending_text,
                });
                let (width, height) = overlay_dimensions(state);
                let _ = window.set_size(tauri::LogicalSize::new(width, height));
                let _ = window.set_ignore_cursor_events(state != "confirm");
                let _ = app.emit_to("overlay", "overlay-state", payload);
                match state {
                    "idle" => {
                        let _ = window.hide();
                    }
                    _ => {
                        position_overlay(app);
                        let _ = window.show();
                    }
                }
            }
        }
    }

    async fn run_autonomous_session(
        self: Arc<Self>,
        start: Instant,
        initial_context: Option<WindowContext>,
    ) {
        let settings = self.settings.lock().clone();
        self.log(
            "info",
            format!(
                "circle pattern detected; entering autonomous mode (vad_silence_ms={}, max_steps={})",
                settings.autonomous_vad_silence_ms, settings.autonomous_max_feedback_steps
            ),
        );
        // Clear any normal gesture session so its hold-timer doesn't try to
        // start standard recording on top of us.
        self.gesture.lock().take();
        self.abort.reset();
        self.set_status("autonomous-listening");
        self.update_overlay("recording", Some("Autonomous mode — speak your task".to_string()));

        // Pre-fetch full window context (with screenshot). Even if we already
        // have an initial_context from the gesture hook, we re-grab here so
        // the screenshot reflects the post-circle state rather than what the
        // user saw mid-gesture.
        let context = if settings.context_enabled {
            tokio::task::spawn_blocking(context::active_window_context_with_screenshot)
                .await
                .ok()
                .flatten()
                .or(initial_context)
        } else {
            initial_context
        };
        // Publish so the diagnostics panel renders the screenshot we'll be
        // sending to the model.
        self.state.lock().current_window = context.clone();
        self.emit_snapshot();

        // ElevenLabs Scribe Realtime v2 only supports `commit_strategy=manual`
        // (server-side VAD was rejected as `invalid_request`), so we drive
        // end-of-speech detection from the partial-transcript stream we get
        // back: once at least one non-empty partial has arrived, a configurable
        // window without further partial updates means the user is done.
        let buffer = self.audio.buffer();
        let log_core = Arc::clone(&self);
        let raw_logger: realtime::RawLogger = Arc::new(move |level, message| {
            log_core.log(level, message);
        });
        let saw_real_partial = Arc::new(AtomicBool::new(false));
        let last_partial_at = Arc::new(Mutex::new(Instant::now()));
        let saw_partial_clone = Arc::clone(&saw_real_partial);
        let last_partial_clone = Arc::clone(&last_partial_at);
        let partial_core = Arc::clone(&self);
        let realtime = realtime::RealtimeTranscription::start_with_logger(
            settings.clone(),
            Arc::clone(&buffer),
            start,
            move |partial| {
                let trimmed = partial.trim();
                if !trimmed.is_empty() && trimmed != "." {
                    saw_partial_clone.store(true, Ordering::SeqCst);
                    *last_partial_clone.lock() = Instant::now();
                }
                {
                    let mut state = partial_core.state.lock();
                    state.transcript = partial.clone();
                }
                partial_core.emit_snapshot();
                partial_core.update_overlay(
                    "autonomous-listening",
                    Some(if trimmed.is_empty() {
                        "Listening… speak your task".to_string()
                    } else {
                        format!("\u{1F3A4} {}", trimmed)
                    }),
                );
            },
            Some(raw_logger),
        );

        // Endpoint watchdog: wait up to 10s for the first partial, then
        // require `autonomous_vad_silence_ms` (clamped to >=1200ms) of no new
        // partial activity before declaring end-of-speech.
        let vad_settings = settings.clone();
        let vad_abort = self.abort.clone();
        let vad_core = Arc::clone(&self);
        let saw_partial_vad = Arc::clone(&saw_real_partial);
        let last_partial_vad = Arc::clone(&last_partial_at);
        let endpoint_handle = tauri::async_runtime::spawn(async move {
            let session_started = Instant::now();
            let pre_speech_grace = Duration::from_secs(10);
            let silence_window = Duration::from_millis(
                vad_settings.autonomous_vad_silence_ms.max(1200),
            );
            loop {
                tokio::time::sleep(Duration::from_millis(150)).await;
                if vad_abort.is_aborted() {
                    return AutonomousEndReason::Aborted;
                }
                if session_started.elapsed() >= MAX_RECORDING_DURATION {
                    vad_core.log("warn", "autonomous recording hit max duration");
                    return AutonomousEndReason::MaxDuration;
                }
                if !saw_partial_vad.load(Ordering::SeqCst) {
                    if session_started.elapsed() > pre_speech_grace {
                        vad_core.log(
                            "info",
                            "no speech detected within grace window; ending autonomous session",
                        );
                        return AutonomousEndReason::Silence;
                    }
                    continue;
                }
                let since_partial = last_partial_vad.lock().elapsed();
                if since_partial >= silence_window {
                    return AutonomousEndReason::Silence;
                }
            }
        });

        let end_reason = endpoint_handle.await.unwrap_or(AutonomousEndReason::Aborted);
        self.log(
            "info",
            format!("autonomous endpoint (partial-driven): {end_reason:?}"),
        );

        let transcript_result = realtime.finish().await;
        let transcript = match transcript_result {
            Ok(t) => t.text,
            Err(err) => {
                self.log("error", format!("autonomous transcription failed: {err}"));
                self.set_status("error");
                self.update_overlay("error", Some(format!("Transcription failed: {err}")));
                self.autonomous_active.store(false, Ordering::SeqCst);
                return;
            }
        };

        if matches!(end_reason, AutonomousEndReason::Aborted) || self.abort.is_aborted() {
            self.set_status("aborted");
            self.update_overlay("idle", None);
            self.autonomous_active.store(false, Ordering::SeqCst);
            return;
        }

        if transcript.trim().is_empty() {
            self.log("warn", "autonomous mode produced empty transcript; nothing to do");
            self.set_status("ready");
            self.update_overlay("idle", None);
            self.autonomous_active.store(false, Ordering::SeqCst);
            return;
        }

        // Run the agentic loop.
        self.state.lock().transcript = transcript.clone();
        self.emit_snapshot();
        self.run_autonomous_agent_loop(transcript, context, settings).await;
        self.autonomous_active.store(false, Ordering::SeqCst);
    }

    async fn run_autonomous_agent_loop(
        self: &Arc<Self>,
        transcript: String,
        mut context: Option<WindowContext>,
        settings: Settings,
    ) {
        let max_steps = settings.autonomous_max_feedback_steps.max(1);
        let mut history: Vec<model::AutonomousHistoryItem> = Vec::new();
        for step_index in 0..max_steps {
            if self.abort.is_aborted() {
                self.log("info", "autonomous loop aborted");
                break;
            }
            self.set_status(if step_index == 0 {
                "autonomous-planning"
            } else {
                "autonomous-following-up"
            });
            self.update_overlay(
                "processing",
                Some(format!("Autonomous step {}/{}", step_index + 1, max_steps)),
            );

            // Snapshot the model input for transparency.
            self.push_model_input(ModelInputSnapshot {
                ts: Utc::now().to_rfc3339(),
                stage: "autonomous".to_string(),
                endpoint: format!("{}/ai", settings.backend_url.trim_end_matches('/')),
                prompt: model::autonomous_prompt(
                    &transcript,
                    context.as_ref(),
                    &history,
                    step_index,
                    max_steps,
                    &settings.spoken_languages,
                    &settings.common_terms,
                ),
                reasoning_mode: Some("on".to_string()),
                reasoning_budget: Some(settings.autonomous_reasoning_budget),
                context: context.clone(),
                audio_path: None,
                audio_duration_ms: None,
                audio_format: None,
                output: None,
                output_ts: None,
                output_ok: None,
            });

            let response = self
                .model
                .run_autonomous_turn(
                    &settings,
                    &transcript,
                    context.as_ref(),
                    &history,
                    step_index,
                    max_steps,
                )
                .await;
            let content = match response {
                Ok(resp) => resp.content,
                Err(err) => {
                    self.log("error", format!("autonomous step {step_index} failed: {err}"));
                    self.attach_model_output("autonomous", &err.to_string(), false);
                    self.push_request_log(RequestLog {
                        ts: Utc::now().to_rfc3339(),
                        stage: "autonomous".to_string(),
                        ok: false,
                        transcript: transcript.clone(),
                        output: err.to_string(),
                        ttft_ms: None,
                        tokens_per_second: None,
                        total_ms: None,
                    });
                    self.set_status("error");
                    self.update_overlay("error", Some(format!("Autonomous step failed: {err}")));
                    break;
                }
            };
            self.attach_model_output("autonomous", &content, true);
            self.push_request_log(RequestLog {
                ts: Utc::now().to_rfc3339(),
                stage: "autonomous".to_string(),
                ok: true,
                transcript: transcript.clone(),
                output: content.clone(),
                ttft_ms: None,
                tokens_per_second: None,
                total_ms: None,
            });

            let (plan, actions, should_continue) =
                parse_autonomous_response(&content, settings.shortcuts_enabled);
            if actions.is_empty() {
                self.log(
                    "warn",
                    format!("autonomous step {step_index} produced no actions; stopping"),
                );
                break;
            }
            self.log(
                "info",
                format!("autonomous step {step_index} plan: {plan}; executing {} actions", actions.len()),
            );
            self.state.lock().parsed_actions = actions.clone();
            self.emit_snapshot();

            // Safety check on the batch — block destructive intents.
            let decision = safety::evaluate(&actions, &settings);
            if matches!(decision.tier, SafetyTier::Block) {
                self.log("warn", format!("autonomous step blocked: {}", decision.reason));
                self.update_overlay("blocked", Some(decision.reason));
                break;
            }

            history.push(model::AutonomousHistoryItem {
                step: step_index,
                plan: plan.clone(),
                executed_output: content.clone(),
            });
            self.inject_actions(actions, settings.clone()).await;

            if !should_continue || step_index + 1 >= max_steps {
                break;
            }

            // Brief settle, then re-grab context (including fresh screenshot)
            // so the next turn sees the result of what we just did.
            tokio::time::sleep(Duration::from_millis(350)).await;
            context = tokio::task::spawn_blocking(context::active_window_context_with_screenshot)
                .await
                .ok()
                .flatten();
            self.state.lock().current_window = context.clone();
            self.emit_snapshot();
        }
        self.set_status("ready");
        self.update_overlay("done", Some("Autonomous task complete".to_string()));
    }
}

#[derive(Debug, Clone, Copy)]
enum AutonomousEndReason {
    Silence,
    MaxDuration,
    Aborted,
}

#[derive(Debug, Clone, Copy)]
struct ArmingHint {
    clockwise: bool,
    progress: f64,
}

/// Parse the agentic response. Accepts either a JSON object with
/// `{plan, actions, continue, reason_to_stop}` shape or a plain action list
/// (as a fallback if the model drops the wrapper).
fn parse_autonomous_response(
    raw: &str,
    shortcuts_enabled: bool,
) -> (String, Vec<Action>, bool) {
    let trimmed = raw.trim().trim_start_matches("```json").trim_start_matches("```")
        .trim_end_matches("```").trim();
    if let Ok(value) = serde_json::from_str::<serde_json::Value>(trimmed) {
        let plan = value["plan"].as_str().unwrap_or("").to_string();
        let should_continue = value["continue"].as_bool().unwrap_or(false);
        let actions_json = value["actions"].clone();
        if !actions_json.is_null() {
            let wrapper = serde_json::json!({"actions": actions_json});
            if let Ok(serialized) = serde_json::to_string(&wrapper) {
                let parsed = parser::parse_output(&serialized, shortcuts_enabled);
                return (plan, parsed.actions, should_continue);
            }
        }
    }
    // Fallback: try parsing as the standard parser would.
    let parsed = parser::parse_output(trimmed, shortcuts_enabled);
    (String::new(), parsed.actions, false)
}

fn actions_after_streamed_text(actions: &[Action], streamed_text: &str) -> Vec<Action> {
    let mut remaining_streamed = streamed_text;
    let mut remaining_actions = Vec::new();
    for action in actions {
        match action {
            Action::Text { value } if !remaining_streamed.is_empty() => {
                if let Some(rest) = remaining_streamed.strip_prefix(value) {
                    remaining_streamed = rest;
                } else if let Some(rest) = value.strip_prefix(remaining_streamed) {
                    if !rest.is_empty() {
                        remaining_actions.push(Action::Text {
                            value: rest.to_string(),
                        });
                    }
                    remaining_streamed = "";
                } else {
                    remaining_actions.push(action.clone());
                }
            }
            _ => remaining_actions.push(action.clone()),
        }
    }
    remaining_actions
}

fn trigger_button_down(button: TriggerButton) -> bool {
    match button {
        TriggerButton::Left => context::left_mouse_button_down(),
        TriggerButton::Right => context::right_mouse_button_down(),
    }
}

fn text_from_actions(actions: &[Action]) -> String {
    actions
        .iter()
        .filter_map(|action| match action {
            Action::Text { value } => Some(value.as_str()),
            Action::Shortcut { .. } => None,
        })
        .collect::<Vec<_>>()
        .join("")
}

fn preserved_selection_context(context: Option<&WindowContext>) -> Option<FocusedTextContext> {
    context
        .and_then(|window| window.focused_text.as_ref())
        .filter(|text| {
            text.selected_text
                .as_ref()
                .map(|selected| !selected.is_empty())
                .unwrap_or(false)
        })
        .cloned()
}

fn should_buffer_interpretation(transcript: &str, context: Option<&WindowContext>) -> bool {
    let text = transcript.trim().to_ascii_lowercase();
    if text.is_empty() {
        return true;
    }
    let commandish = [
        "open ", "go to ", "search ", "press ", "hit ", "copy", "cut", "paste", "select", "enter",
    ]
    .iter()
    .any(|prefix| text.starts_with(prefix))
        || looks_like_navigation_transcript(&text);
    if commandish {
        return true;
    }

    context
        .and_then(|window| window.focused_text.as_ref())
        .and_then(|focused| focused.control_type.as_ref())
        .map(|kind| {
            let kind = kind.to_ascii_lowercase();
            kind.contains("address") || kind.contains("search") || kind.contains("combo")
        })
        .unwrap_or(false)
}

fn context_has_selection(context: Option<&WindowContext>) -> bool {
    context
        .and_then(|window| window.focused_text.as_ref())
        .and_then(|text| text.selected_text.as_ref())
        .map(|text| !text.trim().is_empty())
        .unwrap_or(false)
}

fn normalize_transcript_for_interpretation(
    transcript: &str,
    context: Option<&WindowContext>,
) -> String {
    let trimmed = transcript.trim();
    if trimmed.is_empty() {
        return String::new();
    }

    let lowered = trimmed.to_ascii_lowercase();
    let normalized = match lowered.as_str() {
        "and do" | "an do" | "undo voice" => "undo".to_string(),
        "and delete" | "an delete" => "delete".to_string(),
        "and enter" | "an enter" => "enter".to_string(),
        _ => {
            if let Some(rest) = lowered
                .strip_prefix("do control ")
                .or_else(|| lowered.strip_prefix("do ctrl "))
            {
                format!("control {}", rest.trim())
            } else if let Some(rest) = lowered.strip_prefix("hit control ") {
                format!("control {}", rest.trim())
            } else {
                trimmed.to_string()
            }
        }
    };

    if let Some(payload) = extract_line_directive_payload(&normalized) {
        return payload;
    }

    if let Some(command) = direct_terminal_command_hint(&normalized, context) {
        return command;
    }

    normalized
}

fn extract_line_directive_payload(transcript: &str) -> Option<String> {
    let lowered = transcript.trim().to_ascii_lowercase();
    let filler_stripped = lowered
        .trim_start_matches("okay, ")
        .trim_start_matches("okay ")
        .trim_start_matches("now, ")
        .trim_start_matches("now ")
        .trim_start_matches("please ");

    for (needle, token) in [
        ("on the next line", "{{Enter}}"),
        ("in the next line", "{{Enter}}"),
        ("next line", "{{Enter}}"),
        ("new line", "{{Enter}}"),
        ("next paragraph", "{{Enter}}{{Enter}}"),
        ("new paragraph", "{{Enter}}{{Enter}}"),
    ] {
        if let Some(index) = filler_stripped.find(needle) {
            let remainder = transcript.trim()[transcript
                .to_ascii_lowercase()
                .find(needle)
                .unwrap_or(index)
                + needle.len()..]
                .trim_start_matches(|c: char| c == ',' || c == ':' || c.is_whitespace())
                .trim_start_matches("type ")
                .trim_start_matches("write ")
                .trim_start_matches("say ")
                .trim();
            if remainder.is_empty() {
                return Some(token.to_string());
            }
            return Some(format!("{token}{remainder}"));
        }
    }
    None
}

fn direct_interpretation_override(
    transcript: &str,
    context: Option<&WindowContext>,
) -> Option<String> {
    let lowered = transcript.trim().to_ascii_lowercase();
    if lowered.is_empty() {
        return None;
    }
    if transcript.contains("{{") {
        return Some(transcript.trim().to_string());
    }

    if let Some(shortcut) = shortcut_override(&lowered) {
        return Some(shortcut);
    }

    if let Some(command) = direct_terminal_command_hint(&lowered, context) {
        return Some(command);
    }

    None
}

fn shortcut_override(lowered: &str) -> Option<String> {
    let repeat = repeat_count(lowered);
    let base = lowered
        .trim_end_matches(" twice")
        .trim_end_matches(" thrice")
        .trim_end_matches(" three times")
        .trim_end_matches(" two times")
        .trim_end_matches(" one time")
        .trim_end_matches(" once")
        .trim();

    let token = match base {
        "undo" | "and do" | "an do" | "control z" | "ctrl z" => "{{Ctrl+Z}}",
        "redo" | "control y" | "ctrl y" => "{{Ctrl+Y}}",
        "copy" | "copy this" | "copy that" | "control c" | "ctrl c" | "do control c"
        | "do ctrl c" => "{{Ctrl+C}}",
        "cut" | "cut this" | "control x" | "ctrl x" => "{{Ctrl+X}}",
        "paste" | "control v" | "ctrl v" => "{{Ctrl+V}}",
        "select all" | "control a" | "ctrl a" => "{{Ctrl+A}}",
        "save" | "control s" | "ctrl s" => "{{Ctrl+S}}",
        "find" | "search this page" | "control f" | "ctrl f" => "{{Ctrl+F}}",
        "new tab" | "control t" | "ctrl t" => "{{Ctrl+T}}",
        "close tab" | "control w" | "ctrl w" => "{{Ctrl+W}}",
        "enter" | "press enter" | "hit enter" | "submit" | "go" | "return" | "and enter"
        | "an enter" => "{{Enter}}",
        "tab" | "press tab" => "{{Tab}}",
        "escape" | "esc" | "press escape" => "{{Escape}}",
        "backspace" | "press backspace" => "{{Backspace}}",
        "delete" | "delete this" | "delete that" | "delete selected" | "remove this"
        | "erase this" | "clear this" | "and delete" | "an delete" => "{{Delete}}",
        "up" | "arrow up" | "press up" => "{{Up}}",
        "down" | "arrow down" | "press down" => "{{Down}}",
        "left" | "arrow left" | "press left" => "{{Left}}",
        "right" | "arrow right" | "press right" => "{{Right}}",
        _ => return None,
    };

    Some(
        std::iter::repeat_n(token, repeat)
            .collect::<Vec<_>>()
            .join(""),
    )
}

fn repeat_count(text: &str) -> usize {
    if text.contains("thrice") || text.contains("three times") {
        3
    } else if text.contains("twice") || text.contains("two times") {
        2
    } else {
        1
    }
}

fn direct_terminal_command_hint(
    transcript: &str,
    context: Option<&WindowContext>,
) -> Option<String> {
    let terminal_kind = terminal_context_kind(context)?;
    let lowered = transcript.trim().to_ascii_lowercase();
    let enter = "{{Enter}}";

    let command = if lowered.contains("ip address") || lowered.contains("ip config") {
        "ipconfig".to_string()
    } else if lowered.contains("list everything")
        || lowered.contains("list all")
        || lowered.contains("show everything")
    {
        match terminal_kind {
            TerminalKind::Cmd => "dir /a".to_string(),
            TerminalKind::PowerShell => "Get-ChildItem -Force".to_string(),
        }
    } else {
        return None;
    };

    Some(format!("{command}{enter}"))
}

#[derive(Clone, Copy)]
enum TerminalKind {
    Cmd,
    PowerShell,
}

fn terminal_context_kind(context: Option<&WindowContext>) -> Option<TerminalKind> {
    let ctx = context?;
    let app = ctx.app_name.to_ascii_lowercase();
    let title = ctx.title.to_ascii_lowercase();

    if app.contains("cmd.exe") || title.contains("command prompt") {
        Some(TerminalKind::Cmd)
    } else if app.contains("powershell")
        || app.contains("pwsh")
        || title.contains("powershell")
        || (app.contains("windowsterminal") && !title.contains("cmd"))
    {
        Some(TerminalKind::PowerShell)
    } else {
        None
    }
}

fn should_use_thinking_handoff(
    settings: &Settings,
    transcript: &str,
    context: Option<&WindowContext>,
) -> bool {
    if !settings.thinking_handoff_enabled {
        return false;
    }

    let transcript_text = transcript.trim();
    if transcript_text.is_empty() {
        return false;
    }
    if looks_like_navigation_transcript(&transcript_text.to_ascii_lowercase()) {
        return false;
    }

    let lowered = transcript_text.to_ascii_lowercase();
    let has_rewrite_intent = [
        "rewrite",
        "rephrase",
        "paraphrase",
        "translate",
        "summarize",
        "summarise",
        "polish",
        "proofread",
        "grammar",
        "grammer",
        "fix this",
        "correct this",
        "make this clearer",
        "improve this",
        "shorten this",
        "expand this",
        "format this",
        "fix the grammar",
        "translate this",
    ]
    .iter()
    .any(|phrase| lowered.contains(phrase));
    if !has_rewrite_intent {
        return false;
    }

    let selected_len = context
        .and_then(|window| window.focused_text.as_ref())
        .and_then(|text| text.selected_text.as_ref())
        .map(|text| text.trim().chars().count())
        .unwrap_or(0);
    let selected_is_paragraph = context
        .and_then(|window| window.focused_text.as_ref())
        .and_then(|text| text.selected_text.as_ref())
        .map(|text| text.contains('\n') || text.matches(". ").count() >= 2 || text.len() >= 180)
        .unwrap_or(false);
    let has_selection = selected_len > 0;

    (has_selection
        && [
            "translate",
            "rewrite",
            "rephrase",
            "paraphrase",
            "grammar",
            "grammer",
            "proofread",
            "polish",
            "format this",
            "fix this",
            "correct this",
            "shorten this",
            "expand this",
            "make this clearer",
            "improve this",
        ]
        .iter()
        .any(|phrase| lowered.contains(phrase)))
        || transcript_text.chars().count() >= settings.thinking_handoff_min_chars
        || selected_len >= settings.thinking_handoff_min_chars
        || selected_is_paragraph
}

fn is_continuity_worthy(item: &RecentTextContext) -> bool {
    let output = item.output.to_ascii_lowercase();
    let transcript = item.transcript.to_ascii_lowercase();
    item.stage.contains("thinking")
        || output.chars().count() >= 24
        || output.contains(char::is_whitespace)
        || transcript.contains("rewrite")
        || transcript.contains("translate")
        || transcript.contains("grammar")
        || transcript.contains("summar")
}

fn is_recent_command_noise(log: &RequestLog) -> bool {
    let output = log.output.trim().to_ascii_lowercase();
    let transcript = log.transcript.trim().to_ascii_lowercase();
    output.is_empty()
        || output.contains("{{")
        || looks_like_navigation_transcript(&output)
        || output.starts_with("http://")
        || output.starts_with("https://")
        || output.starts_with("cd ")
        || output == "dir"
        || output.starts_with("dir ")
        || output.starts_with("get-childitem")
        || output.starts_with("git ")
        || output.starts_with("npm ")
        || output.starts_with("cargo ")
        || output.starts_with("python ")
        || output == "ipconfig"
        || transcript == "press enter"
        || transcript == "undo"
}

#[cfg(test)]
mod tests {
    use super::*;

    fn selected_context(selected_text: &str) -> WindowContext {
        WindowContext {
            title: "Editor".to_string(),
            app_name: "notepad.exe".to_string(),
            cursor_x: 0,
            cursor_y: 0,
            focused_text: Some(FocusedTextContext {
                source: "uia".to_string(),
                element_name: None,
                control_type: Some("Edit".to_string()),
                class_name: None,
                automation_id: None,
                parent_name: None,
                parent_class: None,
                parent_control_type: None,
                text_before_cursor: Some(String::new()),
                selected_text: Some(selected_text.to_string()),
                text_after_cursor: Some(String::new()),
                full_text: None,
                truncated: false,
                cursor_known: true,
                element_bounds: None,
            }),
            cursor_screenshot: None,
        }
    }

    #[test]
    fn thinking_handoff_triggers_for_rewrite_of_long_selection() {
        let settings = Settings::default();
        let context = selected_context(
            "this is a long paragraph that should be rewritten for clarity and grammar. it has several sentences and plenty of text to justify the handoff. the wording is repetitive, the structure is awkward, and the tone needs to sound much more professional for a client email. please smooth it out while preserving the intent and the key details.",
        );
        assert!(should_use_thinking_handoff(
            &settings,
            "rewrite this to be more professional",
            Some(&context)
        ));
    }

    #[test]
    fn thinking_handoff_skips_navigation_commands() {
        let settings = Settings::default();
        assert!(!should_use_thinking_handoff(&settings, "gmail.com", None));
    }

    #[test]
    fn thinking_handoff_triggers_for_short_translation_with_selection() {
        let settings = Settings::default();
        let context = selected_context("good morning team");
        assert!(should_use_thinking_handoff(
            &settings,
            "Translate this also into Spanish.",
            Some(&context)
        ));
    }

    #[test]
    fn normalizes_undo_misrecognition() {
        assert_eq!(
            normalize_transcript_for_interpretation("and do", None),
            "undo".to_string()
        );
        assert_eq!(
            direct_interpretation_override("undo", None),
            Some("{{Ctrl+Z}}".to_string())
        );
    }

    #[test]
    fn extracts_next_line_directive_as_shortcut_text() {
        assert_eq!(
            normalize_transcript_for_interpretation(
                "Okay, now on the next line type thank you for your help",
                None
            ),
            "{{Enter}}thank you for your help".to_string()
        );
    }
}

fn looks_like_navigation_transcript(text: &str) -> bool {
    if text.contains(char::is_whitespace) {
        return false;
    }
    text.starts_with("http://")
        || text.starts_with("https://")
        || text.starts_with("www.")
        || [
            ".com", ".org", ".net", ".io", ".ai", ".dev", ".app", ".co", ".in",
        ]
        .iter()
        .any(|suffix| text.ends_with(suffix))
}

/// Strip png_base64 from a JSON value, saving any found images as PNG files.
/// Returns the modified JSON and a list of saved paths.
fn extract_screenshots(
    val: &mut serde_json::Value,
    screenshots_dir: &std::path::Path,
    prefix: &str,
) {
    match val {
        serde_json::Value::Object(map) => {
            if let Some(b64_val) = map.remove("png_base64") {
                if let Some(b64_str) = b64_val.as_str() {
                    if let Ok(bytes) = general_purpose::STANDARD.decode(b64_str) {
                        let filename = format!("{}_{}.png", prefix, Utc::now().timestamp_millis());
                        let path = screenshots_dir.join(&filename);
                        if fs::write(&path, bytes).is_ok() {
                            map.insert(
                                "screenshot_path".to_string(),
                                serde_json::Value::String(path.to_string_lossy().to_string()),
                            );
                        }
                    }
                }
            }
            for v in map.values_mut() {
                extract_screenshots(v, screenshots_dir, prefix);
            }
        }
        serde_json::Value::Array(arr) => {
            for v in arr.iter_mut() {
                extract_screenshots(v, screenshots_dir, prefix);
            }
        }
        _ => {}
    }
}

fn write_feedback_example(
    candidate: &FeedbackCandidate,
    label: &FeedbackLabel,
    expected_output: Option<String>,
) -> anyhow::Result<PathBuf> {
    let dataset_dir = settings::config_dir().join("dataset");
    let audio_dir = dataset_dir.join("audio");
    let screenshots_dir = dataset_dir.join("screenshots");
    fs::create_dir_all(&audio_dir)?;
    fs::create_dir_all(&screenshots_dir)?;

    let label_text = match label {
        FeedbackLabel::Positive => "positive",
        FeedbackLabel::Negative => "negative",
    };
    let ts_ms = Utc::now().timestamp_millis();
    let audio_path = audio_dir.join(format!(
        "{}_{}_{}_.wav",
        candidate.recording.id, label_text, ts_ms
    ));
    fs::copy(&candidate.recording.audio_path, &audio_path)?;

    // Serialize model_inputs and window to JSON, extracting any screenshots
    let mut inputs_val =
        serde_json::to_value(&candidate.model_inputs).unwrap_or(serde_json::Value::Null);
    extract_screenshots(
        &mut inputs_val,
        &screenshots_dir,
        &format!("{}_{}", candidate.recording.id, label_text),
    );

    let mut window_val = serde_json::to_value(&candidate.window).unwrap_or(serde_json::Value::Null);
    extract_screenshots(
        &mut window_val,
        &screenshots_dir,
        &format!("{}_{}_win", candidate.recording.id, label_text),
    );

    let example = serde_json::json!({
        "ts": Utc::now().to_rfc3339(),
        "label": label,
        "audio_path": audio_path.to_string_lossy(),
        "transcript": &candidate.recording.transcript,
        "output": &candidate.recording.output,
        "expected_output": expected_output,
        "actions": &candidate.recording.actions,
        "model_inputs": inputs_val,
        "audio_duration_ms": candidate.recording.audio_duration_ms,
        "transcription_ttft_ms": candidate.recording.transcription_ttft_ms,
        "interpretation_ttft_ms": candidate.recording.interpretation_ttft_ms,
        "window": window_val,
    });

    let path = dataset_dir.join("feedback.jsonl");
    let mut file = OpenOptions::new().create(true).append(true).open(&path)?;
    writeln!(file, "{}", serde_json::to_string(&example)?)?;
    Ok(path)
}

fn replace_text_actions(actions: Vec<Action>, replacement: String) -> Vec<Action> {
    let mut inserted = false;
    let mut next = Vec::new();
    for action in actions {
        match action {
            Action::Text { .. } if !inserted => {
                if !replacement.is_empty() {
                    next.push(Action::Text {
                        value: replacement.clone(),
                    });
                }
                inserted = true;
            }
            Action::Text { .. } => {}
            other => next.push(other),
        }
    }
    if !inserted && !replacement.is_empty() {
        next.insert(0, Action::Text { value: replacement });
    }
    next
}

fn overlay_dimensions(state: &str) -> (f64, f64) {
    match state {
        "confirm" => (430.0, 214.0),
        "autonomous-arming" | "autonomous-disarming" => (380.0, 110.0),
        _ => (360.0, 96.0),
    }
}

fn create_overlay_window(app: &tauri::App) -> tauri::Result<()> {
    let (width, height) = overlay_dimensions("idle");
    let overlay =
        WebviewWindowBuilder::new(app, "overlay", WebviewUrl::App("index.html?overlay".into()))
            .title("Voice Keyboard State")
            .inner_size(width, height)
            .decorations(false)
            .transparent(true)
            .always_on_top(true)
            .skip_taskbar(true)
            .resizable(false)
            .visible(false)
            .shadow(false)
            .build()?;
    let _ = overlay.set_ignore_cursor_events(true);
    position_overlay(app.handle());
    Ok(())
}

fn position_overlay(app: &tauri::AppHandle) {
    if let Some(window) = app.get_webview_window("overlay") {
        if let Ok(Some(monitor)) = window.primary_monitor() {
            let size = monitor.size();
            let scale = monitor.scale_factor();
            let logical_width = size.width as f64 / scale;
            let logical_height = size.height as f64 / scale;
            let window_size = window
                .inner_size()
                .ok()
                .map(|s| (s.width as f64 / scale, s.height as f64 / scale))
                .unwrap_or_else(|| overlay_dimensions("idle"));
            let x = ((logical_width - window_size.0) / 2.0).max(12.0);
            let bottom_margin = if window_size.1 > 140.0 { 110.0 } else { 28.0 };
            let y = (logical_height - window_size.1 - bottom_margin).max(12.0);
            let _ = window.set_position(tauri::LogicalPosition::new(x, y));
        }
    }
}

fn temp_wav_path() -> PathBuf {
    std::env::temp_dir().join(format!(
        "voice-keyboard-{}.wav",
        chrono::Utc::now().timestamp_millis()
    ))
}

#[tauri::command]
fn get_status(core: tauri::State<'_, Arc<AppCore>>) -> StatusSnapshot {
    core.snapshot()
}

#[tauri::command]
fn start_hook(core: tauri::State<'_, Arc<AppCore>>) -> Result<StatusSnapshot, String> {
    core.start_workers().map_err(|e| e.to_string())?;
    Ok(core.snapshot())
}

#[tauri::command]
fn stop_hook(core: tauri::State<'_, Arc<AppCore>>) -> StatusSnapshot {
    core.stop_hook();
    core.snapshot()
}

#[tauri::command]
fn set_paused(core: tauri::State<'_, Arc<AppCore>>, paused: bool) -> StatusSnapshot {
    core.set_paused(paused);
    core.snapshot()
}

#[tauri::command]
async fn shutdown_app(core: tauri::State<'_, Arc<AppCore>>) -> Result<(), String> {
    core.shutdown().await;
    Ok(())
}

#[tauri::command]
fn snapshot_context(core: tauri::State<'_, Arc<AppCore>>) -> StatusSnapshot {
    let context = context::active_window_context_with_screenshot();
    core.state.lock().current_window = context;
    core.emit_snapshot();
    core.snapshot()
}

#[tauri::command]
fn abort_injection(core: tauri::State<'_, Arc<AppCore>>) -> StatusSnapshot {
    core.abort.abort();
    core.set_status("aborted");
    core.log("warn", "injection abort requested from UI");
    core.snapshot()
}

#[tauri::command]
async fn confirm_pending(core: tauri::State<'_, Arc<AppCore>>) -> Result<StatusSnapshot, String> {
    let (actions, replacement_context) = {
        let mut state = core.state.lock();
        (
            state.pending_actions.take(),
            state.pending_replacement_context.take(),
        )
    };
    if let Some(actions) = actions {
        let settings = core.settings.lock().clone();
        core.inject_actions_with_context(actions, settings, replacement_context)
            .await;
    }
    Ok(core.snapshot())
}

#[tauri::command]
async fn confirm_pending_text(
    core: tauri::State<'_, Arc<AppCore>>,
    text: String,
) -> Result<StatusSnapshot, String> {
    let (actions, replacement_context) = {
        let mut state = core.state.lock();
        (
            state.pending_actions.take(),
            state.pending_replacement_context.take(),
        )
    };
    if let Some(actions) = actions {
        let settings = core.settings.lock().clone();
        core.inject_actions_with_context(
            replace_text_actions(actions, text),
            settings,
            replacement_context,
        )
        .await;
    }
    Ok(core.snapshot())
}

#[tauri::command]
fn deny_pending(core: tauri::State<'_, Arc<AppCore>>) -> StatusSnapshot {
    let mut state = core.state.lock();
    state.pending_actions = None;
    state.pending_replacement_context = None;
    state.pending_feedback_recording = None;
    drop(state);
    core.set_status("ready");
    core.log("info", "pending actions denied");
    core.snapshot()
}

#[tauri::command]
fn save_feedback_example(
    core: tauri::State<'_, Arc<AppCore>>,
    correct: bool,
    recording_id: Option<u64>,
    expected_output: Option<String>,
) -> Result<StatusSnapshot, String> {
    let label = if correct {
        FeedbackLabel::Positive
    } else {
        FeedbackLabel::Negative
    };
    core.save_feedback(label, recording_id, expected_output)
        .map_err(|e| e.to_string())?;
    Ok(core.snapshot())
}

#[tauri::command]
fn open_dataset_folder() -> Result<(), String> {
    let dataset_dir = settings::config_dir().join("dataset");
    std::fs::create_dir_all(&dataset_dir).map_err(|e| e.to_string())?;
    std::process::Command::new("explorer")
        .arg(&dataset_dir)
        .spawn()
        .map_err(|e| e.to_string())?;
    Ok(())
}

#[tauri::command]
fn list_microphones() -> Result<Vec<AudioInputDevice>, String> {
    audio::list_input_devices().map_err(|e| e.to_string())
}

#[tauri::command]
fn refresh_microphones(core: tauri::State<'_, Arc<AppCore>>) -> Result<StatusSnapshot, String> {
    let devices = audio::list_input_devices().map_err(|e| e.to_string())?;
    let selected = core.settings.lock().microphone_device.clone();
    if !selected.trim().is_empty() && !devices.iter().any(|device| device.id == selected) {
        core.log(
            "warn",
            format!("selected microphone not found; using system default: {selected}"),
        );
    }
    Ok(core.snapshot())
}

#[tauri::command]
fn save_settings_cmd(
    core: tauri::State<'_, Arc<AppCore>>,
    settings: Settings,
) -> Result<StatusSnapshot, String> {
    let old_mic = core.settings.lock().microphone_device.clone();
    settings::save_settings(&settings).map_err(|e| e.to_string())?;
    core.audio
        .buffer()
        .set_max_history(Duration::from_secs(settings.rolling_history_seconds));
    if old_mic != settings.microphone_device && core.audio.is_running() {
        core.audio.stop();
        core.audio
            .start_with_device(&settings.microphone_device)
            .map_err(|e| e.to_string())?;
    }
    *core.settings.lock() = settings;
    core.log("info", "settings saved");
    Ok(core.snapshot())
}

impl AppCore {
    /// Measure ambient noise from the rolling audio buffer and set the VAD
    /// threshold accordingly. Used both for the manual calibrate button and
    /// for the automatic calibration that runs once at startup.
    fn auto_calibrate_vad(&self) -> Result<(), String> {
        let end = Instant::now();
        let start = end - Duration::from_secs(3);
        let segment = self.audio.buffer().extract(start, end);
        let samples = to_mono_16k(&segment);
        if samples.len() < audio::TARGET_SAMPLE_RATE as usize {
            return Err(
                "not enough microphone history yet; wait a second and try again".to_string(),
            );
        }
        let noise_peak = audio::max_window_rms(&samples, 250);
        let threshold = (noise_peak * 1.8 + 0.0015).clamp(0.002, 0.02);
        let mut settings = self.settings.lock().clone();
        settings.vad_rms_threshold = threshold;
        settings.vad_calibrated = true;
        settings::save_settings(&settings).map_err(|e| e.to_string())?;
        *self.settings.lock() = settings;
        self.log(
            "info",
            format!(
                "audio calibrated: ambient peak rms {noise_peak:.4}, VAD threshold {threshold:.4}"
            ),
        );
        self.emit_snapshot();
        Ok(())
    }
}

#[tauri::command]
fn calibrate_audio(core: tauri::State<'_, Arc<AppCore>>) -> Result<StatusSnapshot, String> {
    core.auto_calibrate_vad()?;
    Ok(core.snapshot())
}

#[tauri::command]
fn skip_calibration(core: tauri::State<'_, Arc<AppCore>>) -> Result<StatusSnapshot, String> {
    let mut settings = core.settings.lock().clone();
    settings.vad_calibrated = true;
    settings.calibration_prompt_enabled = false;
    settings::save_settings(&settings).map_err(|e| e.to_string())?;
    *core.settings.lock() = settings;
    core.log("info", "audio calibration prompt dismissed");
    Ok(core.snapshot())
}

#[tauri::command]
async fn test_model(core: tauri::State<'_, Arc<AppCore>>) -> Result<StatusSnapshot, String> {
    let settings = core.settings.lock().clone();
    core.model
        .interpret_streaming_text(
            &settings,
            "type hello",
            None,
            &[],
            InterpretationMode::Fast,
            |_| Ok(()),
        )
        .await
        .map_err(|e| e.to_string())?;
    core.log("info", "online backend response check passed");
    Ok(core.snapshot())
}

#[tauri::command]
fn test_parsing(core: tauri::State<'_, Arc<AppCore>>, input: String) -> StatusSnapshot {
    let settings = core.settings.lock().clone();
    let parsed = parser::parse_output(&input, settings.shortcuts_enabled);
    core.state.lock().parsed_actions = parsed.actions;
    core.log("info", "parser test completed");
    core.snapshot()
}

#[tauri::command]
fn test_audio(core: tauri::State<'_, Arc<AppCore>>) -> StatusSnapshot {
    let end = Instant::now();
    let start = end - Duration::from_secs(2);
    let segment = core.audio.buffer().extract(start, end);
    let samples = to_mono_16k(&segment);
    core.log(
        "info",
        format!(
            "audio test: {} samples, rms {:.4}",
            samples.len(),
            audio::rms(&samples)
        ),
    );
    core.snapshot()
}

#[tauri::command]
fn play_recording(core: tauri::State<'_, Arc<AppCore>>, id: u64) -> Result<StatusSnapshot, String> {
    let recording = core
        .state
        .lock()
        .recordings
        .iter()
        .find(|entry| entry.id == id)
        .cloned()
        .ok_or_else(|| "recording not found".to_string())?;
    play_wav(&recording.audio_path).map_err(|e| e.to_string())?;
    core.log("info", format!("playing recording {}", recording.id));
    Ok(core.snapshot())
}

fn play_wav(path: &str) -> anyhow::Result<()> {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x08000000;
        let script = format!(
            "Add-Type -AssemblyName System; $p = New-Object System.Media.SoundPlayer '{}'; $p.PlaySync();",
            path.replace('\'', "''")
        );
        std::process::Command::new("powershell")
            .args([
                "-NoProfile",
                "-ExecutionPolicy",
                "Bypass",
                "-Command",
                &script,
            ])
            .creation_flags(CREATE_NO_WINDOW)
            .spawn()?;
        Ok(())
    }
    #[cfg(not(windows))]
    {
        let _ = path;
        anyhow::bail!("recording playback is only implemented on Windows")
    }
}

#[tauri::command]
async fn test_injection(core: tauri::State<'_, Arc<AppCore>>) -> Result<StatusSnapshot, String> {
    let mut settings = core.settings.lock().clone();
    settings.dry_run = true;
    core.inject_actions(
        vec![Action::Text {
            value: "voice keyboard dry run".to_string(),
        }],
        settings,
    )
    .await;
    Ok(core.snapshot())
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    tracing_subscriber::fmt::init();
    let core = AppCore::new();
    let core_for_close = core.clone();
    tauri::Builder::default()
        .manage(core.clone())
        .setup(move |app| {
            create_overlay_window(app)?;
            core.set_app(app.handle().clone());
            let core_for_start = core.clone();
            tauri::async_runtime::spawn(async move {
                if let Err(err) = core_for_start.start_workers() {
                    core_for_start.log("error", format!("startup failed: {err}"));
                    core_for_start.set_status("error");
                }
            });
            Ok(())
        })
        .on_window_event(move |window, event| {
            if window.label() == "main" {
                if let WindowEvent::CloseRequested { api, .. } = event {
                    api.prevent_close();
                    let core = core_for_close.clone();
                    tauri::async_runtime::spawn(async move {
                        core.shutdown().await;
                    });
                }
            }
        })
        .invoke_handler(tauri::generate_handler![
            get_status,
            start_hook,
            stop_hook,
            set_paused,
            shutdown_app,
            snapshot_context,
            abort_injection,
            confirm_pending,
            confirm_pending_text,
            deny_pending,
            save_feedback_example,
            open_dataset_folder,
            list_microphones,
            refresh_microphones,
            save_settings_cmd,
            calibrate_audio,
            skip_calibration,
            test_audio,
            test_model,
            test_parsing,
            play_recording,
            test_injection
        ])
        .run(tauri::generate_context!())
        .expect("error while running Voice Keyboard");
}
