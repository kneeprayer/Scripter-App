//! Scripter — 100% Pure Rust native macOS live STT & real-time subtitle translation app.
//!
//! Architecture:
//! - Dock-less macOS Menu Bar app (`NSApplicationActivationPolicy::Accessory`)
//! - Native AppKit transparent floating overlay across all Spaces & monitors (`overlay.rs`)
//! - Native CoreAudio mic capture + 16kHz resampler (`audio.rs`)
//! - Async VAD + Whisper/Parakeet STT + omlx translation + Markdown transcripts (`stt.rs`, `translate.rs`, `transcript.rs`)
//! - Native frosted-glass tray menu with clickable checkboxes & hover submenus (`tray.rs`)
//! - Native centered 2-pane Settings window & NSOpenPanel folder picker (`settings.rs`)
//! - Global keyboard shortcuts with live rebinding (`hotkeys.rs`)

mod app_state;
mod audio;
mod autostart;
mod hotkeys;
mod i18n;
mod loopback;
mod macos_helpers;
mod ocr;
mod ocr_windows;
mod overlay;
mod permissions;
mod prefs;
mod settings;
mod stt;
mod transcript;
mod tray;
mod translate;

use std::cell::RefCell;
use std::rc::Rc;
use std::time::{Duration, Instant};

use objc2::MainThreadMarker;
use objc2_app_kit::{NSApplication, NSApplicationActivationPolicy};
use objc2_foundation::NSTimer;

use crate::app_state::{AppAction, AppState, ShortcutField, join_segments};
use crate::hotkeys::{HotkeyAction, HotkeyManager};
use crate::i18n::{
    UiLang, audio_source_label, loopback_device_display, stt_lang_label, target_lang_label, tr,
};
use crate::macos_helpers::{
    copy_text_to_clipboard, count_wrapped_lines, enumerate_monitors, ns_font, pick_folder_native,
    selected_screen_frame,
};
use crate::ocr::{OcrCmd, OcrEngineHandle, OcrEvent, OcrRuntimeConfig};
use crate::ocr_windows::{OcrCaptureWindow, OcrResultWindow};
use crate::overlay::OverlayWindow;
use crate::permissions::{
    PermissionSnapshot, PermissionsWindow, check_permissions, confirm_restart_after_permissions,
    current_app_bundle_path,
};
use crate::prefs::{
    CaptionBoxes, OCR_SENSITIVITY_MAX, OcrPrefs, Prefs, ShortcutPrefs, VAD_THRESHOLD_MAX, VAD_THRESHOLD_MIN,
    default_downloads_dir, next_lang, save_prefs,
};
use crate::settings::SettingsWindow;
use crate::stt::{EngineCmd, EngineEvent, EngineHandle};
use crate::tray::{SubmenuKind, TrayController};

const RECORD_NAME_SETTLE: Duration = Duration::from_millis(1200);

struct Controller {
    mtm: MainThreadMarker,
    state: RefCell<AppState>,
    overlay: OverlayWindow,
    ocr_capture: OcrCaptureWindow,
    ocr_result: OcrResultWindow,
    tray: TrayController,
    settings: SettingsWindow,
    permissions_win: PermissionsWindow,
    last_perm_check: RefCell<Instant>,
    /// Last keystroke in a record file name field that the engines have not been told about yet.
    record_name_edited: RefCell<Option<Instant>>,
    last_perm_snap: RefCell<PermissionSnapshot>,
    perm_restart_prompt_open: RefCell<bool>,
    hotkeys: RefCell<HotkeyManager>,
    engine: EngineHandle,
    ocr_engine: OcrEngineHandle,
}

fn build_ocr_runtime_config(st: &AppState) -> OcrRuntimeConfig {
    let display_id = st
        .monitors
        .get(st.prefs.ocr.capture_monitor)
        // Same out-of-range fallback as `selected_screen_frame`, so border and capture agree.
        .or_else(|| st.monitors.last())
        .map(|m| m.display_id)
        .unwrap_or(0);
    OcrRuntimeConfig {
        ocr: st.prefs.ocr.clone(),
        paused: st.editing_ocr,
        llm_model: st.prefs.llm_model.clone(),
        capture_display_id: display_id,
    }
}

impl Controller {
    fn sync_overlay(&self) {
        let mut st = self.state.borrow_mut();
        let toast = st.active_toast().map(str::to_owned);
        let src = st.displayed_src();
        let dst = st.displayed_dst();
        self.overlay
            .view
            .update(&st.prefs, &src, &dst, st.running, st.editing_layout, toast.as_deref());
    }

    fn sync_ocr_windows(&self) {
        let st = self.state.borrow();
        let cap_frame = selected_screen_frame(self.mtm, st.prefs.ocr.capture_monitor);
        let disp_frame = selected_screen_frame(self.mtm, st.prefs.ocr.display_monitor);
        let same_monitor = (cap_frame.origin.x - disp_frame.origin.x).abs() < 1.0
            && (cap_frame.origin.y - disp_frame.origin.y).abs() < 1.0
            && (cap_frame.size.width - disp_frame.size.width).abs() < 1.0
            && (cap_frame.size.height - disp_frame.size.height).abs() < 1.0;

        self.ocr_capture.sync(
            &st.prefs.ocr,
            &st.prefs.ui_lang,
            &st.ocr_src,
            &st.ocr_dst,
            st.editing_ocr,
            same_monitor,
            cap_frame,
        );
        self.ocr_result.sync(
            &st.prefs.ocr,
            &st.prefs.ui_lang,
            &st.ocr_src,
            &st.ocr_dst,
            st.editing_ocr && !same_monitor,
            st.editing_ocr && same_monitor,
            disp_frame,
        );
    }

    fn sync_tray(&self) {
        let st = self.state.borrow();
        let lang = UiLang::resolve(&st.prefs.ui_lang);
        self.tray.sync_icon(st.running, st.prefs.hide_subtitles, lang);
        self.tray.refresh_if_open(&st);
    }

    fn sync_settings_if_open(&self) {
        if self.settings.is_visible() {
            let st = self.state.borrow();
            self.settings.rebuild(&st);
        }
    }

