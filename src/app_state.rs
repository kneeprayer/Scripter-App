//! Central desktop application state, subtitle buffer, and unified action enum.

use std::time::{Duration, Instant};

use crate::loopback::LoopbackDeviceOption;
use crate::prefs::{Prefs, load_prefs};
use crate::stt::SttModelOption;

#[derive(Debug, Clone)]
pub enum AppAction {
    ToggleMic,
    ToggleTranslate,
    ToggleHide,
    ToggleRecord,
    ClearSubtitles,
    CycleStt,
    CycleTarget,
    SetSttLang(String),
    SetVadThreshold(u8),
    SetTargetLang(String),
    SetUiLang(String),
    SetAudioSource(String),
    SetLoopbackDevice(String),
    SetMic(String),
    SetSttModel(String),
    SetLlmModel(String),
    RefreshModels,
    ToggleFloating,
    ToggleAlwaysOnTop,
    ToggleClickThrough,
    SetMonitor(usize),
    ToggleEditLayout,
    ExitEditLayout,
    ApplyPositionPreset(String),
    ResetLayout,
    ToggleAutostart,
    OpenSettings,
    CloseSettings,
    SetBgColor(String),
    SetFloatingOpacity(u8),
    SetCaptionOpacity(u8),
    ToggleCaptionBorder,
    SetCaptionBorderColor(String),
    SetCaptionBorderOpacity(u8),
    SetSrcFont(String),
    SetSrcSize(u16),
    SetSrcColor(String),
    SetSrcMaxLines(u8),
    SetDstFont(String),
    SetDstSize(u16),
    SetDstColor(String),
    SetDstMaxLines(u8),
    SetRecordTranslation(bool),
    SetRecordPrefix(String),
    SetRecordDatetimeFormat(String),
    SetRecordFileFormat(String),
    PickRecordDir,
    ResetRecordDir,
    SetShortcut(ShortcutField, String),
    ResetShortcuts,
    ResetAllPrefs,
    // Screen OCR Translation actions
    ToggleOcr,
    CopyOcrTranslation,
    ToggleOcrRecord,
    SetOcrRecordIncludeSource(bool),
    SetOcrRecordPrefix(String),
    SetOcrRecordDatetimeFormat(String),
    SetOcrRecordFileFormat(String),
    PickOcrRecordDir,
    ResetOcrRecordDir,
    ToggleEditOcr,
    ExitOcrEdit,
    ResetOcrCaptureBox,
    ApplyOcrDisplayPreset(String),
    SetOcrCaptureMonitor(usize),
    SetOcrDisplayMonitor(usize),
    SetOcrLang(String),
    SetOcrTargetLang(String),
    ToggleOcrShowSource,
    ToggleOcrCaptureBorder,
    SetOcrBorderColor(String),
    SetOcrBorderOpacity(u8),
    SetOcrSensitivity(u8),
    SetOcrFont(String),
    SetOcrFontSize(u16),
    SetOcrTextColor(String),
    SetOcrBgColor(String),
    SetOcrBgOpacity(u8),
    SetOcrMaxLines(u8),
    RestartApp,
    Quit,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShortcutField {
    ToggleMic,
    Clear,
    ToggleTranslate,
    ToggleHide,
    ToggleRecord,
    CycleStt,
    CycleTarget,
    ToggleOcr,
    EditOcrCapture,
    ToggleFloating,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MonitorInfo {
    pub idx: usize,
    pub display_id: u32,
    pub label: String,
}

pub struct AppState {
    pub prefs: Prefs,
    pub running: bool,
    pub editing_layout: bool,
    pub editing_ocr: bool,
    pub rms_level: f32,
    pub speaking: bool,
    pub committed_src: String,
    pub committed_dst: String,
    pub live_src: String,
    pub live_dst: String,
    pub active_seq: u64,
    pub final_seq: u64,
    pub ocr_src: String,
    pub ocr_dst: String,
    pub current_record_file: String,
    pub current_ocr_record_file: String,
    pub mics: Vec<String>,
    pub loopback_devices: Vec<LoopbackDeviceOption>,
    pub stt_models: Vec<SttModelOption>,
    pub llm_models: Vec<String>,
    pub monitors: Vec<MonitorInfo>,
    pub toast: Option<(String, Instant)>,
}

impl AppState {
    pub fn new() -> Self {
        let prefs = load_prefs();
        Self {
            prefs,
            running: false,
            editing_layout: false,
            editing_ocr: false,
            rms_level: 0.0,
            speaking: false,
            committed_src: String::new(),
            committed_dst: String::new(),
            live_src: String::new(),
            live_dst: String::new(),
            active_seq: 0,
            final_seq: 0,
            ocr_src: String::new(),
            ocr_dst: String::new(),
            current_record_file: String::new(),
            current_ocr_record_file: String::new(),
            mics: Vec::new(),
            loopback_devices: Vec::new(),
            stt_models: Vec::new(),
            llm_models: Vec::new(),
            monitors: Vec::new(),
            toast: None,
        }
    }

    pub fn show_toast(&mut self, msg: impl Into<String>) {
        self.toast = Some((msg.into(), Instant::now() + Duration::from_millis(1800)));
    }

    pub fn active_toast(&mut self) -> Option<&str> {
        if let Some((_, exp)) = self.toast {
            if Instant::now() >= exp {
                self.toast = None;
                return None;
            }
        }
        self.toast.as_ref().map(|(s, _)| s.as_str())
    }

    pub fn clear_subtitles(&mut self) {
        self.committed_src.clear();
        self.committed_dst.clear();
        self.live_src.clear();
        self.live_dst.clear();
    }

    pub fn displayed_src(&self) -> String {
        join_segments(&self.committed_src, &self.live_src)
    }

    pub fn displayed_dst(&self) -> String {
        join_segments(&self.committed_dst, &self.live_dst)
    }
}

pub fn join_segments(a: &str, b: &str) -> String {
    match (a.trim(), b.trim()) {
        ("", "") => String::new(),
        (x, "") => x.to_owned(),
        ("", y) => y.to_owned(),
        (x, y) => format!("{x} {y}"),
    }
}
