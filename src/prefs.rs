//! Persistent user preferences, caption box geometry presets, and shortcut settings.

use std::path::PathBuf;

use serde::{Deserialize, Serialize};

/// Speech detection threshold in 1/1000 RMS. Lower picks up quieter speech, higher ignores more noise.
pub const VAD_THRESHOLD_MIN: u8 = 5;
pub const VAD_THRESHOLD_MAX: u8 = 40;
pub const VAD_THRESHOLD_DEFAULT: u8 = 14;

pub const OCR_SENSITIVITY_DEFAULT: u8 = 100;
pub const OCR_SENSITIVITY_MAX: u8 = 200;

pub const LANG_ORDER: [&str; 4] = ["auto", "ko", "ja", "en"];

pub const FONT_CHOICES: [(&str, &str); 7] = [
    ("system", "시스템 기본 (Apple SD Gothic / Hiragino)"),
    ("AppleSDGothicNeo-SemiBold", "Apple SD 산돌고딕 Neo"),
    ("HiraginoSans-W6", "Hiragino Sans (일본어 최적)"),
    ("HelveticaNeue-Medium", "Helvetica Neue"),
    ("Menlo-Regular", "Menlo (고정폭)"),
    ("Georgia", "Georgia (세리프)"),
    ("ArialRoundedMTBold", "Arial Rounded Bold"),
];

pub const BG_PRESETS: [(&str, &str); 4] = [
    ("블랙", "#000000"),
    ("화이트", "#ffffff"),
    ("크로마 그린", "#00b140"),
    ("크로마 블루", "#0047bb"),
];

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq)]
pub struct BoxRectPct {
    pub left: f64,
    pub top: f64,
    pub width: f64,
    pub height: f64,
}

impl BoxRectPct {
    pub fn clamp(mut self) -> Self {
        self.width = self.width.clamp(12.0, 100.0);
        self.height = self.height.clamp(4.5, 85.0);
        self.left = self.left.clamp(0.0, 100.0 - self.width);
        self.top = self.top.clamp(0.0, 100.0 - self.height);
        self
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq)]
pub struct CaptionBoxes {
    pub src: BoxRectPct,
    pub dst: BoxRectPct,
}

impl CaptionBoxes {
    pub fn preset(name: &str) -> Self {
        match name {
            "top" => Self {
                src: BoxRectPct { left: 5.0, top: 5.0, width: 90.0, height: 9.5 },
                dst: BoxRectPct { left: 5.0, top: 15.5, width: 90.0, height: 9.5 },
            },
            "center" => Self {
                src: BoxRectPct { left: 5.0, top: 40.0, width: 90.0, height: 9.5 },
                dst: BoxRectPct { left: 5.0, top: 50.5, width: 90.0, height: 9.5 },
            },
            "left" => Self {
                src: BoxRectPct { left: 3.0, top: 22.0, width: 34.0, height: 26.0 },
                dst: BoxRectPct { left: 3.0, top: 50.0, width: 34.0, height: 26.0 },
            },
            "right" => Self {
                src: BoxRectPct { left: 63.0, top: 22.0, width: 34.0, height: 26.0 },
                dst: BoxRectPct { left: 63.0, top: 50.0, width: 34.0, height: 26.0 },
            },
            _ => Self {
                src: BoxRectPct { left: 5.0, top: 75.0, width: 90.0, height: 9.5 },
                dst: BoxRectPct { left: 5.0, top: 85.5, width: 90.0, height: 9.5 },
            },
        }
    }
}