    fn handle_action(&self, action: AppAction) {
        let mut save_and_push_engine = false;
        let mut push_ocr_config = false;
        let mut sync_ocr_ui = false;
        let mut window_mode_changed = false;
        let mut passthrough_changed = false;
        let mut rebind_hotkeys = false;
        let mut rebuild_settings = false;

        match action {
            AppAction::ToggleMic => {
                let running = self.state.borrow().running;
                if running {
                    self.engine.send(EngineCmd::Stop);
                } else {
                    self.engine.send(EngineCmd::Start);
                }
            }
            AppAction::ToggleTranslate => {
                let mut st = self.state.borrow_mut();
                st.prefs.translate_enabled = !st.prefs.translate_enabled;
                let l = UiLang::resolve(&st.prefs.ui_lang);
                let msg = if st.prefs.translate_enabled {
                    tr(l, "실시간 번역 켜짐", "リアルタイム翻訳オン", "Translation On")
                } else {
                    tr(l, "실시간 번역 꺼짐", "リアルタイム翻訳オフ", "Translation Off")
                };
                st.show_toast(msg);
                save_and_push_engine = true;
                rebuild_settings = true;
            }
            AppAction::ToggleHide => {
                let mut st = self.state.borrow_mut();
                st.prefs.hide_subtitles = !st.prefs.hide_subtitles;
                let l = UiLang::resolve(&st.prefs.ui_lang);
                let msg = if st.prefs.hide_subtitles {
                    tr(l, "자막 숨김", "字幕を非表示", "Captions Hidden")
                } else {
                    tr(l, "자막 표시", "字幕を表示", "Captions Shown")
                };
                st.show_toast(msg);
                save_and_push_engine = true;
            }
            AppAction::ToggleRecord => {
                let mut st = self.state.borrow_mut();
                st.prefs.record_enabled = !st.prefs.record_enabled;
                if !st.prefs.record_enabled {
                    st.current_record_file.clear();
                }
                let l = UiLang::resolve(&st.prefs.ui_lang);
                let msg = if st.prefs.record_enabled {
                    tr(l, "녹취록 작성 시작", "文字起こし記録を開始", "Transcript Recording On")
                } else {
                    tr(l, "녹취록 작성 중지", "文字起こし記録を停止", "Transcript Recording Off")
                };
                st.show_toast(msg);
                save_and_push_engine = true;
                rebuild_settings = true;
            }
            AppAction::ClearSubtitles => {
                {
                    let mut st = self.state.borrow_mut();
                    let l = UiLang::resolve(&st.prefs.ui_lang);
                    st.clear_subtitles();
                    st.ocr_src.clear();
                    st.ocr_dst.clear();
                    st.show_toast(tr(l, "자막 · OCR 결과 지움", "字幕・OCR結果を消去しました", "Captions & OCR Cleared"));
                }
                self.ocr_engine.send(OcrCmd::Clear);
                sync_ocr_ui = true;
            }
            AppAction::CycleStt => {
                let mut st = self.state.borrow_mut();
                let next = next_lang(&st.prefs.stt_lang).to_owned();
                st.prefs.stt_lang = next.clone();
                let l = UiLang::resolve(&st.prefs.ui_lang);
                let prefix = tr(l, "음성인식", "音声認識", "Speech");
                st.show_toast(format!("{prefix}: {}", stt_lang_label(l, &next)));
                save_and_push_engine = true;
            }
            AppAction::CycleTarget => {
                let mut st = self.state.borrow_mut();
                let next = next_lang(&st.prefs.target_lang).to_owned();
                st.prefs.target_lang = next.clone();
                let l = UiLang::resolve(&st.prefs.ui_lang);
                let prefix = tr(l, "번역 언어", "翻訳先", "Translate");
                st.show_toast(format!("{prefix}: {}", target_lang_label(l, &next)));
                save_and_push_engine = true;
            }
            AppAction::SetSttLang(code) => {
                let mut st = self.state.borrow_mut();
                st.prefs.stt_lang = code.clone();
                let l = UiLang::resolve(&st.prefs.ui_lang);
                let prefix = tr(l, "음성인식", "音声認識", "Speech");
                st.show_toast(format!("{prefix}: {}", stt_lang_label(l, &code)));
                save_and_push_engine = true;
            }
            AppAction::SetVadThreshold(v) => {
                self.state.borrow_mut().prefs.vad_threshold =
                    v.clamp(VAD_THRESHOLD_MIN, VAD_THRESHOLD_MAX);
                save_and_push_engine = true;
            }
            AppAction::SetTargetLang(code) => {
                let mut st = self.state.borrow_mut();
                st.prefs.target_lang = code.clone();
                let l = UiLang::resolve(&st.prefs.ui_lang);
                let prefix = tr(l, "번역 언어", "翻訳先", "Translate");
                st.show_toast(format!("{prefix}: {}", target_lang_label(l, &code)));
                save_and_push_engine = true;
            }
            AppAction::SetUiLang(code) => {
                let mut st = self.state.borrow_mut();
                st.prefs.ui_lang = code;
                let l = UiLang::resolve(&st.prefs.ui_lang);
                st.monitors = enumerate_monitors(self.mtm, l);
                let prefix = tr(l, "앱 언어", "アプリ言語", "App Language");
                st.show_toast(format!("{prefix}: {}", l.native_name()));
                save_and_push_engine = true;
                sync_ocr_ui = true;
                rebuild_settings = true;
            }
            AppAction::SetAudioSource(code) => {
                let mut st = self.state.borrow_mut();
                st.prefs.audio_source = code.clone();
                let l = UiLang::resolve(&st.prefs.ui_lang);
                let prefix = tr(l, "입력 소스", "入力ソース", "Audio Source");
                st.show_toast(format!("{prefix}: {}", audio_source_label(l, &code)));
                save_and_push_engine = true;
                rebuild_settings = true;
            }
            AppAction::SetLoopbackDevice(id) => {
                let mut st = self.state.borrow_mut();
                st.prefs.loopback_device = id.clone();
                let l = UiLang::resolve(&st.prefs.ui_lang);
                let label = st
                    .loopback_devices
                    .iter()
                    .find(|d| d.id == id)
                    .map(|d| loopback_device_display(l, &d.id, &d.label))
                    .unwrap_or(id);
                let prefix = tr(l, "루프백 장비", "ループバック", "Loopback");
                st.show_toast(format!("{prefix}: {label}"));
                save_and_push_engine = true;
                rebuild_settings = true;
            }
            AppAction::SetMic(name) => {
                let mut st = self.state.borrow_mut();
                st.prefs.mic_name = name.clone();
                let l = UiLang::resolve(&st.prefs.ui_lang);
                let label = if name.is_empty() {
                    tr(l, "기본 마이크", "デフォルトマイク", "Default Microphone")
                } else {
                    name.as_str()
                };
                let prefix = tr(l, "마이크", "マイク", "Mic");
                st.show_toast(format!("{prefix}: {label}"));
                save_and_push_engine = true;
                rebuild_settings = true;
            }
            AppAction::SetSttModel(model_id) => {
                let mut st = self.state.borrow_mut();
                st.prefs.stt_model = model_id;
                save_and_push_engine = true;
            }
            AppAction::SetLlmModel(model_id) => {
                let mut st = self.state.borrow_mut();
                st.prefs.llm_model = model_id;
                save_and_push_engine = true;
                push_ocr_config = true;
            }
            AppAction::RefreshModels => {
                {
                    let mut st = self.state.borrow_mut();
                    let l = UiLang::resolve(&st.prefs.ui_lang);
                    st.mics = audio::list_input_devices();
                    st.loopback_devices = loopback::list_loopback_devices();
                    st.monitors = enumerate_monitors(self.mtm, l);
                }
                self.engine.send(EngineCmd::RefreshModels);
                rebuild_settings = true;
            }
            AppAction::ToggleFloating => {
                let mut st = self.state.borrow_mut();
                st.prefs.floating = !st.prefs.floating;
                save_and_push_engine = true;
                window_mode_changed = true;
            }
            AppAction::ToggleAlwaysOnTop => {
                let mut st = self.state.borrow_mut();
                st.prefs.always_on_top = !st.prefs.always_on_top;
                save_and_push_engine = true;
                window_mode_changed = true;
            }
            AppAction::ToggleClickThrough => {
                let mut st = self.state.borrow_mut();
                st.prefs.click_through = !st.prefs.click_through;
                save_and_push_engine = true;
                passthrough_changed = true;
            }
            AppAction::SetMonitor(idx) => {
                let mut st = self.state.borrow_mut();
                st.prefs.selected_monitor = idx;
                save_and_push_engine = true;
                window_mode_changed = true;
                rebuild_settings = true;
            }
            AppAction::ToggleEditLayout => {
                let mut st = self.state.borrow_mut();
                if st.editing_ocr {
                    st.editing_ocr = false;
                    sync_ocr_ui = true;
                    push_ocr_config = true;
                }
                st.editing_layout = !st.editing_layout;
                window_mode_changed = true;
            }
            AppAction::ExitEditLayout => {
                let mut st = self.state.borrow_mut();
                if st.editing_layout {
                    st.editing_layout = false;
                    window_mode_changed = true;
                }
            }
            AppAction::ApplyPositionPreset(name) => {
                let mut st = self.state.borrow_mut();
                st.prefs.boxes = CaptionBoxes::preset(&name);
                save_and_push_engine = true;
            }
            AppAction::ResetLayout => {
                let mut st = self.state.borrow_mut();
                let l = UiLang::resolve(&st.prefs.ui_lang);
                st.prefs.boxes = CaptionBoxes::default();
                st.show_toast(tr(l, "하단 20% 기본 위치로 초기화됨", "下部20%の初期位置にリセットしました", "Reset to bottom 20%"));
                save_and_push_engine = true;
            }
            AppAction::ToggleAutostart => {
                let next = !autostart::is_enabled();
                let _ = autostart::set_enabled(next);
                let mut st = self.state.borrow_mut();
                let l = UiLang::resolve(&st.prefs.ui_lang);
                st.show_toast(if next {
                    tr(l, "로그인 시 자동 시작 켜짐", "ログイン時の自動起動オン", "Launch at Login On")
                } else {
                    tr(l, "로그인 시 자동 시작 꺼짐", "ログイン時の自動起動オフ", "Launch at Login Off")
                });
            }
            AppAction::OpenSettings => {
                {
                    let mut st = self.state.borrow_mut();
                    let l = UiLang::resolve(&st.prefs.ui_lang);
                    st.editing_layout = false;
                    st.editing_ocr = false;
                    st.mics = audio::list_input_devices();
                    st.loopback_devices = loopback::list_loopback_devices();
                    st.monitors = enumerate_monitors(self.mtm, l);
                }
                sync_ocr_ui = true;
                push_ocr_config = true;
                let st = self.state.borrow();
                self.overlay.update_passthrough(&st.prefs, false);
                self.settings.open(&st);
            }
            AppAction::CloseSettings => {
                self.settings.close();
            }
            AppAction::SetBgColor(hex) => {
                self.state.borrow_mut().prefs.bg_color = hex;
                save_and_push_engine = true;
            }
            AppAction::SetFloatingOpacity(v) => {
                self.state.borrow_mut().prefs.floating_opacity = v.min(100);
                save_and_push_engine = true;
            }
            AppAction::SetCaptionOpacity(v) => {
                self.state.borrow_mut().prefs.caption_opacity = v.min(100);
                save_and_push_engine = true;
            }
            AppAction::ToggleCaptionBorder => {
                let mut st = self.state.borrow_mut();
                st.prefs.caption_border_enabled = !st.prefs.caption_border_enabled;
                save_and_push_engine = true;
                rebuild_settings = true;
            }
            AppAction::SetCaptionBorderColor(hex) => {
                self.state.borrow_mut().prefs.caption_border_color = hex;
                save_and_push_engine = true;
            }
            AppAction::SetCaptionBorderOpacity(v) => {
                self.state.borrow_mut().prefs.caption_border_opacity = v.min(100);
                save_and_push_engine = true;
            }
            AppAction::SetSrcFont(f) => {
                self.state.borrow_mut().prefs.src_font = f;
                save_and_push_engine = true;
            }
            AppAction::SetSrcSize(s) => {
                self.state.borrow_mut().prefs.src_size = s.clamp(14, 72);
                save_and_push_engine = true;
            }
            AppAction::SetSrcColor(c) => {
                self.state.borrow_mut().prefs.src_color = c;
                save_and_push_engine = true;
            }
            AppAction::SetSrcMaxLines(n) => {
                self.state.borrow_mut().prefs.src_max_lines = n.clamp(1, 6);
                save_and_push_engine = true;
            }
            AppAction::SetDstFont(f) => {
                self.state.borrow_mut().prefs.dst_font = f;
                save_and_push_engine = true;
            }
            AppAction::SetDstSize(s) => {
                self.state.borrow_mut().prefs.dst_size = s.clamp(12, 64);
                save_and_push_engine = true;
            }
            AppAction::SetDstColor(c) => {
                self.state.borrow_mut().prefs.dst_color = c;
                save_and_push_engine = true;
            }
            AppAction::SetDstMaxLines(n) => {
                self.state.borrow_mut().prefs.dst_max_lines = n.clamp(1, 6);
                save_and_push_engine = true;
            }
            AppAction::SetRecordTranslation(v) => {
                self.state.borrow_mut().prefs.record_translation = v;
                save_and_push_engine = true;
            }
            AppAction::SetRecordPrefix(val) => {
                let mut st = self.state.borrow_mut();
                st.prefs.record_prefix = val;
                st.current_record_file.clear();
                // Sent per keystroke: the engines get it once typing pauses, not one file per letter.
                save_prefs(&st.prefs);
                *self.record_name_edited.borrow_mut() = Some(Instant::now());
            }
            AppAction::SetRecordDatetimeFormat(val) => {
                let mut st = self.state.borrow_mut();
                st.prefs.record_datetime_format = val;
                st.current_record_file.clear();
                // Sent per keystroke: the engines get it once typing pauses, not one file per letter.
                save_prefs(&st.prefs);
                *self.record_name_edited.borrow_mut() = Some(Instant::now());
            }
            AppAction::SetRecordFileFormat(val) => {
                let mut st = self.state.borrow_mut();
                st.prefs.record_file_format = val;
                st.current_record_file.clear();
                save_and_push_engine = true;
            }
            AppAction::PickRecordDir => {
                let lang = UiLang::resolve(&self.state.borrow().prefs.ui_lang);
                if let Some(chosen) = pick_folder_native(self.mtm, lang) {
                    let mut st = self.state.borrow_mut();
                    st.prefs.record_dir = chosen;
                    st.current_record_file.clear();
                    save_and_push_engine = true;
                    rebuild_settings = true;
                }
            }
            AppAction::ResetRecordDir => {
                let mut st = self.state.borrow_mut();
                st.prefs.record_dir = default_downloads_dir().to_string_lossy().into_owned();
                st.current_record_file.clear();
                save_and_push_engine = true;
                rebuild_settings = true;
            }
            AppAction::SetShortcut(field, accel) => {
                let mut st = self.state.borrow_mut();
                match field {
                    ShortcutField::ToggleMic => st.prefs.shortcuts.toggle_mic = accel,
                    ShortcutField::Clear => st.prefs.shortcuts.clear = accel,
                    ShortcutField::ToggleTranslate => st.prefs.shortcuts.toggle_translate = accel,
                    ShortcutField::ToggleHide => st.prefs.shortcuts.toggle_hide = accel,
                    ShortcutField::ToggleRecord => st.prefs.shortcuts.toggle_record = accel,
                    ShortcutField::CycleStt => st.prefs.shortcuts.cycle_stt = accel,
                    ShortcutField::CycleTarget => st.prefs.shortcuts.cycle_target = accel,
                    ShortcutField::ToggleOcr => st.prefs.shortcuts.toggle_ocr = accel,
                    ShortcutField::EditOcrCapture => st.prefs.shortcuts.edit_ocr_capture = accel,
                    ShortcutField::ToggleFloating => st.prefs.shortcuts.toggle_floating = accel,
                }
                save_and_push_engine = true;
                rebind_hotkeys = true;
                rebuild_settings = true;
            }
            AppAction::ResetShortcuts => {
                self.state.borrow_mut().prefs.shortcuts = ShortcutPrefs::default();
                save_and_push_engine = true;
                rebind_hotkeys = true;
                rebuild_settings = true;
            }
            AppAction::ResetAllPrefs => {
                let mut st = self.state.borrow_mut();
                st.prefs = Prefs::default();
                st.editing_ocr = false;
                st.ocr_src.clear();
                st.ocr_dst.clear();
                st.current_record_file.clear();
                st.current_ocr_record_file.clear();
                let l = UiLang::resolve(&st.prefs.ui_lang);
                st.monitors = enumerate_monitors(self.mtm, l);
                st.show_toast(tr(l, "모든 설정이 초기화되었습니다", "すべての設定を初期化しました", "All settings reset"));
                save_and_push_engine = true;
                push_ocr_config = true;
                sync_ocr_ui = true;
                window_mode_changed = true;
                rebind_hotkeys = true;
                rebuild_settings = true;
            }
            // --- Screen OCR Translation actions ---
            AppAction::ToggleOcr => {
                let mut st = self.state.borrow_mut();
                st.prefs.ocr.enabled = !st.prefs.ocr.enabled;
                st.ocr_src.clear();
                st.ocr_dst.clear();
                let l = UiLang::resolve(&st.prefs.ui_lang);
                let msg = if st.prefs.ocr.enabled {
                    tr(l, "화면 OCR 켜짐", "画面OCRオン", "Screen OCR On")
                } else {
                    tr(l, "화면 OCR 꺼짐", "画面OCRオフ", "Screen OCR Off")
                };
                st.show_toast(msg);
                save_and_push_engine = true;
                push_ocr_config = true;
                sync_ocr_ui = true;
                rebuild_settings = true;
            }
            AppAction::CopyOcrTranslation => {
                let mut st = self.state.borrow_mut();
                let l = UiLang::resolve(&st.prefs.ui_lang);
                let text = st.ocr_dst.trim().to_owned();
                if text.is_empty() {
                    st.show_toast(tr(
                        l,
                        "복사할 번역 내용이 없습니다",
                        "コピーする翻訳がありません",
                        "No translation to copy",
                    ));
                } else if !copy_text_to_clipboard(&text) {
                    st.show_toast(tr(
                        l,
                        "클립보드에 복사하지 못했습니다",
                        "クリップボードにコピーできませんでした",
                        "Could not copy to clipboard",
                    ));
                } else {
                    st.show_toast(tr(
                        l,
                        "번역 텍스트를 클립보드에 복사했습니다",
                        "翻訳テキストをクリップボードにコピーしました",
                        "Translation copied to clipboard",
                    ));
                }
            }
            AppAction::ToggleOcrRecord => {
                let mut st = self.state.borrow_mut();
                st.prefs.ocr.record_enabled = !st.prefs.ocr.record_enabled;
                if !st.prefs.ocr.record_enabled {
                    st.current_ocr_record_file.clear();
                }
                let l = UiLang::resolve(&st.prefs.ui_lang);
                let msg = if st.prefs.ocr.record_enabled {
                    tr(l, "캡쳐내용 기록 시작", "キャプチャ内容記録を開始", "OCR Recording On")
                } else {
                    tr(l, "캡쳐내용 기록 중지", "キャプチャ内容記録を停止", "OCR Recording Off")
                };
                st.show_toast(msg);
                save_and_push_engine = true;
                push_ocr_config = true;
                rebuild_settings = true;
            }
            AppAction::SetOcrRecordIncludeSource(v) => {
                self.state.borrow_mut().prefs.ocr.record_include_source = v;
                save_and_push_engine = true;
                push_ocr_config = true;
            }
            AppAction::SetOcrRecordPrefix(val) => {
                let mut st = self.state.borrow_mut();
                st.prefs.ocr.record_prefix = val;
                st.current_ocr_record_file.clear();
                // Sent per keystroke: the engines get it once typing pauses, not one file per letter.
                save_prefs(&st.prefs);
                *self.record_name_edited.borrow_mut() = Some(Instant::now());
            }
            AppAction::SetOcrRecordDatetimeFormat(val) => {
                let mut st = self.state.borrow_mut();
                st.prefs.ocr.record_datetime_format = val;
                st.current_ocr_record_file.clear();
                // Sent per keystroke: the engines get it once typing pauses, not one file per letter.
                save_prefs(&st.prefs);
                *self.record_name_edited.borrow_mut() = Some(Instant::now());
            }
            AppAction::SetOcrRecordFileFormat(val) => {
                let mut st = self.state.borrow_mut();
                st.prefs.ocr.record_file_format = val;
                st.current_ocr_record_file.clear();
                save_and_push_engine = true;
                push_ocr_config = true;
            }
            AppAction::PickOcrRecordDir => {
                let lang = UiLang::resolve(&self.state.borrow().prefs.ui_lang);
                if let Some(chosen) = pick_folder_native(self.mtm, lang) {
                    let mut st = self.state.borrow_mut();
                    st.prefs.ocr.record_dir = chosen;
                    st.current_ocr_record_file.clear();
                    save_and_push_engine = true;
                    push_ocr_config = true;
                    rebuild_settings = true;
                }
            }
            AppAction::ResetOcrRecordDir => {
                let mut st = self.state.borrow_mut();
                st.prefs.ocr.record_dir = default_downloads_dir().to_string_lossy().into_owned();
                st.current_ocr_record_file.clear();
                save_and_push_engine = true;
                push_ocr_config = true;
                rebuild_settings = true;
            }
            AppAction::ToggleEditOcr => {
                let mut st = self.state.borrow_mut();
                let l = UiLang::resolve(&st.prefs.ui_lang);
                st.monitors = enumerate_monitors(self.mtm, l);
                st.editing_layout = false;
                st.editing_ocr = !st.editing_ocr;
                window_mode_changed = true;
                push_ocr_config = true;
                sync_ocr_ui = true;
            }
            AppAction::ExitOcrEdit => {
                let mut st = self.state.borrow_mut();
                if st.editing_ocr {
                    st.editing_ocr = false;
                    sync_ocr_ui = true;
                    push_ocr_config = true;
                }
            }
            AppAction::ResetOcrCaptureBox => {
                let mut st = self.state.borrow_mut();
                st.prefs.ocr.capture_box = OcrPrefs::default().capture_box;
                let l = UiLang::resolve(&st.prefs.ui_lang);
                st.show_toast(tr(l, "OCR 캡쳐 영역 초기화됨", "OCRキャプチャ領域をリセットしました", "OCR Capture Area Reset"));
                save_and_push_engine = true;
                push_ocr_config = true;
                sync_ocr_ui = true;
            }
            AppAction::ApplyOcrDisplayPreset(name) => {
                let mut st = self.state.borrow_mut();
                st.prefs.ocr.display_box = OcrPrefs::display_preset(&name);
                save_and_push_engine = true;
                sync_ocr_ui = true;
            }
            AppAction::SetOcrCaptureMonitor(idx) => {
                let mut st = self.state.borrow_mut();
                st.prefs.ocr.capture_monitor = idx;
                save_and_push_engine = true;
                push_ocr_config = true;
                sync_ocr_ui = true;
                rebuild_settings = true;
            }
            AppAction::SetOcrDisplayMonitor(idx) => {
                let mut st = self.state.borrow_mut();
                st.prefs.ocr.display_monitor = idx;
                save_and_push_engine = true;
                sync_ocr_ui = true;
                rebuild_settings = true;
            }
            AppAction::SetOcrLang(code) => {
                let mut st = self.state.borrow_mut();
                st.prefs.ocr.ocr_lang = code.clone();
                let l = UiLang::resolve(&st.prefs.ui_lang);
                let prefix = tr(l, "OCR 언어", "OCR言語", "OCR Lang");
                st.show_toast(format!("{prefix}: {}", stt_lang_label(l, &code)));
                save_and_push_engine = true;
                push_ocr_config = true;
                rebuild_settings = true;
            }
            AppAction::SetOcrTargetLang(code) => {
                let mut st = self.state.borrow_mut();
                st.prefs.ocr.target_lang = code.clone();
                let l = UiLang::resolve(&st.prefs.ui_lang);
                let prefix = tr(l, "OCR 번역 언어", "OCR翻訳先", "OCR Target");
                st.show_toast(format!("{prefix}: {}", target_lang_label(l, &code)));
                save_and_push_engine = true;
                push_ocr_config = true;
                rebuild_settings = true;
            }
            AppAction::ToggleOcrShowSource => {
                let mut st = self.state.borrow_mut();
                st.prefs.ocr.show_source = !st.prefs.ocr.show_source;
                save_and_push_engine = true;
                sync_ocr_ui = true;
                rebuild_settings = true;
            }
            AppAction::ToggleOcrCaptureBorder => {
                let mut st = self.state.borrow_mut();
                st.prefs.ocr.show_capture_border = !st.prefs.ocr.show_capture_border;
                save_and_push_engine = true;
                sync_ocr_ui = true;
                rebuild_settings = true;
            }
            AppAction::SetOcrBorderColor(hex) => {
                self.state.borrow_mut().prefs.ocr.border_color = hex;
                save_and_push_engine = true;
                sync_ocr_ui = true;
            }
            AppAction::SetOcrBorderOpacity(pct) => {
                self.state.borrow_mut().prefs.ocr.border_opacity = pct.min(100);
                save_and_push_engine = true;
                sync_ocr_ui = true;
            }
            AppAction::SetOcrSensitivity(level) => {
                self.state.borrow_mut().prefs.ocr.sensitivity = level.min(OCR_SENSITIVITY_MAX);
                save_and_push_engine = true;
                push_ocr_config = true;
            }
            AppAction::SetOcrFont(font) => {
                self.state.borrow_mut().prefs.ocr.font = font;
                save_and_push_engine = true;
                sync_ocr_ui = true;
            }
            AppAction::SetOcrFontSize(sz) => {
                self.state.borrow_mut().prefs.ocr.font_size = sz.clamp(12, 64);
                save_and_push_engine = true;
                sync_ocr_ui = true;
            }
            AppAction::SetOcrTextColor(hex) => {
                self.state.borrow_mut().prefs.ocr.text_color = hex;
                save_and_push_engine = true;
                sync_ocr_ui = true;
            }
            AppAction::SetOcrBgColor(hex) => {
                self.state.borrow_mut().prefs.ocr.bg_color = hex;
                save_and_push_engine = true;
                sync_ocr_ui = true;
            }
            AppAction::SetOcrBgOpacity(pct) => {
                self.state.borrow_mut().prefs.ocr.bg_opacity = pct.min(100);
                save_and_push_engine = true;
                sync_ocr_ui = true;
            }
            AppAction::SetOcrMaxLines(n) => {
                self.state.borrow_mut().prefs.ocr.max_lines = n.clamp(1, 12);
                save_and_push_engine = true;
                sync_ocr_ui = true;
            }
            AppAction::RestartApp => {
                self.ocr_engine.send(OcrCmd::Shutdown);
                self.engine.send(EngineCmd::Shutdown);
                if let Some(bundle) = current_app_bundle_path() {
                    let _ = std::process::Command::new("/bin/sh")
                        .arg("-c")
                        .arg("sleep 0.45 && open \"$1\"")
                        .arg("sh")
                        .arg(&bundle)
                        .spawn();
                }
                std::thread::sleep(std::time::Duration::from_millis(80));
                unsafe extern "C" {
                    fn _exit(status: i32) -> !;
                }
                unsafe { _exit(0) };
            }
            AppAction::Quit => {
                self.ocr_engine.send(OcrCmd::Shutdown);
                self.engine.send(EngineCmd::Shutdown);
                // Give child Python workers a brief moment to terminate cleanly, then call _exit(0)
                // to bypass ggml_metal's static C++ destructor assert (`ggml_metal_rsets_free`).
                std::thread::sleep(std::time::Duration::from_millis(80));
                unsafe extern "C" {
                    fn _exit(status: i32) -> !;
                }
                unsafe { _exit(0) };
            }
        }

        if save_and_push_engine {
            let prefs_snapshot = self.state.borrow().prefs.clone();
            save_prefs(&prefs_snapshot);
            self.engine.send(EngineCmd::UpdateConfig(prefs_snapshot));
        }

        if push_ocr_config {
            let cfg = build_ocr_runtime_config(&self.state.borrow());
            self.ocr_engine.send(OcrCmd::UpdateConfig(cfg));
        }

        if rebind_hotkeys {
            let sc = self.state.borrow().prefs.shortcuts.clone();
            self.hotkeys.borrow_mut().rebind(&sc);
        }

        if window_mode_changed {
            let st = self.state.borrow();
            let screen = selected_screen_frame(self.mtm, st.prefs.selected_monitor);
            self.overlay
                .apply_window_mode(&st.prefs, st.editing_layout, screen);
        } else if passthrough_changed {
            let st = self.state.borrow();
            self.overlay
                .update_passthrough(&st.prefs, st.editing_layout);
        }

        if sync_ocr_ui {
            self.sync_ocr_windows();
        }
        self.sync_overlay();
        self.sync_tray();
        if rebuild_settings {
            self.sync_settings_if_open();
        }
    }

