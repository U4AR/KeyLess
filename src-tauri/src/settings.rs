use anyhow::Context;
use directories::ProjectDirs;
use serde::{Deserialize, Serialize};
use std::{fs, path::PathBuf};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    pub audio_chunk_ms: u64,
    pub rolling_history_seconds: u64,
    pub pre_roll_ms: u64,
    pub trigger_hold_ms: u64,
    pub right_click_trigger_enabled: bool,
    pub movement_tolerance_px: f64,
    pub vad_rms_threshold: f32,
    pub vad_calibrated: bool,
    pub calibration_prompt_enabled: bool,
    pub shortcuts_enabled: bool,
    pub context_enabled: bool,
    pub dry_run: bool,
    pub confirm_large_text_chars: usize,
    pub confirm_close_shortcuts: bool,
    pub kill_switch_enabled: bool,
    pub injection_delay_ms: u64,
    pub backend_url: String,
    pub microphone_device: String,
    pub scribe_keyterms: String,
    pub scribe_no_verbatim: bool,
    pub online_model: String,
    pub log_retention_bytes: u64,
    pub common_terms: String,
    #[serde(alias = "languages")]
    pub spoken_languages: String,
    pub recent_context_enabled: bool,
    pub recent_context_max_requests: usize,
    pub recent_context_window_seconds: u64,
    pub recent_context_max_items: usize,
    pub thinking_handoff_enabled: bool,
    pub thinking_handoff_min_chars: usize,
    pub thinking_handoff_reasoning_budget: i32,
    pub thinking_handoff_context_items: usize,
    /// Autonomous-mode trigger: the user draws a roughly circular pattern with the
    /// mouse while holding the trigger button. When enabled, this drops into an
    /// agentic flow that uses voice-activity detection to end-point the utterance
    /// and runs a multi-step agent that may chain shortcuts, navigate UIs, and
    /// optionally take screenshot-grounded follow-up steps.
    pub autonomous_mode_enabled: bool,
    /// Minimum bounding-box diagonal (px) of the circular motion before we treat
    /// the gesture as a real circle. Filters out small jitter.
    pub autonomous_circle_min_diameter_px: f64,
    /// Cumulative turning angle (radians) required to count as a full loop. Tau
    /// (~6.28) means one full revolution; lower = more permissive.
    pub autonomous_circle_min_turn_radians: f64,
    /// Silence duration (ms) after the last speech sample before the VAD endpoint
    /// fires in autonomous mode.
    pub autonomous_vad_silence_ms: u64,
    /// Maximum agentic feedback iterations. 1 = single-shot batch; higher values
    /// allow the model to take a screenshot after each step.
    pub autonomous_max_feedback_steps: u32,
    pub autonomous_reasoning_budget: i32,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            audio_chunk_ms: 500,
            rolling_history_seconds: 30,
            pre_roll_ms: 2000,
            trigger_hold_ms: 450,
            right_click_trigger_enabled: false,
            movement_tolerance_px: 12.0,
            vad_rms_threshold: 0.008,
            vad_calibrated: false,
            calibration_prompt_enabled: true,
            shortcuts_enabled: true,
            context_enabled: true,
            dry_run: false,
            confirm_large_text_chars: 800,
            confirm_close_shortcuts: true,
            kill_switch_enabled: true,
            injection_delay_ms: 20,
            backend_url: "https://yellow-unit-da63.unity4ar.workers.dev".to_string(),
            microphone_device: String::new(),
            scribe_keyterms: String::new(),
            scribe_no_verbatim: false,
            online_model: String::new(),
            log_retention_bytes: 5 * 1024 * 1024,
            common_terms: String::new(),
            spoken_languages: "English".to_string(),
            recent_context_enabled: true,
            recent_context_max_requests: 5,
            recent_context_window_seconds: 60,
            recent_context_max_items: 5,
            thinking_handoff_enabled: true,
            thinking_handoff_min_chars: 250,
            thinking_handoff_reasoning_budget: 64,
            thinking_handoff_context_items: 3,
            autonomous_mode_enabled: true,
            autonomous_circle_min_diameter_px: 140.0,
            autonomous_circle_min_turn_radians: 5.5,
            autonomous_vad_silence_ms: 900,
            autonomous_max_feedback_steps: 3,
            autonomous_reasoning_budget: 128,
        }
    }
}

pub fn config_dir() -> PathBuf {
    ProjectDirs::from("local", "CppGemma", "VoiceKeyboard")
        .map(|d| d.config_dir().to_path_buf())
        .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")))
}

fn preferred_settings_path() -> PathBuf {
    config_dir().join("settings.json")
}

fn readable_settings_paths() -> Vec<PathBuf> {
    vec![preferred_settings_path()]
}

pub fn load_settings() -> Settings {
    for path in readable_settings_paths() {
        if let Ok(text) = fs::read_to_string(path) {
            return serde_json::from_str(&text).unwrap_or_default();
        }
    }
    Settings::default()
}

pub fn save_settings(settings: &Settings) -> anyhow::Result<()> {
    let path = preferred_settings_path();
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let text = serde_json::to_string_pretty(settings)?;
    fs::write(&path, text).with_context(|| format!("failed to write {}", path.display()))
}