impl Default for CaptionBoxes {
    fn default() -> Self {
        Self::preset("bottom")
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct OcrPrefs {
    pub enabled: bool,
    pub ocr_lang: String,
    pub target_lang: String,
    pub capture_monitor: usize,
    pub display_monitor: usize,
    /// Default false: show translation only. When true, show source + translation.
    pub show_source: bool,
    pub show_capture_border: bool,
    pub border_color: String,
    pub border_opacity: u8,
    /// 0 (large text changes only) ..= `OCR_SENSITIVITY_MAX` (fastest, also short and numeric text)
    #[serde(deserialize_with = "deserialize_ocr_sensitivity")]
    pub sensitivity: u8,
    pub capture_box: BoxRectPct,
    pub display_box: BoxRectPct,
    pub font: String,
    pub font_size: u16,
    pub text_color: String,
    pub bg_color: String,
    pub bg_opacity: u8,
    pub max_lines: u8,
    pub record_enabled: bool,
    pub record_include_source: bool,
    pub record_dir: String,
    pub record_prefix: String,
    pub record_datetime_format: String,
    pub record_file_format: String,
}

/// Also accepts the `"low"` / `"medium"` / `"high"` names saved before this became a slider.
fn deserialize_ocr_sensitivity<'de, D: serde::Deserializer<'de>>(d: D) -> Result<u8, D::Error> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Saved {
        Level(u8),
        Name(String),
    }
    Ok(match Saved::deserialize(d)? {
        Saved::Level(v) => v.min(OCR_SENSITIVITY_MAX),
        Saved::Name(name) => match name.as_str() {
            "low" => 0,
            "high" => 100,
            _ => OCR_SENSITIVITY_DEFAULT,
        },
    })
}

impl Default for OcrPrefs {
    fn default() -> Self {
        Self {
            enabled: false,
            ocr_lang: "auto".to_owned(),
            target_lang: "auto".to_owned(),
            capture_monitor: 0,
            display_monitor: 0,
            show_source: false,
            show_capture_border: true,
            border_color: "#06b6d4".to_owned(),
            border_opacity: 30,
            sensitivity: OCR_SENSITIVITY_DEFAULT,
            capture_box: BoxRectPct {
                left: 20.0,
                top: 66.0,
                width: 60.0,
                height: 20.0,
            },
            display_box: BoxRectPct {
                left: 10.0,
                top: 76.0,
                width: 80.0,
                height: 16.0,
            },
            font: "system".to_owned(),
            font_size: 20,
            text_color: "#76d6ff".to_owned(),
            bg_color: "#000000".to_owned(),
            bg_opacity: 30,
            max_lines: 8,
            record_enabled: false,
            record_include_source: true,
            record_dir: default_downloads_dir().to_string_lossy().into_owned(),
            record_prefix: "Scripter_OCR".to_owned(),
            record_datetime_format: "YYYY-MM-DD_HH-mm-ss".to_owned(),
            record_file_format: "md".to_owned(),
        }
    }
}

pub const RECORD_FILE_FORMATS: &[(&str, &str)] = &[
    ("md", "Markdown (.md)"),
    ("txt", "Text (.txt)"),
    ("csv", "CSV (.csv)"),
];

pub const RECORD_DATETIME_PRESETS: &[&str] = &[
    "YYYY-MM-DD_HH-mm-ss",
    "YYYYMMDD_HHmmss",
    "YYYY-MM-DD_HH-mm",
    "YYYY-MM-DD",
    "YYYYMMDD",
    "HH-mm-ss",
];

impl OcrPrefs {
    pub fn display_preset(name: &str) -> BoxRectPct {
        match name {
            "top" => BoxRectPct { left: 10.0, top: 6.0, width: 80.0, height: 16.0 },
            "center" => BoxRectPct { left: 12.0, top: 42.0, width: 76.0, height: 16.0 },
            "left" => BoxRectPct { left: 3.0, top: 24.0, width: 34.0, height: 42.0 },
            "right" => BoxRectPct { left: 63.0, top: 24.0, width: 34.0, height: 42.0 },
            _ => BoxRectPct { left: 10.0, top: 76.0, width: 80.0, height: 16.0 },
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct ShortcutPrefs {
    pub toggle_mic: String,
    pub clear: String,
    pub toggle_translate: String,
    pub toggle_hide: String,
    pub toggle_record: String,
    pub cycle_stt: String,
    pub cycle_target: String,
    pub toggle_ocr: String,
    pub edit_ocr_capture: String,
    pub toggle_floating: String,
}

impl Default for ShortcutPrefs {
    fn default() -> Self {
        Self {
            toggle_mic: "CmdOrCtrl+Shift+L".to_owned(),
            clear: "CmdOrCtrl+Shift+K".to_owned(),
            toggle_translate: "CmdOrCtrl+Shift+T".to_owned(),
            toggle_hide: "CmdOrCtrl+Shift+H".to_owned(),
            toggle_record: "CmdOrCtrl+Shift+R".to_owned(),
            cycle_stt: "CmdOrCtrl+Shift+S".to_owned(),
            cycle_target: "CmdOrCtrl+Shift+D".to_owned(),
            toggle_ocr: "CmdOrCtrl+Shift+O".to_owned(),
            edit_ocr_capture: "CmdOrCtrl+Shift+A".to_owned(),
            toggle_floating: "CmdOrCtrl+Shift+F".to_owned(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Prefs {
    pub ui_lang: String,
    pub stt_lang: String,
    pub target_lang: String,
    pub translate_enabled: bool,
    pub stt_model: String,
    pub llm_model: String,
    pub audio_source: String,
    pub loopback_device: String,
    pub mic_name: String,
    pub vad_threshold: u8,
    pub floating: bool,
    pub always_on_top: bool,
    pub click_through: bool,
    pub selected_monitor: usize,
    pub bg_color: String,
    pub floating_opacity: u8,
    pub caption_opacity: u8,
    /// Show subtle corner-bracket borders around speech/translation caption boxes (default: false = "표시 안하기" checked).
    pub caption_border_enabled: bool,
    pub caption_border_color: String,
    pub caption_border_opacity: u8,
    pub src_font: String,
    pub src_size: u16,
    pub src_color: String,
    pub src_max_lines: u8,
    pub dst_font: String,
    pub dst_size: u16,
    pub dst_color: String,
    pub dst_max_lines: u8,
    pub hide_subtitles: bool,
    pub record_enabled: bool,
    pub record_translation: bool,
    pub record_dir: String,
    pub record_prefix: String,
    pub record_datetime_format: String,
    pub record_file_format: String,
    pub shortcuts: ShortcutPrefs,
    pub boxes: CaptionBoxes,
    pub ocr: OcrPrefs,
}

impl Default for Prefs {
    fn default() -> Self {
        Self {
            ui_lang: "system".to_owned(),
            stt_lang: "auto".to_owned(),
            target_lang: "auto".to_owned(),
            translate_enabled: true,
            stt_model: "auto".to_owned(),
            llm_model: String::new(),
            audio_source: "loopback".to_owned(),
            loopback_device: "system".to_owned(),
            mic_name: String::new(),
            vad_threshold: VAD_THRESHOLD_DEFAULT,
            floating: true,
            always_on_top: true,
            click_through: true,
            selected_monitor: 0,
            bg_color: "#000000".to_owned(),
            floating_opacity: 0,
            caption_opacity: 20,
            caption_border_enabled: false,
            caption_border_color: "#38bdf8".to_owned(),
            caption_border_opacity: 30,
            src_font: "system".to_owned(),
            src_size: 28,
            src_color: "#ffffff".to_owned(),
            src_max_lines: 2,
            dst_font: "system".to_owned(),
            dst_size: 24,
            dst_color: "#fde047".to_owned(),
            dst_max_lines: 2,
            hide_subtitles: false,
            record_enabled: false,
            record_translation: true,
            record_dir: default_downloads_dir().to_string_lossy().into_owned(),
            record_prefix: "Scripter".to_owned(),
            record_datetime_format: "YYYY-MM-DD_HH-mm-ss".to_owned(),
            record_file_format: "md".to_owned(),
            shortcuts: ShortcutPrefs::default(),
            boxes: CaptionBoxes::default(),
            ocr: OcrPrefs::default(),
        }
    }
}

pub fn default_downloads_dir() -> PathBuf {
    if let Some(home) = std::env::var_os("HOME") {
        PathBuf::from(home).join("Downloads")
    } else {
        PathBuf::from(".")
    }
}

pub fn prefs_file_path() -> PathBuf {
    if let Some(home) = std::env::var_os("HOME") {
        PathBuf::from(home).join("Library/Application Support/Scripter/prefs.json")
    } else {
        PathBuf::from("scripter_prefs.json")
    }
}

pub fn load_prefs() -> Prefs {
    let path = prefs_file_path();
    let Ok(raw) = std::fs::read_to_string(&path) else {
        return Prefs::default();
    };
    let mut prefs: Prefs = serde_json::from_str(&raw).unwrap_or_default();
    prefs.floating_opacity = prefs.floating_opacity.min(100);
    prefs.caption_opacity = prefs.caption_opacity.min(100);
    prefs.caption_border_opacity = prefs.caption_border_opacity.min(100);
    if prefs.caption_border_color.trim().is_empty() {
        prefs.caption_border_color = "#38bdf8".to_owned();
    }
    prefs.vad_threshold = prefs
        .vad_threshold
        .clamp(VAD_THRESHOLD_MIN, VAD_THRESHOLD_MAX);
    prefs.src_size = prefs.src_size.clamp(14, 72);
    prefs.dst_size = prefs.dst_size.clamp(12, 64);
    prefs.src_max_lines = prefs.src_max_lines.clamp(1, 6);
    prefs.dst_max_lines = prefs.dst_max_lines.clamp(1, 6);
    prefs.boxes.src = prefs.boxes.src.clamp();
    prefs.boxes.dst = prefs.boxes.dst.clamp();
    prefs.ocr.capture_box = prefs.ocr.capture_box.clamp();
    prefs.ocr.display_box = prefs.ocr.display_box.clamp();
    prefs.ocr.font_size = prefs.ocr.font_size.clamp(12, 64);
    prefs.ocr.bg_opacity = prefs.ocr.bg_opacity.min(100);
    if prefs.ocr.bg_color.trim().is_empty() {
        prefs.ocr.bg_color = "#000000".to_owned();
    }
    prefs.ocr.max_lines = prefs.ocr.max_lines.clamp(1, 12);
    prefs.ocr.border_opacity = prefs.ocr.border_opacity.min(100);
    if prefs.ocr.border_color.trim().is_empty() {
        prefs.ocr.border_color = "#06b6d4".to_owned();
    }
    prefs
}

pub fn save_prefs(prefs: &Prefs) {
    let path = prefs_file_path();
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    if let Ok(json) = serde_json::to_string_pretty(prefs) {
        let _ = std::fs::write(path, json);
    }
}

pub fn next_lang(current: &str) -> &'static str {
    let idx = LANG_ORDER.iter().position(|&c| c == current).unwrap_or(0);
    LANG_ORDER[(idx + 1) % LANG_ORDER.len()]
}

pub fn format_shortcut_display(accel: &str) -> String {
    accel
        .replace("CmdOrCtrl", "⌘")
        .replace("CommandOrControl", "⌘")
        .replace("Command", "⌘")
        .replace("Super", "⌘")
        .replace("Shift", "⇧")
        .replace("Option", "⌥")
        .replace("Alt", "⌥")
        .replace("Control", "⌃")
        .replace("Ctrl", "⌃")
        .replace('+', "")
}

/// Parses `#RGB` or `#RRGGBB` into normalized `(r, g, b)` in `0.0..=1.0`.
pub fn parse_hex_rgb(hex: &str) -> (f64, f64, f64) {
    let clean = hex.trim().trim_start_matches('#');
    let expanded = if clean.len() == 3 {
        let mut s = String::with_capacity(6);
        for c in clean.chars() {
            s.push(c);
            s.push(c);
        }
        s
    } else {
        clean.to_owned()
    };
    if let Some(rgb) = expanded.get(..6)
        && let Ok(v) = u32::from_str_radix(rgb, 16)
    {
        let r = ((v >> 16) & 0xff) as f64 / 255.0;
        let g = ((v >> 8) & 0xff) as f64 / 255.0;
        let b = (v & 0xff) as f64 / 255.0;
        return (r, g, b);
    }
    (0.0, 0.0, 0.0)
}

pub fn format_hex_rgb(r: f64, g: f64, b: f64) -> String {
    let rb = (r.clamp(0.0, 1.0) * 255.0).round() as u8;
    let gb = (g.clamp(0.0, 1.0) * 255.0).round() as u8;
    let bb = (b.clamp(0.0, 1.0) * 255.0).round() as u8;
    format!("#{rb:02x}{gb:02x}{bb:02x}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hex_roundtrip() {
        assert_eq!(parse_hex_rgb("#ffffff"), (1.0, 1.0, 1.0));
        assert_eq!(parse_hex_rgb("#000000"), (0.0, 0.0, 0.0));
        assert_eq!(format_hex_rgb(1.0, 0.0, 0.5), "#ff0080");
        // Hand-edited prefs.json must not panic on a non-ASCII value
        assert_eq!(parse_hex_rgb("a가나"), (0.0, 0.0, 0.0));
    }

    #[test]
    fn prefs_without_vad_threshold_get_the_default() {
        let prefs: Prefs = serde_json::from_str(r#"{"stt_lang":"ko"}"#).unwrap();
        assert_eq!(prefs.stt_lang, "ko");
        assert_eq!(prefs.vad_threshold, VAD_THRESHOLD_DEFAULT);
    }

    #[test]
    fn ocr_sensitivity_reads_old_names_and_new_levels() {
        for (saved, level) in [("\"low\"", 0), ("\"medium\"", 100), ("\"high\"", 100), ("73", 73), ("250", 200)] {
            let json = format!(r#"{{"stt_lang":"ko","ocr":{{"sensitivity":{saved}}}}}"#);
            let prefs: Prefs = serde_json::from_str(&json).unwrap();
            assert_eq!((prefs.ocr.sensitivity, prefs.stt_lang.as_str()), (level, "ko"));
        }
        let round_trip: Prefs =
            serde_json::from_str(&serde_json::to_string(&Prefs::default()).unwrap()).unwrap();
        assert_eq!(round_trip.ocr.sensitivity, OCR_SENSITIVITY_DEFAULT);
    }

    #[test]
    fn lang_cycle() {
        assert_eq!(next_lang("auto"), "ko");
        assert_eq!(next_lang("ko"), "ja");
        assert_eq!(next_lang("ja"), "en");
        assert_eq!(next_lang("en"), "auto");
    }
}