    fn on_tick(&self) {
        let mut need_overlay = false;
        let mut need_ocr_ui = false;
        let mut need_tray = false;
        let mut need_settings = false;

        // 1. Poll global hotkeys
        let hk_actions = self.hotkeys.borrow().poll_actions();
        for hk in hk_actions {
            let act = match hk {
                HotkeyAction::ToggleMic => AppAction::ToggleMic,
                HotkeyAction::Clear => AppAction::ClearSubtitles,
                HotkeyAction::ToggleTranslate => AppAction::ToggleTranslate,
                HotkeyAction::ToggleHide => AppAction::ToggleHide,
                HotkeyAction::ToggleRecord => AppAction::ToggleRecord,
                HotkeyAction::CycleStt => AppAction::CycleStt,
                HotkeyAction::CycleTarget => AppAction::CycleTarget,
                HotkeyAction::ToggleEdit => AppAction::ToggleEditLayout,
                HotkeyAction::ToggleOcr => AppAction::ToggleOcr,
                HotkeyAction::EditOcrCapture => AppAction::ToggleEditOcr,
                HotkeyAction::ToggleFloating => AppAction::ToggleFloating,
            };
            self.handle_action(act);
        }

        let typing_paused = self
            .record_name_edited
            .borrow()
            .is_some_and(|t| t.elapsed() >= RECORD_NAME_SETTLE);
        if typing_paused {
            *self.record_name_edited.borrow_mut() = None;
            let st = self.state.borrow();
            self.engine.send(EngineCmd::UpdateConfig(st.prefs.clone()));
            self.ocr_engine
                .send(OcrCmd::UpdateConfig(build_ocr_runtime_config(&st)));
        }

        // 2. Drain STT / translation engine events
        let mut push_ocr_llm = false;
        for ev in self.engine.drain_events() {
            match ev {
                EngineEvent::RunningChanged(running) => {
                    let mut st = self.state.borrow_mut();
                    st.running = running;
                    if !running {
                        st.clear_subtitles();
                    }
                    need_tray = true;
                    need_overlay = true;
                }
                EngineEvent::Level { rms, speaking } => {
                    let mut st = self.state.borrow_mut();
                    st.rms_level = rms;
                    st.speaking = speaking;
                }
                EngineEvent::Subtitle {
                    seq,
                    is_final,
                    src,
                    dst,
                    dst_pending,
                } => {
                    self.apply_subtitle_update(seq, is_final, src, dst, dst_pending);
                    need_overlay = true;
                }
                EngineEvent::ModelsLoaded {
                    stt_models,
                    llm_models,
                    default_llm,
                } => {
                    let mut st = self.state.borrow_mut();
                    st.stt_models = stt_models;
                    st.llm_models = llm_models;
                    if st.prefs.llm_model.is_empty()
                        && let Some(m) = default_llm
                    {
                        st.prefs.llm_model = m;
                        push_ocr_llm = true;
                    }
                    need_settings = true;
                }
                EngineEvent::RecordFile(path) => {
                    let mut st = self.state.borrow_mut();
                    if st.current_record_file != path {
                        st.current_record_file = path;
                        need_settings = true;
                    }
                }
                EngineEvent::Notice(msg) | EngineEvent::Error(msg) => {
                    self.state.borrow_mut().show_toast(msg);
                    need_overlay = true;
                }
            }
        }
        if push_ocr_llm {
            let cfg = build_ocr_runtime_config(&self.state.borrow());
            self.ocr_engine.send(OcrCmd::UpdateConfig(cfg));
        }

        // 2b. Drain Screen OCR engine events
        for ev in self.ocr_engine.drain_events() {
            match ev {
                // A translation still in progress when OCR was turned off
                OcrEvent::Result { .. } if !self.state.borrow().prefs.ocr.enabled => {}
                OcrEvent::Result { src, dst } => {
                    let mut st = self.state.borrow_mut();
                    st.ocr_src = src;
                    st.ocr_dst = dst;
                    need_ocr_ui = true;
                }
                OcrEvent::Cleared => {
                    let mut st = self.state.borrow_mut();
                    st.ocr_src.clear();
                    st.ocr_dst.clear();
                    need_ocr_ui = true;
                }
                OcrEvent::RecordFile(path) => {
                    let mut st = self.state.borrow_mut();
                    if st.current_ocr_record_file != path {
                        st.current_ocr_record_file = path;
                        need_settings = true;
                    }
                }
                OcrEvent::Error(msg) => {
                    self.state.borrow_mut().show_toast(msg);
                    need_overlay = true;
                }
                OcrEvent::PermissionRequired => {
                    let (l, mon) = {
                        let mut st = self.state.borrow_mut();
                        let l = UiLang::resolve(&st.prefs.ui_lang);
                        st.show_toast(tr(
                            l,
                            "화면 녹음 권한이 필요합니다 (권한 안내창에서 허용해 주세요)",
                            "画面収録の権限が必要です（権限ガイドで許可してください）",
                            "Screen Recording permission required",
                        ));
                        (l, st.prefs.selected_monitor)
                    };
                    if !self.permissions_win.is_visible() {
                        self.permissions_win.open(l, mon);
                    }
                    need_ocr_ui = true;
                    need_overlay = true;
                }
            }
        }

        // 3. Auto-check macOS system permissions every ~800ms while needed, guide is open, or Settings permissions tab is open
        if self.last_perm_check.borrow().elapsed() >= Duration::from_millis(800) {
            *self.last_perm_check.borrow_mut() = Instant::now();
            self.follow_display_changes();
            let badges_visible =
                self.permissions_win.is_visible() || self.settings.is_permissions_tab_active();
            loopback::listen_for_system_audio(badges_visible);
            if badges_visible
                || self.last_perm_snap.borrow().missing_essential()
            {
                self.poll_permissions_state();
            }
        }

        // 3b. Show/hide top-right `✎` edit icons purely on upper-right corner hover
        // across OCR capture area, OCR translation area, and speech subtitle area.
        {
            let st = self.state.borrow();
            let any_editing = st.editing_layout || st.editing_ocr;
            let cap_frame = selected_screen_frame(self.mtm, st.prefs.ocr.capture_monitor);
            let disp_frame = selected_screen_frame(self.mtm, st.prefs.ocr.display_monitor);
            let sub_frame = selected_screen_frame(self.mtm, st.prefs.selected_monitor);
            self.ocr_capture
                .update_hover(&st.prefs.ocr, any_editing, cap_frame);
            self.ocr_result
                .update_hover(&st.prefs.ocr, any_editing, disp_frame);
            // Without captions around, the badge would just steal clicks from the app underneath.
            let captions_active = st.running
                || !st.displayed_src().is_empty()
                || !st.displayed_dst().is_empty();
            self.overlay
                .update_hover(&st.prefs, any_editing || !captions_active, sub_frame);
        }

        // 4. Check toast expiration & system dark/light appearance changes
        {
            let mut st = self.state.borrow_mut();
            let had_toast = st.toast.is_some();
            if had_toast && st.active_toast().is_none() {
                need_overlay = true;
            }
            let lang = UiLang::resolve(&st.prefs.ui_lang);
            self.tray.sync_icon(st.running, st.prefs.hide_subtitles, lang);
        }

        if need_ocr_ui {
            self.sync_ocr_windows();
        }
        if need_overlay {
            self.sync_overlay();
        }
        if need_tray {
            self.sync_tray();
        }
        // A rebuild replaces the text fields, so never do it under the user's cursor.
        if need_settings && !self.settings.is_editing_text() {
            self.sync_settings_if_open();
        }
    }

