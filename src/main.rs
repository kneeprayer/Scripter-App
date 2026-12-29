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
mod overlay;
mod prefs;
mod settings;
mod stt;
mod transcript;
mod tray;
mod translate;

use std::cell::RefCell;
use std::rc::Rc;

use objc2::MainThreadMarker;
use objc2_app_kit::{NSApplication, NSApplicationActivationPolicy};
use objc2_foundation::NSTimer;

use crate::app_state::{AppAction, AppState, ShortcutField, join_segments};
use crate::hotkeys::{HotkeyAction, HotkeyManager};
use crate::i18n::{
    UiLang, audio_source_label, loopback_device_display, stt_lang_label, target_lang_label, tr,
};
use crate::macos_helpers::{
    count_wrapped_lines, enumerate_monitors, ns_font, pick_folder_native, selected_screen_frame,
};
use crate::overlay::OverlayWindow;
use crate::prefs::{
    CaptionBoxes, Prefs, ShortcutPrefs, default_downloads_dir, next_lang, save_prefs,
};
use crate::settings::SettingsWindow;
use crate::stt::{EngineCmd, EngineEvent, EngineHandle};
use crate::tray::{SubmenuKind, TrayController};

struct Controller {
    mtm: MainThreadMarker,
    state: RefCell<AppState>,
    overlay: OverlayWindow,
    tray: TrayController,
    settings: SettingsWindow,
    hotkeys: RefCell<HotkeyManager>,
    engine: EngineHandle,
}

impl Controller {
    fn sync_overlay(&self) {
        let mut st = self.state.borrow_mut();
        let toast = st.active_toast().map(str::to_owned);
        let src = st.displayed_src();
        let dst = st.displayed_dst();
        self.overlay
            .view
            .update(&st.prefs, &src, &dst, st.editing_layout, toast.as_deref());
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
                let mut st = self.state.borrow_mut();
                let l = UiLang::resolve(&st.prefs.ui_lang);
                st.clear_subtitles();
                st.show_toast(tr(l, "자막 지움", "字幕を消去しました", "Captions Cleared"));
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
            }
            AppAction::ToggleEditLayout => {
                let mut st = self.state.borrow_mut();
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
                    st.mics = audio::list_input_devices();
                    st.loopback_devices = loopback::list_loopback_devices();
                    st.monitors = enumerate_monitors(self.mtm, l);
                }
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
                let l = UiLang::resolve(&st.prefs.ui_lang);
                st.monitors = enumerate_monitors(self.mtm, l);
                st.show_toast(tr(l, "모든 설정이 초기화되었습니다", "すべての設定を初期化しました", "All settings reset"));
                save_and_push_engine = true;
                window_mode_changed = true;
                rebind_hotkeys = true;
                rebuild_settings = true;
            }
            AppAction::Quit => {
                self.engine.send(EngineCmd::Shutdown);
                let app = NSApplication::sharedApplication(self.mtm);
                app.terminate(None);
                return;
            }
        }

        if save_and_push_engine {
            let prefs_snapshot = self.state.borrow().prefs.clone();
            save_prefs(&prefs_snapshot);
            self.engine.send(EngineCmd::UpdateConfig(prefs_snapshot));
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

        self.sync_overlay();
        self.sync_tray();
        if rebuild_settings {
            self.sync_settings_if_open();
        }
    }

    fn on_tick(&self) {
        let mut need_overlay = false;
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
            };
            self.handle_action(act);
        }

        // 2. Drain STT / translation engine events
        for ev in self.engine.drain_events() {
            match ev {
                EngineEvent::RunningChanged(running) => {
                    let mut st = self.state.borrow_mut();
                    st.running = running;
                    need_tray = true;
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

        // 3. Check toast expiration & system dark/light appearance changes
        {
            let mut st = self.state.borrow_mut();
            let had_toast = st.toast.is_some();
            if had_toast && st.active_toast().is_none() {
                need_overlay = true;
            }
            let lang = UiLang::resolve(&st.prefs.ui_lang);
            self.tray.sync_icon(st.running, st.prefs.hide_subtitles, lang);
        }

        if need_overlay {
            self.sync_overlay();
        }
        if need_tray {
            self.sync_tray();
        }
        if need_settings {
            self.sync_settings_if_open();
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

    let engine = EngineHandle::spawn(initial_state.prefs.clone());
    let mut hotkeys = HotkeyManager::new();
    hotkeys.rebind(&initial_state.prefs.shortcuts);

    // Late-bound controller reference for AppKit callbacks
    let ctrl_slot: Rc<RefCell<Option<Rc<Controller>>>> = Rc::new(RefCell::new(None));

    // Wire overlay edit callbacks
    {
        let slot_a = Rc::clone(&ctrl_slot);
        let slot_b = Rc::clone(&ctrl_slot);
        overlay.view.set_callbacks(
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

    let controller = Rc::new(Controller {
        mtm,
        state: RefCell::new(initial_state),
        overlay,
        tray,
        settings,
        hotkeys: RefCell::new(hotkeys),
        engine,
    });
    *ctrl_slot.borrow_mut() = Some(Rc::clone(&controller));

    // Initial render & auto-start live STT on launch
    controller.sync_overlay();
    controller.sync_tray();
    controller.engine.send(EngineCmd::Start);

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
