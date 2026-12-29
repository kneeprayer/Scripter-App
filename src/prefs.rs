//! Persistent user preferences, caption box geometry presets, and shortcut settings.

use std::path::PathBuf;

use serde::{Deserialize, Serialize};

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
pub struct ShortcutPrefs {
    pub toggle_mic: String,
    pub clear: String,
    pub toggle_translate: String,
    pub toggle_hide: String,
    pub toggle_record: String,
    pub cycle_stt: String,
    pub cycle_target: String,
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
    pub floating: bool,
    pub always_on_top: bool,
    pub click_through: bool,
    pub selected_monitor: usize,
    pub bg_color: String,
    pub floating_opacity: u8,
    pub caption_opacity: u8,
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
    pub shortcuts: ShortcutPrefs,
    pub boxes: CaptionBoxes,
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
            floating: true,
            always_on_top: true,
            click_through: true,
            selected_monitor: 0,
            bg_color: "#000000".to_owned(),
            floating_opacity: 0,
            caption_opacity: 20,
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
            shortcuts: ShortcutPrefs::default(),
            boxes: CaptionBoxes::default(),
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
    prefs.src_size = prefs.src_size.clamp(14, 72);
    prefs.dst_size = prefs.dst_size.clamp(12, 64);
    prefs.src_max_lines = prefs.src_max_lines.clamp(1, 6);
    prefs.dst_max_lines = prefs.dst_max_lines.clamp(1, 6);
    prefs.boxes.src = prefs.boxes.src.clamp();
    prefs.boxes.dst = prefs.boxes.dst.clamp();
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
    if expanded.len() >= 6
        && let Ok(v) = u32::from_str_radix(&expanded[..6], 16)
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
    }

    #[test]
    fn lang_cycle() {
        assert_eq!(next_lang("auto"), "ko");
        assert_eq!(next_lang("ko"), "ja");
        assert_eq!(next_lang("ja"), "en");
        assert_eq!(next_lang("en"), "auto");
    }
}