    /// Moves the overlays and the OCR capture along when a display is plugged, unplugged or resized.
    fn follow_display_changes(&self) {
        let cfg = {
            let mut st = self.state.borrow_mut();
            let monitors = enumerate_monitors(self.mtm, UiLang::resolve(&st.prefs.ui_lang));
            if monitors == st.monitors {
                return;
            }
            st.monitors = monitors;
            build_ocr_runtime_config(&st)
        };
        self.ocr_engine.send(OcrCmd::UpdateConfig(cfg));
        {
            let st = self.state.borrow();
            if st.prefs.floating {
                let screen = selected_screen_frame(self.mtm, st.prefs.selected_monitor);
                self.overlay
                    .apply_window_mode(&st.prefs, st.editing_layout, screen);
            }
        }
        self.sync_ocr_windows();
        self.sync_overlay();
    }

    /// Automatically checks system permissions in the background:
    /// - Refreshes the Permissions Guide window live as individual toggles change.
    /// - Automatically closes the Permissions Guide window as soon as no essential permissions are missing.
    /// - When essential permissions transition from missing -> granted, asks whether to restart now.
    fn poll_permissions_state(&self) {
        if *self.perm_restart_prompt_open.borrow() {
            return;
        }
        let prev = *self.last_perm_snap.borrow();
        let curr = check_permissions();
        if curr == prev && !(self.permissions_win.is_visible() && !curr.missing_essential()) {
            return;
        }
        *self.last_perm_snap.borrow_mut() = curr;

        let l = UiLang::resolve(&self.state.borrow().prefs.ui_lang);

        if self.settings.is_permissions_tab_active() {
            self.sync_settings_if_open();
        }

        if !curr.missing_essential() {
            // Essential permissions are all granted -> auto-close the guide window immediately
            let was_missing = prev.missing_essential();
            if self.permissions_win.is_visible() {
                self.permissions_win.close();
            }
            if curr.screen_capture {
                self.ocr_engine.send(OcrCmd::RecheckPermission);
            }
            if was_missing {
                *self.perm_restart_prompt_open.borrow_mut() = true;
                let restart_now = confirm_restart_after_permissions(self.mtm, l);
                *self.perm_restart_prompt_open.borrow_mut() = false;
                if restart_now {
                    self.handle_action(AppAction::RestartApp);
                } else {
                    self.state.borrow_mut().show_toast(tr(
                        l,
                        "권한 설정이 완료되었습니다",
                        "権限の設定が完了しました",
                        "Permissions setup complete",
                    ));
                    self.sync_overlay();
                }
            }
        } else if self.permissions_win.is_visible() {
            // Still missing at least one essential permission -> refresh badges live
            self.permissions_win.rebuild(l);
        }
    }

    /// Applies incoming interim/final subtitle and cuts & restarts fresh when text exceeds `max_lines`.
    fn apply_subtitle_update(
        &self,
        seq: u64,
        is_final: bool,
        src: String,
        dst: Option<String>,
        dst_pending: bool,
    ) {
        let src_width = self.overlay.view.box_inner_width(true);
        let dst_width = self.overlay.view.box_inner_width(false);

        let mut st = self.state.borrow_mut();
        // The last utterance is still transcribed (and recorded) after turning speech off, but its
        // caption must not reappear on screen.
        if !st.running {
            return;
        }
        if !is_final && seq < st.final_seq {
            return;
        }
        if seq < st.active_seq {
            return;
        }
        st.active_seq = seq;

        let src_max_lines = usize::from(st.prefs.src_max_lines.max(1));
        let dst_max_lines = usize::from(st.prefs.dst_max_lines.max(1));
        let src_font = ns_font(&st.prefs.src_font, f64::from(st.prefs.src_size));
        let dst_font = ns_font(&st.prefs.dst_font, f64::from(st.prefs.dst_size));

        // Check overflow against each caption's independent max_lines: cut & start fresh when exceeded
        let candidate_src = join_segments(&st.committed_src, &src);
        let src_overflow =
            count_wrapped_lines(&candidate_src, &src_font, src_width) > src_max_lines;

        let dst_overflow = if st.prefs.translate_enabled
            && let Some(ref d) = dst
            && !d.trim().is_empty()
        {
            let candidate_dst = join_segments(&st.committed_dst, d);
            count_wrapped_lines(&candidate_dst, &dst_font, dst_width) > dst_max_lines
        } else {
            false
        };

        if src_overflow && !st.committed_src.is_empty() {
            st.committed_src.clear();
        }
        if dst_overflow && !st.committed_dst.is_empty() {
            st.committed_dst.clear();
        }

        if is_final {
            if !dst_pending {
                st.final_seq = seq;
                st.committed_src = join_segments(&st.committed_src, &src);
                if let Some(d) = dst {
                    if !d.trim().is_empty() {
                        st.committed_dst = join_segments(&st.committed_dst, &d);
                    }
                }
                st.live_src.clear();
                st.live_dst.clear();
            } else {
                // Keep final src visible while translation finishes
                st.live_src = src;
            }
        } else {
            st.live_src = src;
            if let Some(d) = dst {
                st.live_dst = d;
            }
        }
    }
}

fn main() {
    let mtm = MainThreadMarker::new().expect("must run on main thread");
    let app = NSApplication::sharedApplication(mtm);
    app.setActivationPolicy(NSApplicationActivationPolicy::Accessory);

    let mut initial_state = AppState::new();
    let init_lang = UiLang::resolve(&initial_state.prefs.ui_lang);
    initial_state.mics = audio::list_input_devices();
    initial_state.loopback_devices = loopback::list_loopback_devices();
    initial_state.monitors = enumerate_monitors(mtm, init_lang);

    let screen = selected_screen_frame(mtm, initial_state.prefs.selected_monitor);
    let overlay = OverlayWindow::new(mtm, screen, &initial_state.prefs);

    let ocr_cap_screen = selected_screen_frame(mtm, initial_state.prefs.ocr.capture_monitor);
    let ocr_disp_screen = selected_screen_frame(mtm, initial_state.prefs.ocr.display_monitor);
    let ocr_capture = OcrCaptureWindow::new(mtm, ocr_cap_screen);
    let ocr_result = OcrResultWindow::new(mtm, ocr_disp_screen);

    let engine = EngineHandle::spawn(initial_state.prefs.clone());
    let ocr_engine = OcrEngineHandle::spawn(build_ocr_runtime_config(&initial_state));
    let mut hotkeys = HotkeyManager::new();
    hotkeys.rebind(&initial_state.prefs.shortcuts);

    // Late-bound controller reference for AppKit callbacks
    let ctrl_slot: Rc<RefCell<Option<Rc<Controller>>>> = Rc::new(RefCell::new(None));

    // Wire overlay edit callbacks (includes top-right hover edit icon)
    {
        let slot_a = Rc::clone(&ctrl_slot);
        let slot_b = Rc::clone(&ctrl_slot);
        overlay.set_callbacks(
            move |action| {
                if let Some(ref c) = *slot_a.borrow() {
                    c.handle_action(action);
                }
            },
            move |boxes| {
                if let Some(ref c) = *slot_b.borrow() {
                    let mut st = c.state.borrow_mut();
                    st.prefs.boxes = boxes;
                    save_prefs(&st.prefs);
                }
            },
        );
    }

    // Wire OCR capture & display window edit callbacks
    {
        let slot_a = Rc::clone(&ctrl_slot);
        let slot_b = Rc::clone(&ctrl_slot);
        let slot_b2 = Rc::clone(&ctrl_slot);
        ocr_capture.set_callbacks(
            move |action| {
                if let Some(ref c) = *slot_a.borrow() {
                    c.handle_action(action);
                }
            },
            move |cap_box| {
                if let Some(ref c) = *slot_b.borrow() {
                    let cfg = {
                        let mut st = c.state.borrow_mut();
                        st.prefs.ocr.capture_box = cap_box;
                        save_prefs(&st.prefs);
                        build_ocr_runtime_config(&st)
                    };
                    c.ocr_engine.send(OcrCmd::UpdateConfig(cfg));
                }
            },
            move |disp_box| {
                if let Some(ref c) = *slot_b2.borrow() {
                    let mut st = c.state.borrow_mut();
                    st.prefs.ocr.display_box = disp_box;
                    save_prefs(&st.prefs);
                }
            },
        );

        let slot_c = Rc::clone(&ctrl_slot);
        let slot_d = Rc::clone(&ctrl_slot);
        ocr_result.set_callbacks(
            move |action| {
                if let Some(ref c) = *slot_c.borrow() {
                    c.handle_action(action);
                }
            },
            move |disp_box| {
                if let Some(ref c) = *slot_d.borrow() {
                    let mut st = c.state.borrow_mut();
                    st.prefs.ocr.display_box = disp_box;
                    save_prefs(&st.prefs);
                }
            },
        );
    }

    // Wire tray callbacks
    let tray = {
        let s_toggle = Rc::clone(&ctrl_slot);
        let s_act = Rc::clone(&ctrl_slot);
        let s_hover = Rc::clone(&ctrl_slot);
        let s_dismiss = Rc::clone(&ctrl_slot);

        TrayController::new(
            mtm,
            move || {
                if let Some(ref c) = *s_toggle.borrow() {
                    {
                        let mut st = c.state.borrow_mut();
                        let l = UiLang::resolve(&st.prefs.ui_lang);
                        st.mics = audio::list_input_devices();
                        st.loopback_devices = loopback::list_loopback_devices();
                        st.monitors = enumerate_monitors(c.mtm, l);
                    }
                    let st = c.state.borrow();
                    c.tray.toggle_menu(&st);
                }
            },
            move |action, close_after| {
                if let Some(ref c) = *s_act.borrow() {
                    if close_after {
                        c.tray.close_menu();
                    }
                    c.handle_action(action);
                }
            },
            move |sub: Option<SubmenuKind>, row_y| {
                if let Some(ref c) = *s_hover.borrow() {
                    let st = c.state.borrow();
                    c.tray.open_submenu(sub, row_y, &st);
                }
            },
            move || {
                if let Some(ref c) = *s_dismiss.borrow() {
                    if c.tray.is_open() {
                        c.tray.close_menu();
                    }
                }
            },
        )
    };

    // Wire settings window
    let settings = {
        let s_act = Rc::clone(&ctrl_slot);
        let win = SettingsWindow::new(mtm, move |action| {
            if let Some(ref c) = *s_act.borrow() {
                c.handle_action(action);
            }
        });
        let s_reb = Rc::clone(&ctrl_slot);
        win.set_rebuild_callback(move || {
            if let Some(ref c) = *s_reb.borrow() {
                let st = c.state.borrow();
                c.settings.rebuild(&st);
            }
        });
        win
    };

    // Wire startup / manual permissions guide window
    let permissions_win = PermissionsWindow::new(mtm);
    let initial_perm_snap = check_permissions();

    let controller = Rc::new(Controller {
        mtm,
        state: RefCell::new(initial_state),
        overlay,
        ocr_capture,
        ocr_result,
        tray,
        settings,
        permissions_win,
        last_perm_check: RefCell::new(Instant::now()),
        record_name_edited: RefCell::new(None),
        last_perm_snap: RefCell::new(initial_perm_snap),
        perm_restart_prompt_open: RefCell::new(false),
        hotkeys: RefCell::new(hotkeys),
        engine,
        ocr_engine,
    });
    *ctrl_slot.borrow_mut() = Some(Rc::clone(&controller));

    // Initial render
    controller.sync_overlay();
    controller.sync_ocr_windows();
    controller.sync_tray();

    // Silent startup permission preflight: if Screen Recording or Microphone permission is missing,
    // open the friendly Permissions Guide window immediately without triggering OS popup storms.
    // Speech recognition defaults to OFF on launch until the user explicitly turns it ON.
    // Also run a one-shot non-blocking CoreAudio Process Tap probe so macOS's System Audio Recording
    // consent (`kTCCServiceAudioCapture`) is checked upfront instead of waiting until the user
    // turns on Speech Recognition in the menu.
    if initial_perm_snap.missing_essential() {
        let (l, mon) = {
            let st = controller.state.borrow();
            (UiLang::resolve(&st.prefs.ui_lang), st.prefs.selected_monitor)
        };
        controller.permissions_win.open(l, mon);
    }
    std::thread::spawn(|| {
        let _ = loopback::probe_system_audio_capture();
    });

    // 30ms UI poll timer for engine events, hotkeys, toast expiry & appearance changes
    let ctrl_timer = Rc::clone(&controller);
    let timer_block = block2::RcBlock::new(move |_t: std::ptr::NonNull<NSTimer>| {
        ctrl_timer.on_tick();
    });
    let _timer = unsafe {
        NSTimer::scheduledTimerWithTimeInterval_repeats_block(0.03, true, &timer_block)
    };

    app.run();
}
